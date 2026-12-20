#[cfg(feature = "service")]
use std::collections::HashMap;
#[cfg(all(target_os = "linux", feature = "handover"))]
use std::os::fd::OwnedFd;
use std::{collections::HashSet, mem, num::NonZeroUsize, vec};
#[cfg(all(target_os = "linux", feature = "handover"))]
use std::{fmt, num::NonZeroU32};
#[cfg(all(target_os = "linux", feature = "handover"))]
use zoter::Restored;
#[cfg(feature = "service")]
use zruntime::Event;
use zruntime::broadcast::Receiver as ActiveReceiver;

// The stream constructors take an owned socket of the platform's own type, whichever runtime the
// connection ends up on.
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(windows)]
use uds_windows::UnixStream;

#[cfg(all(target_os = "linux", feature = "handover"))]
use crate::runtime::IoSource;
#[cfg(any(unix, windows))]
use crate::runtime::io::UnixOps;
use crate::{
    AddressList, Connection, Error, Guid, MessageStream, OwnedGuid, Result,
    address::Address,
    fdo::RequestNameFlags,
    message::Message,
    names::WellKnownName,
    runtime::{
        Runtime,
        io::{TcpOps, registered},
        traits,
    },
};
#[cfg(feature = "service")]
use crate::{
    ObjectPath,
    names::InterfaceName,
    object_server::{ArcInterface, Interface},
};
#[cfg(all(target_os = "linux", feature = "handover"))]
use crate::{log::warn, message::header::raise_next_serial, names::OwnedUniqueName};

#[cfg(all(target_os = "linux", feature = "handover"))]
use super::handover::SocketKind;
use super::{
    DEFAULT_MAX_QUEUED,
    handshake::{AuthMechanism, Authenticated},
    socket::{BoxedSplit, ReadHalf, Split, WriteHalf, Writes},
};
#[cfg(all(target_os = "linux", feature = "handover"))]
use super::{
    Handover,
    handover::{HandoverSocket, HeldName, Store},
    socket_write::Unwritten,
};
#[cfg(all(target_os = "linux", feature = "handover"))]
use crate::{connection::handover::SavedState, log::debug, object_server::InterfaceState};
#[cfg(all(target_os = "linux", feature = "handover"))]
use std::any::Any;

#[derive(Debug)]
enum Target {
    #[cfg(any(unix, windows))]
    UnixStream(UnixStream),
    TcpStream(std::net::TcpStream),
    Address(Address),
    Addresses(AddressList),
    Socket(Split<Box<dyn ReadHalf>, Box<dyn WriteHalf>>),
    AuthenticatedSocket(Split<Box<dyn ReadHalf>, Box<dyn WriteHalf>>),
}

#[cfg(feature = "service")]
type Interfaces<'a> = HashMap<ObjectPath<'a>, HashMap<InterfaceName<'static>, ArcInterface>>;

/// A builder for [`zbus::Connection`].
///
/// The builder allows setting the flags [`RequestNameFlags::ALLOW_REPLACEMENT`] and
/// [`RequestNameFlags::REPLACE_EXISTING`] when requesting names, but the flag
/// [`RequestNameFlags::DO_NOT_QUEUE`] will always be enabled. The reasons are:
///
/// 1. There is no indication given to the caller of [`Self::build`] that the name(s) request was
///    enqueued and that the requested name might not be available right after building.
/// 2. The name may be acquired in between the time the name is requested and the
///    `fdo::NameAcquiredStream` (requires the `proxy` feature) is constructed. As a result the
///    service can miss the `NameAcquired` signal.
///
/// The constructors and setters take the same loosely typed values as the rest of the API and
/// convert them right away, but they never fail: the first error one hits is recorded — a later
/// call doesn't clear it — and reported by [`Builder::build`].
#[derive(Debug)]
#[must_use]
pub struct Builder<'a> {
    // `None` only when a constructor recorded an error instead of working out a target.
    target: Option<Target>,
    max_queued: Option<NonZeroUsize>,
    // This is only set for p2p server case or pre-authenticated sockets.
    guid: Option<Guid<'a>>,
    #[cfg(feature = "p2p")]
    p2p: bool,
    #[cfg(feature = "service")]
    interfaces: Interfaces<'a>,
    names: HashSet<WellKnownName<'a>>,
    auth_mechanism: Option<AuthMechanism>,
    #[cfg(feature = "bus-impl")]
    unique_name: Option<crate::names::UniqueName<'a>>,
    #[cfg(feature = "bus-impl")]
    validate_bodies: bool,
    request_name_flags: RequestNameFlags,
    method_timeout: Option<std::time::Duration>,
    user_id: Option<u32>,
    // `None` unless the caller picked a runtime, in which case the connection runs on that one
    // instead of the default for the build.
    runtime: Option<Runtime>,
    // How the connection writes the socket that it runs over, once connected, if zbus made it.
    writes: Option<Writes>,
    // The socket that the connection runs over, once connected, if zbus drives it and so can give
    // a descriptor of it for a hand-over.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    io_source: Option<(IoSource, SocketKind)>,
    // What a connection that was handed over leaves to the one that takes it over, if this is
    // the builder of that one.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    taken_over: Option<TakenOver>,
    // What `Builder::take_over` was given to go on from, which the build settles on taking over,
    // or not, or `None` where the program didn't call it. Even a call with nothing to go on from
    // sets `FromStore::Empty`, so that `Builder::build_message_stream` fails after any call of
    // `take_over`, whether or not anything was handed over.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    from_store: Option<FromStore>,
    error: Option<Error>,
}

impl<'a> Builder<'a> {
    /// Create a builder for the session/user message bus connection.
    ///
    /// `DBUS_SESSION_BUS_ADDRESS` may hold a list of addresses separated by semicolons, as a
    /// bus daemon with more than one listener exports: each is tried in order, with its own
    /// GUID, until one connects. A variable holding one address is connected to exactly as
    /// before, and fails with the same error.
    ///
    /// A failure to find the session bus address is reported by [`Builder::build`].
    pub fn session() -> Self {
        match Address::session_list() {
            Ok(addresses) => Self::new(Target::Addresses(addresses)),
            Err(e) => Self::with_error(e),
        }
    }

    /// Create a builder for the system-wide message bus connection.
    ///
    /// `DBUS_SYSTEM_BUS_ADDRESS` may hold a list of addresses separated by semicolons: each
    /// is tried in order, with its own GUID, until one connects.
    ///
    /// A failure to find the system bus address is reported by [`Builder::build`].
    pub fn system() -> Self {
        match Address::system_list() {
            Ok(addresses) => Self::new(Target::Addresses(addresses)),
            Err(e) => Self::with_error(e),
        }
    }

    /// Create a builder for an IBus connection.
    ///
    /// IBus (Intelligent Input Bus) is an input method framework. This method creates a builder
    /// that will query the IBus daemon for its D-Bus address using the `ibus address` command.
    ///
    /// This method is only available when the `ibus` feature is enabled.
    ///
    /// # Platform Support
    ///
    /// This method is available on Unix-like systems where IBus is installed.
    ///
    /// # Errors
    ///
    /// [`Builder::build`] returns an error if:
    /// - The `ibus` command is not found or fails to execute
    /// - The IBus daemon is not running
    /// - The command output cannot be parsed as a valid D-Bus address
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use std::error::Error;
    /// # use zbus::connection::Builder;
    /// # use zbus::block_on;
    /// #
    /// # block_on(async {
    /// let conn = Builder::ibus()
    ///     .build()
    ///     .await?;
    ///
    /// // Use the connection to interact with IBus services
    /// # drop(conn);
    /// # Ok::<(), zbus::Error>(())
    /// # }).unwrap();
    /// #
    /// # Ok::<_, Box<dyn Error + Send + Sync>>(())
    /// ```
    #[cfg(all(unix, feature = "ibus"))]
    pub fn ibus() -> Self {
        use crate::address::transport::{Ibus, Transport};

        Self::new(Target::Address(Address::from(Transport::Ibus(Ibus::new()))))
    }

    /// Create a builder for a connection that will use the given [D-Bus bus address].
    ///
    /// # Example
    ///
    /// Here is an example of connecting to an IBus service:
    ///
    /// ```no_run
    /// # use std::error::Error;
    /// # use zbus::connection::Builder;
    /// # use zbus::block_on;
    /// #
    /// # block_on(async {
    /// let addr = "unix:\
    ///     path=/home/zeenix/.cache/ibus/dbus-ET0Xzrk9,\
    ///     guid=fdd08e811a6c7ebe1fef0d9e647230da";
    /// let conn = Builder::address(addr)
    ///     .build()
    ///     .await?;
    ///
    /// // Do something useful with `conn`..
    /// #     drop(conn);
    /// #     Ok::<(), zbus::Error>(())
    /// # }).unwrap();
    /// #
    /// # Ok::<_, Box<dyn Error + Send + Sync>>(())
    /// ```
    ///
    /// **Note:** The IBus address is different for each session. You can find the address for your
    /// current session using `ibus address` command. For a more convenient way to connect to IBus,
    /// see `Builder::ibus`, available with the `ibus` feature.
    ///
    /// An invalid address is reported by [`Builder::build`]. A string holding more than one
    /// address, separated by semicolons, is invalid here: it is a list, so use
    /// [`Builder::addresses`] for it.
    ///
    /// [D-Bus bus address]: https://dbus.freedesktop.org/doc/dbus-specification.html#addresses
    pub fn address<A>(address: A) -> Self
    where
        A: TryInto<Address>,
        A::Error: Into<Error>,
    {
        match address.try_into() {
            Ok(address) => Self::new(Target::Address(address)),
            Err(e) => Self::with_error(e.into()),
        }
    }

