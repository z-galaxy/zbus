//! The object server API.

use std::{
    any::TypeId,
    io,
    marker::PhantomData,
    sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, atomic::Ordering},
};

use crate::{
    BoxDBusError, Connection, Error, ObjectPath, OwnedObjectPath, Result,
    connection::WeakConnection,
    fdo,
    log::{Instrument, debug, trace, trace_span},
    message::{Flags, Header, Message},
    names::InterfaceName,
    runtime::locks,
};
#[cfg(feature = "object-manager")]
use crate::{Variant, fdo::ObjectManager};

mod interface;
pub(crate) use interface::ArcInterface;
pub use interface::{
    DispatchResult, Interface, InterfaceDeref, InterfaceDerefMut, InterfaceRef, IntoDBusError,
};
#[doc(hidden)]
pub use interface::{InterfaceState, introspect_doc_comment};

/// Deprecated alias of [`DispatchResult`].
#[deprecated(since = "6.0.0", note = "renamed to `DispatchResult`")]
pub type DispatchResult2<'a> = DispatchResult<'a>;

mod signal_emitter;
pub use signal_emitter::SignalEmitter;

mod dispatch_notifier;
pub use dispatch_notifier::{ResponseDispatchListener, ResponseDispatchNotifier};

#[cfg(all(target_os = "linux", feature = "handover"))]
mod calls;
#[cfg(all(target_os = "linux", feature = "handover"))]
pub(crate) use calls::{Calls, CallsSlot, UnderWay};

mod node;
#[cfg(feature = "object-manager")]
use node::{ManagedObject, ManagerSignal};
pub(crate) use node::{Node, Unknown};

#[cfg(feature = "object-manager")]
mod managed_objects;
#[cfg(feature = "object-manager")]
pub(crate) use managed_objects::ManagedObjectsReply;

#[cfg(feature = "object-manager")]
mod records;
#[cfg(feature = "object-manager")]
use records::{Records, Scope};

