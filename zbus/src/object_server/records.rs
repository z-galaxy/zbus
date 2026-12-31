//! What happens to objects while the reply to a `GetManagedObjects` call is in the making.
//!
//! The reply has the properties of the objects, and the object server has to wait for interfaces to
//! read these. Meanwhile, the objects can change. A client that doesn't know them yet may ignore
//! the signals about that. So the reply has to include these changes.

use std::{
    collections::{HashMap, HashSet},
    mem,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

use crate::{
    ObjectPath, OwnedObjectPath, OwnedVariant, Variant,
    fdo::ManagedObjects,
    message::Message,
    names::{InterfaceName, OwnedInterfaceName},
};

/// The records of a connection, one for each reply in the making.
#[derive(Debug, Default)]
pub(super) struct Records(Mutex<Vec<Weak<Record>>>);

impl Records {
    /// Record the changes to the objects below `top`, until the record is dropped.
    pub fn start(&self, top: &ObjectPath<'_>) -> Arc<Record> {
        let record = Arc::new(Record {
            top: top.to_owned().into(),
            changes: Mutex::default(),
        });
        self.lock().push(Arc::downgrade(&record));

        record
    }

    /// The records of the replies that are in the making now.
    pub fn current(&self) -> Vec<Weak<Record>> {
        self.lock().clone()
    }

    /// Record `signal`, a `PropertiesChanged` signal, in `records`.
    ///
    /// These have to be the ones that were [current](Self::current) when the signal was made. The
    /// replies that were started since read values that are at least as new as the signal's.
    ///
    /// This has to be called before the signal is sent, and again once it `is_sent`. Only the
    /// second call records the values. It doesn't come if the sending is cancelled or fails.
    /// Clients may or may not get the signal then. So the replies in the making read the properties
    /// again.
    pub fn properties_changed(records: &[Weak<Record>], signal: &Message, is_sent: bool) {
        let records: Vec<_> = records.iter().filter_map(Weak::upgrade).collect();
        if records.is_empty() {
            return;
        }
        let header = signal.header();
        let body = signal.body();
        let args = body.deserialize::<(InterfaceName<'_>, HashMap<&str, Variant<'_>>, Vec<&str>)>();
        // If a program sends one with other arguments, no client understands it.
        let (Some(path), Ok((interface, changed, invalidated))) = (header.path(), args) else {
            return;
        };
        for record in records {
            if !record.is_about(path) {
                continue;
            }
            let mut changes = record.lock();
            let change = changes
                .entry(key(path, &interface))
                .or_insert_with(|| Change::SomeProperties(Values::new()));
            if let Some(values) = change.values() {
                for (name, value) in &changed {
                    values.insert((*name).to_owned(), recorded(value, is_sent));
                }
                values.extend(invalidated.iter().map(|name| ((*name).to_owned(), None)));
            }
        }
    }

    /// Record that `interface` was added to the object at `path`.
    ///
    /// Clients may never get the signal about it. So the replies in the making read the properties
    /// of the interface themselves, unless that signal is sent before their turn.
    pub fn interface_added(&self, path: &ObjectPath<'_>, interface: &InterfaceName<'static>) {
        self.record(path, interface, || Change::Added(None));
    }

    /// Record that an `InterfacesAdded` signal tells the `properties` of `interface` of the object
    /// at `path`.
    ///
    /// As with a `PropertiesChanged` signal, this has to be called before the signal is sent, and
    /// again once it's sent. Only the second call has the `properties`. Without them, the replies
    /// in the making read the properties themselves.
    pub fn interface_reported(
        &self,
        path: &ObjectPath<'_>,
        interface: &InterfaceName<'static>,
        properties: Option<&HashMap<String, OwnedVariant>>,
    ) {
        self.record(path, interface, || {
            let values = properties.map(|properties| {
                properties
                    .iter()
                    .map(|(name, value)| (name.clone(), recorded(value, true)))
                    .collect()
            });

            Change::Added(values)
        });
    }

    /// Record that `interface` was removed from the object at `path`.
    pub fn interface_removed(&self, path: &ObjectPath<'_>, interface: &InterfaceName<'static>) {
        self.record(path, interface, || Change::Removed);
    }

    /// Record a change to `interface` of the object at `path`. Each record gets its own from
    /// `change`.
    fn record<F>(&self, path: &ObjectPath<'_>, interface: &InterfaceName<'static>, change: F)
    where
        F: Fn() -> Change,
    {
        for record in self.all() {
            if record.is_about(path) {
                record.lock().insert(key(path, interface), change());
            }
        }
    }

    /// The records of all replies in the making.
    fn all(&self) -> Vec<Arc<Record>> {
        self.lock().iter().filter_map(Weak::upgrade).collect()
    }

    /// The records, without those of replies that are no longer in the making.
    fn lock(&self) -> MutexGuard<'_, Vec<Weak<Record>>> {
        let mut records = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        records.retain(|record| record.strong_count() > 0);

        records
    }
}

