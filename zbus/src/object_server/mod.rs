//! The object server API.

use std::{
    any::TypeId,
    marker::PhantomData,
    sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard},
};
use tracing::{Instrument, debug, instrument, trace, trace_span};

use zbus_names::InterfaceName;
use zvariant::{ObjectPath, OwnedObjectPath, Value};

use crate::{
    Connection, Error, Result, async_lock,
    connection::WeakConnection,
    fdo,
    fdo::ObjectManager,
    message::{Header, Message},
};

mod interface;
pub(crate) use interface::ArcInterface;
#[allow(deprecated)]
pub use interface::DispatchResult;
pub use interface::{DispatchResult2, Interface, InterfaceDeref, InterfaceDerefMut, InterfaceRef};

mod signal_emitter;
pub use signal_emitter::SignalEmitter;
#[deprecated(since = "5.0.0", note = "Please use `SignalEmitter` instead.")]
pub type SignalContext<'s> = SignalEmitter<'s>;

mod dispatch_notifier;
pub use dispatch_notifier::ResponseDispatchNotifier;

mod node;
use node::ManagedObject;
pub(crate) use node::Node;

mod managed_objects;
pub(crate) use managed_objects::ManagedObjectsReply;

mod records;
use records::{Records, Scope};

/// An object server, holding server-side D-Bus objects & interfaces.
///
/// Object servers hold interfaces on various object paths, and expose them over D-Bus.
///
/// All object paths will have the standard interfaces implemented on your behalf, such as
/// `org.freedesktop.DBus.Introspectable` or `org.freedesktop.DBus.Properties`.
///
/// # Example
///
/// This example exposes the `org.myiface.Example.Quit` method on the `/org/zbus/path`
/// path.
///
/// ```no_run
/// # use std::error::Error;
/// use zbus::{Connection, interface};
/// use event_listener::Event;
/// # use async_io::block_on;
///
/// struct Example {
///     // Interfaces are owned by the ObjectServer. They can have
///     // `&mut self` methods.
///     quit_event: Event,
/// }
///
/// impl Example {
///     fn new(quit_event: Event) -> Self {
///         Self { quit_event }
///     }
/// }
///
/// #[interface(name = "org.myiface.Example")]
/// impl Example {
///     // This will be the "Quit" D-Bus method.
///     async fn quit(&mut self) {
///         self.quit_event.notify(1);
///     }
///
///     // See `interface` documentation to learn
///     // how to expose properties & signals as well.
/// }
///
/// # block_on(async {
/// let connection = Connection::session().await?;
///
/// let quit_event = Event::new();
/// let quit_listener = quit_event.listen();
/// let interface = Example::new(quit_event);
/// connection
///     .object_server()
///     .at("/org/zbus/path", interface)
///     .await?;
///
/// quit_listener.await;
/// # Ok::<_, Box<dyn Error + Send + Sync>>(())
/// # })?;
/// # Ok::<_, Box<dyn Error + Send + Sync>>(())
/// ```
#[derive(Debug, Clone)]
pub struct ObjectServer {
    conn: WeakConnection,
    root: Arc<RwLock<Node>>,
    /// Locked during each [turn](Self::turn).
    turns: Arc<async_lock::Mutex<()>>,
    records: Arc<Records>,
}

impl ObjectServer {
    /// Create a new D-Bus `ObjectServer`.
    pub(crate) fn new(conn: &Connection) -> Self {
        Self {
            conn: conn.into(),
            root: Arc::new(RwLock::new(Node::new(
                "/".try_into().expect("zvariant bug"),
            ))),
            turns: Arc::default(),
            records: Arc::default(),
        }
    }

