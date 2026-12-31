//! Connection API.
#[cfg(feature = "comms")]
use std::{
    borrow::Cow,
    collections::HashMap,
    future::Future,
    io,
    num::NonZeroUsize,
    pin::pin,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
#[cfg(feature = "comms")]
use zruntime::sync::{
    Event, EventListener,
    broadcast::{InactiveReceiver, Receiver, Sender as Broadcaster, channel},
};

#[cfg(feature = "service")]
use crate::ObjectServer;
#[cfg(all(target_os = "linux", feature = "handover"))]
use crate::object_server::{Calls, CallsSlot, UnderWay};
#[cfg(all(target_os = "linux", feature = "handover"))]
use crate::runtime::IoSource;
#[cfg(feature = "comms")]
use crate::{
    DBusError, Error, MatchRule, ObjectPath, OwnedGuid, OwnedMatchRule, Result,
    fdo::ConnectionCredentials,
    log::{Instrument, trace_span},
    message::{self, Flags, Message, Type},
    names::{BusName, ErrorName, InterfaceName, MemberName, OwnedUniqueName, WellKnownName},
    runtime::{Runtime, Task, locks::Mutex, traits},
};
#[cfg(feature = "service")]
use crate::{
    log::{debug, info_span, trace},
    utils::next,
};

#[cfg(feature = "comms")]
mod activity_listener;
#[cfg(feature = "comms")]
pub use activity_listener::ActivityListener;

#[cfg(feature = "comms")]
mod builder;
#[cfg(feature = "comms")]
pub use builder::Builder;

#[cfg(feature = "comms")]
pub mod socket;
#[cfg(feature = "comms")]
pub use socket::Socket;

#[cfg(all(target_os = "linux", feature = "handover"))]
pub mod handover;
#[cfg(all(target_os = "linux", feature = "handover"))]
pub(crate) use handover::Handover;
#[cfg(all(target_os = "linux", feature = "handover"))]
use handover::{SocketKind, StopStatus};

#[cfg(feature = "comms")]
mod socket_reader;
#[cfg(feature = "comms")]
use socket_reader::{SocketReader, SocketStatus};

#[cfg(feature = "comms")]
mod socket_write;
#[cfg(feature = "comms")]
use socket_write::SocketWrite;

#[cfg(feature = "comms")]
mod pending_method_calls;
#[cfg(feature = "comms")]
use pending_method_calls::{PendingMethodCall, PendingMethodCalls};

#[cfg(feature = "comms")]
mod names;
#[cfg(feature = "comms")]
use names::RegisteredName;

pub mod handshake;
pub use handshake::AuthMechanism;
#[cfg(feature = "comms")]
use handshake::Authenticated;

#[cfg(feature = "comms")]
const DEFAULT_MAX_QUEUED: NonZeroUsize = NonZeroUsize::new(64).unwrap();

/// Inner state shared by Connection and WeakConnection
#[cfg(feature = "comms")]
#[derive(Debug)]
pub(crate) struct ConnectionInner {
    server_guid: OwnedGuid,
    #[cfg(unix)]
    cap_unix_fd: bool,
    #[cfg(feature = "p2p")]
    bus_conn: bool,
    unique_name: OnceLock<OwnedUniqueName>,
    /// The well-known names that the connection requested and has, which no one holds while
    /// waiting for the bus to answer a call, so that a hand-over of the connection, which takes
    /// them, never waits for a request that its program doesn't poll. Where both are held, this is
    /// locked after `socket_write`: a release of a name lets go of the name under the two, and
    /// then sends its call under the lock of the socket, under which a hand-over takes the names.
    registered_names: Mutex<HashMap<WellKnownName<'static>, RegisteredName>>,
    /// Held by each request and release of a well-known name for as long as it lasts, so that they
    /// go one at a time.
    name_requests: Mutex<()>,
    /// The tasks that watch the well-known names of the connection for the signals that tell how
    /// their ownership changes, which a hand-over of the connection waits for.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    name_watches: Arc<handover::NameWatches>,

    socket_status: Arc<SocketStatus>,
    /// In an `Arc`, so that a task of the connection can hold it rather than the connection, whose
    /// drop then ends that task. The socket reader closes the socket through it. With the
    /// `handover` feature, another task writes what the connection that this one took over left
    /// unwritten.
    socket_write: Arc<Mutex<SocketWrite>>,
    /// Whether the connection can be prepared for a hand-over, as
    /// [`Connection::prepare_hand_over`] tells.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    can_prepare_hand_over: bool,
    /// Whether a hand-over of the connection can go to another process: whether it runs over a
    /// socket that zbus drives, a unix or a TCP one, of which the hand-over holds a descriptor.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    savable: bool,

    // Socket reader task
    #[allow(unused)]
    socket_reader_task: OnceLock<Task<()>>,

    pub(crate) msg_receiver: InactiveReceiver<Result<Message>>,
    msg_senders: Arc<Mutex<HashMap<Option<OwnedMatchRule>, MsgBroadcaster>>>,
    pending_method_calls: PendingMethodCalls,

    subscriptions: Mutex<Subscriptions>,
    /// The match rules that the bus may have for the connection, each with how many times, for a
    /// hand-over to remove from the bus: those that the connection asked the bus to add
    /// (`AddMatch`), less those that the bus answered no to, and those that it removed
    /// (`RemoveMatch`), or answered that it doesn't have. The bus may have added a rule whose
    /// addition got no answer, as the call was given up on, or the reader stopped for the
    /// hand-over, and may still have one whose removal it answered no to otherwise, as dbus-daemon
    /// does where it runs out of memory. Unlike that of `subscriptions`, which a call to the bus
    /// holds until the bus answers, its lock is held across no wait.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    rules_at_bus: std::sync::Mutex<HashMap<OwnedMatchRule, usize>>,

    #[cfg(feature = "service")]
    object_server: OnceLock<ObjectServer>,
    #[cfg(feature = "service")]
    object_server_dispatch_task: OnceLock<Task<()>>,
    /// Whether the object server serves method calls one at a time
    /// ([`ObjectServer::serve_calls_sequentially`]). This isn't in the `ObjectServer`, as the
    /// builder can set it for a connection that only gets its object server later.
    #[cfg(feature = "service")]
    pub(crate) serves_calls_sequentially: AtomicBool,
    /// The method calls that the object server has under way, and those that it leaves as the
    /// connection is handed over.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    calls: CallsSlot,
    /// The task that writes what the connection that this one took over left unwritten, if any
    /// ([`Connection::write_left`]), which the drop of the connection cancels.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    writing_left: OnceLock<Task<()>>,

    // The runtime that runs our tasks and times our calls out. Declared after the task handles
    // so that it outlives them.
    runtime: Runtime,

    drop_event: Event,

    method_timeout: Option<Duration>,
    // Cache the credentials.
    credentials: OnceLock<Arc<ConnectionCredentials>>,
}

#[cfg(feature = "comms")]
impl ConnectionInner {
    /// Whether the connection is closed, in the sense [`Connection::is_closed`] reports.
    ///
    /// The `Acquire` load pairs with the `Release` store whoever closed the connection made, so
    /// everything they did on their way out is visible to whoever sees `true` here.
    pub(crate) fn is_closed(&self) -> bool {
        self.socket_status.closed.load(Ordering::Acquire)
    }

    /// A listener for the moment the connection closes.
    ///
    /// Arming one before reading the flag above is what makes the pair race-free: a connection
    /// that closes between the two still wakes the listener.
    pub(crate) fn closed_listener(&self) -> EventListener {
        self.socket_status.closed_event.listen()
    }
}

#[cfg(feature = "comms")]
impl Drop for ConnectionInner {
    fn drop(&mut self) {
        // Notify anyone waiting that the connection is going away. Since we're being dropped, it's
        // not possible for any new listeners to be created after this notification, so this is
        // race-free.
        self.drop_event.notify(usize::MAX);
    }
}

#[cfg(feature = "comms")]
type Subscriptions = HashMap<OwnedMatchRule, (u64, InactiveReceiver<Result<Message>>)>;

#[cfg(feature = "comms")]
pub(crate) type MsgBroadcaster = Broadcaster<Result<Message>>;

/// A D-Bus connection.
///
/// A connection to a D-Bus bus, or a direct peer.
///
/// Once created, the connection is authenticated and negotiated and messages can be sent or
/// received, such as [method calls] or [signals].
///
/// For higher-level message handling (typed functions, introspection, documentation reasons etc),
/// it is recommended to wrap the low-level D-Bus messages into Rust functions with the
/// `proxy` and `interface` macros (requiring the `proxy` and `service` features respectively)
/// instead of doing it directly on a `Connection`.
///
/// Typically, a connection is made to the session bus with [`Connection::session`], or to the
/// system bus with [`Connection::system`]. Then the connection is used with `Proxy` instances
/// (requires the `proxy` feature) or the on-demand `ObjectServer` instance that can be accessed
/// through `Connection::object_server` (requires the `service` feature).
///
/// `Connection` implements [`Clone`] and cloning it is a very cheap operation, as the underlying
/// data is not cloned. This makes it very convenient to share the connection between different
/// parts of your code. `Connection` also implements [`std::marker::Sync`] and [`std::marker::Send`]
/// so you can send and share a connection instance across threads as well.
///
/// `Connection` keeps internal queues of incoming message. The default capacity of each of these is
/// 64. The capacity of the main (unfiltered) queue is configurable through the [`set_max_queued`]
/// method. When the queue is full, no more messages can be received until room is created for more.
/// This is why it's important to ensure that all [`crate::MessageStream`] instances are
/// continuously polled.
///
/// For sending messages you can use the [`Connection::send`] method.
///
/// To gracefully close a connection while waiting for any outstanding method calls to complete,
/// use [`Connection::graceful_shutdown`]. To immediately close a connection in a way that will
/// disrupt any outstanding method calls, use [`Connection::close`]. If you do not need the
/// shutdown to be immediate and do not care about waiting for outstanding method calls, you can
/// also simply drop the `Connection` instance, which will act similarly to spawning
/// `graceful_shutdown` in the background.
///
/// [method calls]: struct.Connection.html#method.call_method
/// [signals]: struct.Connection.html#method.emit_signal
/// [`Clone`]: https://doc.rust-lang.org/std/clone/trait.Clone.html
/// [`set_max_queued`]: struct.Connection.html#method.set_max_queued
///
/// ### Examples
///
/// #### Get the session bus ID
///
/// ```
/// # zbus::block_on(async {
/// use zbus::Connection;
///
/// let connection = Connection::session().await?;
///
/// let reply_body = connection
///     .call_method(
///         Some("org.freedesktop.DBus"),
///         "/org/freedesktop/DBus",
///         Some("org.freedesktop.DBus"),
///         "GetId",
///         &(),
///     )
///     .await?
///     .body();
///
/// let id: &str = reply_body.deserialize()?;
/// println!("Unique ID of the bus: {}", id);
/// # Ok::<(), zbus::Error>(())
/// # }).unwrap();
/// ```
///
/// #### Monitoring all messages
///
/// Let's eavesdrop on the session bus 😈 using the [Monitor] interface:
///
/// ```rust,no_run
/// # zbus::block_on(async {
/// use futures_util::stream::TryStreamExt;
/// use zbus::{Connection, MessageStream};
///
/// let connection = Connection::session().await?;
///
/// connection
///     .call_method(
///         Some("org.freedesktop.DBus"),
///         "/org/freedesktop/DBus",
///         Some("org.freedesktop.DBus.Monitoring"),
///         "BecomeMonitor",
///         &(&[] as &[&str], 0u32),
///     )
///     .await?;
///
/// let mut stream = MessageStream::from(connection);
/// while let Some(msg) = stream.try_next().await? {
///     println!("Got message: {}", msg);
/// }
///
/// # Ok::<(), zbus::Error>(())
/// # }).unwrap();
/// ```
///
/// This should print something like:
///
/// ```console
/// Got message: Signal NameAcquired from org.freedesktop.DBus
/// Got message: Signal NameLost from org.freedesktop.DBus
/// Got message: Method call GetConnectionUnixProcessID from :1.1324
/// Got message: Error org.freedesktop.DBus.Error.NameHasNoOwner:
///              Could not get PID of name ':1.1332': no such name from org.freedesktop.DBus
/// Got message: Method call AddMatch from :1.918
/// Got message: Method return from org.freedesktop.DBus
/// ```
///
/// [Monitor]: https://dbus.freedesktop.org/doc/dbus-specification.html#bus-messages-become-monitor
#[cfg(feature = "comms")]
#[derive(Clone, Debug)]
#[must_use = "Dropping a `Connection` will close the underlying socket."]
pub struct Connection {
    pub(crate) inner: Arc<ConnectionInner>,
}

#[cfg(feature = "comms")]
impl Connection {
    /// Send `msg` to the peer.
    ///
    /// If `msg` carries file descriptors and the connection can't pass them, this fails with
    /// [`Error::Unsupported`] before it sends anything.
    ///
    /// With the `handover` feature, on Linux, once a hand-over of the connection is prepared
    /// (`Connection::prepare_hand_over`), this doesn't wait for the socket: it writes what the
    /// connection has left to write, then `msg`, as far as the socket takes them at once, and keeps
    /// the rest, for the next send or [`Connection::flush`] to write, or for the hand-over to hand
    /// over.
    ///
    /// If the connection is closed ([`Connection::close`]) while this waits for the socket, this
    /// tries the socket once more. If it still has to wait, it fails with an I/O error of kind
    /// [`NotConnected`](io::ErrorKind::NotConnected). The same goes for a connection whose socket
    /// zbus closes after an invalid message ([`Connection::is_closed`]).
    ///
    /// # Cancellation
    ///
    /// The future can be dropped before it resolves, such as to bound the send by a timeout, as a
    /// peer that doesn't read holds a send up for as long as it likes. If the connection wrote
    /// none of `msg` by then, `msg` isn't sent. Otherwise the connection writes the rest of it
    /// ahead of anything else that it sends: the next send does, and so does
    /// [`Connection::flush`], which waits for the socket to take it. The same goes for a send that
    /// fails midway, on an I/O error. So the peer gets each message whole, or not at all, and in
    /// the order that they were sent, unless the socket is closed with part of one left to write.
    /// [`Connection::close`] closes it, and so does zbus after an invalid message
    /// ([`Connection::is_closed`]). [`Connection::unwritten_len`] tells how much is left.
    ///
    /// That is so over the sockets that zbus creates, and over a [`Socket`] of your own whose write
    /// half can resume writes ([`WriteHalf::can_resume_writes`]). A send over any other hands
    /// `msg` to [`WriteHalf::send_message`] instead. If it is dropped, or fails, midway, it can
    /// leave part of `msg` on the socket, which leaves the peer unable to make sense of anything
    /// sent on the connection after it.
    ///
    /// [`WriteHalf::can_resume_writes`]: socket::WriteHalf::can_resume_writes
    /// [`WriteHalf::send_message`]: socket::WriteHalf::send_message
    pub async fn send(&self, msg: &Message) -> Result<()> {
        #[cfg(unix)]
        if !msg.data().fds().is_empty() && !self.inner.cap_unix_fd {
            return Err(Error::Unsupported);
        }

        self.write_until_closing(async |half| half.send_message(msg).await)
            .await
    }

    /// Send `msgs` to the peer, in order, with as few writes as the socket allows.
    ///
    /// [`Connection::send`] makes at least one write for each message. This hands all of `msgs` to
    /// the socket at once instead: the sockets that zbus creates write several messages at a time.
    /// No other message is sent on the connection in between. Given no messages, this returns at
    /// once and writes nothing, not even what the connection hasn't written yet, which
    /// [`Connection::flush`] writes.
    ///
    /// If any of `msgs` carries file descriptors and the connection can't pass them, this fails
    /// with [`Error::Unsupported`] before it sends anything.
    ///
    /// With the `handover` feature, on Linux, once a hand-over of the connection is prepared
    /// (`Connection::prepare_hand_over`), this doesn't wait for the socket: it writes what the
    /// connection has left to write, then `msgs`, as far as the socket takes them at once, and
    /// keeps the rest, for the next send or [`Connection::flush`] to write, or for the hand-over to
    /// hand over.
    ///
    /// If the connection is closed while this waits for the socket, this does the same as
    /// [`Connection::send`].
    ///
    /// # Cancellation
    ///
    /// As with [`Connection::send`], message by message. If the future is dropped, or the send
    /// fails, before all of `msgs` are written:
    ///
    /// * the messages before the one that the connection was writing were written whole;
    /// * if the connection wrote part of that one, it writes the rest ahead of anything else that
    ///   it sends, and otherwise that one isn't sent;
    /// * the messages after it aren't sent.
    ///
    /// A send over a [`Socket`] of your own whose write half can't resume writes
    /// ([`WriteHalf::can_resume_writes`]) hands all of `msgs` to [`WriteHalf::send_messages`]
    /// instead. If it is dropped, or fails, the messages before the one that it was sending then
    /// have been sent in full, and that one may have been sent in part, which leaves the peer
    /// unable to make sense of anything sent on the connection after it.
    ///
    /// [`WriteHalf::can_resume_writes`]: socket::WriteHalf::can_resume_writes
    /// [`WriteHalf::send_messages`]: socket::WriteHalf::send_messages
    pub async fn send_all(&self, msgs: &[Message]) -> Result<()> {
        #[cfg(unix)]
        if !self.inner.cap_unix_fd && msgs.iter().any(|msg| !msg.data().fds().is_empty()) {
            return Err(Error::Unsupported);
        }
        if msgs.is_empty() {
            return Ok(());
        }

        self.write_until_closing(async |half| half.send_messages(msgs).await)
            .await
    }

    /// Write all that the connection hasn't written yet, waiting on the socket for as long as it
    /// takes, then flush the write half of the socket ([`WriteHalf::flush`]).
    ///
    /// What the connection hasn't written yet is the rest of a message that a send was dropped, or
    /// failed, in the middle of ([`Connection::send`] tells more), which
    /// [`Connection::unwritten_len`] counts. The next send writes it too, ahead of its own
    /// messages, so this is for a connection that is to send nothing more for a while, or for one
    /// that is about to be closed, whose peer would otherwise wait for the rest of that message.
    ///
    /// With the `handover` feature, on Linux, once a hand-over of the connection is prepared
    /// (`Connection::prepare_hand_over`), it is also the messages that sends kept, after that rest,
    /// as sends no longer wait for the socket, while this does.
    ///
    /// With the `handover` feature, on Linux, for a connection that took over another one
    /// (`Builder::take_over`), it is also, ahead of all else, what that one took to send and didn't
    /// write, which the peer may be waiting for.
    ///
    /// On a connection closed with [`Connection::close`], which lets go of what is left, this fails
    /// with an I/O error of kind [`NotConnected`](io::ErrorKind::NotConnected). So does a flush
    /// that still has to wait for the socket as the connection is closed. The same goes for a
    /// connection whose socket zbus closed after an invalid message ([`Connection::is_closed`]). A
    /// connection whose peer went away keeps what is left, and this tries to write it, as a send
    /// would.
    ///
    /// This takes the turn to write that a send takes, so it waits for the sends before it, and
    /// those after it wait for it.
    ///
    /// # Cancellation
    ///
    /// The future can be dropped before it resolves, such as to bound the flush by a timeout. It
    /// leaves what it didn't write for the next send, or flush, to write, ahead of anything else.
    /// The same goes for a flush that fails, on an I/O error.
    ///
    /// [`WriteHalf::flush`]: socket::WriteHalf::flush
    pub async fn flush(&self) -> Result<()> {
        self.write_until_closing(async |half| half.flush().await)
            .await
    }

    /// Run `write` with the write half of the connection locked. This counts as activity on the
    /// connection ([`Connection::monitor_activity`]).
    ///
    /// A close of the connection waits for the same lock. So `write` fails if it has to wait for
    /// the socket while the connection is being closed.
    async fn write_until_closing<F>(&self, write: F) -> Result<()>
    where
        F: AsyncFnOnce(&mut SocketWrite) -> Result<()>,
    {
        let status = &self.inner.socket_status;
        status.activity_event.notify(usize::MAX);
        let mut half = self.inner.socket_write.lock().await;
        let writing = pin!(write(&mut half));

        status
            .closing
            .run_until_raised(writing)
            .await
            .unwrap_or_else(|| Err(socket_write::closed().into()))
    }

    /// How many bytes the connection took to send and hasn't written yet.
    ///
    /// That is the rest of a message that a send was dropped, or failed, in the middle of
    /// ([`Connection::send`] tells more), which the next send writes ahead of its own messages, and
    /// so does [`Connection::flush`]. While a send is under way, this counts what is left of the
    /// message that the send is in the middle of, if any, but not the messages that the send is
    /// yet to write any of.
    ///
    /// With the `handover` feature, on Linux, once a hand-over of the connection is prepared
    /// (`Connection::prepare_hand_over`), this also counts the messages that sends kept, whole,
    /// from the moment that a send kept them.
    ///
    /// With the `handover` feature, on Linux, for a connection that took over another one
    /// (`Builder::take_over`), it also counts what that one took to send and didn't write, from the
    /// moment that it is built.
    ///
    /// [`Connection::close`] lets go of these bytes, and so does zbus if it closes the socket after
    /// an invalid message ([`Connection::is_closed`]). The peer going away doesn't, so they stay
    /// counted for as long as no write takes them.
    pub fn unwritten_len(&self) -> usize {
        self.inner.socket_status.unwritten.load(Ordering::Relaxed)
    }

    /// Prepare this connection to be handed over ([`Connection::hand_over`]): from now on, for
    /// good, no send waits for the socket to take what it sends.
    ///
    /// A peer that doesn't read holds a send up for as long as it likes, as the socket takes no
    /// more than its buffer holds. A service that is about to hand its connections over, such as to
    /// restart, would then wait for the slowest of its peers to read what it sends them meanwhile.
    /// Once the connection is prepared, each send writes what the socket takes at once, and keeps
    /// the rest, in order, ahead of the sends after it, which do the same: the next send writes
    /// what is kept first, as far as the socket takes it then, and [`Connection::flush`] writes all
    /// of it, waiting on the socket for as long as it takes. A send that waits for the socket as
    /// this is called stops waiting the same way. Nothing bounds what the sends keep, which
    /// [`Connection::unwritten_len`] counts. The connection reads on, as before, and a hand-over,
    /// which prepares the connection first, as this does, hands over what the sends kept, for the
    /// connection that takes over to write.
    ///
    /// This can't be undone. It returns `true` once the connection is prepared, the second time
    /// too, which changes nothing. That is so over the sockets that zbus creates, a `Channel` among
    /// them, and over a write half of your own that can resume writes
    /// ([`WriteHalf::can_resume_writes`]). A channel takes each message whole or not at all, and a
    /// peer that doesn't read fills it up as it does a socket: what a send to a full channel keeps
    /// is whole messages, which wait for room. Over a [`Socket`] of your own whose write half can't
    /// resume writes, this returns `false`, changing nothing, as a send over it has to wait for the
    /// half.
    ///
    /// So `true` says that no send waits for the socket any more, and not that the connection can
    /// be handed over: a hand-over goes to the file descriptor store of systemd, which takes no
    /// `Channel`, and no socket of your own, so [`Connection::hand_over`] fails with
    /// [`Error::Unsupported`] for a connection over one of those, prepared or not.
    ///
    /// This method is only available on Linux, with the `handover` feature.
    ///
    /// [`WriteHalf::can_resume_writes`]: socket::WriteHalf::can_resume_writes
    #[cfg(all(target_os = "linux", feature = "handover"))]
    pub fn prepare_hand_over(&self) -> bool {
        let inner = &*self.inner;
        if !inner.can_prepare_hand_over {
            return false;
        }
        inner.socket_status.prepared.raise_permanently();

        true
    }

    /// Send a method call.
    ///
    /// Create a method-call message, send it over the connection, then wait for the reply.
    ///
    /// On successful reply, an `Ok(Message)` is returned. On error, an `Err` is returned. D-Bus
    /// error replies whose name is defined by [`crate::fdo::Error`] are returned as
    /// [`Error::FDO`], and all other error replies are returned as [`Error::MethodError`].
    pub async fn call_method<'d, 'p, 'i, 'm, D, P, I, M, B>(
        &self,
        destination: Option<D>,
        path: P,
        interface: Option<I>,
        method_name: M,
        body: &B,
    ) -> Result<Message>
    where
        D: TryInto<BusName<'d>>,
        P: TryInto<ObjectPath<'p>>,
        I: TryInto<InterfaceName<'i>>,
        M: TryInto<MemberName<'m>>,
        D::Error: Into<Error>,
        P::Error: Into<Error>,
        I::Error: Into<Error>,
        M::Error: Into<Error>,
        B: serde::ser::Serialize + crate::DynamicType,
    {
        let method = self
            .call_method_raw(
                destination,
                path,
                interface,
                method_name,
                Flags::empty(),
                body,
            )
            .await?
            .expect("no reply");

        self.wait_for_reply(method).await
    }

    /// Send a method call.
    ///
    /// Send the given message, which must be a method call, over the connection and return an
    /// object that allows the reply to be retrieved.  Typically you'd want to use
    /// [`Connection::call_method`] instead.
    ///
    /// If the `flags` do not contain `Flags::NO_REPLY_EXPECTED`, the return value is
    /// guaranteed to be `Ok(Some(_))`, if there was no error encountered.
    ///
    /// INTERNAL NOTE: If this method is ever made pub, flags should become `MethodFlags`.
    pub(crate) async fn call_method_raw<'d, 'p, 'i, 'm, D, P, I, M, B>(
        &self,
        destination: Option<D>,
        path: P,
        interface: Option<I>,
        method_name: M,
        flags: Flags,
        body: &B,
    ) -> Result<Option<PendingMethodCall>>
    where
        D: TryInto<BusName<'d>>,
        P: TryInto<ObjectPath<'p>>,
        I: TryInto<InterfaceName<'i>>,
        M: TryInto<MemberName<'m>>,
        D::Error: Into<Error>,
        P::Error: Into<Error>,
        I::Error: Into<Error>,
        M::Error: Into<Error>,
        B: serde::ser::Serialize + crate::DynamicType,
    {
        let destination = destination
            .map(TryInto::try_into)
            .transpose()
            .map_err(Into::into)?;
        let path = path.try_into().map_err(Into::into)?;
        let interface = interface
            .map(TryInto::try_into)
            .transpose()
            .map_err(Into::into)?;
        let method_name = method_name.try_into().map_err(Into::into)?;
        let msg = self
            .method_call_builder(destination, path, interface, method_name, flags)
            .build(body)?;

        self.send_method_call(msg, flags).await
    }

    /// The builder for a method call message from this connection.
    ///
    /// The generic entry points convert their arguments and serialize the body; everything else
    /// about sending a method call lives here and in [`Self::send_method_call`], compiled once.
    fn method_call_builder<'b>(
        &'b self,
        destination: Option<BusName<'b>>,
        path: ObjectPath<'b>,
        interface: Option<InterfaceName<'b>>,
        method_name: MemberName<'b>,
        flags: Flags,
    ) -> message::Builder<'b> {
        let mut builder = Message::method_call(path, method_name);
        if let Some(sender) = self.unique_name() {
            builder = builder.sender(sender)
        }
        if let Some(destination) = destination {
            builder = builder.destination(destination)
        }
        if let Some(interface) = interface {
            builder = builder.interface(interface)
        }

        builder.with_flags(flags)
    }

    /// Send a method call message and register for its reply, unless none is expected.
    async fn send_method_call(
        &self,
        msg: Message,
        flags: Flags,
    ) -> Result<Option<PendingMethodCall>> {
        if flags.contains(Flags::NO_REPLY_EXPECTED) {
            self.send(&msg).await?;

            Ok(None)
        } else {
            let pending_call = self.register_for_reply(&msg)?;
            self.send(&msg).await?;

            Ok(Some(pending_call))
        }
    }

    /// Register for the reply to `call`, a method call that the connection is about to send, for
    /// [`Connection::wait_for_reply`] to wait for.
    fn register_for_reply(&self, call: &Message) -> Result<PendingMethodCall> {
        let serial = call.primary_header().serial_num();
        let pending_call = self.inner.pending_method_calls.register_call(serial)?;
        // The reader fails the calls that wait for their replies once it stops, which can be a
        // while after it was asked to, but a call made since is not to go out at all.
        #[cfg(all(target_os = "linux", feature = "handover"))]
        self.inner.socket_status.stop.ensure_reading()?;

        Ok(pending_call)
    }

    /// Wait for the reply to `call`, a method call that the connection sent, for as long as the
    /// method timeout of the connection allows, if it has one.
    async fn wait_for_reply(&self, call: PendingMethodCall) -> Result<Message> {
        match self.method_timeout() {
            Some(timeout) => self.inner.runtime.timeout(call, timeout).await,
            None => call.await,
        }
    }

    /// Emit a signal.
    ///
    /// Create a signal message, and send it over the connection.
    pub async fn emit_signal<'d, 'p, 'i, 'm, D, P, I, M, B>(
        &self,
        destination: Option<D>,
        path: P,
        interface: I,
        signal_name: M,
        body: &B,
    ) -> Result<()>
    where
        D: TryInto<BusName<'d>>,
        P: TryInto<ObjectPath<'p>>,
        I: TryInto<InterfaceName<'i>>,
        M: TryInto<MemberName<'m>>,
        D::Error: Into<Error>,
        P::Error: Into<Error>,
        I::Error: Into<Error>,
        M::Error: Into<Error>,
        B: serde::ser::Serialize + crate::DynamicType,
    {
        let destination = destination
            .map(TryInto::try_into)
            .transpose()
            .map_err(Into::into)?;
        let path = path.try_into().map_err(Into::into)?;
        let interface = interface.try_into().map_err(Into::into)?;
        let signal_name = signal_name.try_into().map_err(Into::into)?;
        let is_properties_changed = is_properties_changed(&interface, &signal_name);
        let m = self
            .signal_builder(destination, path, interface, signal_name)
            .build(body)?;

        self.send_signal(&m, is_properties_changed).await
    }

    /// Send `signal`. The object server also records it if it's a `PropertiesChanged` signal.
    ///
    /// To find out by itself whether it is one, this would have to parse the header of the message.
    /// That would slow down all signals.
    pub(crate) async fn send_signal(
        &self,
        signal: &Message,
        is_properties_changed: bool,
    ) -> Result<()> {
        if is_properties_changed {
            #[cfg(feature = "service")]
            if let Some(server) = self.inner.object_server.get() {
                return server.send_properties_changed(self, signal, None).await;
            }
        }

        self.send(signal).await
    }

    /// The builder for a signal message from this connection.
    ///
    /// Kept non-generic so that it is compiled once; see [`Self::method_call_builder`].
    pub(crate) fn signal_builder<'b>(
        &'b self,
        destination: Option<BusName<'b>>,
        path: ObjectPath<'b>,
        interface: InterfaceName<'b>,
        signal_name: MemberName<'b>,
    ) -> message::Builder<'b> {
        let mut builder = Message::signal(path, interface, signal_name);
        if let Some(sender) = self.unique_name() {
            builder = builder.sender(sender);
        }
        if let Some(destination) = destination {
            builder = builder.destination(destination);
        }

        builder
    }

    /// Reply to a message.
    ///
    /// Given an existing message (likely a method call), send a reply back to the caller with the
    /// given `body`.
    pub async fn reply<B>(&self, call: &zbus::message::Header<'_>, body: &B) -> Result<()>
    where
        B: serde::ser::Serialize + crate::DynamicType,
    {
        let m = self.reply_message(Message::method_return(call), &mut |b| b.build(body))?;
        self.send(&m).await
    }

    /// Reply an error to a message.
    ///
    /// Given an existing message (likely a method call), send an error reply back to the caller
    /// with the given `error_name` and `body`.
    pub async fn reply_error<'e, E, B>(
        &self,
        call: &zbus::message::Header<'_>,
        error_name: E,
        body: &B,
    ) -> Result<()>
    where
        B: serde::ser::Serialize + crate::DynamicType,
        E: TryInto<ErrorName<'e>>,
        E::Error: Into<Error>,
    {
        let m = self.reply_message(Message::error(call, error_name), &mut |b| b.build(body))?;
        self.send(&m).await
    }

    /// Build a reply from `builder`, with this connection's unique name as the sender.
    ///
    /// The body is written through a trait object so that this is compiled once rather than once
    /// per body type.
    fn reply_message<'b>(
        &'b self,
        mut builder: message::Builder<'b>,
        build: &mut dyn FnMut(message::Builder<'_>) -> Result<Message>,
    ) -> Result<Message> {
        if let Some(sender) = self.unique_name() {
            builder = builder.sender(sender);
        }
        build(builder)
    }

    /// Reply an error to a message.
    ///
    /// Given an existing message (likely a method call), send an error reply back to the caller
    /// using one of the standard interface reply types.
    pub async fn reply_dbus_error(
        &self,
        call: &zbus::message::Header<'_>,
        err: impl DBusError,
    ) -> Result<()> {
        let m = err.create_reply(call)?;
        self.send(&m).await
    }

    /// Check if `self` is a connection to a message bus.
    ///
    /// This will return `false` for p2p connections. When the `p2p` feature is disabled, this will
    /// always return `true`.
    pub fn is_bus(&self) -> bool {
        #[cfg(feature = "p2p")]
        {
            self.inner.bus_conn
        }
        #[cfg(not(feature = "p2p"))]
        {
            true
        }
    }

    /// The unique name of the connection, if set/applicable.
    ///
    /// The unique name is assigned by the message bus.
    pub fn unique_name(&self) -> Option<&OwnedUniqueName> {
        self.inner.unique_name.get()
    }

    /// Set the unique name of the connection (if not already set).
    ///
    /// This is mainly provided for bus implementations. All other users should not need to use this
    /// method. Hence why this method is only available when the `bus-impl` feature is enabled.
    ///
    /// # Panics
    ///
    /// This method panics if the unique name is already set. It will always panic if the connection
    /// is to a message bus as it's the bus that assigns peers their unique names.
    #[cfg(feature = "bus-impl")]
    #[deprecated(
        since = "6.6.0",
        note = "Only a bus gives a connection a unique name of its choosing, and a bus implements \
                that itself. This will be removed in zbus 7."
    )]
    pub fn set_unique_name<U>(&self, unique_name: U) -> Result<()>
    where
        U: TryInto<OwnedUniqueName>,
        U::Error: Into<Error>,
    {
        let name = unique_name.try_into().map_err(Into::into)?;
        self.set_unique_name_(name);

        Ok(())
    }

    /// The capacity of the main (unfiltered) queue.
    pub fn max_queued(&self) -> NonZeroUsize {
        self.inner.msg_receiver.capacity()
    }

    /// Set the capacity of the main (unfiltered) queue.
    ///
    /// The queue is shared by all the clones of this connection and by every [`MessageStream`]
    /// created from it without a match rule, so the new capacity applies to all of them.
    ///
    /// Unlike [`MessageStream::set_max_queued`], this can lower the capacity. A message stays in
    /// the queue until every stream that was there when it arrived has received it, so if `max` is
    /// below the number of messages that are queued, the oldest ones are dropped, leaving the
    /// newest `max`. A stream that had not received a dropped message skips it without any
    /// indication, and carries on with the first message that is left.
    ///
    /// [`MessageStream`]: crate::MessageStream
    /// [`MessageStream::set_max_queued`]: crate::MessageStream::set_max_queued
    pub fn set_max_queued(&mut self, max: NonZeroUsize) {
        self.inner.msg_receiver.clone().set_capacity(max);
    }

    /// The server's GUID.
    pub fn server_guid(&self) -> &OwnedGuid {
        &self.inner.server_guid
    }

    /// Spawns `future` on the runtime this connection runs on, under the diagnostic name `name`.
    ///
    /// Hidden because it exists for zbus's own tests, which have to run a future alongside a
    /// connection on whatever runtime that connection was built with. It is not part of the
    /// public API and may change or go without notice.
    #[doc(hidden)]
    pub fn spawn<T>(
        &self,
        name: impl Into<Cow<'static, str>>,
        future: impl Future<Output = T> + Send + 'static,
    ) -> impl traits::TaskHandle<T>
    where
        T: Send + 'static,
    {
        self.inner.runtime.spawn(name, future)
    }

    /// The runtime this connection runs on.
    pub(crate) fn runtime(&self) -> &Runtime {
        &self.inner.runtime
    }

    /// Get a reference to the associated [`ObjectServer`].
    ///
    /// The `ObjectServer` is created on-demand.
    ///
    /// The `ObjectServer` starts listening for method calls in the background, so calls that
    /// arrive before it does go unanswered. Callers that reach the connection through a
    /// well-known name requested after the interfaces are registered do not run into this, but
    /// the peer of a peer-to-peer connection, or a caller of the unique name of the connection,
    /// can. The interfaces registered through [`Builder::serve_at`] are served from the start, as
    /// the `ObjectServer` then listens before the connection reads any message.
    ///
    /// **Note**: Once the `ObjectServer` is created, it will be replying to all method calls
    /// received on `self`. If you want to manually reply to method calls, do not use this
    /// method (or any of the `ObjectServer` related API).
    #[cfg(feature = "service")]
    pub fn object_server(&self) -> &ObjectServer {
        self.ensure_object_server(true)
    }

    /// The method calls that the object server has under way, and those that it leaves as the
    /// connection is handed over.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    pub(crate) fn calls(&self) -> &Arc<Calls> {
        self.inner.calls.get_or_create()
    }

    /// Have the method calls under way include the work that a method leaves to be done once
    /// its call is answered, until what this gives is dropped. It gives nothing on a connection
    /// with no object server, which has no calls.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    pub(crate) fn follow_up(&self) -> Option<UnderWay> {
        self.inner.calls.of_object_server().map(Calls::follow_up)
    }

    #[cfg(feature = "service")]
    pub(crate) fn ensure_object_server(&self, start: bool) -> &ObjectServer {
        self.inner
            .object_server
            .get_or_init(move || self.setup_object_server(start, None))
    }

    #[cfg(feature = "service")]
    fn setup_object_server(&self, start: bool, started_event: Option<Event>) -> ObjectServer {
        if start {
            self.start_object_server(started_event);
        }

        ObjectServer::new(self)
    }

    #[cfg(feature = "service")]
    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self)))]
    pub(crate) fn start_object_server(&self, started_event: Option<Event>) {
        self.inner.object_server_dispatch_task.get_or_init(|| {
            trace!("starting ObjectServer task");
            let weak_conn = WeakConnection::from(self);
            // The task takes the method calls from here on, and has ended once `taking` is
            // dropped, whether it ever ran or not.
            #[cfg(all(target_os = "linux", feature = "handover"))]
            let (calls, mut taking) = (self.calls().clone(), self.calls().start());

            self.inner.runtime.spawn(
                "obj_server_task",
                async move {
                    let stream = match weak_conn.upgrade() {
                        Some(conn) => {
                            let mut builder = MatchRule::builder().msg_type(Type::MethodCall);
                            // Without a bus, the unique name can still be set later. The loop below
                            // then checks the destination of each call.
                            if conn.is_bus()
                                && let Some(unique_name) = conn.unique_name()
                            {
                                builder = builder.destination(&**unique_name);
                            }
                            let rule = builder
                                .build()
                                .expect("a unique name is a valid destination");
                            match conn.add_match(rule.into(), None).await {
                                Ok(stream) => stream,
                                Err(e) => {
                                    // Very unlikely but can happen I guess if connection is closed.
                                    debug!("Failed to create message stream: {}", e);

                                    return;
                                }
                            }
                        }
                        None => {
                            trace!("Connection is gone, stopping associated object server task");

                            return;
                        }
                    };
                    // The task keeps the stream in `taking`, which leaves what is queued on it
                    // as the task ends while the connection is handed over, and takes the calls
                    // that the connection took over first.
                    #[cfg(all(target_os = "linux", feature = "handover"))]
                    let mut stream = handover::HandedFirst::new(
                        &mut taking.handed,
                        taking.stream.insert(stream),
                    );
                    #[cfg(not(all(target_os = "linux", feature = "handover")))]
                    let mut stream = stream;
                    if let Some(started_event) = started_event {
                        started_event.notify(1);
                    }

                    trace!("waiting for incoming method call messages..");
                    while let Some(msg) = next(&mut stream).await.and_then(|m| {
                        if let Err(e) = &m {
                            debug!("Error while reading from object server stream: {:?}", e);
                        }
                        m.ok()
                    }) {
                        // The call is under way from here on, until it is answered, unless the
                        // connection is being handed over, which leaves the call for the object
                        // server of the connection that takes over.
                        #[cfg(all(target_os = "linux", feature = "handover"))]
                        let Some(under_way) = calls.take(&msg) else {
                            continue;
                        };
                        if let Some(conn) = weak_conn.upgrade() {
                            let hdr = msg.header();
                            if !conn.serves_calls_to(hdr.destination()).await {
                                trace!(
                                    "Got a method call for a different destination: {:?}",
                                    hdr.destination()
                                );

                                continue;
                            }
                            let server = conn.object_server();
                            let dispatched = server.dispatch_call(
                                &conn,
                                &msg,
                                &hdr,
                                #[cfg(all(target_os = "linux", feature = "handover"))]
                                under_way,
                            );
                            if let Err(e) = dispatched.await {
                                debug!(
                                    "Error dispatching message. Message: {:?}, error: {:?}",
                                    msg, e
                                );
                            }
                        } else {
                            // If connection is completely gone, no reason to keep running the task
                            // anymore.
                            trace!("Connection is gone, stopping associated object server task");
                            break;
                        }
                    }
                }
                .instrument(info_span!("obj_server_task")),
            )
        });
    }

    /// Whether the object server serves the method calls to `destination` that come in.
    #[cfg(feature = "service")]
    async fn serves_calls_to(&self, destination: Option<&BusName<'_>>) -> bool {
        // A bus only sends us method calls destined to us.
        if self.is_bus() {
            return true;
        }

        match destination {
            None => true,
            Some(BusName::Unique(name)) => self.unique_name().is_none_or(|ours| ours == name),
            Some(BusName::WellKnown(name)) => {
                let names = self.inner.registered_names.lock().await;

                // The destination doesn't matter if no name has been registered. The name is then
                // probably registered through external means.
                names.is_empty() || names.contains_key(name)
            }
        }
    }

    pub(crate) async fn add_match(
        &self,
        rule: OwnedMatchRule,
        max_queued: Option<NonZeroUsize>,
    ) -> Result<Receiver<Result<Message>>> {
        use std::collections::hash_map::Entry;

        // A connection asked to stop reading makes no more streams, though its reader may be yet
        // to stop and close the channels of the others.
        #[cfg(all(target_os = "linux", feature = "handover"))]
        self.inner.socket_status.stop.ensure_reading()?;
        if self.inner.msg_senders.lock().await.is_empty() {
            return Err(self.reader_ended_error());
        }

        let mut subscriptions = self.inner.subscriptions.lock().await;
        let entry = match subscriptions.entry(rule.clone()) {
            // The bus may or may not have a rule whose streams are all gone, but whose removal it
            // answered no to, or that was given up on. Such a rule is added afresh, so that the bus
            // has it for sure, and a hand-over counts each time that the bus may have it, to remove
            // it as many times.
            Entry::Occupied(e) if e.get().0 == 0 => {
                e.remove();
                self.inner
                    .msg_senders
                    .lock()
                    .await
                    .remove(&Some(rule.clone()));

                subscriptions.entry(rule.clone())
            }
            entry => entry,
        };
        match entry {
            Entry::Vacant(e) => {
                let max_queued = max_queued.unwrap_or(DEFAULT_MAX_QUEUED);
                let (sender, mut receiver) = channel(max_queued);
                receiver.set_await_active(false);
                if self.adds_at_bus(e.key()) {
                    // Counted before the call is sent, as the bus may add the rule whether its
                    // answer comes or not.
                    #[cfg(all(target_os = "linux", feature = "handover"))]
                    self.asked_to_add(e.key());
                    let added = self
                        .call_method(
                            Some("org.freedesktop.DBus"),
                            "/org/freedesktop/DBus",
                            Some("org.freedesktop.DBus"),
                            "AddMatch",
                            &e.key(),
                        )
                        .await;
                    #[cfg(all(target_os = "linux", feature = "handover"))]
                    if let Err(error) = &added
                        && handover::answered(error)
                    {
                        self.refused_or_removed(e.key());
                    }
                    added?;
                }
                // The reader may have ended or stopped in the meantime, and closed the channels of
                // the others. The subscription is only recorded once its channel is in place.
                {
                    let mut senders = self.inner.msg_senders.lock().await;
                    if senders.is_empty() {
                        return Err(self.reader_ended_error());
                    }
                    senders.insert(Some(rule), sender);
                }
                e.insert((1, receiver.clone().deactivate()));

                Ok(receiver)
            }
            Entry::Occupied(mut e) => {
                let (num_subscriptions, receiver) = e.get_mut();
                *num_subscriptions += 1;
                if let Some(max_queued) = max_queued
                    && max_queued > receiver.capacity()
                {
                    receiver.set_capacity(max_queued);
                }

                Ok(receiver.activate_cloned())
            }
        }
    }

    /// The error of a stream that can't be made, as the reader closed the channels of the others.
    fn reader_ended_error(&self) -> Error {
        #[cfg(all(target_os = "linux", feature = "handover"))]
        if let Err(e) = self.inner.socket_status.stop.ensure_reading() {
            return e;
        }

        // The reader ended on an error.
        Error::InputOutput(Arc::new(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "Socket reader task has errored out",
        )))
    }

    pub(crate) async fn remove_match(&self, rule: OwnedMatchRule) -> Result<bool> {
        use std::collections::hash_map::Entry;
        // The rules of a connection that a hand-over asked to stop reading, or whose reader came
        // to the end of the input, as where its peer closed its end, or that was handed over, are
        // the hand-over's to remove, as the connection reads no answer from the bus any more: a
        // stream that the stop or the end of the input ends, and that its program or the task that
        // watched a name then drops, leaves its rule to the hand-over. Nor does this wait for the
        // lock, which a call that adds a rule and that was given up on may hold for good.
        #[cfg(all(target_os = "linux", feature = "handover"))]
        {
            let stop = &self.inner.socket_status.stop;
            if stop.asked() || stop.ended_streams() || stop.handed_over() {
                return Ok(false);
            }
        }
        let mut subscriptions = self.inner.subscriptions.lock().await;
        // TODO when it becomes stable, use HashMap::raw_entry and only require expr: &str
        // (both here and in add_match)
        match subscriptions.entry(rule) {
            Entry::Vacant(_) => Ok(false),
            Entry::Occupied(mut e) => {
                let rule = e.key().inner().clone();
                e.get_mut().0 -= 1;
                if e.get().0 == 0 {
                    if self.adds_at_bus(&rule) {
                        let removed = self
                            .call_method(
                                Some("org.freedesktop.DBus"),
                                "/org/freedesktop/DBus",
                                Some("org.freedesktop.DBus"),
                                "RemoveMatch",
                                &rule,
                            )
                            .await;
                        // The bus has the rule no more once it removed it, or answered that it
                        // doesn't have it. Any other answer may leave the rule with the bus:
                        // dbus-daemon answers no where it runs out of memory before it removes it.
                        #[cfg(all(target_os = "linux", feature = "handover"))]
                        if removed.as_ref().err().is_none_or(handover::rule_not_found) {
                            self.refused_or_removed(e.key());
                        }
                        removed?;
                    }
                    e.remove();
                    self.inner
                        .msg_senders
                        .lock()
                        .await
                        .remove(&Some(rule.into()));
                }
                Ok(true)
            }
        }
    }

    pub(crate) fn queue_remove_match(&self, rule: OwnedMatchRule) {
        let conn = self.clone();
        let task_name = format!("Remove match `{}`", *rule);
        // Nobody is waiting for the outcome: the stream that held the rule is already gone.
        let remove_match = async move {
            let _ = conn.remove_match(rule).await;
        }
        .instrument(trace_span!("{}", task_name));
        self.inner.runtime.spawn(task_name, remove_match).detach()
    }

    /// Whether [`Connection::add_match`] adds `rule` at the bus, with `AddMatch`: a rule of
    /// signals, on a connection to a bus. The connection takes the other messages that a rule asks
    /// for out of those that it reads anyway.
    fn adds_at_bus(&self, rule: &MatchRule<'_>) -> bool {
        self.is_bus() && rule.msg_type().unwrap_or(Type::Signal) == Type::Signal
    }

    /// The method_timeout (if any). See [Builder::method_timeout] for details.
    pub fn method_timeout(&self) -> Option<Duration> {
        self.inner.method_timeout
    }

    pub(crate) async fn new(
        auth: Authenticated,
        writes: Option<socket::Writes>,
        #[cfg(all(target_os = "linux", feature = "handover"))] source: Option<(
            IoSource,
            SocketKind,
        )>,
        #[cfg(all(target_os = "linux", feature = "handover"))] unwritten: socket_write::Unwritten,
        #[allow(unused)] bus_connection: bool,
        runtime: Runtime,
        method_timeout: Option<Duration>,
    ) -> Result<Self> {
        #[cfg(unix)]
        let cap_unix_fd = auth.cap_unix_fd;

        macro_rules! create_msg_broadcast_channel {
            ($size:expr) => {{
                let (msg_sender, msg_receiver) = channel($size);
                let mut msg_receiver = msg_receiver.deactivate();
                msg_receiver.set_await_active(false);

                (msg_sender, msg_receiver)
            }};
        }
        // The unfiltered message channel.
        let (msg_sender, msg_receiver) = create_msg_broadcast_channel!(DEFAULT_MAX_QUEUED);
        let mut msg_senders = HashMap::new();
        msg_senders.insert(None, msg_sender);

        let msg_senders = Arc::new(Mutex::new(msg_senders));
        let pending_method_calls = PendingMethodCalls::default();
        let subscriptions = Mutex::new(HashMap::new());
        let socket_status = Arc::new(SocketStatus {
            activity_event: Event::new(),
            closed: AtomicBool::new(false),
            closed_event: Event::new(),
            unwritten: AtomicUsize::new(0),
            closing: Default::default(),
            #[cfg(all(target_os = "linux", feature = "handover"))]
            stop: StopStatus::new(),
            #[cfg(all(target_os = "linux", feature = "handover"))]
            prepared: Default::default(),
        });
        let socket_write = SocketWrite::new(
            auth.socket_write,
            writes,
            socket_status.clone(),
            #[cfg(all(target_os = "linux", feature = "handover"))]
            source,
            #[cfg(all(target_os = "linux", feature = "handover"))]
            unwritten,
        );
        #[cfg(all(target_os = "linux", feature = "handover"))]
        let can_prepare_hand_over = socket_write.can_prepare_hand_over();
        #[cfg(all(target_os = "linux", feature = "handover"))]
        let savable = socket_write.source().is_some();

        let connection = Self {
            inner: Arc::new(ConnectionInner {
                socket_status,
                socket_write: Arc::new(Mutex::new(socket_write)),
                #[cfg(all(target_os = "linux", feature = "handover"))]
                can_prepare_hand_over,
                #[cfg(all(target_os = "linux", feature = "handover"))]
                savable,
                server_guid: auth.server_guid,
                #[cfg(unix)]
                cap_unix_fd,
                #[cfg(feature = "p2p")]
                bus_conn: bus_connection,
                unique_name: OnceLock::new(),
                subscriptions,
                #[cfg(all(target_os = "linux", feature = "handover"))]
                rules_at_bus: Default::default(),
                #[cfg(feature = "service")]
                object_server: OnceLock::new(),
                #[cfg(feature = "service")]
                object_server_dispatch_task: OnceLock::new(),
                #[cfg(feature = "service")]
                serves_calls_sequentially: AtomicBool::new(false),
                #[cfg(all(target_os = "linux", feature = "handover"))]
                calls: CallsSlot::default(),
                #[cfg(all(target_os = "linux", feature = "handover"))]
                writing_left: OnceLock::new(),
                socket_reader_task: OnceLock::new(),
                msg_senders,
                pending_method_calls,
                msg_receiver,
                registered_names: Mutex::new(HashMap::new()),
                name_requests: Mutex::new(()),
                #[cfg(all(target_os = "linux", feature = "handover"))]
                name_watches: Arc::default(),
                runtime,
                drop_event: Event::new(),
                method_timeout,
                credentials: auth
                    .peer_credentials
                    .map(|credentials| OnceLock::from(Arc::new(credentials)))
                    .unwrap_or_default(),
            }),
        };

        if let Some(unique_name) = auth.unique_name {
            connection.set_unique_name_(unique_name);
        }

        Ok(connection)
    }

    /// Create a `Connection` to the session/user message bus.
    pub async fn session() -> Result<Self> {
        Builder::session().build().await
    }

    /// Create a `Connection` to the system-wide message bus.
    pub async fn system() -> Result<Self> {
        Builder::system().build().await
    }

    /// A listener notified on the next activity on the connection.
    ///
    /// This function is meant for the caller to implement idle or timeout on inactivity.
    /// [`ActivityListener`] says what counts as activity, and what a notification does and does
    /// not tell.
    pub fn monitor_activity(&self) -> ActivityListener {
        ActivityListener(self.inner.socket_status.activity_event.listen())
    }

    /// Returns `true` if the connection has been closed.
    ///
    /// A connection is considered closed either when the remote peer disconnects or sends an
    /// invalid message, an I/O error occurs on the socket, or [`Connection::close`] is called.
    ///
    /// A connection to a bus ignores an invalid message instead, unless it's one of these:
    ///
    /// * A message of another version of the D-Bus protocol, or of an unknown byte order.
    /// * A message that is longer than D-Bus allows, or whose header fields are.
    /// * A message whose header fields aren't laid out as the D-Bus specification requires.
    /// * A message with an invalid or repeated `REPLY_SERIAL` or `UNIX_FDS` header field.
    /// * A message that came in without all of its file descriptors.
    /// * A message that a [`ReadHalf::receive_message`] of your own fails on, unless it leaves the
    ///   whole message in `already_received_bytes`, and its file descriptors in
    ///   `already_received_fds`.
    /// * A message whose body `Builder::validate_bodies` finds invalid.
    ///
    /// If an ignored message is a reply, the method call that its reply serial refers to fails.
    ///
    /// If an invalid message ends the connection, zbus then closes the socket, as
    /// [`Connection::close`] does. The peer sees the end of the connection, even if your program
    /// keeps the `Connection`. The close ends any send that still has to wait for the socket, and
    /// discards what the connection hasn't written yet ([`Connection::unwritten_len`]), such as the
    /// rest of a message whose send was dropped.
    ///
    /// zbus also closes the socket on an I/O error of the kind [`io::ErrorKind::InvalidData`], such
    /// as the one for too many file descriptors that belong to no message. If the peer disconnects,
    /// or if any other I/O error occurs, the socket stays open until your program closes the
    /// connection, or drops it.
    ///
    /// With the `handover` feature, on Linux, it is also closed once it was handed over
    /// (`Connection::hand_over`).
    ///
    /// [`ReadHalf::receive_message`]: socket::ReadHalf::receive_message
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Waits until the connection is closed.
    ///
    /// See [`Connection::is_closed`] for what closes a connection.
    ///
    /// Returns immediately if the connection is already closed.
    pub async fn closed(&self) {
        loop {
            let listener = self.inner.socket_status.closed_event.listen();
            if self.inner.socket_status.closed.load(Ordering::Acquire) {
                return;
            }
            listener.await;
        }
    }

    /// Return the peer credentials.
    ///
    /// The fields are populated on the best effort basis. Some or all fields may not even make
    /// sense for certain sockets or on certain platforms and hence will be set to `None`.
    ///
    /// This method caches the credentials on the first call for you. The server side of a
    /// peer-to-peer connection has them from its handshake already. Once they are known, this
    /// method doesn't wait for the socket, which a send to a peer that doesn't read can take long
    /// to be done with.
    ///
    /// # Caveats
    ///
    /// Currently `linux_security_label` field is not populated. The `unix_group_ids` field is only
    /// populated on Linux 4.13 and later, whose sockets alone tell the groups of the peer.
    pub async fn peer_creds(&self) -> io::Result<&Arc<ConnectionCredentials>> {
        if let Some(creds) = self.inner.credentials.get() {
            return Ok(creds);
        }
        let mut socket_write = self.inner.socket_write.lock().await;

        // Keeping the `socket_write` lock guard ensures that this isn't racy.
        if let Some(creds) = self.inner.credentials.get() {
            return Ok(creds);
        }

        self.inner
            .credentials
            .set(socket_write.peer_credentials().await.map(Arc::new)?)
            .expect("credentials cache set more than once");

        Ok(self
            .inner
            .credentials
            .get()
            .expect("credentials should have been set"))
    }

    /// Close the connection.
    ///
    /// After this call, all reading and writing operations will fail. What the connection hasn't
    /// written yet ([`Connection::unwritten_len`]) is let go of. Call [`Connection::flush`] first
    /// to have it written.
    ///
    /// This doesn't wait for the peer to read. A send, a flush or a method call that waits for the
    /// socket tries it once more. If it still has to wait, it fails with an I/O error of kind
    /// [`NotConnected`](io::ErrorKind::NotConnected).
    ///
    /// The close waits until then. So keep polling the future of such a send, flush or call, or
    /// drop it first. If you keep the future without polling it, such as in a `select!` whose
    /// branch awaits the close, the close waits for as long as you keep it.
    ///
    /// If the connection writes through a [`socket::WriteHalf`] of your own, the close takes as
    /// long as its [`close`](socket::WriteHalf::close) does.
    ///
    /// With the `handover` feature, on Linux, this does nothing to the socket of a connection that
    /// was handed over (`Connection::hand_over`), as the socket is no longer the connection's.
    ///
    /// # Cancellation
    ///
    /// If the future is dropped before it resolves, the connection can stay open. A send that
    /// waited for the socket can have failed all the same.
    pub async fn close(self) -> Result<()> {
        self.inner.socket_status.activity_event.notify(usize::MAX);
        let result = socket_write::close(&self.inner.socket_write, &self.inner.socket_status).await;
        self.inner
            .socket_status
            .closed
            .store(true, Ordering::Release);
        self.inner.socket_status.closed_event.notify(usize::MAX);

        match result {
            // The socket isn't connected any more, so nothing is left to close. That's the case if
            // the socket reader closed it after an invalid message, and the peer is gone too.
            Err(e) if e.kind() == io::ErrorKind::NotConnected => Ok(()),
            result => result.map_err(Into::into),
        }
    }

    /// Gracefully close the connection, waiting for all other references to be dropped.
    ///
    /// This will not disrupt any incoming or outgoing method calls, and will await their
    /// completion.
    ///
    /// # Caveats
    ///
    /// * This will not prevent new incoming messages from keeping the connection alive (and
    ///   indefinitely delaying this method's completion).
    ///
    /// * The shutdown will not complete until the underlying connection is fully dropped, so beware
    ///   of deadlocks if you are holding any other clones of this `Connection`.
    ///
    /// # Example
    ///
    /// ```
    /// # #[cfg(feature = "service")]
    /// # use std::error::Error;
    /// # #[cfg(feature = "service")]
    /// # use zbus::connection::Builder;
    /// # #[cfg(feature = "service")]
    /// # use zbus::interface;
    /// #
    /// # #[cfg(feature = "service")]
    /// # struct MyInterface;
    /// #
    /// # #[cfg(feature = "service")]
    /// # #[interface(name = "foo.bar.baz")]
    /// # impl MyInterface {
    /// #     async fn do_thing(&self) {}
    /// # }
    /// #
    /// # // The example serves an interface, which needs the `service` feature.
    /// # #[cfg(not(feature = "service"))]
    /// # fn main() {}
    /// # #[cfg(feature = "service")]
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn Error>> {
    /// let conn = Builder::session()
    ///     .name("foo.bar.baz")
    ///     .serve_at("/foo/bar/baz", MyInterface)
    ///     .build()
    ///     .await?;
    ///
    /// # let some_exit_condition = std::future::ready(());
    /// some_exit_condition.await;
    ///
    /// conn.graceful_shutdown().await;
    /// #
    /// # Ok(())
    /// # }
    /// ```
    pub async fn graceful_shutdown(self) {
        let listener = self.inner.drop_event.listen();
        drop(self);
        listener.await;
    }

    pub(crate) fn init_socket_reader(
        &self,
        socket_read: Box<dyn socket::ReadHalf>,
        already_read: Vec<u8>,
        #[cfg(unix)] already_received_fds: Vec<std::os::fd::OwnedFd>,
        #[cfg(feature = "bus-impl")] validate_bodies: bool,
    ) {
        let inner = &self.inner;
        #[cfg(all(target_os = "linux", feature = "handover"))]
        inner
            .socket_status
            .stop
            .can_stop
            .store(socket_read.can_take_unread(), Ordering::Release);
        let reader = SocketReader::new(
            self,
            socket_read,
            already_read,
            #[cfg(unix)]
            already_received_fds,
            #[cfg(feature = "bus-impl")]
            validate_bodies,
        );
        inner
            .socket_reader_task
            .set(reader.spawn(&inner.runtime))
            .expect("Attempted to set `socket_reader_task` twice");
    }

    fn set_unique_name_(&self, name: OwnedUniqueName) {
        self.inner
            .unique_name
            .set(name)
            // programmer (probably our) error if this fails.
            .expect("unique name already set");
    }
}