    /// Create a builder for a connection that will use the given [D-Bus bus addresses].
    ///
    /// The addresses are tried in order, each with its own GUID, until one connects and
    /// authenticates: if connecting or the handshake fails at one, the next is tried. A list
    /// holding one address is tried exactly as [`Builder::address`] of that address is, and
    /// fails with the same error. Where none in a longer list succeeds, [`Builder::build`]
    /// reports the last entry's error, naming the earlier entries and the failures they met.
    ///
    /// An invalid address list is reported by [`Builder::build`].
    ///
    /// [D-Bus bus addresses]: https://dbus.freedesktop.org/doc/dbus-specification.html#addresses
    pub fn addresses(addresses: AddressList) -> Self {
        Self::new(Target::Addresses(addresses))
    }

    /// Create a builder for a connection over `stream`.
    ///
    /// The stream is a [`std::os::unix::net::UnixStream`] (or [`uds_windows::UnixStream`] on
    /// Windows), and the connection takes ownership of it: it is switched to non-blocking mode
    /// and driven by the runtime the connection is built on. A stream of another kind is handed
    /// over as the socket it wraps, which is `into_std()` for a Tokio stream.
    ///
    /// [`uds_windows::UnixStream`]: https://docs.rs/uds_windows/latest/uds_windows/struct.UnixStream.html
    #[cfg(any(unix, windows))]
    pub fn unix_stream(stream: UnixStream) -> Self {
        Self::new(Target::UnixStream(stream))
    }

    /// Create a builder for a connection over `stream`.
    ///
    /// The stream is a [`std::net::TcpStream`], and the connection takes ownership of it: it is
    /// switched to non-blocking mode and driven by the runtime the connection is built on. A
    /// stream of another kind is handed over as the socket it wraps, which is `into_std()` for a
    /// Tokio stream.
    pub fn tcp_stream(stream: std::net::TcpStream) -> Self {
        Self::new(Target::TcpStream(stream))
    }

    /// Create a builder for a connection that will use the given socket.
    ///
    /// See [`Socket`] for when to implement a socket of your own, and how.
    ///
    /// [`Socket`]: crate::connection::Socket
    pub fn socket<S: Into<BoxedSplit>>(socket: S) -> Self {
        Self::new(Target::Socket(socket.into()))
    }

    /// Create a builder for a connection that will use the given pre-authenticated socket.
    ///
    /// This is similar to [`Builder::socket`], except that the socket is either already
    /// authenticated or does not require authentication.
    ///
    /// With the `handover` feature, on Linux, to go on with a connection that was handed over, use
    /// `Builder::take_over` instead, which also takes what that connection left unread.
    ///
    /// An invalid GUID is reported by [`Builder::build`].
    pub fn authenticated_socket<S, G>(socket: S, guid: G) -> Self
    where
        S: Into<BoxedSplit>,
        G: TryInto<Guid<'a>>,
        G::Error: Into<Error>,
    {
        let mut builder = Self::new(Target::AuthenticatedSocket(socket.into()));
        match guid.try_into() {
            Ok(guid) => builder.guid = Some(guid),
            Err(e) => builder.record(e.into()),
        }

        builder
    }

    /// A builder for the connection that goes on from `handover`, which a hand-over of a
    /// connection in this process gave, as [`Builder::take_over`] goes on from one that the store
    /// kept. Unlike that, it fails the build where an interface of the builder can't read the
    /// state that the one at its path, and of its name, saved, and, with the `p2p` feature, where
    /// the hand-over is of a connection to a bus and `Builder::p2p` was called, with
    /// [`Error::Unsupported`], and the connection that goes on leaves what the other one left to
    /// write for its first send or [`Connection::flush`]. It also builds with
    /// [`Builder::build_message_stream`], for the tests to see what the connection that goes on
    /// reads, as a stream made once the connection is built could miss some of it.
    ///
    /// [`Connection::flush`]: crate::Connection::flush
    #[cfg(all(test, target_os = "linux", feature = "handover", feature = "p2p"))]
    pub(crate) fn handover(handover: Handover) -> Self {
        let mut builder = Self::from_parts(None, None);
        builder.p2p = handover.p2p;
        builder.go_on_from(handover);

        builder
    }

    /// Go on with the connection that the previous instance of the program handed over to `store`,
    /// the file descriptor store of systemd ([`Connection::hand_over`]), if it did, rather than
    /// connect as the builder was made to.
    ///
    /// This takes the hand-over out of the store, which also tells systemd that the service has
    /// started, whatever comes of it: systemd may stop the service from then on, as it does to
    /// restart it. So a service that has a store calls this on every start, whether or not anything
    /// was handed over, and only once it listens for the `SIGTERM` that systemd stops it with.
    /// Where nothing was handed over, or `store` is `None`, as [`Store::from_env`] gives where
    /// systemd doesn't run the program, the builder connects as it was made to. A later call of
    /// this method takes the place of an earlier one, whose hand-over is closed.
    ///
    /// This method is only available on Linux, with the `handover` feature.
    ///
    /// # Example
    ///
    /// [The module of the hand-over](crate::connection::handover#a-service-that-restarts) shows
    /// a D-Bus service that restarts through this.
    ///
    /// # The connection that goes on
    ///
    /// The connection runs over the socket of the hand-over. It has the GUID, the unique name, the
    /// passing of file descriptors and the kind (peer-to-peer or bus) of the connection that was
    /// handed over. It goes through no authentication handshake, and a connection to a bus says no
    /// `Hello`.
    ///
    /// The object server that the connection is built with gets the method calls that the object
    /// server of the hand-over didn't take, in the order that they were read, before any call that
    /// the connection reads from the socket, from where the other one stopped. Nothing else gets
    /// them: no stream, such as that of a proxy, and no method call that waits for its reply. [The
    /// module of the hand-over](crate::connection::handover#who-gets-each-message) tells more. The
    /// object server only gets the calls if the connection is built with it: add its interfaces
    /// with `Builder::serve_at`. A build with no interfaces lets go of the calls, which go
    /// unanswered, and so does an object server that starts once the connection is built. So
    /// build the connection with [`Builder::build`]: [`Builder::build_message_stream`] fails on a
    /// builder of this method, whether or not anything was handed over.
    ///
    /// Each of those interfaces goes on from the state that the interface at its path, and of its
    /// name, of the connection that was handed over saved, if it saved one: the method of the
    /// interface that `#[zbus(resume)]` marks (see `#[interface]`) gets the state before the object
    /// server serves the interface. The states that no interface goes on from are let go of. [The
    /// module of the hand-over](crate::connection::handover#the-state-of-the-interfaces) tells
    /// more.
    ///
    /// A bus has the connection as the one that was handed over, with its well-known names. The
    /// connection has those names as the other one had them, with no call to the bus, and the
    /// build requests only the names of the builder (`Builder::name`) that it doesn't have. It
    /// learns of what became of its names since the hand-over from the `NameAcquired` and
    /// `NameLost` signals of the bus that come in, which the bus sends it regardless of its match
    /// rules, and which the tasks that watch the names get from the first that the connection
    /// reads, so it doesn't request again a name that it lost since. The calls that the connection
    /// writes first remove the match rules that the other one added at the bus, then add back those
    /// that the connection needs to watch its well-known names. Its streams, and those of its
    /// proxies, add their own rules once the program creates them, so the signals of those rules
    /// that come in before then are lost: [the module of the
    /// hand-over](crate::connection::handover#what-a-bus-keeps) tells more.
    ///
    /// What the connection that was handed over took to send and didn't write, if anything, the
    /// connection writes as soon as it is built, ahead of its own sends, so there is no need to
    /// flush it. [`Connection::unwritten_len`] counts it from the start. It waits on the socket for
    /// that on a task of its own, which a hand-over of the connection cuts short as it prepares
    /// ([`Connection::prepare_hand_over`]), so that the write holds up no hand-over. A close of the
    /// connection ([`Connection::close`]), or its drop, ends the write too, and lets go of the
    /// rest, as of anything else that the connection is yet to write. A send of the build, such as
    /// of the signals of an `ObjectManager` about the interfaces of the builder, writes what was
    /// left first, as any send does, so on a peer-to-peer connection, a peer that doesn't read
    /// holds such a build up.
    ///
    /// Once the connection is built, the messages that this process builds get serial numbers
    /// from the one that the other connection was to give its next message on, unless they
    /// already would. So the replies to method calls made before the hand-over aren't taken for
    /// those of calls made since.
    ///
    /// `Builder::server`, `Builder::auth_mechanism` and `Builder::user_id` have no effect on a
    /// connection that goes on from a hand-over, as there is no handshake, though an invalid GUID
    /// given to `Builder::server` still fails the build. `Builder::unique_name`, if called,
    /// replaces the name of the hand-over. Everything else is up to the builder, as usual. The
    /// builder closes the socket of the hand-over when it is dropped, and so does a build that
    /// fails or whose future is dropped.
    ///
    /// # A hand-over that can't be taken over
    ///
    /// Where the hand-over can't be taken over, the builder logs a warning and connects as it was
    /// made to, as with nothing handed over. That is where:
    ///
    /// - the hand-over can't be taken out of the store, as where its file descriptors don't fit
    ///   under the limit of the file descriptors that the process may have open, which
    ///   [`Store::from_env`] raises as far as the service lets it, or where systemd passed only
    ///   part of it; its file descriptors are closed then;
    /// - the hand-over holds no connection, or its record can't be read, as one that another
    ///   version of zbus saved may not be, such as zbus 6.7 or earlier;
    /// - it is the hand-over of the other kind of connection than the builder's, peer-to-peer or to
    ///   a bus (`Builder::p2p`);
    /// - an interface of the builder can't read the state that the one at its path, and of its
    ///   name, saved, as one of another type than it takes, which another version of the program
    ///   may have saved.
    ///
    /// The program then starts all the same, under a new unique name, as it would without a
    /// hand-over, and every interface starts afresh. A bus may still have the connection that was
    /// handed over as the owner of the names of the builder (`Builder::name`), until it finds the
    /// socket of that connection closed. So where a name has another owner, the build asks for it
    /// again each time that its owner changes, for up to 5 s in all, before it fails with
    /// [`Error::NameTaken`].
    ///
    /// [`Connection::close`]: crate::Connection::close
    /// [`Connection::hand_over`]: crate::Connection::hand_over
    /// [`Connection::prepare_hand_over`]: crate::Connection::prepare_hand_over
    /// [`Connection::unwritten_len`]: crate::Connection::unwritten_len
    /// [`Store::from_env`]: crate::connection::handover::Store::from_env
    #[cfg(all(target_os = "linux", feature = "handover"))]
    pub fn take_over(mut self, store: Option<&mut Store>) -> Self {
        let Some(store) = store else {
            self.from_store = Some(FromStore::Empty);

            return self;
        };
        match store.take_over() {
            Ok(restored) => self.take_over_restored(restored),
            Err(e) => {
                warn!("Connecting afresh, as the hand-over can't be taken out of the store: {e}");
                self.from_store = Some(FromStore::Lost);

                self
            }
        }
    }