    /// Register a D-Bus [`Interface`] at a given path (see the example above).
    ///
    /// Typically you'd want your interfaces to be registered immediately after the associated
    /// connection is established and therefore use [`zbus::connection::Builder::serve_at`] instead.
    /// However, there are situations where you'd need to register interfaces dynamically and that's
    /// where this method becomes useful.
    ///
    /// If the interface already exists at this path, returns false.
    ///
    /// # Deadlocks
    ///
    /// It is fine to call this method from within an interface method, property getter or property
    /// setter (e.g. to register a child or sibling object on demand), including from a `&mut self`
    /// one. There is one exception: an [`ObjectManager`] that has to announce interfaces because of
    /// the call. It announces them along with their properties. So this method then waits for each
    /// of these interfaces. They can be:
    ///
    /// * The new interface.
    /// * If the new interface is an `ObjectManager` itself, every interface of the objects below
    ///   `path`.
    ///
    /// An interface can **deadlock** if it makes such a call itself, in either of these cases:
    ///
    /// * The interface is one of those that have to be announced.
    /// * One of those waits for the interface, directly or through others. For example, a method or
    ///   property getter can do so with [`InterfaceRef::get`].
    ///
    /// A task counts as a method of an interface here while it has the result of
    /// [`InterfaceRef::get`] or [`InterfaceRef::get_mut`] on that interface.
    ///
    /// Registering the `ObjectManager` up front (typically at connection set-up) avoids most of
    /// this. An interface can make all of these calls if its methods and property setters all take
    /// `&self`, and nothing calls [`InterfaceRef::get_mut`] on it. It then has to keep the state
    /// that it changes behind interior mutability. If it uses a lock for that, it must not hold it
    /// during such a call.
    pub async fn at<'p, P, I>(&self, path: P, iface: I) -> Result<bool>
    where
        I: Interface,
        P: TryInto<ObjectPath<'p>>,
        P::Error: Into<Error>,
    {
        self.add_arc_interface(path, I::name(), ArcInterface::new(iface))
            .await
    }

