//! The object server API.

use std::{any::TypeId, marker::PhantomData, sync::Arc};
use tracing::{Instrument, debug, instrument, trace, trace_span};

use zbus_names::InterfaceName;
use zvariant::{ObjectPath, OwnedObjectPath, Value};

use crate::{
    Connection, Error, Result,
    async_lock::{self, RwLock},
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

    pub(crate) fn root(&self) -> &RwLock<Node> {
        &self.root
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
    /// It is fine to call this method from within an interface method (e.g. to register a child or
    /// sibling object on demand), including from a `&mut self` method. There is however one
    /// exception: registering an [`ObjectManager`] at an ancestor of the currently-executing
    /// interface from within one of its `&mut self` methods will **deadlock**.
    ///
    /// This is because adding an `ObjectManager` reads the properties of every object under it (to
    /// emit the initial `InterfacesAdded` signals), which requires a shared lock on each of those
    /// interfaces — including the calling one, whose exclusive lock is held for the duration of the
    /// `&mut self` method. Registering the `ObjectManager` up front (typically at connection
    /// set-up), or from a `&self` method, avoids this.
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
        let (manager, instance, objects) = {
            let mut root = self.root().write().await;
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
        let connection = self.connection();
        for object in objects {
            self.emit_interfaces_added(&connection, &manager, &instance, object)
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
        // This is dropped after the tree is unlocked. The `Drop` of an interface can do anything.
        let _removed;
        let mut root = self.root.write().await;
        let (node, manager_path) = root.get_child_mut(&path, false);
        let manager_path = manager_path.map(ObjectPath::into_owned);
        let node = node.ok_or(Error::InterfaceNotFound)?;
        _removed = node
            .remove_interface(&interface_name)
            .ok_or(Error::InterfaceNotFound)?;
        // Prune before emitting the (fallible) signal, so that an emission failure can't leave
        // empty nodes behind.
        let destroyed = root.remove_node(&path);
        if let Some(manager_path) = manager_path {
            // It's gone, even if sending the signal fails or is cancelled.
            self.records.interface_removed(&path, &interface_name);
            let ctxt = SignalEmitter::new(&self.connection(), manager_path)?;
            let _turn = self.turn().await;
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
        // The tree stays locked until the signal is sent. So whatever is recorded about a later
        // removal comes after what is recorded about this signal.
        let (mut objects, is_complete, root, _turn) = self
            .read_objects(listed, record, connection, can_wait)
            .await?;
        if root.interface_at(manager, &ObjectManager::name()) != *instance
            || root.get_child(&path).is_none()
        {
            return Ok(());
        }
        let mut properties = objects.remove(&path).unwrap_or_default();
        // This only borrows the interfaces. These references to them can be the last ones, and the
        // `Drop` of an interface can do anything. So they are dropped after the tree is unlocked.
        let served: Vec<_> = interfaces
            .iter()
            .filter(|(name, iface)| root.interface_at(&path, name).as_ref() == Some(iface))
            .filter_map(|(name, _)| Some((name.clone(), properties.remove(name)?)))
            .collect();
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
            .root()
            .read()
            .await
            .interface_at(&path, &I::name())
            .ok_or(Error::InterfaceNotFound)?;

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
        iface: Arc<RwLock<dyn Interface>>,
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

        // Ensure the root lock isn't held while dispatching the message. That
        // way, the object server can be mutated during that time.
        let (iface, with_spawn) = {
            let root = self.root.read().await;

            // D-Bus spec: org.freedesktop.DBus.Peer interface works on ANY path, even unregistered
            // ones. See: https://dbus.freedesktop.org/doc/dbus-specification.html#standard-interfaces-peer
            // Switch the path to "/" for Peer interface calls.
            let path = if *iface_name == fdo::Peer::name() {
                ObjectPath::from_static_str_unchecked("/")
            } else {
                path.clone()
            };

            let node = root
                .get_child(&path)
                .ok_or_else(|| fdo::Error::UnknownObject(format!("Unknown object '{path}'")))?;

            let iface = node.interface_lock(iface_name.as_ref()).ok_or_else(|| {
                fdo::Error::UnknownInterface(format!("Unknown interface '{iface_name}'"))
            })?;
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

    /// Wait for the turn of a message about objects.
    ///
    /// These messages are the `PropertiesChanged` signals, the signals of an `ObjectManager`, and
    /// the replies to `GetManagedObjects` calls. The turn of each has to last until it's sent. So
    /// none is sent between the time that a message takes the changes from its record, and the time
    /// that it's sent itself.
    ///
    /// Nobody may wait for an interface or for the object tree during their turn. Whoever holds one
    /// of these can wait for a turn.
    async fn turn(&self) -> Turn {
        async_lock::lock_owned(&self.turns).await
    }

    pub(crate) fn connection(&self) -> Connection {
        self.conn
            .upgrade()
            .expect("ObjectServer can't exist w/o an associated Connection")
    }
}

/// The turn of a message about objects (see [`ObjectServer::turn`]).
type Turn = async_lock::OwnedMutexGuard<()>;

#[cfg(feature = "blocking-api")]
impl From<crate::blocking::ObjectServer> for ObjectServer {
    fn from(server: crate::blocking::ObjectServer) -> Self {
        server.into_inner()
    }
}

#[cfg(all(test, feature = "p2p"))]
mod tests;