    /// Go on with the connection of the first item of `restored`, what the store gave, if
    /// anything, as [`Builder::take_over`] does, and close the other items, if any.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    pub(crate) fn take_over_restored(mut self, restored: Option<Restored>) -> Self {
        // Whatever an earlier call gave, the builder goes on from what this one does.
        self.from_store = Some(FromStore::Empty);
        let Some(mut restored) = restored else {
            return self;
        };
        let mut items = restored.take_items();
        let Some(item) = items.next() else {
            warn!("Connecting afresh, as the hand-over holds no connection");
            self.from_store = Some(FromStore::Lost);

            return self;
        };
        let id = item.id;
        let handover = item.restore::<Handover>();
        let others = items.count();
        if others > 0 {
            warn!("Closed the {others} items of the hand-over that follow the one taken over");
        }
        self.from_store = Some(match handover {
            Ok(handover) => FromStore::Handover(Box::new(handover)),
            Err(e) => {
                warn!("Connecting afresh, as item {id} of the hand-over can't be taken over: {e}");

                FromStore::Lost
            }
        });

        self
    }

    /// Specify the mechanism to use during authentication.
    pub fn auth_mechanism(mut self, auth_mechanism: AuthMechanism) -> Self {
        self.auth_mechanism = Some(auth_mechanism);

        self
    }

    /// Specify the user id during authentication.
    ///
    /// This can be useful when using [`AuthMechanism::External`] with `socat`
    /// to avoid the host decide what uid to use and instead provide one
    /// known to have access rights.
    ///
    /// On WASI, which has no user ID of its own, [`AuthMechanism::External`] needs this: the ID is
    /// that of the user the other end of the socket sees the host as.
    #[cfg(any(unix, target_os = "wasi"))]
    pub fn user_id(mut self, id: u32) -> Self {
        self.user_id = Some(id);

        self
    }

    /// The to-be-created connection will be a peer-to-peer connection.
    ///
    /// This method is only available when the `p2p` feature is enabled.
    #[cfg(feature = "p2p")]
    pub fn p2p(mut self) -> Self {
        self.p2p = true;

        self
    }

    /// The to-be-created connection will be a server using the given GUID.
    ///
    /// The to-be-created connection will wait for incoming client authentication handshake and
    /// negotiation messages, for peer-to-peer communications after successful creation.
    ///
    /// This method is only available when the `p2p` feature is enabled.
    ///
    /// **NOTE:** This method is redundant when using [`Builder::authenticated_socket`] since the
    /// latter already sets the GUID for the connection and zbus doesn't differentiate between a
    /// server and a client connection, except for authentication.
    ///
    /// An invalid GUID is reported by [`Builder::build`].
    #[cfg(feature = "p2p")]
    pub fn server<G>(mut self, guid: G) -> Self
    where
        G: TryInto<Guid<'a>>,
        G::Error: Into<Error>,
    {
        match guid.try_into() {
            Ok(guid) => self.guid = Some(guid),
            Err(e) => self.record(e.into()),
        }

        self
    }

    /// Set the capacity of the main (unfiltered) queue.
    ///
    /// Since typically you'd want to set this at instantiation time, you can set it through the
    /// builder.
    ///
    /// With [`Builder::build_message_stream`], nothing takes messages off the stream before the
    /// build is over, and once its queue is full, the connection reads nothing more, not even the
    /// replies that the build waits for. So leave room for what comes in meanwhile: for `n` names
    /// ([`Builder::name`]), `3 * n` messages on dbus-daemon, replies and signals together, or
    /// `2 * n` where the build lets no other connection replace it as their owner
    /// ([`Builder::allow_name_replacements`]), as well as for whatever peers send. Such a build of
    /// a connection to a bus fails at once where the queue can't hold even the replies to the calls
    /// that request its names: `2 * n - 1` messages for `n` names, or `n - 1` without
    /// replacements, as the connection hands the last reply to its call before it waits for room
    /// for it.
    ///
    /// # Example
    ///
    /// ```
    /// # use std::{error::Error, num::NonZeroUsize};
    /// # use zbus::connection::Builder;
    /// # use zbus::block_on;
    /// #
    /// # block_on(async {
    /// let max_queued = NonZeroUsize::new(30).unwrap();
    /// let conn = Builder::session()
    ///     .max_queued(max_queued)
    ///     .build()
    ///     .await?;
    /// assert_eq!(conn.max_queued(), max_queued);
    ///
    /// #     Ok::<(), zbus::Error>(())
    /// # }).unwrap();
    /// #
    /// // Do something useful with `conn`..
    /// # Ok::<_, Box<dyn Error + Send + Sync>>(())
    /// ```
    pub fn max_queued(mut self, max: NonZeroUsize) -> Self {
        self.max_queued = Some(max);

        self
    }

    /// Register a D-Bus [`Interface`] to be served at a given path.
    ///
    /// This is similar to [`zbus::ObjectServer::at`], except that it allows you to have your
    /// interfaces available immediately after the connection is established. Typically, this is
    /// exactly what you'd want. Also in contrast to [`zbus::ObjectServer::at`], this method will
    /// replace any previously added interface with the same name at the same path.
    ///
    /// Standard interfaces (Peer, Introspectable, Properties) are added on your behalf. If you
    /// attempt to add yours, [`Builder::build()`] will fail.
    ///
    /// An invalid path is reported by [`Builder::build`].
    #[cfg(feature = "service")]
    pub fn serve_at<P, I>(self, path: P, iface: I) -> Self
    where
        I: Interface,
        P: TryInto<ObjectPath<'a>>,
        P::Error: Into<Error>,
    {
        self.serve(path, I::name(), ArcInterface::new(iface))
    }

    /// Register a D-Bus [`Interface`] to be served at a given path, and as a fallback for the
    /// paths below it.
    ///
    /// This is to [`zbus::ObjectServer::at_fallback`] what [`Builder::serve_at`] is to
    /// [`zbus::ObjectServer::at`]: the interface serves `path`, and the paths below it that don't
    /// have an interface of the same name of their own, as soon as the connection is
    /// established. Like [`Builder::serve_at`], this method replaces any previously added
    /// interface with the same name at the same path, whether added as a fallback or not.
    ///
    /// An invalid path is reported by [`Builder::build`].
    #[cfg(feature = "service")]
    pub fn serve_at_fallback<P, I>(self, path: P, iface: I) -> Self
    where
        I: Interface,
        P: TryInto<ObjectPath<'a>>,
        P::Error: Into<Error>,
    {
        self.serve(path, I::name(), ArcInterface::new_fallback(iface))
    }

    /// Register a well-known name for this connection on the bus.
    ///
    /// This is similar to [`zbus::Connection::request_name`], except the name is requested as part
    /// of the connection setup ([`Builder::build`]), immediately after interfaces registered
    /// (through `Builder::serve_at`, which requires the `service` feature) are advertised.
    /// Typically this is exactly what you want.
    ///
    /// The methods [`Builder::allow_name_replacements`] and [`Builder::replace_existing_names`]
    /// allow to set the [`zbus::fdo::RequestNameFlags`] used to request the name.
    ///
    /// A connection that goes on from a hand-over (`Builder::take_over`, with the `handover`
    /// feature, on Linux) has the names that the one that was handed over had, and the build only
    /// requests those that it doesn't have.
    ///
    /// An invalid name is reported by [`Builder::build`].
    pub fn name<W>(mut self, well_known_name: W) -> Self
    where
        W: TryInto<WellKnownName<'a>>,
        W::Error: Into<Error>,
    {
        match well_known_name.try_into() {
            Ok(well_known_name) => {
                self.names.insert(well_known_name);
            }
            Err(e) => self.record(e.into()),
        }

        self
    }

    /// Whether the [`zbus::fdo::RequestNameFlags::ALLOW_REPLACEMENT`] flag will be set when
    /// requesting names.
    pub fn allow_name_replacements(mut self, allow_replacement: bool) -> Self {
        self.request_name_flags
            .set(RequestNameFlags::ALLOW_REPLACEMENT, allow_replacement);
        self
    }

    /// Whether the [`zbus::fdo::RequestNameFlags::REPLACE_EXISTING`] flag will be set when
    /// requesting names.
    pub fn replace_existing_names(mut self, replace_existing: bool) -> Self {
        self.request_name_flags
            .set(RequestNameFlags::REPLACE_EXISTING, replace_existing);
        self
    }

    /// Set the unique name of the connection.
    ///
    /// This is mainly provided for bus implementations. All other users should not need to use this
    /// method. Hence why this method is only available when the `bus-impl` feature is enabled.
    ///
    /// # Panics
    ///
    /// It will panic if the connection is to a message bus as it's the bus that assigns
    /// peers their unique names.
    ///
    /// An invalid name is reported by [`Builder::build`].
    #[cfg(feature = "bus-impl")]
    #[deprecated(
        since = "6.6.0",
        note = "Only a bus gives a connection a unique name of its choosing, and a bus implements \
                that itself. This will be removed in zbus 7."
    )]
    pub fn unique_name<U>(mut self, unique_name: U) -> Self
    where
        U: TryInto<crate::names::UniqueName<'a>>,
        U::Error: Into<Error>,
    {
        if !self.p2p {
            panic!("unique name can only be set for peer-to-peer connections");
        }
        match unique_name.try_into() {
            Ok(unique_name) => self.unique_name = Some(unique_name),
            Err(e) => self.record(e.into()),
        }

        self
    }

    /// Check the body of each message that the connection receives against its signature, as zbus
    /// checks the header of each, and end the connection on a message whose body doesn't hold what
    /// its signature says.
    ///
    /// A bus passes the bodies of the messages of its peers on to their recipients without
    /// deserializing them, so nothing else checks them before the recipients do, some of which end
    /// their connection to the bus on a body that doesn't hold what its signature says. A bus sets
    /// this on the connections of its peers, so as to pass on well-formed messages only, as
    /// dbus-daemon and dbus-broker do. [`Body::validate`] makes the same check of a single body.
    ///
    /// This is mainly provided for bus implementations, and hence only available when the
    /// `bus-impl` feature is enabled.
    ///
    /// [`Body::validate`]: crate::message::Body::validate
    #[cfg(feature = "bus-impl")]
    #[deprecated(
        since = "6.6.0",
        note = "Call `Body::validate` on the messages that you take off the connection's stream \
                instead. This will be removed in zbus 7."
    )]
    pub fn validate_bodies(mut self) -> Self {
        self.validate_bodies = true;

        self
    }

    /// Set a timeout for method calls.
    ///
    /// Method calls will return
    /// `zbus::Error::InputOutput(std::io::Error(kind: ErrorKind::TimedOut))` if a client does not
    /// receive an answer from a service in time.
    pub fn method_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.method_timeout = Some(timeout);

        self
    }

    /// Run the connection on `runtime`.
    ///
    /// The connection creates and watches its sockets, takes its timers, runs its internal
    /// tasks and hands off its blocking work on `runtime`. zbus never polls `runtime` itself, so
    /// the tasks the connection spawns only make progress while `runtime` runs them. This is how
    /// an application whose event loop is neither of the two zbus can be compiled with puts a
    /// connection on the one it has.
    ///
    /// Without this, the connection runs on the backend zbus is compiled with: Tokio when the
    /// `tokio` feature is on and a Tokio runtime is current on this thread, otherwise
    /// [zruntime](https://docs.rs/zruntime) (the `default-rt` feature). Where that leaves no
    /// backend, [`Builder::build`] reports [`Error::Unsupported`] unless a runtime is set here: in
    /// a build with neither feature, and in a `tokio` build without `default-rt` on a thread
    /// where no Tokio runtime is current.
    pub fn runtime(mut self, runtime: impl traits::Runtime) -> Self {
        self.runtime = Some(Runtime::from_external(runtime));

        self
    }

    /// Build the connection, consuming the builder.
    ///
    /// # Errors
    ///
    /// Returns the first error recorded by a constructor or setter, then any error from
    /// connecting, authenticating or setting the connection up.
    ///
    /// Until server-side bus connection is supported, attempting to build such a connection will
    /// result in a [`Error::Unsupported`] error.
    pub async fn build(self) -> Result<Connection> {
        let (conn, _) = self.build_inner(false).await?;
        Ok(conn)
    }

    /// Build the connection and return a [`MessageStream`] to receive messages from it.
    ///
    /// This is equivalent to [`Self::build`] followed by `MessageStream::from(&conn)`, except
    /// that the stream is set up **before** the socket-reader task is started. No messages can
    /// therefore be lost in the window between `build()` returning and `MessageStream::from`
    /// being called. Use this when the peer may pipeline traffic right after authentication —
    /// e.g. a bus implementation reading a `Hello` method call from a just-connected client.
    ///
    /// To get the [`Connection`] out of the returned stream, use `Connection::from(&stream)` —
    /// this is cheap (an `Arc` clone).
    ///
    /// The stream needs room for what comes in during the build, which [`Builder::max_queued`]
    /// tells.
    ///
    /// # Errors
    ///
    /// The same errors as [`Builder::build`], and:
    ///
    /// * [`Error::Failure`] if the queue of the stream ([`Builder::max_queued`]) of a connection to
    ///   a bus can't hold the replies to the calls that request the names of the build
    ///   ([`Builder::name`]): `2 * n - 1` messages for `n` names, or `n - 1` where the build lets
    ///   no other connection replace it as their owner ([`Builder::allow_name_replacements`]).
    /// * [`Error::Unsupported`], with the `handover` feature, on Linux, for a builder of
    ///   `Builder::take_over`, whether or not anything was handed over: the connection that goes on
    ///   from a hand-over hands the method calls of the hand-over to its object server alone, and
    ///   the other messages that the connection that was handed over read went to the streams of
    ///   that one, so a stream of every message of this one would miss them.
    ///
    /// # Example
    ///
    /// ```
    /// # // The example runs over a channel, which needs the `p2p` feature.
    /// # #[cfg(not(feature = "p2p"))]
    /// # fn main() {}
    /// # #[cfg(feature = "p2p")]
    /// # fn main() {
    /// # use futures_util::StreamExt;
    /// # use zbus::{
    /// #     Connection, Guid, block_on,
    /// #     connection::{Builder, socket::Channel},
    /// #     message::Message,
    /// # };
    /// #
    /// # block_on(async {
    /// let guid = Guid::generate();
    /// let (c1, c2) = Channel::pair();
    ///
    /// // Bus client sends a method call right away (simulates pipelining after auth).
    /// let client = Builder::authenticated_socket(c1, guid.clone())
    ///     .build()
    ///     .await
    ///     .unwrap();
    /// let hello = Message::method_call("/org/freedesktop/DBus", "Hello")
    ///     .destination("org.freedesktop.DBus")
    ///     .build(&())
    ///     .unwrap();
    /// client.send(&hello).await.unwrap();
    ///
    /// // Server builds *after* the client has already sent.
    /// let mut stream = Builder::authenticated_socket(c2, guid)
    ///     .p2p()
    ///     .build_message_stream()
    ///     .await
    ///     .unwrap();
    ///
    /// let msg = stream.next().await.unwrap().unwrap();
    /// assert_eq!(msg.header().member().unwrap().as_str(), "Hello");
    ///
    /// let _conn: Connection = (&stream).into();
    /// # });
    /// # }
    /// ```
    pub async fn build_message_stream(self) -> Result<MessageStream> {
        let (conn, msg_receiver) = self.build_inner(true).await?;
        let msg_receiver = msg_receiver.expect("build_inner(true) always returns Some");

        Ok(MessageStream::for_subscription_channel(
            msg_receiver,
            None,
            &conn,
        ))
    }

    async fn build_inner(
        mut self,
        activate_msg_stream: bool,
    ) -> Result<(Connection, Option<ActiveReceiver<Result<Message>>>)> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        if activate_msg_stream {
            // The connection hands the method calls of a hand-over to its object server alone,
            // and the rest of the messages of the connection that was handed over went to the
            // streams of that one, so a stream of every message of this one would miss them.
            #[cfg(all(target_os = "linux", feature = "handover"))]
            if self.from_store.is_some() {
                return Err(Error::Unsupported);
            }
            self.ensure_room_for_replies()?;
        }

        let runtime = self
            .runtime
            .take()
            .map_or_else(Runtime::default_for_build, Ok)?;
        // Box the future as it's large and can cause stack overflow.
        Box::pin(self.build_(runtime, activate_msg_stream)).await
    }

    /// Fail where the queue of the stream that [`Builder::build_message_stream`] builds along with
    /// the connection can't hold the replies to the calls that request the names of the build.
    ///
    /// Nothing takes messages off the stream before the build is over, and the connection reads
    /// nothing more once the queue is full, so a build whose replies don't fit would wait for good
    /// for one that the connection never reads. Each name takes the request itself, and, where the
    /// build lets other connections replace it as the owner of its names, as it does by default
    /// ([`Builder::allow_name_replacements`]), a call before it that adds the rule of the
    /// `NameLost` signals of the name, and the connection hands each reply to its call before it
    /// waits for room for it in the queue, so the queue needs room for all of the replies but the
    /// last: `2 * n - 1` for `n` names, or `n - 1` without replacements. The signals that a bus
    /// sends along with them need room too, but how many, and when, is up to the bus, so a build
    /// that passes this can still need more room ([`Builder::max_queued`] says how much).
    fn ensure_room_for_replies(&self) -> Result<()> {
        // A peer-to-peer connection makes no calls for its names.
        #[cfg(feature = "p2p")]
        if self.p2p {
            return Ok(());
        }
        let num_calls = if self
            .request_name_flags
            .contains(RequestNameFlags::ALLOW_REPLACEMENT)
        {
            2
        } else {
            1
        };
        let num_replies = num_calls * self.names.len();
        let max_queued = self.max_queued.unwrap_or(DEFAULT_MAX_QUEUED).get();
        if num_replies.saturating_sub(1) <= max_queued {
            return Ok(());
        }

        Err(Error::Failure(format!(
            "`build_message_stream` needs room in its queue for at least {} messages, the replies \
             to the requests for its names, but `max_queued` is {max_queued}: leave more room for \
             the signals that come with them as well (see `Builder::max_queued`)",
            num_replies - 1,
        )))
    }

    async fn build_(
        mut self,
        runtime: Runtime,
        activate_msg_stream: bool,
    ) -> Result<(Connection, Option<ActiveReceiver<Result<Message>>>)> {
        // Before anything of the builder is taken, as the hand-over takes the place of its target.
        #[cfg(all(target_os = "linux", feature = "handover"))]
        let settled = self.settle_from_store().await;
        #[cfg(feature = "p2p")]
        let is_bus_conn = !self.p2p;
        #[cfg(not(feature = "p2p"))]
        let is_bus_conn = true;

        let mut auth = self.connect(is_bus_conn, &runtime).await?;
        // The interfaces of a build of the test-only `Builder::handover` go on from their states
        // here: once `connect` found the hand-over to be of the kind of connection of the builder
        // (`TakenOver::authenticated`), and before anything is sent or served, so that a state
        // that can't be read fails the build before then. Those of a build of
        // `Builder::take_over` went on from theirs as it settled on taking the hand-over over
        // (`settle_from_store`), so that it could connect afresh where one couldn't read its
        // state.
        #[cfg(all(test, target_os = "linux", feature = "handover", feature = "p2p"))]
        {
            let states = self
                .taken_over
                .as_mut()
                .map(|taken_over| mem::take(&mut taken_over.states))
                .unwrap_or_default();
            self.resume(states).await?;
        }
        // What is left of a hand-over that the connection takes over, if any: the method calls that
        // its object server takes first, what it writes first, and the well-known names that it
        // has.
        #[cfg(all(target_os = "linux", feature = "handover"))]
        let Left {
            calls,
            unwritten,
            names: held_names,
        } = self
            .taken_over
            .take()
            .map(|taken_over| taken_over.left)
            .unwrap_or_default();

        // SAFETY: `Authenticated` is always built with these fields set to `Some`.
        let socket_read = auth.socket_read.take().unwrap();
        let already_received_bytes = mem::take(&mut auth.already_received_bytes);
        #[cfg(unix)]
        let already_received_fds = mem::take(&mut auth.already_received_fds);

        let mut conn = Connection::new(
            auth,
            self.writes.take(),
            #[cfg(all(target_os = "linux", feature = "handover"))]
            self.io_source.take(),
            #[cfg(all(target_os = "linux", feature = "handover"))]
            unwritten,
            is_bus_conn,
            runtime,
            self.method_timeout,
        )
        .await?;
        // The connection has the names that it took over already, as the one that handed it over
        // had them, and the signals of those names that it reads from now on tell it of what
        // becomes of them: it requests only the others, and not even one of those that it lost by
        // the time it gets to them, which it waits in the queue of, or doesn't have, as the bus
        // has it. Before the reader starts, so that the tasks that watch the names get each of
        // those signals that it reads (`Connection::take_over_names`).
        #[cfg(all(target_os = "linux", feature = "handover"))]
        {
            for held in &held_names {
                self.names.remove(&held.name);
            }
            conn.take_over_names(held_names).await?;
        }
        conn.set_max_queued(self.max_queued.unwrap_or(DEFAULT_MAX_QUEUED));

        #[cfg(feature = "service")]
        if !self.interfaces.is_empty() {
            let object_server = conn.ensure_object_server(false);
            for (path, interfaces) in self.interfaces {
                for (name, iface) in interfaces {
                    let added = object_server
                        .add_arc_interface(path.clone(), name.clone(), iface.clone())
                        .await?;
                    if !added {
                        return Err(Error::InterfaceExists(name.clone(), path.to_owned()));
                    }
                }
            }

            // The method calls that the connection takes over go to the object server, ahead of
            // those that the connection reads, so it is handed them before it starts.
            #[cfg(all(target_os = "linux", feature = "handover"))]
            conn.hand_calls(calls);
            let started_event = Event::new();
            let listener = started_event.listen();
            conn.start_object_server(Some(started_event));

            listener.await;
        } else {
            // Without interfaces, the connection has no object server to answer the method calls
            // that it takes over, so it lets go of them, before it requests its names.
            #[cfg(all(target_os = "linux", feature = "handover"))]
            let_go_of_calls(calls);
        }

        // Set up a message receiver before the socket-reader task is spawned so that the
        // caller cannot miss early messages due to a race with the reader task.
        let msg_receiver = activate_msg_stream.then(|| conn.inner.msg_receiver.activate_cloned());

        // Start the socket reader task.
        conn.init_socket_reader(
            socket_read,
            already_received_bytes,
            #[cfg(unix)]
            already_received_fds,
            #[cfg(feature = "bus-impl")]
            self.validate_bodies,
        );

        #[cfg(all(target_os = "linux", feature = "handover"))]
        if settled == Some(Settled::TakesOver) {
            conn.write_left();
        }
        let (names, flags) = (self.names, self.request_name_flags);
        let requesting = async {
            #[cfg(all(target_os = "linux", feature = "handover"))]
            if settled == Some(Settled::Afresh) {
                return conn.request_names_in_place(names, flags).await;
            }
            for name in names {
                conn.request_name_with_flags(name, flags).await?;
            }

            Ok(())
        };
        // Closed rather than let go of where the build fails as it requests the names, or its
        // future is dropped then, as the call that removes the rule of the signals of a name that
        // the build gave up on holds the connection until the bus answers, which a bus that
        // stopped answering never does. A drop can only leave the close to a task, which runs
        // only while something runs the runtime of the connection, so a build that fails awaits
        // the close itself, with the guard armed until it's done.
        let closing = CloseOnDrop(Some(conn.clone()));
        if let Err(e) = requesting.await {
            let _ = conn.close().await;
            closing.disarm();

            return Err(e);
        }
        closing.disarm();

        Ok((conn, msg_receiver))
    }

    fn new(target: Target) -> Self {
        Self::from_parts(Some(target), None)
    }

    /// Create a builder that has no target to connect to, only the error that kept a constructor
    /// from working one out.
    fn with_error(error: Error) -> Self {
        Self::from_parts(None, Some(error))
    }

    fn from_parts(target: Option<Target>, error: Option<Error>) -> Self {
        Self {
            target,
            #[cfg(feature = "p2p")]
            p2p: false,
            max_queued: None,
            guid: None,
            #[cfg(feature = "service")]
            interfaces: HashMap::new(),
            names: HashSet::new(),
            auth_mechanism: None,
            #[cfg(feature = "bus-impl")]
            unique_name: None,
            #[cfg(feature = "bus-impl")]
            validate_bodies: false,
            request_name_flags: RequestNameFlags::default(),
            method_timeout: None,
            user_id: None,
            runtime: None,
            writes: None,
            #[cfg(all(target_os = "linux", feature = "handover"))]
            io_source: None,
            #[cfg(all(target_os = "linux", feature = "handover"))]
            taken_over: None,
            #[cfg(all(target_os = "linux", feature = "handover"))]
            from_store: None,
            error,
        }
    }

    /// Add `iface` to the interfaces to serve at `path` under `name`, replacing any interface
    /// already added there under that name.
    #[cfg(feature = "service")]
    fn serve<P>(mut self, path: P, name: InterfaceName<'static>, iface: ArcInterface) -> Self
    where
        P: TryInto<ObjectPath<'a>>,
        P::Error: Into<Error>,
    {
        match path.try_into() {
            Ok(path) => {
                self.interfaces.entry(path).or_default().insert(name, iface);
            }
            Err(e) => self.record(e.into()),
        }

        self
    }

    /// Record `error`, unless an earlier constructor or setter already recorded one.
    fn record(&mut self, error: Error) {
        if self.error.is_none() {
            self.error = Some(error);
        }
    }

    /// Settle how the connection of a builder of [`Builder::take_over`] goes on, if this is one
    /// that was given a hand-over: from the hand-over, unless it is of the other kind of
    /// connection than the builder's, or holds a state that an interface of the builder can't
    /// read, and afresh otherwise, in place of the connection that was handed over.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    async fn settle_from_store(&mut self) -> Option<Settled> {
        let mut handover = match self.from_store.take()? {
            FromStore::Empty => return None,
            FromStore::Handover(handover) => handover,
            FromStore::Lost => return Some(Settled::Afresh),
        };
        #[cfg(feature = "p2p")]
        if handover.p2p != self.p2p {
            let kind = |p2p| if p2p { "peer-to-peer" } else { "bus" };
            warn!(
                "Connecting afresh, as the hand-over is of a {} connection, and the builder of a \
                 {} one",
                kind(handover.p2p),
                kind(self.p2p),
            );

            return Some(Settled::Afresh);
        }
        // Before anything is taken over, so that the build can still connect afresh.
        if let Err(e) = self.resume(mem::take(&mut handover.states)).await {
            warn!(
                "Connecting afresh, as an interface can't read the state that the one before it \
                 saved: {e}"
            );

            return Some(Settled::Afresh);
        }
        self.go_on_from(*handover);

        Some(Settled::TakesOver)
    }

    /// Go on from `handover`: run over its socket, in place of the target that the builder had,
    /// and keep the rest of it for the build.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    fn go_on_from(&mut self, handover: Handover) {
        let Handover {
            socket,
            server_guid,
            unique_name,
            unix_fd_passing,
            #[cfg(feature = "p2p")]
            p2p,
            next_serial,
            queued,
            tail,
            tail_fds,
            unwritten,
            states,
            names,
        } = handover;
        // Only a build of the test-only `Builder::handover` reads them from here on: one of
        // `Builder::take_over` took them out of the hand-over before (`settle_from_store`), and
        // without an object server, there is no interface to go on from them.
        #[cfg(not(all(test, feature = "p2p")))]
        let _ = states;
        // The handshake is behind the socket, so it is taken as authenticated.
        self.target = Some(match socket {
            HandoverSocket::UnixStream(stream) => Target::UnixStream(stream),
            HandoverSocket::TcpStream(stream) => Target::TcpStream(stream),
            HandoverSocket::Socket(split) => Target::AuthenticatedSocket(split),
        });
        self.taken_over = Some(TakenOver {
            server_guid,
            unique_name,
            unix_fd_passing,
            #[cfg(feature = "p2p")]
            p2p,
            next_serial,
            tail,
            tail_fds,
            left: Left {
                calls: queued,
                unwritten,
                names,
            },
            #[cfg(all(test, feature = "p2p"))]
            states,
        });
    }

    /// Have the interfaces of the builder go on from their states of `states` (`#[zbus(resume)]`),
    /// once each read its own: those saved at the path of an interface of the builder and under
    /// its name. The others are let go of.
    ///
    /// It fails as an interface fails to read its state, as one of another type than the one that
    /// it takes, before any interface goes on from its state.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    async fn resume(&self, states: Vec<SavedState>) -> Result<()> {
        // A local, not a field of the builder, which it would make `!Sync`.
        let resumes = self.read_states(states).await?;
        for Resume { iface, state } in resumes {
            iface.instance.write().await.resume_state(state).await;
        }

        Ok(())
    }

    /// Read those of the saved `states` that the interfaces of the builder go on from
    /// (`#[zbus(resume)]`), each saved at the path of one of them and under its name, and give
    /// each with its interface. The others are let go of.
    ///
    /// It fails as an interface fails to read its state, as one of another type than the one that
    /// it takes, so that [`Builder::resume`] has no interface go on from its state unless all of
    /// them can.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    async fn read_states(&self, states: Vec<SavedState>) -> Result<Vec<Resume>> {
        let mut resumes = Vec::new();
        for SavedState {
            path,
            interface,
            signature,
            data,
        } in states
        {
            let Some(iface) = self
                .interfaces
                .get(&*path)
                .and_then(|interfaces| interfaces.get(&*interface))
            else {
                debug!("Letting go of the state of `{interface}` at `{path}`, served no more");

                continue;
            };
            let state = InterfaceState { signature, data };
            let read = iface.instance.read().await.read_state(&state);
            match read {
                Some(state) => resumes.push(Resume {
                    iface: iface.clone(),
                    state: state?,
                }),
                None => debug!(
                    "Letting go of the state of `{interface}` at `{path}`, which it doesn't go on \
                     from"
                ),
            }
        }

        Ok(resumes)
    }

    async fn connect(&mut self, is_bus_conn: bool, runtime: &Runtime) -> Result<Authenticated> {
        // An address list is tried entry by entry, each to its own handshake: the first that
        // connects and authenticates wins, and a failure at one — a socket that is not there,
        // a GUID that is not the server's — moves on to the next. A list holding one address
        // falls through to the single-address path below and fails exactly as it does, with
        // its error unchanged in variant and message.
        //
        // Where every entry of a longer list fails, the returned error keeps the last
        // entry's variant, with the earlier entries and the failures they met named ahead
        // of it in its message: `Error` has no source chain to carry that context in, so
        // for the string-carrying variants (`Address`, `Handshake`) the earlier failures
        // ride in the message itself. Every other variant is returned unchanged, its
        // earlier failures dropped: the last entry's error is what the caller matched on
        // upstream, and `Connection` in particular already names its (the last entry's)
        // address and I/O error.
        let mut addresses = match &self.target {
            Some(Target::Addresses(addresses)) => Some(addresses.clone().into_addresses()),
            _ => None,
        };
        if let Some(addresses) = addresses.take() {
            // A list holding one address falls through to the single-address path below,
            // exactly as `Builder::address` of it: its error, variant and message, is
            // unchanged. A list is non-empty by type, so there is nothing else to rule out.
            let [only] = &addresses[..] else {
                #[cfg(not(feature = "bus-impl"))]
                let unique_name = None;
                #[cfg(feature = "bus-impl")]
                let unique_name = self.unique_name.take().map(Into::into);
                self.target = None;
                let mut failures: Vec<String> = Vec::with_capacity(addresses.len());
                let mut last: Option<Error> = None;
                let mut succeeded = None;
                for address in &addresses {
                    let attempt = async {
                        let guid = address.guid().map(|g| g.to_owned().into());
                        let stream = address.connect(runtime).await?;
                        #[cfg(all(target_os = "linux", feature = "handover"))]
                        {
                            self.io_source = stream.source();
                        }
                        let mut stream = stream.into_split();
                        self.writes = stream.take_writes();
                        Authenticated::client(
                            stream,
                            guid,
                            self.auth_mechanism,
                            is_bus_conn,
                            self.user_id,
                        )
                        .await
                    }
                    .await;
                    match attempt {
                        Ok(mut authenticated) => {
                            authenticated.unique_name = unique_name;
                            succeeded = Some(authenticated);
                            break;
                        }
                        Err(error) => {
                            failures.push(format!("`{address}`: {error}"));
                            last = Some(error);
                        }
                    }
                }
                if let Some(authenticated) = succeeded {
                    return Ok(authenticated);
                }
                let earlier = failures[..failures.len() - 1].join("; ");
                return Err(match last.unwrap() {
                    Error::Address(message) => Error::Address(format!(
                        "failed to connect to any address in the list: {earlier}; {message}"
                    )),
                    Error::Handshake(message) => Error::Handshake(format!(
                        "failed to connect to any address in the list: {earlier}; {message}"
                    )),
                    other => other,
                });
            };
            self.target = Some(Target::Address(only.clone()));
        }

        #[cfg(not(feature = "bus-impl"))]
        let unique_name = None;
        #[cfg(feature = "bus-impl")]
        let unique_name = self.unique_name.take().map(Into::into);

        let (mut stream, server_guid, authenticated) = self.target_connect(runtime).await?;
        // Before the halves go their own ways, whichever way the connection is made.
        self.writes = stream.take_writes();
        // Ahead of the authenticated socket that it builds on, as the GUID that comes with it is
        // that of the hand-over, not the one that `target_connect` gives.
        #[cfg(all(target_os = "linux", feature = "handover"))]
        if let Some(taken_over) = &mut self.taken_over {
            return taken_over.authenticated(
                stream,
                unique_name,
                #[cfg(feature = "p2p")]
                self.p2p,
            );
        }
        if authenticated {
            let (socket_read, socket_write) = stream.take();
            Ok(Authenticated {
                #[cfg(unix)]
                cap_unix_fd: socket_read.can_pass_unix_fd(),
                socket_read: Some(socket_read),
                socket_write,
                // SAFETY: `server_guid` is provided as arg of `Builder::authenticated_socket`.
                server_guid: server_guid.unwrap(),
                already_received_bytes: vec![],
                unique_name,
                #[cfg(unix)]
                already_received_fds: vec![],
                peer_credentials: None,
            })
        } else {
            #[cfg(feature = "p2p")]
            match self.guid.take() {
                None => {
                    // SASL Handshake
                    Authenticated::client(
                        stream,
                        server_guid,
                        self.auth_mechanism,
                        is_bus_conn,
                        self.user_id,
                    )
                    .await
                }
                Some(guid) => {
                    if !self.p2p {
                        return Err(Error::Unsupported);
                    }

                    let creds = stream.read_mut().peer_credentials().await?;
                    #[cfg(any(unix, target_os = "wasi"))]
                    let client_uid = self.user_id.or_else(|| creds.unix_user_id());
                    #[cfg(windows)]
                    let client_sid = creds.windows_sid().cloned();

                    let mut auth = Authenticated::server(
                        stream,
                        guid.to_owned().into(),
                        #[cfg(any(unix, target_os = "wasi"))]
                        client_uid,
                        #[cfg(windows)]
                        client_sid,
                        self.auth_mechanism,
                        unique_name,
                    )
                    .await?;
                    // The connection keeps the credentials that authenticated the client, rather
                    // than look them up again.
                    auth.peer_credentials = Some(creds);

                    Ok(auth)
                }
            }

            #[cfg(not(feature = "p2p"))]
            Authenticated::client(
                stream,
                server_guid,
                self.auth_mechanism,
                is_bus_conn,
                self.user_id,
            )
            .await
        }
    }

    async fn target_connect(
        &mut self,
        runtime: &Runtime,
    ) -> Result<(BoxedSplit, Option<OwnedGuid>, bool)> {
        let mut authenticated = false;
        let mut guid = None;
        // SAFETY: `self.target` is `None` only when a constructor recorded an error, which
        // `build` returns before it gets here, and this method is only called once.
        let split = match self.target.take().unwrap() {
            #[cfg(unix)]
            Target::UnixStream(stream) => {
                let socket = registered(runtime, stream, UnixOps)?;
                #[cfg(all(target_os = "linux", feature = "handover"))]
                {
                    self.io_source = Some((socket.source().clone(), SocketKind::Unix));
                }

                socket.into()
            }
            #[cfg(windows)]
            Target::UnixStream(stream) => {
                // `uds_windows` is the one stream a connection is built from that hands its
                // socket out raw only, so the connection takes a duplicate of it and lets the
                // stream close the handle it came with.
                let socket =
                    std::os::windows::io::AsSocket::as_socket(&stream).try_clone_to_owned()?;

                registered(runtime, socket, UnixOps)?.into()
            }
            Target::TcpStream(stream) => {
                let socket = registered(runtime, stream, TcpOps)?;
                #[cfg(all(target_os = "linux", feature = "handover"))]
                {
                    self.io_source = Some((socket.source().clone(), SocketKind::Tcp));
                }

                socket.into()
            }
            Target::Address(address) => {
                guid = address.guid().map(|g| g.to_owned().into());
                let stream = address.connect(runtime).await?;
                #[cfg(all(target_os = "linux", feature = "handover"))]
                {
                    self.io_source = stream.source();
                }

                stream.into_split()
            }
            // Handled by `connect`, which turns a one-address list into `Address` above and
            // tries a longer list entry by entry.
            Target::Addresses(_) => unreachable!("an address list is connected by `connect`"),
            Target::Socket(stream) => stream,
            Target::AuthenticatedSocket(stream) => {
                authenticated = true;
                guid = self.guid.take().map(Into::into);
                stream
            }
        };

        Ok((split, guid, authenticated))
    }
}