    pub(crate) async fn add_arc_interface<'p, P>(
        &self,
        path: P,
        name: InterfaceName<'static>,
        arc_iface: ArcInterface,
    ) -> Result<bool>
    where
        P: TryInto<ObjectPath<'p>>,
        P::Error: Into<Error>,
    {
        let path = path.try_into().map_err(Into::into)?;
        // This keeps the connection while it waits for its turn. The signals need it.
        let connection = self.conn.upgrade();
        let (manager, instance, objects) = {
            let _turn = self.turn().await;
            let mut root = self.root_mut();
            let (node, manager_path) = root.get_child_mut(&path, true);
            let manager_path = manager_path.map(OwnedObjectPath::from);
            let node = node.unwrap();
            let added = node.add_arc_interface(name.clone(), arc_iface.clone());
            if !added {
                // The nodes on the path may have been auto-created just now for this very
                // registration; remove the ones that nothing else needs.
                root.remove_node(&path);
                return Ok(false);
            }
            if name == ObjectManager::name() {
                // Just added an object manager. Need to signal all managed objects under it.
                (path.into(), Some(arc_iface), node.objects_below())
            } else if let Some(manager_path) = manager_path {
                // It's there, even if sending the signal fails or is cancelled.
                self.records.interface_added(&path, &name);
                let manager = root.interface_at(&manager_path, &ObjectManager::name());
                let object = ManagedObject {
                    path: path.into(),
                    interfaces: vec![(name, arc_iface)],
                };
                (manager_path, manager, vec![object])
            } else {
                return Ok(true);
            }
        };
        let connection = connection.as_ref().expect(NO_CONNECTION);
        for object in objects {
            self.emit_interfaces_added(connection, &manager, &instance, object)
                .await?;
        }

        Ok(true)
    }

    /// Unregister a D-Bus [`Interface`] at a given path.
    ///
    /// If there are no more interfaces or children left at that path, destroys the object as
    /// well, along with any ancestor objects that are thereby left without interfaces or
    /// children of their own. The root object is never destroyed. Returns whether the object
    /// was destroyed.
    pub async fn remove<'p, I, P>(&self, path: P) -> Result<bool>
    where
        I: Interface,
        P: TryInto<ObjectPath<'p>>,
        P::Error: Into<Error>,
    {
        self.remove_named(path, I::name()).await
    }

    /// Unregister a D-Bus [`Interface`] at a given path, using its name.
    ///
    /// If there are no more interfaces or children left at that path, destroys the object as
    /// well, along with any ancestor objects that are thereby left without interfaces or
    /// children of their own. The root object is never destroyed. Returns whether the object
    /// was destroyed.
    pub async fn remove_named<'p, P>(
        &self,
        path: P,
        interface_name: InterfaceName<'static>,
    ) -> Result<bool>
    where
        P: TryInto<ObjectPath<'p>>,
        P::Error: Into<Error>,
    {
        let path = path.try_into().map_err(Into::into)?;
        // This keeps the connection while it waits for its turn. The signal needs it.
        let connection = self.conn.upgrade();
        // This is dropped after the turn. The `Drop` of an interface can do anything.
        let _removed;
        let _turn = self.turn().await;
        let (destroyed, manager_path) = {
            let mut root = self.root_mut();
            let (node, manager_path) = root.get_child_mut(&path, false);
            let manager_path = manager_path.map(ObjectPath::into_owned);
            let node = node.ok_or(Error::InterfaceNotFound)?;
            _removed = node
                .remove_interface(&interface_name)
                .ok_or(Error::InterfaceNotFound)?;

            // Prune before emitting the (fallible) signal, so that an emission failure can't leave
            // empty nodes behind.
            (root.remove_node(&path), manager_path)
        };
        if let Some(manager_path) = manager_path {
            // It's gone, even if sending the signal fails or is cancelled.
            self.records.interface_removed(&path, &interface_name);
            let connection = connection.as_ref().expect(NO_CONNECTION);
            let ctxt = SignalEmitter::new(connection, manager_path)?;
            ObjectManager::interfaces_removed(&ctxt, path.clone(), (&[interface_name]).into())
                .await?;
        }
        Ok(destroyed)
    }

    /// Emit an `InterfacesAdded` signal for an object from `instance`, the `ObjectManager` at
    /// `manager`.
    ///
    /// This has to wait for the interfaces, to read their properties. They can be unregistered
    /// meanwhile, and so can the `ObjectManager`. The signal is only about what is still there.
    /// Nothing in it is older than what the signals before it tell.
    async fn emit_interfaces_added(
        &self,
        connection: &Connection,
        manager: &OwnedObjectPath,
        instance: &Option<ArcInterface>,
        ManagedObject { path, interfaces }: ManagedObject,
    ) -> Result<()> {
        let names = interfaces.iter().map(|(name, _)| name.clone()).collect();
        let record = self.records.start(Scope::Interfaces(path.clone(), names));
        let listed = vec![ManagedObject {
            path: path.clone(),
            interfaces: interfaces.clone(),
        }];
        // Another interface can have taken the place of one of these. Whoever waits for this signal
        // to be sent can hold that one.
        let can_wait = |iface: &ArcInterface| interfaces.iter().any(|(_, own)| own == iface);
        let (mut objects, is_complete, _turn) = self
            .read_objects(listed, record, connection, can_wait)
            .await?;
        let mut properties = objects.remove(&path).unwrap_or_default();
        let served: Vec<_> = {
            let root = self.root();
            if root.interface_at(manager, &ObjectManager::name()) != *instance
                || root.get_child(&path).is_none()
            {
                return Ok(());
            }

            // This only borrows the interfaces. These references to them can be the last ones, and
            // the `Drop` of an interface can do anything. So they are dropped after the turn.
            interfaces
                .iter()
                .filter(|(name, iface)| root.interface_at(&path, name).as_ref() == Some(iface))
                .filter_map(|(name, _)| Some((name.clone(), properties.remove(name)?)))
                .collect()
        };
        // A new `ObjectManager` also reports the objects that had no interfaces to begin with.
        if served.is_empty() && !interfaces.is_empty() {
            return Ok(());
        }
        let added = served
            .iter()
            .map(|(name, props)| {
                let props = props
                    .iter()
                    .map(|(k, v)| Ok((k.as_str(), Value::try_from(v)?)))
                    .collect::<Result<_>>()?;
                Ok((name.clone(), props))
            })
            .collect::<Result<_>>()?;
        let emitter = SignalEmitter::new(connection, manager)?;
        let record_signal = |has_all: bool| {
            for (name, properties) in &served {
                let properties = has_all.then_some(properties);
                self.records.interface_reported(&path, name, properties);
            }
        };
        record_signal(false);
        ObjectManager::interfaces_added(&emitter, path.as_ref(), added).await?;
        record_signal(is_complete);

        Ok(())
    }

    /// Get the interface at the given path.
    ///
    /// # Errors
    ///
    /// If the interface is not registered at the given path, an `Error::InterfaceNotFound` error is
    /// returned.
    ///
    /// # Examples
    ///
    /// The typical use of this is property changes outside of a dispatched handler:
    ///
    /// ```no_run
    /// # use std::error::Error;
    /// # use zbus::{Connection, interface};
    /// # use async_io::block_on;
    /// #
    /// struct MyIface(u32);
    ///
    /// #[interface(name = "org.myiface.MyIface")]
    /// impl MyIface {
    ///      #[zbus(property)]
    ///      async fn count(&self) -> u32 {
    ///          self.0
    ///      }
    /// }
    ///
    /// # block_on(async {
    /// # let connection = Connection::session().await?;
    /// #
    /// # let path = "/org/zbus/path";
    /// # connection.object_server().at(path, MyIface(0)).await?;
    /// let iface_ref = connection
    ///     .object_server()
    ///     .interface::<_, MyIface>(path).await?;
    /// let mut iface = iface_ref.get_mut().await;
    /// iface.0 = 42;
    /// iface.count_changed(iface_ref.signal_emitter()).await?;
    /// # Ok::<_, Box<dyn Error + Send + Sync>>(())
    /// # })?;
    /// #
    /// # Ok::<_, Box<dyn Error + Send + Sync>>(())
    /// ```
    pub async fn interface<'p, P, I>(&self, path: P) -> Result<InterfaceRef<I>>
    where
        I: Interface,
        P: TryInto<ObjectPath<'p>>,
        P::Error: Into<Error>,
    {
        let path = path.try_into().map_err(Into::into)?;
        let iface = self
            .interface_at(&path, &I::name())
            .map_err(|_| Error::InterfaceNotFound)?;

        // Ensure what we return can later be dowcasted safely.
        if iface.type_id != TypeId::of::<I>() {
            return Err(Error::InterfaceNotFound);
        }

        let conn = self.connection();
        // SAFETY: We know that there is a valid path on the node as we already converted w/o error.
        let emitter = SignalEmitter::new(&conn, path).unwrap().into_owned();

        Ok(InterfaceRef {
            emitter,
            lock: iface.instance,
            phantom: PhantomData,
        })
    }

    async fn dispatch_call_to_iface(
        &self,
        iface: Arc<async_lock::RwLock<dyn Interface>>,
        connection: &Connection,
        msg: &Message,
        hdr: &Header<'_>,
    ) -> fdo::Result<()> {
        let member = hdr
            .member()
            .ok_or_else(|| fdo::Error::Failed("Missing member".into()))?;
        let iface_name = hdr
            .interface()
            .ok_or_else(|| fdo::Error::Failed("Missing interface".into()))?;

        trace!("acquiring read lock on interface `{}`", iface_name);
        let read_lock = iface.read().await;
        trace!("acquired read lock on interface `{}`", iface_name);
        match read_lock.call(self, connection, msg, member.as_ref()) {
            DispatchResult2::NotFound => {
                return Err(fdo::Error::UnknownMethod(format!(
                    "Unknown method '{member}'"
                )));
            }
            DispatchResult2::Async(f) => {
                return f.await;
            }
            DispatchResult2::RequiresMut => {}
        }
        drop(read_lock);
        trace!("acquiring write lock on interface `{}`", iface_name);
        let mut write_lock = iface.write().await;
        trace!("acquired write lock on interface `{}`", iface_name);
        match write_lock.call_mut(self, connection, msg, member.as_ref()) {
            DispatchResult2::NotFound => {}
            DispatchResult2::RequiresMut => {}
            DispatchResult2::Async(f) => {
                return f.await;
            }
        }
        drop(write_lock);
        Err(fdo::Error::UnknownMethod(format!(
            "Unknown method '{member}'"
        )))
    }

    async fn dispatch_method_call_try(
        &self,
        connection: &Connection,
        msg: &Message,
        hdr: &Header<'_>,
    ) -> fdo::Result<()> {
        let path = hdr
            .path()
            .ok_or_else(|| fdo::Error::Failed("Missing object path".into()))?;
        let iface_name = hdr
            .interface()
            // TODO: In the absence of an INTERFACE field, if two or more interfaces on the same
            // object have a method with the same name, it is undefined which of those
            // methods will be invoked. Implementations may choose to either return an
            // error, or deliver the message as though it had an arbitrary one of those
            // interfaces.
            .ok_or_else(|| fdo::Error::Failed("Missing interface".into()))?;
        // Check that the message has a member before spawning.
        // Note that an unknown member will still spawn a task. We should instead gather
        // all the details for the call before spawning.
        // See also https://github.com/z-galaxy/zbus/issues/674 for future of Interface.
        let _ = hdr
            .member()
            .ok_or_else(|| fdo::Error::Failed("Missing member".into()))?;

        let (iface, with_spawn) = {
            // D-Bus spec: org.freedesktop.DBus.Peer interface works on ANY path, even unregistered
            // ones. See: https://dbus.freedesktop.org/doc/dbus-specification.html#standard-interfaces-peer
            // Switch the path to "/" for Peer interface calls.
            let path = if *iface_name == fdo::Peer::name() {
                ObjectPath::from_static_str_unchecked("/")
            } else {
                path.clone()
            };

            let iface = self.interface_at(&path, iface_name)?;
            (iface.instance, iface.spawn_tasks_for_methods)
        };

        if with_spawn {
            let executor = connection.executor().clone();
            let task_name = format!("`{msg}` method dispatcher");
            let connection = connection.clone();
            let msg = msg.clone();
            executor
                .spawn(
                    async move {
                        let server = connection.object_server();
                        let hdr = msg.header();
                        if let Err(e) = server
                            .dispatch_call_to_iface(iface, &connection, &msg, &hdr)
                            .await
                        {
                            // When not spawning a task, this error is handled by the caller.
                            debug!("Returning error: {}", e);
                            if let Err(e) = connection.reply_dbus_error(&hdr, e).await {
                                debug!(
                                    "Error dispatching message. Message: {:?}, error: {:?}",
                                    msg, e
                                );
                            }
                        }
                    }
                    .instrument(trace_span!("{}", task_name)),
                    &task_name,
                )
                .detach();
            Ok(())
        } else {
            self.dispatch_call_to_iface(iface, connection, msg, hdr)
                .await
        }
    }

    /// Dispatch an incoming message to a registered interface.
    ///
    /// The object server will handle the message by:
    ///
    /// - looking up the called object path & interface,
    ///
    /// - calling the associated method if one exists,
    ///
    /// - returning a message (responding to the caller with either a return or error message) to
    ///   the caller through the associated server connection.
    ///
    /// Returns an error if the message is malformed.
    #[instrument(skip(self))]
    pub(crate) async fn dispatch_call(&self, msg: &Message, hdr: &Header<'_>) -> Result<()> {
        let conn = self.connection();

        if let Err(e) = self.dispatch_method_call_try(&conn, msg, hdr).await {
            debug!("Returning error: {}", e);
            conn.reply_dbus_error(hdr, e).await?;
        }
        trace!("Handled: {}", msg);

        Ok(())
    }

    /// The interface that serves `path` as `name`, or the error of a call to it if there is none.
    ///
    /// The interface can be unregistered or replaced before the caller uses it.
    pub(crate) fn interface_at(
        &self,
        path: &ObjectPath<'_>,
        name: &InterfaceName<'_>,
    ) -> fdo::Result<ArcInterface> {
        let root = self.root();
        let node = root
            .get_child(path)
            .ok_or_else(|| fdo::Error::UnknownObject(format!("Unknown object '{path}'")))?;

        node.interface_lock(name.as_ref())
            .ok_or_else(|| fdo::Error::UnknownInterface(format!("Unknown interface '{name}'")))
    }

    /// Wait for a turn to change the object tree, or to send a message about objects.
    ///
    /// These messages are the `PropertiesChanged` signals, the signals of an `ObjectManager`, and
    /// the replies to `GetManagedObjects` calls. The turn of a message has to last until it's sent.
    /// So the tree stays the same between the time that a message is put together, and the time
    /// that it's sent. No other such message is sent meanwhile either.
    ///
    /// Whoever holds an interface can wait for a turn, such as a method that registers an object.
    /// So nobody may wait for an interface during their turn. Nor may they drop the last reference
    /// to one, because the `Drop` of an interface can do anything.
    async fn turn(&self) -> Turn {
        async_lock::lock_owned(&self.turns).await
    }

    /// The object tree, locked for a lookup.
    ///
    /// This lock blocks the thread of whoever else needs the tree. So nobody may wait for anything
    /// while they hold it, nor run a method, getter, setter or `Drop` of an interface.
    pub(crate) fn root(&self) -> RwLockReadGuard<'_, Node> {
        self.root.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// The object tree, locked for a change. This is for whoever has a [turn](Self::turn).
    ///
    /// The same rules apply as for [`root`](Self::root).
    fn root_mut(&self) -> RwLockWriteGuard<'_, Node> {
        self.root.write().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn connection(&self) -> Connection {
        self.conn.upgrade().expect(NO_CONNECTION)
    }
}

/// A turn to change the object tree, or to send a message about objects (see
/// [`ObjectServer::turn`]).
type Turn = async_lock::OwnedMutexGuard<()>;

/// What a panic says if the connection is gone when an [`ObjectServer`] needs it.
const NO_CONNECTION: &str = "ObjectServer can't exist w/o an associated Connection";

#[cfg(feature = "blocking-api")]
impl From<crate::blocking::ObjectServer> for ObjectServer {
    fn from(server: crate::blocking::ObjectServer) -> Self {
        server.into_inner()
    }
}

#[cfg(all(test, feature = "p2p"))]
mod tests;
