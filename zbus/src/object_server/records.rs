//! What happens to objects while a message about them is in the making.
//!
//! Such a message is the reply to a `GetManagedObjects` call, or an `InterfacesAdded` signal. It
//! has the properties of interfaces, and the object server has to wait for an interface to read
//! these. Meanwhile, the objects can change. A client that doesn't know them yet may ignore the
//! signals about that. So the message has to include these changes.

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    mem,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

use crate::{
    ObjectPath, OwnedObjectPath, OwnedVariant, Variant,
    fdo::ManagedObjects,
    message::Message,
    names::{InterfaceName, OwnedInterfaceName},
};

/// The records of a connection, one for each message in the making.
#[derive(Debug, Default)]
pub(super) struct Records(Mutex<Vec<Weak<Record>>>);

impl Records {
    /// Record the changes to what is in `scope`, until the record is dropped.
    pub fn start(&self, scope: Scope) -> Arc<Record> {
        let record = Arc::new(Record {
            scope,
            changes: Mutex::default(),
        });
        self.lock().push(Arc::downgrade(&record));

        record
    }

    /// The records of the messages that are in the making now.
    pub fn current(&self) -> Vec<Weak<Record>> {
        self.lock().clone()
    }

    /// Record `signal`, a `PropertiesChanged` signal, in `records`.
    ///
    /// These have to be the ones that were [current](Self::current) when the signal was made. The
    /// messages that were started since read values that are at least as new as the signal's.
    ///
    /// This has to be called before the signal is sent, and again once it `is_sent`. Only the
    /// second call records the values. It doesn't come if the sending is cancelled or fails.
    /// Clients may or may not get the signal then. So the messages in the making read the
    /// properties again.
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
            if !record.scope.contains(path, &interface) {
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
    /// Clients may never get the signal about it. So the messages in the making read the properties
    /// of the interface themselves, unless that signal is sent before their turn.
    pub fn interface_added(&self, path: &ObjectPath<'_>, interface: &InterfaceName<'static>) {
        self.record(path, interface, |_| Change::Added(None));
    }

    /// Record that an `InterfacesAdded` signal tells the `properties` of `interface` of the object
    /// at `path`.
    ///
    /// As with a `PropertiesChanged` signal, this has to be called before the signal is sent, and
    /// again once it's sent. Only the second call has the `properties`, and only if the signal has
    /// all of them. Without them, the messages in the making read the properties themselves.
    pub fn interface_reported(
        &self,
        path: &ObjectPath<'_>,
        interface: &InterfaceName<'static>,
        properties: Option<&HashMap<String, OwnedVariant>>,
    ) {
        self.record(path, interface, |earlier| {
            let values = properties.map(|properties| {
                properties
                    .iter()
                    .map(|(name, value)| (name.clone(), recorded(value, true)))
                    .collect()
            });

            match earlier {
                Some(Change::Added(_)) => Change::Added(values),
                // Without values, this differs from what a message read. So that one reads again.
                _ => Change::AllProperties(values.unwrap_or_default()),
            }
        });
    }

    /// Record that `interface` was removed from the object at `path`.
    pub fn interface_removed(&self, path: &ObjectPath<'_>, interface: &InterfaceName<'static>) {
        self.record(path, interface, |_| Change::Removed);
    }

    /// Record a reply to a `GetManagedObjects` call that has `objects`.
    ///
    /// This only matters for the `InterfacesAdded` signals in the making. Clients replace what they
    /// know about an interface with what such a signal tells. The replies to other calls don't
    /// depend on this one.
    pub fn managed_objects(&self, objects: &ManagedObjects) {
        for record in self.all() {
            let Scope::Interfaces(path, interfaces) = &record.scope else {
                continue;
            };
            let mut changes = record.lock();
            for interface in interfaces {
                let properties = objects.get(path).and_then(|object| object.get(interface));
                let Some(properties) = properties else {
                    continue;
                };
                let key = key(path, interface);
                // If the interface was removed or replaced, the signal leaves it out anyway.
                let mut values = changes
                    .get_mut(&key)
                    .and_then(Change::values)
                    .map(mem::take)
                    .unwrap_or_default();
                for (name, value) in properties {
                    match values.entry(name.clone()) {
                        // Which of the two values is newer isn't known. Two calls can read them in
                        // one order, and reply in the other.
                        Entry::Occupied(mut other) if other.get().as_ref() != Some(value) => {
                            other.insert(None);
                        }
                        Entry::Occupied(_) => (),
                        Entry::Vacant(entry) => {
                            entry.insert(recorded(value, true));
                        }
                    }
                }
                changes.insert(key, Change::AllProperties(values));
            }
        }
    }

    /// Record a change to `interface` of the object at `path`. `change` makes it for each record,
    /// out of the change that the record has so far.
    fn record<F>(&self, path: &ObjectPath<'_>, interface: &InterfaceName<'static>, change: F)
    where
        F: Fn(Option<Change>) -> Change,
    {
        for record in self.all() {
            if record.scope.contains(path, interface) {
                let mut changes = record.lock();
                let key = key(path, interface);
                let change = change(changes.remove(&key));
                changes.insert(key, change);
            }
        }
    }

    /// The records of all messages in the making.
    fn all(&self) -> Vec<Arc<Record>> {
        self.lock().iter().filter_map(Weak::upgrade).collect()
    }

    /// The records, without those of messages that are no longer in the making.
    fn lock(&self) -> MutexGuard<'_, Vec<Weak<Record>>> {
        let mut records = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        records.retain(|record| record.strong_count() > 0);

        records
    }
}