/// Closes its connection as it goes, unless disarmed ([`CloseOnDrop::disarm`]).
struct CloseOnDrop(Option<Connection>);

impl CloseOnDrop {
    /// Lets go of the connection without closing it.
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let Some(conn) = self.0.take() else {
            return;
        };
        let runtime = conn.runtime().clone();
        // In a task of its own, as the close waits for the write under way, if any.
        let close = async move {
            let _ = conn.close().await;
        };
        runtime.spawn("Close connection", close).detach();
    }
}

/// What a builder that goes on from a [`Handover`] keeps of it for the build: everything but the
/// socket, which is the target of the builder.
#[cfg(all(target_os = "linux", feature = "handover"))]
struct TakenOver {
    server_guid: OwnedGuid,
    unique_name: Option<OwnedUniqueName>,
    unix_fd_passing: bool,
    #[cfg(feature = "p2p")]
    p2p: bool,
    next_serial: NonZeroU32,
    tail: Vec<u8>,
    tail_fds: Vec<OwnedFd>,
    /// What is left for the connection once it is authenticated.
    left: Left,
    /// The states of the interfaces of a build of the test-only `Builder::handover`, until the
    /// build reads them.
    #[cfg(all(test, feature = "p2p"))]
    states: Vec<SavedState>,
}

