//! The replies to `GetManagedObjects` calls.

use std::sync::Arc;

use serde::Serialize;
use zvariant::{ObjectPath, Signature, Type};

use super::{
    Interface, ObjectServer, SignalEmitter, Turn,
    node::{ManagedObject, Node},
    records::Record,
};
use crate::{
    Connection,
    async_lock::RwLockReadGuard,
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
            let root = self.root().read().await;
            let listed = root
                .get_child(path)
                .map(Node::objects_below)
                .ok_or_else(|| fdo::Error::UnknownObject(format!("Unknown object '{path}'")))?;
            let manager = root
                .interface_at(path, &ObjectManager::name())
                .ok_or_else(unknown_interface)?;

            (manager, listed, self.records.start(path))
        };
        let (mut objects, root, turn) = self.read_objects(listed, record, connection).await?;
        // If the `ObjectManager` went away meanwhile, there can be changes that it didn't signal.
        if root.interface_at(path, &ObjectManager::name()) != Some(manager) {
            return Err(unknown_interface());
        }
        // The reply has all objects that are there. The record lacks those without interfaces, such
        // as the parents of others.
        objects.retain(|_, interfaces| !interfaces.is_empty());
        for path in root.get_child(path).into_iter().flat_map(Node::paths_below) {
            objects.entry(path.clone()).or_default();
        }

        Ok(ManagedObjectsReply {
            objects,
            _turn: turn,
        })
    }

    /// Read the properties of `listed`, for the reply that `record` is for.
    ///
    /// This returns the objects along with the lock of the tree, and the turn of the reply. Nothing
    /// in the objects is older than what the signals before that turn tell. If a property can be
    /// out of date by then, this lets go of both, and reads the properties of the interface again.
    async fn read_objects(
        &self,
        mut listed: Vec<ManagedObject>,
        record: Arc<Record>,
        connection: &Connection,
    ) -> fdo::Result<(ManagedObjects, RwLockReadGuard<'_, Node>, Turn)> {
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

            let root = self.root().read().await;
            let turn = self.turn().await;
            listed = record
                .apply_to(&mut objects)
                .into_iter()
                .filter_map(|(path, name)| {
                    let iface = root.interface_at(&path, &name)?;

                    Some(ManagedObject {
                        path,
                        interfaces: vec![(name.into_inner(), iface)],
                    })
                })
                .collect();
            if listed.is_empty() || reads == MAX_READS {
                return Ok((objects, root, turn));
            }
            reads += 1;
        }
    }
}

/// How many rounds a reply reads properties in at most. After the last round, the reply leaves out
/// the properties that can be out of date, and those that it hasn't read yet. Without a maximum, a
/// program that keeps invalidating a property would keep the reply from being sent.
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