/// What a message is about.
#[derive(Debug)]
pub(super) enum Scope {
    /// Interfaces of the object at a path.
    Interfaces(OwnedObjectPath, Vec<InterfaceName<'static>>),
    /// All objects below a path.
    Below(OwnedObjectPath),
}

impl Scope {
    fn contains(&self, path: &ObjectPath<'_>, interface: &InterfaceName<'_>) -> bool {
        match self {
            Self::Interfaces(own, interfaces) => {
                path.as_str() == own.as_str() && interfaces.contains(interface)
            }
            Self::Below(top) => path
                .strip_prefix(top.trim_end_matches('/'))
                .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1),
        }
    }
}

/// The changes to some objects since the record started.
#[derive(Debug)]
pub(super) struct Record {
    scope: Scope,
    changes: Mutex<HashMap<Key, Change>>,
}

impl Record {
    /// Forget what other messages told so far about the properties of an interface. The message is
    /// about to read these. What it reads is at least as new.
    ///
    /// This doesn't forget that an interface was added. That one can have taken the place of the
    /// one that the message is about to read.
    pub fn forget_changes(&self, path: &ObjectPath<'_>, interface: &InterfaceName<'_>) {
        let mut changes = self.lock();
        let key = key(path, interface);
        if matches!(
            changes.get(&key),
            Some(Change::AllProperties(_) | Change::SomeProperties(_))
        ) {
            changes.remove(&key);
        }
    }

    /// Make the recorded changes to `objects`, and forget them. This returns the interfaces whose
    /// properties the message still has to read, and leaves out the values that can be out of date.
    ///
    /// `objects` has to be from when the record started, and its properties from later.
    pub fn apply_to(&self, objects: &mut ManagedObjects) -> HashSet<Key> {
        let changes = mem::take(&mut *self.lock());
        let mut outdated = HashSet::new();
        for (key, change) in changes {
            let (path, interface) = &key;
            let object = objects.entry(path.clone()).or_default();
            let (values, read) = match change {
                Change::Added(values) => {
                    // What was read can be from an interface that this one took the place of.
                    object.insert(interface.clone(), HashMap::new());
                    let Some(values) = values else {
                        outdated.insert(key);

                        continue;
                    };

                    (values, None)
                }
                Change::AllProperties(values) => {
                    (values, object.insert(interface.clone(), HashMap::new()))
                }
                Change::SomeProperties(values) => (values, None),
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
            if let Some(read) = read
                && read != *properties
            {
                // Which values are newer isn't known. A property can change without a signal.
                properties.retain(|name, value| read.get(name) == Some(value));
                is_outdated = true;
            }
            if is_outdated {
                outdated.insert(key);
            }
        }

        outdated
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
    /// properties since, they are these. Otherwise the message has to read them.
    Added(Option<Values>),
    /// Another message told these properties of it. What the message read itself can be newer.
    AllProperties(Values),
    /// These properties of it changed.
    SomeProperties(Values),
    /// It was removed.
    Removed,
}

impl Change {
    /// The values that other messages told, if any.
    fn values(&mut self) -> Option<&mut Values> {
        match self {
            Self::Added(values) => values.as_mut(),
            Self::AllProperties(values) | Self::SomeProperties(values) => Some(values),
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