#[cfg(all(target_os = "linux", feature = "handover"))]
impl TakenOver {
    /// The connection over `stream` that goes on from the hand-over, with `unique_name` in place
    /// of that of the hand-over, if any, as the builder says that it is `p2p` or not.
    ///
    /// The read half takes what was read after the messages that were queued ahead of what it
    /// reads. The rest is left for [`TakenOver::left`].
    fn authenticated(
        &mut self,
        stream: BoxedSplit,
        unique_name: Option<OwnedUniqueName>,
        #[cfg(feature = "p2p")] p2p: bool,
    ) -> Result<Authenticated> {
        #[cfg(feature = "p2p")]
        if p2p != self.p2p {
            return Err(Error::Unsupported);
        }
        let (socket_read, socket_write) = stream.take();
        raise_next_serial(self.next_serial);

        Ok(Authenticated {
            cap_unix_fd: self.unix_fd_passing && socket_read.can_pass_unix_fd(),
            socket_read: Some(socket_read),
            socket_write,
            server_guid: self.server_guid.clone(),
            already_received_bytes: mem::take(&mut self.tail),
            already_received_fds: mem::take(&mut self.tail_fds),
            unique_name: unique_name.or_else(|| self.unique_name.take()),
            peer_credentials: None,
        })
    }
}