/// The changes to some objects since the record started.
#[derive(Debug)]
pub(super) struct Record {
    /// The path that the objects are below.
    top: OwnedObjectPath,
    changes: Mutex<HashMap<Key, Change>>,
}

impl Record {
    /// Forget what `PropertiesChanged` signals told so far about an interface. The reply is about
    /// to read its properties. What it reads is at least as new.
    ///
    /// This doesn't forget that an interface was added. That one can have taken the place of the
    /// one that the reply is about to read.
    pub fn forget_changes(&self, path: &ObjectPath<'_>, interface: &InterfaceName<'_>) {
        let mut changes = self.lock();
        let key = key(path, interface);
        if matches!(changes.get(&key), Some(Change::SomeProperties(_))) {
            changes.remove(&key);
        }
    }

    /// Make the recorded changes to `objects`, and forget them. This returns the interfaces whose
    /// properties the reply still has to read, and leaves out the values that can be out of date.
    ///
    /// `objects` has to be from when the record started, and its properties from later.
    pub fn apply_to(&self, objects: &mut ManagedObjects) -> HashSet<Key> {
        let changes = mem::take(&mut *self.lock());
        let mut outdated = HashSet::new();
        for (key, change) in changes {
            let (path, interface) = &key;
            let object = objects.entry(path.clone()).or_default();
            let values = match change {
                Change::Added(values) => {
                    // What was read can be from an interface that this one took the place of.
                    object.insert(interface.clone(), HashMap::new());
                    let Some(values) = values else {
                        outdated.insert(key);

                        continue;
                    };

                    values
                }
                Change::SomeProperties(values) => values,
                Change::Removed => {
                    object.remove(interface);

                    continue;
                }
            };
            let Some(properties) = object.get_mut(interface) else {
                continue;
            };
            let mut is_outdated = false;
            for (name, value) in values {
                if let Some(value) = value {
                    properties.insert(name, value);
                } else {
                    properties.remove(&name);
                    is_outdated = true;
                }
            }
            if is_outdated {
                outdated.insert(key);
            }
        }

        outdated
    }

    fn is_about(&self, path: &ObjectPath<'_>) -> bool {
        path.strip_prefix(self.top.trim_end_matches('/'))
            .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<Key, Change>> {
        self.changes.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The path of an object, and the name of an interface of it.
pub(super) type Key = (OwnedObjectPath, OwnedInterfaceName);

fn key(path: &ObjectPath<'_>, interface: &InterfaceName<'_>) -> Key {
    (path.to_owned().into(), interface.to_owned().into())
}

/// A change to an interface of an object.
#[derive(Debug)]
enum Change {
    /// It was added, and may have taken the place of another one. If a signal told all of its
    /// properties since, they are these. Otherwise the reply has to read them.
    Added(Option<Values>),
    /// These properties of it changed.
    SomeProperties(Values),
    /// It was removed.
    Removed,
}

impl Change {
    /// The values that signals told, if any.
    fn values(&mut self) -> Option<&mut Values> {
        match self {
            Self::Added(values) => values.as_mut(),
            Self::SomeProperties(values) => Some(values),
            Self::Removed => None,
        }
    }
}

/// The values of properties, or `None` for one that has to be read again.
type Values = HashMap<String, Option<OwnedVariant>>;

/// What to record of a property that has `value` in a message.
///
/// That is the value once the message `is_sent`, unless it can't be copied. For example, there can
/// be too many open files to duplicate a file descriptor.
fn recorded(value: &Variant<'_>, is_sent: bool) -> Option<OwnedVariant> {
    if !is_sent {
        return None;
    }

    value.try_to_owned().ok()
}
