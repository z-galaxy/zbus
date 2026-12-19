//! Handing a connection over to the next instance of the program, for it to go on from where it
//! stopped, as a D-Bus service that restarts under systemd does.
//!
//! This is behind the `handover` cargo feature, which is off by default, and only on Linux.
//!
//! # A service that restarts
//!
//! A D-Bus service that systemd runs can restart without its clients seeing more than a pause: it
//! hands its connection to the bus over to its next instance through the file descriptor store
//! that systemd keeps for the service across its restarts, which [zoter](https://docs.rs/zoter)
//! reaches. [`Connection::hand_over`] hands the connection over to the store, and
//! [`Builder::take_over`] goes on with it in the next instance, from where it stopped, or
//! connects as usual where nothing was handed over, as on the first start. The bus has the
//! connection as the owner of the names of the service throughout, under the same unique name, so
//! the calls of the clients wait in the bus meanwhile, and nothing that they sent is lost. The
//! interfaces of the service carry their states over as well, if they have any ([The state of the
//! interfaces](#the-state-of-the-interfaces)), as the count of the greetings of this one:
//!
//! ```rust,standalone_crate
//! # #[cfg(feature = "service")]
//! use zbus::{connection::Builder, interface};
//! # #[cfg(feature = "service")]
//! use zoter::{Error, Passed, Store};
//!
//! # #[cfg(feature = "service")]
//! #[derive(Default)]
//! struct Greeter {
//!     greeted: u64,
//! }
//!
//! # #[cfg(feature = "service")]
//! #[interface(name = "org.zbus.Greeter")]
//! impl Greeter {
//!     fn greet(&mut self, name: &str) -> String {
//!         self.greeted += 1;
//!
//!         format!("Hello {name}! You are the visitor number {}.", self.greeted)
//!     }
//!
//!     // The state of the interface, which the hand-over carries to the next instance.
//!     #[zbus(save)]
//!     fn save(&self) -> u64 {
//!         self.greeted
//!     }
//!
//!     // What the interface of the next instance goes on from.
//!     #[zbus(resume)]
//!     fn resume(&mut self, greeted: u64) {
//!         self.greeted = greeted;
//!     }
//! }
//!
//! # // The example serves an interface, which needs the `service` feature.
//! # #[cfg(not(feature = "service"))]
//! # fn main() {}
//! # #[cfg(feature = "service")]
//! fn main() -> zbus::Result<()> {
//!     // The next instance takes the file descriptors of a hand-over out of the store under this
//!     // limit, and connects afresh if they don't fit.
//!     zoter::raise_fd_limit()?;
//!     // SAFETY: No other thread runs yet, so none reads or writes the environment meanwhile, and
//!     // nothing took the file descriptors that systemd passed.
//!     let mut passed = unsafe { Passed::from_env() }?;
//!     // The store that systemd keeps for the service, which has no socket of its own: its
//!     // clients wait in the bus. Without systemd there is none, and the service goes on without
//!     // it, as here when run as an example.
//!     let mut store = match Store::from_env("greeter", None) {
//!         Ok(store) => Some(store),
//!         Err(Error::NoManager) => None,
//!         Err(e) => return Err(e.into()),
//!     };
//!
//!     zbus::block_on(async {
//!         // Listen for the `SIGTERM` that systemd stops the service with before taking over,
//!         // which tells systemd that the service has started: a `SIGTERM` that comes while the
//!         // connection is built then waits for the build, rather than end the process and lose
//!         // the connection.
//!         let sigterm = sigterm();
//!         // What the previous instance handed over, if anything. systemd takes the service for
//!         // started from here on, whatever comes of it. A hand-over that can't be taken over, as
//!         // one whose file descriptors don't fit, is let go of, and the service connects afresh.
//!         let restored = match &mut store {
//!             Some(store) => store.take_over(&mut passed).unwrap_or_else(|e| {
//!                 eprintln!("Failed to take over from the previous instance: {e}");
//!
//!                 None
//!             }),
//!             None => None,
//!         };
//!         let conn = Builder::session()
//!             .take_over(restored)
//!             .name("org.zbus.Greeter")
//!             .serve_at("/org/zbus/Greeter", Greeter::default())
//!             .build()
//!             .await?;
//!
//!         // Serve the clients until systemd stops the service, as it does to restart it.
//!         sigterm.await;
//!         if let Some(store) = store {
//!             conn.hand_over(store).await?;
//!         }
//!
//!         Ok(())
//!     })
//! }
//!
//! /// Listen for the `SIGTERM` that systemd stops the service with, from now on, and give a future
//! /// that waits for it, through the signal handling of your async runtime, such as
//! /// `zruntime::signal::Signals` or `tokio::signal::unix::signal`. Tokio's has to be called
//! /// within a Tokio runtime, and `Passed::from_env` before the runtime starts its threads: build
//! /// the runtime yourself after it, rather than with `#[tokio::main]`, and take over within the
//! /// runtime, as here. This one gives a future that is ready at once, for the example to end.
//! fn sigterm() -> impl Future<Output = ()> {
//!     std::future::ready(())
//! }
//! ```
//!
//! zoter tells systemd that the service has started as the service takes over, which on a start
//! afresh is before the service has its name. So the bus has to be able to start the service
//! through systemd, for the calls that come in before then to wait in the bus rather than fail, but
//! for those that ask the bus not to start a service (`NO_AUTO_START`, as `busctl --auto-start=no`
//! sends), which fail meanwhile. The files of a service that restarts so, on the session bus, are:
//!
//! ```ini
//! # /usr/share/dbus-1/services/org.zbus.Greeter.service
//! [D-BUS Service]
//! Name=org.zbus.Greeter
//! # The bus has systemd start the service, and holds the calls to the name meanwhile.
//! Exec=/bin/false
//! SystemdService=greeter.service
//! ```
//!
//! ```ini
//! # /usr/lib/systemd/user/greeter.service
//! [Service]
//! # `Type=dbus` would have systemd wait for the name to change owner, which no restart through
//! # the store makes it do.
//! Type=notify
//! ExecStart=/usr/bin/greeter
//! # The memfd of the hand-over, and a socket that holds its file descriptors.
//! FileDescriptorStoreMax=2
//! ```
//!
//! `systemctl --user restart greeter` then restarts the service with its connection, which needs
//! systemd 254 or later. A stop, or a start after a stop, doesn't keep it: systemd closes the store
//! as the service stops for good. A service on the system bus connects to it (`Builder::system`),
//! and its files go in `/usr/share/dbus-1/system-services/`, where the D-Bus service file also
//! names the user to run it as (`User=`), and in `/usr/lib/systemd/system/`. A policy file of the
//! service, in `/usr/share/dbus-1/system.d/`, has to let that user own the name, and the clients
//! call the service, which the default policy of the system bus lets no one do.
//!
//! # How it goes
//!
//! 1. Use the connection as any other, for as long as it is yours: serve interfaces on it, make
//!    calls through it, or take its messages off the stream that [`Builder::build_message_stream`]
//!    builds along with it, which has had every one of them, from the first.
//! 2. Once it is time to hand the connection over, stop taking messages off that stream, if you
//!    take them yourself, and finish what you do with those that you took. The replies and the
//!    other messages that you send go out until the hand-over commits. If the methods of your
//!    interfaces leave work to be done once they returned, such as a signal that is to follow a
//!    reply, have it follow the response (`ResponseDispatchNotifier::followed_by`): the hand-over
//!    then waits for it, as for the methods.
//! 3. Call [`Connection::hand_over`], or [`MessageStream::hand_over`] on that stream, which hands
//!    the connection over with what the stream didn't yield. It prepares the hand-over, so that no
//!    send waits for the peer from then on, as [`Connection::prepare_hand_over`] does, which you
//!    can call yourself as early as you like for the sends meanwhile not to wait either. It has the
//!    object server take no more method calls, and waits for those that it has under way to be
//!    answered. Then it stops the connection reading, wherever the peer is in sending a message,
//!    saves the states of the interfaces that have one, and takes the connection apart, without
//!    waiting for the peer to take what was sent to it. What it stores is the socket, the messages
//!    that the connection read and that are yet to be dealt with ([Who gets each
//!    message](#who-gets-each-message) tells which), what the connection read off the socket after
//!    them and made no message of yet, what the connection took to send and didn't write, the file
//!    descriptors that came with all of those, the match rules that its streams hold at a bus, the
//!    well-known names that it owns or queues for, the states of the interfaces, and what a
//!    connection that goes on needs to know of this one.
//! 4. The next instance takes the hand-over out of the store (zoter's `Store::take_over`), and
//!    builds the connection that goes on with [`Builder::take_over`], with the interfaces
//!    (`Builder::serve_at`) and the stream (`build_message_stream`) that the one that was handed
//!    over had. Its interfaces go on from the states of those. It has the well-known names of the
//!    other one, and requests only those of the builder (`Builder::name`) that it doesn't have. It
//!    hands each message of the hand-over to those that are yet to get it before it reads the
//!    socket on from where the other one stopped, and meanwhile writes what the other one left
//!    unwritten, ahead of anything that it sends itself. The first stream that it makes for a match
//!    rule of the hand-over, as that of a proxy is, yields the signals that came in for the rule
//!    since the hand-over before any later ones ([What a bus keeps](#what-a-bus-keeps)). It can be
//!    handed over in turn.
//!
//! Nothing that the peer sent is lost on the way, nor anything that was sent to it, and nothing is
//! written to the socket from the commit of the hand-over until the connection that goes on writes,
//! so the peer sees nothing but a pause. A peer that doesn't read holds no hand-over up, unless a
//! [`Connection::flush`] to it is under way ([`Connection::hand_over`] tells more): what it doesn't
//! take goes on with the hand-over. A peer that closed its end of the connection, such as one that
//! sent a last message and went, is no exception, even once a send to it failed: what it sent is
//! handed over, and the connection that goes on comes to its end. For that, the connection keeps
//! what it read of such a peer and made no message of, the file descriptors that came with it
//! included, until it is handed over or dropped.
//!
//! A hand-over does wait for the method calls that the object server has under way, though, for as
//! long as their methods take, so bound it by a timeout. A hand-over that fails once it has stopped
//! the connection reading, or that is given up on then, such as by that timeout, leaves the
//! connection stopped reading, for good, and its object server takes no more method calls. Until it
//! commits, one through no stream can go again, through a clone of the connection. Once it has
//! committed, the connection is closed in this process, its clones too, and the next instance takes
//! over whatever the store kept. One through a stream takes along the messages that the stream was
//! yet to yield, so no later hand-over of the connection goes through: close the connection then,
//! which leaves the method calls that the object server didn't take unanswered. A hand-over that
//! fails before it stops the connection reading, as one through a stream does while the connection
//! has another stream without a match rule, leaves the connection reading on, for a later one to go
//! through, but a hand-over through a stream takes the stream along all the same.
//! [`Connection::hand_over`] and [`MessageStream::hand_over`] tell more.
//!
//! # Who gets each message
//!
//! Each message that the connection read is dealt with in this process, or handed over for the
//! connection that goes on to deal with it, and never both. Which it is depends on who takes the
//! message:
//!
//! * The stream that the connection is handed over through, if it is handed over through one, has
//!   had every message of the connection. Those that it yielded are yours, and those that it is yet
//!   to yield are handed over, for the stream that `build_message_stream` builds along with the
//!   connection that goes on.
//! * The object server answers the method calls that it took, and the others are handed over, for
//!   the object server that the connection that goes on is built with, which answers them through
//!   the interfaces that `Builder::serve_at` adds. It takes the method calls one after the other,
//!   waits for the method of a call before it takes the next one where the interface says so
//!   (`spawn = false`), and takes none from when the hand-over starts, so there can be calls that
//!   it didn't take.
//! * Everything else gets each message that the connection read until it stopped, and none of those
//!   is handed over for it. The streams for match rules, as the streams of proxies are, yield what
//!   was queued for them, and then end, and so do the streams without one of a connection that is
//!   handed over through none ([`Connection::hand_over`]). The signals for those match rules that
//!   come in after go to the streams for the same rules of the connection that goes on ([What a bus
//!   keeps](#what-a-bus-keeps)). A hand-over through a stream fails where the connection has
//!   another stream without a match rule, a clone of that stream included, which has the same
//!   messages ([`MessageStream::hand_over`] tells more). A method call that waits for its reply
//!   gets it if it came in by then, and fails otherwise, so wait for the calls that matter before
//!   you hand the connection over.
//!
//! A message that the stream and the object server both take, as each method call is, is handed
//! over for the one that is yet to get it only, or for both. So a method call that the object
//! server answered, and that the stream didn't yield, is one that the stream of the connection
//! that goes on yields, and that its object server doesn't answer again.
//!
//! # The state of the interfaces
//!
//! An interface that keeps a state of its own, such as what it holds for its clients, can carry it
//! over with the hand-over: mark the method of the interface that returns the state
//! `#[zbus(save)]`, and the one that takes it `#[zbus(resume)]`, as the `Greeter` above does. These
//! need the `service` feature, and are no methods of the interface on the bus. The interface that
//! goes on from the state is the one that the builder of the connection that goes on serves at the
//! same path, under the same name (`Builder::serve_at`). The build lets go of the states that no
//! such interface takes, so an interface that you add once the connection is built
//! (`ObjectServer::at`) starts afresh.
//!
//! The hand-over saves the states once the object server is done with its method calls and the
//! connection stopped reading, so that no call changes a state from then on, and fails where an
//! interface can't save its state, as one that carries file descriptors can't. A hand-over of a
//! connection that was handed over already, or that ended otherwise than by its peer closing its
//! end, saves none. Hand-overs of the connection at once save the states one at a time, so one that
//! waits for another that hands the connection over saves none either. A hand-over that fails after
//! interfaces saved their states, or whose future is dropped then, lets go of those states, and a
//! later hand-over of the connection, such as the one that you make after you let go of an
//! interface that can't save its state, has the interfaces save them again. zbus can't undo what
//! the method that saves a state does, so have it return a copy of the state and leave the
//! interface as it is. The connection that goes on has each interface go on from its state before
//! its object server serves the interface. A state that the interface can't read, as one of another
//! type than its method takes, which another version of the program may have saved, has
//! [`Builder::take_over`] connect afresh, as with nothing handed over. For the state of an
//! interface to go from one version of the program to the next,
//! make it a dict, a struct that derives `SerializeDict`, `DeserializeDict` and `Type` with
//! `#[zbus(signature = "dict")]`, and give each field that a version adds an `Option` type: a state
//! that lacks the field reads with `None` there, and a field of the state that the type lacks, as
//! one of a later version, is let go of.
//!
//! # What a bus keeps
//!
//! A bus has the connection that goes on as the one that was handed over: under its unique name,
//! which [`Builder::take_over`] gives the connection, and with the well-known names that it owns or
//! queues for. The hand-over carries those names over, with the flags that they were requested
//! with, as the connection has them once it took in each `NameAcquired` and `NameLost` signal of
//! them that it read, so the connection that goes on has them with no call to the bus. It learns of
//! what became of them since from the signals that come in for them after the hand-over (below). A
//! name that it lost meanwhile is as it would be had the connection not been handed over: if
//! another connection replaced it as the owner, the bus put it back in the queue of the name, where
//! it waits, unless it requested the name with `DO_NOT_QUEUE`. The build requests the names of the
//! builder (`Builder::name`) that the connection doesn't have, such as one that it had lost before
//! the hand-over, with the flags of the builder. A name that the connection has keeps the flags
//! that it was requested with, and stays the connection's if the builder doesn't name it, until you
//! release it (`Connection::release_name`). A request for a name that the connection doesn't have,
//! under way as the connection stops reading, fails, unless the bus answered it first, and the
//! hand-over holds the name only where the request was over by the time that the hand-over took the
//! names, as it doesn't wait for a request that waits for the bus to answer, which its program may
//! not poll before then. The bus may give the connection a name all the same, which the build then
//! asks for again where the builder names it. A release of a name lets go of it before its call to
//! the bus goes out, which the hand-over then carries over, if the connection didn't write it. A
//! release that waits to send its call as the hand-over takes the socket fails, as one does once
//! the connection stopped reading, and leaves the name to the hand-over: the bus gets either the
//! call or a connection that has the name, never both. A release whose future is dropped before it
//! wrote any of its call leaves the name with the bus alone, which a request of the name, as by a
//! build whose builder names it, gets back. A request of a name that the bus put the connection
//! back in the queue of, as another connection replaced it as the owner, keeps the name as it is
//! until the bus answers, unless it asks not to queue (`DO_NOT_QUEUE`), and so leaves it to the
//! hand-over: the bus keeps the connection in the queue, or gives it the name, which a
//! `NameAcquired` signal tells the connection that goes on of. One that asks not to queue lets go
//! of the name as a release does, as the bus then takes the connection out of the queue, unless it
//! gives the connection the name.
//!
//! The bus keeps the match rules of the connection too, and the hand-over carries those that the
//! streams of the connection hold over: those of its streams for match rules, those of the streams
//! of its proxies, and those through which it watches its well-known names, which are the rule of
//! the `NameAcquired` signals of a name that it waits in the queue for, or that the bus may put it
//! back in the queue of, and that of the `NameLost` signals of one that it lets another connection
//! take, as it does unless told otherwise (`Builder::allow_name_replacements`). Those are the
//! streams that the connection has as it stops reading for a hand-over, or comes to the end of the
//! input, as it does where the bus closed its end. The connection notes the rules of those streams
//! first, and only then ends them ([Who gets each message](#who-gets-each-message)), so your
//! program may drop a stream once it ended: its rule goes over all the same, with the first
//! hand-over that commits from then on, after any that fail. The connection that goes on holds the
//! signals that come in for each of those rules, the latest of them, up to as many as the queue of
//! the streams for the rule had room for, until it makes a stream for the same rule, as the stream
//! of a proxy for the same signals is, and as the build makes for each name. The first such stream
//! yields them first, with no call to the bus. Until it has caught up with them, its queue lets go
//! of the oldest of them once it's full, rather than stop the connection reading, so a call that
//! the program makes before it reads the stream gets its reply. So a signal for those rules reaches
//! the streams of the connection that was handed over, if that one read it before it stopped, or
//! else those of the one that goes on, unless more of them came in than it held. Of those, the
//! stream of a proxy to a well-known name yields only the signals of the connection that owns the
//! name as the stream is made, so it leaves out those of an owner that lost the name since the
//! hand-over. A proxy to a well-known name also lets go of the `NameOwnerChanged` signals of that
//! name that the connection holds as it makes its first stream of signals or starts to cache
//! properties. One built with `proxy::CacheProperties::Yes` starts to cache them before it is
//! handed out, unless it is of a `#[proxy]` type that declares no properties. So a stream of those
//! signals that the program makes later, as through `Proxy::receive_owner_changed`, misses them:
//! make it first, before any proxy to the name caches properties or makes another stream of
//! signals, on a proxy that caches properties lazily, as by default, or not at all. The signals
//! that the connection that was handed over read go to its own streams, though, and what its
//! program makes of those after the hand-over saved the states of the interfaces is lost with it.
//! So a service that keeps track of its clients through their `NameOwnerChanged` signals, such as
//! to let go of what it holds for them, can miss that of a client that disconnected just before the
//! hand-over: it checks each client that its state holds with `fdo::DBusProxy::name_has_owner` once
//! it took over.
//!
//! The hand-over removes the other rules that the bus may have for the connection, which no stream
//! holds: those of the other signals of its names, as of a name that it didn't get or let go of,
//! which the connection that goes on adds again if it requests the name, those whose addition the
//! bus had yet to answer, or that was given up on before it answered, and those whose removal the
//! bus had yet to answer, or answered no to, other than to say that it doesn't have them. It holds
//! a call that removes each from the bus, which the connection that goes on sends ahead of its own
//! messages, and so before it adds rules of its own, as any connection does. So the rules don't add
//! up with each hand-over, towards the limit that a bus sets, 512 by default on the system bus of
//! the reference implementation. A rule that the connection that goes on took over, and that it
//! made no stream for, is one of those to the next hand-over of that connection: the bus keeps it
//! until then, and the connection holds its signals all the same.
//!
//! The rules that you added yourself, through `fdo::DBusProxy::add_match_rule`, stay with the bus:
//! the connection keeps no track of them, so remove them before the hand-over. A bus removes a rule
//! by what it matches, whoever added it, so where you added a rule that the connection added too,
//! the hand-over can remove yours: as where the bus removed the rule of a stream that was dropped,
//! but the connection stopped reading before the answer came, and the hand-over removes the rule
//! once more.
//!
//! [`Builder::build_message_stream`]: super::Builder::build_message_stream
//! [`Builder::take_over`]: super::Builder::take_over
//! [`Connection::hand_over`]: crate::Connection::hand_over
//! [`Connection::flush`]: crate::Connection::flush
//! [`Connection::prepare_hand_over`]: crate::Connection::prepare_hand_over
//! [`MessageStream::hand_over`]: crate::MessageStream::hand_over

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    future::{Future, poll_fn},
    io, iter, mem,
    net::TcpStream,
    num::{NonZeroU32, NonZeroUsize},
    ops::BitOr,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
    pin::{Pin, pin},
    str,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::Poll,
    time::Duration,
};

use futures_core::Stream;
use zoter::{Store, Stored};
use zruntime::{
    Event, EventListener,
    broadcast::{InactiveReceiver, Receiver, TryRecvError, channel},
};

use super::{
    ConnectionInner, MsgBroadcaster,
    names::{NameSignals, NameStatus, RegisteredName, name_signal_rule},
    socket_write::Unwritten,
};
#[cfg(feature = "service")]
use crate::runtime::locks;
use crate::{
    Connection, Error, Guid, MatchRule, Message, ObjectPath, OwnedGuid, OwnedMatchRule,
    OwnedObjectPath, Result,
    connection::socket::{BoxedSplit, ReadHalf, Split},
    fdo::RequestNameFlags,
    log::{Instrument, debug, trace_span},
    message::{self, Flags, PrimaryHeader, header::MIN_MESSAGE_SIZE},
    names::{
        BusName, InterfaceName, MemberName, OwnedInterfaceName, OwnedUniqueName, WellKnownName,
    },
    runtime::{IoSource, io::fds_dropped_error},
    utils::next,
    wire::{
        Endian, LE,
        serialized::{Context, Data},
        signature,
    },
};

impl Connection {
    /// Hand this connection over to the next instance of the program through `store`, the file
    /// descriptor store of systemd, and return what was stored.
    ///
    /// The next instance goes on with the connection from where it stopped, through
    /// [`Builder::take_over`], while the clients of a service wait in the bus, which has the
    /// connection as the owner of its names meanwhile. [The module of the
    /// hand-over](crate::connection::handover) shows a D-Bus service that restarts through these
    /// two, and tells who gets each message that the connection read. This is for a connection
    /// whose messages its object server, its proxies and its method calls take, as those of a
    /// service. A connection whose messages you take off the stream that
    /// [`Builder::build_message_stream`] built along with it is handed over through that stream
    /// instead, with what the stream is yet to yield ([`MessageStream::hand_over`]). What is said
    /// here goes for both.
    ///
    /// This consumes the connection, as [`Connection::close`] does, and the connection is closed
    /// once it is handed over, whichever clone of it you look at. Where the hand-over fails before
    /// then, or is given up on, the connection lives on for as long as a clone of it does, as any
    /// connection: keep one to go on with it, or to hand it over again.
    ///
    /// This method is only available on Linux, with the `handover` feature.
    ///
    /// This proceeds in order, once the checks that fail before anything is done to the
    /// connection, which the errors below tell, have passed:
    ///
    /// 1. It prepares the hand-over, as [`Connection::prepare_hand_over`] does: from then on, for
    ///    good, no send waits for the peer to take what it sends, a send under way included.
    /// 2. With the `service` feature, it has the object server take no more method calls, for good,
    ///    and waits for it to be done with those that it has under way, while the connection reads
    ///    on. [The calls under way](#the-calls-under-way) tells more.
    /// 3. It stops the connection reading, wherever it is, even in the middle of a message.
    /// 4. It waits for the connection to have stopped.
    /// 5. With the `service` feature, it waits for the socket to be free, as in the next step, and
    ///    fails there, before any interface saves its state, where the connection is gone: closed
    ///    with [`Connection::close`], handed over, or ended otherwise than at the end of what the
    ///    peer sent. Then it saves the state of each interface of the object server that has one,
    ///    through the method of the interface that `#[zbus(save)]` marks (see `#[interface]`), one
    ///    interface after the other, each under its lock for reading: a guard of such an interface
    ///    for writing that is held meanwhile (`InterfaceRef::get_mut`) holds the hand-over up. It
    ///    takes no lock of an interface that has no state. [The module of the
    ///    hand-over](crate::connection::handover#the-state-of-the-interfaces) tells more.
    /// 6. It waits for the socket to be free (a second time with the `service` feature): a flush
    ///    under way ([`Connection::flush`]), which waits for the peer to take what the connection
    ///    has left to write, holds it until it is through. Nothing else here waits for the peer to
    ///    take anything, but a send that is under way, or that waits for the socket, such as that
    ///    of a method call, or of a request or a release of a name, can hold the hand-over up until
    ///    its future is polled again or dropped. So keep polling such a future while the hand-over
    ///    runs, or drop it: one that is kept without being polled, as by a `select!` whose branch
    ///    awaits the hand-over, holds it up for as long as it is kept.
    /// 7. It waits for the connection to take in the `NameAcquired` and `NameLost` signals of its
    ///    well-known names that it read, so that the hand-over holds the names as the connection
    ///    has them then. It doesn't wait for a request or a release of a name that waits for the
    ///    bus to answer, which fails as soon as it is polled, as the stop failed its call to the
    ///    bus, unless the bus answered it first: the hand-over holds the name of such a request
    ///    only where the connection had the name before it, as one that the bus put it back in the
    ///    queue of, which the request leaves as it is. A release, or a request with `DO_NOT_QUEUE`
    ///    of a name that the bus put the connection back in the queue of, lets go of the name
    ///    before its call goes out, which the hand-over carries over, if the connection didn't
    ///    write it: one that waits to send its call by then never sends it, and leaves the name to
    ///    the hand-over. One whose future was dropped before it wrote any of its call leaves the
    ///    name with the bus alone.
    /// 8. It commits. From then on nothing is written to the socket through the connection or any
    ///    clone of it: sends and flushes fail, and [`Connection::close`] does nothing to the
    ///    socket. The connection is closed, as [`Connection::is_closed`] and [`Connection::closed`]
    ///    tell. The socket is neither shut down nor closed, so the peer sees nothing but a pause.
    /// 9. It stores the hand-over ([`Store::hand_over`]), and waits up to 5 s for systemd to take
    ///    it, on the pool of threads that the runtime of the connection keeps for blocking work.
    ///    This process closes its descriptor of the socket then, whatever came of that.
    ///
    /// The hand-over holds the socket, the method calls that the object server didn't take, oldest
    /// first, as they are, then what the connection read off the socket after them and made no
    /// message of yet, with the file descriptors of all of those. It also holds what the
    /// connection took to send and didn't write, which the connection that takes over writes ahead
    /// of its own sends: the rest of a message that a send was dropped, or failed, in the middle of
    /// ([`Connection::send`] tells more), then the messages that sends kept once the hand-over was
    /// prepared. On a connection to a bus, it holds the match rules that its streams hold at the
    /// bus too, those of its proxies and of the names that it watches included, for the connection
    /// that takes over to go on with, and a call that removes each of the other rules that the bus
    /// may have for the connection, after those messages, which expects no reply: [the module of
    /// the hand-over](crate::connection::handover#what-a-bus-keeps) tells more. It holds the
    /// well-known names that the connection owns or queues for as well, with the flags that they
    /// were requested with, for the connection that takes over to have. With the `service`
    /// feature, it holds the states of the interfaces too, the only state of the program that it
    /// holds: keep what the next instance is to go on from in an interface.
    ///
    /// # The calls under way
    ///
    /// The object server takes the method calls that the connection reads one after the other, in
    /// the order that they came in. A call is under way from then until it is answered: until its
    /// reply is sent, or, if it expects none, until its method returned. The object server runs
    /// the methods of an interface that says `spawn = false` (see `#[interface]`) itself, so it
    /// only takes the call after such a call once it is done with that one. It hands every other
    /// call to a task of its own, and goes on to the next one, so any number of those can be under
    /// way at once.
    ///
    /// The hand-over waits for those calls, so that each is answered as at any other time: the
    /// connection reads on meanwhile, for the replies to the calls that their methods make to come
    /// in, and the signals that their proxies wait for. The work that follows a response
    /// (`ResponseDispatchNotifier::followed_by`) is part of its call, which is under way until
    /// that work is done, so the hand-over waits for it too.
    ///
    /// * It waits for as long as the methods and that work take, which is up to them, and to
    ///   whoever is to answer the calls that they make: bound it by a timeout
    ///   ([Cancellation](#cancellation)).
    /// * It waits for ever if you await it from a method of an interface of the connection, or from
    ///   the work that follows its response, whose call is under way. Have the method return first,
    ///   and hand the connection over from elsewhere.
    /// * The method calls that come in meanwhile are left for the object server of the connection
    ///   that takes over, and nothing bounds how many they are but the time that this waits.
    ///
    /// The hand-over waits for nothing else that a method left to be done once it returned, such
    /// as a task of your own that waits for the listener of a response
    /// (`ResponseDispatchNotifier::new`): the connection sends nothing more once it is handed
    /// over, so what such a task sends from then on fails.
    ///
    /// A stream of the connection that is full, and that nobody polls, holds all of this up, as
    /// the connection waits for room in it to queue a message there, and reads nothing
    /// meanwhile: the replies that the methods of the calls under way wait for don't come in,
    /// and the connection doesn't get to stop either. Take the messages off the other streams of
    /// the connection until they end, or let go of them.
    ///
    /// # A peer that closes its end
    ///
    /// The end of what the peer sends, as the peer closes its end of the connection, such as once
    /// it sent a last message, fails no hand-over that nothing else fails, whether the connection
    /// comes to it before the hand-over starts or while the hand-over stops the connection reading,
    /// and whether or not a send to the peer failed since, as sends do once the peer receives
    /// nothing more. The hand-over then hands over what the connection read, part of a message
    /// included, with the socket. The connection that takes over deals with the messages of what
    /// was read, then comes to the same end of the socket, and ends as this one would have. A
    /// connection that ended on anything else isn't handed over: see the errors below.
    ///
    /// For that, a connection that comes to that end keeps the part of a message that it read, if
    /// any, and the file descriptors that came in that no message took, until it is handed over or
    /// dropped, whether or not a hand-over is to come. Closing it doesn't let go of them.
    ///
    /// # While the connection is stopped
    ///
    /// From the third step on, the connection receives no more messages. Its streams yield what
    /// was queued for them and then end, with no error before their `None`, and so do the streams
    /// of proxies. The method calls that wait for their replies fail with an I/O error
    /// ([`Error::InputOutput`]) of kind [`NotConnected`](std::io::ErrorKind::NotConnected), as no
    /// reply comes in any more. Those made since fail the same way before they are sent, and so
    /// does [`MessageStream::for_match_rule`]. Messages that expect no reply, such as replies and
    /// signals, are sent until the hand-over commits, as far as the socket takes them, and the
    /// hand-over holds the rest.
    ///
    /// # Cancellation
    ///
    /// The future can be dropped before it resolves, such as to bound the hand-over by a timeout:
    /// the method of a call under way takes as long as it likes, and a peer that doesn't read can
    /// hold a flush under way up for as long as it likes. If the future was polled by then, the
    /// hand-over is prepared, the object server takes no more method calls, and the connection has
    /// stopped reading, for good, even where the hand-over was still waiting for the calls under
    /// way: hand a clone of the connection over again, or close it. The method calls that the
    /// object server didn't take stay with the connection for a later hand-over, and go unanswered
    /// without one. A future dropped before it was ever polled does nothing to the connection,
    /// which reads on. Once the hand-over has committed, the store goes on regardless, and the next
    /// instance takes over what it stored.
    ///
    /// # Errors
    ///
    /// * [`Error::Unsupported`], before anything is done to the connection, which reads on, for a
    ///   connection that runs over a socket that zbus doesn't drive, whose hand-over can't go to
    ///   another process: a [`Socket`](super::Socket) of your own, a `Channel`, or the pipes of a
    ///   `unixexec:` address.
    /// * [`Error::InputOutput`], with nothing taken out of the connection, and nothing stored, if:
    ///   * the connection ended before it stopped reading, otherwise than at the end of what the
    ///     peer sent: reading the socket failed, a message was invalid, or the runtime dropped the
    ///     task that reads it;
    ///   * it was closed with [`Connection::close`], or it was handed over already;
    ///   * a hand-over through a stream of the connection stopped it reading before
    ///     ([`MessageStream::hand_over`] tells why);
    ///   * the kernel dropped file descriptors that came in over the socket, as Linux does where
    ///     the process has as many open as it may: the connection that takes over couldn't tell
    ///     which messages those that come in after them are for. If they were dropped before the
    ///     hand-over starts, and no send is under way then, it fails on this before anything is
    ///     done to the connection, which reads on;
    ///   * the socket fails to be duplicated, as when the process has too many file descriptors
    ///     open.
    ///
    ///   The hand-over is then prepared, the object server takes no more method calls, and the
    ///   connection has stopped reading, unless it ended before, or the hand-over failed before
    ///   anything was done to it.
    /// * With the `service` feature, as an interface fails to save its state, with nothing taken
    ///   out of the connection: with an I/O error ([`Error::InputOutput`]) of kind
    ///   [`InvalidInput`](std::io::ErrorKind::InvalidInput) for a state that carries file
    ///   descriptors, which a hand-over can't save, or as the serialization of the state fails. The
    ///   hand-over is then prepared, the object server takes no more method calls, and the
    ///   connection has stopped reading: let go of the interface (`ObjectServer::remove`), or have
    ///   it save a state that it can, and hand the connection over again.
    /// * [`Error::Handover`] as [`Store::hand_over`] fails, once the connection is handed over and
    ///   its socket closed in this process. The store may have taken all of the hand-over all the
    ///   same, as where systemd only took too long to say so, or part of it, so the next instance
    ///   takes over as usual ([`Store::take_over`]): it goes on with the connection where the store
    ///   has all of it, and removes what there is of it otherwise, in which case the clients of a
    ///   service see it restart, as without a hand-over.
    ///
    /// [`Builder::build_message_stream`]: super::Builder::build_message_stream
    /// [`Builder::take_over`]: super::Builder::take_over
    /// [`MessageStream::for_match_rule`]: crate::MessageStream::for_match_rule
    /// [`MessageStream::hand_over`]: crate::MessageStream::hand_over
    /// [`Store::hand_over`]: zoter::Store::hand_over
    /// [`Store::take_over`]: zoter::Store::take_over
    pub async fn hand_over(self, store: Store) -> Result<Stored> {
        self.store_hand_over(None, store).await
    }

    /// Hand this connection over through the queue of a stream, if any, and store the hand-over in
    /// `store`, as [`Connection::hand_over`] and [`MessageStream::hand_over`] do.
    ///
    /// [`MessageStream::hand_over`]: crate::MessageStream::hand_over
    pub(crate) async fn store_hand_over(
        &self,
        queue: Option<&mut Receiver<Result<Message>>>,
        store: Store,
    ) -> Result<Stored> {
        // Once the connection is handed over, a hand-over that the store can't take would cost it
        // for nothing.
        if !self.inner.savable {
            return Err(Error::Unsupported);
        }
        let handover = self.hand_over_through(queue).await?;
        let stored = self
            .inner
            .runtime
            .spawn_blocking(move || store.hand_over(&[][..], [(0, handover)]))
            .await?;

        Ok(stored)
    }

    /// Hand this connection over through no stream, as [`Connection::hand_over`] does, but for the
    /// store, for a connection in this process to go on from where it stopped
    /// ([`Builder::handover`]).
    ///
    /// [`Builder::handover`]: super::Builder::handover
    #[cfg(all(test, feature = "p2p"))]
    pub(crate) async fn take_handover(self) -> Result<Handover> {
        self.hand_over_through(None).await
    }

    /// Hand this connection over, through the queue of a stream, if any, which goes with the
    /// stream, whatever comes of the hand-over. These are the steps that [`Connection::hand_over`]
    /// documents, up to the store.
    pub(crate) async fn hand_over_through(
        &self,
        queue: Option<&mut Receiver<Result<Message>>>,
    ) -> Result<Handover> {
        self.ensure_whole().await?;
        self.claim(queue.is_some())?;
        // What the hand-over takes off the queue of the stream, oldest first: messages, and the
        // error that the reader ended on, if it came to the end of the input.
        let mut taken = VecDeque::new();
        let mut through = queue.map(|queue| Through {
            queue,
            taken: &mut taken,
        });
        // From here on, for good, no send waits for the peer, a send under way included, which
        // lets go of the socket once it is polled again, so that the hand-over doesn't wait for the
        // peer either.
        // There is nothing to prepare over a write half of your own that can't resume writes, as
        // sends over it wait for the half, and so does the hand-over, for a send under way.
        self.prepare_hand_over();
        {
            // The connection stops reading once the object server is done with the calls that it
            // has under way, or as soon as the hand-over is given up on, whichever comes first.
            let _stop = StopReading(self);
            #[cfg(feature = "service")]
            self.finish_calls(&mut through).await;
        }
        taking(&mut through, self.stopped()).await;
        // Nothing more is queued once the reader ended.
        if let Some(through) = &mut through {
            through.take_rest();
            // A stream without a match rule that was made meanwhile may have had what the
            // hand-over holds.
            self.inner.socket_status.stop.alone()?;
        }
        // A reader that stopped, or came to the end of the input, ended the streams of the
        // connection, so the task of the object server ends, once it got the calls that were
        // queued for it, all of which it leaves.
        #[cfg(feature = "service")]
        if self.inner.socket_status.stop.ended_streams()
            && let Some(calls) = self.inner.calls.existing()
        {
            calls.ended().await;
        }
        // One hand-over at a time saves the states and takes the connection apart, so that one that
        // waits for another that hands the connection over finds it gone, and saves no state. A
        // failure, or a drop of the future, lets the next one go on.
        #[cfg(feature = "service")]
        let _committing = self.inner.socket_status.stop.committing.lock().await;
        // A connection that was handed over, or that ended otherwise than by its peer closing its
        // end, fails before any interface saves its state, which runs code of the program.
        #[cfg(feature = "service")]
        self.ensure_not_gone().await?;
        #[cfg(feature = "service")]
        let states = self.save_states().await?;

        let handover = self
            .take_apart(through.map(|through| through.taken))
            .await?;
        #[cfg(feature = "service")]
        let handover = Handover { states, ..handover };

        Ok(handover)
    }

    /// Fail as `take_apart` does where the connection was handed over already, was closed
    /// ([`Connection::close`]), or ended before it stopped reading otherwise than at the end of
    /// what the peer sent, which a connection is handed over at. `take_apart` checks again, under
    /// the lock of the socket, for what comes after this.
    #[cfg(feature = "service")]
    async fn ensure_not_gone(&self) -> Result<()> {
        let stop = &self.inner.socket_status.stop;
        if stop.handed_over() {
            return Err(not_connected("the connection was handed over already").into());
        }
        if self.inner.socket_write.lock().await.is_shut_down() {
            return Err(not_connected("the connection was closed").into());
        }
        if stop.failed() {
            return Err(not_connected("the connection ended before it stopped reading").into());
        }

        Ok(())
    }

    /// The states of the interfaces of the object server of the connection that have one
    /// (`#[zbus(save)]`), as they save them, each under the lock of its interface for reading.
    ///
    /// It fails as an interface fails to save its state.
    #[cfg(feature = "service")]
    async fn save_states(&self) -> Result<Vec<SavedState>> {
        let Some(server) = self.inner.object_server.get() else {
            return Ok(Vec::new());
        };
        // Taken out of the tree under its lock, and saved clear of it, as a save runs the code of
        // its interface, which takes as long as it likes.
        let interfaces = server.root().read().await.interfaces_with_state();
        let mut states = Vec::new();
        for (path, interface, iface) in interfaces {
            let Some(state) = iface.instance.read().await.save_state().await else {
                continue;
            };
            let state = state?;
            states.push(SavedState {
                path,
                interface: interface.into(),
                signature: state.signature,
                data: state.data,
            });
        }

        Ok(states)
    }

    /// Have the object server take no more method calls, for good, and wait for it to be done with
    /// those that it has under way, while the connection reads on, for the replies to the calls
    /// that their methods wait for to come in. The object server leaves the method calls that come
    /// in meanwhile, and the hand-over takes what is queued on its stream, if it goes through one,
    /// so that the connection never waits for room to queue a message.
    #[cfg(feature = "service")]
    async fn finish_calls(&self, through: &mut Option<Through<'_>>) {
        // A connection with no object server has no calls to wait for, and one that it gets from
        // now on takes none.
        let Some(calls) = self.inner.calls.existing() else {
            return;
        };
        calls.hold();
        taking(through, calls.idle()).await;
    }

    /// Fail if a send that was cut off midway left part of a message in the socket, or if the
    /// kernel dropped file descriptors that came in over it, as `take_apart` then does, but before
    /// the connection stops reading, so that it reads on. A send under way holds the socket, and
    /// only `take_apart` finds out how it went, once it is through.
    async fn ensure_whole(&self) -> Result<()> {
        let mut lock = pin!(self.inner.socket_write.lock());
        let write = poll_fn(|cx| Poll::Ready(lock.as_mut().poll(cx))).await;
        let Poll::Ready(write) = write else {
            return Ok(());
        };
        if write.is_torn() {
            return Err(torn());
        }
        if write.fds_dropped() {
            return Err(fds_dropped_error().into());
        }

        Ok(())
    }

    /// Claim the connection for a hand-over through a stream, if `through_stream`, unless its
    /// reader can't stop, or a hand-over through a stream claimed it before, which this hand-over
    /// then fails on.
    fn claim(&self, through_stream: bool) -> Result<()> {
        let stop = &self.inner.socket_status.stop;
        if !stop.can_stop.load(Ordering::Acquire) {
            return Err(Error::Unsupported);
        }

        stop.claim(through_stream)
    }

    /// Ask the reader to stop reading the socket, wherever it is in a message.
    ///
    /// This applies to every clone of the connection, and does nothing the second time, or on a
    /// connection that is closed already, which goes on ending as a closed one does, rather than
    /// be taken for one that stopped.
    fn stop_reading(&self) {
        if self.inner.is_closed() {
            return;
        }
        let stop = &self.inner.socket_status.stop;
        if !stop.asked.swap(true, Ordering::AcqRel) {
            stop.asked_event.notify(usize::MAX);
        }
    }

    /// Wait for the reader to have stopped, or for the connection to have ended.
    async fn stopped(&self) {
        let inner = &*self.inner;
        let stop = &inner.socket_status.stop;
        loop {
            let mut ended = stop.reader_end_event.listen();
            let mut closed = inner.closed_listener();
            if !stop.reading() || inner.is_closed() {
                return;
            }
            poll_fn(|cx| {
                if Pin::new(&mut ended).poll(cx).is_ready()
                    || Pin::new(&mut closed).poll(cx).is_ready()
                {
                    return Poll::Ready(());
                }

                Poll::Pending
            })
            .await;
        }
    }

    /// Take the connection apart, once its reader stopped or came to the end of the input, with
    /// the messages of `taken`, which the hand-over took off the stream that it goes through, if
    /// any, and those that the object server left, ahead of what the reader read, and with the
    /// well-known names of the connection.
    ///
    /// The messages stay in `taken`, and with the object server, unless the connection is handed
    /// over. An error in `taken` is that which the reader ended on, as it came to the end of the
    /// input, and goes with them then.
    async fn take_apart(&self, taken: Option<&mut VecDeque<Result<Message>>>) -> Result<Handover> {
        let inner = &*self.inner;
        let stop = &inner.socket_status.stop;
        // Under the lock that every send, flush, shutdown and hand-over takes. A send over a write
        // half of your own that can't resume writes holds it until it is through, and so does a
        // flush, which waits for the peer to take what the connection has left to write. Any other
        // send lets go of it once it is polled again, as the hand-over is prepared, and so does one
        // that was waiting for it: one that is no longer polled holds it until it is dropped.
        let mut guard = inner.socket_write.lock().await;
        // Under the lock of the socket, under which a release of a name, or a request with
        // `DO_NOT_QUEUE` of one that the bus put the connection back in the queue of, lets go of
        // the name before it sends its call, so the hand-over holds the name only where the call
        // never goes out.
        let names = self.names_to_hand_over().await;
        let write = &mut *guard;
        let mut end = stop
            .reader_end
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if matches!(*end, ReaderEnd::HandedOver) {
            return Err(not_connected("the connection was handed over already").into());
        }
        // Set before the socket is shut down, under the lock that is held here, so a closed
        // connection whose reader then came to the end of the input is not taken for one whose
        // peer closed its end.
        if write.is_shut_down() {
            return Err(not_connected("the connection was closed").into());
        }
        let (ReaderEnd::Stopped(parts) | ReaderEnd::Ended(parts)) = &*end else {
            return Err(not_connected("the connection ended before it stopped reading").into());
        };
        if write.is_torn() {
            return Err(torn());
        }
        // The connection that takes over could give the descriptors that come in after those that
        // the kernel dropped to the messages that were read here.
        if write.fds_dropped() {
            return Err(fds_dropped_error().into());
        }
        // The match rules that the bus may have for the connection, as it was asked to add them,
        // under the lock of the socket, which a call that asks takes to send, once it counted its
        // rule. Those that still had subscribers as the connection stopped reading, such as its
        // streams, go with the hand-over, for the connection that takes over to go on with, and a
        // call that removes each of the others, for it to send ahead of its own messages, so that
        // the rules don't add up to those that it adds. A write half of your own that can't resume
        // writes leaves nothing for it to send, so those rules stay.
        let (rules, removals) =
            self.rules_to_hand_over(&parts.watched, inner.can_prepare_hand_over)?;
        // The last step that can fail, so that a failure commits nothing. The messages keep their
        // descriptors, which the hand-over borrows from them, as other streams may hold them too.
        let duplicate = write
            .source()
            .map(|(source, kind)| dup(source).map(|socket| (socket, *kind)))
            .transpose()?;

        // Nothing fails or waits from here on, so the connection is either handed over whole, or
        // not at all.
        let (ReaderEnd::Stopped(parts) | ReaderEnd::Ended(parts)) =
            mem::replace(&mut *end, ReaderEnd::HandedOver)
        else {
            unreachable!("the reader stopped or ended, as the hand-over found under its lock");
        };
        drop(end);
        stop.reader_end_event.notify(usize::MAX);
        // What the connection has left to write goes with the hand-over, the rest of a message
        // that a send was cut off in the middle of first, for the connection that takes over to
        // write ahead of its own sends.
        let (write_half, writes, mut unwritten) = write
            .take_half()
            .expect("the write half is only taken by a hand-over, which there was none of");
        unwritten.kept.extend(removals);
        inner.socket_status.closed.store(true, Ordering::Release);
        inner.socket_status.closed_event.notify(usize::MAX);
        drop(guard);

        let ReadParts {
            half: read_half,
            queued: taken_over,
            unread_bytes: tail,
            unread_fds: tail_fds,
            watched: _,
        } = parts;
        // The error that the reader ended on, if any, is no message to hand over. An object server
        // that ever took calls had every method call that it doesn't leave.
        #[cfg(feature = "service")]
        let mut left = inner
            .calls
            .existing()
            .filter(|calls| calls.started())
            .map(|calls| calls.take_left());
        #[cfg(not(feature = "service"))]
        let left = None;
        // The object server was handed its calls, of those that the connection took over, ahead
        // of the reader, so it may have left some that the reader is yet to yield.
        #[cfg(feature = "service")]
        let taken_over = {
            let mut taken_over = taken_over;
            if let Some(left) = &mut left
                && !taken_over.is_empty()
            {
                let first = stop.taken_over_len() - taken_over.len() + 1;
                left_unyielded(&mut taken_over, left, first as u64);
            }

            taken_over
        };
        // Most connections have nothing of either here, and so nothing to sort out.
        let mut queued = if taken.as_ref().is_none_or(|taken| taken.is_empty())
            && left.as_ref().is_none_or(VecDeque::is_empty)
        {
            Vec::new()
        } else {
            let unyielded = taken.map(|taken| taken.drain(..).flatten());

            unread(unyielded, left, |msg| stop.had_before(msg))
        };
        // The messages that the reader was yet to yield, of those that the connection took over,
        // come after those that it yielded, and those had them who had them before.
        queued.extend(taken_over);
        let socket = match duplicate {
            Some((socket, kind)) => {
                // The runtime stops watching the socket as the halves, and the handle that the
                // connection wrote it directly through, go, while their descriptor of it is still
                // open, and then that descriptor is closed.
                drop(read_half);
                drop(write_half);
                drop(writes);

                kind.stream(socket)
            }
            // A connection that goes on over the halves writes the socket as this one did.
            None => HandoverSocket::Socket(Split::with_writes(read_half, write_half, writes)),
        };

        Ok(Handover {
            socket,
            server_guid: inner.server_guid.clone(),
            unique_name: self.unique_name().cloned(),
            unix_fd_passing: inner.cap_unix_fd,
            #[cfg(feature = "p2p")]
            p2p: !self.is_bus(),
            next_serial: message::header::next_serial(),
            queued,
            tail,
            tail_fds,
            unwritten,
            rules,
            states: Vec::new(),
            names,
        })
    }

    /// The well-known names of the connection, as it has them once it took in every
    /// `NameAcquired` and `NameLost` signal of them that its reader read: a reader that stopped,
    /// or came to the end of the input, ended the streams that the tasks that watch the names take
    /// those signals off, so each of those tasks ends once it took in what was queued for it.
    /// There are none where the reader did neither, which the hand-over fails on as it takes the
    /// connection apart. A request for a name that is under way isn't waited for, as its program
    /// may not poll it again before the hand-over is over: the name of one that the bus answered
    /// before the reader stopped goes over only where the request goes on before this takes the
    /// names, or where the connection had the name before the request, as one that the bus put it
    /// back in the queue of, which a request without `DO_NOT_QUEUE` leaves as it is. Taken under
    /// the lock of the socket, under which a release of a name, or a request with `DO_NOT_QUEUE` of
    /// one that the bus put the connection back in the queue of, lets go of the name and then sends
    /// its call, so the name of such a call under way is here only where the call never goes out.
    async fn names_to_hand_over(&self) -> Vec<HeldName> {
        let inner = &*self.inner;
        if !inner.socket_status.stop.ended_streams() {
            return Vec::new();
        }
        loop {
            inner.name_watches.ended().await;
            let names = inner.registered_names.lock().await;
            // A task that watches a name starts under the lock, as a request for a name that the
            // bus answered before the connection stopped reading goes on, which the wait may have
            // missed, as the program may poll the request at any time.
            if inner.name_watches.none_left() {
                return names
                    .iter()
                    .map(|(name, registered)| HeldName {
                        name: name.clone(),
                        flags: registered.flags,
                        status: registered.status,
                    })
                    .collect();
            }
        }
    }

    /// Write what the connection that this one took over left unwritten, if anything, on a task of
    /// its own, as a send writes it ahead of its own messages: waiting on the socket until a
    /// hand-over of this connection is prepared, which leaves the rest for the hand-over.
    ///
    /// The task holds the write half of the connection, and the connection holds the task, so
    /// that the drop of the connection ends the write, as a close does
    /// ([`Connection::stop_writing_left`]).
    pub(super) fn write_left(&self) {
        if self.unwritten_len() == 0 {
            return;
        }
        let socket_write = self.inner.socket_write.clone();
        let writing = async move {
            let mut write = socket_write.lock().await;
            if let Err(e) = write.write_left().await {
                debug!("Failed to write what the connection that was handed over left: {e}");
            }
        };
        let task_name = "Write what the connection that was handed over left";
        let task = self
            .inner
            .runtime
            .spawn(task_name, writing.instrument(trace_span!("write_left")));
        *self
            .inner
            .writing_left
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(task);
    }

    /// End the write of what the connection that this one took over left unwritten
    /// ([`Connection::write_left`]), if it is under way, which lets go of the rest, as a close of
    /// the connection lets go of anything else that it is yet to write.
    pub(super) fn stop_writing_left(&self) {
        // Dropped as this returns, clear of the lock of its slot, which cancels the task, and so
        // lets go of the write half that it locked.
        let _writing = self
            .inner
            .writing_left
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    /// Request each of `names` with `flags`, for a connection that a build connects afresh in place
    /// of one that was handed over and couldn't be taken over, which the bus may still have as the
    /// owner of the names, until it finds its socket closed. So where a name has another owner,
    /// this asks again each time that its owner changes, for up to [`NAME_WAIT`] in all for each
    /// name, on the clock of the runtime, the calls to the bus included, before it fails with
    /// [`Error::NameTaken`].
    pub(super) async fn request_names_in_place<'n, N>(
        &self,
        names: N,
        flags: RequestNameFlags,
    ) -> Result<()>
    where
        N: IntoIterator<Item = WellKnownName<'n>>,
    {
        let mut rules = Vec::new();
        for name in names {
            rules.extend(self.request_name_in_place(name, flags).await?);
        }
        // Only once the connection has all of its names: where a name fails, the build closes the
        // connection, and the bus removes the rules along with it.
        for rule in rules {
            self.queue_remove_match(rule);
        }

        Ok(())
    }

    /// Request `name` as [`Connection::request_names_in_place`] does, and give the rule of the
    /// `NameOwnerChanged` signals of `name` that it waited for, if it waited, for the caller to
    /// remove.
    ///
    /// It asks for the name first as a build that connects as usual does, with no rule of its own,
    /// as most of the time the name is free by then, or the bus lets this connection take it over
    /// from the one that was handed over. The stream that the build builds along with the
    /// connection, if any, so needs no more room than usual for what comes in before the build is
    /// over, which nothing takes off it meanwhile.
    async fn request_name_in_place(
        &self,
        name: WellKnownName<'_>,
        flags: RequestNameFlags,
    ) -> Result<Option<OwnedMatchRule>> {
        let requesting = async {
            match self.request_name_with_flags(name.clone(), flags).await {
                Err(Error::NameTaken) => (),
                requested => return requested.map(|_| None),
            }
            let rule = OwnedMatchRule::from(
                MatchRule::fdo_signal_builder("NameOwnerChanged")
                    .arg(0, name.as_ref())
                    .build()?,
            );
            // Added with no stream, whose drop would leave a task that removes the rule, and that
            // holds the connection until the bus answers: `request_names_in_place` removes it once
            // the connection has all of its names.
            let mut changes = self.add_match(rule.clone(), None).await?;
            loop {
                // Asked for again once the rule is in place, as the owner may have changed before.
                match self.request_name_with_flags(name.clone(), flags).await {
                    Err(Error::NameTaken) => (),
                    requested => return requested.map(|_| Some(rule)),
                }
                // The connection ended.
                if next(&mut changes).await.is_none() {
                    return Err(Error::NameTaken);
                }
            }
        };
        let timed = self
            .inner
            .runtime
            .timeout(async { Ok(requesting.await) }, NAME_WAIT)
            .await;
        match timed {
            Ok(requested) => requested,
            // The name kept another owner for all of the wait, or the bus didn't answer.
            Err(_) => Err(Error::NameTaken),
        }
    }

    /// The match rules that the bus may have for the connection
    /// ([`ConnectionInner::rules_at_bus`]), for a hand-over: those that the connection has streams
    /// for, and that are of those `watched` as it stopped reading ([`watched`]), which the
    /// hand-over carries over, and, where `removing`, a call to the bus that removes each of the
    /// others, for each time that it may have it, and that expects no reply, as the connection
    /// takes in none once it is handed over. The bus answers no to one for a rule that it doesn't
    /// have, which is harmless.
    ///
    /// A rule that the connection counts streams for, but that nothing watched, is one of the
    /// others, such as a rule of the signals of a name that the connection let go of, whose removal
    /// the stop came before, or that of the owner of the name of a proxy with no stream. A stream
    /// that goes once the connection was asked to stop reading, or once its reader came to the end
    /// of the input, still counts ([`Connection::remove_match`]): the reader noted the rules that
    /// were `watched` before it ended the streams, and the first hand-over that commits from then
    /// on, after any that fail, carries those over, whether their streams are gone since or not.
    ///
    /// A rule that is carried over is not removed even the times that the bus may have it to
    /// spare, as the bus removes a rule by what it matches, and a removal of a spare that the bus
    /// doesn't have removes the one that it has. Its count goes with it, for a later hand-over to
    /// remove them all once no stream holds the rule.
    fn rules_to_hand_over(
        &self,
        watched: &HashSet<OwnedMatchRule>,
        removing: bool,
    ) -> Result<(Vec<HeldRule>, Vec<Message>)> {
        let rules = self.rules_at_bus();
        let mut held = Vec::new();
        let mut removals = Vec::new();
        for (rule, at_bus) in rules.iter() {
            match &at_bus.held {
                // With as much room as the queue has now, however its streams made it.
                Some(queue) if watched.contains(rule) => held.push(HeldRule {
                    rule: rule.clone(),
                    times: at_bus.times,
                    capacity: queue.capacity(),
                }),
                _ if removing => {
                    for _ in 0..at_bus.times {
                        removals.push(self.removal(rule)?);
                    }
                }
                _ => (),
            }
        }

        Ok((held, removals))
    }

    /// A call to the bus that removes `rule`, and that expects no reply.
    fn removal(&self, rule: &OwnedMatchRule) -> Result<Message> {
        self.method_call_builder(
            Some(BusName::WellKnown(
                WellKnownName::from_static_str_unchecked("org.freedesktop.DBus"),
            )),
            ObjectPath::from_static_str_unchecked("/org/freedesktop/DBus"),
            Some(InterfaceName::from_static_str_unchecked(
                "org.freedesktop.DBus",
            )),
            MemberName::from_static_str_unchecked("RemoveMatch"),
            Flags::NO_REPLY_EXPECTED,
        )
        .build(rule)
    }

    /// Count `rule` as one that the bus is asked to add, and may add, whether it answers or not.
    pub(super) fn asked_to_add(&self, rule: &OwnedMatchRule) {
        self.rules_at_bus().entry(rule.clone()).or_default().times += 1;
    }

    /// Count `rule` as one that the bus answered no to adding, or removed, or answered that it
    /// doesn't have.
    pub(super) fn refused_or_removed(&self, rule: &OwnedMatchRule) {
        let mut rules = self.rules_at_bus();
        if let Some(at_bus) = rules.get_mut(rule) {
            at_bus.times -= 1;
            if at_bus.times == 0 {
                rules.remove(rule);
            }
        }
    }

    /// Note that the connection has streams for `rule`, which share `queue`, if the bus has the
    /// rule: a hand-over carries it over from then on, with as much room as the queue has then.
    pub(super) fn holds(&self, rule: &OwnedMatchRule, queue: &InactiveReceiver<Result<Message>>) {
        if let Some(at_bus) = self.rules_at_bus().get_mut(rule) {
            at_bus.held = Some(queue.clone());
        }
    }

    /// Note that the connection has no more streams for `rule`: a hand-over removes it from then
    /// on, rather than carry it over.
    pub(super) fn lets_go_of(&self, rule: &OwnedMatchRule) {
        if let Some(at_bus) = self.rules_at_bus().get_mut(rule) {
            at_bus.held = None;
        }
    }

    /// Go on with `rules`, which the connection takes over: each with a queue that holds the
    /// signals that come in for it until the connection has a stream for it. Called before the
    /// reader starts, which broadcasts to the queues from the first message.
    pub(super) async fn take_over_rules(&self, rules: Vec<HeldRule>) {
        let mut senders = self.inner.msg_senders.lock().await;
        let mut at_bus = self.rules_at_bus();
        for HeldRule {
            rule,
            times,
            capacity,
        } in rules
        {
            let (sender, mut queue) = channel(capacity);
            queue.set_await_active(false);
            // Nothing takes the signals off the queue until a stream for the rule does, which may
            // be never, so it lets go of the oldest once it is full, rather than hold the reader
            // up, until the streams for the rule have caught up with it (`MessageStream`). The
            // connection's own receivers of the signals of its names, which `request_name` and
            // `take_over_names` take, leave it so for good, as of those signals, the latest is what
            // counts.
            queue.set_overflow(true);
            senders.insert(Some(rule.clone()), sender);
            at_bus.insert(
                rule,
                AtBus {
                    times,
                    held: None,
                    queue: Some(queue),
                },
            );
        }
    }

    /// Go on with `names`, the well-known names of the connection that this one took over, as that
    /// one had them: watch each for the signals that tell how its ownership changes, from the
    /// first that comes in for it since the hand-over on. A hand-over holds the match rules of
    /// those signals (`Handover::from_record` checks that it does), which the bus has already, so
    /// this takes the queues that the connection keeps for them (`take_over_rules`), with no call
    /// to the bus. Called once those are taken over, and before the reader starts, which then holds
    /// up nothing that this waits for.
    pub(super) async fn take_over_names(&self, names: Vec<HeldName>) -> Result<()> {
        let mut registered = self.inner.registered_names.lock().await;
        // The tasks that watch the names watch each from the first signal that comes in for it.
        let from = message::Sequence::default();
        for HeldName {
            name,
            flags,
            status,
        } in names
        {
            // A peer-to-peer connection has its names to itself, and no signal changes the status
            // of a name that the connection owns and lets no other connection take.
            let watch = if self.is_bus() && status.can_change(flags) {
                let take_over = |rule| self.take_over_signals(rule);
                let signals = NameSignals::new(self, &name, flags, take_over).await?;

                self.watch_name(&name, flags, status, signals, from)
            } else {
                None
            };
            registered.insert(name, RegisteredName::new(flags, status, from, watch));
        }

        Ok(())
    }

    /// A stream of the signals of `rule`, that of the `NameAcquired` or `NameLost` signals of the
    /// bus of a well-known name, out of the queue that the connection keeps for the rule, which it
    /// took over. Where the connection has no such queue, which it has for each name of a hand-over
    /// that `Handover::from_record` gives, this fails, rather than add the rule at the bus, whose
    /// answer no reader takes in yet.
    async fn take_over_signals(&self, rule: OwnedMatchRule) -> Result<Receiver<Result<Message>>> {
        let queued = self
            .rules_at_bus()
            .get(&rule)
            .is_some_and(|at_bus| at_bus.queue.is_some());
        if !queued {
            return Err(malformed());
        }

        self.add_match(rule, None).await
    }

    /// The queue of `rule`, if the connection took the rule over and has no stream for it yet:
    /// the bus has the rule already, and the queue holds the signals that came in for it since.
    pub(super) fn take_queue(&self, rule: &OwnedMatchRule) -> Option<Receiver<Result<Message>>> {
        self.rules_at_bus().get_mut(rule)?.queue.take()
    }

    fn rules_at_bus(&self) -> std::sync::MutexGuard<'_, HashMap<OwnedMatchRule, AtBus>> {
        self.inner
            .rules_at_bus
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// What a connection knows of a match rule that the bus may have for it
/// ([`ConnectionInner::rules_at_bus`]).
#[derive(Debug, Default)]
pub(super) struct AtBus {
    /// How many times the bus may have the rule.
    times: usize,
    /// The queue of the streams of the connection for the rule, while it has streams for it, from
    /// when the bus answered that it added the rule, or from the first stream for a rule that the
    /// connection took over: a hand-over carries such a rule over to the connection that goes on,
    /// where the queue still had a subscriber as the connection stopped reading, whether a signal
    /// came in for it or not, with as much room as the queue has then, and removes the others. A
    /// stream that goes once the connection was asked to stop reading, or its reader came to the
    /// end of the input, leaves it to the hand-over ([`Connection::remove_match`]).
    held: Option<InactiveReceiver<Result<Message>>>,
    /// The queue of a rule that the connection took over and has no stream for yet, which holds
    /// the signals that came in for it since, for the first stream for it to yield.
    queue: Option<Receiver<Result<Message>>>,
}

/// A match rule that the bus has for a connection that is handed over, and that the connection
/// has streams for, which the connection that goes on takes over rather than add again ([What a
/// bus keeps](self#what-a-bus-keeps)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeldRule {
    pub(super) rule: OwnedMatchRule,
    /// How many times the bus may have the rule: once for sure, and once more for each addition of
    /// it that got no answer, and for each removal of it that the bus answered no to otherwise
    /// than by saying that it doesn't have it.
    pub(super) times: usize,
    /// The room in the queue of the streams for the rule.
    pub(super) capacity: NonZeroUsize,
}

/// A well-known name that a connection that is handed over owns, or waits in the queue of, once it
/// took in every `NameAcquired` and `NameLost` signal of the name that it read, which the
/// connection that goes on has from there, rather than ask the bus for it again ([What a bus
/// keeps](self#what-a-bus-keeps)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeldName {
    pub(super) name: WellKnownName<'static>,
    /// The flags that the name was requested with.
    pub(super) flags: RequestNameFlags,
    /// Whether the connection owns the name, or how it came to wait in its queue.
    pub(super) status: NameStatus,
}

/// A connection taken apart by a hand-over ([`Connection::hand_over`], or
/// [`MessageStream::hand_over`]), or put back together out of the record that the store kept of it
/// ([`Restore::restore`]), for the connection that takes over ([`Builder::take_over`]) to go on
/// from where it stopped. It is the item of the hand-over that zbus stores ([`Save`]). Nothing in
/// a hand-over changes once it exists.
///
/// The hand-over of a connection over a socket that zbus doesn't drive, such as a `Channel`, has no
/// record: its halves can only go on in this process ([`Save::saved_len`]), which zbus's own tests
/// do through `Builder::handover`.
///
/// What the hand-over holds of what the peer sent is the messages that the stream that the
/// connection was handed over through didn't yield, and the method calls that its object server
/// didn't take, each with whether the other of the two had it, then what was read after them and
/// made no message of yet: whole messages, and the start of one that the peer was in the middle of
/// sending, which can be as long as the longest message that D-Bus allows (128 MiB).
///
/// What the hand-over holds of what was sent to the peer is the rest of a message that a send was
/// cut off in the middle of, and the messages that sends kept once the hand-over was prepared
/// ([`Connection::prepare_hand_over`]), which nothing bounds but how much the peer didn't take,
/// then, for a connection to a bus, a call that removes each match rule that the bus may have for
/// the connection and that no stream of it holds, unless the connection runs over a write half of
/// your own that can't resume writes.
///
/// For a connection to a bus, the hand-over also holds the match rules that its streams hold at
/// the bus, those of its proxies and of the names that it watches included, for the connection
/// that takes over to go on with ([What a bus keeps](crate::connection::handover#what-a-bus-keeps)
/// tells more).
///
/// With the `service` feature, the hand-over also holds the state of each interface of the object
/// server of the connection that has one, which the interface saves (`#[zbus(save)]`), for the
/// interface at the same path in the connection that takes over to go on from
/// (`#[zbus(resume)]`).
///
/// [`Builder::take_over`]: super::Builder::take_over
/// [`Connection::hand_over`]: crate::Connection::hand_over
/// [`Connection::prepare_hand_over`]: crate::Connection::prepare_hand_over
/// [`MessageStream::hand_over`]: crate::MessageStream::hand_over
/// [`Save`]: zoter::Save
/// [`Save::saved_len`]: zoter::Save::saved_len
/// [`Restore::restore`]: zoter::Restore::restore
#[must_use = "dropping a `Handover` closes the descriptors that it holds, which disconnects the \
              peer unless they were passed on"]
pub(crate) struct Handover {
    /// The socket of the connection.
    pub(super) socket: HandoverSocket,
    /// The GUID of the server end of the connection.
    pub(super) server_guid: OwnedGuid,
    /// The unique name of the connection, if it has one: for a connection to a bus, the one that
    /// the bus knows it by, which the connection that goes on keeps, rather than say `Hello`
    /// again.
    pub(super) unique_name: Option<OwnedUniqueName>,
    /// Whether the two ends of the connection agreed to pass file descriptors.
    pub(super) unix_fd_passing: bool,
    /// Whether the connection is a peer-to-peer one rather than one to a bus.
    #[cfg(feature = "p2p")]
    pub(super) p2p: bool,
    /// The serial number that the process was to give the next message that it builds, which the
    /// connection that goes on gives its messages from on, so that a reply to a method call made
    /// before the hand-over isn't taken for the reply to one made after it.
    pub(super) next_serial: NonZeroU32,
    /// The messages that the connection read and that its stream, its object server or both are
    /// yet to get, oldest first, with their file descriptors, each with those of the two that had
    /// it.
    pub(super) queued: Vec<(Message, Had)>,
    /// What was read off the socket after them and made no message of yet, from the start of a
    /// message: the tail of what was read.
    pub(super) tail: Vec<u8>,
    /// The file descriptors that came in with the tail and that no message took, in the order that
    /// they came in.
    pub(super) tail_fds: Vec<OwnedFd>,
    /// What the connection took to send and didn't write.
    pub(super) unwritten: Unwritten,
    /// The match rules that the bus has for the connection and that its streams hold.
    pub(super) rules: Vec<HeldRule>,
    /// The states of the interfaces of the object server of the connection that have one.
    pub(super) states: Vec<SavedState>,
    /// The well-known names that the connection owns or waits in the queue of.
    pub(super) names: Vec<HeldName>,
}

impl Handover {
    /// How many bytes were read off the socket and are handed over: those of the messages that the
    /// stream of the connection didn't yield, or that its object server didn't take, then whatever
    /// was read after them.
    pub(crate) fn unread_len(&self) -> usize {
        len_of(self.queued()) + self.tail.len()
    }

    /// How many bytes the connection took to send and didn't write: the rest of a message that a
    /// write ended in the middle of, if any, then whole messages, which the connection that takes
    /// over writes ahead of its own sends.
    pub(crate) fn unwritten_len(&self) -> usize {
        self.unwritten.len()
    }
}

/// The record of the hand-over, and its file descriptors, to pass on to another process, such as
/// through the file descriptor store of systemd, which [`Handover`]'s [`zoter::Restore`] impl
/// gives the hand-over back from.
impl zoter::Save for Handover {
    /// The exact length of the record that [`Save::save`] writes, a multiple of 8, or `None`
    /// for the hand-over of a connection over a socket of your own, which only goes on in this
    /// process: a [`Socket`] of yours, a `Channel`, or the pipes of a `unixexec:` address.
    ///
    /// [`Socket`]: super::Socket
    /// [`Save::save`]: zoter::Save::save
    fn saved_len(&self) -> Option<usize> {
        match self.socket {
            HandoverSocket::Socket(_) => None,
            _ => Some(self.layout(&self.rule_strings()).len),
        }
    }

    /// Copy the record of the hand-over into `dest`, which can be any memory, at any address, such
    /// as the place of the connection in a file that is mapped into memory.
    ///
    /// `dest` is to be exactly [`Save::saved_len`] bytes long. Each of its bytes is written
    /// once, the padding of the record included, and the bytes that the hand-over holds are copied
    /// once, from where it holds them. The hand-over is left as it was, so a caller that gives up
    /// on passing it on can still go on with it in this process, once it took back the descriptors
    /// that it passed on.
    ///
    /// A version of zbus that can't read the record, as another version may not, refuses it, and
    /// `Builder::take_over` then connects afresh.
    ///
    /// # Errors
    ///
    /// Nothing is written on an error. The error is one of:
    ///
    /// * [`zoter::Error::Io`] of kind [`io::ErrorKind::Unsupported`] if the connection runs over a
    ///   socket of your own. Such a hand-over can't be saved, and its `saved_len` is `None`.
    /// * [`zoter::Error::Io`] of kind [`io::ErrorKind::InvalidInput`] if `dest` is not `saved_len`
    ///   bytes long, or if the hand-over has more messages, file descriptors, match rules, states
    ///   of interfaces or well-known names than a record can count (4 billion), a match rule whose
    ///   queue has room for more messages than that, or a match rule or a state longer than a
    ///   record can tell (4 GiB).
    ///
    /// [`Save::saved_len`]: zoter::Save::saved_len
    fn save(&self, dest: &mut [u8]) -> zoter::Result<()> {
        let kind = match &self.socket {
            HandoverSocket::UnixStream(_) => UNIX_STREAM,
            HandoverSocket::TcpStream(_) => TCP_STREAM,
            HandoverSocket::Socket(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the hand-over of a connection over a socket of your own has no record",
                )
                .into());
            }
        };
        let rules = self.rule_strings();
        let layout = self.layout(&rules);
        if dest.len() != layout.len {
            return Err(invalid_input("the memory is not as long as the record").into());
        }
        let kept = &self.unwritten.kept;
        let counts = self.counts(&rules)?;
        let name = self.unique_name.as_ref().map_or("", |name| name.as_str());
        let mut flags = 0;
        if self.unix_fd_passing {
            flags |= FD_PASSING;
        }
        #[cfg(feature = "p2p")]
        if self.p2p {
            flags |= P2P;
        }
        // The GUID in the form of 32 hex digits that D-Bus gives it, whatever form it was given in.
        let mut guid = [0; 32];
        uuid::Uuid::try_parse(self.server_guid.as_str())
            .expect("a GUID is a UUID")
            .as_simple()
            .encode_lower(&mut guid);
        let rest = self.unwritten.rest();

        // Nothing fails from here on.
        let mut record = Record(dest);
        record.put(MAGIC);
        record.put(&MAJOR.to_le_bytes());
        // 104 bytes and those of a unique name, which has 255 at most.
        record.put(&(layout.header_len as u16).to_le_bytes());
        // A feature only where the record holds what it is for, so that a version of zbus that
        // doesn't know the feature restores the records that hold nothing of the kind, if it knows
        // the features that they need.
        record.put(&layout.features.to_le_bytes());
        record.put(&(layout.len as u64).to_le_bytes());
        record.put(&[kind, flags, name.len() as u8, 0]);
        record.put(&self.next_serial.get().to_le_bytes());
        for count in counts {
            record.put(&(count as u32).to_le_bytes());
        }
        for len in [layout.inbound, layout.outbound, rest.len()] {
            record.put(&(len as u64).to_le_bytes());
        }
        record.put(&guid);
        record.put(name.as_bytes());
        record.zeros(layout.header_len - NAME - name.len());
        for msg in self.queued().chain(kept) {
            record.put(&(msg.data().len() as u32).to_le_bytes());
            record.put(&(msg.data().fds().len() as u32).to_le_bytes());
        }
        if layout.features & HAD != 0 {
            for (_, had) in &self.queued {
                record.put(&[had.0]);
            }
            record.zeros(layout.had_len - self.queued.len());
        }
        for msg in self.queued() {
            record.put(msg.data());
        }
        record.put(&self.tail);
        record.zeros(layout.inbound.next_multiple_of(8) - layout.inbound);
        record.put(rest);
        for msg in kept {
            record.put(msg.data());
        }
        record.zeros(layout.outbound.next_multiple_of(8) - layout.outbound);
        if layout.features & RULES != 0 {
            record.put(&(rules.len() as u32).to_le_bytes());
            record.zeros(4);
            for (rule, held) in rules.iter().zip(&self.rules) {
                for count in [rule.len(), held.times, held.capacity.get()] {
                    record.put(&(count as u32).to_le_bytes());
                }
            }
            for rule in &rules {
                record.put(rule.as_bytes());
            }
            record.zeros(layout.rules.next_multiple_of(8) - layout.rules);
        }
        if layout.features & STATES != 0 {
            record.put(&(self.states.len() as u32).to_le_bytes());
            record.zeros(4);
            for len in self.states.iter().flat_map(SavedState::lens) {
                record.put(&(len as u32).to_le_bytes());
            }
            for state in &self.states {
                record.put(state.path.as_bytes());
                record.put(state.interface.as_bytes());
                record.put(state.signature.as_bytes());
                record.put(state.data.bytes());
            }
            record.zeros(layout.states.next_multiple_of(8) - layout.states);
        }
        if layout.features & NAMES != 0 {
            record.put(&(self.names.len() as u32).to_le_bytes());
            record.zeros(4);
            for held in &self.names {
                let len = held.name.as_str().len() as u32;
                for field in [len, held.flags.bits(), held.status.record_code()] {
                    record.put(&field.to_le_bytes());
                }
            }
            for held in &self.names {
                record.put(held.name.as_str().as_bytes());
            }
            record.zeros(layout.names.next_multiple_of(8) - layout.names);
        }
        debug_assert!(
            record.0.is_empty(),
            "the record is longer than what was copied into it"
        );

        Ok(())
    }

    /// The file descriptors to pass on with the record, in the order that [`Restore::restore`]
    /// takes them: that of the socket, then those of the messages that the connection read and
    /// hands over, in their order, those that came in with what was read after them, and those of
    /// the messages that the connection took to send and didn't write, in their order. There are
    /// none for a hand-over whose [`Save::saved_len`] is `None`.
    ///
    /// They are borrowed, so none is duplicated, and this can't fail on the limit of descriptors
    /// that a process may have open. That of the socket is close-on-exec in a hand-over that
    /// [`Connection::hand_over`](crate::Connection::hand_over) gave, and so are those that came in
    /// with messages, as zbus receives them so, and all those of a restored hand-over, as zoter
    /// hands them out so.
    ///
    /// [`Save::saved_len`]: zoter::Save::saved_len
    /// [`Restore::restore`]: zoter::Restore::restore
    fn fds(&self) -> Vec<BorrowedFd<'_>> {
        let socket = match &self.socket {
            HandoverSocket::UnixStream(socket) => socket.as_fd(),
            HandoverSocket::TcpStream(socket) => socket.as_fd(),
            HandoverSocket::Socket(_) => return Vec::new(),
        };
        let kept = &self.unwritten.kept;

        iter::once(socket)
            .chain(fds_of(self.queued()))
            .chain(self.tail_fds.iter().map(AsFd::as_fd))
            .chain(fds_of(kept))
            .collect()
    }
}

/// The hand-over that [`zoter::Save`] saved, out of its record and its file descriptors.
impl zoter::Restore for Handover {
    type Error = Error;

    /// The hand-over that [`Save::save`] copied into `record`, given exactly those bytes, at
    /// any address, with the file descriptors that [`Save::fds`] gave, in their order, in this
    /// process or in another one.
    ///
    /// This copies what it needs out of `record` before it returns.
    ///
    /// # Errors
    ///
    /// * [`Error::Unsupported`] for a record that this version of zbus can't read, as one that a
    ///   later version saved may be, and for the record of a peer-to-peer connection in a build
    ///   without the `p2p` feature.
    /// * An I/O error ([`Error::InputOutput`]) of kind `InvalidData` for anything else that is not
    ///   a record that `save` copied, and for a number of file descriptors other than the one that
    ///   it counts.
    ///
    /// The file descriptors are closed on an error.
    ///
    /// [`Save::save`]: zoter::Save::save
    /// [`Save::fds`]: zoter::Save::fds
    fn restore(record: &[u8], fds: Vec<OwnedFd>) -> Result<Handover> {
        Handover::from_record(record, fds)
    }
}

impl Handover {
    /// The hand-over that `record` holds, with `fds`, as [`zoter::Restore::restore`] documents.
    fn from_record(record: &[u8], fds: Vec<OwnedFd>) -> Result<Handover> {
        if record.get(..MAGIC.len()) != Some(MAGIC) {
            return Err(malformed());
        }
        match u16::from_le_bytes(field(record, 8)?) {
            MAJOR => (),
            major if major > MAJOR => return Err(Error::Unsupported),
            _ => return Err(malformed()),
        }
        let features = u32::from_le_bytes(field(record, 12)?);
        if features & !KNOWN_FEATURES != 0 {
            return Err(Error::Unsupported);
        }
        let [kind, flags, name_len, _] = field(record, 24)?;
        #[cfg(not(feature = "p2p"))]
        if flags & P2P != 0 {
            return Err(Error::Unsupported);
        }
        let header_len = usize::from(u16::from_le_bytes(field(record, 10)?));
        let name_len = usize::from(name_len);
        // A later minor version of the format adds fields at the end of the header, which this
        // skips, as it reads the fields that it knows only.
        if header_len % 8 != 0
            || header_len < (NAME + name_len).next_multiple_of(8)
            || len_at(record, 16)? != record.len()
        {
            return Err(malformed());
        }
        let next_serial = NonZeroU32::new(u32::from_le_bytes(field(record, 28)?));
        let next_serial = next_serial.ok_or_else(malformed)?;
        let count_at = |at| field(record, at).map(|count| u32::from_le_bytes(count) as usize);
        let (fd_count, queued, tail_fds, kept) =
            (count_at(32)?, count_at(36)?, count_at(40)?, count_at(44)?);
        let (inbound, outbound) = (len_at(record, 48)?, len_at(record, 56)?);
        let rest = len_at(record, 64)?;
        // The socket's descriptor comes first. Counted without adding to `fd_count`, which can
        // overflow on a 32-bit target.
        if fds.len().checked_sub(1) != Some(fd_count) {
            return Err(malformed());
        }
        let server_guid = str::from_utf8(bytes(record, 72, 32)?).map_err(|_| malformed())?;
        let server_guid = Guid::try_from(server_guid).map_err(|_| malformed())?;
        let unique_name = match bytes(record, NAME, name_len)? {
            [] => None,
            name => {
                let name = str::from_utf8(name).map_err(|_| malformed())?;

                Some(OwnedUniqueName::try_from(name).map_err(|_| malformed())?)
            }
        };

        // The table, who had each of the messages that were queued, if the record tells, the
        // inbound bytes, the outbound ones, then the match rules, the states of the interfaces and
        // the well-known names, each if the record has them, in that order, and each of those but
        // the table padded to a multiple of 8, up to the end of the record.
        let table_len = queued
            .checked_add(kept)
            .and_then(|entries| entries.checked_mul(8))
            .ok_or_else(malformed)?;
        let table = bytes(record, header_len, table_len)?;
        let table_end = header_len + table_len;
        let (had, had_end) = match features & HAD {
            0 => (None, table_end),
            _ => {
                let (had, end) = section(record, table_end, queued)?;

                (Some(had), end)
            }
        };
        let (mut inbound, inbound_end) = section(record, had_end, inbound)?;
        let (outbound, outbound_end) = section(record, inbound_end, outbound)?;
        let (rules, rules_end) = match features & RULES {
            0 => (Vec::new(), outbound_end),
            _ => rules_at(record, outbound_end)?,
        };
        // Only a bus has match rules for a connection.
        if flags & P2P != 0 && !rules.is_empty() {
            return Err(malformed());
        }
        let (states, states_end) = match features & STATES {
            0 => (Vec::new(), rules_end),
            _ => states_at(record, rules_end)?,
        };
        let (names, end) = match features & NAMES {
            0 => (Vec::new(), states_end),
            _ => names_at(record, states_end)?,
        };
        for held in &names {
            let never_queues = held.flags.contains(RequestNameFlags::DO_NOT_QUEUE);
            // A peer-to-peer connection has its names to itself, so it waits in the queue of none,
            // and no connection waits in the queue of a name that it asked not to queue for.
            if held.status != NameStatus::Owner && (flags & P2P != 0 || never_queues) {
                return Err(malformed());
            }
            if flags & P2P != 0 || !held.status.can_change(held.flags) {
                continue;
            }
            // A connection to a bus watches a name whose status a signal can change through the
            // rule of its `NameAcquired` signals, unless it asked not to queue for the name, and
            // through that of its `NameLost` ones, where it lets another connection take the name
            // (`NameSignals::new`), which the hand-over carries over with the name, for the
            // connection that goes on to watch it through, with no call to the bus.
            let watched = [
                (!never_queues).then_some("NameAcquired"),
                held.flags
                    .contains(RequestNameFlags::ALLOW_REPLACEMENT)
                    .then_some("NameLost"),
            ];
            for member in watched.into_iter().flatten() {
                let rule = name_signal_rule(member, &held.name)?;
                if !rules.iter().any(|carried| carried.rule == rule) {
                    return Err(malformed());
                }
            }
        }
        if end != record.len() {
            return Err(malformed());
        }
        let (rest, mut outbound) = outbound.split_at_checked(rest).ok_or_else(malformed)?;
        let (queued_table, kept_table) = table.split_at(8 * queued);

        let mut fds = fds.into_iter();
        let mut socket = || fds.next().expect("the descriptors were counted");
        let socket = match kind {
            UNIX_STREAM => HandoverSocket::UnixStream(UnixStream::from(socket())),
            TCP_STREAM => HandoverSocket::TcpStream(TcpStream::from(socket())),
            _ => return Err(malformed()),
        };
        // A record that doesn't tell who had its messages is one whose messages nobody had.
        let mut had = had.unwrap_or_default().iter().copied();
        let queued = queued_table
            .as_chunks::<8>()
            .0
            .iter()
            .map(|entry| {
                let had = Had::from_record(had.next().unwrap_or(0))?;

                Ok((framed(entry, &mut inbound, &mut fds)?, had))
            })
            .collect::<Result<Vec<_>>>()?;
        let tail = inbound.to_vec();
        let tail_fds: Vec<_> = fds.by_ref().take(tail_fds).collect();
        let tail_fds_counted = tail_fds.len() == count_at(40)?;
        let kept = kept_table
            .as_chunks::<8>()
            .0
            .iter()
            .map(|entry| framed(entry, &mut outbound, &mut fds))
            .collect::<Result<VecDeque<_>>>()?;
        // Each message took as many bytes and descriptors as the table gives it, so these are
        // those that the record counts if none is left over, and none ran short.
        if !outbound.is_empty() || !tail_fds_counted || fds.next().is_some() {
            return Err(malformed());
        }
        // What is left of a message that a write ended in the middle of goes out as bytes, as
        // they are.
        let cut = (!rest.is_empty()).then(|| (Data::new(rest.to_vec(), Context::new(LE, 0)), 0));

        Ok(Handover {
            socket,
            server_guid: server_guid.to_owned().into(),
            unique_name,
            unix_fd_passing: flags & FD_PASSING != 0,
            #[cfg(feature = "p2p")]
            p2p: flags & P2P != 0,
            next_serial,
            queued,
            tail,
            tail_fds,
            unwritten: Unwritten { cut, kept },
            rules,
            states,
            names,
        })
    }

    /// The counts of the record of the hand-over: of the file descriptors that come after that of
    /// the socket, of the messages that were read and are handed over, of the file descriptors of
    /// the tail, and of the whole messages that were left to write.
    ///
    /// It fails with [`io::ErrorKind::InvalidInput`] where one of those, of the lengths and the
    /// counts of the messages in its table, of the count of the match rules and the length of
    /// each of `rules`, their strings, and the times and the room of each, of the count of the
    /// states of the interfaces and their lengths, or of the count of the well-known names, is
    /// more than a record can count.
    fn counts(&self, rules: &[String]) -> io::Result<[usize; 4]> {
        let kept = &self.unwritten.kept;
        let tail_fds = self.tail_fds.len();
        let counts = [
            fd_count_of(self.queued()) + tail_fds + fd_count_of(kept),
            self.queued.len(),
            tail_fds,
            kept.len(),
        ];
        // Each count of the record takes 4 bytes, and so does each of those in its table.
        let mut table = self
            .queued()
            .chain(kept)
            .flat_map(|msg| [msg.data().len(), msg.data().fds().len()]);
        if counts
            .iter()
            .copied()
            .chain(&mut table)
            .any(|count| u32::try_from(count).is_err())
        {
            return Err(invalid_input(
                "too many messages or file descriptors for a record",
            ));
        }
        // So do the count of the match rules, and the length, the times and the room of each.
        if u32::try_from(self.rules.len()).is_err()
            || rules
                .iter()
                .zip(&self.rules)
                .flat_map(|(rule, held)| [rule.len(), held.times, held.capacity.get()])
                .any(|count| u32::try_from(count).is_err())
        {
            return Err(invalid_input("too many match rules for a record"));
        }
        // So do the count of the states of the interfaces and each of their lengths.
        if u32::try_from(self.states.len()).is_err()
            || self
                .states
                .iter()
                .flat_map(SavedState::lens)
                .any(|len| u32::try_from(len).is_err())
        {
            return Err(invalid_input(
                "too many states, or too long a state, for a record",
            ));
        }
        // So does the count of the well-known names, which are 255 bytes long at most.
        if u32::try_from(self.names.len()).is_err() {
            return Err(invalid_input("too many well-known names for a record"));
        }

        Ok(counts)
    }

    /// The messages that the connection read and hands over, oldest first.
    fn queued(&self) -> impl Iterator<Item = &Message> {
        self.queued.iter().map(|(msg, _)| msg)
    }

    /// The match rules of the hand-over, as strings, in their order, which the record holds, for
    /// what lays the record out, checks it and writes it to share.
    fn rule_strings(&self) -> Vec<String> {
        self.rules
            .iter()
            .map(|held| held.rule.to_string())
            .collect()
    }

    /// How the record of the hand-over is laid out, with `rules`, the strings of its match rules.
    fn layout(&self, rules: &[String]) -> Layout {
        let name = self
            .unique_name
            .as_ref()
            .map_or(0, |name| name.as_str().len());
        let header_len = (NAME + name).next_multiple_of(8);
        let kept = &self.unwritten.kept;
        let table_len = 8 * (self.queued.len() + kept.len());
        // Who had each message only takes room in a record if someone had one of them.
        let (features, had_len) = match self.queued.iter().any(|(_, had)| *had != Had::NONE) {
            true => (HAD, self.queued.len().next_multiple_of(8)),
            false => (0, 0),
        };
        let inbound = len_of(self.queued()) + self.tail.len();
        let outbound = self.unwritten.rest().len() + len_of(kept);
        // The match rules only take room in a record that has some.
        let (features, rules) = match self.rules.is_empty() {
            true => (features, 0),
            false => {
                let lens: usize = rules.iter().map(String::len).sum();

                (features | RULES, 8 + 12 * self.rules.len() + lens)
            }
        };
        // So do the states.
        let (features, states) = match self.states.is_empty() {
            true => (features, 0),
            false => {
                let lens: usize = self.states.iter().flat_map(SavedState::lens).sum();

                (features | STATES, 8 + 16 * self.states.len() + lens)
            }
        };
        // And so do the names.
        let (features, names) = match self.names.is_empty() {
            true => (features, 0),
            false => {
                let lens: usize = self.names.iter().map(|held| held.name.as_str().len()).sum();

                (features | NAMES, 8 + 12 * self.names.len() + lens)
            }
        };
        let len = header_len
            + table_len
            + had_len
            + inbound.next_multiple_of(8)
            + outbound.next_multiple_of(8)
            + rules.next_multiple_of(8)
            + states.next_multiple_of(8)
            + names.next_multiple_of(8);

        Layout {
            header_len,
            features,
            had_len,
            inbound,
            outbound,
            rules,
            states,
            names,
            len,
        }
    }
}

/// Shows the kind of socket, the unique name, and how many bytes and file descriptors were left
/// unread and unwritten, rather than which: the bytes can be as many as the longest message that
/// D-Bus allows.
impl fmt::Debug for Handover {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kept = &self.unwritten.kept;

        f.debug_struct("Handover")
            .field("socket", &self.socket)
            .field("unique_name", &self.unique_name)
            .field("unread_len", &self.unread_len())
            .field(
                "unread_fds",
                &(fd_count_of(self.queued()) + self.tail_fds.len()),
            )
            .field("unwritten_len", &self.unwritten_len())
            .field("unwritten_fds", &fd_count_of(kept))
            .field("rules", &self.rules.len())
            .field("states", &self.states.len())
            .field("names", &self.names.len())
            .finish_non_exhaustive()
    }
}

/// The socket of a connection that was handed over.
pub(super) enum HandoverSocket {
    /// A unix-domain stream that zbus drove itself: the only descriptor of it that zbus kept,
    /// which the hand-over made, in non-blocking mode, as zbus switched the socket to that.
    UnixStream(UnixStream),
    /// A TCP stream that zbus drove itself, as for `UnixStream`.
    TcpStream(TcpStream),
    /// The halves of any other socket, which can only go on in this process. Those that zbus made
    /// run on the runtime of the connection that they came from, so they need it to keep running.
    Socket(BoxedSplit),
}

/// Shows the kind of socket, and its descriptor if any, rather than the halves of a socket of your
/// own, of which a read half can hold bytes.
impl fmt::Debug for HandoverSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnixStream(socket) => f.debug_tuple("UnixStream").field(socket).finish(),
            Self::TcpStream(socket) => f.debug_tuple("TcpStream").field(socket).finish(),
            Self::Socket(_) => f.write_str("Socket"),
        }
    }
}

/// How long the build of a connection that connects afresh in place of one that was handed over and
/// couldn't be taken over waits for each of its names to be its own, as the bus may have the
/// connection that was handed over as their owner until it finds its socket closed.
const NAME_WAIT: Duration = Duration::from_secs(5);

/// The stream that a connection is handed over through: its queue, and what the hand-over took off
/// it.
struct Through<'s> {
    queue: &'s mut Receiver<Result<Message>>,
    taken: &'s mut VecDeque<Result<Message>>,
}

impl Through<'_> {
    /// Wait for `done`, while taking what is queued on the stream off it, oldest first.
    ///
    /// Each message taken off makes room for one that the reader waits to queue, so a reader that
    /// waits for room in the stream gets it, and goes on, or stops: nobody else takes messages off
    /// the stream now.
    async fn take_while<F>(&mut self, done: F) -> F::Output
    where
        F: Future,
    {
        let mut done = pin!(done);

        poll_fn(|cx| {
            while let Poll::Ready(Some(msg)) = Pin::new(&mut *self.queue).poll_next(cx) {
                self.taken.push_back(msg);
            }

            done.as_mut().poll(cx)
        })
        .await
    }

    /// Take what is left on the queue of the stream off it.
    fn take_rest(&mut self) {
        loop {
            match self.queue.try_recv() {
                Ok(msg) => self.taken.push_back(msg),
                // As the stream itself would, this goes on from the oldest message still queued.
                Err(TryRecvError::Overflowed(_)) => continue,
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
    }
}

/// Wait for `done`, while taking what is queued on the stream of `through` off it, if the
/// hand-over goes through one.
async fn taking<F>(through: &mut Option<Through<'_>>, done: F) -> F::Output
where
    F: Future,
{
    match through {
        Some(through) => through.take_while(done).await,
        None => done.await,
    }
}

/// Asks its connection to stop reading, as it is dropped.
struct StopReading<'c>(&'c Connection);

impl Drop for StopReading<'_> {
    fn drop(&mut self) {
        self.0.stop_reading();
    }
}

/// Take the calls that the reader is yet to yield out of `left`, the calls that the object server
/// left. They are among `taken_over`, what the reader is yet to yield of the messages that the
/// connection took over, from the position `first` on: the object server was handed them ahead
/// of the reader, as calls that it had from then on. They go on from `taken_over`, as calls that
/// no object server had.
#[cfg(feature = "service")]
fn left_unyielded(
    taken_over: &mut VecDeque<(Message, Had)>,
    left: &mut VecDeque<Message>,
    first: u64,
) {
    left.retain(|call| {
        let unyielded = call
            .recv_position()
            .get()
            .checked_sub(first)
            .and_then(|at| taken_over.get_mut(usize::try_from(at).ok()?));
        let Some((_, had)) = unyielded else {
            return true;
        };
        *had = had.without(Had::SERVER);

        false
    });
}

/// The messages that a connection read and hands over, oldest first, each with who had it:
/// `unyielded`, which the stream that it is handed over through didn't yield, if it is handed over
/// through one, and `left`, the method calls that its object server left, if it ever took calls,
/// each in the order that the connection read them. `had_before` tells who had a message that the
/// connection took over, its own object server among them if it was handed the message, and
/// nothing of a message that the connection read itself.
///
/// The stream had every message that the connection read, so it yielded those of `left` that are
/// not in `unyielded`. The object server had none of the calls that it left. Of the others, it
/// had those that it was handed, and every method call that the connection read itself.
fn unread(
    unyielded: Option<impl Iterator<Item = Message>>,
    left: Option<VecDeque<Message>>,
    had_before: impl Fn(&Message) -> Option<Had>,
) -> Vec<(Message, Had)> {
    let (streamed, served) = (unyielded.is_some(), left.is_some());
    let mut unyielded = unyielded.into_iter().flatten().peekable();
    let mut left = left.into_iter().flatten().peekable();
    let position = |msg: &Message| msg.recv_position();
    let mut unread = Vec::new();
    loop {
        // Whether the stream yielded the message, and whether the object server left it.
        let (msg, yielded, left_it) =
            match (unyielded.peek().map(position), left.peek().map(position)) {
                (None, None) => break,
                (Some(stream), Some(server)) if stream == server => {
                    left.next();

                    (unyielded.next(), false, true)
                }
                (Some(stream), server) if server.is_none_or(|server| stream < server) => {
                    (unyielded.next(), false, false)
                }
                _ => (left.next(), streamed, true),
            };
        let msg = msg.expect("a message that was peeked at");
        let had = match had_before(&msg) {
            // One that the connection took over: `before` counts the object server in if it
            // was handed the message.
            Some(before) if left_it => before.without(Had::SERVER),
            Some(before) => before,
            // One that the connection read itself.
            None if served && !left_it && msg.message_type() == message::Type::MethodCall => {
                Had::SERVER
            }
            None => Had::NONE,
        };
        let had = if yielded { had | Had::STREAM } else { had };
        unread.push((msg, had));
    }

    unread
}

impl ConnectionInner {
    /// Note that a stream without a match rule was made for the connection, before it gets any
    /// message: a hand-over through another stream of the connection fails while it is there, or
    /// if it was made while the hand-over stopped the connection.
    pub(crate) fn unfiltered_stream_made(&self) {
        self.socket_status.stop.unfiltered_made();
    }

    /// Note that a stream without a match rule of the connection was dropped.
    pub(crate) fn unfiltered_stream_dropped(&self) {
        self.socket_status.stop.unfiltered_dropped();
    }
}

/// The kind of a socket that zbus drives itself, and so can give a descriptor of for a hand-over.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SocketKind {
    Unix,
    Tcp,
}

impl SocketKind {
    /// The stream of this kind over `socket`.
    fn stream(self, socket: OwnedFd) -> HandoverSocket {
        match self {
            Self::Unix => HandoverSocket::UnixStream(UnixStream::from(socket)),
            Self::Tcp => HandoverSocket::TcpStream(TcpStream::from(socket)),
        }
    }
}

/// Whether the reader of a connection is to stop, or did, for the connection to be handed over.
#[derive(Debug)]
pub(super) struct StopStatus {
    /// Whether the reader can stop, which is whether its read half can take out what it read off
    /// the socket and is yet to return in a message. It is set before the reader starts.
    pub can_stop: AtomicBool,
    /// Whether the connection was asked to stop reading.
    asked: AtomicBool,
    /// Notified when the connection is asked to stop reading.
    asked_event: Event,
    /// Whether a hand-over through a stream claimed the connection, and so may have taken messages
    /// off that stream, which went with it: any later hand-over would miss them, and fails. And
    /// the streams without a match rule that the connection has.
    stream: Mutex<Claim>,
    /// Whether the reader still reads, and how it ended if not.
    reader_end: Mutex<ReaderEnd>,
    /// Notified when the reader ends.
    reader_end_event: Event,
    /// Held by a hand-over from before it saves the states of the interfaces until it has taken
    /// the connection apart, or failed to, so that hand-overs of the connection at once take those
    /// steps one at a time, and none saves a state once another handed the connection over.
    #[cfg(feature = "service")]
    committing: locks::Mutex<()>,
    /// Who had each of the messages that the connection took over, which are the first that its
    /// reader yields, in their order: the connection hands those that it is handed over with on
    /// as had by them still. The object server that the connection is built with is among them,
    /// for the method calls that it was handed. It is set before the reader starts.
    had_before: OnceLock<Box<[Had]>>,
}

impl StopStatus {
    pub(super) fn new() -> Self {
        Self {
            can_stop: AtomicBool::new(false),
            asked: AtomicBool::new(false),
            asked_event: Event::new(),
            stream: Mutex::default(),
            reader_end: Mutex::new(ReaderEnd::Reading),
            reader_end_event: Event::new(),
            #[cfg(feature = "service")]
            committing: locks::Mutex::new(()),
            had_before: OnceLock::new(),
        }
    }

    /// Note who had each of the messages that the connection takes over, `had`, in the order
    /// that its reader is to yield them, before it yields anything else.
    pub(super) fn take_over(&self, had: impl Iterator<Item = Had>) {
        let _ = self.had_before.set(had.collect());
    }

    /// A listener for the connection to be asked to stop reading, if the reader can stop.
    pub(super) fn listener(&self) -> Option<EventListener> {
        self.can_stop
            .load(Ordering::Acquire)
            .then(|| self.asked_event.listen())
    }

    /// Fails with the error of a connection that stopped reading, once it was asked to.
    pub(super) fn ensure_reading(&self) -> Result<()> {
        if self.asked() {
            return Err(stopped_error());
        }

        Ok(())
    }

    /// Whether the connection was asked to stop reading.
    pub(super) fn asked(&self) -> bool {
        self.asked.load(Ordering::Acquire)
    }

    /// Whether the connection was handed over.
    pub(super) fn handed_over(&self) -> bool {
        matches!(
            *self
                .reader_end
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            ReaderEnd::HandedOver
        )
    }

    /// Whether the reader ended on an error other than the end of the input, or was let go of
    /// before it ended on its own.
    #[cfg(feature = "service")]
    fn failed(&self) -> bool {
        matches!(
            *self
                .reader_end
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            ReaderEnd::Failed
        )
    }

    /// Record how the reader ended, unless it ended already, and tell whoever waits for it.
    pub(super) fn end_reading(&self, end: ReaderEnd) {
        let mut slot = self
            .reader_end
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !matches!(*slot, ReaderEnd::Reading) {
            // How it ended first stands. `end` is dropped once the lock is let go of.
            return;
        }
        // The reader yielded its last message before this, so a stream counted after it gets
        // none of what it read.
        {
            let mut claim = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
            claim.made_at_stop = Some(claim.made);
        }
        *slot = end;
        drop(slot);
        self.reader_end_event.notify(usize::MAX);
    }

    /// Claim the connection for a hand-over through a stream, if `through_stream`, unless a
    /// hand-over through a stream claimed it before: that one may have taken messages off its
    /// stream, which went with it, so every later hand-over fails, rather than hand the connection
    /// over without them. A hand-over through no stream claims nothing.
    ///
    /// A hand-over through a stream also fails where the connection has another stream without a
    /// match rule, which has the messages that the hand-over would hold too: with
    /// [`Error::Unsupported`] while nothing was done to the connection, and as `alone` does
    /// otherwise.
    fn claim(&self, through_stream: bool) -> Result<()> {
        let mut claim = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
        if claim.by_stream {
            return Err(not_connected(
                "a hand-over through a stream of the connection may have taken messages off that \
                 stream",
            )
            .into());
        }
        if !through_stream {
            return Ok(());
        }
        if claim.shared {
            return Err(shared());
        }
        // The other streams are counted under this lock, which their making takes too, so that
        // none is made unseen between this look and the claim. Those made after the claim are
        // for `alone` to find, once the connection stopped reading.
        if claim.unfiltered > 1 {
            if !self.asked() {
                return Err(Error::Unsupported);
            }
            claim.shared = true;

            return Err(shared());
        }
        claim.by_stream = true;
        // A stream made once the reader ended got nothing from it, so it counts for nothing.
        claim.made_at_claim = claim.made_at_stop.unwrap_or(claim.made);

        Ok(())
    }

    /// Fail, once the connection stopped reading, if a stream without a match rule was made from
    /// when a hand-over through a stream claimed the connection until it stopped reading: it may
    /// have had messages that the hand-over holds too. Every later hand-over fails, as the claim
    /// stays.
    ///
    /// The count of the streams made tells, where the count of those there are would miss one
    /// that was made and dropped meanwhile. A stream made once the reader ended gets no message
    /// from it, so it counts for nothing.
    fn alone(&self) -> Result<()> {
        let mut claim = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
        let made = claim.made_at_stop.unwrap_or(claim.made);
        if claim.shared || made != claim.made_at_claim {
            claim.shared = true;

            return Err(shared());
        }

        Ok(())
    }

    /// Note that a stream without a match rule was made, before it gets a message.
    fn unfiltered_made(&self) {
        let mut claim = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
        claim.unfiltered += 1;
        claim.made += 1;
    }

    /// Note that a stream without a match rule was dropped.
    fn unfiltered_dropped(&self) {
        let mut claim = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
        claim.unfiltered -= 1;
    }

    /// How many messages the connection took over.
    #[cfg(feature = "service")]
    fn taken_over_len(&self) -> usize {
        self.had_before.get().map_or(0, |had| had.len())
    }

    /// Who had `msg`, which the reader yielded, before the connection read anything itself, if
    /// it is one of the messages that the connection took over.
    fn had_before(&self, msg: &Message) -> Option<Had> {
        // The reader gives the first message that it yields the position 1.
        let position = usize::try_from(msg.recv_position().get()).ok()?;

        self.had_before
            .get()?
            .get(position.checked_sub(1)?)
            .copied()
    }

    /// Whether the reader stopped, or came to the end of the input, and left the connection what
    /// it read: either way, it ended every stream of the connection first.
    pub(super) fn ended_streams(&self) -> bool {
        matches!(
            *self
                .reader_end
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            ReaderEnd::Stopped(_) | ReaderEnd::Ended(_)
        )
    }

    /// Whether the reader still reads.
    fn reading(&self) -> bool {
        matches!(
            *self
                .reader_end
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            ReaderEnd::Reading
        )
    }
}

/// Whether a hand-over through a stream claimed a connection, and the streams without a match rule
/// that the connection has.
#[derive(Debug, Default)]
struct Claim {
    /// Whether a hand-over through a stream claimed the connection.
    by_stream: bool,
    /// How many streams without a match rule the connection has.
    unfiltered: usize,
    /// How many streams without a match rule the connection ever made.
    made: u64,
    /// What `made` was as a stream claimed the connection, or as the reader ended, if it ended
    /// before that.
    made_at_claim: u64,
    /// What `made` was as the reader ended, once it did.
    made_at_stop: Option<u64>,
    /// Whether a stream without a match rule other than that of the hand-over may have had
    /// messages that a hand-over through a stream would hold, which then fails.
    shared: bool,
}

/// Whether the reader of a connection still reads its socket, and how it ended if not.
pub(super) enum ReaderEnd {
    /// The reader still reads.
    Reading,
    /// The connection stopped reading, and the reader left it the read half and what it read.
    Stopped(ReadParts),
    /// The reader came to the end of the input, which the read half reports as an I/O error of
    /// kind `UnexpectedEof` (`ends_input`), and left the connection the read half and what it
    /// read, as `Stopped` does. The connection is closed then, and its streams ended on that
    /// error. What the reader left stays here, file descriptors included, until the connection is
    /// handed over or dropped, as nothing tells whether a hand-over is to come.
    ///
    /// The peer closed its end of the socket, unless the connection itself was closed, which shuts
    /// the socket down, so that the reader then comes to the end of the input too.
    /// `SocketWrite::shut_down` tells which: a close sets it before it shuts the socket down,
    /// under the lock that a hand-over takes before it looks at how the reader ended.
    Ended(ReadParts),
    /// The reader ended on any other error, or was let go of before it ended on its own.
    Failed,
    /// The connection stopped reading and was handed over, which took what the reader left.
    HandedOver,
}

/// Shows how much was left unread rather than what, which can be as long as the longest message
/// that D-Bus allows, as this is part of what a connection shows of itself.
impl fmt::Debug for ReaderEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (name, parts) = match self {
            Self::Reading => return f.write_str("Reading"),
            Self::Stopped(parts) => ("Stopped", parts),
            Self::Ended(parts) => ("Ended", parts),
            Self::Failed => return f.write_str("Failed"),
            Self::HandedOver => return f.write_str("HandedOver"),
        };
        let mut left = f.debug_struct(name);
        left.field("half", &parts.half)
            .field("queued", &parts.queued.len())
            .field("unread_bytes", &parts.unread_bytes.len());
        left.field("unread_fds", &parts.unread_fds.len());

        left.finish()
    }
}

/// What the reader of a connection leaves for it when the connection stops reading, or the reader
/// comes to the end of the input.
pub(super) struct ReadParts {
    /// The read half of the socket.
    pub half: Box<dyn ReadHalf>,
    /// The messages that a connection that this one took over left unread, which the reader was
    /// yet to yield, ahead of what it read off the socket, oldest first, each with who had it.
    pub queued: VecDeque<(Message, Had)>,
    /// What was read off the socket and is yet to make a message, from the start of a message.
    pub unread_bytes: Vec<u8>,
    /// The file descriptors that came in with what was read, and that no message took, in the
    /// order that they came in.
    pub unread_fds: Vec<OwnedFd>,
    /// The match rules whose queues still had subscribers as the reader closed them ([`watched`]).
    pub watched: HashSet<OwnedMatchRule>,
}

impl ReadParts {
    /// What the reader leaves: `queued`, the messages that it was yet to yield of those that the
    /// connection took over, and `half`, with what it read and is yet to return in a message taken
    /// out of it, after `unread_bytes` and `unread_fds`, which the reader kept for its next read,
    /// and the match rules that were `watched` as it stopped.
    ///
    /// The last call to receive a message is over, or was dropped wherever it waited, so the half
    /// has all that it read in hand.
    pub(super) fn new(
        mut half: Box<dyn ReadHalf>,
        queued: VecDeque<(Message, Had)>,
        mut unread_bytes: Vec<u8>,
        mut unread_fds: Vec<OwnedFd>,
        watched: HashSet<OwnedMatchRule>,
    ) -> Self {
        half.take_unread(&mut unread_bytes, &mut unread_fds);

        Self {
            half,
            queued,
            unread_bytes,
            unread_fds,
            watched,
        }
    }
}

/// The match rules of `senders`, the channels that the reader of a connection broadcasts to,
/// whose queues have subscribers, as streams are, whether a message came in for them or not, for
/// the reader to tell as it closes them: a hand-over carries those of them that streams hold at the
/// bus over ([`Connection::rules_to_hand_over`]). A subscriber may go as its queue ends, as the
/// task that watches a name does, or a stream that its program drops then, so the hand-over can't
/// tell that afterwards.
pub(super) fn watched(
    senders: &HashMap<Option<OwnedMatchRule>, MsgBroadcaster>,
) -> HashSet<OwnedMatchRule> {
    senders
        .iter()
        .filter(|(_, sender)| sender.receiver_count() > 0)
        .filter_map(|(rule, _)| rule.clone())
        .collect()
}

/// The tasks that watch the well-known names of a connection for the `NameAcquired` and `NameLost`
/// signals that tell how their ownership changes (`Connection::watch_name`), which a hand-over of
/// the connection waits for to end, once its reader ended their streams, so that it holds the names
/// as the connection has them once it took in each such signal that it read.
#[derive(Debug, Default)]
pub(super) struct NameWatches {
    /// How many of the tasks there are, the futures of those that are yet to be spawned included.
    running: AtomicUsize,
    /// Notified as the last of them ends.
    none_left: Event,
}

impl NameWatches {
    /// Count a task, from before its future is made, until what this gives, which goes in that
    /// future, is dropped along with it, whether the task ever ran or not.
    pub(super) fn start(self: &Arc<Self>) -> NameWatch {
        self.running.fetch_add(1, Ordering::AcqRel);

        NameWatch(self.clone())
    }

    /// Wait until none of the tasks is left.
    async fn ended(&self) {
        loop {
            // Listened to before the count is looked at, so that the end of the last task right
            // after that look isn't missed.
            let none_left = self.none_left.listen();
            if self.none_left() {
                return;
            }
            none_left.await;
        }
    }

    /// Whether none of the tasks is left.
    fn none_left(&self) -> bool {
        self.running.load(Ordering::Acquire) == 0
    }
}

/// A task that [`NameWatches`] counts, until this is dropped.
#[derive(Debug)]
pub(super) struct NameWatch(Arc<NameWatches>);

impl Drop for NameWatch {
    fn drop(&mut self) {
        if self.0.running.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.none_left.notify(usize::MAX);
        }
    }
}

impl Connection {
    /// Hand the object server that the connection is built with its method calls of `taken_over`,
    /// the messages that the connection takes over: those that no object server had. It takes
    /// them before any call that the connection reads. `taken_over` tells that it had them from
    /// here on, which a hand-over of the connection puts right for those that it left. Each is
    /// at the position that the reader gives it, as it gives the first message that it yields
    /// the position 1.
    #[cfg(feature = "service")]
    pub(super) fn hand_calls(&self, taken_over: &mut [(Message, Had)]) {
        // Most connections take nothing over.
        if taken_over.is_empty() {
            return;
        }
        // The rule that the object server takes its calls with, which leaves out the calls for
        // another unique name, as a monitor gets.
        let mut rule = MatchRule::builder().msg_type(message::Type::MethodCall);
        if let Some(unique_name) = self.unique_name() {
            rule = rule.destination(&**unique_name);
        }
        let rule = rule.build().expect("a unique name is a valid destination");
        let mut calls = VecDeque::new();
        for ((msg, had), position) in taken_over.iter_mut().zip(1..) {
            if had.leaves_to_server(msg) && rule.matches(msg).unwrap_or(false) {
                calls.push_back(msg.clone().at_position(position));
                *had = *had | Had::SERVER;
            }
        }
        if !calls.is_empty() {
            self.inner.calls.get_or_create().hand(calls);
        }
    }
}

/// The method calls for an object server: `handed`, those that its connection took over and that no
/// object server had, oldest first, then those of `stream`, the stream of its method calls.
#[cfg(feature = "service")]
pub(crate) struct HandedFirst<'a, S> {
    handed: &'a mut VecDeque<Message>,
    stream: &'a mut S,
}

#[cfg(feature = "service")]
impl<'a, S> HandedFirst<'a, S> {
    pub(crate) fn new(handed: &'a mut VecDeque<Message>, stream: &'a mut S) -> Self {
        Self { handed, stream }
    }
}

#[cfg(feature = "service")]
impl<S> Stream for HandedFirst<'_, S>
where
    S: Stream<Item = Result<Message>> + Unpin,
{
    type Item = Result<Message>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(call) = this.handed.pop_front() {
            return Poll::Ready(Some(Ok(call)));
        }

        Pin::new(&mut *this.stream).poll_next(cx)
    }
}

/// Which consumers of a connection that was handed over had a message that it hands over: the
/// stream that it was handed over through, its object server, both or neither.
///
/// The connection that takes over hands the message to those of its own consumers that are yet to
/// get it: its streams of every message, unless a stream had it, and the object server that it is
/// built with, if it is a method call, unless an object server had it, ahead of the calls that the
/// connection reads.
/// Nothing else gets it, such as a call that waits for its reply, or a stream for a match rule,
/// whatever its rule, as that of a proxy: those of the connection that was handed over got every
/// message that it read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Had(u8);

impl Had {
    /// Neither had the message.
    pub(crate) const NONE: Self = Self(0);
    /// The stream that the connection was handed over through yielded the message.
    pub(crate) const STREAM: Self = Self(1);
    /// The object server took the message, to answer it.
    pub(crate) const SERVER: Self = Self(2);

    /// Whether a connection that takes a message over, which these had, queues it for the streams
    /// of `rule`, where no rule stands for the streams of every message. It queues none for a
    /// stream for a match rule, not even one with the rule of the object server, whose queue an
    /// equal rule shares: the object server gets its calls from the connection directly.
    pub(crate) fn leaves(self, rule: Option<&MatchRule<'_>>) -> bool {
        rule.is_none() && !self.has(Self::STREAM)
    }

    /// Whether a connection that takes `msg` over, which these had, hands it to its object server:
    /// whether it is a method call that no object server had.
    #[cfg(feature = "service")]
    fn leaves_to_server(self, msg: &Message) -> bool {
        msg.message_type() == message::Type::MethodCall && !self.has(Self::SERVER)
    }

    /// Whether `other` are among these.
    fn has(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// These, but for `other`.
    fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// Those that a byte of a record tells of.
    fn from_record(byte: u8) -> Result<Self> {
        if byte & !(Self::STREAM.0 | Self::SERVER.0) != 0 {
            return Err(malformed());
        }

        Ok(Self(byte))
    }
}

impl BitOr for Had {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// Whether `error`, which a read half failed with, is the end of the input: an I/O error of kind
/// `UnexpectedEof`, as a half that can take out what it read reports it
/// ([`ReadHalf::can_take_unread`]).
pub(super) fn ends_input(error: &Error) -> bool {
    matches!(error, Error::InputOutput(e) if e.kind() == io::ErrorKind::UnexpectedEof)
}

/// Whether `error`, which a call to the bus failed with, is the answer of the bus.
pub(super) fn answered(error: &Error) -> bool {
    matches!(error, Error::MethodError(..) | Error::FDO(_))
}

/// Whether `error`, which a call to the bus that removes a match rule failed with, is the answer of
/// the bus that it doesn't have the rule.
pub(super) fn rule_not_found(error: &Error) -> bool {
    matches!(error, Error::FDO(e) if matches!(**e, crate::fdo::Error::MatchRuleNotFound(_)))
}

/// The error of what a connection that stopped reading can no longer do.
pub(super) fn stopped_error() -> Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        "the connection stopped reading",
    )
    .into()
}

/// A new descriptor of `source`, for the socket to outlive the one that zbus closes.
fn dup(source: &IoSource) -> io::Result<OwnedFd> {
    source.as_fd().try_clone_to_owned()
}

/// How many bytes `msgs` come to.
fn len_of<'m>(msgs: impl IntoIterator<Item = &'m Message>) -> usize {
    msgs.into_iter().map(|msg| msg.data().len()).sum()
}

/// How many file descriptors `msgs` carry.
fn fd_count_of<'m>(msgs: impl IntoIterator<Item = &'m Message>) -> usize {
    msgs.into_iter().map(|msg| msg.data().fds().len()).sum()
}

/// The file descriptors that `msgs` carry, in their order.
fn fds_of<'m>(msgs: impl IntoIterator<Item = &'m Message>) -> impl Iterator<Item = BorrowedFd<'m>> {
    msgs.into_iter()
        .flat_map(|msg| msg.data().fds())
        .map(AsFd::as_fd)
}

// The record of a hand-over, as `Handover::save` copies it and `Handover::restore` reads it.
//
// Its integers are little-endian, and its offsets are from its start, so that it can be anywhere
// in memory, at any address. Its header is:
//
//      0  8 bytes  `MAGIC`
//      8  2 bytes  the major version of the format, `MAJOR`
//     10  2 bytes  how long the header is, a multiple of 8: a later minor version of the format
//                  adds fields at its end, which an earlier one skips
//     12  4 bytes  the features of the format that the record needs, as bits, which a version of
//                  zbus that doesn't know one of refuses: `HAD`, `RULES`, `STATES` and `NAMES`
//     16  8 bytes  how long the record is
//     24  1 byte   the kind of socket: `UNIX_STREAM` or `TCP_STREAM`
//     25  1 byte   flags: `FD_PASSING` and `P2P`
//     26  1 byte   how long the unique name is, `N`, 0 for none
//     27  1 byte   0
//     28  4 bytes  the serial number of the next message
//     32  4 bytes  how many file descriptors come after that of the socket
//     36  4 bytes  how many messages were read and are handed over, `Q`
//     40  4 bytes  how many file descriptors came in with what was read after them, the tail
//     44  4 bytes  how many whole messages were left to write, `W`
//     48  8 bytes  how long the inbound bytes are: those of the `Q` messages, then the tail
//     56  8 bytes  how long the outbound bytes are: the rest of a message that a write ended in
//                  the middle of, then the `W` messages
//     64  8 bytes  how long that rest is
//     72 32 bytes  the GUID of the server, in hex
//    104  N bytes  the unique name (`NAME`), then zeros up to the end of the header
//
// Then comes a table, of the length and the number of file descriptors, in 4 bytes each, of each
// of the `Q` messages, then of each of the `W` ones. Then, in a record with the `HAD` feature
// only, a byte for each of the `Q` messages, which tells who had it (`Had`), and zeros up to a
// multiple of 8. Then the inbound bytes, and zeros up to a multiple of 8, then the outbound bytes,
// and zeros up to a multiple of 8.
//
// Then, in a record with the `RULES` feature only, the match rules that the bus has for the
// connection and that its streams hold (`HeldRule`): how many there are, `R`, which is at least 1,
// in 4 bytes, then 4 bytes of zeros, then a table of the length of the rule, how many times the
// bus may have it, which is at least 1, and how many messages the queue of its streams has room
// for, which is at least 1, in 4 bytes each, for each of the `R` rules. Then the rules, as
// strings, rule after rule, and zeros up to a multiple of 8.
//
// Then, in a record with the `STATES` feature only, the states of the interfaces of the object
// server of the connection (`SavedState`): how many there are, `S`, which is at least 1, in 4
// bytes, then 4 bytes of zeros, then a table of the lengths, in 4 bytes each, of the path of the
// object, the name of the interface, the signature of the state and its bytes, for each of the `S`
// states. Then those, as strings, but for the bytes of the state, which are in the D-Bus format,
// little-endian, from position 0, state after state, and zeros up to a multiple of 8.
//
// Then, in a record with the `NAMES` feature only, the well-known names that the connection owns or
// waits in the queue of (`HeldName`): how many there are, `M`, which is at least 1, in 4 bytes,
// then 4 bytes of zeros, then a table of the length of the name, the flags that the name was
// requested with (`RequestNameFlags`), and 1 where the connection owns the name, 0 where it waits
// in its queue, where its request put it, or 2 where it waits there since another connection
// replaced it as the owner (`NameStatus::record_code`), in 4 bytes each, for each of the `M` names.
// Then the names, as strings, name after name, and zeros up to a multiple of 8.
//
// That ends the record.
//
// The file descriptors that go with the record are that of the socket, then those of the `Q`
// messages, in their order, then those of the tail, then those of the `W` messages, in their order.

/// How the record of a hand-over is laid out: the lengths that its header gives.
struct Layout {
    /// How long the header is, with the unique name and the zeros after it.
    header_len: usize,
    /// The features of the format that the record needs.
    features: u32,
    /// How long what tells who had each of the messages is, with the zeros after it: nothing in a
    /// record without the `HAD` feature.
    had_len: usize,
    /// How long the bytes that were read off the socket are.
    inbound: usize,
    /// How long the bytes left to write are.
    outbound: usize,
    /// How long the match rules are, with their count and their table: nothing in a record without
    /// the `RULES` feature.
    rules: usize,
    /// How long the states of the interfaces are, with their count and their table: nothing in a
    /// record without the `STATES` feature.
    states: usize,
    /// How long the well-known names are, with their count and their table: nothing in a record
    /// without the `NAMES` feature.
    names: usize,
    /// How long the whole record is.
    len: usize,
}

/// Memory that a record is copied into, from its start on.
struct Record<'d>(&'d mut [u8]);

impl Record<'_> {
    /// Copy `bytes` into the memory, after what was copied into it before.
    fn put(&mut self, bytes: &[u8]) {
        let (head, rest) = mem::take(&mut self.0).split_at_mut(bytes.len());
        head.copy_from_slice(bytes);
        self.0 = rest;
    }

    /// Zero the next `len` bytes of the memory.
    fn zeros(&mut self, len: usize) {
        let (head, rest) = mem::take(&mut self.0).split_at_mut(len);
        head.fill(0);
        self.0 = rest;
    }
}

/// The match rules that the section of `record` at `at` holds, and where the section ends: a
/// section of strings ([`strings_at`]), each a rule, with how many times the bus may have it and
/// the room in the queue of its streams.
fn rules_at(record: &[u8], at: usize) -> Result<(Vec<HeldRule>, usize)> {
    let Strings { rows, end } = strings_at(record, at)?;
    let mut rules: Vec<HeldRule> = Vec::with_capacity(rows.len());
    for (rule, [times, capacity]) in rows {
        let rule = MatchRule::try_from(rule).map_err(|_| malformed())?;
        let times = times as usize;
        let capacity = NonZeroUsize::new(capacity as usize).ok_or_else(malformed)?;
        // The bus has each rule at least once, and a rule comes once in a record.
        if times == 0 || rules.iter().any(|held| held.rule == rule) {
            return Err(malformed());
        }
        rules.push(HeldRule {
            rule: rule.to_owned().into(),
            times,
            capacity,
        });
    }

    Ok((rules, end))
}

/// The states of the interfaces that the section of `record` at `at` holds, and where the section
/// ends: their count, 4 bytes of zeros, then the table of their lengths, then their bytes, as
/// [`SavedState::lens`] has them, and zeros up to a multiple of 8.
fn states_at(record: &[u8], at: usize) -> Result<(Vec<SavedState>, usize)> {
    let count = u32::from_le_bytes(field(record, at)?) as usize;
    // A record holds states only where there are some.
    if count == 0 || u32::from_le_bytes(field(record, at + 4)?) != 0 {
        return Err(malformed());
    }
    let table_len = count.checked_mul(16).ok_or_else(malformed)?;
    let table = bytes(record, at + 8, table_len)?;
    let lens: Vec<usize> = table
        .as_chunks::<4>()
        .0
        .iter()
        .map(|len| u32::from_le_bytes(*len) as usize)
        .collect();
    let total = lens
        .iter()
        .try_fold(0usize, |total, len| total.checked_add(*len))
        .ok_or_else(malformed)?;
    let (mut all, end) = section(record, at + 8 + table_len, total)?;
    let mut next = |len: usize| {
        let (bytes, rest) = all.split_at(len);
        all = rest;

        bytes
    };
    let utf8 = |bytes| str::from_utf8(bytes).map_err(|_| malformed());
    let states = lens
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&[path, interface, signature, state]| {
            let path = OwnedObjectPath::try_from(utf8(next(path))?).map_err(|_| malformed())?;
            let interface = InterfaceName::try_from(utf8(next(interface))?)
                .map_err(|_| malformed())?
                .into();
            let signature = utf8(next(signature))?;
            signature::validate(signature.as_bytes()).map_err(|_| malformed())?;

            Ok(SavedState {
                path,
                interface,
                signature: signature.to_owned(),
                data: Data::new(next(state).to_vec(), Context::new(LE, 0)),
            })
        })
        .collect::<Result<_>>()?;

    Ok((states, end))
}

/// The well-known names that the section of `record` at `at` holds, and where the section ends: a
/// section of strings ([`strings_at`]), each a name, with the flags that it was requested with and
/// its status ([`NameStatus::record_code`]).
fn names_at(record: &[u8], at: usize) -> Result<(Vec<HeldName>, usize)> {
    let Strings { rows, end } = strings_at(record, at)?;
    let mut names: Vec<HeldName> = Vec::with_capacity(rows.len());
    for (name, [flags, code]) in rows {
        let name = WellKnownName::try_from(name).map_err(|_| malformed())?;
        let flags = RequestNameFlags::from_bits(flags).ok_or_else(malformed)?;
        let status = NameStatus::from_record_code(code).ok_or_else(malformed)?;
        // A name comes once in a record.
        if names.iter().any(|held| held.name == name) {
            return Err(malformed());
        }
        names.push(HeldName {
            name: name.to_owned(),
            flags,
            status,
        });
    }

    Ok((names, end))
}

impl NameStatus {
    /// The number that the record of a hand-over gives this status by ([`HeldName`]).
    fn record_code(self) -> u32 {
        match self {
            Self::Queued => 0,
            Self::Owner => 1,
            Self::Requeued => 2,
        }
    }

    /// The status that the record of a hand-over gives by `code` ([`NameStatus::record_code`]),
    /// if any.
    fn from_record_code(code: u32) -> Option<Self> {
        [Self::Queued, Self::Owner, Self::Requeued]
            .into_iter()
            .find(|status| status.record_code() == code)
    }
}

/// The section of `record` at `at` that holds strings, each with two numbers: the count of the
/// strings, 4 bytes of zeros, then the table of the length of each and its two numbers, then the
/// strings, and zeros up to a multiple of 8. A record holds such a section only where it has a
/// string for it.
fn strings_at(record: &[u8], at: usize) -> Result<Strings<'_>> {
    let count = u32::from_le_bytes(field(record, at)?) as usize;
    if count == 0 || u32::from_le_bytes(field(record, at + 4)?) != 0 {
        return Err(malformed());
    }
    let table_len = count.checked_mul(12).ok_or_else(malformed)?;
    let table: Vec<[u32; 3]> = bytes(record, at + 8, table_len)?
        .as_chunks::<12>()
        .0
        .iter()
        .map(|entry| {
            let (fields, _) = entry.as_chunks::<4>();

            std::array::from_fn(|i| u32::from_le_bytes(fields[i]))
        })
        .collect();
    let len = table
        .iter()
        .try_fold(8 + table_len, |len, [string, ..]| {
            len.checked_add(*string as usize)
        })
        .ok_or_else(malformed)?;
    // Padded as a whole, as the table is a multiple of 4 bytes long only.
    let (section, end) = section(record, at, len)?;
    let mut all = &section[8 + table_len..];
    let rows = table
        .into_iter()
        .map(|[len, first, second]| {
            let (string, rest) = all.split_at(len as usize);
            all = rest;
            let string = str::from_utf8(string).map_err(|_| malformed())?;

            Ok((string, [first, second]))
        })
        .collect::<Result<_>>()?;

    Ok(Strings { rows, end })
}

/// A section of strings of a record ([`strings_at`]).
struct Strings<'r> {
    /// Each string, with its two numbers.
    rows: Vec<(&'r str, [u32; 2])>,
    /// Where the section ends.
    end: usize,
}

/// The `N` bytes of `record` at `at`.
fn field<const N: usize>(record: &[u8], at: usize) -> Result<[u8; N]> {
    let bytes = bytes(record, at, N)?;

    Ok(bytes
        .try_into()
        .expect("the bytes of a field are as many as it has"))
}

/// The length of 8 bytes of `record` at `at`.
fn len_at(record: &[u8], at: usize) -> Result<usize> {
    usize::try_from(u64::from_le_bytes(field(record, at)?)).map_err(|_| malformed())
}

/// The `len` bytes of `record` at `at`.
fn bytes(record: &[u8], at: usize, len: usize) -> Result<&[u8]> {
    at.checked_add(len)
        .and_then(|end| record.get(at..end))
        .ok_or_else(malformed)
}

/// The `len` bytes of `record` at `at`, which zeros follow up to a multiple of 8, and where those
/// end.
fn section(record: &[u8], at: usize, len: usize) -> Result<(&[u8], usize)> {
    let padded = len.checked_next_multiple_of(8).ok_or_else(malformed)?;
    let (section, padding) = bytes(record, at, padded)?.split_at(len);
    if padding.iter().any(|byte| *byte != 0) {
        return Err(malformed());
    }

    Ok((section, at + padded))
}

/// The state of an interface of the object server of a connection, which the interface saved
/// (`#[zbus(save)]`) for a hand-over of the connection, with the path of its object and its name.
#[derive(Clone, Debug)]
pub(super) struct SavedState {
    pub(super) path: OwnedObjectPath,
    pub(super) interface: OwnedInterfaceName,
    /// The signature of the state, as a string.
    pub(super) signature: String,
    /// The state, in the D-Bus format, little-endian, from position 0: as the interface saved it,
    /// or as copied out of a record.
    pub(super) data: Data<'static, 'static>,
}

impl SavedState {
    /// The lengths of the path, the name of the interface, the signature and the bytes, in that
    /// order, as the table of the states of a record gives them.
    fn lens(&self) -> [usize; 4] {
        [
            self.path.as_str().len(),
            self.interface.as_str().len(),
            self.signature.len(),
            self.data.len(),
        ]
    }
}

/// Two states are the same where they are of the same interface at the same path, and of the same
/// signature and bytes.
impl PartialEq for SavedState {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
            && self.interface == other.interface
            && self.signature == other.signature
            && self.data.bytes() == other.data.bytes()
    }
}

impl Eq for SavedState {}

/// The message that `entry` of the table of a record tells of, which `bytes` start with, with as
/// many of `fds` as the entry counts, which it takes off them.
fn framed(
    entry: &[u8],
    bytes: &mut &[u8],
    fds: &mut impl Iterator<Item = OwnedFd>,
) -> Result<Message> {
    let (len, count) = entry.split_at(4);
    let len = u32::from_le_bytes(len.try_into().expect("4 bytes")) as usize;
    let count = u32::from_le_bytes(count.try_into().expect("4 bytes")) as usize;
    let (msg, rest) = bytes.split_at_checked(len).ok_or_else(malformed)?;
    *bytes = rest;
    // The table gives each message the length that its primary header says that it has.
    if len < MIN_MESSAGE_SIZE {
        return Err(malformed());
    }
    let (primary_header, whole) = PrimaryHeader::parse_with_len(msg).map_err(|_| malformed())?;
    let msg_fds: Vec<_> = fds.by_ref().take(count).collect();
    if whole != len || msg_fds.len() != count {
        return Err(malformed());
    }
    let ctxt = Context::new(Endian::from(primary_header.endian_sig()), 0);
    let data = Data::new_fds(msg.to_vec(), ctxt, msg_fds);
    let msg = Message::from_raw_parts(data, 0).map_err(|_| malformed())?;
    // A message carries as many descriptors as its header counts.
    if msg.header().unix_fds().unwrap_or(0) as usize != count {
        return Err(malformed());
    }

    Ok(msg)
}

/// The error of a record, or of file descriptors, that [`Restore::restore`] can make no hand-over
/// of.
///
/// [`Restore::restore`]: zoter::Restore::restore
fn malformed() -> Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "not the record of a hand-over and its file descriptors",
    )
    .into()
}

/// The error, for `reason`, of memory that [`Save::save`] can't copy a record into.
///
/// [`Save::save`]: zoter::Save::save
fn invalid_input(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

/// The bytes that a record starts with.
const MAGIC: &[u8; 8] = b"zbus-hov";
/// The major version of the format of the record, which a version of zbus refuses a record of a
/// later one of, as it can't read it.
const MAJOR: u16 = 1;
/// The features of the format of the record that this version of zbus knows, as the bits of those
/// that a record needs.
const KNOWN_FEATURES: u32 = HAD | STATES | RULES | NAMES;
/// The feature of a record that tells who had each of the messages that it hands over. A record of
/// messages that nobody had does without it, so that a version of zbus that doesn't know it
/// restores the record, if it knows the other features that the record needs.
const HAD: u32 = 1;
/// The feature of a record that holds the states of interfaces (`#[zbus(save)]`). A record of a
/// connection whose interfaces have none does without it, so that a version of zbus that doesn't
/// know it restores the record, if it knows the other features that the record needs.
const STATES: u32 = 4;
/// The feature of a record that holds the match rules that the bus has for a connection and that
/// its streams hold (`HeldRule`). A record of a connection that holds none does without it, so that
/// a version of zbus that doesn't know it restores the record, if it knows the other features that
/// the record needs.
const RULES: u32 = 8;
/// The feature of a record that holds the well-known names that a connection owns or waits in the
/// queue of (`HeldName`). A record of a connection that has none does without it, so that a version
/// of zbus that doesn't know it restores the record, if it knows the other features that the record
/// needs.
const NAMES: u32 = 16;
/// Where the unique name starts in a record, after the fields that every header has.
const NAME: usize = 104;
/// The kind of socket of a record of a unix-domain stream.
const UNIX_STREAM: u8 = 0;
/// The kind of socket of a record of a TCP stream.
const TCP_STREAM: u8 = 1;
/// The flag of a record of a connection whose two ends agreed to pass file descriptors.
const FD_PASSING: u8 = 1;
/// The flag of a record of a peer-to-peer connection.
const P2P: u8 = 2;

/// The error of a hand-over of a connection whose socket may hold part of a message.
fn torn() -> Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "a send was cut off midway: the socket may hold part of a message",
    )
    .into()
}

/// The error of a hand-over through a stream of a connection that had another stream without a
/// match rule while it stopped reading.
fn shared() -> Error {
    not_connected(
        "another stream of the connection, with no match rule, may have had messages that the \
         hand-over holds",
    )
    .into()
}

/// The error, for `reason`, of what a connection can no longer do, or of a hand-over that the
/// connection is not in a state for.
fn not_connected(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, reason)
}

#[cfg(all(test, feature = "p2p"))]
mod tests {
    #[cfg(feature = "service")]
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::{
        collections::VecDeque,
        fmt::Debug,
        io::{self, ErrorKind, IoSlice, Read, Write},
        net::{Ipv4Addr, Shutdown, TcpListener, TcpStream},
        num::{NonZeroU32, NonZeroUsize},
        os::{
            fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
            unix::net::{UnixListener, UnixStream},
        },
        pin::pin,
        sync::Arc,
        thread,
        time::Duration,
    };
    #[cfg(feature = "service")]
    use std::{future::Future, pin::Pin};

    use futures_util::StreamExt;
    use ntest::timeout;
    use test_log::test;

    use zoter::{Restore, Restored, Save, Store, testing::Manager};

    use super::{
        HAD, Had, Handover, HandoverSocket, HeldName, HeldRule, KNOWN_FEATURES, MAJOR, NAME, NAMES,
        NameWatches, P2P, RULES, ReaderEnd, STATES, SavedState, TCP_STREAM, UNIX_STREAM,
    };
    #[cfg(feature = "service")]
    use crate::object_server::{ResponseDispatchNotifier, SignalEmitter};
    #[cfg(feature = "service")]
    use crate::runtime::test_runtime::Gate;
    #[cfg(feature = "service")]
    use crate::runtime::traits::TaskHandle;
    use crate::{
        Address, AsyncDrop, Connection, Error, Guid, MatchRule, Message, MessageStream,
        OwnedMatchRule, Result,
        address::transport::{Transport, Unix, UnixSocket},
        connection::{
            AuthMechanism, Builder, DEFAULT_MAX_QUEUED,
            names::{NameSignals, NameStatus, RegisteredName},
            socket::{BoxedSplit, Channel, ReadHalf, RecvmsgResult, Split, WriteHalf},
            socket_write::Unwritten,
            test_utils::{ping, taken_in},
        },
        fdo::{ReleaseNameReply, RequestNameFlags, RequestNameReply},
        message::{Flags, Sequence, Type, header::next_serial},
        names::WellKnownName,
        runtime::{
            Runtime,
            io::{
                Reader, RegisteredIo, UnixOps, registered,
                tests::{DropsOne, assert_fds_dropped, stuck, unread_len},
            },
            test_runtime::{AbortingRuntime, GatedRuntime, TestRuntime, under_every_runtime},
        },
        wire::{
            LE,
            serialized::{Context, Data},
        },
    };

    /// A method call that waits for its reply fails once a hand-over stops the connection reading,
    /// and once the connection is handed over, calls fail before they are sent, and so does a
    /// stream for a match rule.
    #[test]
    #[timeout(15000)]
    fn a_call_that_waits_for_its_reply_fails_once_the_connection_stops() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = channel_pair(&runtime).await;
            let conn = Connection::from(&stream);
            let mut peer_stream = MessageStream::from(&peer);

            // Nothing ever answers this call, so only the stop can end the wait for its reply. The
            // peer seeing the call is what says it is registered and away.
            let calling = conn.call_method(None::<()>, PATH, Some(INTERFACE), "NoReply", &());
            let handing_over = async {
                let call = peer_stream.next().await.unwrap().unwrap();
                assert_eq!(call.header().member().unwrap().as_str(), "NoReply");

                stream.take_handover().await.unwrap()
            };
            let (reply, _handover) = futures_util::future::join(calling, handing_over).await;
            assert_not_connected(reply);

            let late = conn
                .call_method(None::<()>, PATH, Some(INTERFACE), "Late", &())
                .await;
            assert_not_connected(late);
            assert_not_connected(MessageStream::for_match_rule(signals(), &conn, None).await);
        });
    }

    /// A connection whose peer closed its end, once it sent a last message, is handed over with
    /// that message, which the stream did not yield, though it came to the end of the input before
    /// the hand-over. Its streams end on that end then, as another stream, let go of before the
    /// hand-over, shows, and so do the calls made since. A stream made after that end, which gets
    /// nothing, doesn't stand in the way of the hand-over. A connection that takes over yields the
    /// message, then comes to the same end.
    #[test]
    #[timeout(15000)]
    fn a_connection_whose_peer_went_is_handed_over_with_what_it_sent() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = channel_pair(&runtime).await;
            let conn = Connection::from(&stream);
            let msg = signal(1);
            {
                let mut other = MessageStream::from(&conn);

                peer.send(&msg).await.unwrap();
                peer.close().await.unwrap();

                let received = other.next().await.unwrap().unwrap();
                assert_eq!(&received.data()[..], &msg.data()[..]);
                assert_end_of_input(other.next().await.unwrap());
                assert!(other.next().await.is_none(), "the stream outlived its end");
            }
            {
                // A stream made once the reader ended gets none of what it read, so it doesn't
                // stand in the way of the hand-over.
                let mut late = MessageStream::from(&conn);
                assert!(late.next().await.is_none(), "a late stream got a message");
            }
            let call = conn
                .call_method(None::<()>, PATH, Some(INTERFACE), "Late", &())
                .await;
            assert_end_of_input(call);
            assert_broken_pipe(MessageStream::for_match_rule(signals(), &conn, None).await);
            let handover = stream.take_handover().await.unwrap();
            assert_eq!(handover.unread_len(), msg.data().len());
            assert_eq!(unread(&handover), &msg.data()[..]);
            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            let received = stream.next().await.unwrap().unwrap();
            assert_eq!(&received.data()[..], &msg.data()[..]);
            assert_end_of_input(stream.next().await.unwrap());
            assert!(stream.next().await.is_none(), "the stream outlived its end");
        });
    }

    /// A connection whose peer closed its end of the socket is handed over with what it read, the
    /// part of a message included, and the socket, which holds the rest up to that end, whether
    /// the connection came to the end before the hand-over or as the hand-over stopped it, and
    /// whatever the peer sent before. A connection that takes over, in this process or through the
    /// record of the hand-over, yields the message that the peer sent whole, then comes to the
    /// same end.
    #[test]
    #[timeout(15000)]
    fn a_connection_whose_peer_closed_its_end_is_handed_over() {
        under_every_runtime(|runtime| async move {
            for (ended, record) in [(true, false), (false, false), (true, true), (false, true)] {
                for (whole, cut) in [(true, 0), (true, 10), (false, 10), (false, 0)] {
                    let (stream, peer, _probe) = served(&runtime).await;
                    let conn = Connection::from(&stream);
                    let (last, next) = (signal(1), signal(2));
                    let mut sent = if whole { last.data().to_vec() } else { vec![] };
                    sent.extend_from_slice(&next.data()[..cut]);

                    (&peer).write_all(&sent).unwrap();
                    peer.shutdown(Shutdown::Write).unwrap();
                    if ended {
                        conn.closed().await;
                    }
                    let handover = stream.take_handover().await.unwrap();

                    let case =
                        format!("ended: {ended}, record: {record}, whole: {whole}, cut: {cut}");
                    assert!(
                        matches!(handover.socket, HandoverSocket::UnixStream(_)),
                        "{case}: a unix socket was handed over as {:?}",
                        handover.socket,
                    );
                    // What the connection didn't read is still in the socket, up to its end.
                    assert!(sent.starts_with(&unread(&handover)), "{case}");
                    let handover = if record {
                        through_a_record(handover, 5)
                    } else {
                        handover
                    };
                    let mut stream = Builder::handover(handover)
                        .on_runtime(&runtime)
                        .build_message_stream()
                        .await
                        .unwrap();
                    if whole {
                        let received = stream.next().await.unwrap().unwrap();
                        assert_eq!(&received.data()[..], &last.data()[..], "{case}");
                    }
                    assert_end_of_input(stream.next().await.unwrap());
                    assert!(stream.next().await.is_none(), "{case}");
                }
            }
        });
    }

    /// A connection whose bus closed its end, once it sent a last message, is handed over with its
    /// names and the rules of their signals, though the streams of those signals ended along with
    /// the input, and the removals of their rules that they queue as they go may run before the
    /// hand-over: a removal of a rule once the input ended leaves the rule to the hand-over, as one
    /// once the connection was asked to stop reading does. A connection that takes over through
    /// the record of the hand-over, which holds no name without those rules, yields the message,
    /// then comes to the same end.
    #[test]
    #[timeout(15000)]
    fn a_connection_whose_bus_closed_its_end_is_handed_over_with_its_names() {
        under_every_runtime(|runtime| async move {
            let (bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let held = HeldName {
                name: WellKnownName::from_static_str_unchecked("org.zbus.Kept"),
                flags: RequestNameFlags::default(),
                status: NameStatus::Owner,
            };
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.names = vec![held.clone()];
            handover.rules = rules_of(&handover.names);
            let stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            let conn = Connection::from(&stream);
            let last = signal(1);

            bus_conn.send(&last).await.unwrap();
            bus_conn.close().await.unwrap();
            conn.closed().await;
            // As the removal that the stream of the `NameLost` signals of the name queues as it
            // goes, before the hand-over.
            let _ = conn.remove_match(name_rule("NameLost", &held.name)).await;
            let handover = stream.take_handover().await.unwrap();

            assert_eq!(handover.names, [held]);
            assert_eq!(handover.rules, rules_of(&handover.names));
            let handover = through_a_record(handover, 5);
            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            let received = stream.next().await.unwrap().unwrap();
            assert_eq!(&received.data()[..], &last.data()[..]);
            assert_end_of_input(stream.next().await.unwrap());
            assert!(stream.next().await.is_none(), "the stream outlived its end");
        });
    }

    /// A connection whose peer went, once it sent a last message, is handed over with that
    /// message and the socket, though a send to the peer failed since: the peer receives nothing
    /// more, so nothing follows what the send may have left in the socket. A connection that takes
    /// over yields the message, then comes to the same end.
    #[test]
    #[timeout(15000)]
    fn a_connection_whose_peer_went_is_handed_over_once_a_send_to_it_failed() {
        under_every_runtime(|runtime| async move {
            let (stream, peer, _probe) = served(&runtime).await;
            let conn = Connection::from(&stream);
            let last = signal(1);

            // The peer read all that the connection sent it, the answer to its handshake, so it
            // ends what it sends as it goes.
            (&peer).write_all(&last.data()[..]).unwrap();
            drop(peer);
            conn.closed().await;
            assert_broken_pipe(conn.send(&signal(2)).await);
            let handover = stream.take_handover().await.unwrap();

            assert_eq!(unread(&handover), &last.data()[..]);
            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            let received = stream.next().await.unwrap().unwrap();
            assert_eq!(&received.data()[..], &last.data()[..]);
            assert_end_of_input(stream.next().await.unwrap());
            assert!(stream.next().await.is_none(), "the stream outlived its end");
        });
    }

    /// A connection whose peer went without reading what the connection sent it, once it sent a
    /// last message, is handed over with that message: Linux tells the connection that the peer
    /// went with a reset, but only once it read all that the peer sent.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    #[timeout(15000)]
    fn a_connection_whose_peer_went_with_messages_unread_is_handed_over() {
        under_every_runtime(|runtime| async move {
            let (stream, peer, _probe) = served(&runtime).await;
            let conn = Connection::from(&stream);
            let last = signal(1);

            conn.send(&signal(2)).await.unwrap();
            (&peer).write_all(&last.data()[..]).unwrap();
            drop(peer);
            conn.closed().await;
            let handover = stream.take_handover().await.unwrap();

            assert_eq!(unread(&handover), &last.data()[..]);
            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            let received = stream.next().await.unwrap().unwrap();
            assert_eq!(&received.data()[..], &last.data()[..]);
            assert_end_of_input(stream.next().await.unwrap());
            assert!(stream.next().await.is_none(), "the stream outlived its end");
        });
    }

    /// A connection over a read half that can't take out what it read isn't handed over, and
    /// reads on as if no hand-over had been asked for.
    #[test]
    #[timeout(15000)]
    fn a_connection_that_cant_stop_reading_reads_on() {
        under_every_runtime(|runtime| async move {
            let (peer, theirs) = UnixStream::pair().unwrap();
            let split = recvmsg_only(&runtime, theirs, false);
            let stream = Builder::authenticated_socket(split, Guid::generate())
                .on_runtime(&runtime)
                .p2p()
                .build_message_stream()
                .await
                .unwrap();
            let conn = Connection::from(&stream);
            let mut other = MessageStream::from(&conn);

            let handed_over = stream.take_handover().await;

            assert!(
                matches!(handed_over, Err(Error::Unsupported)),
                "{handed_over:?}"
            );
            let mut matching = MessageStream::for_match_rule(signals(), &conn, None)
                .await
                .unwrap();
            let msg = signal(1);
            (&peer).write_all(&msg.data()[..]).unwrap();
            for stream in [&mut other, &mut matching] {
                let received = stream.next().await.unwrap().unwrap();
                assert_eq!(&received.data()[..], &msg.data()[..]);
            }
        });
    }

    /// A stream for a match rule never had the messages that didn't match it, so it isn't handed
    /// over, and the connection reads on.
    #[test]
    #[timeout(15000)]
    fn a_stream_for_a_match_rule_is_not_handed_over() {
        under_every_runtime(|runtime| async move {
            let (mut stream, peer) = channel_pair(&runtime).await;
            let conn = Connection::from(&stream);
            let matching = MessageStream::for_match_rule(signals(), &conn, None)
                .await
                .unwrap();

            let handed_over = matching.take_handover().await;

            assert!(
                matches!(handed_over, Err(Error::Unsupported)),
                "{handed_over:?}"
            );
            let msg = signal(1);
            peer.send(&msg).await.unwrap();
            let received = stream.next().await.unwrap().unwrap();
            assert_eq!(&received.data()[..], &msg.data()[..]);
        });
    }

    /// The messages queued on a full stream, which a reader that read more waits for room in, are
    /// taken off it by the hand-over itself, which lets the reader stop. They are handed over as
    /// messages, those that the reader read after them too, and nothing is written to the socket.
    /// A connection that takes over yields them first.
    #[test]
    #[timeout(15000)]
    fn a_full_stream_is_handed_over_with_what_it_queued() {
        under_every_runtime(|runtime| async move {
            // However many of the messages the stream yielded before the hand-over.
            for taken in [0, 1] {
                let (peer, theirs) = UnixStream::pair().unwrap();
                // What the reader is yet to take off the socket is read through a descriptor of
                // its own.
                let probe = theirs.try_clone().unwrap();
                let socket = registered(&runtime, theirs, UnixOps).unwrap();
                let mut stream = Builder::authenticated_socket(socket, Guid::generate())
                    .on_runtime(&runtime)
                    .p2p()
                    .max_queued(NonZeroUsize::MIN)
                    .build_message_stream()
                    .await
                    .unwrap();
                let conn = Connection::from(&stream);
                let msgs = [1, 2, 3, 4].map(signal);

                // The first message fills the queue of the stream.
                (&peer).write_all(&msgs[0].data()[..]).unwrap();
                wait_until(|| conn.inner.msg_receiver.is_full());
                // The reader takes in the others at once, and waits for room for the second.
                let rest: Vec<u8> = msgs[1..]
                    .iter()
                    .flat_map(|msg| msg.data().to_vec())
                    .collect();
                (&peer).write_all(&rest).unwrap();
                wait_until(|| unread_len(&probe) == 0);
                for sent in &msgs[..taken] {
                    let received = stream.next().await.unwrap().unwrap();
                    assert_eq!(&received.data()[..], &sent.data()[..]);
                }

                let handover = stream.take_handover().await.unwrap();

                let left: Vec<u8> = msgs[taken..]
                    .iter()
                    .flat_map(|msg| msg.data().to_vec())
                    .collect();
                assert_eq!(unread(&handover), left, "taken: {taken}");
                assert!(!handover.queued.is_empty(), "taken: {taken}");
                peer.set_nonblocking(true).unwrap();
                let read = (&peer).read(&mut [0; 1]);
                assert!(
                    matches!(&read, Err(e) if e.kind() == ErrorKind::WouldBlock),
                    "the peer got something: {read:?}",
                );
                // Only a stream set up before the connection is built is sure to get the messages
                // that it takes over whole.
                let mut stream = Builder::handover(handover)
                    .on_runtime(&runtime)
                    .build_message_stream()
                    .await
                    .unwrap();
                for sent in &msgs[taken..] {
                    let received = stream.next().await.unwrap().unwrap();
                    assert_eq!(&received.data()[..], &sent.data()[..]);
                }
            }
        });
    }

    /// The messages queued on the stream, which it didn't yield, are handed over with their file
    /// descriptors, in their order, ahead of the part of a message that the reader read, and of
    /// the descriptors that came with that, which `fds` gives in that order, after that of the
    /// socket. A connection that takes over, in this process or through the record of the
    /// hand-over, yields each message with its own descriptors.
    #[test]
    #[timeout(15000)]
    fn messages_queued_on_the_stream_are_handed_over_with_their_descriptors() {
        under_every_runtime(|runtime| async move {
            for record in [false, true] {
                let (stream, peer, probe) = served(&runtime).await;
                let conn = Connection::from(&stream);
                let pipes = [pipe(), pipe(), pipe(), pipe()];
                let fd = |i: usize| crate::Fd::from(&pipes[i]);
                let msgs = [
                    Message::signal(PATH, INTERFACE, "WithFds")
                        .build(&fd(0))
                        .unwrap(),
                    Message::signal(PATH, INTERFACE, "WithFds")
                        .build(&(fd(1), fd(2)))
                        .unwrap(),
                    Message::signal(PATH, INTERFACE, "WithFds")
                        .build(&fd(3))
                        .unwrap(),
                ];
                let fds: Vec<Vec<_>> = msgs
                    .iter()
                    .map(|msg| msg.data().fds().iter().map(AsFd::as_fd).collect())
                    .collect();

                send_with_fds(&peer, &msgs[0].data()[..], &fds[0]);
                send_with_fds(&peer, &msgs[1].data()[..], &fds[1]);
                wait_until(|| conn.inner.msg_receiver.len() == 2);
                // The descriptors go with the first bytes of a message, as D-Bus has it.
                send_with_fds(&peer, &msgs[2].data()[..20], &fds[2]);
                wait_until(|| unread_len(&probe) == 0);

                let handover = stream.take_handover().await.unwrap();

                let sent = [
                    &msgs[0].data()[..],
                    &msgs[1].data()[..],
                    &msgs[2].data()[..20],
                ]
                .concat();
                assert_eq!(unread(&handover), sent, "record: {record}");
                assert_eq!(handover.queued.len(), 2, "record: {record}");
                assert_eq!(handover.tail, &msgs[2].data()[..20], "record: {record}");
                assert_eq!(handover.fds().len(), 1 + pipes.len());
                let inodes: Vec<_> = handover
                    .fds()
                    .into_iter()
                    .skip(1)
                    .map(|fd| inode(&fd))
                    .collect();
                assert_eq!(inodes, pipes.each_ref().map(inode), "record: {record}");
                drop(conn);
                let handover = if record {
                    through_a_record(handover, 0)
                } else {
                    handover
                };
                let mut stream = Builder::handover(handover)
                    .on_runtime(&runtime)
                    .build_message_stream()
                    .await
                    .unwrap();
                (&peer).write_all(&msgs[2].data()[20..]).unwrap();
                for sent in &msgs {
                    let received = stream.next().await.unwrap().unwrap();
                    assert_eq!(&received.data()[..], &sent.data()[..]);
                    let inodes: Vec<_> = received.data().fds().iter().map(inode).collect();
                    let sent: Vec<_> = sent.data().fds().iter().map(inode).collect();
                    assert_eq!(inodes, sent, "record: {record}");
                }
            }
        });
    }

    /// The messages that a connection hands over are the messages that its stream had queued, not
    /// copies of their bytes, and so are those that a connection that takes over in this process
    /// yields, at positions among its own.
    #[test]
    #[timeout(15000)]
    fn queued_messages_are_handed_over_as_they_are() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = channel_pair(&runtime).await;
            let msgs = [signal(1), signal(2)];
            // A clone has the messages that the stream has queued, and goes before the hand-over.
            let queued = {
                let mut probe = stream.clone();
                for msg in &msgs {
                    peer.send(msg).await.unwrap();
                }

                [
                    probe.next().await.unwrap().unwrap(),
                    probe.next().await.unwrap().unwrap(),
                ]
            };

            let handover = stream.take_handover().await.unwrap();

            let bytes = |msg: &Message| msg.data().as_ptr();
            assert_eq!(
                handover.queued().map(bytes).collect::<Vec<_>>(),
                queued.iter().map(bytes).collect::<Vec<_>>(),
            );
            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            let received = [
                stream.next().await.unwrap().unwrap(),
                stream.next().await.unwrap().unwrap(),
            ];
            assert_eq!(
                received.iter().map(bytes).collect::<Vec<_>>(),
                queued.iter().map(bytes).collect::<Vec<_>>(),
            );
            assert!(
                received[0].recv_position() < received[1].recv_position(),
                "{received:?}"
            );
        });
    }

    /// A connection that took over is handed over in turn with the messages that it was handed
    /// and has yet to yield: those that its stream had queued, then those that its reader had yet
    /// to queue, which those had who had them before, then what was read after them. A connection
    /// that takes over from that hand-over yields all of them, in order.
    #[test]
    #[timeout(15000)]
    fn a_connection_that_took_over_hands_over_what_it_is_yet_to_yield() {
        under_every_runtime(|runtime| async move {
            let msgs = [1, 2, 3, 4].map(signal);
            let tail = &msgs[3].data()[..10];
            let (ours, peer) = UnixStream::pair().unwrap();
            let mut handover = handover(HandoverSocket::UnixStream(ours), true);
            handover.queued = nobody_had(&msgs[..3]);
            handover.queued[2].1 = Had::SERVER;
            handover.tail = tail.to_vec();
            // The stream of the connection that takes over has room for one message, so its
            // reader waits for room for the second, with the third still to queue.
            let stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .max_queued(NonZeroUsize::MIN)
                .build_message_stream()
                .await
                .unwrap();
            let conn = Connection::from(&stream);
            wait_until(|| conn.inner.msg_receiver.is_full());

            let handover = stream.take_handover().await.unwrap();

            let had: Vec<_> = handover.queued.iter().map(|(_, had)| *had).collect();
            assert_eq!(had, [Had::NONE, Had::NONE, Had::SERVER]);
            assert_eq!(
                unread(&handover),
                [concat(&msgs[..3]), tail.to_vec()].concat()
            );
            drop(conn);
            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            (&peer).write_all(&msgs[3].data()[10..]).unwrap();
            for sent in &msgs {
                let received = stream.next().await.unwrap().unwrap();
                assert_eq!(&received.data()[..], &sent.data()[..]);
            }
        });
    }

    /// A connection that stopped in the middle of a message hands over its socket with the part
    /// of the message that it read, and a connection that takes over goes on with that message.
    #[test]
    #[timeout(15000)]
    fn a_message_cut_short_is_handed_over() {
        under_every_runtime(|runtime| async move {
            hand_over_in_the_middle_of(&runtime, &signal(2), 10).await;
        });
    }

    /// As for a message that fits in the buffer of the reader, but for one that doesn't, of which
    /// as much as came in is handed over in the allocation of the message, which has room for the
    /// rest of it.
    #[test]
    #[timeout(15000)]
    fn a_long_message_cut_short_is_handed_over() {
        under_every_runtime(|runtime| async move {
            let long = Message::signal(PATH, INTERFACE, "Long")
                .build(&vec![7u8; 10 * 1024])
                .unwrap();

            let room = hand_over_in_the_middle_of(&runtime, &long, 6000).await;

            assert_eq!(
                room,
                long.data().len(),
                "the hand-over has no room for the rest of the message",
            );
        });
    }

    /// The file descriptors that came in with the part of a message that was read are handed over
    /// with it, in the order that they came in, and the message carries them once a connection
    /// that takes over has the rest of it.
    #[test]
    #[timeout(15000)]
    fn descriptors_that_came_in_are_handed_over() {
        under_every_runtime(|runtime| async move {
            let (stream, peer, probe) = served(&runtime).await;
            let pipes = [pipe(), pipe()];
            let msg = Message::signal(PATH, INTERFACE, "WithFds")
                .build(&(crate::Fd::from(&pipes[0]), crate::Fd::from(&pipes[1])))
                .unwrap();
            let fds: Vec<_> = msg.data().fds().iter().map(AsFd::as_fd).collect();

            // The descriptors go with the first bytes of the message, as D-Bus has it.
            send_with_fds(&peer, &msg.data()[..20], &fds);
            wait_until(|| unread_len(&probe) == 0);
            let handover = stream.take_handover().await.unwrap();

            assert_eq!(unread(&handover), &msg.data()[..20]);
            let inodes: Vec<_> = handover
                .fds()
                .into_iter()
                .skip(1)
                .map(|fd| inode(&fd))
                .collect();
            assert_eq!(inodes, pipes.each_ref().map(inode));
            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            (&peer).write_all(&msg.data()[20..]).unwrap();
            let received = stream.next().await.unwrap().unwrap();
            assert_eq!(&received.data()[..], &msg.data()[..]);
            let inodes: Vec<_> = received.data().fds().iter().map(inode).collect();
            assert_eq!(inodes, pipes.each_ref().map(inode));
        });
    }

    /// Once a connection is handed over, nothing is written to its socket through it or through
    /// any clone of it, and closing it leaves the socket alone: the peer sees the connection go
    /// only once the socket that was handed over is dropped.
    #[test]
    #[timeout(15000)]
    fn nothing_is_written_once_the_connection_is_handed_over() {
        under_every_runtime(|runtime| async move {
            let (stream, peer, probe) = served(&runtime).await;
            // Only the socket that is handed over is to keep the connection open.
            drop(probe);
            let conn = Connection::from(&stream);
            let clone = conn.clone();

            let handover = stream.take_handover().await.unwrap();

            let msg = signal(1);
            assert_not_connected(conn.send(&msg).await);
            assert_not_connected(clone.send(&msg).await);
            assert_not_connected(clone.send_all(&[msg]).await);
            assert_not_connected(conn.flush().await);
            // The server of a connection has the credentials of its peer from the handshake.
            conn.peer_creds().await.unwrap();
            clone.close().await.unwrap();
            peer.set_nonblocking(true).unwrap();
            let read = (&peer).read(&mut [0; 1]);
            assert!(
                matches!(&read, Err(e) if e.kind() == ErrorKind::WouldBlock),
                "the peer got {read:?}",
            );
            drop(handover);
            let read = (&peer).read(&mut [0; 1]);
            assert!(matches!(read, Ok(0)), "the peer got {read:?}");
        });
    }

    /// A connection over a TCP socket that zbus drives itself, built with `Builder::tcp_stream`,
    /// hands over a new descriptor of the socket as a TCP stream, whose record says so.
    #[test]
    #[timeout(15000)]
    fn a_tcp_stream_is_handed_over_as_one() {
        under_every_runtime(|runtime| async move {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let theirs = listener.accept().unwrap().0;
            let guid = Guid::generate();
            let (stream, peer) = futures_util::try_join!(
                Builder::tcp_stream(ours)
                    .p2p()
                    .on_runtime(&runtime)
                    .build_message_stream(),
                Builder::tcp_stream(theirs)
                    .server(&guid)
                    .p2p()
                    .auth_mechanism(AuthMechanism::Anonymous)
                    .on_runtime(&runtime)
                    .build(),
            )
            .unwrap();

            let handover = stream.take_handover().await.unwrap();

            assert_eq!(saved(&handover).0[24], TCP_STREAM);
            match handover.socket {
                HandoverSocket::TcpStream(socket) => carries_what_is_sent(socket, &peer).await,
                socket => panic!("a TCP socket was handed over as {socket:?}"),
            }
        });
    }

    /// A connection to a `unix:` address hands over a new descriptor of its socket as a unix
    /// stream, whose record says so.
    #[test]
    #[timeout(15000)]
    fn a_connection_to_a_unix_address_is_handed_over_as_a_unix_stream() {
        under_every_runtime(|runtime| async move {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("socket");
            let listener = UnixListener::bind(&path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = Address::from(Transport::Unix(Unix::new(UnixSocket::File(path))));
            let guid = Guid::generate();
            // The connection connects to the listener as it is built, which may be after this is
            // first polled.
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
            let (stream, peer) = futures_util::try_join!(
                Builder::address(address)
                    .p2p()
                    .on_runtime(&runtime)
                    .build_message_stream(),
                serving,
            )
            .unwrap();

            let handover = stream.take_handover().await.unwrap();

            assert_eq!(saved(&handover).0[24], UNIX_STREAM);
            match handover.socket {
                HandoverSocket::UnixStream(socket) => carries_what_is_sent(socket, &peer).await,
                socket => panic!("a unix socket was handed over as {socket:?}"),
            }
        });
    }

    /// A send through a write half of your own that can't resume writes, cut off midway, keeps a
    /// connection from being handed over, as the socket may hold a part of a message, of which the
    /// peer could make no sense. The hand-over finds that out before it stops the connection
    /// reading, so the connection reads on. It still sends, and closing it shuts the socket down.
    #[test]
    #[timeout(15000)]
    fn a_send_cut_off_midway_keeps_the_connection_from_being_handed_over() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = over_a_socket_pair_of_your_own(&runtime).await;
            let conn = Connection::from(&stream);
            let big = big_signal();
            {
                let sending = pin!(conn.send(&big));
                stuck(&runtime, sending, &peer).await;
            }

            let handed_over = stream.take_handover().await;

            let Err(Error::InputOutput(e)) = &handed_over else {
                panic!("a connection with a torn send was handed over: {handed_over:?}");
            };
            assert_eq!(e.kind(), ErrorKind::InvalidData, "{e}");
            assert!(
                !conn.is_closed(),
                "the refused hand-over closed the connection"
            );
            let reading = MessageStream::for_match_rule(signals(), &conn, None).await;
            assert!(
                reading.is_ok(),
                "the connection stopped reading: {reading:?}"
            );
            let sent = futures_lite::future::poll_once(pin!(conn.send(&signal(1)))).await;
            assert!(
                !matches!(sent, Some(Err(_))),
                "the send was refused: {sent:?}"
            );
            conn.clone().close().await.unwrap();
            // The peer gets what the socket holds, then sees it end.
            let mut received = vec![];
            (&peer).read_to_end(&mut received).unwrap();
            assert!(received.len() < big.data().len());
        });
    }

    /// A hand-over given up on while a send through a write half of your own that can't resume
    /// writes holds the socket leaves the connection stopped: calls fail before they are sent, and
    /// so does a stream for a match rule. The send goes on once the peer reads, and messages that
    /// expect no reply still go out. The messages that the hand-over took off its stream went with
    /// the stream, so every later hand-over, through a stream or through none, which would miss
    /// them, fails, even once the send is through.
    #[test]
    #[timeout(15000)]
    fn a_hand_over_given_up_on_leaves_the_connection_stopped() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = over_a_socket_pair_of_your_own(&runtime).await;
            let conn = Connection::from(&stream);
            queue_two(&conn, &peer);
            let big = big_signal();
            let mut sending = pin!(conn.send(&big));
            stuck(&runtime, sending.as_mut(), &peer).await;

            let given_up = runtime
                .timeout(stream.take_handover(), Duration::from_millis(100))
                .await;

            let Err(Error::InputOutput(e)) = &given_up else {
                panic!("the hand-over didn't wait for the send: {given_up:?}");
            };
            assert_eq!(e.kind(), ErrorKind::TimedOut, "{e}");
            assert!(
                !conn.is_closed(),
                "the given up hand-over closed the connection"
            );
            let late = conn
                .call_method(None::<()>, PATH, Some(INTERFACE), "Late", &())
                .await;
            assert_not_connected(late);
            assert_not_connected(MessageStream::for_match_rule(signals(), &conn, None).await);
            assert_not_connected(MessageStream::from(&conn).take_handover().await);
            assert_not_connected(conn.clone().take_handover().await);
            let len = big.data().len();
            let reading = thread::spawn(move || {
                let mut received = vec![0; len];
                (&peer).read_exact(&mut received).unwrap();

                (received, peer)
            });
            sending.await.unwrap();
            let (received, peer) = reading.join().unwrap();
            assert_eq!(received, &big.data()[..]);
            // The late call never went out, so this is the next message that the peer gets.
            let msg = signal(3);
            conn.send(&msg).await.unwrap();
            let mut received = vec![0; msg.data().len()];
            (&peer).read_exact(&mut received).unwrap();
            assert_eq!(received, &msg.data()[..]);
            assert_not_connected(conn.clone().take_handover().await);
        });
    }

    /// A send under way through a write half of your own that can't resume writes, cut off midway
    /// once a hand-over stopped the connection reading, fails the hand-over, which leaves the
    /// connection stopped.
    #[test]
    #[timeout(15000)]
    fn a_send_cut_off_midway_during_the_hand_over_fails_it() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = over_a_socket_pair_of_your_own(&runtime).await;
            let conn = Connection::from(&stream);
            let big = big_signal();
            let mut sending = Box::pin(conn.send(&big));
            stuck(&runtime, sending.as_mut(), &peer).await;

            // The hand-over is polled first, so it has stopped the connection reading by the time
            // that the send is cut off.
            let cutting = async { drop(sending) };
            let (handed_over, ()) =
                futures_util::future::join(stream.take_handover(), cutting).await;

            let Err(Error::InputOutput(e)) = &handed_over else {
                panic!("a connection with a torn send was handed over: {handed_over:?}");
            };
            assert_eq!(e.kind(), ErrorKind::InvalidData, "{e}");
            assert_not_connected(MessageStream::for_match_rule(signals(), &conn, None).await);
        });
    }

    /// A send through a write half of your own that can't resume writes, under way as the
    /// hand-over starts, which the hand-over waits for, and which fails midway as the peer goes,
    /// fails no hand-over, any more than one that goes through: the peer receives nothing more, so
    /// nothing follows the part of the message in the socket.
    #[test]
    #[timeout(15000)]
    fn a_send_cut_off_midway_as_the_peer_goes_fails_no_hand_over() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = over_a_socket_pair_of_your_own(&runtime).await;
            let conn = Connection::from(&stream);
            let queued = queue_two(&conn, &peer);
            let big = big_signal();
            let mut sending = pin!(conn.send(&big));
            stuck(&runtime, sending.as_mut(), &peer).await;
            let mut handing_over = pin!(stream.take_handover());
            let waiting = futures_lite::future::poll_once(handing_over.as_mut()).await;
            assert!(waiting.is_none(), "the hand-over didn't wait for the send");
            wait_until(|| !conn.inner.socket_status.stop.reading());

            drop(peer);
            let (handed_over, sent) = futures_util::future::join(handing_over, sending).await;

            // The peer went with part of the message unread, which Linux reports as a reset.
            let Err(Error::InputOutput(e)) = &sent else {
                panic!("the send went through: {sent:?}");
            };
            assert!(
                matches!(e.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset),
                "{e}"
            );
            assert_eq!(unread(&handed_over.unwrap()), queued);
        });
    }

    /// A connection over a socket whose kernel dropped file descriptors that came in isn't handed
    /// over, as the connection that takes over couldn't tell which messages those that come in
    /// after them are for. The hand-over fails before anything is done to the connection, which
    /// reads on: a stream made after it fails on the first message that lacks descriptors.
    #[test]
    #[timeout(15000)]
    fn a_connection_whose_descriptors_the_kernel_dropped_is_not_handed_over() {
        under_every_runtime(|runtime| async move {
            let (peer, theirs) = UnixStream::pair().unwrap();
            let socket = registered(&runtime, theirs, DropsOne::default()).unwrap();
            let mut stream = Builder::authenticated_socket(socket, Guid::generate())
                .on_runtime(&runtime)
                .p2p()
                .build_message_stream()
                .await
                .unwrap();
            let before = signal(1);
            let lacking = with_fds(2);
            let (start, end) = lacking.data().split_at(lacking.data().len() / 2);
            // The descriptors of the second message come with the first, and the socket drops one
            // of them.
            let fds: Vec<_> = lacking.data().fds().iter().map(|fd| fd.as_fd()).collect();
            let bytes = [IoSlice::new(&before.data()[..]), IoSlice::new(start)];
            zocket::sendmsg(&peer, &bytes, &fds).unwrap();
            let received = stream.next().await.unwrap().unwrap();
            assert_eq!(&received.data()[..], &before.data()[..]);
            let conn = Connection::from(&stream);

            let error = stream.take_handover().await.unwrap_err();

            assert_fds_dropped(&error);
            let mut stream = MessageStream::from(&conn);
            (&peer).write_all(end).unwrap();
            let error = stream.next().await.unwrap().unwrap_err();
            assert_fds_dropped(&error);
            // The reader failed, rather than came to the end of the input, after which a hand-over
            // would hand over what it read.
            wait_until(|| !conn.inner.socket_status.stop.reading());
            let reader_end = conn.inner.socket_status.stop.reader_end.lock().unwrap();
            assert!(
                matches!(*reader_end, ReaderEnd::Failed),
                "the reader {reader_end:?}"
            );
        });
    }

    /// The kernel dropping file descriptors that come in while a hand-over waits for the calls
    /// under way fails the hand-over too, once the connection stopped reading.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn descriptors_that_the_kernel_drops_while_a_hand_over_waits_fail_it() {
        under_every_runtime(|runtime| async move {
            let (peer, theirs) = UnixStream::pair().unwrap();
            // What the reader is yet to take off the socket is read through a descriptor of its
            // own.
            let probe = theirs.try_clone().unwrap();
            let socket = registered(&runtime, theirs, DropsOne::default()).unwrap();
            let waiter = InlineWaiter::default();
            let (started, released) = (waiter.started.clone(), waiter.released.clone());
            let stream = Builder::authenticated_socket(socket, Guid::generate())
                .on_runtime(&runtime)
                .p2p()
                .serve_at(PATH, waiter)
                .build_message_stream()
                .await
                .unwrap();
            let wait = Message::method_call(PATH, "Wait")
                .interface(INTERFACE)
                .build(&())
                .unwrap();
            (&peer).write_all(&wait.data()[..]).unwrap();
            started.passed().await;

            let mut handing_over = pin!(stream.take_handover());
            let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
            assert!(
                handed_over.is_none(),
                "handed over with a call under way: {handed_over:?}"
            );
            // The descriptors of a message come with its start, and the socket drops one of them.
            let msg = with_fds(1);
            let start = &msg.data()[..msg.data().len() / 2];
            let fds: Vec<_> = msg.data().fds().iter().map(|fd| fd.as_fd()).collect();
            zocket::sendmsg(&peer, &[IoSlice::new(start)], &fds).unwrap();
            wait_until(|| unread_len(&probe) == 0);
            released.open();

            let error = handing_over.await.unwrap_err();
            assert_fds_dropped(&error);
        });
    }

    /// A send over a socket that zbus drives, cut off midway, as the peer doesn't read, holds no
    /// hand-over up: the hand-over holds the rest of its message, and the connection that takes
    /// over, in this process or through the record of the hand-over, counts it from the start,
    /// and writes it ahead of its first send, once the peer reads. The peer gets the message
    /// whole, then the next one.
    #[test]
    #[timeout(15000)]
    fn the_rest_of_a_send_cut_off_midway_is_handed_over() {
        under_every_runtime(|runtime| async move {
            for record in [false, true] {
                let (stream, peer, _probe) = served(&runtime).await;
                let conn = Connection::from(&stream);
                let (big, next) = (big_signal(), signal(1));
                stuck(&runtime, pin!(conn.send(&big)), &peer).await;
                let unwritten = conn.unwritten_len();
                assert!(unwritten > 0, "the send left nothing to write");

                let handover = stream.take_handover().await.unwrap();

                assert_eq!(handover.unwritten_len(), unwritten, "record: {record}");
                assert_eq!(conn.unwritten_len(), 0);
                let handover = if record {
                    through_a_record(handover, 2)
                } else {
                    handover
                };
                let conn = Builder::handover(handover)
                    .on_runtime(&runtime)
                    .build()
                    .await
                    .unwrap();
                assert_eq!(conn.unwritten_len(), unwritten, "record: {record}");
                let reading = read_in_the_background(&peer, big.data().len() + next.data().len());
                conn.send(&next).await.unwrap();
                let received = reading.join().unwrap();
                assert_eq!(received, [&big.data()[..], &next.data()[..]].concat());
                assert_eq!(conn.unwritten_len(), 0);
            }
        });
    }

    /// A send that waits for a peer that doesn't read as the hand-over starts holds the hand-over
    /// up no more than one that was cut off: the hand-over has it stop waiting, as it prepares
    /// the connection, and holds what the send kept, the rest of the message that it was in the
    /// middle of and the messages after it, which the connection that takes over writes.
    #[test]
    #[timeout(15000)]
    fn a_send_that_waits_for_the_peer_holds_no_hand_over_up() {
        under_every_runtime(|runtime| async move {
            let (stream, peer, _probe) = served(&runtime).await;
            let conn = Connection::from(&stream);
            let msgs = [big_signal(), signal(1)];
            let mut sending = pin!(conn.send_all(&msgs));
            stuck(&runtime, sending.as_mut(), &peer).await;

            let (handed_over, sent) =
                futures_util::future::join(stream.take_handover(), sending).await;

            sent.unwrap();
            let handover = handed_over.unwrap();
            let [big, after] = &msgs;
            let unwritten = handover.unwritten_len();
            assert!(
                after.data().len() < unwritten && unwritten < big.data().len() + after.data().len(),
                "{unwritten} bytes left to write",
            );
            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let reading = read_in_the_background(&peer, concat(&msgs).len());
            conn.flush().await.unwrap();
            assert_eq!(reading.join().unwrap(), concat(&msgs));
        });
    }

    /// A flush that waits for a peer that doesn't read holds a hand-over up, as it waits for the
    /// peer to take what the connection has left to write: the hand-over goes on once the flush
    /// is through.
    #[test]
    #[timeout(15000)]
    fn a_flush_under_way_holds_the_hand_over_up() {
        under_every_runtime(|runtime| async move {
            let (stream, peer, _probe) = served(&runtime).await;
            let conn = Connection::from(&stream);
            let big = big_signal();
            stuck(&runtime, pin!(conn.send(&big)), &peer).await;
            let mut flushing = pin!(conn.flush());
            let flushed = futures_lite::future::poll_once(flushing.as_mut()).await;
            assert!(flushed.is_none(), "the flush didn't wait for the peer");

            let mut handing_over = pin!(stream.take_handover());
            let waited = runtime
                .timeout(handing_over.as_mut(), Duration::from_millis(100))
                .await;

            let Err(Error::InputOutput(e)) = &waited else {
                panic!("the hand-over didn't wait for the flush: {waited:?}");
            };
            assert_eq!(e.kind(), ErrorKind::TimedOut, "{e}");
            let reading = read_in_the_background(&peer, big.data().len());
            flushing.await.unwrap();
            assert_eq!(reading.join().unwrap(), &big.data()[..]);
            let handover = handing_over.await.unwrap();
            assert_eq!(handover.unwritten_len(), 0);
        });
    }

    /// The messages that sends kept once a hand-over of the connection was prepared are handed over
    /// with their file descriptors, which `fds` gives last, after that of the socket and those of
    /// what was read, and the connection that takes over, through the record of the hand-over,
    /// writes each with its own.
    #[test]
    #[timeout(15000)]
    fn messages_left_to_write_are_handed_over_with_their_descriptors() {
        under_every_runtime(|runtime| async move {
            let (stream, peer, _probe) = served(&runtime).await;
            let conn = Connection::from(&stream);
            let pipes = [pipe(), pipe(), pipe()];
            let with = |i: usize| {
                Message::signal(PATH, INTERFACE, "WithFd")
                    .build(&crate::Fd::from(&pipes[i]))
                    .unwrap()
            };
            let received = with(0);
            send_with_fds(&peer, &received.data()[..], &[pipes[0].as_fd()]);
            wait_until(|| conn.inner.msg_receiver.len() == 1);
            assert!(conn.prepare_hand_over());
            let kept = [big_signal(), with(1), with(2)];
            conn.send_all(&kept).await.unwrap();

            let handover = stream.take_handover().await.unwrap();

            assert!(handover.unwritten_len() > concat(&kept[1..]).len());
            let inodes: Vec<_> = handover
                .fds()
                .into_iter()
                .skip(1)
                .map(|fd| inode(&fd))
                .collect();
            assert_eq!(inodes, pipes.each_ref().map(inode));
            drop(conn);
            let handover = through_a_record(handover, 6);
            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            let conn = Connection::from(&stream);
            let msg = stream.next().await.unwrap().unwrap();
            assert_eq!(&msg.data()[..], &received.data()[..]);
            let mut peer = Reader::new(Arc::new(registered(&runtime, peer, UnixOps).unwrap()));
            let receiving = async {
                let mut msgs = vec![];
                for seq in 0..kept.len() {
                    let msg = peer
                        .receive_message(seq as u64, &mut vec![], &mut vec![])
                        .await;
                    msgs.push(msg.unwrap());
                }

                msgs
            };
            let (flushed, msgs) = futures_util::future::join(conn.flush(), receiving).await;
            flushed.unwrap();
            for (msg, sent) in msgs.iter().zip(&kept) {
                assert_eq!(&msg.data()[..], &sent.data()[..]);
                let inodes: Vec<_> = msg.data().fds().iter().map(inode).collect();
                let sent: Vec<_> = sent.data().fds().iter().map(inode).collect();
                assert_eq!(inodes, sent);
            }
        });
    }

    /// A connection that was closed isn't handed over.
    #[test]
    #[timeout(15000)]
    fn a_closed_connection_is_not_handed_over() {
        under_every_runtime(|runtime| async move {
            let (stream, _peer) = channel_pair(&runtime).await;
            Connection::from(&stream).close().await.unwrap();

            // The reader of a channel reads on after a close, as long as the peer is there.
            assert_not_connected(stream.take_handover().await);
        });
    }

    /// A connection over a socket that was closed isn't handed over, though its reader came to the
    /// end of the input as the socket was shut down, as it would have had the peer closed its end.
    #[test]
    #[timeout(15000)]
    fn a_connection_closed_over_a_socket_is_not_handed_over() {
        under_every_runtime(|runtime| async move {
            let (stream, _peer) = over_a_socket_pair(&runtime).await;
            let conn = Connection::from(&stream);

            conn.clone().close().await.unwrap();
            wait_until(|| !conn.inner.socket_status.stop.reading());

            {
                let end = conn.inner.socket_status.stop.reader_end.lock().unwrap();
                assert!(matches!(*end, ReaderEnd::Ended(_)), "the reader {end:?}");
            }
            assert_not_connected(stream.take_handover().await);
        });
    }

    /// A connection whose reader the runtime took away before it stopped isn't handed over.
    #[test]
    #[timeout(15000)]
    fn a_connection_whose_reader_was_taken_away_is_not_handed_over() {
        let runtime = AbortingRuntime::new();
        let (ours, theirs) = Channel::pair();

        futures_lite::future::block_on(async {
            let guid = Guid::generate();
            let (stream, _peer) = futures_util::try_join!(
                Builder::authenticated_socket(ours, guid.clone())
                    .p2p()
                    .runtime(runtime.clone())
                    .build_message_stream(),
                Builder::authenticated_socket(theirs, guid)
                    .p2p()
                    .runtime(TestRuntime::new())
                    .build(),
            )
            .unwrap();

            runtime.abort_tasks();
            Connection::from(&stream).closed().await;

            assert_not_connected(stream.take_handover().await);
        });
    }

    /// A hand-over through a stream fails, and does nothing to the connection, which reads on,
    /// while the connection has another stream without a match rule, be it a clone of the stream
    /// or one made from the connection. The stream goes with the hand-over, so a hand-over through
    /// the other one goes through then.
    #[test]
    #[timeout(15000)]
    fn a_hand_over_through_a_stream_fails_while_the_connection_has_another() {
        under_every_runtime(|runtime| async move {
            for clone in [true, false] {
                let (stream, peer) = channel_pair(&runtime).await;
                let conn = Connection::from(&stream);
                let mut other = match clone {
                    true => stream.clone(),
                    false => MessageStream::from(&conn),
                };

                let refused = stream.take_handover().await;

                assert!(
                    matches!(refused, Err(Error::Unsupported)),
                    "clone: {clone}, {refused:?}"
                );
                peer.send(&signal(1)).await.unwrap();
                let received = other.next().await.unwrap().unwrap();
                assert_eq!(members(&[received]), ["Test"], "clone: {clone}");
                peer.send(&signal(2)).await.unwrap();
                queued(&conn).await;
                let handover = other.take_handover().await.unwrap();
                assert_eq!(
                    who_had(&handover),
                    [(Type::Signal, Had::NONE)],
                    "clone: {clone}"
                );
            }
        });
    }

    /// A stream without a match rule that is made while a hand-over through another stream waits
    /// for the calls under way, and let go of before the connection stops reading, may have had
    /// what the hand-over holds: the hand-over fails once the connection stopped reading, and so
    /// does every later one, through a stream or through none.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_stream_made_while_the_connection_is_handed_over_fails_the_hand_over() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = serving(&runtime, InlineAsker).await;
            let conn = Connection::from(&stream);
            let mut peer_stream = MessageStream::from(&peer);

            let asking = peer.call_method(None::<()>, PATH, Some(INTERFACE), "Ask", &());
            let handing_over = async {
                // The method of the call asks the peer, so the call is under way.
                let question = peer_stream.next().await.unwrap().unwrap();
                let mut handing_over = pin!(stream.take_handover());
                let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
                assert!(handed_over.is_none(), "{handed_over:?}");
                {
                    let _made = MessageStream::from(&conn);
                }
                peer.reply(&question.header(), &"told").await.unwrap();

                handing_over.await
            };
            let (answer, refused) = futures_util::future::join(asking, handing_over).await;

            answer.unwrap();
            assert_not_connected(refused);
            assert_not_connected(MessageStream::from(&conn).take_handover().await);
            assert_not_connected(conn.take_handover().await);
        });
    }

    /// Nothing that zbus makes for a connection counts as another stream without a match rule: a
    /// connection that has an object server, a proxy with a stream of its signals and a stream for
    /// a match rule is handed over through its one stream without a match rule.
    #[cfg(all(feature = "service", feature = "proxy"))]
    #[test]
    #[timeout(15000)]
    fn a_connection_with_streams_for_match_rules_is_handed_over_through_its_stream() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = serving(&runtime, Echo).await;
            let conn = Connection::from(&stream);
            // A unique name, which a peer-to-peer connection needs no bus to resolve.
            let proxy = crate::Proxy::new(&conn, ":1.1", PATH, INTERFACE)
                .await
                .unwrap();
            let _signals = proxy.receive_signal("Test").await.unwrap();
            let _for_a_rule = MessageStream::for_match_rule(signals(), &conn, None)
                .await
                .unwrap();
            let reply = peer
                .call_method(None::<()>, PATH, Some(INTERFACE), "Echo", &"served")
                .await
                .unwrap();
            assert_eq!(reply.body().deserialize::<&str>().unwrap(), "served");

            let handover = stream.take_handover().await.unwrap();

            assert_eq!(who_had(&handover), [(Type::MethodCall, Had::SERVER)]);
        });
    }

    /// Of two hand-overs of a connection at once, through its stream and through none, one hands
    /// it over and the other finds it handed over already.
    #[test]
    #[timeout(15000)]
    fn a_connection_is_handed_over_once() {
        under_every_runtime(|runtime| async move {
            let (stream, _peer) = channel_pair(&runtime).await;
            let conn = Connection::from(&stream);

            let handing_over = conn.clone().take_handover();
            let handovers = futures_util::future::join(stream.take_handover(), handing_over).await;

            let (handover, refused) = match handovers {
                (Ok(handover), refused) | (refused, Ok(handover)) => (handover, refused),
                handovers => panic!("the connection wasn't handed over: {handovers:?}"),
            };
            assert_eq!(handover.saved_len(), None, "{handover:?}");
            assert_not_connected(refused);
            // The connection never asked for the credentials of its peer, and can't any more.
            let credentials = conn.peer_creds().await;
            assert!(
                matches!(&credentials, Err(e) if e.kind() == io::ErrorKind::NotConnected),
                "{credentials:?}",
            );
        });
    }

    /// A connection over a channel hands over its halves, with the messages that its stream had
    /// queued, and a connection that takes over gets those, then those that it is yet to read,
    /// while its peer goes on sending.
    #[test]
    #[timeout(15000)]
    fn a_channel_is_handed_over_with_the_messages_that_it_is_yet_to_read() {
        under_every_runtime(|runtime| async move {
            // However many of the messages the stream yielded before the hand-over.
            for taken in [0, 7, 50] {
                let (mut stream, peer) = channel_pair(&runtime).await;
                let msgs: Vec<_> = (0..50).map(signal).collect();

                let sending = async {
                    for msg in &msgs {
                        peer.send(msg).await.unwrap();
                    }
                };
                let receiving = async {
                    let mut received = vec![];
                    for _ in 0..taken {
                        received.push(stream.next().await.unwrap().unwrap());
                    }
                    let handover = stream.take_handover().await.unwrap();
                    // A channel has no descriptor to pass on.
                    assert_eq!(handover.saved_len(), None, "{handover:?}");
                    assert_eq!(handover.fds().len(), 0);
                    let mut stream = Builder::handover(handover)
                        .on_runtime(&runtime)
                        .build_message_stream()
                        .await
                        .unwrap();
                    // The peer is still sending the rest.
                    while received.len() < msgs.len() {
                        received.push(stream.next().await.unwrap().unwrap());
                    }

                    received
                };
                let ((), received) = futures_util::future::join(sending, receiving).await;

                let numbers: Vec<u32> = received
                    .iter()
                    .map(|msg| msg.body().deserialize().unwrap())
                    .collect();
                assert_eq!(numbers, (0..50).collect::<Vec<_>>(), "taken: {taken}");
            }
        });
    }

    /// A connection that takes over a channel puts the messages that come over the channel after
    /// those that it was handed, so its streams, joined in the order of the positions of their
    /// messages, yield them in the order that they came in.
    #[test]
    #[timeout(15000)]
    fn messages_after_a_take_over_are_ordered_after_those_handed_over() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = channel_pair(&runtime).await;
            let [handed, live] = ["Handed", "Live"]
                .map(|member| Message::signal(PATH, INTERFACE, member).build(&()).unwrap());

            peer.send(&handed).await.unwrap();
            // Queued on the stream, which hands it over.
            queued(&Connection::from(&stream)).await;
            let handover = stream.take_handover().await.unwrap();
            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            // A clone has what the stream has queued, and gets what the stream gets.
            let only = |member: &'static str| {
                let is_member = move |msg: &Result<Message>| {
                    msg.as_ref()
                        .is_ok_and(|msg| msg.header().member().unwrap().as_str() == member)
                };

                ordered_stream::OrderedStreamExt::filter(stream.clone(), is_member)
            };
            let joined = ordered_stream::join(only("Handed"), only("Live"));
            peer.send(&live).await.unwrap();
            let received = [
                stream.next().await.unwrap().unwrap(),
                stream.next().await.unwrap().unwrap(),
            ];

            assert_eq!(members(&received), ["Handed", "Live"]);
            assert!(
                received[0].recv_position() < received[1].recv_position(),
                "{received:?}"
            );
            // Both are queued on the clones by now.
            let joined: Vec<_> = ordered_stream::OrderedStreamExt::into_stream(joined)
                .take(2)
                .map(Result::unwrap)
                .collect()
                .await;
            assert_eq!(members(&joined), ["Handed", "Live"]);
        });
    }

    /// A connection over halves of your own, whose read half only receives bytes and says that it
    /// can take out what it read, is handed over in the middle of a message as its halves, and a
    /// connection that takes over goes on with that message.
    #[test]
    #[timeout(15000)]
    fn a_connection_over_halves_of_your_own_is_taken_over() {
        under_every_runtime(|runtime| async move {
            let (peer, theirs) = UnixStream::pair().unwrap();
            let probe = theirs.try_clone().unwrap();
            let split = recvmsg_only(&runtime, theirs, true);
            let mut stream = Builder::authenticated_socket(split, Guid::generate())
                .on_runtime(&runtime)
                .p2p()
                .build_message_stream()
                .await
                .unwrap();
            let msgs = [1, 2, 3].map(signal);

            let mut sent = msgs[0].data().to_vec();
            sent.extend_from_slice(&msgs[1].data()[..10]);
            (&peer).write_all(&sent).unwrap();
            let received = stream.next().await.unwrap().unwrap();
            assert_eq!(&received.data()[..], &msgs[0].data()[..]);
            wait_until(|| unread_len(&probe) == 0);
            let handover = stream.take_handover().await.unwrap();

            assert_eq!(unread(&handover), &msgs[1].data()[..10]);
            assert_eq!(handover.saved_len(), None, "{handover:?}");
            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            let mut rest = msgs[1].data()[10..].to_vec();
            rest.extend_from_slice(&msgs[2].data()[..]);
            (&peer).write_all(&rest).unwrap();
            for sent in &msgs[1..] {
                let received = stream.next().await.unwrap().unwrap();
                assert_eq!(&received.data()[..], &sent.data()[..]);
            }
        });
    }

    /// A hand-over of a connection to a bus isn't taken over as a peer-to-peer connection.
    #[test]
    #[timeout(15000)]
    fn a_bus_connection_isnt_taken_over_as_a_peer_to_peer_one() {
        under_every_runtime(|runtime| async move {
            let (ours, _theirs) = Channel::pair();
            let handover = handover(HandoverSocket::Socket(ours.into()), false);

            let built = Builder::handover(handover)
                .on_runtime(&runtime)
                .p2p()
                .build()
                .await;

            assert!(matches!(built, Err(Error::Unsupported)), "{built:?}");
        });
    }

    /// Once a connection took over, the messages that the process builds get serial numbers from
    /// the one that the hand-over gives on. A hand-over that gives a lower one doesn't lower them.
    #[test]
    #[timeout(15000)]
    fn serial_numbers_go_on_from_that_of_the_hand_over() {
        under_every_runtime(|runtime| async move {
            // Other tests build messages meanwhile, which only raises the serial numbers further.
            let floor = next_serial().checked_add(1000).unwrap();
            for next in [floor, NonZeroU32::MIN] {
                let (ours, _theirs) = Channel::pair();
                let mut handover = handover(HandoverSocket::Socket(ours.into()), true);
                handover.next_serial = next;

                let _conn = Builder::handover(handover)
                    .on_runtime(&runtime)
                    .build()
                    .await
                    .unwrap();

                let serial = signal(1).primary_header().serial_num();
                assert!(serial >= floor, "{serial} is below {floor}");
            }
        });
    }

    /// A connection to a bus that takes over, in this process or through the record of the
    /// hand-over, has the unique name of the hand-over, and says no `Hello`: the first message that
    /// the bus gets from it is the first one that it sends.
    #[test]
    #[timeout(15000)]
    fn a_bus_connection_takes_over_with_its_unique_name() {
        under_every_runtime(|runtime| async move {
            for record in [false, true] {
                // A peer-to-peer connection plays the bus.
                let (mut bus_stream, ours) = over_a_socket_pair(&runtime).await;
                let handover = handover(HandoverSocket::UnixStream(ours), false);
                let handover = if record {
                    through_a_record(handover, 1)
                } else {
                    handover
                };

                let conn = Builder::handover(handover)
                    .on_runtime(&runtime)
                    .build()
                    .await
                    .unwrap();

                assert!(
                    conn.is_bus(),
                    "a bus connection was taken over as a peer-to-peer one"
                );
                assert_eq!(conn.unique_name().unwrap().as_str(), UNIQUE_NAME);
                conn.emit_signal(None::<()>, PATH, INTERFACE, "Test", &())
                    .await
                    .unwrap();
                let msg = bus_stream.next().await.unwrap().unwrap();
                assert_eq!(msg.message_type(), Type::Signal);
                assert_eq!(msg.header().sender().unwrap(), UNIQUE_NAME);
            }
        });
    }

    /// A connection to a bus that is handed over, through its stream or not, carries over the rule
    /// of signals that its stream holds at the bus, and leaves no call that removes it: the
    /// connection that takes over goes on with the rule, with no call that adds it again, and its
    /// first stream for the rule yields the signals that came in for it since the hand-over, then
    /// those after, and the hand-over of that connection carries the rule over in turn. The rule of
    /// method calls of the connection, which the bus never had, is neither carried over nor
    /// removed.
    #[test]
    #[timeout(15000)]
    fn a_bus_connection_goes_on_with_the_match_rules_of_its_streams() {
        under_every_runtime(|runtime| async move {
            for through_its_stream in [false, true] {
                // A peer-to-peer connection plays the bus.
                let (mut bus, ours) = over_a_socket_pair(&runtime).await;
                let bus_conn = Connection::from(&bus);
                let stream = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                    .on_runtime(&runtime)
                    .build_message_stream()
                    .await
                    .unwrap();
                let conn = Connection::from(&stream);
                let (signals_stream, _) = futures_util::future::join(
                    MessageStream::for_match_rule(signals(), &conn, None),
                    answer(&mut bus, "AddMatch"),
                )
                .await;
                let _signals_stream = signals_stream.unwrap();
                let _calls_stream = MessageStream::for_match_rule(calls(), &conn, None)
                    .await
                    .unwrap();

                let mut handover = if through_its_stream {
                    stream.take_handover().await.unwrap()
                } else {
                    conn.take_handover().await.unwrap()
                };

                let held = HeldRule {
                    rule: signals().into(),
                    times: 1,
                    capacity: DEFAULT_MAX_QUEUED,
                };
                for n in [0, 10] {
                    assert_eq!(handover.unwritten_len(), 0);
                    assert_eq!(handover.rules, std::slice::from_ref(&held));
                    bus_conn.send(&signal(n + 1)).await.unwrap();
                    let conn = Builder::handover(handover)
                        .on_runtime(&runtime)
                        .build()
                        .await
                        .unwrap();
                    bus_conn.send(&signal(n + 2)).await.unwrap();
                    let mut signals_stream = MessageStream::for_match_rule(signals(), &conn, None)
                        .await
                        .unwrap();
                    bus_conn.send(&signal(n + 3)).await.unwrap();
                    for expected in n + 1..=n + 3 {
                        let received = signals_stream.next().await.unwrap().unwrap();
                        assert_eq!(received.body().deserialize::<u32>().unwrap(), expected);
                    }
                    // The first message that the bus gets from the connection that took over is
                    // this one, not a call that adds the rule.
                    conn.send(&signal(99)).await.unwrap();
                    let sent = bus.next().await.unwrap().unwrap();
                    assert_eq!(sent.header().member().unwrap(), "Test");

                    handover = conn.take_handover().await.unwrap();
                }
            }
        });
    }

    /// A stream that goes once a hand-over asked the connection to stop reading leaves its match
    /// rule to the hand-over: one that was there as the connection stopped, as one is that its
    /// program drops as the stop ends it, has its rule carried over, and one that went before the
    /// connection stopped has its rule removed, once.
    #[test]
    #[timeout(15000)]
    fn a_stream_that_goes_during_the_hand_over_leaves_its_rule_to_it() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let tests = OwnedMatchRule::from(
                MatchRule::builder()
                    .msg_type(Type::Signal)
                    .member("Test")
                    .build()
                    .unwrap(),
            );
            let (read, _) = futures_util::future::join(
                MessageStream::for_match_rule(signals(), &conn, None),
                answer(&mut bus, "AddMatch"),
            )
            .await;
            let mut read = read.unwrap();
            let (gone, _) = futures_util::future::join(
                MessageStream::for_match_rule(tests.clone(), &conn, None),
                answer(&mut bus, "AddMatch"),
            )
            .await;
            let gone = gone.unwrap();
            // Held as a send under way holds it, which keeps the hand-over from taking the
            // connection apart until the streams are gone.
            let write = conn.inner.socket_write.lock().await;
            let mut handing_over = pin!(conn.clone().take_handover());
            {
                // Held, so that the reader, which takes it as it stops, stops only once `gone` is
                // gone.
                let _senders = conn.inner.msg_senders.lock().await;
                let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
                assert!(handed_over.is_none(), "{handed_over:?}");
                assert!(conn.inner.socket_status.stop.asked());
                // The removal that a drop of the stream queues, waited for.
                gone.async_drop().await;
            }

            let (handover, ()) = futures_util::future::join(handing_over, async move {
                let _write = write;
                // The stream ends once the connection stopped reading.
                while read.next().await.is_some() {}
                read.async_drop().await;
            })
            .await;

            let handover = handover.unwrap();
            let held = HeldRule {
                rule: signals().into(),
                times: 1,
                capacity: DEFAULT_MAX_QUEUED,
            };
            assert_eq!(handover.rules, [held]);
            let kept: Vec<Message> = handover.unwritten.kept.iter().cloned().collect();
            let [removal] = &kept[..] else {
                panic!("{} messages left to send", kept.len());
            };
            assert_eq!(removal.header().member().unwrap(), "RemoveMatch");
            assert_eq!(
                removal.body().deserialize::<String>().unwrap(),
                tests.to_string()
            );
        });
    }

    /// A stream that goes as the connection stops reading, once the bus took the call that removes
    /// its match rule, has the rule removed rather than carried over, though the stream still had
    /// its queue as the connection stopped: the bus may have removed the rule already, so the
    /// hand-over leaves a call that removes it, as for any other removal that the bus is yet to
    /// answer.
    #[test]
    #[timeout(15000)]
    fn a_rule_that_its_stream_was_removing_as_the_connection_stopped_is_removed() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let (stream, _) = futures_util::future::join(
                MessageStream::for_match_rule(signals(), &conn, None),
                answer(&mut bus, "AddMatch"),
            )
            .await;
            // The drop of the stream holds its queue until the bus answers the call that removes
            // its rule, which it never does.
            let mut dropping = pin!(stream.unwrap().async_drop());
            let futures_util::future::Either::Left((removal, _)) =
                futures_util::future::select(bus.next(), dropping.as_mut()).await
            else {
                panic!("the stream went with no answer from the bus");
            };
            let removal = removal.unwrap().unwrap();
            assert_eq!(removal.header().member().unwrap(), "RemoveMatch");

            let (handover, ()) =
                futures_util::future::join(conn.clone().take_handover(), dropping).await;

            let handover = handover.unwrap();
            assert!(handover.rules.is_empty(), "{:?}", handover.rules);
            let kept: Vec<Message> = handover.unwritten.kept.iter().cloned().collect();
            let [removal] = &kept[..] else {
                panic!("{} messages left to send", kept.len());
            };
            assert_eq!(removal.header().member().unwrap(), "RemoveMatch");
            assert_eq!(
                removal.body().deserialize::<String>().unwrap(),
                signals().to_string()
            );
        });
    }

    /// A connection to a bus over a write half of your own that can't resume writes leaves
    /// nothing to send with its hand-over, so it leaves the match rules that it doesn't carry over
    /// with the bus, such as one whose addition was given up on, and a peer-to-peer connection,
    /// which adds none at a bus, neither carries any over nor leaves any.
    #[test]
    #[timeout(15000)]
    fn some_connections_leave_no_calls_that_remove_their_match_rules() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let socket = Arc::new(registered(&runtime, ours, UnixOps).unwrap());
            let split = Split::new(
                Box::new(Reader::new(socket.clone())) as Box<dyn ReadHalf>,
                Box::new(SendmsgOnly(socket)) as Box<dyn WriteHalf>,
            );
            let conn = Builder::handover(handover(HandoverSocket::Socket(split), false))
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            // The making of the stream is given up on once the bus took the call that adds its
            // rule, which it never answers.
            {
                let mut making = Box::pin(MessageStream::for_match_rule(signals(), &conn, None));
                let futures_util::future::Either::Right((added, _)) =
                    futures_util::future::select(making.as_mut(), bus.next()).await
                else {
                    panic!("a stream was made with no answer from the bus");
                };
                assert_eq!(
                    added.unwrap().unwrap().header().member().unwrap(),
                    "AddMatch"
                );
            }

            let handed_over = conn.take_handover().await.unwrap();

            assert_eq!(handed_over.unwritten_len(), 0);
            assert!(handed_over.rules.is_empty());

            let (_peer, ours) = over_a_socket_pair(&runtime).await;
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), true))
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let _signals_stream = MessageStream::for_match_rule(signals(), &conn, None)
                .await
                .unwrap();

            let handed_over = conn.take_handover().await.unwrap();

            assert_eq!(handed_over.unwritten_len(), 0);
            assert!(handed_over.rules.is_empty());
        });
    }

    /// A stream for a match rule that is being made as the connection is handed over fails, as the
    /// reply of the bus to the call that adds its rule doesn't come in, but the bus may have added
    /// the rule all the same, so the hand-over leaves a call that removes it.
    #[test]
    #[timeout(15000)]
    fn a_rule_whose_addition_the_hand_over_cut_short_is_removed() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let (made, (added, handover)) = futures_util::future::join(
                MessageStream::for_match_rule(signals(), &conn, None),
                async {
                    // The bus takes the call, and the connection stops reading before it answers.
                    let added = bus.next().await.unwrap().unwrap();
                    assert_eq!(added.header().member().unwrap(), "AddMatch");

                    (added, conn.clone().take_handover().await.unwrap())
                },
            )
            .await;

            assert!(
                made.is_err(),
                "a stream was made as the connection stopped reading"
            );
            let kept: Vec<Message> = handover.unwritten.kept.iter().cloned().collect();
            let [removal] = &kept[..] else {
                panic!("{} messages left to send", kept.len());
            };
            assert_eq!(removal.header().member().unwrap(), "RemoveMatch");
            let rule = added.body().deserialize::<String>().unwrap();
            assert_eq!(removal.body().deserialize::<String>().unwrap(), rule);
        });
    }

    /// A stream for a match rule whose making is dropped once the bus took the call that adds its
    /// rule leaves the rule with the bus, which may have added it, so the hand-over leaves a call
    /// that removes it. So does one whose making is kept, but no longer polled, which the hand-over
    /// doesn't wait for.
    #[test]
    #[timeout(15000)]
    fn a_rule_whose_addition_was_given_up_on_is_removed() {
        under_every_runtime(|runtime| async move {
            for given_up in [true, false] {
                let (mut bus, ours) = over_a_socket_pair(&runtime).await;
                let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                    .on_runtime(&runtime)
                    .build()
                    .await
                    .unwrap();
                let mut making = Box::pin(MessageStream::for_match_rule(signals(), &conn, None));
                // The bus takes the call, and never answers it.
                let futures_util::future::Either::Right((added, _)) =
                    futures_util::future::select(making.as_mut(), bus.next()).await
                else {
                    panic!("a stream was made with no answer from the bus");
                };
                let added = added.unwrap().unwrap();
                assert_eq!(added.header().member().unwrap(), "AddMatch");
                let making = (!given_up).then_some(making);

                let handover = conn.clone().take_handover().await.unwrap();

                let kept: Vec<Message> = handover.unwritten.kept.iter().cloned().collect();
                let [removal] = &kept[..] else {
                    panic!("{} messages left to send", kept.len());
                };
                assert_eq!(removal.header().member().unwrap(), "RemoveMatch");
                let rule = added.body().deserialize::<String>().unwrap();
                assert_eq!(removal.body().deserialize::<String>().unwrap(), rule);
                if let Some(making) = making {
                    assert!(
                        making.await.is_err(),
                        "a stream was made as the connection was handed over"
                    );
                }
            }
        });
    }

    /// A rule whose addition the bus refused is not with the bus, so the hand-over neither carries
    /// it over nor leaves a call that removes it.
    #[test]
    #[timeout(15000)]
    fn a_rule_whose_addition_was_refused_is_not_removed() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let (made, ()) = futures_util::future::join(
                MessageStream::for_match_rule(signals(), &conn, None),
                async {
                    let addition = bus.next().await.unwrap().unwrap();
                    assert_eq!(addition.header().member().unwrap(), "AddMatch");
                    let refusal = Message::error(
                        &addition.header(),
                        "org.freedesktop.DBus.Error.LimitsExceeded",
                    )
                    .build(&"refused")
                    .unwrap();
                    bus_conn.send(&refusal).await.unwrap();
                },
            )
            .await;
            assert!(
                made.is_err(),
                "a stream was made for a rule that the bus refused"
            );

            let handover = conn.take_handover().await.unwrap();

            assert!(handover.rules.is_empty(), "{:?}", handover.rules);
            assert_eq!(handover.unwritten.kept.len(), 0);
        });
    }

    /// A rule whose removal the bus answered no to may still be with the bus, as dbus-daemon
    /// answers no where it runs out of memory before it removes the rule, so the hand-over leaves a
    /// call that removes it, but not where the bus answered that it doesn't have the rule.
    #[test]
    #[timeout(15000)]
    fn a_rule_whose_removal_failed_is_removed_unless_the_bus_lacks_it() {
        under_every_runtime(|runtime| async move {
            for (error, kept) in [
                ("org.freedesktop.DBus.Error.NoMemory", 1),
                ("org.freedesktop.DBus.Error.MatchRuleNotFound", 0),
            ] {
                let (mut bus, ours) = over_a_socket_pair(&runtime).await;
                let bus_conn = Connection::from(&bus);
                let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                    .on_runtime(&runtime)
                    .build()
                    .await
                    .unwrap();
                let (stream, added) = futures_util::future::join(
                    MessageStream::for_match_rule(signals(), &conn, None),
                    answer(&mut bus, "AddMatch"),
                )
                .await;
                // The stream removes its rule before its drop returns, and the bus answers no.
                futures_util::future::join(stream.unwrap().async_drop(), async {
                    let removal = bus.next().await.unwrap().unwrap();
                    assert_eq!(removal.header().member().unwrap(), "RemoveMatch");
                    let refusal = Message::error(&removal.header(), error)
                        .build(&"refused")
                        .unwrap();
                    bus_conn.send(&refusal).await.unwrap();
                })
                .await;

                let handover = conn.take_handover().await.unwrap();

                let kept_calls: Vec<Message> = handover.unwritten.kept.iter().cloned().collect();
                assert_eq!(kept_calls.len(), kept, "{error}");
                let rule = added.body().deserialize::<String>().unwrap();
                for removal in &kept_calls {
                    assert_eq!(removal.header().member().unwrap(), "RemoveMatch");
                    assert_eq!(removal.body().deserialize::<String>().unwrap(), rule);
                }
            }
        });
    }

    /// A rule whose removal failed, and that a stream is made for again, is added at the bus
    /// again, as the bus may not have it, and a hand-over carries it over, with each time that the
    /// bus may have it.
    #[test]
    #[timeout(15000)]
    fn a_rule_whose_removal_failed_is_added_again_for_a_new_stream() {
        under_every_runtime(|runtime| async move {
            for (error, times) in [
                ("org.freedesktop.DBus.Error.NoMemory", 2),
                ("org.freedesktop.DBus.Error.MatchRuleNotFound", 1),
            ] {
                let (mut bus, ours) = over_a_socket_pair(&runtime).await;
                let bus_conn = Connection::from(&bus);
                let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                    .on_runtime(&runtime)
                    .build()
                    .await
                    .unwrap();
                let (stream, _) = futures_util::future::join(
                    MessageStream::for_match_rule(signals(), &conn, None),
                    answer(&mut bus, "AddMatch"),
                )
                .await;
                futures_util::future::join(stream.unwrap().async_drop(), async {
                    let removal = bus.next().await.unwrap().unwrap();
                    assert_eq!(removal.header().member().unwrap(), "RemoveMatch");
                    let refusal = Message::error(&removal.header(), error)
                        .build(&"refused")
                        .unwrap();
                    bus_conn.send(&refusal).await.unwrap();
                })
                .await;

                let (stream, _) = futures_util::future::join(
                    MessageStream::for_match_rule(signals(), &conn, None),
                    answer(&mut bus, "AddMatch"),
                )
                .await;
                let _stream = stream.unwrap();
                let handover = conn.take_handover().await.unwrap();

                let [held] = &handover.rules[..] else {
                    panic!("{error}: {} rules carried over", handover.rules.len());
                };
                assert_eq!(held.rule, OwnedMatchRule::from(signals()), "{error}");
                assert_eq!(held.times, times, "{error}");
                assert_eq!(handover.unwritten.kept.len(), 0, "{error}");
            }
        });
    }

    /// A rule that the connection took over, and that no stream took, is removed by the next
    /// hand-over, as many times as the bus may have it, rather than carried over again.
    #[test]
    #[timeout(15000)]
    fn a_rule_that_no_stream_took_over_is_removed_by_the_next_hand_over() {
        under_every_runtime(|runtime| async move {
            let (_bus, ours) = over_a_socket_pair(&runtime).await;
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.rules = vec![HeldRule {
                rule: signals().into(),
                times: 2,
                capacity: DEFAULT_MAX_QUEUED,
            }];
            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();

            let handover = conn.take_handover().await.unwrap();

            assert!(handover.rules.is_empty());
            let kept: Vec<Message> = handover.unwritten.kept.iter().cloned().collect();
            assert_eq!(kept.len(), 2);
            for removal in &kept {
                let header = removal.header();
                assert_eq!(removal.message_type(), Type::MethodCall);
                assert_eq!(header.destination().unwrap(), "org.freedesktop.DBus");
                assert_eq!(header.path().unwrap(), "/org/freedesktop/DBus");
                assert_eq!(header.interface().unwrap(), "org.freedesktop.DBus");
                assert_eq!(header.member().unwrap(), "RemoveMatch");
                assert!(
                    removal
                        .primary_header()
                        .flags()
                        .contains(Flags::NO_REPLY_EXPECTED)
                );
                assert_eq!(
                    removal.body().deserialize::<String>().unwrap(),
                    signals().to_string()
                );
            }
        });
    }

    /// The queue of a rule that the connection took over holds the latest of the signals for it,
    /// as many as it has room for, until a stream for the rule takes them, and doesn't hold the
    /// reader up meanwhile, so the connection reads on.
    #[test]
    #[timeout(15000)]
    fn the_queue_of_a_rule_taken_over_holds_its_latest_signals() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.rules = vec![HeldRule {
                rule: signals().into(),
                times: 1,
                capacity: NonZeroUsize::new(2).unwrap(),
            }];
            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            for n in 1..=5 {
                bus_conn.send(&signal(n)).await.unwrap();
            }
            // The reply comes in after the signals.
            ping(&conn, &mut bus, answer).await;

            let mut signals_stream = MessageStream::for_match_rule(signals(), &conn, None)
                .await
                .unwrap();
            let received = signals_stream.next().await.unwrap().unwrap();
            assert_eq!(received.body().deserialize::<u32>().unwrap(), 4);
            bus_conn.send(&signal(6)).await.unwrap();

            for expected in 5..=6 {
                let received = signals_stream.next().await.unwrap().unwrap();
                assert_eq!(received.body().deserialize::<u32>().unwrap(), expected);
            }
        });
    }

    /// The stream that takes the queue of a rule that the connection took over doesn't hold the
    /// reader up before it has caught up with the signals held for it: the queue lets go of the
    /// oldest of them once it's full, so a call made before the stream is read gets its reply.
    /// Once it has caught up, the queue holds the reader up when it's full, as any other does.
    #[test]
    #[timeout(15000)]
    fn a_stream_lets_the_oldest_signals_held_for_it_go_until_it_caught_up() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.rules = vec![HeldRule {
                rule: signals().into(),
                times: 1,
                capacity: NonZeroUsize::new(2).unwrap(),
            }];
            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            for n in 1..=2 {
                bus_conn.send(&signal(n)).await.unwrap();
            }
            // The reply comes in after the signals.
            ping(&conn, &mut bus, answer).await;
            let mut signals_stream = MessageStream::for_match_rule(signals(), &conn, None)
                .await
                .unwrap();

            // A signal comes in for the full queue, and the program calls the bus before it reads
            // the stream.
            bus_conn.send(&signal(3)).await.unwrap();
            ping(&conn, &mut bus, answer).await;

            for expected in 2..=3 {
                let received = signals_stream.next().await.unwrap().unwrap();
                assert_eq!(received.body().deserialize::<u32>().unwrap(), expected);
            }
            // The stream caught up with the queue as it took the last signal off it.
            let lets_go = conn.inner.subscriptions.lock().await[&OwnedMatchRule::from(signals())]
                .1
                .overflow();
            assert!(!lets_go, "the queue still lets go of its oldest signals");
            let next = futures_lite::future::poll_once(signals_stream.next()).await;
            assert!(next.is_none(), "{next:?}");
        });
    }

    /// A stream that takes the queue of a rule that the connection took over, and finds no signal
    /// held for it there, has caught up with the queue at once: from then on, the queue holds the
    /// reader up when it's full, as any other does.
    #[test]
    #[timeout(15000)]
    fn a_stream_that_finds_no_signal_held_for_it_has_caught_up() {
        under_every_runtime(|runtime| async move {
            // The bus's end of the socket, which the connection reads from as long as it's open.
            let (_bus, ours) = over_a_socket_pair(&runtime).await;
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.rules = vec![HeldRule {
                rule: signals().into(),
                times: 1,
                capacity: NonZeroUsize::new(2).unwrap(),
            }];
            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let mut signals_stream = MessageStream::for_match_rule(signals(), &conn, None)
                .await
                .unwrap();

            let next = futures_lite::future::poll_once(signals_stream.next()).await;
            assert!(next.is_none(), "{next:?}");
            let lets_go = conn.inner.subscriptions.lock().await[&OwnedMatchRule::from(signals())]
                .1
                .overflow();
            assert!(!lets_go, "the queue still lets go of its oldest signals");
        });
    }

    /// A stream that goes takes the signals that only it had yet to take with it, which can leave
    /// the other streams for a rule that the connection took over caught up with its queue: from
    /// then on, the queue holds the reader up when it's full, as any other does.
    #[test]
    #[timeout(15000)]
    fn a_stream_that_goes_leaves_the_others_caught_up() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.rules = vec![HeldRule {
                rule: signals().into(),
                times: 1,
                capacity: NonZeroUsize::new(2).unwrap(),
            }];
            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            bus_conn.send(&signal(1)).await.unwrap();
            // The reply comes in after the signal.
            ping(&conn, &mut bus, answer).await;
            // The first stream takes the queue, with the signal held for it, and the second one
            // gets only the signals after it.
            let first = MessageStream::for_match_rule(signals(), &conn, None)
                .await
                .unwrap();
            let mut second = MessageStream::for_match_rule(signals(), &conn, None)
                .await
                .unwrap();
            bus_conn.send(&signal(2)).await.unwrap();

            let received = second.next().await.unwrap().unwrap();
            assert_eq!(received.body().deserialize::<u32>().unwrap(), 2);
            first.async_drop().await;
            let lets_go = conn.inner.subscriptions.lock().await[&OwnedMatchRule::from(signals())]
                .1
                .overflow();
            assert!(!lets_go, "the queue still lets go of its oldest signals");
        });
    }

    /// The signal stream of a proxy to a well-known name whose rules the connection took over
    /// yields the signals held for it of the connection that owns the name as the stream is made,
    /// and leaves out those of an owner that lost the name since the hand-over.
    #[cfg(feature = "proxy")]
    #[test]
    #[timeout(15000)]
    fn a_proxy_yields_the_held_signals_of_the_owner_of_its_name() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Owned");
            // The rules of the stream of the proxy for its signal, and of its watch of the owner of
            // its name.
            let signal_rule: OwnedMatchRule = MatchRule::builder()
                .msg_type(Type::Signal)
                .sender(name.as_str())
                .path(PATH)
                .interface(INTERFACE)
                .member("Test")
                .build()
                .unwrap()
                .to_owned()
                .into();
            let owner_rule: OwnedMatchRule = MatchRule::builder()
                .msg_type(Type::Signal)
                .sender("org.freedesktop.DBus")
                .path("/org/freedesktop/DBus")
                .interface("org.freedesktop.DBus")
                .member("NameOwnerChanged")
                .arg(0, name.as_str())
                .build()
                .unwrap()
                .to_owned()
                .into();
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.rules = [signal_rule, owner_rule]
                .into_iter()
                .map(|rule| HeldRule {
                    rule,
                    times: 1,
                    capacity: DEFAULT_MAX_QUEUED,
                })
                .collect();
            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let signal_from = |sender: &str, n: u32| {
                Message::signal(PATH, INTERFACE, "Test")
                    .sender(sender)
                    .build(&n)
                    .unwrap()
            };
            // The owner of the name sent a signal, then lost the name to another, which sent one
            // too.
            bus_conn.send(&signal_from(":1.1", 1)).await.unwrap();
            let owner_changed = Message::signal(
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "NameOwnerChanged",
            )
            .sender("org.freedesktop.DBus")
            .build(&(name.as_str(), ":1.1", ":1.2"))
            .unwrap();
            bus_conn.send(&owner_changed).await.unwrap();
            bus_conn.send(&signal_from(":1.2", 2)).await.unwrap();
            // The reply comes in after the signals.
            ping(&conn, &mut bus, answer).await;

            let proxy = crate::Proxy::new(&conn, name.as_str(), PATH, INTERFACE)
                .await
                .unwrap();
            // The bus has both rules already, so the one call is that for the owner of the name.
            let (stream, _) = futures_util::future::join(proxy.receive_signal("Test"), async {
                let call = bus.next().await.unwrap().unwrap();
                assert_eq!(call.header().member().unwrap(), "GetNameOwner");
                bus_conn.reply(&call.header(), &":1.2").await.unwrap();
            })
            .await;
            let mut stream = stream.unwrap();
            bus_conn.send(&signal_from(":1.2", 3)).await.unwrap();

            for expected in 2..=3 {
                let received = stream.next().await.unwrap();
                assert_eq!(received.body().deserialize::<u32>().unwrap(), expected);
            }
        });
    }

    /// A rule goes on with as much room as the queue of its streams has at the hand-over, as a
    /// stream of its own made it too, so the queue of the connection that takes over holds as many
    /// signals.
    #[test]
    #[timeout(15000)]
    fn a_rule_goes_on_with_the_room_that_its_streams_made() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let (stream, _) = futures_util::future::join(
                MessageStream::for_match_rule(signals(), &conn, Some(NonZeroUsize::MIN)),
                answer(&mut bus, "AddMatch"),
            )
            .await;
            let mut stream = stream.unwrap();
            let two = NonZeroUsize::new(2).unwrap();
            stream.set_max_queued(two);

            let handover = conn.take_handover().await.unwrap();
            assert_eq!(handover.rules[0].capacity, two);
            for n in 1..=2 {
                bus_conn.send(&signal(n)).await.unwrap();
            }
            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            // The reply comes in after the signals.
            ping(&conn, &mut bus, answer).await;
            let mut signals_stream = MessageStream::for_match_rule(signals(), &conn, None)
                .await
                .unwrap();

            for expected in 1..=2 {
                let received = signals_stream.next().await.unwrap().unwrap();
                assert_eq!(received.body().deserialize::<u32>().unwrap(), expected);
            }
        });
    }

    /// A stream that takes the queue of a rule that the connection took over gets the room that it
    /// asks for, where that is more than the queue had, and the queue keeps its room otherwise.
    #[test]
    #[timeout(15000)]
    fn a_stream_that_takes_a_queue_over_gets_the_room_that_it_asks_for() {
        under_every_runtime(|runtime| async move {
            let two = NonZeroUsize::new(2).unwrap();
            let four = NonZeroUsize::new(4).unwrap();
            for (asked, room) in [
                (None, two),
                (Some(NonZeroUsize::MIN), two),
                (Some(four), four),
            ] {
                let (_bus, ours) = over_a_socket_pair(&runtime).await;
                let mut handover = handover(HandoverSocket::UnixStream(ours), false);
                handover.rules = vec![HeldRule {
                    rule: signals().into(),
                    times: 1,
                    capacity: two,
                }];
                let conn = Builder::handover(handover)
                    .on_runtime(&runtime)
                    .build()
                    .await
                    .unwrap();

                let stream = MessageStream::for_match_rule(signals(), &conn, asked)
                    .await
                    .unwrap();

                assert_eq!(stream.max_queued(), room, "{asked:?}");
            }
        });
    }

    /// A rule that the bus may have more than once goes on all the same, and is removed once as
    /// its stream lets go of it, while the next hand-over removes it as many times as the bus may
    /// still have it.
    #[test]
    #[timeout(15000)]
    fn a_rule_taken_over_with_spares_is_removed_as_often_once_let_go_of() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.rules = vec![HeldRule {
                rule: signals().into(),
                times: 2,
                capacity: DEFAULT_MAX_QUEUED,
            }];
            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let mut signals_stream = MessageStream::for_match_rule(signals(), &conn, None)
                .await
                .unwrap();
            bus_conn.send(&signal(1)).await.unwrap();
            let received = signals_stream.next().await.unwrap().unwrap();
            assert_eq!(received.body().deserialize::<u32>().unwrap(), 1);

            futures_util::future::join(
                signals_stream.async_drop(),
                answer(&mut bus, "RemoveMatch"),
            )
            .await;
            let handover = conn.take_handover().await.unwrap();

            assert!(handover.rules.is_empty());
            let kept: Vec<Message> = handover.unwritten.kept.iter().cloned().collect();
            let [removal] = &kept[..] else {
                panic!("{} messages left to send", kept.len());
            };
            assert_eq!(removal.header().member().unwrap(), "RemoveMatch");
        });
    }

    /// When a connection takes over the match rule of the `NameLost` signals of a name, the reply
    /// to its request for the name supersedes such a signal that came in before it, so the
    /// connection keeps the name, until a later one.
    #[test]
    #[timeout(15000)]
    fn a_name_lost_before_the_reply_to_its_request_is_kept() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Kept");
            let lost = name_rule("NameLost", &name);
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.rules = vec![HeldRule {
                rule: lost.clone(),
                times: 1,
                capacity: DEFAULT_MAX_QUEUED,
            }];
            // The bus told the connection that was handed over that it lost the name.
            bus_conn
                .send(&name_signal("NameLost", &name))
                .await
                .unwrap();

            let (conn, _) = futures_util::future::join(
                Builder::handover(handover)
                    .on_runtime(&runtime)
                    .name(name.clone())
                    .allow_name_replacements(true)
                    .build(),
                async {
                    // The build asks not to queue for the name, so it watches it through the rule
                    // of its `NameLost` signals alone, which it took over.
                    let request = bus.next().await.unwrap().unwrap();
                    assert_eq!(request.header().member().unwrap(), "RequestName");
                    bus_conn
                        .reply(&request.header(), &(RequestNameReply::AlreadyOwner as u32))
                        .await
                        .unwrap();
                },
            )
            .await;
            let conn = conn.unwrap();
            taken_in(&conn, &mut bus, &lost, answer).await;
            assert_eq!(
                conn.name_status(&name).await,
                Some(NameStatus::Owner),
                "the name was let go of"
            );

            bus_conn
                .send(&name_signal("NameLost", &name))
                .await
                .unwrap();

            // The task takes this one in, and lets go of the name.
            while conn.inner.registered_names.lock().await.contains_key(&name) {
                ping(&conn, &mut bus, answer).await;
            }
        });
    }

    /// When a connection takes over the match rule of the `NameAcquired` signals of a name, the
    /// reply to its request for the name supersedes such a signal that came in before it, so the
    /// connection stays in the queue for the name, until a later one.
    #[test]
    #[timeout(15000)]
    fn a_name_acquired_before_the_reply_to_its_request_is_left_out() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Queued");
            let acquired = name_rule("NameAcquired", &name);
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.rules = vec![HeldRule {
                rule: acquired.clone(),
                times: 1,
                capacity: DEFAULT_MAX_QUEUED,
            }];
            // The bus told the connection that was handed over that it acquired the name.
            bus_conn
                .send(&name_signal("NameAcquired", &name))
                .await
                .unwrap();
            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();

            // A request that may wait in the queue for the name, which that of a build never does,
            // and that lets no other connection take the name, so the connection watches it
            // through the rule of its `NameAcquired` signals alone, which it took over.
            let (requested, _) = futures_util::future::join(
                conn.request_name_with_flags(name.clone(), RequestNameFlags::empty()),
                async {
                    let request = bus.next().await.unwrap().unwrap();
                    assert_eq!(request.header().member().unwrap(), "RequestName");
                    bus_conn
                        .reply(&request.header(), &(RequestNameReply::InQueue as u32))
                        .await
                        .unwrap();
                },
            )
            .await;
            assert_eq!(requested.unwrap(), RequestNameReply::InQueue);
            taken_in(&conn, &mut bus, &acquired, answer).await;
            assert_eq!(
                conn.name_status(&name).await,
                Some(NameStatus::Queued),
                "the name was taken for acquired"
            );

            bus_conn
                .send(&name_signal("NameAcquired", &name))
                .await
                .unwrap();

            // The task takes this one in, and the connection owns the name.
            while conn.name_status(&name).await != Some(NameStatus::Owner) {
                ping(&conn, &mut bus, answer).await;
            }
        });
    }

    /// The queues of the signals of a name that the connection took over, with room for one signal
    /// each and full, hold up no reply to the request for the name, though the bus sends another
    /// `NameAcquired` just before it. The connection owns the name once the reply comes in, and
    /// goes by the signals that come in after it.
    #[test]
    #[timeout(15000)]
    fn full_queues_of_the_signals_of_a_name_hold_up_no_request_for_it() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Regained");
            let lost = name_rule("NameLost", &name);
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.rules = [name_rule("NameAcquired", &name), lost.clone()]
                .into_iter()
                .map(|rule| HeldRule {
                    rule,
                    times: 1,
                    capacity: NonZeroUsize::MIN,
                })
                .collect();
            // The connection that was handed over acquired the name since, and lost it again.
            for member in ["NameAcquired", "NameLost"] {
                bus_conn.send(&name_signal(member, &name)).await.unwrap();
            }

            let (conn, _) = futures_util::future::join(
                Builder::handover(handover)
                    .on_runtime(&runtime)
                    .name(name.clone())
                    .allow_name_replacements(true)
                    .build(),
                async {
                    // The bus has both rules already, so the connection only requests the name.
                    let request = bus.next().await.unwrap().unwrap();
                    assert_eq!(request.header().member().unwrap(), "RequestName");
                    bus_conn
                        .send(&name_signal("NameAcquired", &name))
                        .await
                        .unwrap();
                    bus_conn
                        .reply(&request.header(), &(RequestNameReply::PrimaryOwner as u32))
                        .await
                        .unwrap();
                },
            )
            .await;
            let conn = conn.unwrap();
            taken_in(&conn, &mut bus, &lost, answer).await;
            assert_eq!(
                conn.name_status(&name).await,
                Some(NameStatus::Owner),
                "the name was let go of"
            );

            bus_conn
                .send(&name_signal("NameLost", &name))
                .await
                .unwrap();

            // The task takes this one in, and lets go of the name.
            while conn.inner.registered_names.lock().await.contains_key(&name) {
                ping(&conn, &mut bus, answer).await;
            }
        });
    }

    /// A hand-over holds a name as the signals of it that the connection read before it stopped
    /// leave it, taken in the order that they came in, though the task that watches the name may
    /// have taken none of them in by then: here, a `NameLost` signal, a `NameAcquired` one and a
    /// `NameLost` one again leave the connection in the queue of the name, which it requested
    /// without `DO_NOT_QUEUE`.
    #[test]
    #[timeout(15000)]
    fn a_hand_over_holds_a_name_as_the_signals_read_before_it_leave_it() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Requeued");
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();

            let flags = RequestNameFlags::ALLOW_REPLACEMENT;
            let (requested, _) = futures_util::future::join(
                conn.request_name_with_flags(name.clone(), flags),
                async {
                    // Those of the rules of the `NameAcquired` and `NameLost` signals of the name.
                    for _ in 0..2 {
                        answer(&mut bus, "AddMatch").await;
                    }
                    answer_request(&mut bus, RequestNameReply::PrimaryOwner).await;
                },
            )
            .await;
            assert_eq!(requested.unwrap(), RequestNameReply::PrimaryOwner);
            for member in ["NameLost", "NameAcquired", "NameLost"] {
                bus_conn.send(&name_signal(member, &name)).await.unwrap();
            }
            // The connection read them all.
            ping(&conn, &mut bus, answer).await;

            let handover = conn.take_handover().await.unwrap();

            let held = HeldName {
                name,
                flags,
                status: NameStatus::Requeued,
            };
            assert_eq!(handover.names, [held]);
        });
    }

    /// A connection that takes over a name that the one that was handed over owned owns it with no
    /// call to the bus, though its builder names it, and goes by the `NameLost` signals of the name
    /// that come in from then on.
    #[test]
    #[timeout(15000)]
    fn a_name_taken_over_is_owned_with_no_call_to_the_bus() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Kept");
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.names = vec![HeldName {
                name: name.clone(),
                flags: RequestNameFlags::default(),
                status: NameStatus::Owner,
            }];
            handover.rules = rules_of(&handover.names);

            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .name(name.clone())
                .build()
                .await
                .unwrap();

            // The first call that the bus gets is this one.
            ping(&conn, &mut bus, answer).await;
            assert_eq!(conn.name_status(&name).await, Some(NameStatus::Owner));
            bus_conn
                .send(&name_signal("NameLost", &name))
                .await
                .unwrap();
            // The task takes this one in, and lets go of the name.
            while conn.inner.registered_names.lock().await.contains_key(&name) {
                ping(&conn, &mut bus, answer).await;
            }
        });
    }

    /// A name that the connection that was handed over owned, and that it let no other connection
    /// take, is owned by the connection that takes over, which watches it through no rule, though
    /// the name was requested without `DO_NOT_QUEUE`: no signal of the bus can change its status.
    #[test]
    #[timeout(15000)]
    fn a_name_that_nothing_can_take_is_taken_over_with_no_rule() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Kept");
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.names = vec![HeldName {
                name: name.clone(),
                flags: RequestNameFlags::empty(),
                status: NameStatus::Owner,
            }];

            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();

            // The first call that the bus gets is this one.
            ping(&conn, &mut bus, answer).await;
            assert_eq!(conn.name_status(&name).await, Some(NameStatus::Owner));
        });
    }

    /// A name that the connection that was handed over owned, that it requested with
    /// `DO_NOT_QUEUE`, as a build does, and that it lost since the hand-over, stays lost: the
    /// connection that takes over goes by the `NameLost` signal that the rule that it took over
    /// held, and doesn't request the name again, though its builder names it.
    #[test]
    #[timeout(15000)]
    fn a_name_lost_since_the_hand_over_stays_lost() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Lost");
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.names = vec![HeldName {
                name: name.clone(),
                flags: RequestNameFlags::default(),
                status: NameStatus::Owner,
            }];
            handover.rules = rules_of(&handover.names);
            // Another connection replaced it.
            bus_conn
                .send(&name_signal("NameLost", &name))
                .await
                .unwrap();

            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .name(name.clone())
                .build()
                .await
                .unwrap();

            // No call but these reaches the bus.
            while conn.inner.registered_names.lock().await.contains_key(&name) {
                ping(&conn, &mut bus, answer).await;
            }
        });
    }

    /// A name that the connection that was handed over owned, that it requested without
    /// `DO_NOT_QUEUE`, and that it lost since the hand-over, is one that the connection that takes
    /// over waits in the queue of, as the bus put it back there, and that it owns again once the
    /// bus gives it back: it goes by the signals that the rules that it took over held. The build
    /// doesn't request the name, though its builder names it.
    #[test]
    #[timeout(15000)]
    fn a_name_lost_since_the_hand_over_without_do_not_queue_waits_in_its_queue() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Requeued");
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.names = vec![HeldName {
                name: name.clone(),
                flags: RequestNameFlags::ALLOW_REPLACEMENT,
                status: NameStatus::Owner,
            }];
            handover.rules = rules_of(&handover.names);
            // Another connection replaced it.
            bus_conn
                .send(&name_signal("NameLost", &name))
                .await
                .unwrap();

            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .name(name.clone())
                .build()
                .await
                .unwrap();

            // No call but these reaches the bus.
            let owner = Some(NameStatus::Owner);
            while conn.name_status(&name).await == owner {
                ping(&conn, &mut bus, answer).await;
            }
            assert_eq!(conn.name_status(&name).await, Some(NameStatus::Requeued));
            // That one let go of the name.
            bus_conn
                .send(&name_signal("NameAcquired", &name))
                .await
                .unwrap();
            while conn.name_status(&name).await != owner {
                ping(&conn, &mut bus, answer).await;
            }
        });
    }

    /// A name that the connection that was handed over waited in the queue of, and that it
    /// acquired since the hand-over, is owned by the connection that takes over, which goes by the
    /// `NameAcquired` signal that the rule that it took over held, and by the signals that come in
    /// after it: a `NameLost` one puts it back in the queue of the name, which it was requested
    /// into, and a `NameAcquired` one gives it the name again.
    #[test]
    #[timeout(15000)]
    fn a_name_acquired_since_the_hand_over_is_owned() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Queued");
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.names = vec![HeldName {
                name: name.clone(),
                flags: RequestNameFlags::ALLOW_REPLACEMENT,
                status: NameStatus::Queued,
            }];
            handover.rules = ["NameAcquired", "NameLost"]
                .into_iter()
                .map(|member| HeldRule {
                    rule: name_rule(member, &name),
                    times: 1,
                    capacity: DEFAULT_MAX_QUEUED,
                })
                .collect();
            // The connection got to the head of the queue.
            bus_conn
                .send(&name_signal("NameAcquired", &name))
                .await
                .unwrap();

            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();

            let owner = Some(NameStatus::Owner);
            while conn.name_status(&name).await != owner {
                ping(&conn, &mut bus, answer).await;
            }
            bus_conn
                .send(&name_signal("NameLost", &name))
                .await
                .unwrap();
            while conn.name_status(&name).await == owner {
                ping(&conn, &mut bus, answer).await;
            }
            assert_eq!(conn.name_status(&name).await, Some(NameStatus::Requeued));
            bus_conn
                .send(&name_signal("NameAcquired", &name))
                .await
                .unwrap();
            while conn.name_status(&name).await != owner {
                ping(&conn, &mut bus, answer).await;
            }
        });
    }

    /// A name that the connection that was handed over waited in the queue of since another
    /// connection replaced it as the owner is one that the connection that takes over waits in the
    /// queue of the same way: a request of the name goes to the bus.
    #[test]
    #[timeout(15000)]
    fn a_name_taken_over_as_put_back_in_its_queue_is_requested_from_the_bus() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Requeued");
            let flags = RequestNameFlags::ALLOW_REPLACEMENT;
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.names = vec![HeldName {
                name: name.clone(),
                flags,
                status: NameStatus::Requeued,
            }];
            handover.rules = rules_of(&handover.names);

            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();

            assert_eq!(conn.name_status(&name).await, Some(NameStatus::Requeued));
            let replacing = flags | RequestNameFlags::REPLACE_EXISTING;
            // The bus has the rules of the name already, so it gets the request alone.
            let (requested, _) = futures_util::future::join(
                conn.request_name_with_flags(name.clone(), replacing),
                answer_request(&mut bus, RequestNameReply::PrimaryOwner),
            )
            .await;
            assert_eq!(requested.unwrap(), RequestNameReply::PrimaryOwner);
            assert_eq!(conn.name_status(&name).await, Some(NameStatus::Owner));
        });
    }

    /// A request with `DO_NOT_QUEUE` of a name that the bus put the connection back in the queue of
    /// lets go of the name as its call goes out, as the bus takes the connection out of the queue
    /// unless it gives the connection the name, so a hand-over doesn't hold the name once the call
    /// went out, though the request didn't take the answer in. Here the bus refuses the request
    /// before the hand-over.
    #[test]
    #[timeout(15000)]
    fn a_hand_over_leaves_out_a_requeued_name_whose_request_was_refused() {
        under_every_runtime(|runtime| {
            request_requeued_while_handing_over(runtime, RequestNameFlags::default(), true)
        });
    }

    /// As `a_hand_over_leaves_out_a_requeued_name_whose_request_was_refused`, but the bus doesn't
    /// answer before the hand-over.
    #[test]
    #[timeout(15000)]
    fn a_hand_over_leaves_out_a_requeued_name_whose_request_may_be_refused() {
        under_every_runtime(|runtime| {
            request_requeued_while_handing_over(runtime, RequestNameFlags::default(), false)
        });
    }

    /// A request without `DO_NOT_QUEUE` of a name that the bus put the connection back in the queue
    /// of leaves the name as it is until the answer comes in, as the bus keeps the connection in
    /// the queue or gives it the name, which a `NameAcquired` signal tells of: a hand-over holds
    /// the name as it was.
    #[test]
    #[timeout(15000)]
    fn a_hand_over_holds_a_requeued_name_whose_request_may_queue() {
        let flags = RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::REPLACE_EXISTING;
        under_every_runtime(|runtime| request_requeued_while_handing_over(runtime, flags, false));
    }

    /// Has a request with `flags` of a name that the bus put the connection back in the queue of go
    /// out, which the bus refuses (`Exists`) if `refused`, and hands the connection over before the
    /// request takes the answer in. Then checks that the hand-over holds the name only where the
    /// request has no `DO_NOT_QUEUE`, that the connection that takes over requests the name, as its
    /// builder names it, only where the hand-over doesn't hold it, and that the request fails.
    async fn request_requeued_while_handing_over(
        runtime: Runtime,
        flags: RequestNameFlags,
        refused: bool,
    ) {
        let (mut bus, ours) = over_a_socket_pair(&runtime).await;
        let name = WellKnownName::from_static_str_unchecked("org.zbus.Requeued");
        let queueing = RequestNameFlags::ALLOW_REPLACEMENT;
        let mut handover = handover(HandoverSocket::UnixStream(ours), false);
        handover.names = vec![HeldName {
            name: name.clone(),
            flags: queueing,
            status: NameStatus::Requeued,
        }];
        handover.rules = rules_of(&handover.names);
        let conn = Builder::handover(handover)
            .on_runtime(&runtime)
            .build()
            .await
            .unwrap();
        // The bus has the rules of the name already, so it gets the request alone.
        let mut requesting = Box::pin(conn.request_name_with_flags(name.clone(), flags));
        let futures_util::future::Either::Right((request, _)) =
            futures_util::future::select(requesting.as_mut(), bus.next()).await
        else {
            panic!("the name was requested with no answer from the bus");
        };
        let request = request.unwrap().unwrap();
        assert_eq!(request.header().member().unwrap(), "RequestName");
        if refused {
            Connection::from(&bus)
                .reply(&request.header(), &(RequestNameReply::Exists as u32))
                .await
                .unwrap();
            // The connection read the answer before it stops reading.
            ping(&conn, &mut bus, answer).await;
        }

        let handover = conn.clone().take_handover().await.unwrap();

        if flags.contains(RequestNameFlags::DO_NOT_QUEUE) {
            assert!(handover.names.is_empty(), "{:?}", handover.names);
            let (next, _) = futures_util::future::join(
                async {
                    Builder::handover(handover)
                        .on_runtime(&runtime)
                        .name(name.clone())
                        .build()
                        .await
                        .unwrap()
                },
                answer_request(&mut bus, RequestNameReply::PrimaryOwner),
            )
            .await;
            assert_eq!(next.name_status(&name).await, Some(NameStatus::Owner));
        } else {
            let held: Vec<_> = handover
                .names
                .iter()
                .map(|held| (&held.name, held.flags, held.status))
                .collect();
            assert_eq!(held, [(&name, queueing, NameStatus::Requeued)]);
            let next = Builder::handover(handover)
                .on_runtime(&runtime)
                .name(name.clone())
                .build()
                .await
                .unwrap();
            // The first call that the bus gets is this one.
            ping(&next, &mut bus, answer).await;
            assert_eq!(next.name_status(&name).await, Some(NameStatus::Requeued));
        }
        assert!(
            requesting.await.is_err(),
            "the request of the name succeeded"
        );
    }

    /// A build that takes over a name fails where the hand-over doesn't hold the rule of a signal
    /// that the name is watched through, as no record of one does, rather than add the rule at the
    /// bus and wait for an answer that no reader takes in yet.
    #[test]
    #[timeout(15000)]
    fn a_name_taken_over_without_its_rule_fails_the_build() {
        under_every_runtime(|runtime| async move {
            let (_bus, ours) = over_a_socket_pair(&runtime).await;
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.names = vec![HeldName {
                name: WellKnownName::from_static_str_unchecked("org.zbus.Unwatched"),
                flags: RequestNameFlags::default(),
                status: NameStatus::Owner,
            }];

            let built = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await;

            let Err(Error::InputOutput(e)) = &built else {
                panic!("a name was taken over without its rule: {built:?}");
            };
            assert_eq!(e.kind(), ErrorKind::InvalidData, "{e}");
        });
    }

    /// A hand-over waits for no request for a name that waits for the bus to answer, which its
    /// program may not poll before the hand-over is over, as one that awaits the hand-over in the
    /// same task doesn't. The hand-over doesn't hold the name, and the request fails once it is
    /// polled again, as the stop failed its call to the bus.
    #[test]
    #[timeout(15000)]
    fn a_hand_over_waits_for_no_request_for_a_name_that_is_not_polled() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let mut requesting = Box::pin(conn.request_name("org.zbus.Requested"));
            // The bus takes the call that adds the rule of the first signal of the name, and never
            // answers it.
            let futures_util::future::Either::Right((added, _)) =
                futures_util::future::select(requesting.as_mut(), bus.next()).await
            else {
                panic!("the name was requested with no answer from the bus");
            };
            let added = added.unwrap().unwrap();
            assert_eq!(added.header().member().unwrap(), "AddMatch");

            let handover = conn.clone().take_handover().await.unwrap();

            assert!(handover.names.is_empty(), "{:?}", handover.names);
            assert!(
                requesting.await.is_err(),
                "a name was requested as the connection was handed over"
            );
        });
    }

    /// A task that starts to watch a name while the hand-over waits for the lock of the names, as
    /// one of a request that the bus answered before the connection stopped reading does once the
    /// request goes on, is waited for too: the hand-over holds the name as the task leaves it, here
    /// lost, through a `NameLost` signal that the connection read before it stopped.
    #[test]
    #[timeout(15000)]
    fn a_hand_over_waits_for_a_name_watch_that_starts_late() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Late");
            // The flags of a build, which watches the name through the rule of its `NameLost`
            // signals alone.
            let flags = RequestNameFlags::default();
            let (signals, _) = futures_util::future::join(
                NameSignals::new(&conn, &name, flags, |rule| conn.add_match(rule, None)),
                answer(&mut bus, "AddMatch"),
            )
            .await;
            let signals = signals.unwrap();
            bus_conn
                .send(&name_signal("NameLost", &name))
                .await
                .unwrap();
            // The connection read the signal before the reply.
            ping(&conn, &mut bus, answer).await;
            conn.stop_reading();
            conn.stopped().await;
            let mut taking = Box::pin(conn.names_to_hand_over());
            {
                let mut names = conn.inner.registered_names.lock().await;
                assert!(
                    futures_lite::future::poll_once(taking.as_mut())
                        .await
                        .is_none(),
                    "the names were taken under the lock of another"
                );

                let status = NameStatus::Owner;
                let from = Sequence::default();
                let watch = conn.watch_name(&name, flags, status, signals, from);
                names.insert(
                    name.clone(),
                    RegisteredName::new(flags, status, from, watch),
                );
            }

            let held = taking.await;
            assert!(held.is_empty(), "{held:?}");
        });
    }

    /// A release of a name made once the connection stopped reading for a hand-over fails before it
    /// lets go of the name or sends its call, and leaves the name to the hand-over, as the bus has
    /// it still.
    #[test]
    #[timeout(15000)]
    fn a_release_once_reading_stopped_leaves_the_name_to_the_hand_over() {
        under_every_runtime(|runtime| async move {
            let (_bus, ours) = over_a_socket_pair(&runtime).await;
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Kept");
            conn.inner.registered_names.lock().await.insert(
                name.clone(),
                RegisteredName::new(
                    RequestNameFlags::default(),
                    NameStatus::Owner,
                    Sequence::default(),
                    None,
                ),
            );
            conn.stop_reading();
            conn.stopped().await;

            assert!(
                conn.release_name(&name).await.is_err(),
                "the name was released once the connection stopped reading"
            );

            let held = conn.names_to_hand_over().await;
            assert_eq!(
                held.iter()
                    .map(|held| (&held.name, held.status))
                    .collect::<Vec<_>>(),
                [(&name, NameStatus::Owner)],
            );
        });
    }

    /// A release of a name that is under way as the connection is handed over either sends its
    /// call to the bus and lets go of the name, or sends nothing and leaves the name to the
    /// hand-over, never both: the connection that takes over would otherwise hold on to a name
    /// that the bus releases, which nothing tells it of where it doesn't let another connection
    /// take the name. Here the hand-over goes as far as it can before the release goes on. Which
    /// of them gets the socket first is up to its lock: the hand-over with zruntime's, which a
    /// newcomer can take ahead of a task that waits, and the release with Tokio's, which is fair.
    #[test]
    #[timeout(15000)]
    fn a_hand_over_holds_a_name_or_its_release_never_both() {
        under_every_runtime(|runtime| release_while_handing_over(runtime, false));
    }

    /// As `a_hand_over_holds_a_name_or_its_release_never_both`, but the release goes as far as it
    /// can before the hand-over starts: it has the socket, and waits for the names, so it lets go
    /// of the name, under the lock of the socket, before the hand-over takes the names.
    #[test]
    #[timeout(15000)]
    fn a_release_that_has_the_socket_lets_go_of_the_name_before_a_hand_over() {
        under_every_runtime(|runtime| release_while_handing_over(runtime, true));
    }

    /// Has a release of a name and a hand-over of the connection go on together, and checks that
    /// exactly one of these holds: the hand-over holds the name, or the call of the release reached
    /// the bus or is among what the hand-over carries over to write. The release makes its call
    /// while the connection still reads, and waits for the socket, which the test holds as the
    /// connection stops reading. Then the test holds the names, while the hand-over and then the
    /// release go as far as they can, or the release alone, if `release_first`, for the hand-over
    /// to start once the test let go of the names.
    async fn release_while_handing_over(runtime: Runtime, release_first: bool) {
        let (mut bus, ours) = UnixStream::pair().unwrap();
        let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
            .on_runtime(&runtime)
            .build()
            .await
            .unwrap();
        let name = WellKnownName::from_static_str_unchecked("org.zbus.Released");
        conn.inner.registered_names.lock().await.insert(
            name.clone(),
            RegisteredName::new(
                RequestNameFlags::REPLACE_EXISTING | RequestNameFlags::DO_NOT_QUEUE,
                NameStatus::Owner,
                Sequence::default(),
                None,
            ),
        );
        let mut releasing = Box::pin(conn.release_name(&name));
        let mut handing_over = Box::pin(conn.clone().take_handover());
        {
            let _names = {
                let _writing = conn.inner.socket_write.lock().await;
                assert!(
                    futures_lite::future::poll_once(releasing.as_mut())
                        .await
                        .is_none(),
                    "the release went by the socket, which the test holds"
                );
                conn.stop_reading();
                conn.stopped().await;

                conn.inner.registered_names.lock().await
            };
            if !release_first {
                assert!(
                    futures_lite::future::poll_once(handing_over.as_mut())
                        .await
                        .is_none(),
                    "the hand-over was over before the test let go of the names"
                );
            }
            assert!(
                futures_lite::future::poll_once(releasing.as_mut())
                    .await
                    .is_none(),
                "the release was over before the test let go of the names"
            );
        }
        let (handover, _) = futures_util::future::join(handing_over, releasing).await;
        let handover = handover.unwrap();

        let held = handover.names.iter().any(|held| held.name == name);
        let mut written = [0; 1024];
        bus.set_nonblocking(true).unwrap();
        let len = match bus.read(&mut written) {
            Ok(len) => len,
            Err(e) if e.kind() == ErrorKind::WouldBlock => 0,
            Err(e) => panic!("failed to read what the connection wrote: {e}"),
        };
        let sent = written[..len]
            .windows(b"ReleaseName".len())
            .any(|member| member == b"ReleaseName");
        let kept = handover.unwritten.kept.iter().any(|msg| {
            msg.header()
                .member()
                .is_some_and(|m| m.as_str() == "ReleaseName")
        });
        assert_ne!(
            held,
            sent || kept,
            "held: {held}, sent: {sent}, kept: {kept}"
        );
    }

    /// A build that takes over every name of its builder needs no reply from the bus, so the
    /// stream that it builds along with the connection doesn't hold it up, however much comes in
    /// for the stream first, more than its queue has room for: here, the messages that the
    /// hand-over holds, and those that wait in the socket. The stream yields all of them, in order.
    #[test]
    #[timeout(15000)]
    fn a_build_that_takes_over_its_names_waits_for_no_room_in_its_stream() {
        under_every_runtime(|runtime| async move {
            // More than the queue of the stream has room for.
            const BACKLOG: u32 = 4 * DEFAULT_MAX_QUEUED.get() as u32 + 8;
            // Few enough for the socket of the bus to stay writable: the kernel reports one whose
            // peer left a quarter of its send buffer unread, some 65 small messages, as not
            // writable, and a runtime that waits for that before it writes would wait for good.
            const WAITING: u32 = 16;
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Backlog");
            let mut handover = handover(HandoverSocket::UnixStream(ours), false);
            handover.names = vec![HeldName {
                name: name.clone(),
                flags: RequestNameFlags::default(),
                status: NameStatus::Owner,
            }];
            handover.rules = rules_of(&handover.names);
            let held: Vec<_> = (0..BACKLOG - WAITING).map(signal).collect();
            handover.queued = nobody_had(&held);
            for n in BACKLOG - WAITING..BACKLOG {
                bus_conn.send(&signal(n)).await.unwrap();
            }

            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .name(name.clone())
                .build_message_stream()
                .await
                .unwrap();

            let yielded: Vec<_> = stream
                .by_ref()
                .take(BACKLOG as usize)
                .map(|msg| msg.unwrap().body().deserialize::<u32>().unwrap())
                .collect()
                .await;
            assert_eq!(yielded, (0..BACKLOG).collect::<Vec<_>>());
            let conn = Connection::from(&stream);
            assert!(conn.inner.registered_names.lock().await.contains_key(&name));
            // The first call that the bus gets is this one.
            ping(&conn, &mut bus, answer).await;
        });
    }

    /// The wait of a hand-over for the tasks that watch the names of the connection ends once the
    /// last of them ends, and at once where there are none.
    #[test]
    fn the_wait_for_the_name_watches_ends_with_the_last_of_them() {
        futures_lite::future::block_on(async {
            let watches = Arc::new(NameWatches::default());
            watches.ended().await;

            let mut ended = pin!(watches.ended());
            {
                let _first = watches.start();
                {
                    let _second = watches.start();
                    let waited = futures_lite::future::poll_once(ended.as_mut()).await;
                    assert!(waited.is_none(), "ended with two tasks");
                }
                let waited = futures_lite::future::poll_once(ended.as_mut()).await;
                assert!(waited.is_none(), "ended with one task");
            }
            let waited = futures_lite::future::poll_once(ended.as_mut()).await;
            assert!(waited.is_some(), "didn't end with the last task");
        });
    }

    /// The hand-over carries the match rules of the signals of a name over while the connection
    /// watches them, as it stops reading: that of the `NameAcquired` signals while it waits in the
    /// queue for the name, or may be put back there, and that of the `NameLost` signals while it
    /// lets another connection take the name from it. A request adds the rule of the `NameAcquired`
    /// signals unless it asks not to queue, and that of the `NameLost` ones where it lets another
    /// connection take the name, and the connection removes those of them that it doesn't watch
    /// the name through, such as those of a name that it didn't get, or let go of, or that nothing
    /// can take from it, so the hand-over has none of them to remove.
    #[test]
    #[timeout(15000)]
    fn the_rules_of_a_name_go_on_while_the_connection_watches_it() {
        under_every_runtime(|runtime| async move {
            let replaceable = RequestNameFlags::default();
            let unreplaceable = RequestNameFlags::REPLACE_EXISTING | RequestNameFlags::DO_NOT_QUEUE;
            let queueing = RequestNameFlags::ALLOW_REPLACEMENT;
            let queued = RequestNameReply::InQueue as u32;
            let owned = RequestNameReply::PrimaryOwner as u32;
            let taken = RequestNameReply::Exists as u32;
            let both = &["NameAcquired", "NameLost"][..];
            for (flags, reply, released, carried) in [
                (replaceable, taken, false, &[][..]),
                (replaceable, owned, false, &["NameLost"][..]),
                (replaceable, owned, true, &[][..]),
                (unreplaceable, owned, false, &[][..]),
                (queueing, owned, false, both),
                (queueing, queued, false, both),
                (queueing, queued, true, &[][..]),
                (RequestNameFlags::empty(), owned, false, &[][..]),
                (
                    RequestNameFlags::empty(),
                    queued,
                    false,
                    &["NameAcquired"][..],
                ),
            ] {
                let case = format!("{flags:?}, reply {reply}, released: {released}");
                let (mut bus, ours) = over_a_socket_pair(&runtime).await;
                let bus_conn = Connection::from(&bus);
                let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                    .on_runtime(&runtime)
                    .build()
                    .await
                    .unwrap();
                let name = WellKnownName::from_static_str_unchecked("org.zbus.Watched");
                let members = ["NameAcquired", "NameLost"];
                let rules = members.map(|member| name_rule(member, &name));
                let added = [
                    !flags.contains(RequestNameFlags::DO_NOT_QUEUE),
                    flags.contains(RequestNameFlags::ALLOW_REPLACEMENT),
                ];
                let added: Vec<_> = rules.iter().zip(added).filter(|(_, a)| *a).collect();
                let (requested, _) = futures_util::future::join(
                    conn.request_name_with_flags(name.clone(), flags),
                    async {
                        for (rule, _) in &added {
                            let added = answer(&mut bus, "AddMatch").await;
                            assert_eq!(
                                added.body().deserialize::<String>().unwrap(),
                                rule.to_string()
                            );
                        }
                        let request = bus.next().await.unwrap().unwrap();
                        assert_eq!(request.header().member().unwrap(), "RequestName");
                        bus_conn.reply(&request.header(), &reply).await.unwrap();
                    },
                )
                .await;
                match requested {
                    Err(Error::NameTaken) => assert_eq!(reply, taken, "{case}"),
                    requested => assert_eq!(requested.unwrap() as u32, reply, "{case}"),
                }
                if released {
                    let (released, _) =
                        futures_util::future::join(conn.release_name(name.clone()), async {
                            let release = bus.next().await.unwrap().unwrap();
                            assert_eq!(release.header().member().unwrap(), "ReleaseName");
                            bus_conn
                                .reply(&release.header(), &(ReleaseNameReply::Released as u32))
                                .await
                                .unwrap();
                        })
                        .await;
                    assert!(released.unwrap(), "{case}");
                }
                let (mut kept_on, mut let_go) = (Vec::new(), Vec::new());
                for (member, rule) in members.iter().zip(&rules) {
                    if carried.contains(member) {
                        kept_on.push(rule.to_string());
                    } else if added.iter().any(|(added, _)| *added == rule) {
                        let_go.push(rule.to_string());
                    }
                }
                // The connection removes the others as the task that watched the name goes, which
                // may be later, or as the name turns out to be one that it doesn't watch.
                let mut removed = Vec::new();
                while removed.len() < let_go.len() {
                    let removal = bus.next().await.unwrap().unwrap();
                    assert_eq!(removal.header().member().unwrap(), "RemoveMatch", "{case}");
                    bus_conn.reply(&removal.header(), &()).await.unwrap();
                    removed.push(removal.body().deserialize::<String>().unwrap());
                }
                removed.sort();
                assert_eq!(removed, let_go, "{case}");
                for rule in &rules {
                    if !carried.contains(&rule.member().unwrap().as_str()) {
                        while conn.inner.subscriptions.lock().await.contains_key(rule) {
                            ping(&conn, &mut bus, answer).await;
                        }
                    }
                }

                let handover = conn.take_handover().await.unwrap();

                let kept = &handover.unwritten.kept;
                assert!(kept.is_empty(), "{case}: {} rules removed", kept.len());
                let mut held: Vec<String> = handover
                    .rules
                    .iter()
                    .map(|held| {
                        assert_eq!(held.times, 1, "{case}");
                        held.rule.to_string()
                    })
                    .collect();
                held.sort();
                assert_eq!(held, kept_on, "{case}");
                // So does the name, as the connection has it.
                let has = (!released && reply != taken).then(|| HeldName {
                    name: name.clone(),
                    flags,
                    status: if reply == owned {
                        NameStatus::Owner
                    } else {
                        NameStatus::Queued
                    },
                });
                assert_eq!(handover.names, Vec::from_iter(has), "{case}");
            }
        });
    }

    /// A stream for the match rule of the `NameLost` signals of a name, made apart from the request
    /// for the name, has the hand-over carry the rule over, though the connection didn't get the
    /// name.
    #[test]
    #[timeout(15000)]
    fn a_stream_for_a_rule_of_a_name_has_it_carried_over_without_the_name() {
        under_every_runtime(|runtime| async move {
            let (mut bus, ours) = over_a_socket_pair(&runtime).await;
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Taken");
            let lost = name_rule("NameLost", &name);
            let (stream, _) = futures_util::future::join(
                MessageStream::for_match_rule(lost.clone(), &conn, None),
                answer(&mut bus, "AddMatch"),
            )
            .await;
            let _stream = stream.unwrap();
            // The bus has the rule of the `NameLost` signals already, and the request asks not to
            // queue, so it adds no rule.
            let (requested, _) = futures_util::future::join(
                conn.request_name(name.clone()),
                answer_request(&mut bus, RequestNameReply::Exists),
            )
            .await;
            assert!(matches!(requested, Err(Error::NameTaken)));

            let handover = conn.take_handover().await.unwrap();

            let [held] = &handover.rules[..] else {
                panic!("{} rules carried over", handover.rules.len());
            };
            assert_eq!(held.rule, lost);
            assert_eq!(held.times, 1);
            assert!(handover.unwritten.kept.is_empty(), "a rule was removed");
        });
    }

    /// An interface served on a connection to a bus that took over gets the method calls to the
    /// unique name of the hand-over.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_bus_connection_that_took_over_serves_calls_to_its_unique_name() {
        under_every_runtime(|runtime| async move {
            let (bus, ours) = over_a_socket_pair(&runtime).await;
            let bus = Connection::from(&bus);

            let _conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), false))
                .on_runtime(&runtime)
                .serve_at(PATH, Echo)
                .build()
                .await
                .unwrap();

            let reply = bus
                .call_method(Some(UNIQUE_NAME), PATH, Some(INTERFACE), "Echo", &"hello")
                .await
                .unwrap();
            assert_eq!(reply.body().deserialize::<String>().unwrap(), "hello");
        });
    }

    /// A method call that a connection left unread, queued on its stream or in what it read after
    /// that, goes to the interface served on the connection that takes over, which replies to it.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_method_call_left_unread_is_served_once_taken_over() {
        under_every_runtime(|runtime| async move {
            for queued in [true, false] {
                let (mut peer_stream, ours) = over_a_socket_pair(&runtime).await;
                let call = Message::method_call(PATH, "Echo")
                    .interface(INTERFACE)
                    .build(&"left unread")
                    .unwrap();
                let mut handover = handover(HandoverSocket::UnixStream(ours), true);
                if queued {
                    handover.queued = nobody_had(std::slice::from_ref(&call));
                } else {
                    handover.tail = call.data().to_vec();
                }

                let _conn = Builder::handover(handover)
                    .on_runtime(&runtime)
                    .serve_at(PATH, Echo)
                    .build()
                    .await
                    .unwrap();

                let reply = peer_stream.next().await.unwrap().unwrap();
                assert_eq!(reply.message_type(), Type::MethodReturn, "queued: {queued}");
                assert_eq!(
                    reply.header().reply_serial(),
                    Some(call.primary_header().serial_num()),
                );
                assert_eq!(reply.body().deserialize::<&str>().unwrap(), "left unread");
            }
        });
    }

    /// A connection that takes over hands each message of the hand-over, whether it comes as it
    /// is or through its record, to those that are yet to get it, and to no other: its stream
    /// yields those that no stream had, and its object server answers the method calls that no
    /// object server had, each once.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_message_taken_over_goes_to_those_that_are_yet_to_get_it() {
        under_every_runtime(|runtime| async move {
            for record in [false, true] {
                let (mut peer_stream, ours) = over_a_socket_pair(&runtime).await;
                let peer = Connection::from(&peer_stream);
                let mut handover = handover(HandoverSocket::UnixStream(ours), true);
                handover.queued = vec![
                    (echo("an object server had"), Had::SERVER),
                    (signal(1), Had::STREAM),
                    (echo("a stream had"), Had::STREAM),
                    (echo("both had"), Had::STREAM | Had::SERVER),
                    (echo("nobody had"), Had::NONE),
                ];
                let handover = if record {
                    through_a_record(handover, 5)
                } else {
                    handover
                };

                let mut stream = Builder::handover(handover)
                    .on_runtime(&runtime)
                    .serve_at(PATH, Echo)
                    .build_message_stream()
                    .await
                    .unwrap();

                // What the peer sends next comes right after what the stream yields of them.
                peer.send(&signal(2)).await.unwrap();
                let mut yielded = Vec::new();
                for _ in 0..3 {
                    let msg = stream.next().await.unwrap().unwrap();
                    yielded.push(match msg.message_type() {
                        Type::MethodCall => msg.body().deserialize::<String>().unwrap(),
                        _ => msg.body().deserialize::<u32>().unwrap().to_string(),
                    });
                }
                assert_eq!(
                    yielded,
                    ["an object server had", "nobody had", "2"],
                    "record: {record}"
                );
                // A call that the peer makes next is answered along with those of them that the
                // object server answers, each in a task of its own.
                peer.send(&echo("after")).await.unwrap();
                assert_eq!(
                    replies(&mut peer_stream, 3).await,
                    ["a stream had", "after", "nobody had"],
                    "record: {record}"
                );
            }
        });
    }

    /// A method call that the object server of a connection answered, and that the stream that the
    /// connection is handed over through didn't yield, is handed over as one that an object server
    /// had: the stream of the connection that takes over yields it, and its object server doesn't
    /// answer it again.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_call_that_was_answered_is_not_answered_again() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = serving(&runtime, Asker).await;
            let mut peer_stream = MessageStream::from(&peer);
            let reply = peer
                .call_method(None::<()>, PATH, Some(INTERFACE), "Echo", &"once")
                .await
                .unwrap();
            assert_eq!(reply.body().deserialize::<&str>().unwrap(), "once");
            // The stream of the peer gets that reply too, once its call has it.
            assert_eq!(replies(&mut peer_stream, 1).await, ["once"]);

            let handover = stream.take_handover().await.unwrap();

            assert_eq!(who_had(&handover), [(Type::MethodCall, Had::SERVER)]);
            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .serve_at(PATH, Asker)
                .build_message_stream()
                .await
                .unwrap();
            let call = stream.next().await.unwrap().unwrap();
            assert_eq!(call.body().deserialize::<&str>().unwrap(), "once");
            // The answer to the next call is the next message that the peer gets.
            peer.send(&echo("after")).await.unwrap();
            let reply = peer_stream.next().await.unwrap().unwrap();
            assert_eq!(reply.body().deserialize::<&str>().unwrap(), "after");
        });
    }

    /// As a connection is handed over, its object server takes no more method calls, and the
    /// connection reads on until those that it has under way are answered, whether each has a task
    /// of its own or not: the reply to a call that the method of one of them made comes in, so the
    /// call is answered as at any other time. A call that comes in meanwhile is left for the
    /// object server of the connection that takes over, which answers it, and none of those that
    /// were answered.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn calls_under_way_are_answered_and_those_after_them_are_handed_over() {
        under_every_runtime(|runtime| async move {
            for inline in [false, true] {
                let (stream, peer) = match inline {
                    false => serving(&runtime, Asker).await,
                    true => serving(&runtime, InlineAsker).await,
                };
                let mut peer_stream = MessageStream::from(&peer);

                let asking = peer.call_method(None::<()>, PATH, Some(INTERFACE), "Ask", &());
                let handing_over = async {
                    // The method of the call asks the peer, so the call is under way.
                    let question = peer_stream.next().await.unwrap().unwrap();
                    assert_eq!(question.header().member().unwrap().as_str(), "Tell");
                    let mut handing_over = pin!(stream.take_handover());
                    let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
                    assert!(
                        handed_over.is_none(),
                        "handed over with a call under way: {handed_over:?}"
                    );
                    peer.send(&echo("left")).await.unwrap();
                    peer.reply(&question.header(), &"told").await.unwrap();

                    handing_over.await.unwrap()
                };
                let (answer, handover) = futures_util::future::join(asking, handing_over).await;

                let answer = answer.unwrap();
                assert_eq!(answer.body().deserialize::<&str>().unwrap(), "told");
                // The stream yielded none of the two calls, nor what the peer told.
                assert_eq!(
                    who_had(&handover),
                    [
                        (Type::MethodCall, Had::SERVER),
                        (Type::MethodCall, Had::NONE),
                        (Type::MethodReturn, Had::NONE),
                    ],
                    "inline: {inline}"
                );
                let answer = peer_stream.next().await.unwrap().unwrap();
                assert_eq!(answer.body().deserialize::<&str>().unwrap(), "told");
                let mut stream = Builder::handover(handover)
                    .on_runtime(&runtime)
                    .serve_at(PATH, Asker)
                    .build_message_stream()
                    .await
                    .unwrap();
                peer.send(&echo("after")).await.unwrap();
                assert_eq!(replies(&mut peer_stream, 2).await, ["after", "left"]);
                let mut yielded = Vec::new();
                for _ in 0..4 {
                    yielded.push(stream.next().await.unwrap().unwrap().message_type());
                }
                assert_eq!(
                    yielded,
                    [
                        Type::MethodCall,
                        Type::MethodCall,
                        Type::MethodReturn,
                        Type::MethodCall,
                    ]
                );
            }
        });
    }

    /// A method call that the stream of a connection yielded, and that its object server is yet to
    /// take as the connection is handed over, as it is in the method of the call before it, is
    /// handed over as one that the stream had: the object server of the connection that takes over
    /// answers it, and its stream doesn't yield it again.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_call_that_the_stream_yielded_is_handed_over_for_the_object_server() {
        under_every_runtime(|runtime| async move {
            let (mut stream, peer) = serving(&runtime, InlineAsker).await;
            let mut peer_stream = MessageStream::from(&peer);

            let asking = peer.call_method(None::<()>, PATH, Some(INTERFACE), "Ask", &());
            let handing_over = async {
                let question = peer_stream.next().await.unwrap().unwrap();
                // The object server runs the method of the first call itself, so the second one
                // waits for it, while the stream yields both.
                peer.send(&echo("queued")).await.unwrap();
                for member in ["Ask", "Echo"] {
                    let call = stream.next().await.unwrap().unwrap();
                    assert_eq!(call.header().member().unwrap().as_str(), member);
                }
                let mut handing_over = pin!(stream.take_handover());
                let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
                assert!(
                    handed_over.is_none(),
                    "handed over with a call under way: {handed_over:?}"
                );
                peer.reply(&question.header(), &"told").await.unwrap();

                handing_over.await.unwrap()
            };
            let (answer, handover) = futures_util::future::join(asking, handing_over).await;

            answer.unwrap();
            assert_eq!(
                who_had(&handover),
                [
                    (Type::MethodCall, Had::STREAM),
                    (Type::MethodReturn, Had::NONE),
                ]
            );
            let answer = peer_stream.next().await.unwrap().unwrap();
            assert_eq!(answer.body().deserialize::<&str>().unwrap(), "told");
            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .serve_at(PATH, Asker)
                .build_message_stream()
                .await
                .unwrap();
            let reply = peer_stream.next().await.unwrap().unwrap();
            assert_eq!(reply.body().deserialize::<&str>().unwrap(), "queued");
            let told = stream.next().await.unwrap().unwrap();
            assert_eq!(told.message_type(), Type::MethodReturn);
            // What the peer sends next is what the stream yields next.
            peer.send(&signal(1)).await.unwrap();
            let next = stream.next().await.unwrap().unwrap();
            assert_eq!(next.message_type(), Type::Signal);
        });
    }

    /// A connection is handed over through no stream too, as one whose object server takes its
    /// method calls, and which was built without a stream: the object server takes no more calls,
    /// the call that it has under way is answered, and the one that it didn't take is handed
    /// over, as one that nobody had, for the object server of the connection that takes over to
    /// answer it.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_connection_is_handed_over_through_no_stream() {
        under_every_runtime(|runtime| async move {
            let guid = Guid::generate();
            let (ours, theirs) = Channel::pair();
            let (conn, peer) = futures_util::try_join!(
                Builder::authenticated_socket(ours, guid.clone())
                    .on_runtime(&runtime)
                    .p2p()
                    .serve_at(PATH, InlineAsker)
                    .build(),
                Builder::authenticated_socket(theirs, guid)
                    .on_runtime(&runtime)
                    .p2p()
                    .build(),
            )
            .unwrap();
            let mut peer_stream = MessageStream::from(&peer);

            let asking = peer.call_method(None::<()>, PATH, Some(INTERFACE), "Ask", &());
            let handing_over = async {
                let question = peer_stream.next().await.unwrap().unwrap();
                // The object server runs the method of the first call itself, so the second one
                // waits for it.
                peer.send(&echo("left")).await.unwrap();
                let mut handing_over = pin!(conn.clone().take_handover());
                let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
                assert!(
                    handed_over.is_none(),
                    "handed over with a call under way: {handed_over:?}"
                );
                peer.reply(&question.header(), &"told").await.unwrap();

                handing_over.await.unwrap()
            };
            let (answer, handover) = futures_util::future::join(asking, handing_over).await;

            answer.unwrap();
            assert!(
                conn.is_closed(),
                "the connection is open after its hand-over"
            );
            assert_eq!(who_had(&handover), [(Type::MethodCall, Had::NONE)]);
            let answer = peer_stream.next().await.unwrap().unwrap();
            assert_eq!(answer.body().deserialize::<&str>().unwrap(), "told");
            let _conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .serve_at(PATH, Asker)
                .build()
                .await
                .unwrap();
            peer.send(&echo("after")).await.unwrap();
            assert_eq!(replies(&mut peer_stream, 2).await, ["after", "left"]);
        });
    }

    /// What a task of the service does once the listener of a response resolved is no part of the
    /// call: a hand-over of the connection doesn't wait for it, and what it sends once the
    /// connection is handed over fails.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn work_that_waits_for_the_listener_of_a_response_is_not_waited_for() {
        under_every_runtime(|runtime| async move {
            let announcement = Arc::new(Announcement::default());
            let (stream, peer) = serving(&runtime, Announcer(announcement.clone())).await;
            let mut peer_stream = MessageStream::from(&peer);

            let reply = peer
                .call_method(None::<()>, PATH, Some(INTERFACE), "Announce", &())
                .await
                .unwrap();
            assert_eq!(reply.body().deserialize::<&str>().unwrap(), "announcing");
            // The task of the method is past the listener, and yet to send the signal.
            announcement.answered.passed().await;
            let handover = stream.take_handover().await.unwrap();
            announcement.released.open();
            announcement.tried.passed().await;

            let sent = announcement.sent.lock().unwrap().take().unwrap();
            assert!(
                sent.is_err(),
                "the signal went out of a connection handed over"
            );
            // The peer gets the reply, and no signal before what the connection that takes over
            // sends it.
            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            conn.send(&signal(1)).await.unwrap();
            let reply = peer_stream.next().await.unwrap().unwrap();
            assert_eq!(reply.message_type(), Type::MethodReturn, "{reply:?}");
            let next = peer_stream.next().await.unwrap().unwrap();
            assert_eq!(members(&[next]), ["Test"]);
        });
    }

    /// The work that follows a response is part of its call: a hand-over of the connection waits
    /// for it, as for the method, with the calls that come in meanwhile left, and what the work
    /// sends goes out ahead of the hand-over.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn work_that_follows_a_response_is_waited_for() {
        under_every_runtime(|runtime| async move {
            let announcement = Arc::new(Announcement::default());
            let (stream, peer) = serving(&runtime, Announcer(announcement.clone())).await;
            let mut peer_stream = MessageStream::from(&peer);

            let reply = peer
                .call_method(None::<()>, PATH, Some(INTERFACE), "AnnounceAfter", &())
                .await
                .unwrap();
            assert_eq!(reply.body().deserialize::<&str>().unwrap(), "announcing");
            // The work is under way, and yet to send the signal.
            announcement.answered.passed().await;
            let mut handing_over = pin!(stream.take_handover());
            let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
            assert!(
                handed_over.is_none(),
                "handed over with work under way: {handed_over:?}"
            );
            peer.send(&echo("left")).await.unwrap();
            announcement.released.open();
            let handover = handing_over.await.unwrap();

            let sent = announcement.sent.lock().unwrap().take().unwrap();
            sent.unwrap();
            // The stream yielded neither call, and the object server left the second one.
            assert_eq!(
                who_had(&handover),
                [
                    (Type::MethodCall, Had::SERVER),
                    (Type::MethodCall, Had::NONE)
                ]
            );
            // The peer gets the reply, and then the signal.
            let reply = peer_stream.next().await.unwrap().unwrap();
            assert_eq!(reply.message_type(), Type::MethodReturn, "{reply:?}");
            let signal = peer_stream.next().await.unwrap().unwrap();
            assert_eq!(members(&[signal]), ["Announced"]);
        });
    }

    /// The work that follows a response is part of its call from when the method made the
    /// response, before the task that does the work ever ran: a hand-over that started while the
    /// method was running, or once the call was answered, waits for it, and doesn't stop the
    /// connection meanwhile.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn work_that_is_yet_to_start_is_waited_for() {
        futures_lite::future::block_on(async {
            for early in [false, true] {
                let gated = GatedRuntime::holding("response follow-up");
                let runtime = Runtime::from_external(gated.clone());
                let announcement = Arc::new(Announcement::default());
                let (stream, peer) = serving(&runtime, Announcer(announcement.clone())).await;
                let conn = Connection::from(&stream);
                let member = match early {
                    false => "AnnounceAfter",
                    true => "AnnounceOnceLetGo",
                };
                let mut calling =
                    pin!(peer.call_method(None::<()>, PATH, Some(INTERFACE), member, &()));
                if !early {
                    calling.as_mut().await.unwrap();
                }

                let mut handing_over = pin!(stream.take_handover());
                if early {
                    // The method of the call waits to be let go, so the call is under way.
                    let entered = pin!(announcement.entered.passed());
                    futures_util::future::select(calling.as_mut(), entered).await;
                    let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
                    assert!(
                        handed_over.is_none(),
                        "handed over with a call under way: {handed_over:?}"
                    );
                    announcement.let_go.open();
                    calling.await.unwrap();
                }
                // The call is answered, and the task of the work that follows it is yet to run.
                for _ in 0..50 {
                    let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
                    assert!(
                        handed_over.is_none(),
                        "handed over with work yet to start, early: {early}: {handed_over:?}"
                    );
                    assert!(
                        !conn.inner.socket_status.stop.asked(),
                        "the connection was stopped with work yet to start, early: {early}"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                gated.open();
                announcement.released.open();
                let _handover = handing_over.await.unwrap();

                let sent = announcement.sent.lock().unwrap().take().unwrap();
                sent.unwrap();
            }
        });
    }

    /// Both ends of a channel are handed over, the one that serves an interface first, and taken
    /// over, with all that was on its way between them: a call that the object server didn't
    /// take, calls that the channel held, calls that a send kept, and a reply that the stream of
    /// the other end didn't yield. Each call is answered once, and the stream of the connection
    /// that takes over yields the replies in the order of their calls.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn both_ends_of_a_channel_are_handed_over_with_what_is_on_its_way() {
        under_every_runtime(|runtime| async move {
            let guid = Guid::generate();
            let (ours, theirs) = Channel::pair();
            let (service, mut stream) = futures_util::try_join!(
                Builder::authenticated_socket(ours, guid.clone())
                    .on_runtime(&runtime)
                    .p2p()
                    .serve_at(PATH, InlineAsker)
                    .build(),
                Builder::authenticated_socket(theirs, guid)
                    .on_runtime(&runtime)
                    .p2p()
                    .build_message_stream(),
            )
            .unwrap();
            let caller = Connection::from(&stream);

            // The object server runs the method of the first call itself, which waits to be told,
            // so it leaves the second one.
            caller
                .send(
                    &Message::method_call(PATH, "Ask")
                        .interface(INTERFACE)
                        .build(&())
                        .unwrap(),
                )
                .await
                .unwrap();
            let question = stream.next().await.unwrap().unwrap();
            assert_eq!(question.header().member().unwrap(), "Tell");
            caller.send(&echo("left")).await.unwrap();
            let service_handover = {
                let mut handing_over = pin!(service.take_handover());
                let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
                assert!(
                    handed_over.is_none(),
                    "handed over with a call under way: {handed_over:?}"
                );
                caller.reply(&question.header(), &"told").await.unwrap();

                handing_over.await.unwrap()
            };
            assert_eq!(who_had(&service_handover), [(Type::MethodCall, Had::NONE)]);
            // Nobody reads the channel now: it holds the calls that it has room for, and the sends
            // keep the others, as the hand-over of the caller is prepared.
            assert!(caller.prepare_hand_over());
            let texts: Vec<_> = (0..40).map(|n| format!("{n:02}")).collect();
            for text in &texts {
                caller.send(&echo(text)).await.unwrap();
            }
            assert_ne!(caller.unwritten_len(), 0);
            // The stream is yet to yield the answer to the first call, once the caller read it.
            queued(&caller).await;
            let caller_handover = stream.take_handover().await.unwrap();
            assert_eq!(who_had(&caller_handover), [(Type::MethodReturn, Had::NONE)]);
            assert_ne!(caller_handover.unwritten_len(), 0);

            let _service = Builder::handover(service_handover)
                .on_runtime(&runtime)
                .serve_at(PATH, InlineAsker)
                .build()
                .await
                .unwrap();
            let mut stream = Builder::handover(caller_handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            let caller = Connection::from(&stream);
            // The calls that the sends kept go out as the channel has room for them.
            runtime
                .timeout(caller.flush(), Duration::from_secs(10))
                .await
                .unwrap();
            caller.send(&echo("after")).await.unwrap();

            let mut answers = Vec::new();
            for _ in 0..texts.len() + 3 {
                let reply = stream.next().await.unwrap().unwrap();
                assert_eq!(reply.message_type(), Type::MethodReturn, "{reply:?}");
                answers.push(reply.body().deserialize::<String>().unwrap());
            }
            let expected: Vec<_> = ["told", "left"]
                .into_iter()
                .chain(texts.iter().map(String::as_str))
                .chain(["after"])
                .collect();
            assert_eq!(answers, expected);
        });
    }

    /// The streams of a connection that is handed over through none of them, one for a match rule
    /// among them, as the stream of a proxy is, yield what the connection read, then end, with no
    /// error before their end, and a call that waits for its reply fails. The hand-over holds none
    /// of the messages that the connection read.
    #[test]
    #[timeout(15000)]
    fn the_streams_of_a_connection_handed_over_through_none_end() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = channel_pair(&runtime).await;
            let conn = Connection::from(&stream);
            let mut streams = [
                stream,
                MessageStream::for_match_rule(signals(), &conn, None)
                    .await
                    .unwrap(),
            ];
            let mut peer_stream = MessageStream::from(&peer);
            let msg = signal(1);

            let calling = conn.call_method(None::<()>, PATH, Some(INTERFACE), "NoReply", &());
            let handing_over = async {
                // The call went out by the time that the peer has it, and nothing answers it.
                peer_stream.next().await.unwrap().unwrap();
                peer.send(&msg).await.unwrap();
                wait_until(|| conn.inner.msg_receiver.len() == 1);

                conn.clone().take_handover().await.unwrap()
            };
            let (reply, handover) = futures_util::future::join(calling, handing_over).await;

            assert_not_connected(reply);
            assert!(handover.queued.is_empty());
            assert_eq!(handover.unread_len(), 0);
            for stream in &mut streams {
                let received = stream.next().await.unwrap().unwrap();
                assert_eq!(&received.data()[..], &msg.data()[..]);
                assert!(stream.next().await.is_none(), "the stream lives on");
            }
        });
    }

    /// A hand-over that is given up on while it waits for a call under way stops the connection
    /// reading all the same: the call that the method waits for the reply to fails, and so the
    /// call does, with its error. A later hand-over of the connection hands it over, without the
    /// call, which the object server answered.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_hand_over_given_up_on_with_a_call_under_way_stops_the_connection() {
        under_every_runtime(|runtime| async move {
            // The hand-overs go through no stream, as one through a stream takes the stream, so
            // that no later hand-over goes on from it.
            let (stream, peer) = serving(&runtime, Asker).await;
            let conn = Connection::from(stream);
            let mut peer_stream = MessageStream::from(&peer);

            let asking = peer.call_method(None::<()>, PATH, Some(INTERFACE), "Ask", &());
            let giving_up = async {
                let question = peer_stream.next().await.unwrap().unwrap();
                assert_eq!(question.header().member().unwrap().as_str(), "Tell");
                let mut handing_over = pin!(conn.clone().take_handover());
                let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
                assert!(
                    handed_over.is_none(),
                    "handed over with a call under way: {handed_over:?}"
                );
            };
            let (answer, ()) = futures_util::future::join(asking, giving_up).await;

            assert!(matches!(answer, Err(Error::MethodError(..))), "{answer:?}");
            let late = conn
                .call_method(None::<()>, PATH, Some(INTERFACE), "Late", &())
                .await;
            assert_not_connected(late);
            let handover = conn.take_handover().await.unwrap();
            assert!(handover.queued.is_empty(), "{:?}", who_had(&handover));
        });
    }

    /// A connection that took a message over hands it on, as it is handed over in turn, as one
    /// that those had who had it before, whatever it has itself: a method call that an object
    /// server answered goes on as that through a connection that has no object server.
    #[test]
    #[timeout(15000)]
    fn who_had_a_message_is_handed_on() {
        under_every_runtime(|runtime| async move {
            let (ours, _peer) = UnixStream::pair().unwrap();
            let mut handover = handover(HandoverSocket::UnixStream(ours), true);
            handover.queued = vec![(echo("answered"), Had::SERVER), (signal(1), Had::NONE)];
            let stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            let conn = Connection::from(&stream);
            wait_until(|| conn.inner.msg_receiver.len() == 2);

            let handover = stream.take_handover().await.unwrap();

            assert_eq!(
                who_had(&handover),
                [(Type::MethodCall, Had::SERVER), (Type::Signal, Had::NONE)]
            );
        });
    }

    /// A connection that checks the bodies of the messages that it receives checks those that it
    /// takes over too, whether they were queued on the stream of the connection that was handed
    /// over or in what it read after them.
    #[cfg(feature = "bus-impl")]
    #[test]
    #[timeout(15000)]
    fn the_bodies_of_messages_left_unread_are_checked() {
        under_every_runtime(|runtime| async move {
            for queued in [true, false] {
                let (_peer, ours) = UnixStream::pair().unwrap();
                let builder = Message::signal(PATH, INTERFACE, "Test");
                // SAFETY: The body carries no file descriptors, and the connection is to check it.
                let invalid =
                    unsafe { builder.build_raw_body(&[2, 0, 0, 0], "b", vec![]) }.unwrap();
                let valid = signal(1);
                let mut handover = handover(HandoverSocket::UnixStream(ours), true);
                if queued {
                    handover.queued = nobody_had(&[valid.clone(), invalid]);
                } else {
                    handover.tail = concat(&[valid.clone(), invalid]);
                }

                #[allow(deprecated)]
                let mut stream = Builder::handover(handover)
                    .validate_bodies()
                    .on_runtime(&runtime)
                    .build_message_stream()
                    .await
                    .unwrap();

                let received = stream.next().await.unwrap().unwrap();
                assert_eq!(&received.data()[..], &valid.data()[..], "queued: {queued}");
                let error = stream.next().await.unwrap().unwrap_err();
                assert!(matches!(error, Error::Failure(_)), "{error:?}");
                assert!(
                    stream.next().await.is_none(),
                    "the stream outlived its error"
                );
            }
        });
    }

    /// What a connection that was handed over took to send and didn't write, the rest of a
    /// message that a write ended in the middle of and whole messages after it, the connection
    /// that takes over, in this process or through the record of the hand-over, counts from the
    /// start, and writes ahead of its first send or flush, and not before: the peer gets the
    /// message whole, the others with their descriptors, then what the connection sends.
    #[test]
    #[timeout(15000)]
    fn what_was_left_unwritten_is_written_ahead_of_the_first_send() {
        under_every_runtime(|runtime| async move {
            for (record, flush) in [(false, false), (false, true), (true, false), (true, true)] {
                let case = format!("record: {record}, flush: {flush}");
                let (ours, peer) = UnixStream::pair().unwrap();
                let (cut, next) = (signal(1), signal(4));
                let kept = [with_fd(2), signal(3)];
                let mut handover = handover(HandoverSocket::UnixStream(ours), true);
                handover.unix_fd_passing = true;
                handover.unwritten = Unwritten {
                    cut: Some((cut.data().clone(), 10)),
                    kept: kept.iter().cloned().collect(),
                };
                let unwritten = cut.data().len() - 10 + concat(&kept).len();
                assert_eq!(handover.unwritten.len(), unwritten);
                let handover = if record {
                    through_a_record(handover, 7)
                } else {
                    handover
                };

                let conn = Builder::handover(handover)
                    .on_runtime(&runtime)
                    .build()
                    .await
                    .unwrap();

                assert_eq!(conn.unwritten_len(), unwritten, "{case}");
                assert_nothing_to_read(&peer);
                if flush {
                    conn.flush().await.unwrap();
                } else {
                    conn.send(&next).await.unwrap();
                }
                assert_eq!(conn.unwritten_len(), 0, "{case}");
                let mut peer = Reader::new(Arc::new(registered(&runtime, peer, UnixOps).unwrap()));
                // The peer got the start of the message that was cut before the hand-over.
                let mut start = cut.data()[..10].to_vec();
                let mut sent = vec![&cut];
                sent.extend(&kept);
                if !flush {
                    sent.push(&next);
                }
                for (seq, sent) in sent.into_iter().enumerate() {
                    let received = peer
                        .receive_message(seq as u64, &mut start, &mut vec![])
                        .await
                        .unwrap();
                    assert_eq!(&received.data()[..], &sent.data()[..], "{case}");
                    assert_eq!(
                        received.data().fds().len(),
                        sent.data().fds().len(),
                        "{case}"
                    );
                }
            }
        });
    }

    /// A connection that goes on from a hand-over through the store writes what the one that was
    /// handed over left unwritten as soon as it is built, with no send or flush, as far as a peer
    /// that doesn't read lets it, and the build doesn't wait for the peer to take the rest. Nor
    /// does a hand-over of the connection, which holds the rest, for the connection that takes
    /// over to write after what the peer got.
    #[test]
    #[timeout(15000)]
    fn what_was_left_unwritten_is_written_once_taken_over_from_the_store() {
        under_every_runtime(|runtime| async move {
            let (ours, peer) = UnixStream::pair().unwrap();
            let msgs = [big_signal(), signal(1)];
            let mut handover = handover(HandoverSocket::UnixStream(ours), true);
            handover.unwritten.kept = msgs.iter().cloned().collect();
            let restored = through_the_store([(0, handover)]);

            let conn = next_instance(restored)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();

            while unread_len(&peer) == 0 {
                runtime.sleep(Duration::from_millis(1)).await;
            }
            let handover = conn.take_handover().await.unwrap();
            let all = concat(&msgs);
            let unwritten = handover.unwritten_len();
            assert!(
                0 < unwritten && unwritten < all.len(),
                "{unwritten} bytes left to write"
            );
            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();
            let reading = read_in_the_background(&peer, all.len());
            conn.flush().await.unwrap();
            assert_eq!(reading.join().unwrap(), all);
        });
    }

    /// What the connection that was handed over left unwritten goes with the connection that goes
    /// on from it (`Builder::take_over`), as what any connection is yet to write goes with
    /// it: neither a close of the connection nor its drop waits for a peer that doesn't read to
    /// take it, and the peer, once it reads, gets what the socket held, then the end of the input.
    #[test]
    #[timeout(15000)]
    fn what_was_left_unwritten_goes_with_the_connection_that_took_it_over() {
        under_every_runtime(|runtime| async move {
            for closes in [true, false] {
                let (ours, peer) = UnixStream::pair().unwrap();
                let left = big_signal();
                let mut handover = handover(HandoverSocket::UnixStream(ours), true);
                handover.unwritten.kept = VecDeque::from([left.clone()]);
                let restored = through_the_store([(0, handover)]);
                {
                    let conn = next_instance(restored)
                        .on_runtime(&runtime)
                        .build()
                        .await
                        .unwrap();
                    while unread_len(&peer) == 0 {
                        runtime.sleep(Duration::from_millis(1)).await;
                    }
                    if closes {
                        conn.close().await.unwrap();
                    }
                }
                // Dropping the connection cancels the task that writes what was left, but another
                // thread may be polling the task's future, which writes on for as long as the
                // socket has room. A peer that read now would make room for all of it, so the
                // peer reads only once the connection's end of the socket is closed.
                while !hung_up(&peer) {
                    runtime.sleep(Duration::from_millis(1)).await;
                }

                let mut received = vec![];
                (&peer).read_to_end(&mut received).unwrap();
                assert!(
                    received.len() < left.data().len(),
                    "the peer got {} bytes of {}",
                    received.len(),
                    left.data().len(),
                );
            }
        });
    }

    /// What the build of a connection that goes on from a hand-over in the store sends, such as the
    /// signals of an `ObjectManager` about the interfaces of the builder, goes after what the
    /// connection that was handed over left unwritten, which the build writes first.
    #[cfg(feature = "object-manager")]
    #[test]
    #[timeout(15000)]
    fn what_the_build_sends_goes_after_what_was_left_unwritten() {
        use std::collections::HashMap;

        use crate::{OwnedObjectPath, OwnedVariant};

        under_every_runtime(|runtime| async move {
            let (ours, peer) = UnixStream::pair().unwrap();
            let left = signal(1);
            let mut handover = handover(HandoverSocket::UnixStream(ours), true);
            handover.unwritten.kept = VecDeque::from([left.clone()]);
            let restored = through_the_store([(0, handover)]);

            let conn = next_instance(restored)
                .on_runtime(&runtime)
                .serve_at(MANAGER_PATH, crate::fdo::ObjectManager)
                .serve_at(PATH, Echo)
                .build()
                .await
                .unwrap();

            assert_eq!(conn.unwritten_len(), 0);
            let mut peer = Reader::new(Arc::new(registered(&runtime, peer, UnixOps).unwrap()));
            let received = peer
                .receive_message(0, &mut vec![], &mut vec![])
                .await
                .unwrap();
            assert_eq!(&received.data()[..], &left.data()[..]);
            let received = peer
                .receive_message(1, &mut vec![], &mut vec![])
                .await
                .unwrap();
            let header = received.header();
            assert_eq!(header.member().unwrap().as_str(), "InterfacesAdded");
            assert_eq!(header.path().unwrap().as_str(), MANAGER_PATH);
            let (added, _) = received
                .body()
                .deserialize::<(
                    OwnedObjectPath,
                    HashMap<String, HashMap<String, OwnedVariant>>,
                )>()
                .unwrap();
            assert_eq!(added.as_str(), PATH);
        });
    }

    /// A connection handed over to the store (`Connection::hand_over`) is the one item of the
    /// hand-over, which has no state, and the connection that goes on from it
    /// (`Builder::take_over`) yields what the peer sent meanwhile, and writes to the peer.
    #[test]
    #[timeout(15000)]
    fn a_connection_goes_on_from_its_hand_over_to_the_store() {
        under_every_runtime(|runtime| async move {
            let (conn, peer) = {
                let (stream, peer, _probe) = served(&runtime).await;

                (Connection::from(&stream), peer)
            };
            let manager = Manager::new().unwrap();

            let stored = conn.hand_over(store_of(&manager)).await.unwrap();

            assert_eq!(stored.items(), 1);
            let restored = taken_over(&manager);
            assert!(restored.as_ref().unwrap().state().is_empty());
            let (meanwhile, after) = (signal(1), signal(2));
            (&peer).write_all(&meanwhile.data()[..]).unwrap();
            let mut stream = next_instance(restored)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            let received = stream.next().await.unwrap().unwrap();
            assert_eq!(&received.data()[..], &meanwhile.data()[..]);
            Connection::from(&stream).send(&after).await.unwrap();
            let mut sent = vec![0; after.data().len()];
            (&peer).read_exact(&mut sent).unwrap();
            assert_eq!(sent, &after.data()[..]);
        });
    }

    /// A stream that hands its connection over to the store (`MessageStream::hand_over`) hands it
    /// over with the message that it read and didn't yield, which the stream of the connection
    /// that goes on from it (`Builder::take_over`) yields first, then what the peer sent meanwhile.
    #[test]
    #[timeout(15000)]
    fn a_stream_hands_its_connection_over_to_the_store_with_what_it_did_not_yield() {
        under_every_runtime(|runtime| async move {
            let (stream, peer, probe) = served(&runtime).await;
            let manager = Manager::new().unwrap();
            let (before, meanwhile) = (signal(1), signal(2));
            (&peer).write_all(&before.data()[..]).unwrap();
            wait_until(|| unread_len(&probe) == 0);

            let stored = stream.hand_over(store_of(&manager)).await.unwrap();

            assert_eq!(stored.items(), 1);
            (&peer).write_all(&meanwhile.data()[..]).unwrap();
            let mut stream = next_instance(taken_over(&manager))
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            for msg in [&before, &meanwhile] {
                let received = stream.next().await.unwrap().unwrap();
                assert_eq!(&received.data()[..], &msg.data()[..]);
            }
        });
    }

    /// A connection over a socket that zbus doesn't drive isn't handed over to the store, as no
    /// other process could go on with it: the connection reads on, and nothing is stored.
    #[test]
    #[timeout(15000)]
    fn a_connection_over_a_socket_of_your_own_is_not_handed_over_to_the_store() {
        under_every_runtime(|runtime| async move {
            let (mut stream, peer) = over_a_socket_pair(&runtime).await;
            let conn = Connection::from(&stream);
            let manager = Manager::new().unwrap();

            let handed_over = conn.hand_over(store_of(&manager)).await;

            assert!(
                matches!(handed_over, Err(Error::Unsupported)),
                "{handed_over:?}"
            );
            assert!(manager.stored_names().is_empty());
            let msg = signal(1);
            (&peer).write_all(&msg.data()[..]).unwrap();
            let received = stream.next().await.unwrap().unwrap();
            assert_eq!(&received.data()[..], &msg.data()[..]);
        });
    }

    /// A builder that goes on from the store connects as it was made to where nothing was handed
    /// over, where the item of the hand-over can't be read, as a record that a later version of
    /// zbus saved may not be, and where it is the hand-over of a connection to a bus, and the
    /// builder that of a peer-to-peer one. The socket of the hand-over, if any, is closed, so its
    /// peer sees the connection end.
    #[test]
    #[timeout(15000)]
    fn a_connection_that_cant_be_taken_over_from_the_store_is_made_afresh() {
        under_every_runtime(|runtime| async move {
            // What the next instance takes over of a socket of the previous one, in each case. No
            // record of a hand-over is empty, as that of a file descriptor alone is.
            let cases: [fn(UnixStream) -> Option<Restored>; 3] = [
                |_| None,
                |ours| through_the_store([(0, OwnedFd::from(ours))]),
                |ours| through_the_store([(0, handover(HandoverSocket::UnixStream(ours), false))]),
            ];
            for (case, restored) in cases.into_iter().enumerate() {
                let (ours, theirs) = UnixStream::pair().unwrap();
                let restored = restored(ours);
                let (peer, afresh) = UnixStream::pair().unwrap();
                let socket = registered(&runtime, afresh, UnixOps).unwrap();

                let conn = Builder::authenticated_socket(socket, Guid::generate())
                    .on_runtime(&runtime)
                    .p2p()
                    .take_over(restored)
                    .build()
                    .await
                    .unwrap();

                assert_eq!((&theirs).read(&mut [0; 1]).unwrap(), 0, "case {case}");
                let msg = signal(1);
                conn.send(&msg).await.unwrap();
                let mut sent = vec![0; msg.data().len()];
                (&peer).read_exact(&mut sent).unwrap();
                assert_eq!(sent, &msg.data()[..], "case {case}");
            }
        });
    }

    /// A build that connects afresh in place of a connection that was handed over asks for each of
    /// its names for up to `NAME_WAIT` in all, on the clock of the runtime, which is paused here,
    /// and then fails with `Error::NameTaken`: where the name keeps another owner, and where the
    /// bus never answers the request for the name, or, for a name that has another owner, the call
    /// that adds the rule of the signals that the build waits for. It leaves that rule for the bus
    /// to remove along with the connection, and closes the connection as it fails, which the call
    /// that removes the rule of the `NameLost` signals of a name whose request it gave up on would
    /// hold until the bus answers otherwise: the bus, which answers no such call once it withheld
    /// one, finds the connection closed as the build fails.
    #[cfg(feature = "tokio")]
    #[tokio::test(start_paused = true)]
    #[timeout(15000)]
    async fn the_wait_for_a_name_is_bounded_on_the_clock_of_the_runtime() {
        let runtime = Runtime::default_for_build().unwrap();
        assert!(matches!(runtime, Runtime::Tokio(_)), "{runtime:?}");
        for withheld in [None, Some("RequestName"), Some("AddMatch")] {
            let (mut bus, afresh) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let socket = registered(&runtime, afresh, UnixOps).unwrap();
            // A socket with no record, which no version of zbus takes over.
            let (handed_over, _peer) = UnixStream::pair().unwrap();
            let restored = through_the_store([(0, OwnedFd::from(handed_over))]);
            let started = tokio::time::Instant::now();

            let building = Builder::authenticated_socket(socket, Guid::generate())
                .on_runtime(&runtime)
                .take_over(restored)
                .name("org.zbus.Test.Name")
                .build();
            // The bus answers that the name has another owner, which keeps it, and every other
            // call, but those of the `withheld` method, of which it answers no request for the
            // name, and no call that adds the rule of the `NameOwnerChanged` signals of the name,
            // until it finds the connection closed, and those that remove a rule once it withheld
            // a call.
            let answering = async {
                let mut unanswered = Vec::new();
                while let Some(Ok(msg)) = bus.next().await {
                    let member = msg.header().member().unwrap().to_string();
                    if member == "RemoveMatch" && !unanswered.is_empty() {
                        continue;
                    }
                    let withholds = match member.as_str() {
                        "AddMatch" => msg
                            .body()
                            .deserialize::<String>()
                            .unwrap()
                            .contains("member='NameOwnerChanged'"),
                        _ => true,
                    };
                    if withholds && withheld == Some(member.as_str()) {
                        unanswered.push(member);

                        continue;
                    }
                    let reply = Message::method_return(&msg.header());
                    let reply = match member.as_str() {
                        // Removals are of the rules of the `NameLost` signals of the name, which a
                        // request that the bus refused, or that was given up on, lets go of.
                        "AddMatch" | "RemoveMatch" => reply.build(&()),
                        "RequestName" => reply.build(&crate::fdo::RequestNameReply::Exists),
                        _ => panic!("unexpected call to {member}"),
                    };
                    bus_conn.send(&reply.unwrap()).await.unwrap();
                }

                unanswered
            };
            let (built, unanswered) = futures_util::future::join(building, answering).await;

            assert!(
                matches!(built, Err(Error::NameTaken)),
                "{withheld:?}: {built:?}"
            );
            let waited = started.elapsed();
            assert!(
                waited >= super::NAME_WAIT && waited < super::NAME_WAIT + Duration::from_secs(1),
                "{withheld:?}: {waited:?}"
            );
            assert_eq!(unanswered, Vec::from_iter(withheld), "{withheld:?}");
        }
    }

    /// A build that connects afresh in place of a connection that was handed over removes the rules
    /// of the signals that it waited for only once it has all of its names: where the bus gives the
    /// build its first name once its owner changed, and answers nothing after, the build fails, and
    /// the bus finds the connection closed, and gets no call that removes the rule that the build
    /// waited for the first name with.
    #[cfg(feature = "tokio")]
    #[tokio::test(start_paused = true)]
    #[timeout(15000)]
    async fn a_build_that_fails_for_a_later_name_lets_go_of_the_connection() {
        let runtime = Runtime::default_for_build().unwrap();
        assert!(matches!(runtime, Runtime::Tokio(_)), "{runtime:?}");
        let (mut bus, afresh) = over_a_socket_pair(&runtime).await;
        let bus_conn = Connection::from(&bus);
        let socket = registered(&runtime, afresh, UnixOps).unwrap();
        let (handed_over, _peer) = UnixStream::pair().unwrap();
        let restored = through_the_store([(0, OwnedFd::from(handed_over))]);

        let building = Builder::authenticated_socket(socket, Guid::generate())
            .on_runtime(&runtime)
            .take_over(restored)
            .name("org.zbus.Test.Name")
            .name("org.zbus.Test.Other")
            .build();
        // The bus answers every call until it gives a name, which has another owner at first, and
        // none after, until it finds the connection closed.
        let answering = async {
            let (mut requests, mut named) = (0, false);
            let mut unanswered = Vec::new();
            while let Some(Ok(msg)) = bus.next().await {
                let member = msg.header().member().unwrap().to_string();
                if named {
                    unanswered.push(member);

                    continue;
                }
                let reply = Message::method_return(&msg.header());
                let reply = match member.as_str() {
                    // Removals are of the rule of the `NameLost` signals of the first name, which
                    // the request that the bus refused lets go of.
                    "AddMatch" | "RemoveMatch" => reply.build(&()),
                    "RequestName" => {
                        requests += 1;
                        named = requests > 1;
                        let answer = if named {
                            crate::fdo::RequestNameReply::PrimaryOwner
                        } else {
                            crate::fdo::RequestNameReply::Exists
                        };

                        reply.build(&answer)
                    }
                    _ => panic!("unexpected call to {member}"),
                };
                bus_conn.send(&reply.unwrap()).await.unwrap();
            }

            unanswered
        };
        let (built, unanswered) = futures_util::future::join(building, answering).await;

        assert!(matches!(built, Err(Error::NameTaken)), "{built:?}");
        assert_eq!(unanswered, ["AddMatch"]);
    }

    /// A build that connects afresh in place of a connection that was handed over removes the rule
    /// of the signals that it waited for, for a name that had another owner, once it has the name.
    #[test]
    #[timeout(15000)]
    fn a_build_that_connects_afresh_removes_the_rule_that_it_waited_with() {
        under_every_runtime(|runtime| async move {
            let (mut bus, afresh) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let socket = registered(&runtime, afresh, UnixOps).unwrap();
            let (handed_over, _peer) = UnixStream::pair().unwrap();
            let restored = through_the_store([(0, OwnedFd::from(handed_over))]);

            let building = Builder::authenticated_socket(socket, Guid::generate())
                .on_runtime(&runtime)
                .take_over(restored)
                .name("org.zbus.Test.Name")
                .build();
            // The bus answers every call, and gives the name as it is asked for it again, as its
            // owner changed in between, until a call removes the rule of the `NameOwnerChanged`
            // signals of the name.
            let answering = async {
                let (mut added, mut requests) = (Vec::new(), 0);
                loop {
                    let msg = bus.next().await.unwrap().unwrap();
                    let reply = Message::method_return(&msg.header());
                    let reply = match msg.header().member().unwrap().as_str() {
                        "AddMatch" => {
                            added.push(msg.body().deserialize::<String>().unwrap());

                            reply.build(&())
                        }
                        "RequestName" => {
                            requests += 1;
                            let answer = if requests > 1 {
                                crate::fdo::RequestNameReply::PrimaryOwner
                            } else {
                                crate::fdo::RequestNameReply::Exists
                            };

                            reply.build(&answer)
                        }
                        "RemoveMatch" => {
                            let removed = msg.body().deserialize::<String>().unwrap();
                            if removed.contains("member='NameOwnerChanged'") {
                                return (added, removed);
                            }

                            reply.build(&())
                        }
                        member => panic!("unexpected call to {member}"),
                    };
                    bus_conn.send(&reply.unwrap()).await.unwrap();
                }
            };
            let (built, (added, removed)) = futures_util::future::join(building, answering).await;

            let _conn = built.unwrap();
            assert!(added.contains(&removed), "{added:?}");
        });
    }

    /// A build that connects afresh in place of a connection that was handed over asks for a name
    /// that is free as a build that connects as usual does, with no rule of its own for the
    /// `NameOwnerChanged` signals of the name. So the stream that it builds along with the
    /// connection needs no more room for what comes in before the build is over, which nothing
    /// takes off it meanwhile: here, the reply to the call that adds the rule of the `NameLost`
    /// signals of the name, and the `NameAcquired` signal, which a bus sends ahead of its reply to
    /// the request.
    #[test]
    #[timeout(15000)]
    fn a_build_that_connects_afresh_asks_for_a_free_name_as_any_build_does() {
        under_every_runtime(|runtime| async move {
            let (mut bus, afresh) = over_a_socket_pair(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let socket = registered(&runtime, afresh, UnixOps).unwrap();
            let (handed_over, _peer) = UnixStream::pair().unwrap();
            let restored = through_the_store([(0, OwnedFd::from(handed_over))]);

            let building = Builder::authenticated_socket(socket, Guid::generate())
                .on_runtime(&runtime)
                .take_over(restored)
                .name("org.zbus.Test.Name")
                .max_queued(NonZeroUsize::new(2).unwrap())
                .build_message_stream();
            // The bus answers every call, and gives the name at once.
            let answering = async {
                let mut added = Vec::new();
                loop {
                    let msg = bus.next().await.unwrap().unwrap();
                    let reply = Message::method_return(&msg.header());
                    let reply = match msg.header().member().unwrap().as_str() {
                        "AddMatch" => {
                            added.push(msg.body().deserialize::<String>().unwrap());

                            reply.build(&())
                        }
                        "RequestName" => {
                            let acquired = Message::signal(
                                "/org/freedesktop/DBus",
                                "org.freedesktop.DBus",
                                "NameAcquired",
                            )
                            .build(&"org.zbus.Test.Name")
                            .unwrap();
                            bus_conn.send(&acquired).await.unwrap();
                            let reply = reply
                                .build(&crate::fdo::RequestNameReply::PrimaryOwner)
                                .unwrap();
                            bus_conn.send(&reply).await.unwrap();

                            return added;
                        }
                        member => panic!("unexpected call to {member}"),
                    };
                    bus_conn.send(&reply.unwrap()).await.unwrap();
                }
            };
            let (built, added) = futures_util::future::join(building, answering).await;

            let stream = built.unwrap();
            assert!(
                added
                    .iter()
                    .all(|rule| !rule.contains("member='NameOwnerChanged'")),
                "{added:?}"
            );
            let received: Vec<_> = stream
                .take(3)
                .map(|msg| {
                    let msg = msg.unwrap();
                    let member = msg.header().member().map(|member| member.to_string());

                    (msg.message_type(), member)
                })
                .collect()
                .await;
            let reply = (Type::MethodReturn, None);
            let acquired = (Type::Signal, Some("NameAcquired".to_string()));
            assert_eq!(received, [reply.clone(), acquired, reply]);
        });
    }

    /// Of the items of a hand-over through the store, the connection goes on from the first, and
    /// closes the others.
    #[test]
    #[timeout(15000)]
    fn the_items_after_the_first_are_closed() {
        under_every_runtime(|runtime| async move {
            let (ours, peer) = UnixStream::pair().unwrap();
            let (other, other_peer) = UnixStream::pair().unwrap();
            let items: [(u64, Box<dyn Save>); 2] = [
                (
                    0,
                    Box::new(handover(HandoverSocket::UnixStream(ours), true)),
                ),
                (1, Box::new(OwnedFd::from(other))),
            ];
            let restored = through_the_store(items);

            let conn = next_instance(restored)
                .on_runtime(&runtime)
                .build()
                .await
                .unwrap();

            assert_eq!((&other_peer).read(&mut [0; 1]).unwrap(), 0);
            let msg = signal(1);
            conn.send(&msg).await.unwrap();
            let mut sent = vec![0; msg.data().len()];
            (&peer).read_exact(&mut sent).unwrap();
            assert_eq!(sent, &msg.data()[..]);
        });
    }

    /// The interfaces of a connection that is handed over save their states, and those that the
    /// connection that takes over serves at the same paths, under the same names, go on from them,
    /// whether it takes over in the same process (`Builder::handover`) or through the store
    /// (`Builder::take_over`).
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn interfaces_go_on_from_the_states_of_those_handed_over() {
        under_every_runtime(|runtime| async move {
            for store in [false, true] {
                let manager = Manager::new().unwrap();
                let (ours, _peer) = UnixStream::pair().unwrap();
                let conn = counting(&runtime, ours, 3).await;
                let builder = if store {
                    conn.hand_over(store_of(&manager)).await.unwrap();

                    next_instance(taken_over(&manager))
                } else {
                    let handover = conn.take_handover().await.unwrap();
                    assert_eq!(handover.states.len(), 1);

                    Builder::handover(handover)
                };

                let conn = builder
                    .on_runtime(&runtime)
                    .serve_at(PATH, Counter::default())
                    .build()
                    .await
                    .unwrap();

                assert_eq!(count_at(&conn, PATH).await, 3, "through the store: {store}");
            }
        });
    }

    /// A state that an interface of the connection that takes over can't read, as one of another
    /// type than its own, which another version of the program may have saved, fails the build of
    /// a connection that takes over in the same process, and has one that takes over through the
    /// store connect afresh, as where nothing was handed over, with no interface going on from a
    /// state.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_state_that_an_interface_cant_read_is_not_gone_on_from() {
        under_every_runtime(|runtime| async move {
            let (ours, _peer) = UnixStream::pair().unwrap();
            let handover = counting(&runtime, ours, 3)
                .await
                .take_handover()
                .await
                .unwrap();

            let built = Builder::handover(handover)
                .on_runtime(&runtime)
                .serve_at(PATH, Tally::default())
                .build()
                .await;

            assert!(
                matches!(built, Err(Error::SignatureMismatch(..))),
                "{built:?}"
            );

            let manager = Manager::new().unwrap();
            let (ours, _peer) = UnixStream::pair().unwrap();
            counting(&runtime, ours, 3)
                .await
                .hand_over(store_of(&manager))
                .await
                .unwrap();
            let (peer, afresh) = UnixStream::pair().unwrap();
            let socket = registered(&runtime, afresh, UnixOps).unwrap();

            let conn = Builder::authenticated_socket(socket, Guid::generate())
                .on_runtime(&runtime)
                .p2p()
                .take_over(taken_over(&manager))
                .serve_at(PATH, Tally(7))
                .build()
                .await
                .unwrap();

            let tally = conn
                .object_server()
                .interface::<_, Tally>(PATH)
                .await
                .unwrap();
            assert_eq!(tally.get().await.0, 7);
            let msg = signal(1);
            conn.send(&msg).await.unwrap();
            let mut sent = vec![0; msg.data().len()];
            (&peer).read_exact(&mut sent).unwrap();
            assert_eq!(sent, &msg.data()[..]);
        });
    }

    /// No interface goes on from its state as a hand-over of a connection to a bus is taken over
    /// as a peer-to-peer connection, which fails the build with `Error::Unsupported`, whether the
    /// interface can read the state or not.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn no_interface_goes_on_from_its_state_in_a_connection_of_the_other_kind() {
        under_every_runtime(|runtime| async move {
            // A hand-over of a connection to a bus, with a state of the interface at `PATH`, and
            // the other end of its channel.
            let of_a_bus = || {
                let (ours, theirs) = Channel::pair();
                let mut handover = handover(HandoverSocket::Socket(ours.into()), false);
                handover.states = states();

                (handover, theirs)
            };
            let tracked = Tracked::default();
            let (bus_handover, _theirs) = of_a_bus();
            let _conn = Builder::handover(bus_handover)
                .on_runtime(&runtime)
                .serve_at(PATH, tracked.clone())
                .build()
                .await
                .unwrap();
            assert_eq!(tracked.resumes.load(Ordering::Relaxed), 1);

            let (bus_handover, _theirs) = of_a_bus();
            let built = Builder::handover(bus_handover)
                .on_runtime(&runtime)
                .p2p()
                .serve_at(PATH, tracked.clone())
                .build()
                .await;

            assert!(matches!(built, Err(Error::Unsupported)), "{built:?}");
            assert_eq!(tracked.resumes.load(Ordering::Relaxed), 1);

            let (bus_handover, _theirs) = of_a_bus();
            let built = Builder::handover(bus_handover)
                .on_runtime(&runtime)
                .p2p()
                .serve_at(PATH, Tally::default())
                .build()
                .await;

            assert!(matches!(built, Err(Error::Unsupported)), "{built:?}");
        });
    }

    /// A hand-over of a connection that a hand-over through a clone of it handed over already, that
    /// a clone of it closed, or whose reader failed, fails before any interface saves its state,
    /// which runs code of the program.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn no_interface_saves_its_state_for_a_connection_that_is_gone() {
        under_every_runtime(|runtime| async move {
            let tracked = Tracked::default();
            let serving = |socket| {
                Builder::handover(handover(HandoverSocket::UnixStream(socket), true))
                    .on_runtime(&runtime)
                    .serve_at(PATH, tracked.clone())
                    .build()
            };
            let (ours, _peer) = UnixStream::pair().unwrap();
            let conn = serving(ours).await.unwrap();

            let _handover = conn.clone().take_handover().await.unwrap();
            assert_eq!(tracked.saves.load(Ordering::Relaxed), 1);
            assert_not_connected(conn.take_handover().await);
            assert_eq!(tracked.saves.load(Ordering::Relaxed), 1);

            let (ours, _peer) = UnixStream::pair().unwrap();
            let conn = serving(ours).await.unwrap();
            conn.clone().close().await.unwrap();

            assert_not_connected(conn.take_handover().await);
            assert_eq!(tracked.saves.load(Ordering::Relaxed), 1);

            let (ours, peer) = UnixStream::pair().unwrap();
            let conn = serving(ours).await.unwrap();
            // Bytes that start no message, of no byte order.
            (&peer).write_all(&[0xff; 16]).unwrap();
            wait_until(|| !conn.inner.socket_status.stop.reading());

            assert_not_connected(conn.take_handover().await);
            assert_eq!(tracked.saves.load(Ordering::Relaxed), 1);
        });
    }

    /// Of hand-overs of a connection at once, one at a time saves the states of the interfaces and
    /// takes the connection apart: one that waits for another that hands the connection over saves
    /// no state, and one that waits for another whose future is dropped goes on.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn hand_overs_at_once_save_the_states_one_at_a_time() {
        under_every_runtime(|runtime| async move {
            let tracked = Tracked::default();
            let serving = |socket| {
                Builder::handover(handover(HandoverSocket::UnixStream(socket), true))
                    .on_runtime(&runtime)
                    .serve_at(PATH, tracked.clone())
                    .build()
            };
            let (ours, _peer) = UnixStream::pair().unwrap();
            let conn = serving(ours).await.unwrap();
            let interface = conn
                .object_server()
                .interface::<_, Tracked>(PATH)
                .await
                .unwrap();
            let mut first = pin!(conn.clone().take_handover());
            let mut second = pin!(conn.clone().take_handover());
            {
                let _held = interface.get_mut().await;
                until_waiting_to_save(&conn, first.as_mut(), second.as_mut()).await;
            }

            let _handover = first.await.unwrap();
            assert_not_connected(second.await);
            assert_eq!(tracked.saves.load(Ordering::Relaxed), 1);

            let (ours, _peer) = UnixStream::pair().unwrap();
            let conn = serving(ours).await.unwrap();
            let interface = conn
                .object_server()
                .interface::<_, Tracked>(PATH)
                .await
                .unwrap();
            let mut second = pin!(conn.clone().take_handover());
            {
                let _held = interface.get_mut().await;
                let mut first = pin!(conn.clone().take_handover());
                until_waiting_to_save(&conn, first.as_mut(), second.as_mut()).await;
            }

            let _handover = second.await.unwrap();
            assert_eq!(tracked.saves.load(Ordering::Relaxed), 2);
        });
    }

    /// An interface with no state to go on from, as the connection that was handed over served
    /// none with a state at its path, starts as it was served, and a state that no interface of
    /// the connection that takes over goes on from is let go of.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn an_interface_with_no_state_to_go_on_from_starts_as_served() {
        under_every_runtime(|runtime| async move {
            let (ours, _peer) = UnixStream::pair().unwrap();
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), true))
                .on_runtime(&runtime)
                .serve_at(PATH, Counter(3))
                .serve_at(OTHER_PATH, Echo)
                .build()
                .await
                .unwrap();
            let handover = conn.take_handover().await.unwrap();

            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .serve_at(OTHER_PATH, Counter(7))
                .build()
                .await
                .unwrap();

            assert_eq!(count_at(&conn, OTHER_PATH).await, 7);
        });
    }

    /// A hand-over takes the lock of no interface that has no state, so that a guard of one for
    /// writing that is held meanwhile, as for a state of the service's own that it hands over
    /// itself, doesn't hold it up, and it saves the states of the others.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_hand_over_takes_no_lock_of_an_interface_without_a_state() {
        under_every_runtime(|runtime| async move {
            let (ours, _peer) = UnixStream::pair().unwrap();
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), true))
                .on_runtime(&runtime)
                .serve_at(PATH, Counter(3))
                .serve_at(OTHER_PATH, Echo)
                .build()
                .await
                .unwrap();
            let echo = conn
                .object_server()
                .interface::<_, Echo>(OTHER_PATH)
                .await
                .unwrap();
            let _held = echo.get_mut().await;

            let handover = conn.take_handover().await.unwrap();

            assert_eq!(handover.states.len(), 1);
            assert_eq!(handover.states[0].path.as_str(), PATH);
        });
    }

    /// A state that can't be saved, as one that carries a file descriptor, fails the hand-over,
    /// which goes through once the interface is gone.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_state_that_cant_be_saved_fails_the_hand_over() {
        under_every_runtime(|runtime| async move {
            let (ours, _peer) = UnixStream::pair().unwrap();
            let conn = Builder::handover(handover(HandoverSocket::UnixStream(ours), true))
                .on_runtime(&runtime)
                .serve_at(PATH, Holder(pipe()))
                .build()
                .await
                .unwrap();

            let handed_over = conn.clone().take_handover().await;

            assert!(
                matches!(
                    &handed_over,
                    Err(Error::InputOutput(e)) if e.kind() == ErrorKind::InvalidInput,
                ),
                "{handed_over:?}",
            );
            let removed = conn.object_server().remove::<Holder, _>(PATH).await;
            assert!(removed.unwrap());
            let handover = conn.take_handover().await.unwrap();
            assert!(handover.states.is_empty());
        });
    }

    /// A hand-over that goes through its record and its file descriptors has all that it had,
    /// and a connection that takes over from it goes on where the one that was handed over
    /// stopped, with the messages and the descriptors that it left unread.
    #[test]
    #[timeout(15000)]
    fn a_hand_over_goes_through_its_record() {
        under_every_runtime(|runtime| async move {
            let (stream, peer, probe) = served(&runtime).await;
            let pipes = [pipe(), pipe()];
            let msgs = [
                Message::signal(PATH, INTERFACE, "WithFds")
                    .build(&crate::Fd::from(&pipes[0]))
                    .unwrap(),
                Message::signal(PATH, INTERFACE, "WithFds")
                    .build(&crate::Fd::from(&pipes[1]))
                    .unwrap(),
            ];
            send_with_fds(&peer, &msgs[0].data()[..], &[pipes[0].as_fd()]);
            send_with_fds(&peer, &msgs[1].data()[..20], &[pipes[1].as_fd()]);
            wait_until(|| unread_len(&probe) == 0);
            let mut handover = stream.take_handover().await.unwrap();
            handover.unique_name = Some(UNIQUE_NAME.try_into().unwrap());
            let left = unread(&handover);
            let next_serial = handover.next_serial;
            let guid = handover.server_guid.clone();

            let handover = through_a_record(handover, 3);

            assert!(
                matches!(handover.socket, HandoverSocket::UnixStream(_)),
                "a unix socket was restored as {:?}",
                handover.socket,
            );
            assert_eq!(handover.server_guid, guid);
            assert_eq!(handover.unique_name.as_ref().unwrap().as_str(), UNIQUE_NAME);
            assert_eq!(unread(&handover), left);
            let inodes: Vec<_> = handover
                .fds()
                .into_iter()
                .skip(1)
                .map(|fd| inode(&fd))
                .collect();
            assert_eq!(inodes, pipes.each_ref().map(inode));
            assert!(handover.unix_fd_passing);
            assert!(handover.p2p);
            assert_eq!(handover.next_serial, next_serial);
            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            assert_eq!(
                Connection::from(&stream).unique_name().unwrap().as_str(),
                UNIQUE_NAME
            );
            (&peer).write_all(&msgs[1].data()[20..]).unwrap();
            for (sent, pipe) in msgs.iter().zip(&pipes) {
                let received = stream.next().await.unwrap().unwrap();
                assert_eq!(&received.data()[..], &sent.data()[..]);
                let inodes: Vec<_> = received.data().fds().iter().map(inode).collect();
                assert_eq!(inodes, [inode(pipe)]);
            }
        });
    }

    /// The hand-over of a connection to a bus over a TCP socket, with nothing left unread and no
    /// passing of file descriptors, goes through its record too.
    #[test]
    fn a_tcp_hand_over_goes_through_its_record() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let address = socket.local_addr().unwrap();
        let mut handover = handover(HandoverSocket::TcpStream(socket), false);
        handover.unique_name = None;
        handover.next_serial = NonZeroU32::new(77).unwrap();
        let guid = handover.server_guid.clone();

        let handover = through_a_record(handover, 0);

        match &handover.socket {
            HandoverSocket::TcpStream(socket) => assert_eq!(socket.local_addr().unwrap(), address),
            socket => panic!("a TCP socket was restored as {socket:?}"),
        }
        assert_eq!(handover.fds().len(), 1);
        assert_eq!(handover.server_guid, guid);
        assert!(handover.unique_name.is_none());
        assert_eq!(handover.unread_len(), 0);
        assert_eq!(handover.unwritten_len(), 0);
        assert!(!handover.unix_fd_passing);
        assert!(!handover.p2p);
        assert_eq!(handover.next_serial.get(), 77);
    }

    /// A record restores from anywhere in memory, at any address, as it was saved: saved again,
    /// it is the same, to the byte, with its file descriptors in the same order. It is a multiple
    /// of 8 long.
    #[test]
    fn a_record_restores_from_anywhere_in_memory() {
        let (handover, _peer) = every_part();
        let (record, _fds) = saved(&handover);
        assert_eq!(record.len() % 8, 0, "{} bytes of record", record.len());
        let inodes: Vec<_> = handover.fds().into_iter().map(|fd| inode(&fd)).collect();

        let mut handover = handover;
        for at in [1, 2, 3, 4, 5, 6, 7, 8, 13] {
            handover = through_a_record(handover, at);

            assert_eq!(saved(&handover).0, record, "at {at}");
            let restored: Vec<_> = handover.fds().into_iter().map(|fd| inode(&fd)).collect();
            assert_eq!(restored, inodes, "at {at}");
        }
        assert_eq!(handover.queued.len(), 2);
        assert_eq!(handover.tail.len(), 10);
        assert_eq!(handover.unwritten.rest().len(), 15);
        assert_eq!(handover.unwritten.kept.len(), 2);
    }

    /// A record of a later major version of the format, or one that needs a feature of the format
    /// that this version of zbus doesn't know, as a later version may save, is refused as one that
    /// it can't read, while a record of a major version of 0, which there is none of, is not a
    /// record.
    #[test]
    fn a_record_of_a_later_format_is_refused() {
        // A later major version, and the first feature that this version doesn't know.
        let unknown = (KNOWN_FEATURES + 1).to_le_bytes();
        for (at, value) in [(8, &(MAJOR + 1).to_le_bytes()[..]), (12, &unknown[..])] {
            let (record, fds) =
                changed(|record| record[at..at + value.len()].copy_from_slice(value));

            let restored = Handover::restore(&record, fds);

            assert!(matches!(restored, Err(Error::Unsupported)), "{restored:?}");
        }
        let (record, fds) = changed(|record| record[8..10].copy_from_slice(&[0, 0]));
        assert_invalid_data(Handover::restore(&record, fds));
    }

    /// The record of a hand-over tells who had each of its messages if anyone had one of them, and
    /// the hand-over that it restores has them as they were had. A record of messages that nobody
    /// had needs no feature of the format, and is as long as before, so that a version of zbus
    /// that knows nothing of who had a message restores it. A record that tells of someone that
    /// this version doesn't know, or that has anything but zeros after what it tells, is not one.
    #[test]
    fn a_record_tells_who_had_its_messages() {
        let (mut handover, _peer) = every_part();
        let (plain, _) = saved(&handover);
        assert_eq!(plain[12..16], [0; 4], "the record needs a feature");
        let had = [Had::SERVER, Had::STREAM];
        for ((_, slot), had) in handover.queued.iter_mut().zip(had) {
            *slot = had;
        }

        let (record, fds) = saved(&handover);

        assert_eq!(record[12..16], HAD.to_le_bytes());
        assert_eq!(record.len(), plain.len() + 8);
        let restored = Handover::restore(&record, fds).unwrap();
        let restored_had: Vec<_> = restored.queued.iter().map(|(_, had)| *had).collect();
        assert_eq!(restored_had, had);
        assert_eq!(saved(&restored).0, record);

        // Who had the messages comes after the table, of two queued messages and two left to
        // write: a byte for each queued message, then zeros.
        let header_len = usize::from(u16::from_le_bytes([record[10], record[11]]));
        let told = header_len + 4 * 8;
        for (at, value) in [(told, 4), (told + 2, 1)] {
            let mut record = record.clone();
            record[at] = value;
            assert_invalid_data(Handover::restore(&record, duplicates(&handover)));
        }
    }

    /// The record of a hand-over holds the states of the interfaces of its connection, after all
    /// else, and the hand-over that it restores has them as they were saved. The record of a
    /// connection whose interfaces have none is as it was before states: here, it needs no feature
    /// of the format, and is as long, so that a version of zbus that knows nothing of states
    /// restores it. A record whose states are not as `save` copies them is not one.
    #[test]
    fn a_record_holds_the_states_of_the_interfaces() {
        let (mut handover, _peer) = every_part();
        let (plain, _) = saved(&handover);
        assert_eq!(plain[12..16], [0; 4], "the record needs a feature");
        handover.states = states();

        let (record, fds) = saved(&handover);

        assert_eq!(record[12..16], STATES.to_le_bytes());
        // The count of the two states, the table of their lengths, the 36 and 23 bytes of them,
        // and zeros up to a multiple of 8.
        assert_eq!(record.len(), plain.len() + 8 + 2 * 16 + 64);
        let restored = Handover::restore(&record, fds).unwrap();
        assert_eq!(restored.states, handover.states);
        assert_eq!(saved(&restored).0, record);

        let refused = |what: &str, record: &[u8]| {
            let restored = Handover::restore(record, duplicates(&handover));

            let Err(Error::InputOutput(e)) = &restored else {
                panic!("a record with a wrong {what} was restored: {restored:?}");
            };
            assert_eq!(e.kind(), ErrorKind::InvalidData, "{what}: {e}");
        };
        // The states come where the record would end without them, and their strings after their
        // count and the table of their lengths.
        let at = plain.len();
        let strings = at + 8 + 2 * 16;
        let fields: [(&str, usize, &[u8]); 9] = [
            ("count, as none", at, &0u32.to_le_bytes()),
            ("count, as fewer", at, &1u32.to_le_bytes()),
            ("count, as more", at, &3u32.to_le_bytes()),
            ("reserved field", at + 4, &1u32.to_le_bytes()),
            ("length of a state", at + 8 + 12, &u32::MAX.to_le_bytes()),
            ("path", strings, b"x"),
            ("path, as UTF-8", strings, &[0xff]),
            ("interface", strings + 14, b"0"),
            ("signature", strings + 14 + 13, b"z"),
        ];
        for (what, at, value) in fields {
            let mut record = record.clone();
            record[at..at + value.len()].copy_from_slice(value);
            refused(what, &record);
        }
        let mut padding = record.clone();
        *padding.last_mut().unwrap() = 1;
        refused("padding", &padding);
        // A record that needs the feature, with no states, and one with states that doesn't.
        let mut without_states = plain.clone();
        without_states[12..16].copy_from_slice(&STATES.to_le_bytes());
        refused("feature, as needed", &without_states);
        let mut without_feature = record.clone();
        without_feature[12..16].copy_from_slice(&[0; 4]);
        refused("feature, as not needed", &without_feature);
    }

    /// The record of a hand-over of a connection to a bus holds the match rules that its streams
    /// hold, after what was left to write, and the hand-over that it restores has them as they
    /// were, whatever they hold: arguments out of order, values with an apostrophe or a comma in
    /// them, and every kind of condition. The record of a connection that holds none is as it was
    /// before rules: here, it needs no feature of the format, and is as long. A record whose rules
    /// are not as `save` copies them is not one, and neither is that of a peer-to-peer connection
    /// with rules.
    #[test]
    fn a_record_holds_the_match_rules_of_the_streams() {
        let (mut handover, _peer) = every_part();
        handover.p2p = false;
        let (plain, _) = saved(&handover);
        assert_eq!(plain[12..16], [0; 4], "the record needs a feature");
        handover.rules = held_rules();

        let (record, fds) = saved(&handover);

        assert_eq!(record[12..16], RULES.to_le_bytes());
        let strings: Vec<String> = handover.rules.iter().map(|r| r.rule.to_string()).collect();
        let lens: usize = strings.iter().map(String::len).sum();
        // The count of the two rules, the table of their lengths, times and room, the rules, and
        // zeros up to a multiple of 8.
        assert_eq!(
            record.len(),
            plain.len() + (8 + 2 * 12 + lens).next_multiple_of(8)
        );
        let restored = Handover::restore(&record, fds).unwrap();
        assert_eq!(restored.rules, handover.rules);
        assert_eq!(saved(&restored).0, record);
        // So does one with an odd count of rules, whose table is no multiple of 8 bytes long.
        let both = std::mem::take(&mut handover.rules);
        for held in &both {
            handover.rules = vec![held.clone()];
            let (record, fds) = saved(&handover);
            assert_eq!(
                Handover::restore(&record, fds).unwrap().rules,
                handover.rules
            );
        }
        handover.rules = both;

        // The record of the same hand-over, with a rule that comes twice.
        let twice = {
            let (mut twice, _peer) = every_part();
            twice.p2p = false;
            twice.rules = held_rules();
            let mut again = twice.rules[0].clone();
            again.times = 1;
            twice.rules.push(again);

            saved(&twice).0
        };
        let refused = |what: &str, record: &[u8]| {
            let restored = Handover::restore(record, duplicates(&handover));

            let Err(Error::InputOutput(e)) = &restored else {
                panic!("a record with a wrong {what} was restored: {restored:?}");
            };
            assert_eq!(e.kind(), ErrorKind::InvalidData, "{what}: {e}");
        };
        // The rules come where the record would end without them, and their strings after their
        // count and their table.
        let at = plain.len();
        let rules = at + 8 + 2 * 12;
        let fields: [(&str, usize, &[u8]); 9] = [
            ("count, as none", at, &0u32.to_le_bytes()),
            ("count, as fewer", at, &1u32.to_le_bytes()),
            ("count, as more", at, &3u32.to_le_bytes()),
            ("reserved field", at + 4, &1u32.to_le_bytes()),
            ("length of a rule", at + 8, &u32::MAX.to_le_bytes()),
            ("times", at + 8 + 4, &0u32.to_le_bytes()),
            ("room", at + 8 + 8, &0u32.to_le_bytes()),
            ("rule", rules, b"x"),
            ("rule, as UTF-8", rules, &[0xff]),
        ];
        for (what, at, value) in fields {
            let mut record = record.clone();
            record[at..at + value.len()].copy_from_slice(value);
            refused(what, &record);
        }
        // A record that needs the feature, with no rules, and one with rules that doesn't.
        let mut without_rules = plain.clone();
        without_rules[12..16].copy_from_slice(&RULES.to_le_bytes());
        refused("feature, as needed", &without_rules);
        let mut without_feature = record.clone();
        without_feature[12..16].copy_from_slice(&[0; 4]);
        refused("feature, as not needed", &without_feature);
        // The flags of the record.
        let mut p2p = record.clone();
        p2p[25] |= P2P;
        refused("kind of connection", &p2p);
        refused("rule, as twice", &twice);
    }

    /// The record of a hand-over holds the well-known names of its connection, after all else, and
    /// the hand-over that it restores has them as they were, with their flags, and the status of
    /// each. The record of a connection that has none is as it was before names: here, it needs no
    /// feature of the format but that of the rules, and is as long. A record whose names are not as
    /// `save` copies them is not one, and neither is that of a connection to a bus that lacks a
    /// rule that one of its names is watched through, nor that of a connection that waits in the
    /// queue of a name that it asked not to queue for, nor that of a peer-to-peer connection that
    /// waits in the queue of a name, which such a connection has to itself.
    #[test]
    fn a_record_holds_the_well_known_names() {
        let (mut handover, _peer) = every_part();
        handover.p2p = false;
        handover.rules = rules_of(&held_names());
        let (plain, _) = saved(&handover);
        assert_eq!(plain[12..16], RULES.to_le_bytes());
        handover.names = held_names();

        let (record, fds) = saved(&handover);

        assert_eq!(record[12..16], (RULES | NAMES).to_le_bytes());
        // The count of the two names, the table of their lengths, flags and statuses, the 14 and
        // 15 bytes of the names, and zeros up to a multiple of 8.
        assert_eq!(record.len(), plain.len() + 64);
        let restored = Handover::restore(&record, fds).unwrap();
        assert_eq!(restored.names, handover.names);
        assert_eq!(saved(&restored).0, record);
        // A name that the bus put the connection back in the queue of, as it can one that the
        // connection requested without `DO_NOT_QUEUE`, and that lets another connection take it.
        {
            let (mut requeued, _peer) = every_part();
            requeued.p2p = false;
            requeued.names = held_names();
            requeued.names[0].status = NameStatus::Requeued;
            requeued.rules = rules_of(&requeued.names);
            let (record, fds) = saved(&requeued);
            let restored = Handover::restore(&record, fds).unwrap();
            assert_eq!(restored.names, requeued.names);
        }
        // A name that the connection owns and lets no other connection take, which it watches
        // through no rule, though it requested the name without `DO_NOT_QUEUE`.
        {
            let (mut kept, _peer) = every_part();
            kept.p2p = false;
            kept.names = vec![HeldName {
                name: WellKnownName::from_static_str_unchecked("org.zbus.Kept"),
                flags: RequestNameFlags::empty(),
                status: NameStatus::Owner,
            }];
            let (record, fds) = saved(&kept);
            assert_eq!(Handover::restore(&record, fds).unwrap().names, kept.names);
        }
        // A peer-to-peer connection owns its names, which it watches through no rule.
        {
            let (mut p2p, _peer) = every_part();
            p2p.names = held_names();
            p2p.names.retain(|held| held.status == NameStatus::Owner);
            let (record, fds) = saved(&p2p);
            assert_eq!(Handover::restore(&record, fds).unwrap().names, p2p.names);
        }

        // Records of the same hand-over, with a name that comes twice, and with a rule that a name
        // is watched through left out.
        let with = |change: fn(&mut Handover)| {
            let (mut with, _peer) = every_part();
            with.p2p = false;
            with.rules = rules_of(&held_names());
            with.names = held_names();
            change(&mut with);

            saved(&with).0
        };
        let twice = with(|handover| handover.names.push(handover.names[0].clone()));
        let unwatched = with(|handover| {
            handover.rules.pop();
        });
        let queued_without_queueing = with(|handover| {
            handover.names[1].flags |= RequestNameFlags::DO_NOT_QUEUE;
        });
        let refused = |what: &str, record: &[u8]| {
            let restored = Handover::restore(record, duplicates(&handover));

            let Err(Error::InputOutput(e)) = &restored else {
                panic!("a record with a wrong {what} was restored: {restored:?}");
            };
            assert_eq!(e.kind(), ErrorKind::InvalidData, "{what}: {e}");
        };
        // The names come where the record would end without them, and their strings after their
        // count and their table.
        let at = plain.len();
        let names = at + 8 + 2 * 12;
        let fields: [(&str, usize, &[u8]); 10] = [
            ("count, as none", at, &0u32.to_le_bytes()),
            ("count, as fewer", at, &1u32.to_le_bytes()),
            ("count, as more", at, &3u32.to_le_bytes()),
            ("reserved field", at + 4, &1u32.to_le_bytes()),
            ("length of a name", at + 8, &u32::MAX.to_le_bytes()),
            ("flags", at + 8 + 4, &8u32.to_le_bytes()),
            ("status", at + 8 + 8, &3u32.to_le_bytes()),
            ("name", names, b"0"),
            ("name, as UTF-8", names, &[0xff]),
            ("padding", record.len() - 1, &[1]),
        ];
        for (what, at, value) in fields {
            let mut record = record.clone();
            record[at..at + value.len()].copy_from_slice(value);
            refused(what, &record);
        }
        // A record that needs the feature, with no names, and one with names that doesn't.
        let mut without_names = plain.clone();
        without_names[12..16].copy_from_slice(&(RULES | NAMES).to_le_bytes());
        refused("feature, as needed", &without_names);
        let mut without_feature = record.clone();
        without_feature[12..16].copy_from_slice(&RULES.to_le_bytes());
        refused("feature, as not needed", &without_feature);
        refused("name, as twice", &twice);
        refused("rules, as without one of a name", &unwatched);
        refused(
            "status, as queued without queueing",
            &queued_without_queueing,
        );
        // The flags of the record, which a record of a peer-to-peer connection with rules fails on
        // first, and one without them on the name that it waits in the queue of.
        let mut p2p = record.clone();
        p2p[25] |= P2P;
        refused("kind of connection", &p2p);
        let (mut queued, _peer) = every_part();
        queued.names = held_names();
        refused("status, as peer-to-peer", &saved(&queued).0);
    }

    /// A record that a later minor version of the format saved, with more fields at the end of its
    /// header, and with flags and a byte of the header that this version doesn't know set, is
    /// restored as one without them.
    #[test]
    fn a_record_with_more_in_its_header_is_restored() {
        let (handover, _peer) = every_part();
        let (record, fds) = saved(&handover);
        let header_len = usize::from(u16::from_le_bytes([record[10], record[11]]));
        let mut later = record[..header_len].to_vec();
        later.extend_from_slice(b"12345678");
        later.extend_from_slice(&record[header_len..]);
        later[10..12].copy_from_slice(&(header_len as u16 + 8).to_le_bytes());
        later[16..24].copy_from_slice(&(record.len() as u64 + 8).to_le_bytes());
        later[25] |= 0x80;
        later[27] = 0xff;

        let restored = Handover::restore(&later, fds).unwrap();

        assert_eq!(saved(&restored).0, record);
    }

    /// Bytes that are not a record that `save` copied, or that come with more or fewer file
    /// descriptors than they count, are refused.
    #[test]
    fn what_is_not_a_record_is_refused() {
        let (handover, _peer) = every_part();
        let (record, _) = saved(&handover);
        let header_len = usize::from(u16::from_le_bytes([record[10], record[11]]));
        // The table, of two queued messages and two left to write, then the bytes read.
        let inbound = header_len + 4 * 8;
        let refused = |what: &str, (record, fds): (Vec<u8>, Vec<OwnedFd>)| {
            let restored = Handover::restore(&record, fds);

            let Err(Error::InputOutput(e)) = &restored else {
                panic!("a record with a wrong {what} was restored: {restored:?}");
            };
            assert_eq!(e.kind(), ErrorKind::InvalidData, "{what}: {e}");
        };
        // Fields, as where they are and a value that the record of `every_part` can't have there.
        let fields: [(&str, usize, &[u8]); 15] = [
            ("magic", 0, b"zbus-hoW"),
            ("odd header", 10, &(header_len as u16 - 4).to_le_bytes()),
            ("short header", 10, &(NAME as u16).to_le_bytes()),
            ("record length", 16, &1u64.to_le_bytes()),
            ("kind", 24, &[2]),
            ("serial", 28, &0u32.to_le_bytes()),
            ("descriptors", 32, &99u32.to_le_bytes()),
            ("tail descriptors", 40, &0u32.to_le_bytes()),
            ("inbound length", 48, &8u64.to_le_bytes()),
            ("rest length", 64, &u64::MAX.to_le_bytes()),
            ("GUID", 72, b"not hex!"),
            ("unique name", NAME, b"org"),
            ("message length", header_len, &17u32.to_le_bytes()),
            ("message descriptors", header_len + 4, &0u32.to_le_bytes()),
            ("message", inbound, b"X"),
        ];
        for (what, at, value) in fields {
            refused(
                what,
                changed(|record| record[at..at + value.len()].copy_from_slice(value)),
            );
        }
        let lengths: [(&str, Change); 5] = [
            ("padding", |record| *record.last_mut().unwrap() = 1),
            ("length, as longer", |record| {
                record.extend_from_slice(&[0; 8])
            }),
            ("length, as shorter", |record| {
                record.truncate(record.len() - 8)
            }),
            ("length, as a header only", |record| record.truncate(NAME)),
            ("length, as nothing", Vec::clear),
        ];
        for (what, change) in lengths {
            refused(what, changed(change));
        }

        let (record, mut fds) = changed(|_| ());
        fds.push(pipe());
        assert_invalid_data(Handover::restore(&record, fds));
        let (record, mut fds) = changed(|_| ());
        fds.pop();
        assert_invalid_data(Handover::restore(&record, fds));
    }

    /// The record of a hand-over is copied into memory that is exactly as long as it, and none
    /// is written otherwise.
    #[test]
    fn a_record_is_saved_only_into_memory_exactly_as_long_as_it() {
        let (handover, _peer) = every_part();
        let len = handover.saved_len().unwrap();

        for len in [len - 1, len + 1, 0] {
            let mut memory = vec![0xa5; len];

            let saved = handover.save(&mut memory);

            let Err(zoter::Error::Io(e)) = &saved else {
                panic!("a record was saved into {len} bytes: {saved:?}");
            };
            assert_eq!(e.kind(), ErrorKind::InvalidInput, "{e}");
            assert!(
                memory.iter().all(|byte| *byte == 0xa5),
                "the save wrote some"
            );
        }
    }

    /// The hand-over of a connection over a socket of your own, such as a channel, has no record
    /// and no file descriptors to pass on.
    #[test]
    fn a_socket_of_your_own_has_no_record() {
        let (ours, _theirs) = Channel::pair();
        let mut handover = handover(HandoverSocket::Socket(ours.into()), true);
        handover.queued = nobody_had(&[with_fd(1)]);

        let saved = handover.save(&mut []);

        let Err(zoter::Error::Io(e)) = saved else {
            panic!("a record of a socket of your own was saved");
        };
        assert_eq!(e.kind(), ErrorKind::Unsupported, "{e}");
        assert_eq!(handover.saved_len(), None);
        assert!(handover.fds().is_empty());
    }

    /// A hand-over shows how much it holds rather than what, and can go to another thread.
    #[test]
    fn a_hand_over_shows_how_much_it_holds() {
        fn sendable<T>(_: &T)
        where
            T: Send + Sync,
        {
        }

        let (ours, _theirs) = UnixStream::pair().unwrap();
        let mut handover = handover(HandoverSocket::UnixStream(ours), true);
        handover.tail = vec![b'#'; 10 * 1024];

        let shown = format!("{handover:?}");

        assert!(shown.contains("unread_len: 10240"), "{shown}");
        assert!(!shown.contains("35, 35"), "{shown}");
        sendable(&handover);
    }

    /// Hands over a connection that yielded a whole message, and read `cut` up to `at`, checks what
    /// it handed over, and takes it over. Gives how much room the bytes that it handed over had.
    async fn hand_over_in_the_middle_of(runtime: &Runtime, cut: &Message, at: usize) -> usize {
        let (mut stream, peer, probe) = served(runtime).await;
        let conn = Connection::from(&stream);
        let (whole, last) = (signal(1), signal(3));

        let mut sent = whole.data().to_vec();
        sent.extend_from_slice(&cut.data()[..at]);
        (&peer).write_all(&sent).unwrap();
        let received = stream.next().await.unwrap().unwrap();
        assert_eq!(&received.data()[..], &whole.data()[..]);
        // The reader waits for the rest of the message.
        wait_until(|| unread_len(&probe) == 0);

        let handover = stream.take_handover().await.unwrap();

        assert!(
            conn.is_closed(),
            "the connection is open after its hand-over"
        );
        assert_eq!(unread(&handover), &cut.data()[..at]);
        assert!(handover.queued.is_empty());
        assert_eq!(handover.fds().len(), 1);
        assert_eq!(&handover.server_guid, conn.server_guid());
        assert_eq!(handover.unique_name.as_ref(), conn.unique_name());
        assert!(handover.unix_fd_passing);
        assert!(handover.p2p);
        assert!(handover.next_serial > last.primary_header().serial_num());
        assert!(
            matches!(handover.socket, HandoverSocket::UnixStream(_)),
            "a unix socket was handed over as {:?}",
            handover.socket,
        );
        let room = handover.tail.capacity();
        let guid = handover.server_guid.clone();
        // The connection that takes over has nothing to do with the one that was handed over.
        drop(conn);
        let mut stream = Builder::handover(handover)
            .on_runtime(runtime)
            .build_message_stream()
            .await
            .unwrap();
        let conn = Connection::from(&stream);
        assert_eq!(conn.server_guid(), &guid);
        assert!(
            conn.inner.cap_unix_fd,
            "the connection that took over can't pass file descriptors",
        );

        // The peer goes on where it was.
        let mut rest = cut.data()[at..].to_vec();
        rest.extend_from_slice(&last.data()[..]);
        (&peer).write_all(&rest).unwrap();

        for sent in [cut, &last] {
            let received = stream.next().await.unwrap().unwrap();
            assert_eq!(&received.data()[..], &sent.data()[..]);
        }

        // The connection that took over is handed over in turn, in the middle of a message too.
        (&peer).write_all(&cut.data()[..at]).unwrap();
        wait_until(|| unread_len(&probe) == 0);
        let handover = stream.take_handover().await.unwrap();
        assert_eq!(unread(&handover), &cut.data()[..at]);
        assert!(
            matches!(handover.socket, HandoverSocket::UnixStream(_)),
            "a unix socket was handed over again as {:?}",
            handover.socket,
        );

        room
    }

    /// The halves of `socket`, registered on `runtime`, of which the read half only receives
    /// bytes, and says that it can take out what it read as `can_take_unread` says.
    fn recvmsg_only(runtime: &Runtime, socket: UnixStream, can_take_unread: bool) -> BoxedSplit {
        let socket = Arc::new(registered(runtime, socket, UnixOps).unwrap());
        let read = RecvmsgOnly {
            socket: socket.clone(),
            can_take_unread,
        };

        Split::new(Box::new(read), Box::new(socket) as Box<dyn WriteHalf>)
    }

    /// A read half that only receives bytes, and leaves everything else to the defaults of
    /// `ReadHalf`, but for whether it can take out what it read.
    #[derive(Debug)]
    struct RecvmsgOnly {
        socket: Arc<RegisteredIo<UnixOps>>,
        can_take_unread: bool,
    }

    #[async_trait::async_trait]
    impl ReadHalf for RecvmsgOnly {
        async fn recvmsg(&mut self, buffer: &mut [u8]) -> RecvmsgResult {
            self.socket.recv(buffer).await
        }

        // Whether it says so is up to the test. It could, as the default `receive_message` keeps
        // all that it reads in what it is given, and a receipt that is dropped loses nothing.
        fn can_take_unread(&self) -> bool {
            self.can_take_unread
        }
    }

    /// The stream of the server end of a peer-to-peer connection over a unix socket pair, on
    /// `runtime`, and the other end of the pair, through which the test plays the client. Also a
    /// descriptor of the server's end of the pair, which tells how much of what the client sent
    /// the connection is yet to read.
    async fn served(runtime: &Runtime) -> (MessageStream, UnixStream, UnixStream) {
        let (client, server) = UnixStream::pair().unwrap();
        let probe = server.try_clone().unwrap();
        // The client's side of the handshake, all at once, which the server takes as it comes.
        let id = hex::encode(crate::process::geteuid().to_string());
        let commands = format!("\0AUTH EXTERNAL {id}\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n");
        (&client).write_all(commands.as_bytes()).unwrap();
        let guid = Guid::generate();

        let stream = Builder::unix_stream(server)
            .server(&guid)
            .p2p()
            .on_runtime(runtime)
            .build_message_stream()
            .await
            .unwrap();

        let answer = format!("OK {guid}\r\nAGREE_UNIX_FD\r\n");
        let mut answered = vec![0; answer.len()];
        (&client).read_exact(&mut answered).unwrap();
        assert_eq!(answered, answer.as_bytes());

        (stream, client, probe)
    }

    /// The stream of a connection over one end of a unix socket pair, on `runtime`, with no
    /// handshake, and the other end of the pair, through which the test plays its peer.
    async fn over_a_socket_pair(runtime: &Runtime) -> (MessageStream, UnixStream) {
        let (peer, theirs) = UnixStream::pair().unwrap();
        let socket = registered(runtime, theirs, UnixOps).unwrap();
        let stream = Builder::authenticated_socket(socket, Guid::generate())
            .on_runtime(runtime)
            .p2p()
            .build_message_stream()
            .await
            .unwrap();

        (stream, peer)
    }

    /// As `over_a_socket_pair`, but through a write half of your own that only sends bytes, and
    /// can't resume writes, so that a send that is cut off midway can leave part of a message in
    /// the socket.
    async fn over_a_socket_pair_of_your_own(runtime: &Runtime) -> (MessageStream, UnixStream) {
        let (peer, theirs) = UnixStream::pair().unwrap();
        let socket = Arc::new(registered(runtime, theirs, UnixOps).unwrap());
        let split = Split::new(
            Box::new(Reader::new(socket.clone())) as Box<dyn ReadHalf>,
            Box::new(SendmsgOnly(socket)) as Box<dyn WriteHalf>,
        );
        let stream = Builder::authenticated_socket(split, Guid::generate())
            .on_runtime(runtime)
            .p2p()
            .build_message_stream()
            .await
            .unwrap();

        (stream, peer)
    }

    /// A write half that only sends bytes, and leaves everything else to the defaults of
    /// `WriteHalf`, which can't resume writes.
    #[derive(Debug)]
    struct SendmsgOnly(Arc<RegisteredIo<UnixOps>>);

    #[async_trait::async_trait]
    impl WriteHalf for SendmsgOnly {
        async fn sendmsg(&mut self, buffer: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
            WriteHalf::sendmsg(&mut self.0, buffer, fds).await
        }

        async fn close(&mut self) -> io::Result<()> {
            WriteHalf::close(&mut self.0).await
        }

        fn can_pass_unix_fd(&self) -> bool {
            true
        }
    }

    /// Has `peer` send two signals to the connection of `conn`, and waits for them to be queued
    /// on its streams. Gives their bytes.
    fn queue_two(conn: &Connection, peer: &UnixStream) -> Vec<u8> {
        let queued: Vec<u8> = [signal(1), signal(2)]
            .iter()
            .flat_map(|msg| msg.data().to_vec())
            .collect();
        (&*peer).write_all(&queued).unwrap();
        wait_until(|| conn.inner.msg_receiver.len() == 2);

        queued
    }

    /// A hand-over of a connection over `socket`, with nothing left unread or unwritten: a
    /// peer-to-peer one if `p2p` says so, and otherwise one to a bus, whose unique name is
    /// `UNIQUE_NAME`.
    fn handover(socket: HandoverSocket, p2p: bool) -> Handover {
        Handover {
            socket,
            server_guid: Guid::generate().into(),
            unique_name: (!p2p).then(|| UNIQUE_NAME.try_into().unwrap()),
            unix_fd_passing: false,
            p2p,
            next_serial: NonZeroU32::MIN,
            queued: vec![],
            tail: vec![],
            tail_fds: vec![],
            unwritten: Unwritten::default(),
            rules: vec![],
            states: vec![],
            names: vec![],
        }
    }

    /// A hand-over of a peer-to-peer connection over one end of a new unix socket pair, and the
    /// other end, with some of everything: a unique name, the passing of file descriptors, two
    /// messages queued, the first of which carries a descriptor, the start of a third read after
    /// them, with a descriptor that came with it, and, left to write, the last 15 bytes of a
    /// message that a write ended in the middle of, then two more, the first of which carries a
    /// descriptor.
    fn every_part() -> (Handover, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut handover = handover(HandoverSocket::UnixStream(ours), true);
        handover.unique_name = Some(UNIQUE_NAME.try_into().unwrap());
        handover.unix_fd_passing = true;
        handover.next_serial = NonZeroU32::new(42).unwrap();
        handover.queued = nobody_had(&[with_fd(1), signal(2)]);
        handover.tail = with_fd(3).data()[..10].to_vec();
        handover.tail_fds = vec![pipe()];
        let cut = signal(4);
        let written = cut.data().len() - 15;
        handover.unwritten = Unwritten {
            cut: Some((cut.data().clone(), written)),
            kept: VecDeque::from([with_fd(5), signal(6)]),
        };

        (handover, theirs)
    }

    /// The states of two interfaces, as a connection saved them: a count, of an interface at
    /// `PATH`, and a string, of one at the root.
    fn states() -> Vec<SavedState> {
        let data = |bytes| Data::new(bytes, Context::new(LE, 0));

        vec![
            SavedState {
                path: PATH.try_into().unwrap(),
                interface: INTERFACE.try_into().unwrap(),
                signature: "t".to_string(),
                data: data(42u64.to_le_bytes().to_vec()),
            },
            SavedState {
                path: "/".try_into().unwrap(),
                interface: "org.zbus.Other".try_into().unwrap(),
                signature: "s".to_string(),
                data: data([&2u32.to_le_bytes()[..], b"hi\0"].concat()),
            },
        ]
    }

    /// Two match rules that the streams of a connection to a bus hold, with all sorts of
    /// conditions and values in them.
    fn held_rules() -> Vec<HeldRule> {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(":1.7")
            .interface("org.zbus.Test")
            .member("Test")
            .path_namespace("/org/zbus")
            .arg(2, "it's, as it is")
            .arg(0, "'")
            .arg_path(1, "/org")
            .build()
            .unwrap();
        let other = MatchRule::builder()
            .arg0ns("org.zbus")
            .destination(UNIQUE_NAME)
            .eavesdrop(true)
            .build()
            .unwrap();

        vec![
            HeldRule {
                rule: rule.into(),
                times: 2,
                capacity: NonZeroUsize::new(8).unwrap(),
            },
            HeldRule {
                rule: other.into(),
                times: 1,
                capacity: DEFAULT_MAX_QUEUED,
            },
        ]
    }

    /// The match rules that a connection to a bus watches `names` through: those of each whose
    /// status a signal can change, that of its `NameAcquired` signals, unless the connection asked
    /// not to queue for it, and that of its `NameLost` signals, where the connection lets another
    /// connection take it.
    fn rules_of(names: &[HeldName]) -> Vec<HeldRule> {
        names
            .iter()
            .filter(|held| held.status.can_change(held.flags))
            .flat_map(|held| {
                let acquired = (!held.flags.contains(RequestNameFlags::DO_NOT_QUEUE))
                    .then_some("NameAcquired");
                let lost = held
                    .flags
                    .contains(RequestNameFlags::ALLOW_REPLACEMENT)
                    .then_some("NameLost");

                acquired.into_iter().chain(lost).map(|member| HeldRule {
                    rule: name_rule(member, &held.name),
                    times: 1,
                    capacity: DEFAULT_MAX_QUEUED,
                })
            })
            .collect()
    }

    /// Two well-known names that a connection to a bus has: one that it owns, and lets another
    /// connection take, and one that it waits in the queue of.
    fn held_names() -> Vec<HeldName> {
        vec![
            HeldName {
                name: WellKnownName::from_static_str_unchecked("org.zbus.Owned"),
                flags: RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::REPLACE_EXISTING,
                status: NameStatus::Owner,
            },
            HeldName {
                name: WellKnownName::from_static_str_unchecked("org.zbus.Queued"),
                flags: RequestNameFlags::empty(),
                status: NameStatus::Queued,
            },
        ]
    }

    /// `handover`, passed on through its record, which `save` copies into memory `at` bytes into
    /// a buffer, and its file descriptors, duplicated, as passing them on does: what `restore`
    /// gives back of them.
    fn through_a_record<H>(handover: H, at: usize) -> H
    where
        H: Save + Restore<Error = Error>,
    {
        let len = handover
            .saved_len()
            .expect("the hand-over of a socket that zbus drives");
        assert_eq!(len % 8, 0, "{len} bytes of record");
        let mut memory = vec![0xa5; at + len + 7];
        handover.save(&mut memory[at..][..len]).unwrap();
        let fds = duplicates(&handover);
        drop(handover);

        H::restore(&memory[at..][..len], fds).unwrap()
    }

    /// `items`, handed over through the store of a fake service manager with no state, as the
    /// next instance of the service takes them over, if anything was stored.
    fn through_the_store<T>(items: impl IntoIterator<Item = (u64, T)>) -> Option<Restored>
    where
        T: Save,
    {
        let manager = Manager::new().unwrap();
        store_of(&manager).hand_over(&[][..], items).unwrap();

        taken_over(&manager)
    }

    /// What the next instance of the service that `manager` runs takes over, if anything was
    /// stored.
    fn taken_over(manager: &Manager) -> Option<Restored> {
        let mut passed = manager.passed().unwrap();

        store_of(manager).take_over(&mut passed).unwrap()
    }

    /// The store of the service that `manager` runs, under the key of the tests.
    fn store_of(manager: &Manager) -> Store {
        zoter::testing::store(manager.notify_socket(), "test", manager.store_max()).unwrap()
    }

    /// The builder of the next instance of a peer-to-peer service, which goes on from `restored`.
    /// Where it connects afresh, it does so as the client of a peer that is gone, which fails.
    fn next_instance(restored: Option<Restored>) -> Builder<'static> {
        let (gone, _) = UnixStream::pair().unwrap();

        Builder::unix_stream(gone).p2p().take_over(restored)
    }

    /// The record of `handover`, and duplicates of its file descriptors.
    fn saved<H>(handover: &H) -> (Vec<u8>, Vec<OwnedFd>)
    where
        H: Save,
    {
        let mut record = vec![0; handover.saved_len().unwrap()];
        handover.save(&mut record).unwrap();

        (record, duplicates(handover))
    }

    /// The record of the hand-over of [`every_part`], changed by `change`, and duplicates of its
    /// file descriptors.
    fn changed(change: impl Fn(&mut Vec<u8>)) -> (Vec<u8>, Vec<OwnedFd>) {
        let (handover, _peer) = every_part();
        let (mut record, fds) = saved(&handover);
        change(&mut record);

        (record, fds)
    }

    /// A change to the bytes of a record.
    type Change = fn(&mut Vec<u8>);

    /// Duplicates of the file descriptors of `handover`, as passing them on makes.
    fn duplicates<H>(handover: &H) -> Vec<OwnedFd>
    where
        H: Save,
    {
        handover
            .fds()
            .into_iter()
            .map(|fd| fd.try_clone_to_owned().unwrap())
            .collect()
    }

    /// The bytes that `handover` left unread: those of the messages that were queued, then those
    /// that were read after them.
    fn unread(handover: &Handover) -> Vec<u8> {
        let queued: Vec<_> = handover.queued().cloned().collect();

        [concat(&queued), handover.tail.clone()].concat()
    }

    /// `msgs`, as a hand-over holds the messages that neither the stream nor the object server
    /// of its connection had.
    fn nobody_had(msgs: &[Message]) -> Vec<(Message, Had)> {
        msgs.iter().map(|msg| (msg.clone(), Had::NONE)).collect()
    }

    /// The bytes of `msgs`, one after the other.
    fn concat(msgs: &[Message]) -> Vec<u8> {
        msgs.iter().flat_map(|msg| msg.data().to_vec()).collect()
    }

    /// Reads `len` bytes off `peer`, on a thread of its own, as a peer that reads at last.
    fn read_in_the_background(peer: &UnixStream, len: usize) -> thread::JoinHandle<Vec<u8>> {
        let peer = peer.try_clone().unwrap();

        thread::spawn(move || {
            let mut received = vec![0; len];
            (&peer).read_exact(&mut received).unwrap();

            received
        })
    }

    /// Asserts that `peer` has nothing to read, which leaves it in non-blocking mode.
    fn assert_nothing_to_read(peer: &UnixStream) {
        peer.set_nonblocking(true).unwrap();
        let read = (&*peer).read(&mut [0; 1]);
        assert!(
            matches!(&read, Err(e) if e.kind() == ErrorKind::WouldBlock),
            "the peer got {read:?}",
        );
    }

    /// Whether the other end of `socket` is closed or shut down for writing, whatever `socket`
    /// holds that is yet to be read.
    fn hung_up(socket: impl AsFd) -> bool {
        let mut polled = libc::pollfd {
            fd: socket.as_fd().as_raw_fd(),
            events: libc::POLLRDHUP,
            revents: 0,
        };
        // SAFETY: `polled` is the one entry that the call is given, and `socket` stays open for as
        // long as the call lasts.
        let ret = unsafe { libc::poll(&raw mut polled, 1, 0) };
        assert!(ret >= 0, "{}", io::Error::last_os_error());

        polled.revents & (libc::POLLRDHUP | libc::POLLHUP) != 0
    }

    /// Writes `bytes` to `socket`, with `fds` along with them.
    fn send_with_fds(socket: &UnixStream, bytes: &[u8], fds: &[BorrowedFd<'_>]) {
        let sent = zocket::sendmsg(socket, &[IoSlice::new(bytes)], fds).unwrap();
        assert_eq!(sent, bytes.len());
    }

    /// The read end of a pipe of its own.
    fn pipe() -> OwnedFd {
        io::pipe().unwrap().0.into()
    }

    /// The inode of the file that `fd` is open on.
    fn inode(fd: &impl AsFd) -> u64 {
        use std::os::unix::fs::MetadataExt;

        std::fs::File::from(fd.as_fd().try_clone_to_owned().unwrap())
            .metadata()
            .unwrap()
            .ino()
    }

    /// Checks that `socket`, which a connection to `peer` handed over, is in non-blocking mode, as
    /// the connection left it, and gets what `peer` sends.
    async fn carries_what_is_sent<S>(socket: S, peer: &Connection)
    where
        S: AsFd,
        for<'s> &'s S: Read,
    {
        let read = (&socket).read(&mut [0; 1]);
        assert!(
            matches!(&read, Err(e) if e.kind() == ErrorKind::WouldBlock),
            "the read didn't find the socket empty: {read:?}",
        );
        let msg = signal(1);
        peer.send(&msg).await.unwrap();
        // The mode belongs to the socket, which a duplicate of its descriptor shares, and std's TCP
        // stream switches a socket of any kind.
        TcpStream::from(socket.as_fd().try_clone_to_owned().unwrap())
            .set_nonblocking(false)
            .unwrap();
        let mut received = vec![0; msg.data().len()];
        (&socket).read_exact(&mut received).unwrap();
        assert_eq!(received, &msg.data()[..]);
    }

    /// A connection that isn't built with an object server keeps none of the method calls that it
    /// took over for one: a call that its stream yielded doesn't go on with its next hand-over.
    #[test]
    #[timeout(15000)]
    fn a_call_that_the_stream_yielded_is_not_handed_on() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = channel_pair(&runtime).await;
            let conn = Connection::from(&stream);
            peer.send(&echo("handed")).await.unwrap();
            wait_until(|| conn.inner.msg_receiver.len() == 1);
            let handover = stream.take_handover().await.unwrap();
            assert_eq!(handover.queued.len(), 1);

            let mut stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            #[cfg(feature = "service")]
            assert!(Connection::from(&stream).inner.calls.existing().is_none());
            let call = stream.next().await.unwrap().unwrap();
            assert_eq!(call.body().deserialize::<&str>().unwrap(), "handed");
            let handover = stream.take_handover().await.unwrap();

            assert!(handover.queued.is_empty(), "{:?}", handover.queued);
        });
    }

    /// A method call that a connection took over, and that its object server left as the
    /// connection was handed over in turn, goes on as a call that no object server had, and the
    /// object server of the connection that takes over then answers it, once.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_call_that_the_object_server_was_handed_and_left_is_handed_on() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = channel_pair(&runtime).await;
            let conn = Connection::from(&stream);
            let mut peer_stream = MessageStream::from(&peer);
            let ask = Message::method_call(PATH, "Ask")
                .interface(INTERFACE)
                .build(&())
                .unwrap();
            peer.send(&ask).await.unwrap();
            peer.send(&echo("left")).await.unwrap();
            wait_until(|| conn.inner.msg_receiver.len() == 2);
            let handover = stream.take_handover().await.unwrap();
            assert_eq!(who_had(&handover), [(Type::MethodCall, Had::NONE); 2]);

            // The object server is handed both calls. The method of the first one asks the peer,
            // so the call is under way, and the object server leaves the next one.
            let conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .serve_at(PATH, InlineAsker)
                .build()
                .await
                .unwrap();
            let question = peer_stream.next().await.unwrap().unwrap();
            let handover = {
                let mut handing_over = pin!(conn.take_handover());
                let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
                assert!(handed_over.is_none(), "{handed_over:?}");
                peer.reply(&question.header(), &"told").await.unwrap();

                handing_over.await.unwrap()
            };
            assert_eq!(who_had(&handover), [(Type::MethodCall, Had::NONE)]);

            let _conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .serve_at(PATH, Echo)
                .build()
                .await
                .unwrap();
            assert_eq!(replies(&mut peer_stream, 2).await, ["left", "told"]);
            peer.send(&echo("after")).await.unwrap();
            assert_eq!(replies(&mut peer_stream, 1).await, ["after"]);
        });
    }

    /// An object server that starts once the connection is built gets none of the method calls
    /// that the connection took over, so they go on as calls that no object server had.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn an_object_server_that_starts_late_gets_no_call_of_a_hand_over() {
        under_every_runtime(|runtime| async move {
            let (stream, peer) = channel_pair(&runtime).await;
            let conn = Connection::from(&stream);
            let mut peer_stream = MessageStream::from(&peer);
            peer.send(&echo("handed")).await.unwrap();
            wait_until(|| conn.inner.msg_receiver.len() == 1);
            let handover = stream.take_handover().await.unwrap();

            let stream = Builder::handover(handover)
                .on_runtime(&runtime)
                .build_message_stream()
                .await
                .unwrap();
            let conn = Connection::from(&stream);
            conn.object_server().at(PATH, Echo).await.unwrap();
            wait_until(|| conn.inner.msg_receiver.len() == 1);
            let handover = stream.take_handover().await.unwrap();
            assert_eq!(who_had(&handover), [(Type::MethodCall, Had::NONE)]);

            let _conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .serve_at(PATH, Echo)
                .build()
                .await
                .unwrap();
            assert_eq!(replies(&mut peer_stream, 1).await, ["handed"]);
            peer.send(&echo("after")).await.unwrap();
            assert_eq!(replies(&mut peer_stream, 1).await, ["after"]);
        });
    }

    /// The object server of a connection that took a method call over answers it before the
    /// reader yields it, as it gets it from the connection directly. Handed over again before
    /// the reader yielded anything, the connection hands the call on as one that an object server
    /// had, and the object server of the connection that takes over leaves it alone.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_call_answered_before_the_reader_yielded_it_is_handed_on_as_answered() {
        futures_lite::future::block_on(async {
            let runtime = Runtime::from_external(TestRuntime::new());
            let (stream, peer) = channel_pair(&runtime).await;
            let mut peer_stream = MessageStream::from(&peer);
            let conn = Connection::from(&stream);
            peer.send(&echo("handed")).await.unwrap();
            wait_until(|| conn.inner.msg_receiver.len() == 1);
            let handover = stream.take_handover().await.unwrap();
            assert_eq!(who_had(&handover), [(Type::MethodCall, Had::NONE)]);

            // The reader of the connection that takes over doesn't run until the gate opens.
            let gated = GatedRuntime::new();
            let conn = Builder::handover(handover)
                .runtime(gated.clone())
                .serve_at(PATH, Echo)
                .build()
                .await
                .unwrap();
            assert_eq!(replies(&mut peer_stream, 1).await, ["handed"]);
            let handover = {
                let mut handing_over = pin!(conn.clone().take_handover());
                // The reader finds that it is to stop as it starts, before it yields anything.
                until_asked_to_stop(&conn, handing_over.as_mut()).await;
                gated.open();

                handing_over.await.unwrap()
            };

            assert_eq!(who_had(&handover), [(Type::MethodCall, Had::SERVER)]);
            let _conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .serve_at(PATH, Echo)
                .build()
                .await
                .unwrap();
            peer.send(&echo("after")).await.unwrap();
            assert_eq!(replies(&mut peer_stream, 1).await, ["after"]);
        });
    }

    /// The object server of a connection that took method calls over is handed them ahead of the
    /// reader. Handed over again before the reader yielded anything, the connection hands the
    /// call that its object server answered on as one that an object server had, and the call
    /// that it left as one that no object server had, which the object server of the connection
    /// that takes over answers.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn a_call_left_before_the_reader_yielded_it_is_handed_on_as_left() {
        futures_lite::future::block_on(async {
            let runtime = Runtime::from_external(TestRuntime::new());
            let (stream, peer) = channel_pair(&runtime).await;
            let mut peer_stream = MessageStream::from(&peer);
            let conn = Connection::from(&stream);
            let wait = Message::method_call(PATH, "Wait")
                .interface(INTERFACE)
                .build(&())
                .unwrap();
            peer.send(&wait).await.unwrap();
            peer.send(&echo("left")).await.unwrap();
            wait_until(|| conn.inner.msg_receiver.len() == 2);
            let handover = stream.take_handover().await.unwrap();

            // The reader of the connection that takes over doesn't run until the gate of its
            // runtime opens. The method of the first call waits at a gate of its own, so the call
            // is under way, and the object server leaves the next one.
            let gated = GatedRuntime::new();
            let waiter = InlineWaiter::default();
            let (started, released) = (waiter.started.clone(), waiter.released.clone());
            let conn = Builder::handover(handover)
                .runtime(gated.clone())
                .serve_at(PATH, waiter)
                .build()
                .await
                .unwrap();
            started.passed().await;
            let handover = {
                let mut handing_over = pin!(conn.clone().take_handover());
                let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
                assert!(handed_over.is_none(), "{handed_over:?}");
                released.open();
                assert_eq!(replies(&mut peer_stream, 1).await, ["waited"]);
                // The reader finds that it is to stop as it starts, before it yields anything.
                until_asked_to_stop(&conn, handing_over.as_mut()).await;
                gated.open();

                handing_over.await.unwrap()
            };
            assert_eq!(
                who_had(&handover),
                [
                    (Type::MethodCall, Had::SERVER),
                    (Type::MethodCall, Had::NONE)
                ]
            );

            let _conn = Builder::handover(handover)
                .on_runtime(&runtime)
                .serve_at(PATH, Echo)
                .build()
                .await
                .unwrap();
            assert_eq!(replies(&mut peer_stream, 1).await, ["left"]);
            peer.send(&echo("after")).await.unwrap();
            assert_eq!(replies(&mut peer_stream, 1).await, ["after"]);
        });
    }

    /// A call that comes in once the object server takes no more calls, as from when a hand-over
    /// of its connection started, and that a stream for a match rule for method calls got, is
    /// answered by the object server of the connection that takes over, once, and a stream for
    /// the same rule there, made before the reader yields anything, doesn't get it. That goes for
    /// a rule of its own, and for the rule of the object server itself, whose queue an equal rule
    /// shares.
    #[cfg(feature = "service")]
    #[test]
    #[timeout(15000)]
    fn only_the_object_server_gets_the_calls_of_a_hand_over() {
        let rules = [
            MatchRule::builder()
                .msg_type(Type::MethodCall)
                .interface(INTERFACE)
                .build()
                .unwrap(),
            calls(),
        ];
        for rule in rules {
            futures_lite::future::block_on(async {
                let runtime = Runtime::from_external(TestRuntime::new());
                let guid = Guid::generate();
                let (ours, theirs) = Channel::pair();
                let (service, peer) = futures_util::try_join!(
                    Builder::authenticated_socket(ours, guid.clone())
                        .on_runtime(&runtime)
                        .p2p()
                        .serve_at(PATH, Echo)
                        .build(),
                    Builder::authenticated_socket(theirs, guid)
                        .on_runtime(&runtime)
                        .p2p()
                        .build(),
                )
                .unwrap();
                let mut audit = MessageStream::for_match_rule(rule.clone(), &service, None)
                    .await
                    .unwrap();
                let mut peer_stream = MessageStream::from(&peer);
                // The object server takes no more calls, as once a hand-over started.
                service.calls().hold();
                peer.send(&echo("left")).await.unwrap();
                let call = audit.next().await.unwrap().unwrap();
                assert_eq!(call.body().deserialize::<&str>().unwrap(), "left");

                let handover = service.take_handover().await.unwrap();

                let gated = GatedRuntime::new();
                let service = Builder::handover(handover)
                    .runtime(gated.clone())
                    .serve_at(PATH, Echo)
                    .build()
                    .await
                    .unwrap();
                let mut audit = MessageStream::for_match_rule(rule.clone(), &service, None)
                    .await
                    .unwrap();
                gated.open();
                assert_eq!(replies(&mut peer_stream, 1).await, ["left"], "{rule}");
                peer.send(&echo("after")).await.unwrap();
                assert_eq!(replies(&mut peer_stream, 1).await, ["after"], "{rule}");
                let call = audit.next().await.unwrap().unwrap();
                assert_eq!(
                    call.body().deserialize::<&str>().unwrap(),
                    "after",
                    "{rule}"
                );
            });
        }
    }

    /// A stream for a match rule for method calls, which a connection has besides the stream that
    /// it is handed over through, got a call and answered it while the stream still had it
    /// queued. The stream that the connection that takes over builds yields the call, and a
    /// stream for the same rule there, made before the reader yields anything, gets none of the
    /// hand-over: the first call that it gets is the next one that the peer makes.
    #[test]
    #[timeout(15000)]
    fn a_stream_for_method_calls_gets_none_of_a_hand_over() {
        futures_lite::future::block_on(async {
            let runtime = Runtime::from_external(TestRuntime::new());
            let (stream, peer) = channel_pair(&runtime).await;
            let conn = Connection::from(&stream);
            let mut dispatcher = MessageStream::for_match_rule(calls(), &conn, None)
                .await
                .unwrap();
            let mut peer_stream = MessageStream::from(&peer);
            peer.send(&echo("handed")).await.unwrap();
            let call = dispatcher.next().await.unwrap().unwrap();
            conn.reply(&call.header(), &"answered").await.unwrap();
            assert_eq!(replies(&mut peer_stream, 1).await, ["answered"]);

            let handover = stream.take_handover().await.unwrap();

            let gated = GatedRuntime::new();
            let mut stream = Builder::handover(handover)
                .runtime(gated.clone())
                .build_message_stream()
                .await
                .unwrap();
            let conn = Connection::from(&stream);
            let mut dispatcher = MessageStream::for_match_rule(calls(), &conn, None)
                .await
                .unwrap();
            gated.open();
            let call = stream.next().await.unwrap().unwrap();
            assert_eq!(call.body().deserialize::<&str>().unwrap(), "handed");
            peer.send(&echo("after")).await.unwrap();
            let call = dispatcher.next().await.unwrap().unwrap();
            assert_eq!(call.body().deserialize::<&str>().unwrap(), "after");
        });
    }

    /// Waits for `conn` to have queued a message for its streams, which its reader does in a task
    /// of its own, as it reads one.
    async fn queued(conn: &Connection) {
        while conn.inner.msg_receiver.is_empty() {
            futures_lite::future::yield_now().await;
        }
    }

    /// The stream of a connection and its peer, over a channel, both on `runtime`.
    async fn channel_pair(runtime: &Runtime) -> (MessageStream, Connection) {
        let guid = Guid::generate();
        let (ours, theirs) = Channel::pair();

        futures_util::try_join!(
            Builder::authenticated_socket(ours, guid.clone())
                .on_runtime(runtime)
                .p2p()
                .build_message_stream(),
            Builder::authenticated_socket(theirs, guid)
                .on_runtime(runtime)
                .p2p()
                .build(),
        )
        .unwrap()
    }

    /// Asserts that `result` is the error of a connection that stopped reading, was closed or was
    /// handed over.
    fn assert_not_connected<T: Debug>(result: Result<T>) {
        let Err(Error::InputOutput(e)) = &result else {
            panic!("expected the error of a connection that is not connected: {result:?}");
        };
        assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}");
    }

    /// Asserts that `result` is the error of a stream that can't be made, as the reader of the
    /// connection ended, or of a send to a peer that went.
    fn assert_broken_pipe<T: Debug>(result: Result<T>) {
        let Err(Error::InputOutput(e)) = &result else {
            panic!("expected the error of a broken pipe: {result:?}");
        };
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe, "{e}");
    }

    /// Asserts that `result` is the error of a connection that came to the end of the input, as
    /// its peer closed its end.
    fn assert_end_of_input<T: Debug>(result: Result<T>) {
        let Err(Error::InputOutput(e)) = &result else {
            panic!("expected the error of the end of the input: {result:?}");
        };
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof, "{e}");
    }

    /// Asserts that `result` is the error of a record and file descriptors that are not those of a
    /// hand-over.
    fn assert_invalid_data<T: Debug>(result: Result<T>) {
        let Err(Error::InputOutput(e)) = &result else {
            panic!("expected the error of what is not a record: {result:?}");
        };
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
    }

    /// A peer-to-peer connection over `socket`, on `runtime`, which serves at `PATH` a [`Counter`]
    /// that counted `count` calls.
    #[cfg(feature = "service")]
    async fn counting(runtime: &Runtime, socket: UnixStream, count: u64) -> Connection {
        Builder::handover(handover(HandoverSocket::UnixStream(socket), true))
            .on_runtime(runtime)
            .serve_at(PATH, Counter(count))
            .build()
            .await
            .unwrap()
    }

    /// The count of the [`Counter`] that `conn` serves at `path`.
    #[cfg(feature = "service")]
    async fn count_at(conn: &Connection, path: &str) -> u64 {
        let counter = conn
            .object_server()
            .interface::<_, Counter>(path)
            .await
            .unwrap();

        counter.get().await.0
    }

    /// The stream of a connection over a channel, which serves `iface` at `PATH`, and its peer,
    /// both on `runtime`.
    #[cfg(feature = "service")]
    async fn serving<I>(runtime: &Runtime, iface: I) -> (MessageStream, Connection)
    where
        I: crate::object_server::Interface,
    {
        let guid = Guid::generate();
        let (ours, theirs) = Channel::pair();

        futures_util::try_join!(
            Builder::authenticated_socket(ours, guid.clone())
                .on_runtime(runtime)
                .p2p()
                .serve_at(PATH, iface)
                .build_message_stream(),
            Builder::authenticated_socket(theirs, guid)
                .on_runtime(runtime)
                .p2p()
                .build(),
        )
        .unwrap()
    }

    /// The type of each message that `handover` hands over of those that its connection read, and
    /// who had it.
    fn who_had(handover: &Handover) -> Vec<(Type, Had)> {
        handover
            .queued
            .iter()
            .map(|(msg, had)| (msg.message_type(), *had))
            .collect()
    }

    /// What the next `count` messages of `stream` answer calls of `Echo` with, sorted, as an
    /// interface with a task for each call answers them in any order.
    async fn replies(stream: &mut MessageStream, count: usize) -> Vec<String> {
        let mut replies = Vec::new();
        for _ in 0..count {
            let reply = stream.next().await.unwrap().unwrap();
            assert_eq!(reply.message_type(), Type::MethodReturn, "{reply:?}");
            replies.push(reply.body().deserialize::<String>().unwrap());
        }
        replies.sort();

        replies
    }

    /// A call to the `Echo` method of the interfaces of the tests, with `text`.
    fn echo(text: &str) -> Message {
        Message::method_call(PATH, "Echo")
            .interface(INTERFACE)
            .build(&text)
            .unwrap()
    }

    /// A match rule for every method call, as that of the object server of a peer-to-peer
    /// connection is.
    fn calls() -> MatchRule<'static> {
        MatchRule::builder()
            .msg_type(Type::MethodCall)
            .build()
            .unwrap()
    }

    /// A match rule for every signal.
    fn signals() -> MatchRule<'static> {
        MatchRule::builder().msg_type(Type::Signal).build().unwrap()
    }

    /// A signal that carries `n`.
    fn signal(n: u32) -> Message {
        Message::signal(PATH, INTERFACE, "Test").build(&n).unwrap()
    }

    /// A signal that carries `n` and the file descriptor of a pipe of its own.
    fn with_fd(n: u32) -> Message {
        Message::signal(PATH, INTERFACE, "WithFd")
            .build(&(n, crate::Fd::from(&pipe())))
            .unwrap()
    }

    /// A signal that carries `n` and the file descriptors of two pipes of their own.
    fn with_fds(n: u32) -> Message {
        Message::signal(PATH, INTERFACE, "WithFds")
            .build(&(n, crate::Fd::from(&pipe()), crate::Fd::from(&pipe())))
            .unwrap()
    }

    /// The members of `msgs`.
    fn members(msgs: &[Message]) -> Vec<String> {
        msgs.iter()
            .map(|msg| msg.header().member().unwrap().to_string())
            .collect()
    }

    /// A signal longer than the buffer of a socket holds.
    fn big_signal() -> Message {
        Message::signal(PATH, INTERFACE, "Big")
            .build(&vec![0u8; 1024 * 1024])
            .unwrap()
    }

    /// Poll `handing_over`, a hand-over of `conn`, until it asked the connection to stop reading.
    #[cfg(feature = "service")]
    async fn until_asked_to_stop<F>(conn: &Connection, mut handing_over: Pin<&mut F>)
    where
        F: Future<Output = Result<Handover>>,
    {
        while !conn.inner.socket_status.stop.asked() {
            let handed_over = futures_lite::future::poll_once(handing_over.as_mut()).await;
            assert!(handed_over.is_none(), "{handed_over:?}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Poll `first`, a hand-over of `conn`, until the connection stopped reading and the task of
    /// its object server ended, then once more, which takes it as far as it goes without waiting
    /// for the peer: to the states of the interfaces. Only then poll `second`, another hand-over
    /// of `conn`, for the first time, which takes it as far, so that `first` saves the states
    /// first.
    #[cfg(feature = "service")]
    async fn until_waiting_to_save<F>(
        conn: &Connection,
        mut first: Pin<&mut F>,
        second: Pin<&mut F>,
    ) where
        F: Future<Output = Result<Handover>>,
    {
        let handed_over = futures_lite::future::poll_once(first.as_mut()).await;
        assert!(handed_over.is_none(), "{handed_over:?}");
        wait_until(|| !conn.inner.socket_status.stop.reading());
        conn.inner.calls.existing().unwrap().ended().await;

        for handing_over in [first, second] {
            let handed_over = futures_lite::future::poll_once(handing_over).await;
            assert!(handed_over.is_none(), "{handed_over:?}");
        }
    }

    /// Takes the next call that the bus that `bus` plays gets, a request of a name, and answers it
    /// with `reply`, as [`next_call`] has it.
    async fn answer_request(bus: &mut MessageStream, reply: RequestNameReply) {
        let request = next_call(bus).await;
        assert_eq!(request.header().member().unwrap(), "RequestName");
        Connection::from(&*bus)
            .reply(&request.header(), &(reply as u32))
            .await
            .unwrap();
    }

    /// Takes the next call that the bus that `bus` plays gets, a call to its method `member`, and
    /// answers it, as [`next_call`] has it. Gives the call.
    async fn answer(bus: &mut MessageStream, member: &str) -> Message {
        let call = next_call(bus).await;
        assert_eq!(call.header().member().unwrap(), member);
        Connection::from(&*bus)
            .reply(&call.header(), &())
            .await
            .unwrap();

        call
    }

    /// The next call that the bus that `bus` plays gets, but for those that remove the rule of the
    /// `NameAcquired` or `NameLost` signals of a name, which it answers on the way: a connection
    /// removes those as a name goes, or as nothing can change it any more, once the task that
    /// watched the name goes, which may be later.
    async fn next_call(bus: &mut MessageStream) -> Message {
        loop {
            let call = bus.next().await.unwrap().unwrap();
            if !removes_a_name_rule(&call) {
                return call;
            }
            Connection::from(&*bus)
                .reply(&call.header(), &())
                .await
                .unwrap();
        }
    }

    /// Whether `call` removes the rule of the `NameAcquired` or `NameLost` signals of a name.
    fn removes_a_name_rule(call: &Message) -> bool {
        call.header().member().is_some_and(|m| m == "RemoveMatch")
            && call.body().deserialize::<&str>().is_ok_and(|rule| {
                ["NameAcquired", "NameLost"]
                    .iter()
                    .any(|member| rule.contains(&format!("member='{member}'")))
            })
    }

    /// The match rule of the signal `member` of the bus about `name`.
    fn name_rule(member: &str, name: &WellKnownName<'_>) -> OwnedMatchRule {
        MatchRule::fdo_signal_builder(member)
            .arg(0, name.as_str())
            .build()
            .unwrap()
            .to_owned()
            .into()
    }

    /// The signal `member` of the bus about `name`, to the connection of the hand-overs.
    fn name_signal(member: &str, name: &WellKnownName<'_>) -> Message {
        Message::signal("/org/freedesktop/DBus", "org.freedesktop.DBus", member)
            // The unique name of the bus, which its signals come from.
            .sender("org.freedesktop.DBus")
            .destination(UNIQUE_NAME)
            .build(name)
            .unwrap()
    }

    /// Waits for `condition` to hold, which a task on another thread is to bring about.
    fn wait_until(mut condition: impl FnMut() -> bool) {
        while !condition() {
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// An interface that answers a call with what it was given.
    #[cfg(all(unix, feature = "service"))]
    struct Echo;

    #[cfg(all(unix, feature = "service"))]
    #[crate::interface(name = "org.zbus.Test")]
    impl Echo {
        fn echo(&self, text: String) -> String {
            text
        }
    }

    /// An interface that counts the calls to it, and goes on from the count of the one that was
    /// handed over.
    #[cfg(all(unix, feature = "service"))]
    #[derive(Default)]
    struct Counter(u64);

    #[cfg(all(unix, feature = "service"))]
    #[crate::interface(name = "org.zbus.Test")]
    impl Counter {
        fn count(&mut self) -> u64 {
            self.0 += 1;

            self.0
        }

        #[zbus(save)]
        fn save(&self) -> u64 {
            self.0
        }

        #[zbus(resume)]
        fn resume(&mut self, count: u64) {
            self.0 = count;
        }
    }

    /// An interface of the name of a [`Counter`], whose state is of another type, as that of
    /// another version of a program may be.
    #[cfg(all(unix, feature = "service"))]
    #[derive(Default)]
    struct Tally(u32);

    #[cfg(all(unix, feature = "service"))]
    #[crate::interface(name = "org.zbus.Test")]
    impl Tally {
        #[zbus(save)]
        async fn save(&self) -> u32 {
            self.0
        }

        #[zbus(resume)]
        async fn resume(&mut self, tally: u32) {
            self.0 = tally;
        }
    }

    /// An interface of the name of a [`Counter`], and of the type of its state, which counts the
    /// times that it saves its state and that it goes on from one, in counts that its clones
    /// share, and that outlive it.
    #[cfg(all(unix, feature = "service"))]
    #[derive(Clone, Default)]
    struct Tracked {
        saves: Arc<AtomicUsize>,
        resumes: Arc<AtomicUsize>,
    }

    #[cfg(all(unix, feature = "service"))]
    #[crate::interface(name = "org.zbus.Test")]
    impl Tracked {
        #[zbus(save)]
        fn save(&self) -> u64 {
            self.saves.fetch_add(1, Ordering::Relaxed);

            0
        }

        #[zbus(resume)]
        fn resume(&mut self, _count: u64) {
            self.resumes.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// An interface whose state is a file descriptor, which a hand-over doesn't save.
    #[cfg(all(unix, feature = "service"))]
    struct Holder(OwnedFd);

    #[cfg(all(unix, feature = "service"))]
    #[crate::interface(name = "org.zbus.Test")]
    impl Holder {
        #[zbus(save)]
        fn save(&self) -> crate::wire::OwnedFd {
            self.0.try_clone().unwrap().into()
        }

        #[zbus(resume)]
        fn resume(&self, _fd: crate::wire::OwnedFd) {}
    }

    /// An interface that answers a call with what it was given, or once it was released, in the
    /// task that takes the calls of its object server.
    #[cfg(all(unix, feature = "service"))]
    #[derive(Default)]
    struct InlineWaiter {
        /// Open once `wait` started.
        started: Arc<Gate>,
        /// What `wait` waits for.
        released: Arc<Gate>,
    }

    #[cfg(all(unix, feature = "service"))]
    #[crate::interface(name = "org.zbus.Test", spawn = false)]
    impl InlineWaiter {
        fn echo(&self, text: String) -> String {
            text
        }

        /// Tells that it started, and waits to be released.
        async fn wait(&self) -> String {
            self.started.open();
            self.released.passed().await;

            "waited".to_string()
        }
    }

    /// An interface whose method sends a signal once its reply was sent, and the test released
    /// it.
    #[cfg(all(unix, feature = "service"))]
    struct Announcer(Arc<Announcement>);

    /// What a test knows of the signal that follows a reply of an [`Announcer`].
    #[cfg(all(unix, feature = "service"))]
    #[derive(Default)]
    struct Announcement {
        /// Open once the method that waits to be let go started.
        entered: Gate,
        /// What that method waits for.
        let_go: Gate,
        /// Open once the reply was sent.
        answered: Gate,
        /// What the signal waits for.
        released: Gate,
        /// Open once the signal was sent, or failed to be.
        tried: Gate,
        /// How sending the signal went.
        sent: std::sync::Mutex<Option<Result<()>>>,
    }

    #[cfg(all(unix, feature = "service"))]
    impl Announcement {
        /// What follows the reply: the signal, once the test released it.
        async fn follow_up(self: Arc<Self>, emitter: SignalEmitter<'static>) {
            self.answered.open();
            self.released.passed().await;
            let sent = Announcer::announced(&emitter).await;
            *self.sent.lock().unwrap() = Some(sent);
            self.tried.open();
        }
    }

    #[cfg(all(unix, feature = "service"))]
    #[crate::interface(name = "org.zbus.Test")]
    impl Announcer {
        /// Answers, and sends the signal from a task that waits for the listener of the response.
        fn announce(
            &self,
            #[zbus(connection)] conn: &Connection,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) -> ResponseDispatchNotifier<String> {
            let (response, listener) = ResponseDispatchNotifier::new("announcing".to_string());
            let follow_up = self.0.clone().follow_up(emitter.to_owned());
            conn.spawn("announce", async move {
                listener.await;
                follow_up.await;
            })
            .detach();

            response
        }

        /// Answers, and sends the signal as the work that follows the response.
        fn announce_after(
            &self,
            #[zbus(connection)] conn: &Connection,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) -> ResponseDispatchNotifier<String> {
            let follow_up = self.0.clone().follow_up(emitter.to_owned());

            ResponseDispatchNotifier::followed_by("announcing".to_string(), conn, follow_up)
        }

        /// Tells that it started, and waits to be let go before it answers, with the signal as
        /// the work that follows the response.
        async fn announce_once_let_go(
            &self,
            #[zbus(connection)] conn: &Connection,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) -> ResponseDispatchNotifier<String> {
            self.0.entered.open();
            self.0.let_go.passed().await;
            let follow_up = self.0.clone().follow_up(emitter.to_owned());

            ResponseDispatchNotifier::followed_by("announcing".to_string(), conn, follow_up)
        }

        #[zbus(signal)]
        async fn announced(emitter: &SignalEmitter<'_>) -> Result<()>;
    }

    /// Defines an interface that answers a call with what it was given, or with what the peer of
    /// its connection tells it, in a task for each call or not, as `spawn` says.
    #[cfg(all(unix, feature = "service"))]
    macro_rules! asker {
        ($name:ident, $spawn:literal) => {
            struct $name;

            #[crate::interface(name = "org.zbus.Test", spawn = $spawn)]
            impl $name {
                fn echo(&self, text: String) -> String {
                    text
                }

                /// Asks the peer, and answers with what it tells.
                async fn ask(
                    &self,
                    #[zbus(connection)] conn: &Connection,
                ) -> crate::fdo::Result<String> {
                    let told = conn
                        .call_method(None::<()>, PATH, Some(INTERFACE), "Tell", &())
                        .await?;

                    Ok(told.body().deserialize()?)
                }
            }
        };
    }

    #[cfg(all(unix, feature = "service"))]
    asker!(Asker, true);
    #[cfg(all(unix, feature = "service"))]
    asker!(InlineAsker, false);

    const PATH: &str = "/org/zbus/Test";
    /// The path of an `ObjectManager` whose objects include that at `PATH`.
    #[cfg(feature = "object-manager")]
    const MANAGER_PATH: &str = "/org/zbus";
    /// The path of an object other than that at `PATH`.
    #[cfg(feature = "service")]
    const OTHER_PATH: &str = "/org/zbus/Test/Other";
    const INTERFACE: &str = "org.zbus.Test";
    /// The unique name that a bus gave a connection that it handed over.
    const UNIQUE_NAME: &str = ":1.42";
}

/// The tests of a build without the `p2p` feature, whose hand-overs are those of connections to a
/// bus.
#[cfg(all(test, not(feature = "p2p")))]
mod tests_without_p2p {
    use std::{
        num::NonZeroU32,
        os::{fd::OwnedFd, unix::net::UnixStream},
    };

    use zoter::{Restore, Save};

    use super::{Handover, HandoverSocket, P2P};
    use crate::{Error, Guid, OwnedGuid, connection::socket_write::Unwritten};

    /// The hand-over of a connection to a bus goes through its record and its file descriptors.
    #[test]
    fn a_bus_hand_over_goes_through_its_record() {
        let handover = bus_handover();
        let guid = handover.server_guid.clone();
        let (record, fds) = saved(&handover);
        drop(handover);

        let handover = Handover::restore(&record, fds).unwrap();

        assert!(
            matches!(handover.socket, HandoverSocket::UnixStream(_)),
            "a unix socket was restored as {:?}",
            handover.socket,
        );
        assert_eq!(handover.server_guid, guid);
        assert_eq!(handover.unique_name.unwrap().as_str(), ":1.42");
        assert_eq!(handover.tail, [1, 2, 3]);
        assert!(handover.tail_fds.is_empty());
        assert!(handover.unix_fd_passing);
        assert_eq!(handover.next_serial.get(), 77);
    }

    /// The record of a peer-to-peer connection isn't restored in a build that can't build one.
    #[test]
    fn a_peer_to_peer_record_is_not_restored() {
        let (mut record, fds) = saved(&bus_handover());
        // The flags of the record.
        record[25] |= P2P;

        let restored = Handover::restore(&record, fds);

        assert!(matches!(restored, Err(Error::Unsupported)), "{restored:?}");
    }

    /// A hand-over of a connection to a bus over one end of a new unix socket pair, with a few
    /// bytes left unread.
    fn bus_handover() -> Handover {
        let (ours, _theirs) = UnixStream::pair().unwrap();

        Handover {
            socket: HandoverSocket::UnixStream(ours),
            server_guid: guid(),
            unique_name: Some(":1.42".try_into().unwrap()),
            unix_fd_passing: true,
            next_serial: NonZeroU32::new(77).unwrap(),
            queued: vec![],
            tail: vec![1, 2, 3],
            tail_fds: vec![],
            unwritten: Unwritten::default(),
            rules: vec![],
            states: vec![],
            names: vec![],
        }
    }

    /// The record of `handover`, and duplicates of its file descriptors.
    fn saved(handover: &Handover) -> (Vec<u8>, Vec<OwnedFd>) {
        let mut record = vec![0; handover.saved_len().unwrap()];
        handover.save(&mut record).unwrap();
        let fds = handover
            .fds()
            .into_iter()
            .map(|fd| fd.try_clone_to_owned().unwrap())
            .collect();

        (record, fds)
    }

    /// The GUID of a server, which a build without the `p2p` feature can't generate.
    fn guid() -> OwnedGuid {
        Guid::from_static_str("0123456789abcdef0123456789abcdef")
            .unwrap()
            .into()
    }
}