/// What is left of a hand-over for the connection that goes on from it, once it is authenticated
/// ([`TakenOver::left`]), or nothing, for a connection that goes on from none.
#[cfg(all(target_os = "linux", feature = "handover"))]
#[derive(Default)]
struct Left {
    /// The method calls that were handed over, which the object server of the connection takes
    /// first.
    calls: Vec<Message>,
    /// What was left unwritten, which the connection writes first.
    unwritten: Unwritten,
    /// The well-known names of the connection.
    names: Vec<HeldName>,
}

/// Let go of `calls`, the method calls that a connection took over, which it has no object server
/// to answer, as it serves no interface.
#[cfg(all(target_os = "linux", feature = "handover"))]
fn let_go_of_calls(calls: Vec<Message>) {
    // Most connections take nothing over.
    if !calls.is_empty() {
        warn!(
            "Letting go of the {} method calls of the hand-over, as no interface is served to \
             answer them",
            calls.len(),
        );
    }
}

/// What [`Builder::take_over`] was given to go on from.
#[cfg(all(target_os = "linux", feature = "handover"))]
#[derive(Debug)]
enum FromStore {
    /// Nothing, as nothing was handed over: the build connects as the builder was made to.
    Empty,
    /// The hand-over of the connection, which the build takes over, unless it finds that it can't.
    Handover(Box<Handover>),
    /// A hand-over that can't be taken over, which was closed.
    Lost,
}