/// An object server, holding server-side D-Bus objects & interfaces.
///
/// Object servers hold interfaces on various object paths, and expose them over D-Bus.
///
/// All object paths will have the standard interfaces implemented on your behalf, such as
/// `org.freedesktop.DBus.Introspectable` or `org.freedesktop.DBus.Properties`.
///
/// A clone of an `ObjectServer` doesn't keep its [`Connection`] open.
/// [`Connection::graceful_shutdown`] doesn't wait for such a clone either. Once all references to
/// the connection are dropped, the methods that register, look up or unregister an interface fail
/// with an I/O error ([`Error::InputOutput`]) of kind
/// [`NotConnected`](io::ErrorKind::NotConnected).
///
/// # Example
///
/// This example exposes the `org.myiface.Example.Quit` method on the `/org/zbus/path`
/// path.
///
/// ```no_run
/// # use std::error::Error;
/// use zbus::{Connection, interface};
/// use zruntime::sync::Event;
/// # use zbus::block_on;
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
    turns: Arc<locks::Mutex<()>>,
    #[cfg(feature = "object-manager")]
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
            #[cfg(feature = "object-manager")]
            records: Arc::default(),
        }
    }

    /// Register a D-Bus [`Interface`] at a given path (see the example above).
    ///
    /// Typically you'd want your interfaces to be registered immediately after the associated
    /// connection is established and therefore use [`zbus::connection::Builder::serve_at`] instead,
    /// which also gets calls served from the very start (see [`Connection::object_server`]).
    /// However, there are situations where you'd need to register interfaces dynamically and that's
    /// where this method becomes useful.
    ///
    /// Returns `None` on success. If an interface of the same name already exists at this path,
    /// the object server is left untouched and the passed `iface` is handed back as `Some`, so
    /// the caller can retry (e.g. at a different path) without having to reconstruct it.
    ///
    /// # Deadlocks
    ///
    /// It is fine to call this method from within an interface method, property getter or property
    /// setter (e.g. to register a child or sibling object on demand), including from a `&mut self`
    /// one. There is one exception: an `fdo::ObjectManager` that has to announce interfaces because
    /// of the call. It announces them along with their properties. So this method then waits for
    /// each of these interfaces. They can be:
    ///
    /// * The new interface.
    /// * Any fallback at an ancestor of `path` (see [`ObjectServer::at_fallback`]).
    /// * If the new interface is an `ObjectManager` itself, every interface that serves an object
    ///   below `path`.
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
    /// [`ObjectServer::remove`] can deadlock in the same way. If a fallback takes the place of the
    /// interface that it unregisters, an `ObjectManager` has to announce the fallback.
    ///
    /// Registering the `ObjectManager` up front (typically at connection set-up) avoids most of
    /// this. An interface can make all of these calls if its methods and property setters all take
    /// `&self`, and nothing calls [`InterfaceRef::get_mut`] on it. It then has to keep the state
    /// that it changes behind interior mutability. If it uses a lock for that, it must not hold it
    /// during such a call.
    pub async fn at<'p, P, I>(&self, path: P, iface: I) -> Result<Option<I>>
    where
        I: Interface,
        P: TryInto<ObjectPath<'p>>,
        P::Error: Into<Error>,
    {
        self.register(path, iface, ArcInterface::new).await
    }

    /// Register a D-Bus [`Interface`] at a given path, and as a fallback for the paths below it.
    ///
    /// This serves objects that are not registered one by one, such as those with paths that are
    /// not known in advance, or that are only worth creating on demand. The interface serves
    /// `path` as one that [`ObjectServer::at`] registers would, as well as every path below it,
    /// unless that path has an interface of the same name of its own, or a closer ancestor of it
    /// has one registered as a fallback. A path that a fallback serves is an object even if
    /// nothing is registered at it, and it then has the standard interfaces as well.
    ///
    /// The same instance serves all those paths, so its methods learn which object a call is for
    /// from the path of the call. A method gets it from the header of the call, with a
    /// `#[zbus(header)]` argument. A property getter or setter gets it from a
    /// `#[zbus(signal_emitter)]` argument instead, as a getter has no header when it is not
    /// called for a D-Bus call. An interface can refuse a call for a path that it has no object
    /// for, with an error of its choice, such as [`fdo::Error::UnknownObject`]. Note that a
    /// `&mut self` method holds up the calls for all the paths while it runs, and that, under an
    /// `ObjectManager`, it cannot register the objects that the interface serves (see the
    /// deadlocks that [`ObjectServer::at`] describes). If an interface creates objects on demand,
    /// all its methods and property setters should therefore take `&self`, and nothing should call
    /// [`InterfaceRef::get_mut`] on it.
    ///
    /// The objects registered below `path` have the fallback as well: their introspection data
    /// lists it, and an `ObjectManager` reports it for them, with `InterfacesAdded` and
    /// `InterfacesRemoved` signals as registrations change what serves them. The paths with
    /// nothing registered at them are not enumerated though: they are not among the child nodes
    /// in the introspection data of their parents, nor among the objects that an `ObjectManager`
    /// reports. [`ObjectServer::interface`] gets the interface for any path that it serves, along
    /// with a [`SignalEmitter`] for that path.
    ///
    /// To unregister the interface, pass `path` to [`ObjectServer::remove`].
    ///
    /// Returns `None` on success. If an interface of the same name already exists at this path,
    /// registered as a fallback or not, the object server is left untouched and the passed
    /// `iface` is handed back as `Some`.
    ///
    /// # Example
    ///
    /// ```
    /// # use std::error::Error;
    /// use zbus::{Connection, fdo, interface, message::Header};
    ///
    /// /// The items at `/org/zbus/Items/<id>`.
    /// struct Items;
    ///
    /// #[interface(name = "org.zbus.Item")]
    /// impl Items {
    ///     /// The ID of the item that the call is for.
    ///     fn id(&self, #[zbus(header)] header: Header<'_>) -> fdo::Result<String> {
    ///         let path = header.path().map(|path| path.as_str()).unwrap_or_default();
    ///         match path.strip_prefix("/org/zbus/Items/") {
    ///             Some(id) if !id.contains('/') => Ok(id.to_string()),
    ///             _ => Err(fdo::Error::UnknownObject(format!("No item at '{path}'"))),
    ///         }
    ///     }
    /// }
    ///
    /// # zbus::block_on(async {
    /// let connection = Connection::session().await?;
    /// let object_server = connection.object_server();
    /// object_server.at_fallback("/org/zbus/Items", Items).await?;
    ///
    /// // Nothing is registered at this path, but the fallback serves it.
    /// let item = object_server
    ///     .interface::<_, Items>("/org/zbus/Items/42")
    ///     .await?;
    /// assert_eq!(item.signal_emitter().path().as_str(), "/org/zbus/Items/42");
    /// # Ok::<_, Box<dyn Error + Send + Sync>>(())
    /// # })?;
    /// # Ok::<_, Box<dyn Error + Send + Sync>>(())
    /// ```
    pub async fn at_fallback<'p, P, I>(&self, path: P, iface: I) -> Result<Option<I>>
    where
        I: Interface,
        P: TryInto<ObjectPath<'p>>,
        P::Error: Into<Error>,
    {
        self.register(path, iface, ArcInterface::new_fallback).await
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
        self.add_interface_with(path, name, || arc_iface).await
    }

    /// Register `iface` at `path`, as `wrap` wraps it, handing it back if the path already has
    /// an interface of the same name.
    async fn register<'p, P, I>(
        &self,
        path: P,
        iface: I,
        wrap: fn(I) -> ArcInterface,
    ) -> Result<Option<I>>
    where
        I: Interface,
        P: TryInto<ObjectPath<'p>>,
        P::Error: Into<Error>,
    {
        // `iface` is only moved into the object server once we know the slot is free, so that we
        // can hand it back to the caller otherwise.
        let mut iface = Some(iface);
        let added = self
            .add_interface_with(path, I::name(), || {
                wrap(iface.take().expect("closure is called at most once"))
            })
            .await?;

        Ok(if added { None } else { iface })
    }

    /// Register the interface produced by `make` at `path`, under `name`.
    ///
    /// `make` is only called if no interface with that name exists at the path yet. Returns
    /// whether the interface was added.
    async fn add_interface_with<'p, P, F>(
        &self,
        path: P,
        name: InterfaceName<'static>,
        make: F,
    ) -> Result<bool>
    where
        P: TryInto<ObjectPath<'p>>,
        P::Error: Into<Error>,
        F: FnOnce() -> ArcInterface,
    {
        let path = path.try_into().map_err(Into::into)?;
        let turn = self.turn().await;
        // If the connection is gone, this fails before anything changes.
        let connection = self.connection()?;
        let (existing_depth, manager_path) = {
            let mut root = self.root_mut();
            let existing_depth = root.existing_depth(&path);
            let (node, manager_path) = root.get_child_mut(&path, true);
            let manager_path = manager_path.map(OwnedObjectPath::from);
            let node = node.unwrap();
            if node.has_interface(&name) {
                // The nodes on the path may have been auto-created just now for this very
                // registration; remove the ones that nothing else needs.
                root.remove_node(&path);
                return Ok(false);
            }
            let added = node.add_arc_interface(name.clone(), make());
            debug_assert!(added);

            (existing_depth, manager_path)
        };
        self.interfaces_added(&connection, turn, path, name, existing_depth, manager_path)
            .await?;

        Ok(true)
    }

    /// Unregister a D-Bus [`Interface`] at a given path.
    ///
    /// If there are no more interfaces or children left at that path, destroys the object as
    /// well, along with any ancestor objects that are thereby left without interfaces or
    /// children of their own. The root object is never destroyed. Returns whether the object
    /// was destroyed.
    ///
    /// If a fallback takes the place of the interface, this method can deadlock in the same cases
    /// as [`ObjectServer::at`].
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
    ///
    /// If a fallback takes the place of the interface, this method can deadlock in the same cases
    /// as [`ObjectServer::at`].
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
        // This is dropped after the turn. The `Drop` of an interface can do anything.
        let removed;
        let turn = self.turn().await;
        // If the connection is gone, this fails before anything changes.
        let connection = self.connection()?;
        let (pruned, manager_path) = {
            let mut root = self.root_mut();
            let (node, manager_path) = root.get_child_mut(&path, false);
            let manager_path = manager_path.map(OwnedObjectPath::from);
            let node = node.ok_or(Error::InterfaceNotFound)?;
            removed = node
                .remove_interface(&interface_name)
                .ok_or(Error::InterfaceNotFound)?;

            // Prune before emitting the (fallible) signals, so that an emission failure can't leave
            // empty nodes behind.
            (root.remove_node(&path), manager_path)
        };
        self.interfaces_removed(
            &connection,
            turn,
            path,
            (&interface_name, &removed),
            &pruned,
            manager_path,
        )
        .await?;

        Ok(!pruned.is_empty())
    }

    /// Emit the signals of the `ObjectManager`s for the interface `name` just registered at
    /// `path`, `existing_depth` being the [`Node::existing_depth`] of `path` beforehand.
    ///
    /// `manager_path` is the closest ancestor of `path` serving an `ObjectManager`, if there is
    /// one (see [`Node::added_signals`]).
    #[cfg(feature = "object-manager")]
    async fn interfaces_added(
        &self,
        connection: &Connection,
        turn: Turn,
        path: ObjectPath<'_>,
        name: InterfaceName<'static>,
        existing_depth: usize,
        manager_path: Option<OwnedObjectPath>,
    ) -> Result<()> {
        let signals =
            self.root()
                .added_signals(&path, &name, existing_depth, manager_path.as_ref());

        self.emit_manager_signals(connection, turn, signals).await
    }

    #[cfg(not(feature = "object-manager"))]
    async fn interfaces_added(
        &self,
        _connection: &Connection,
        _turn: Turn,
        _path: ObjectPath<'_>,
        _name: InterfaceName<'static>,
        _existing_depth: usize,
        _manager_path: Option<OwnedObjectPath>,
    ) -> Result<()> {
        Ok(())
    }

    /// Emit the signals of the `ObjectManager`s for `removed`, the interface `name` just
    /// unregistered from `path`, `pruned` being the paths of the nodes removed along with it.
    ///
    /// `manager_path` is the closest ancestor of `path` serving an `ObjectManager`, if there is
    /// one (see [`Node::removed_signals`]).
    #[cfg(feature = "object-manager")]
    async fn interfaces_removed(
        &self,
        connection: &Connection,
        turn: Turn,
        path: ObjectPath<'_>,
        (name, removed): (&InterfaceName<'static>, &ArcInterface),
        pruned: &[OwnedObjectPath],
        manager_path: Option<OwnedObjectPath>,
    ) -> Result<()> {
        let signals =
            self.root()
                .removed_signals(&path, name, removed, pruned, manager_path.as_ref());

        self.emit_manager_signals(connection, turn, signals).await
    }

    #[cfg(not(feature = "object-manager"))]
    async fn interfaces_removed(
        &self,
        _connection: &Connection,
        _turn: Turn,
        _path: ObjectPath<'_>,
        _removed: (&InterfaceName<'static>, &ArcInterface),
        _pruned: &[OwnedObjectPath],
        _manager_path: Option<OwnedObjectPath>,
    ) -> Result<()> {
        Ok(())
    }

    /// Emit `signals` from the `ObjectManager`s that they are for.
    ///
    /// `turn` is that of the change to the object tree that the signals are about. It lasts until
    /// the `InterfacesRemoved` signals are sent. So they precede the signals about any later
    /// change. The `InterfacesAdded` signals are sent afterwards, each in a turn of its own. They
    /// have to wait for interfaces.
    #[cfg(feature = "object-manager")]
    async fn emit_manager_signals(
        &self,
        connection: &Connection,
        turn: Turn,
        signals: Vec<ManagerSignal>,
    ) -> Result<()> {
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for signal in signals {
            match signal {
                ManagerSignal::Added {
                    manager,
                    path,
                    interfaces,
                    are_new,
                } => {
                    if are_new {
                        // They are there, even if sending the signal fails or is cancelled.
                        for (name, _) in &interfaces {
                            self.records.interface_added(&path, name);
                        }
                    }
                    let instance = self
                        .root()
                        .interface_at(&manager, &ObjectManager::name())
                        .ok();
                    added.push((manager, instance, path, interfaces));
                }
                ManagerSignal::Removed {
                    manager,
                    path,
                    interfaces,
                } => {
                    // They are gone, even if sending the signal fails or is cancelled.
                    for name in &interfaces {
                        self.records.interface_removed(&path, name);
                    }
                    removed.push((manager, path, interfaces));
                }
            }
        }
        {
            let _turn = turn;
            for (manager, path, interfaces) in removed {
                let emitter = SignalEmitter::new(connection, manager)?;
                ObjectManager::interfaces_removed(&emitter, path.into(), interfaces.into()).await?;
            }
        }
        for (manager, instance, path, interfaces) in added {
            self.emit_interfaces_added(connection, manager, instance, path, interfaces)
                .await?;
        }

        Ok(())
    }

    /// Emit an `InterfacesAdded` signal for `interfaces` of the object at `path` from `instance`,
    /// the `ObjectManager` at `manager`.
    ///
    /// This has to wait for the interfaces, to read their properties. They can be unregistered
    /// meanwhile, and so can the `ObjectManager`. The signal is only about what is still there.
    /// Nothing in it is older than what the signals before it tell.
    #[cfg(feature = "object-manager")]
    async fn emit_interfaces_added(
        &self,
        connection: &Connection,
        manager: OwnedObjectPath,
        instance: Option<ArcInterface>,
        path: OwnedObjectPath,
        interfaces: Vec<(InterfaceName<'static>, ArcInterface)>,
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
            if root.interface_at(&manager, &ObjectManager::name()).ok() != instance
                || root.get_child(&path).is_none()
            {
                return Ok(());
            }

            // This only borrows the interfaces. These references to them can be the last ones, and
            // the `Drop` of an interface can do anything. So they are dropped after the turn.
            interfaces
                .iter()
                .filter(|(name, iface)| root.interface_at(&path, name).as_ref() == Ok(iface))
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
                    .map(|(k, v)| Ok((k.as_str(), Variant::try_from(v)?)))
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
    /// That is the interface that serves calls to the path: the one registered at the path itself,
    /// or else a fallback registered at an ancestor of it (see [`ObjectServer::at_fallback`]). The
    /// [`SignalEmitter`] of the returned [`InterfaceRef`] is for the given path either way.
    ///
    /// # Errors
    ///
    /// If no such interface serves the given path, an `Error::InterfaceNotFound` error is
    /// returned.
    ///
    /// # Examples
    ///
    /// The typical use of this is property changes outside of a dispatched handler:
    ///
    /// ```no_run
    /// # use std::error::Error;
    /// # use zbus::{Connection, interface};
    /// # use zbus::block_on;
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
        let conn = self.connection()?;
        let iface = self
            .interface_at(&path, &I::name())
            .map_err(|_| Error::InterfaceNotFound)?;

        // Ensure what we return can later be downcast safely.
        if iface.type_id != TypeId::of::<I>() {
            return Err(Error::InterfaceNotFound);
        }

        // SAFETY: We know that there is a valid path on the node as we already converted w/o error.
        let emitter = SignalEmitter::new(&conn, path).unwrap().into_owned();

        Ok(InterfaceRef {
            emitter,
            lock: iface.instance,
            phantom: PhantomData,
        })
    }

    /// Whether method calls are served one at a time, in the order in which they arrive.
    ///
    /// This is `false` by default. Use [`ObjectServer::serve_calls_sequentially`] to change it.
    pub fn serves_calls_sequentially(&self) -> bool {
        // An object server that outlives its connection has no calls to serve.
        self.conn
            .upgrade()
            .is_some_and(|conn| conn.inner.serves_calls_sequentially.load(Ordering::Relaxed))
    }

    /// Set whether method calls are served one at a time, in the order in which they arrive.
    ///
    /// By default, zbus spawns a task for each call, unless the interface sets `spawn = false` (see
    /// [`interface`]). So it can serve several calls at the same time.
    ///
    /// If `sequentially` is `true`, zbus finishes serving each call before it starts with the next
    /// one. That includes sending the reply. It doesn't include work that goes on after the reply,
    /// such as that of [`ResponseDispatchNotifier::followed_by`].
    ///
    /// This applies to all interfaces, whatever their `spawn` setting. It includes the standard
    /// ones, such as `org.freedesktop.DBus.Properties`.
    ///
    /// This helps with clients that make calls that depend on each other, but don't wait for the
    /// replies. For example, such a client sets a property, and then calls a method that needs the
    /// new value.
    ///
    /// The calls that zbus is already serving aren't affected.
    ///
    /// # Deadlocks
    ///
    /// If `sequentially` is `true`, avoid making D-Bus method calls over the same connection from
    /// your interface methods, property getters and property setters. Such a call may never get its
    /// reply, for example if its recipient calls one of your methods first.
    ///
    /// [`interface`]: crate::interface
    pub fn serve_calls_sequentially(&self, sequentially: bool) {
        // An object server that outlives its connection has no calls to serve.
        let Some(conn) = self.conn.upgrade() else {
            return;
        };

        conn.inner
            .serves_calls_sequentially
            .store(sequentially, Ordering::Relaxed);
    }

    async fn dispatch_call_to_iface(
        &self,
        iface: Arc<locks::RwLock<dyn Interface>>,
        connection: &Connection,
        msg: &Message,
        hdr: &Header<'_>,
    ) -> std::result::Result<(), BoxDBusError> {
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
            DispatchResult::NotFound => {
                return Err(fdo::Error::UnknownMethod(format!("Unknown method '{member}'")).into());
            }
            DispatchResult::Async(f) => {
                return f.await;
            }
            DispatchResult::RequiresMut => {}
        }
        drop(read_lock);
        trace!("acquiring write lock on interface `{}`", iface_name);
        let mut write_lock = iface.write().await;
        trace!("acquired write lock on interface `{}`", iface_name);
        match write_lock.call_mut(self, connection, msg, member.as_ref()) {
            DispatchResult::NotFound => {}
            DispatchResult::RequiresMut => {}
            DispatchResult::Async(f) => {
                return f.await;
            }
        }
        drop(write_lock);
        Err(fdo::Error::UnknownMethod(format!("Unknown method '{member}'")).into())
    }

    async fn dispatch_method_call_try(
        &self,
        connection: &Connection,
        msg: &Message,
        hdr: &Header<'_>,
        #[cfg(all(target_os = "linux", feature = "handover"))] under_way: &mut Option<UnderWay>,
    ) -> std::result::Result<(), BoxDBusError> {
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
            let sequentially = &connection.inner.serves_calls_sequentially;
            let with_spawn = iface.spawn_tasks_for_methods && !sequentially.load(Ordering::Relaxed);

            (iface.instance, with_spawn)
        };

        if with_spawn {
            let task_name = format!("`{msg}` method dispatcher");
            let runtime = connection.runtime().clone();
            let connection = connection.clone();
            let msg = msg.clone();
            // The task has the call from here on, which is under way until the task is done with
            // it.
            #[cfg(all(target_os = "linux", feature = "handover"))]
            let under_way = under_way.take();
            let dispatch = async move {
                // Naming it has the task capture it, and so keep it until the task is done with
                // the call. A binding of its own would have the task keep room for it twice.
                #[cfg(all(target_os = "linux", feature = "handover"))]
                let _ = &under_way;
                let server = connection.object_server();
                let hdr = msg.header();
                if let Err(e) = server
                    .dispatch_call_to_iface(iface, &connection, &msg, &hdr)
                    .await
                {
                    // When not spawning a task, this error is handled by the caller.
                    if let Err(e) = Self::return_error(&connection, &hdr, e).await {
                        debug!(
                            "Error dispatching message. Message: {:?}, error: {:?}",
                            msg, e
                        );
                    }
                }
            }
            .instrument(trace_span!("{}", task_name));
            // The span above is built from a borrow of `task_name`; moved in only now that it is
            // no longer needed, so the runtime is handed the `String` instead of a copy of it.
            runtime.spawn(task_name, dispatch).detach();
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
    ///
    /// With the `handover` feature, on Linux, the call is `under_way` until its reply is sent, by
    /// the task that this hands it on to if its interface has one spawned for each call.
    // The macro sees `under_way` in every build, as it runs before `cfg` takes the parameter out.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self, conn, under_way)))]
    pub(crate) async fn dispatch_call(
        &self,
        conn: &Connection,
        msg: &Message,
        hdr: &Header<'_>,
        #[cfg(all(target_os = "linux", feature = "handover"))] under_way: UnderWay,
    ) -> Result<()> {
        // The call stays under way here until it is answered, unless a task is spawned for it,
        // which then takes this along.
        #[cfg(all(target_os = "linux", feature = "handover"))]
        let mut under_way = Some(under_way);

        if let Err(e) = self
            .dispatch_method_call_try(
                conn,
                msg,
                hdr,
                #[cfg(all(target_os = "linux", feature = "handover"))]
                &mut under_way,
            )
            .await
        {
            Self::return_error(conn, hdr, e).await?;
        }
        trace!("Handled: {}", msg);

        Ok(())
    }

    /// Answer the call with the header `hdr` with `error`, unless the call expects no reply.
    async fn return_error(conn: &Connection, hdr: &Header<'_>, error: BoxDBusError) -> Result<()> {
        if hdr.primary().flags().contains(Flags::NO_REPLY_EXPECTED) {
            debug!("A call that expects no reply failed: {}", error);
            return Ok(());
        }

        debug!("Returning error: {}", error);
        conn.reply_dbus_error(hdr, error).await
    }

    /// Send `signal`, a `PropertiesChanged` signal, over `connection`, and record it for the
    /// messages in the making.
    ///
    /// The signal can be `only_for` an interface that serves a path under a name. If the interface
    /// was unregistered or replaced since, this doesn't send the signal.
    pub(crate) async fn send_properties_changed(
        &self,
        connection: &Connection,
        signal: &Message,
        only_for: Option<(&ObjectPath<'_>, &InterfaceName<'_>, &ArcInterface)>,
    ) -> Result<()> {
        // This comes before anything that the signal waits for. A message that is started meanwhile
        // can read newer values than the signal has.
        #[cfg(feature = "object-manager")]
        let records = self.records.current();
        let _turn = self.turn().await;
        if let Some((path, name, iface)) = only_for {
            let is_there = self.root().interface_at(path, name).as_ref() == Ok(iface);
            if !is_there {
                return Ok(());
            }
        }
        // No client gets a signal that is cancelled before its turn. So it's only recorded now.
        #[cfg(feature = "object-manager")]
        Records::properties_changed(&records, signal, false);
        connection.send(signal).await?;
        #[cfg(feature = "object-manager")]
        Records::properties_changed(&records, signal, true);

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
        self.root()
            .interface_at(path, name)
            .map_err(|unknown| match unknown {
                Unknown::Object => fdo::Error::UnknownObject(format!("Unknown object '{path}'")),
                Unknown::Interface => {
                    fdo::Error::UnknownInterface(format!("Unknown interface '{name}'"))
                }
            })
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
        locks::lock_owned(&self.turns).await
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

    /// The connection that this object server belongs to, or an error if it's gone.
    fn connection(&self) -> Result<Connection> {
        self.conn
            .upgrade()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected).into())
    }
}

/// A turn to change the object tree, or to send a message about objects (see
/// [`ObjectServer::turn`]).
type Turn = locks::OwnedMutexGuard<()>;

#[cfg(all(test, feature = "p2p"))]
mod tests;