// Internal API that allows keeping a weak connection ref around.
#[cfg(feature = "comms")]
#[derive(Debug, Clone)]
pub(crate) struct WeakConnection {
    inner: Weak<ConnectionInner>,
}

#[cfg(feature = "comms")]
impl WeakConnection {
    /// Upgrade to a Connection.
    pub fn upgrade(&self) -> Option<Connection> {
        self.inner.upgrade().map(|inner| Connection { inner })
    }
}

#[cfg(feature = "comms")]
impl From<&Connection> for WeakConnection {
    fn from(conn: &Connection) -> Self {
        Self {
            inner: Arc::downgrade(&conn.inner),
        }
    }
}

/// Whether the signal `name` of `interface` is `PropertiesChanged`.
#[cfg(feature = "comms")]
pub(crate) fn is_properties_changed(interface: &InterfaceName<'_>, name: &MemberName<'_>) -> bool {
    *interface == "org.freedesktop.DBus.Properties" && *name == "PropertiesChanged"
}

#[cfg(feature = "comms")]
#[cfg(test)]
mod tests;

// Every pipe here is a real socket, which only a backend can create.
#[cfg(feature = "p2p")]
#[cfg(all(test, any(feature = "default-rt", feature = "tokio")))]
mod p2p_tests;

#[cfg(all(test, unix, feature = "p2p"))]
mod test_utils;