/// How the connection of a builder of [`Builder::take_over`] goes on, as the build settled.
#[cfg(all(target_os = "linux", feature = "handover"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settled {
    /// From the hand-over.
    TakesOver,
    /// Afresh, in place of the connection that was handed over, which the bus may still have.
    Afresh,
}

/// An interface of a builder, and the state, as it read it, that it goes on from.
#[cfg(all(target_os = "linux", feature = "handover"))]
#[derive(Debug)]
struct Resume {
    iface: ArcInterface,
    state: Box<dyn Any + Send>,
}

/// Shows how many messages, bytes and file descriptors were left unread and unwritten rather than
/// which, as a `Handover` does.
#[cfg(all(target_os = "linux", feature = "handover"))]
impl fmt::Debug for TakenOver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut taken_over = f.debug_struct("TakenOver");
        taken_over
            .field("server_guid", &self.server_guid)
            .field("unique_name", &self.unique_name)
            .field("unix_fd_passing", &self.unix_fd_passing);
        #[cfg(feature = "p2p")]
        taken_over.field("p2p", &self.p2p);

        taken_over
            .field("next_serial", &self.next_serial)
            .field("calls", &self.left.calls.len())
            .field("tail", &self.tail.len())
            .field("tail_fds", &self.tail_fds.len())
            .field("unwritten", &self.left.unwritten.len())
            .field("names", &self.left.names.len())
            .finish()
    }
}

