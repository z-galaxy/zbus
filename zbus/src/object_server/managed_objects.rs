//! What messages tell about the objects of an `ObjectManager`, such as the replies to
//! `GetManagedObjects` calls.

use std::sync::Arc;

use serde::Serialize;
use zvariant::{ObjectPath, Signature, Type};

use super::{
    ArcInterface, Interface, ObjectServer, SignalEmitter, Turn,
    node::{ManagedObject, Node},
    records::{Record, Scope},
};
use crate::{
    Connection,
    fdo::{self, ManagedObjects, ObjectManager},
};

impl ObjectServer {
    /// The reply to a `GetManagedObjects` call to the `ObjectManager` at `path`.
    ///
    /// This has to wait for interfaces, to read their properties. The objects can change meanwhile.
    /// Nothing in the reply is older than what the signals before it tell. Each value was read
    /// during the call, or is that of a signal that was made during the call.
    pub(crate) async fn managed_objects(
        &self,
        path: &ObjectPath<'_>,
        connection: &Connection,
    ) -> fdo::Result<ManagedObjectsReply> {
        let unknown_interface = || {
            fdo::Error::UnknownInterface(format!("Unknown interface '{}'", ObjectManager::name()))
        };
        let (manager, listed, record) = {
            let root = self.root();
            let listed = root
                .get_child(path)
                .map(Node::objects_below)
                .ok_or_else(|| fdo::Error::UnknownObject(format!("Unknown object '{path}'")))?;
            let manager = root
                .interface_at(path, &ObjectManager::name())
                .ok_or_else(unknown_interface)?;
            let scope = Scope::Below(path.to_owned().into());

            (manager, listed, self.records.start(scope))
        };
        let (mut objects, _, turn) = self
            .read_objects(listed, record, connection, |_| true)
            .await?;
        {
            let root = self.root();
            // If the `ObjectManager` went away meanwhile, there can be changes that it didn't
            // signal.
            if root.interface_at(path, &ObjectManager::name()).as_ref() != Some(&manager) {
                return Err(unknown_interface());
            }
            // The reply has all objects that are there. The record lacks those without interfaces,
            // such as the parents of others.
            objects.retain(|_, interfaces| !interfaces.is_empty());
            for path in root.get_child(path).into_iter().flat_map(Node::paths_below) {
                objects.entry(path.clone()).or_default();
            }
        }
        self.records.managed_objects(&objects);

        Ok(ManagedObjectsReply {
            objects,
            _turn: turn,
        })
    }

    /// Read the properties of `listed`, for the message that `record` is for.
    ///
    /// This returns the objects, whether they have all of their properties, and the turn of the
    /// message. Nothing in the objects is older than what the signals before that turn tell. If a
    /// property can be out of date by then, this lets go of the turn, and reads the properties of
    /// the interface again. It only does so for the interfaces for which `can_wait` returns `true`.
    pub(super) async fn read_objects<F>(
        &self,
        mut listed: Vec<ManagedObject>,
        record: Arc<Record>,
        connection: &Connection,
        can_wait: F,
    ) -> fdo::Result<(ManagedObjects, bool, Turn)>
    where
        F: Fn(&ArcInterface) -> bool,
    {
        let mut objects = ManagedObjects::with_capacity(listed.len());
        let mut reads = 1;
        loop {
            for ManagedObject { path, interfaces } in listed {
                let emitter = SignalEmitter::new(connection, path.clone())?;
                let object = objects.entry(path.clone()).or_default();
                for (name, iface) in interfaces {
                    let iface = iface.instance.read().await;
                    record.forget_changes(&path, &name);
                    let properties = iface.get_all(self, connection, None, &emitter).await?;
                    object.insert(name.into(), properties);
                }
            }

            let turn = self.turn().await;
            let outdated = record.apply_to(&mut objects);
            listed = {
                let root = self.root();

                outdated
                    .into_iter()
                    .filter_map(|(path, name)| {
                        let iface = root.interface_at(&path, &name)?;

                        can_wait(&iface).then(|| ManagedObject {
                            path,
                            interfaces: vec![(name.into_inner(), iface)],
                        })
                    })
                    .collect()
            };
            let is_complete = listed.is_empty();
            if is_complete || reads == MAX_READS {
                return Ok((objects, is_complete, turn));
            }
            reads += 1;
        }
    }
}

/// How many rounds a message reads properties in at most. After the last round, the message leaves
/// out the properties that can be out of date, and those that it hasn't read yet. Without a
/// maximum, a program that keeps invalidating a property or adding objects would keep the message
/// from being sent.
const MAX_READS: usize = 10;

/// The reply to a `GetManagedObjects` call.
///
/// This keeps the turn of the reply until it's dropped. That is once the reply is sent.
#[derive(Serialize)]
#[serde(transparent)]
pub(crate) struct ManagedObjectsReply {
    objects: ManagedObjects,
    #[serde(skip)]
    _turn: Turn,
}

impl Type for ManagedObjectsReply {
    const SIGNATURE: &'static Signature = ManagedObjects::SIGNATURE;
}