#[cfg(all(test, unix, feature = "p2p"))]
impl<'a> Builder<'a> {
    /// Have the connection run on `runtime`, the runtime that a test runs on, as it is.
    ///
    /// [`Builder::runtime`] would run zruntime and Tokio through the erased path of an external
    /// runtime, which would leave their own paths untested.
    pub(crate) fn on_runtime(mut self, runtime: &Runtime) -> Self {
        self.runtime = Some(runtime.clone());

        self
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use test_log::test;

    use super::{Address, Builder};
    use crate::{AddressList, Error, names::WellKnownName, utils::block_on};

    // Syntactically valid, so that the builder records no error for the target itself.
    const ADDRESS: &str = "unix:path=/tmp/zbus-connection-builder-tests";

    /// A builder can go to another thread, and be shared between threads, and the futures of its
    /// builds can go to another thread, whatever the features, so whatever a build takes over.
    #[test]
    fn a_builder_and_its_builds_go_to_other_threads() {
        fn shareable<T>(_: &T)
        where
            T: Send + Sync,
        {
        }
        fn sendable<T>(_: &T)
        where
            T: Send,
        {
        }

        let builder = Builder::address(ADDRESS);
        shareable(&builder);
        sendable(&builder.build());
        sendable(&Builder::address(ADDRESS).build_message_stream());
    }

    #[test]
    fn strings() {
        // An invalid string is only reported by `build`.
        let error = block_on(Builder::address("not an address").build()).unwrap_err();
        assert_eq!(error, Address::try_from("not an address").unwrap_err());

        let error = block_on(Builder::address(ADDRESS).name("not a name").build()).unwrap_err();
        assert_eq!(error, WellKnownName::try_from("not a name").unwrap_err());
    }

    // The build gets as far as connecting, which needs a backend.
    #[cfg(any(feature = "default-rt", feature = "tokio"))]
    #[test]
    fn typed_values() {
        // No `Result` anywhere before `build`.
        let address = Address::try_from(ADDRESS).unwrap();
        let name = WellKnownName::try_from("org.zbus.Test").unwrap();
        let error = block_on(Builder::address(address).name(name).build()).unwrap_err();
        // No setter recorded an error, so the build got as far as connecting, which a Tokio
        // connection on Windows turns down before trying: it has nothing to reach a unix socket
        // with.
        #[cfg(all(windows, feature = "tokio"))]
        assert!(matches!(error, Error::Unsupported));
        #[cfg(not(all(windows, feature = "tokio")))]
        assert!(matches!(error, Error::Connection(..)));
    }

    #[test]
    fn a_later_valid_call_keeps_the_first_error() {
        // Calling the setter again, even with a valid name, doesn't clear the error it recorded.
        let error = block_on(
            Builder::address(ADDRESS)
                .name("not a name")
                .name("org.zbus.Test")
                .build(),
        )
        .unwrap_err();
        assert_eq!(error, WellKnownName::try_from("not a name").unwrap_err());
    }

    /// A build of a stream whose queue can't hold the replies to the calls that request its names
    /// fails before it connects, as it would wait for good otherwise: two names take four calls,
    /// whose replies, but the last, wait in the queue.
    #[test]
    fn a_stream_with_no_room_for_the_replies_to_its_name_requests_fails_its_build() {
        let error = block_on(with_two_names(2).build_message_stream()).unwrap_err();
        assert!(matches!(error, Error::Failure(_)), "{error:?}");
    }

    /// A build of a stream with room for the replies to the calls that request its names, one call
    /// each where it lets no other connection replace it as their owner, one with no stream, which
    /// holds no queue while it builds, and a peer-to-peer one, which makes no such calls, get as
    /// far as connecting, which needs a backend.
    #[cfg(any(feature = "default-rt", feature = "tokio"))]
    #[test]
    fn a_build_with_room_for_its_replies_or_no_queue_to_hold_them_connects() {
        let without_replacements = with_two_names(1).allow_name_replacements(false);
        let builds = [
            block_on(with_two_names(3).build_message_stream()).map(|_| ()),
            block_on(without_replacements.build_message_stream()).map(|_| ()),
            block_on(with_two_names(usize::MAX).build_message_stream()).map(|_| ()),
            block_on(with_two_names(1).build()).map(|_| ()),
            #[cfg(feature = "p2p")]
            block_on(with_two_names(1).p2p().build_message_stream()).map(|_| ()),
        ];
        for build in builds {
            let error = build.unwrap_err();
            // As in `typed_values`.
            #[cfg(all(windows, feature = "tokio"))]
            assert!(matches!(error, Error::Unsupported), "{error:?}");
            #[cfg(not(all(windows, feature = "tokio")))]
            assert!(matches!(error, Error::Connection(..)), "{error:?}");
        }
    }

    /// A list holding one address fails exactly as that address does on its own: a missing
    /// socket is still `Error::Connection` to that socket, with the same message, as
    /// upstream reported it before lists were tried entry by entry. Only a list of two or
    /// more gets the aggregated error.
    #[cfg(any(feature = "default-rt", feature = "tokio"))]
    #[test]
    #[ntest::timeout(15000)]
    fn a_one_address_list_fails_as_the_address_does() {
        use std::str::FromStr;

        let single = block_on(Builder::address(ADDRESS).build()).unwrap_err();
        let listed = block_on(Builder::addresses(AddressList::from_str(ADDRESS).unwrap()).build())
            .unwrap_err();
        // Upstream, a missing socket is `Error::Connection(io_err, address)`.
        #[cfg(all(windows, feature = "tokio"))]
        assert!(matches!(single, Error::Unsupported), "{single:?}");
        #[cfg(all(windows, feature = "tokio"))]
        assert!(matches!(listed, Error::Unsupported), "{listed:?}");
        #[cfg(not(all(windows, feature = "tokio")))]
        assert!(matches!(single, Error::Connection(..)), "{single:?}");
        #[cfg(not(all(windows, feature = "tokio")))]
        assert!(matches!(listed, Error::Connection(..)), "{listed:?}");
        assert_eq!(listed, single);
        assert_eq!(listed.to_string(), single.to_string());
    }

    /// A list whose first entry points at a socket that is not there connects through its
    /// second, which a listener in a temporary directory serves: each entry is tried with its
    /// own GUID, as a bus daemon with two listeners exports them.
    #[cfg(all(unix, feature = "p2p"))]
    #[test]
    #[ntest::timeout(15000)]
    fn a_list_connects_through_its_second_address() {
        use std::{io::ErrorKind, os::unix::net::UnixListener, str::FromStr, time::Duration};

        use futures_util::try_join;

        use crate::{Guid, runtime::test_runtime::under_every_runtime};

        under_every_runtime(|runtime| async move {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("socket");
            let listener = UnixListener::bind(&path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let guid = Guid::generate();
            let missing = dir.path().join("no-such-socket");
            // The first entry's GUID is not the server's, and its socket is not there either,
            // so the build moves on to the second, whose listener serves the handshake with
            // `guid`.
            let list = AddressList::from_str(&format!(
                "unix:path={},guid=80b6c450d5f90758b3e9bb156b273b99;\
                 unix:path={},guid={guid}",
                missing.display(),
                path.display(),
            ))
            .unwrap();
            assert_eq!(list.as_slice().len(), 2);

            let serving = async {
                let theirs = loop {
                    match listener.accept() {
                        Ok((theirs, _)) => break theirs,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            runtime.sleep(Duration::from_millis(1)).await;
                        }
                        Err(e) => panic!("the listener failed: {e}"),
                    }
                };

                Builder::unix_stream(theirs)
                    .server(&guid)
                    .p2p()
                    .on_runtime(&runtime)
                    .build()
                    .await
            };
            let (conn, _peer) = try_join!(
                Builder::addresses(list).p2p().on_runtime(&runtime).build(),
                serving,
            )
            .unwrap();
            drop(conn);
        });
    }

    /// A list whose entries all fail reports the last entry's error: where the last
    /// failure is a missing socket, a `Connection` to that socket, as a one-address list
    /// and a single address report it. (`Connection` has no message to carry the earlier
    /// failures in, so they are not named here; see `connect`.)
    #[cfg(any(feature = "default-rt", feature = "tokio"))]
    #[test]
    #[ntest::timeout(15000)]
    fn a_list_where_every_address_fails_reports_the_last() {
        use std::str::FromStr;

        let list = AddressList::from_str(
            "unix:path=/tmp/zbus-no-such-socket-a;\
             unix:path=/tmp/zbus-no-such-socket-b",
        )
        .unwrap();

        let error = block_on(Builder::addresses(list).build()).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("/tmp/zbus-no-such-socket-b"),
            "the last entry is the reported failure: {message}",
        );
        #[cfg(all(windows, feature = "tokio"))]
        assert!(matches!(error, Error::Unsupported), "{error:?}");
        #[cfg(not(all(windows, feature = "tokio")))]
        assert!(matches!(error, Error::Connection(..)), "{error:?}");
    }

    /// A list whose entries each reach a server but with the wrong GUID fails with the
    /// last entry's handshake error, naming the earlier entries and the failures they
    /// met: the `Handshake` variant carries strings, so the context rides in its message.
    #[cfg(all(unix, feature = "p2p"))]
    #[test]
    #[ntest::timeout(15000)]
    fn a_list_of_wrong_guids_reports_the_last_handshake() {
        use std::{os::unix::net::UnixListener, str::FromStr, time::Duration};

        use crate::{Guid, runtime::test_runtime::under_every_runtime};

        under_every_runtime(|runtime| async move {
            let dir = tempfile::tempdir().unwrap();
            let path_a = dir.path().join("socket-a");
            let path_b = dir.path().join("socket-b");
            let listener_a = UnixListener::bind(&path_a).unwrap();
            let listener_b = UnixListener::bind(&path_b).unwrap();
            listener_a.set_nonblocking(true).unwrap();
            listener_b.set_nonblocking(true).unwrap();
            let guid = Guid::generate();

            // Each entry names a GUID that is not the one its listener serves with, so
            // every handshake fails with a GUID mismatch.
            let list = AddressList::from_str(&format!(
                "unix:path={},guid=80b6c450d5f90758b3e9bb156b273b99;\
                 unix:path={},guid=c77eca0931dee4162eff51646b273b99",
                path_a.display(),
                path_b.display(),
            ))
            .unwrap();
            assert_eq!(list.as_slice().len(), 2);

            async fn serve(
                listener: UnixListener,
                runtime: &crate::runtime::Runtime,
                guid: &crate::Guid<'_>,
            ) {
                use std::io::ErrorKind;

                let theirs = loop {
                    match listener.accept() {
                        Ok((theirs, _)) => break theirs,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            runtime.sleep(Duration::from_millis(1)).await;
                        }
                        Err(e) => panic!("the listener failed: {e}"),
                    }
                };
                let _ = Builder::unix_stream(theirs)
                    .server(guid)
                    .p2p()
                    .on_runtime(runtime)
                    .build()
                    .await;
            }

            let serving = async {
                futures_lite::future::zip(
                    serve(listener_a, &runtime, &guid),
                    serve(listener_b, &runtime, &guid),
                )
                .await;
            };
            let building = Builder::addresses(list).p2p().on_runtime(&runtime).build();
            let ((), result) = futures_lite::future::zip(serving, building).await;
            let error = result.unwrap_err();
            assert!(
                matches!(&error, Error::Handshake(message)
                    if message.contains("Server GUID mismatch")
                        && message.contains(&path_a.display().to_string())),
                "the last entry's handshake error, with the earlier entry named: {error:?}",
            );
        });
    }

    /// A builder of a connection to `ADDRESS` that requests two names, with room for `max_queued`
    /// messages in its queue.
    fn with_two_names(max_queued: usize) -> Builder<'static> {
        Builder::address(ADDRESS)
            .name("org.zbus.Test.A")
            .name("org.zbus.Test.B")
            .max_queued(NonZeroUsize::new(max_queued).unwrap())
    }
}
