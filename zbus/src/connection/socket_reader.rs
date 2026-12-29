use std::{
    collections::HashMap,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
#[cfg(all(target_os = "linux", feature = "handover"))]
use std::{
    future::{Future, poll_fn},
    mem,
    pin::{Pin, pin},
    task::Poll,
};

use zruntime::sync::Event;
#[cfg(all(target_os = "linux", feature = "handover"))]
use zruntime::sync::EventListener;

use crate::{
    Connection, Error, Message, OwnedMatchRule,
    connection::{MsgBroadcaster, PendingMethodCalls},
    log::{debug, trace},
    message::{Sequence, Type, header::PROTOCOL_VERSION},
    runtime::{Runtime, Task, locks::Mutex},
};

#[cfg(all(target_os = "linux", feature = "handover"))]
use super::handover::{ReadParts, ReaderEnd, StopStatus, ends_input, stopped_error};
use super::{
    WeakConnection,
    socket::{ReadHalf, drop_ignored_message},
    socket_write::{self, Flag},
};

#[derive(Debug)]
pub(crate) struct SocketReader {
    /// The read half of the socket, until the reader stops and leaves it to the connection.
    socket: Option<Box<dyn ReadHalf>>,
    /// The connection, if the program still has it.
    conn: WeakConnection,
    senders: Arc<Mutex<HashMap<Option<OwnedMatchRule>, MsgBroadcaster>>>,
    pending_method_calls: PendingMethodCalls,
    already_received_bytes: Vec<u8>,
    #[cfg(unix)]
    already_received_fds: Vec<std::os::fd::OwnedFd>,
    prev_seq: u64,
    socket_status: Arc<SocketStatus>,
    /// Whether the connection is to a bus. Such a connection ignores invalid messages.
    is_bus: bool,
    /// Whether the body of each message is checked against its signature as it's received.
    #[cfg(feature = "bus-impl")]
    validate_bodies: bool,
}

impl SocketReader {
    /// The reader of the messages of `conn`. The messages come in through `socket`, after what was
    /// already received of them.
    pub fn new(
        conn: &Connection,
        socket: Box<dyn ReadHalf>,
        already_received_bytes: Vec<u8>,
        #[cfg(unix)] already_received_fds: Vec<std::os::fd::OwnedFd>,
        #[cfg(feature = "bus-impl")] validate_bodies: bool,
    ) -> Self {
        Self {
            socket: Some(socket),
            conn: WeakConnection::from(conn),
            senders: conn.inner.msg_senders.clone(),
            pending_method_calls: conn.inner.pending_method_calls.clone(),
            already_received_bytes,
            #[cfg(unix)]
            already_received_fds,
            prev_seq: 0,
            socket_status: conn.inner.socket_status.clone(),
            is_bus: conn.is_bus(),
            #[cfg(feature = "bus-impl")]
            validate_bodies,
        }
    }

    pub fn spawn(self, runtime: &Runtime) -> Task<()> {
        runtime.spawn("socket reader", self.run())
    }

    /// Receive messages until the connection ends, or stops reading for a hand-over. Then close the
    /// socket, if the connection ended on what the peer sent. A write that waits for the socket
    /// gives up as soon as the invalid message comes in.
    ///
    /// The D-Bus specification requires a disconnect on a message of another major version of the
    /// protocol. It recommends one on any other invalid message.
    async fn run(self) {
        let (conn, status) = (self.conn.clone(), self.socket_status.clone());
        let error = self.receive_msg().await;
        if !error.is_some_and(|error| is_about_input(&error)) {
            return;
        }
        // The close doesn't hold the connection while it waits for the lock of the write half. So
        // the program can still drop the connection, which closes the socket too.
        let Some(socket_write) = conn.upgrade().map(|conn| conn.inner.socket_write.clone()) else {
            return;
        };
        if let Err(e) = socket_write::close(&socket_write, &status).await {
            debug!("Failed to close the socket: {e}");
        }
    }

    /// Keep receiving messages and put them on the queue, until reading fails or the connection
    /// stops reading for a hand-over. The result is the error that reading failed with, if it did.
    #[cfg_attr(
        feature = "tracing",
        tracing::instrument(name = "socket reader", skip(self), level = "trace")
    )]
    async fn receive_msg(mut self) -> Option<Error> {
        // Armed once, before the flag is first looked at: a stop asked for from now on is seen, by
        // the flag before a read or by the listener during one.
        #[cfg(all(target_os = "linux", feature = "handover"))]
        let mut stop = self.socket_status.stop.listener();
        loop {
            trace!("Waiting for message on the socket..");
            #[cfg(all(target_os = "linux", feature = "handover"))]
            let Some(msg) = self.read_unless_stopped(&mut stop).await else {
                self.stop().await;

                return None;
            };
            #[cfg(not(all(target_os = "linux", feature = "handover")))]
            let msg = self.read_socket().await;
            match &msg {
                Ok(msg) => {
                    trace!("Message received on the socket: {:?}", msg);
                    if matches!(msg.message_type(), Type::MethodReturn | Type::Error) {
                        self.dispatch_pending_reply(msg);
                    }
                }
                Err(e) => {
                    trace!("Error reading from the socket: {:?}", e);
                    self.fail_pending_method_calls(e.clone());
                    // The socket is closed once every stream has the error. A stream that is full
                    // has no room for it until its user takes a message. The user can be waiting
                    // for the socket, as the object server does while it sends a reply.
                    if is_about_input(e) {
                        self.socket_status.closing.raise_permanently();
                    }
                }
            };

            let mut senders = self.senders.lock().await;
            for (rule, sender) in &*senders {
                if let Ok(msg) = &msg
                    && let Some(rule) = rule.as_ref()
                {
                    match rule.matches(msg) {
                        Ok(true) => (),
                        Ok(false) => continue,
                        Err(e) => {
                            debug!("Error matching message against rule: {:?}", e);

                            continue;
                        }
                    }
                }

                if let Err(e) = sender.broadcast(msg.clone()).await {
                    // An error would be due to either of these:
                    //
                    // 1. the channel is closed.
                    // 2. No active receivers.
                    //
                    // In either case, just log it unless this is the channel for the generic
                    // unfiltered stream, where the channel is not created on-demand.
                    if rule.is_some() {
                        trace!(
                            "Error broadcasting message to stream for `{:?}`: {:?}",
                            rule, e
                        );
                    }
                }
            }
            trace!("Broadcasted to all streams: {:?}", msg);

            if let Err(e) = msg {
                // At the end of the input, the read half and what was read are left for a
                // hand-over, as they are when the connection stops reading. The peer closed its
                // end, which takes nothing away from what the connection read, and the connection
                // that takes over comes to the same end. Nothing waits from here on, so the reader
                // can't be let go of with them.
                #[cfg(all(target_os = "linux", feature = "handover"))]
                {
                    let end = if stop.is_some() && ends_input(&e) {
                        ReaderEnd::Ended(ReadParts::new(
                            self.socket.take().expect("the reader ends only once"),
                            mem::take(&mut self.already_received_bytes),
                            mem::take(&mut self.already_received_fds),
                        ))
                    } else {
                        ReaderEnd::Failed
                    };
                    // Before the connection is closed, which a hand-over may wait for.
                    self.socket_status.stop.end_reading(end);
                }
                // Closed before the streams end, so that a stream that ended finds the connection
                // closed, which tells that end apart from a stop.
                self.socket_status.closed.store(true, Ordering::Release);
                self.socket_status.closed_event.notify(usize::MAX);
                senders.clear();
                trace!("Socket reading task stopped");

                return Some(e);
            }
        }
    }

    /// Read the next message off the socket, unless the connection is asked to stop reading
    /// before one comes in whole, which gives the read up wherever it waits.
    ///
    /// A read that comes to a message in the same poll as the stop still yields it. A connection
    /// that can't stop has no `stop` listener, and reads on.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    async fn read_unless_stopped(
        &mut self,
        stop: &mut Option<EventListener>,
    ) -> Option<crate::Result<Message>> {
        let Some(stop) = stop else {
            return Some(self.read_socket().await);
        };
        // A message that is whole in what was read already is left unread too.
        if self.socket_status.stop.asked() {
            return None;
        }
        let mut read = pin!(self.read_socket());

        poll_fn(|cx| match read.as_mut().poll(cx) {
            Poll::Ready(msg) => Poll::Ready(Some(msg)),
            Poll::Pending => Pin::new(&mut *stop).poll(cx).map(|()| None),
        })
        .await
    }

    /// Stop reading, and leave the read half, with what was read off the socket but is yet to
    /// make a message, for the connection to hand over.
    ///
    /// The reader only gets here between messages, so each message that it read whole has gone to
    /// every stream that it was due to by now. Nothing is done to the socket itself.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    async fn stop(mut self) {
        // Each stream yields what is queued for it, then ends, as does each task that watches a
        // name of the connection through the streams of the signals of the name. This is the only
        // wait, so a reader let go of here still holds the read half, and ends the connection as
        // one that failed.
        self.senders.lock().await.clear();
        let parts = ReadParts::new(
            self.socket.take().expect("the reader stops only once"),
            mem::take(&mut self.already_received_bytes),
            mem::take(&mut self.already_received_fds),
        );
        // The replies to the calls that wait for them can no longer come in through this reader.
        self.pending_method_calls.fail_all(stopped_error());
        self.socket_status
            .stop
            .end_reading(ReaderEnd::Stopped(parts));
        trace!("Socket reading task stopped, as the connection stopped reading");
    }

    fn dispatch_pending_reply(&self, msg: &Message) {
        debug_assert!(matches!(
            msg.message_type(),
            Type::MethodReturn | Type::Error
        ));

        let reply_serial = match msg.header().reply_serial() {
            Some(serial) => serial,
            None => return,
        };

        let result = match msg.message_type() {
            Type::MethodReturn => Ok(msg.clone()),
            Type::Error => Err(msg.clone().into()),
            Type::MethodCall | Type::Signal => return,
        };
        self.pending_method_calls
            .complete_call(reply_serial, msg.recv_position(), result);
    }

    fn fail_pending_method_calls(&self, error: crate::Error) {
        self.pending_method_calls.fail_all(error);
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(skip(self), level = "trace"))]
    async fn read_socket(&mut self) -> crate::Result<Message> {
        let msg = loop {
            // Each read that starts is activity, also the one after a message that is ignored.
            self.socket_status.activity_event.notify(usize::MAX);
            // Through the socket itself rather than through the `Box`, whose own implementation
            // would box the future of the call a second time.
            let socket = self
                .socket
                .as_deref_mut()
                .expect("the reader reads only until it stops");
            let received = socket
                .receive_message(
                    self.prev_seq + 1,
                    &mut self.already_received_bytes,
                    #[cfg(unix)]
                    &mut self.already_received_fds,
                )
                .await;
            match received {
                Err(e) if self.ignore_message(&e) => (),
                received => break received?,
            }
        };
        self.prev_seq += 1;
        // The default `ReadHalf::receive_message` fails on a message of another version of the
        // protocol. A `Channel` passes a message on as it is, and so can a read half of the
        // program's own.
        if msg.primary_header().protocol_version() != PROTOCOL_VERSION {
            return Err(crate::Error::InvalidField);
        }
        #[cfg(feature = "bus-impl")]
        if self.validate_bodies {
            msg.validate_body()?;
        }

        // A read half of the program's own can't set the position of a message.
        Ok(msg.at_position(self.prev_seq))
    }

    /// Drop the message that the read half failed on with `error`, if the connection ignores it.
    /// The result is whether the reader can go on with the messages after it.
    ///
    /// Every connection ignores a valid message of an unknown type, as the D-Bus specification
    /// requires. A connection to a bus also ignores an invalid message. The specification
    /// recommends to drop the connection on one, but it allows for exceptions, such as for a known
    /// quirk of a widely deployed implementation. This is such an exception: the buses check the
    /// messages that they pass on, but they don't agree on what makes a message valid. The
    /// connection is to the bus, and not to the peer that made the message. sd-bus ignores such
    /// messages too.
    fn ignore_message(&mut self, error: &crate::Error) -> bool {
        self.socket
            .as_deref_mut()
            .expect("the reader reads only until it stops")
            .take_unread(
                &mut self.already_received_bytes,
                #[cfg(unix)]
                &mut self.already_received_fds,
            );
        let Some(ignored) = drop_ignored_message(
            &mut self.already_received_bytes,
            #[cfg(unix)]
            &mut self.already_received_fds,
            self.is_bus,
        ) else {
            return false;
        };
        debug!("Ignored a message: {error}");
        // The message takes a position too, so that a call fails on its reply in the right place
        // among the other messages.
        self.prev_seq += 1;
        // No other reply comes for the call.
        if let Some(serial) = ignored.reply_serial {
            let position = Sequence::at(self.prev_seq);
            self.pending_method_calls
                .complete_call(serial, position, Err(error.clone()));
        }

        true
    }
}

/// Ends the connection whenever the reader ends, however it ended, unless it left the read half
/// for a hand-over.
///
/// A runtime is free to drop or abort a task it was handed, and one that does would otherwise
/// leave [`Connection::closed`], every pending method call and every [`MessageStream`] waiting
/// for a reader that is never coming back. Running this from `Drop` covers every way out,
/// including a future dropped before it was ever polled. The reader's own error path does the
/// same for the errors it sees, and doing it a second time here changes nothing: the connection
/// is already closed and there are no calls left to fail. A reader that left the read half to the
/// connection, as it stopped for a hand-over or came to the end of the input, is through with all
/// of that: the connection is still open in the first case, and was closed by the reader itself in
/// the second.
///
/// [`Connection::closed`]: super::Connection::closed
/// [`MessageStream`]: crate::MessageStream
impl Drop for SocketReader {
    fn drop(&mut self) {
        #[cfg(all(target_os = "linux", feature = "handover"))]
        {
            if self.socket.is_none() {
                return;
            }
            self.socket_status.stop.end_reading(ReaderEnd::Failed);
        }
        // Fail pending calls before marking the connection closed, as on the reader's error path.
        // This also rejects new calls, so a caller that observes the closed connection cannot send
        // a method call whose reply would have no reader.
        self.fail_pending_method_calls(crate::Error::from(io::Error::other(
            "the socket reader task was cancelled",
        )));
        self.socket_status.closed.store(true, Ordering::Release);
        self.socket_status.closed_event.notify(usize::MAX);
    }
}

/// Whether `error`, which the reader ended with, is about what the peer sent.
///
/// An I/O error is about the socket instead, unless its kind is `InvalidData`. That is the kind of
/// the error for too many file descriptors that belong to no message, for example.
///
/// The end of the input is an I/O error of another kind. The socket stays open after it, as a peer
/// that only shut down its writing end still reads the replies to its calls.
fn is_about_input(error: &Error) -> bool {
    !matches!(error, Error::InputOutput(e) if e.kind() != io::ErrorKind::InvalidData)
}

/// Socket-related state shared between [`super::ConnectionInner`], the socket reader task and the
/// writes of the connection.
#[derive(Debug)]
pub(super) struct SocketStatus {
    pub activity_event: Event,
    pub closed: AtomicBool,
    pub closed_event: Event,
    /// How many bytes the connection took to send and hasn't written yet, which the writes keep
    /// up to date under the lock that they take, for [`super::Connection::unwritten_len`] to read
    /// without it. Nothing else is read along with it, so it is stored and loaded `Relaxed`.
    pub unwritten: AtomicUsize,
    /// Raised while a close of the socket waits for the lock of the write half. A write that waits
    /// for the socket then gives up, as it holds that lock. If an invalid message ends the
    /// connection, the reader raises this permanently.
    pub closing: Flag,
    /// Whether the reader is to stop, or did, for the connection to be handed over.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    pub stop: StopStatus,
    /// Raised permanently once a hand-over of the connection is prepared, which has its sends
    /// stop, rather than wait for the socket.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    pub prepared: Flag,
}

#[cfg(all(test, feature = "p2p"))]
mod tests {
    #[cfg(unix)]
    use std::{
        io::{ErrorKind, Write},
        net::Shutdown,
        num::NonZeroUsize,
        os::{
            fd::{AsFd, OwnedFd},
            unix::net::UnixStream,
        },
        pin::pin,
        sync::Arc,
        time::Duration,
    };

    use futures_util::{StreamExt, stream::FusedStream};
    #[cfg(unix)]
    use futures_util::{TryStreamExt, future::join3};
    use ntest::timeout;

    #[cfg(unix)]
    use crate::{
        Connection, Error, Fd, Message, Signature,
        connection::{
            socket::{ReadHalf, RecvmsgResult, Split, WriteHalf, inode},
            test_utils::{big_signal, over_a_half_of_your_own, to_a_bus_over_a_half_of_your_own},
        },
        message::Flags,
        runtime::{
            Runtime,
            io::{Reader, UnixOps, registered, tests::stuck},
            test_runtime::under_every_runtime,
        },
        wire::Endian,
    };
    use crate::{
        Guid, MessageStream,
        connection::{Builder, socket::Channel},
        message::Type,
        runtime::test_runtime::{AbortingRuntime, TestRuntime},
    };

    /// A connection whose reader task is taken away still lets go of everyone waiting on it.
    ///
    /// A runtime is within its rights to drop or abort the task, and the connection has no say
    /// in it, so the reader has to leave the connection closed on its way out either way.
    #[test]
    #[timeout(15000)]
    fn aborting_the_reader_task_closes_the_connection() {
        let runtime = AbortingRuntime::new();
        let (c1, c2) = Channel::pair();

        futures_lite::future::block_on(async {
            let guid = Guid::generate();
            let (client, peer) = futures_util::try_join!(
                Builder::authenticated_socket(c1, guid.clone())
                    .p2p()
                    .runtime(runtime.clone())
                    .build(),
                Builder::authenticated_socket(c2, guid)
                    .p2p()
                    .runtime(TestRuntime::new())
                    .build(),
            )
            .unwrap();
            let mut stream = MessageStream::from(&client);
            let mut peer_stream = MessageStream::from(&peer);

            // Nothing ever answers this call, so only the reader's departure can end the wait
            // for its reply. The peer seeing the call is what says it is registered and away.
            let calling = client.call_method(
                None::<()>,
                "/org/zbus/Test",
                Some("org.zbus.Test"),
                "NoReply",
                &(),
            );
            let aborting = async {
                peer_stream.next().await.unwrap().unwrap();
                runtime.abort_tasks();
            };
            let (reply, ()) = futures_util::future::join(calling, aborting).await;

            assert!(reply.is_err(), "the pending call was answered after all");
            client.closed().await;
            assert!(stream.next().await.is_none(), "the stream lives on");
            // A cancelled reader never gets to close the channel behind the stream, so only the
            // stream itself can say it is spent — and a `select!` loop spins until it does.
            assert!(stream.is_terminated(), "the finished stream denies it");
        });
    }

    /// A connection that ends is closed by the time its streams end, so a stream that ended finds
    /// the connection closed.
    ///
    /// The reader ends on a thread of its own, and a stream that ended before the connection was
    /// closed would find it open only if this thread looked in between, so the test tries many
    /// times.
    #[test]
    #[timeout(15000)]
    fn a_stream_that_ended_finds_the_connection_closed() {
        let (runtime, peer_runtime) = (TestRuntime::new(), TestRuntime::new());

        futures_lite::future::block_on(async {
            for i in 0..1000 {
                let (c1, c2) = Channel::pair();
                let guid = Guid::generate();
                let (conn, peer) = futures_util::try_join!(
                    Builder::authenticated_socket(c1, guid.clone())
                        .p2p()
                        .runtime(runtime.clone())
                        .build(),
                    Builder::authenticated_socket(c2, guid)
                        .p2p()
                        .runtime(peer_runtime.clone())
                        .build(),
                )
                .unwrap();
                let mut stream = MessageStream::from(&conn);

                // The connection comes to the end of its input.
                peer.close().await.unwrap();

                let end = stream.next().await.unwrap();
                assert!(end.is_err(), "the stream didn't end on an error: {end:?}");
                assert!(stream.next().await.is_none(), "the stream lives on");
                assert!(conn.is_closed(), "the connection is open still, at try {i}");
            }
        });
    }

    /// A method call made once the reader ended fails before it is sent, as no reply can come in
    /// any more, though the connection can still send.
    #[test]
    #[timeout(15000)]
    fn a_method_call_made_once_the_reader_ended_is_not_sent() {
        let runtime = AbortingRuntime::new();
        let (c1, c2) = Channel::pair();

        futures_lite::future::block_on(async {
            let guid = Guid::generate();
            let (client, peer) = futures_util::try_join!(
                Builder::authenticated_socket(c1, guid.clone())
                    .p2p()
                    .runtime(runtime.clone())
                    .build(),
                Builder::authenticated_socket(c2, guid)
                    .p2p()
                    .runtime(TestRuntime::new())
                    .build(),
            )
            .unwrap();
            let mut peer_stream = MessageStream::from(&peer);
            runtime.abort_tasks();
            client.closed().await;

            let reply = client
                .call_method(
                    None::<()>,
                    "/org/zbus/Test",
                    Some("org.zbus.Test"),
                    "NoReply",
                    &(),
                )
                .await;
            assert!(reply.is_err(), "the call was answered: {reply:?}");
            client
                .emit_signal(None::<()>, "/org/zbus/Test", "org.zbus.Test", "Test", &())
                .await
                .unwrap();

            // The signal is the first message that the peer gets, so the call never went out.
            let msg = peer_stream.next().await.unwrap().unwrap();
            assert_eq!(msg.message_type(), Type::Signal, "{msg:?}");
        });
    }

    /// A connection to a bus ignores an invalid message, along with its file descriptor. It then
    /// receives the next message with the file descriptor of that one.
    #[cfg(unix)]
    #[test]
    #[timeout(60000)]
    fn a_connection_to_a_bus_ignores_invalid_messages() {
        let pipes = [(); 2].map(|()| OwnedFd::from(std::io::pipe().unwrap().0));
        let [ignored, taken] = pipes.each_ref().map(|pipe| pipe.as_fd());
        let signal = || Message::signal("/", "org.zbus.Test", "Ticked");
        let next = signal().build(&Fd::from(taken)).unwrap();
        // What makes a signal invalid. Not every bus finds all of these.
        let changes: [fn(&mut [u8]); 5] = [
            // The type that the specification defines as invalid.
            |bytes| bytes[1] = 0,
            // An error needs fields that a signal doesn't have.
            |bytes| bytes[1] = Type::Error as u8,
            // The serial number of a message can't be 0.
            |bytes| bytes[8..12].fill(0),
            // The name of a member can't have a dot in it. That goes for a message of an unknown
            // type too.
            put_a_dot_in_the_member,
            |bytes| {
                bytes[1] = 5;
                put_a_dot_in_the_member(bytes);
            },
        ];
        let mut invalid = vec![];
        for change in changes {
            // The second one is longer than what a read takes in at once.
            for len in [10, 6000] {
                for endian in [Endian::Little, Endian::Big] {
                    let msg = signal()
                        .endian(endian)
                        .build(&(vec![0u8; len], Fd::from(ignored)))
                        .unwrap();
                    let mut bytes = msg.data().to_vec();
                    change(&mut bytes);
                    invalid.push(bytes);
                }
            }
        }
        // A body of more arrays in each other than the specification allows.
        let arrays = (0..33).fold(Signature::U8, |child, _| Signature::array(child));
        let fds = vec![ignored.try_clone_to_owned().unwrap().into()];
        // SAFETY: The body is an empty array. No value in it refers to the file descriptor of the
        // message.
        let msg = unsafe { signal().build_raw_body(&[0; 4], arrays, fds) }.unwrap();
        invalid.push(msg.data().to_vec());

        under_every_runtime(|runtime| {
            let (invalid, next) = (&invalid, &next);

            async move {
                let (conn, bus, _) = to_a_bus_over_a_half_of_your_own(&runtime, None, None).await;
                let mut stream = MessageStream::from(&conn);
                for invalid in invalid {
                    let bytes = [&invalid[..], &next.data()[..]].concat();
                    zocket::Socket::new(&bus)
                        .send(&zocket::Message::new(&bytes).with_fds(&[ignored, taken]))
                        .unwrap();

                    let msg = stream.next().await.unwrap().unwrap();

                    assert_eq!(msg.data().bytes(), next.data().bytes());
                    let inodes: Vec<_> = msg.data().fds().iter().map(inode).collect();
                    assert_eq!(inodes, [inode(&taken)], "it took another descriptor");
                }
            }
        });
    }

    /// A read half of your own can fail on a message of an unknown type, as there's no `Message`
    /// for it. The connection still ignores such a message, unless it's invalid and from the peer
    /// of a peer-to-peer connection.
    #[cfg(unix)]
    #[test]
    #[timeout(60000)]
    fn a_read_half_of_your_own_that_fails_on_unknown_types() {
        /// Fails on the first of the messages in `received`, once the peer sends a byte. It leaves
        /// them all in the buffer of the connection. `half` receives the messages after that.
        #[derive(Debug)]
        struct FailsOnce {
            half: Reader<UnixOps>,
            received: Option<Vec<u8>>,
        }

        #[async_trait::async_trait]
        impl ReadHalf for FailsOnce {
            async fn receive_message(
                &mut self,
                seq: u64,
                bytes: &mut Vec<u8>,
                fds: &mut Vec<OwnedFd>,
            ) -> crate::Result<Message> {
                let Some(received) = self.received.take() else {
                    return self.half.receive_message(seq, bytes, fds).await;
                };
                self.half.recvmsg(&mut [0]).await?;
                *bytes = received;

                Err(Error::InvalidField)
            }
        }

        let next = Message::signal("/", "org.zbus.Test", "Ticked")
            .build(&())
            .unwrap();
        let mut unknown = next.data().to_vec();
        unknown[1] = 5;
        let mut invalid = unknown.clone();
        put_a_dot_in_the_member(&mut invalid);

        under_every_runtime(|runtime| {
            let (next, unknown, invalid) = (&next, &unknown, &invalid);

            async move {
                for (is_bus, first, is_ignored) in [
                    (true, unknown, true),
                    (true, invalid, true),
                    (false, unknown, true),
                    (false, invalid, false),
                ] {
                    let received = Some([&first[..], &next.data()[..]].concat());
                    let (conn, mut peer) = over_a_read_half(&runtime, is_bus, |half| {
                        Box::new(FailsOnce { half, received })
                    })
                    .await;
                    let mut stream = MessageStream::from(&conn);

                    peer.write_all(&[0]).unwrap();

                    let received = stream.next().await.unwrap();
                    assert_eq!(received.is_ok(), is_ignored, "{is_bus}: {received:?}");
                    if let Ok(msg) = received {
                        assert_eq!(msg.data().bytes(), next.data().bytes());
                    }
                }
            }
        });
    }

    /// An invalid message from a bus is activity on the connection, although the connection ignores
    /// it. The connection starts to read the next message then.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn an_ignored_message_is_activity() {
        let msg = Message::signal("/", "org.zbus.Test", "Test")
            .build(&())
            .unwrap();
        let mut invalid = msg.data().to_vec();
        // The serial number of a message can't be 0.
        invalid[8..12].fill(0);

        under_every_runtime(|runtime| {
            let invalid = &invalid;

            async move {
                let (conn, mut bus, _) =
                    to_a_bus_over_a_half_of_your_own(&runtime, None, None).await;
                // The start of the first read is activity too. It can end one of the two waits, but
                // not both.
                for _ in 0..2 {
                    let activity = conn.monitor_activity();
                    bus.write_all(invalid).unwrap();

                    activity.await;
                }
            }
        });
    }

    /// An invalid reply from a bus fails the method call that it replies to. The error says what is
    /// wrong with the reply. The connection and its other calls go on.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn an_invalid_reply_from_a_bus_fails_its_call() {
        under_every_runtime(|runtime| async move {
            let (conn, mut bus, _) = to_a_bus_over_a_half_of_your_own(&runtime, None, None).await;
            let calls = registered(&runtime, bus.try_clone().unwrap(), UnixOps).unwrap();
            let mut calls = Reader::new(Arc::new(calls));
            let call = || conn.call_method(None::<()>, "/", None::<()>, "Test", &());

            let (first, second, ()) = join3(call(), call(), async {
                for i in 0..2 {
                    let call = calls
                        .receive_message(0, &mut vec![], &mut vec![])
                        .await
                        .unwrap();
                    let reply = Message::method_return(&call.header()).build(&()).unwrap();
                    let mut reply = reply.data().to_vec();
                    if i == 0 {
                        // The serial number of a message can't be 0.
                        reply[8..12].fill(0);
                    }
                    bus.write_all(&reply).unwrap();
                }
            })
            .await;

            assert_eq!(first.unwrap_err(), Error::InvalidSerial);
            second.unwrap();
        });
    }

    /// The error of an invalid reply from a bus has the place of the reply among the messages of
    /// the connection. So a join of the call with a stream of signals yields the error before the
    /// signals that came in after the reply. That is so over a read half of your own too.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn an_invalid_reply_from_a_bus_keeps_its_place() {
        let call = Message::method_call("/", "Test").build(&()).unwrap();
        let reply = Message::method_return(&call.header()).build(&()).unwrap();
        let mut reply = reply.data().to_vec();
        // The serial number of a message can't be 0.
        reply[8..12].fill(0);
        let signal = |number: u8| {
            Message::signal("/", "org.zbus.Test", "Ticked")
                .build(&number)
                .unwrap()
        };
        let bytes = [&signal(1).data()[..], &reply, &signal(2).data()[..]].concat();
        let number = |msg: Message| msg.body().deserialize::<u8>().unwrap();
        let halves: [MakeHalf; 2] = [
            |reader| Box::new(reader),
            |reader| Box::new(Messages(Box::new(Bytes(reader)))),
        ];

        under_every_runtime(|runtime| {
            let (call, bytes) = (&call, &bytes);

            async move {
                for half in halves {
                    let (conn, mut bus) = over_a_read_half(&runtime, true, half).await;
                    let signals = MessageStream::from(&conn);
                    let mut received = signals.clone();
                    let reply = conn
                        .send_method_call(call.clone(), Flags::empty())
                        .await
                        .unwrap()
                        .unwrap();

                    bus.write_all(bytes).unwrap();
                    // Everything is queued once the last signal is.
                    for i in [1, 2] {
                        assert_eq!(number(received.next().await.unwrap().unwrap()), i);
                    }

                    let joined = {
                        use ordered_stream::{FromFuture, OrderedStreamExt, join};

                        join(signals, FromFuture::from(reply)).into_stream()
                    };
                    let joined: Vec<_> = joined.take(3).map(|msg| msg.map(number)).collect().await;
                    assert_eq!(joined, [Ok(1), Err(Error::InvalidSerial), Ok(2)]);
                }
            }
        });
    }

    /// A read half of your own can leave it to zbus to make messages of the bytes that it receives.
    /// A connection to a bus over such a half also ignores an invalid message. If the half makes
    /// the messages itself, the connection only ignores an invalid message that the half leaves in
    /// the buffers of the connection. Otherwise, the error of the half ends the connection.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn a_read_half_of_your_own_to_a_bus() {
        let msg = Message::signal("/", "org.zbus.Test", "Ticked")
            .build(&())
            .unwrap();
        let mut invalid = msg.data().to_vec();
        put_a_dot_in_the_member(&mut invalid);
        let bytes = [&invalid[..], &msg.data()[..]].concat();
        // What makes each half, and whether the connection ignores the invalid message.
        let halves: [(MakeHalf, bool); 3] = [
            (|reader| Box::new(Bytes(reader)), true),
            // `Bytes` leaves the message in the buffers of the connection.
            (|reader| Box::new(Messages(Box::new(Bytes(reader)))), true),
            // `Reader` keeps the message in a buffer of its own.
            (|reader| Box::new(Messages(Box::new(reader))), false),
        ];

        under_every_runtime(|runtime| {
            let (msg, bytes) = (&msg, &bytes);

            async move {
                for (half, ignores_it) in halves {
                    let (conn, mut bus) = over_a_read_half(&runtime, true, half).await;
                    let mut stream = MessageStream::from(&conn);

                    bus.write_all(bytes).unwrap();

                    match stream.next().await.unwrap() {
                        Ok(received) => {
                            assert!(ignores_it, "the connection goes on");
                            assert_eq!(received.data().bytes(), msg.data().bytes());
                        }
                        Err(error) => {
                            assert!(!ignores_it, "the connection ended: {error:?}");
                            assert!(matches!(error, Error::InvalidName(_)), "{error:?}");
                        }
                    }
                }
            }
        });
    }

    /// A message of another version of the protocol ends a connection to a bus. The D-Bus
    /// specification requires that. Any invalid message ends a peer-to-peer connection. The stream
    /// of the connection ends with what is wrong with the message. The peer sees the end of the
    /// connection too, although the program still has the connection.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn what_ends_a_connection() {
        let msg = Message::signal("/", "org.zbus.Test", "Test")
            .build(&())
            .unwrap();
        let mut another_version = msg.data().to_vec();
        another_version[3] = 2;
        let mut invalid = msg.data().to_vec();
        // The serial number of a message can't be 0.
        invalid[8..12].fill(0);

        under_every_runtime(|runtime| {
            let (another_version, invalid) = (&another_version, &invalid);

            async move {
                for (is_bus, bytes, error) in [
                    (true, another_version, Error::InvalidField),
                    (false, another_version, Error::InvalidField),
                    (false, invalid, Error::InvalidSerial),
                ] {
                    let (conn, mut peer, _) = if is_bus {
                        to_a_bus_over_a_half_of_your_own(&runtime, None, None).await
                    } else {
                        over_a_half_of_your_own(&runtime, None, None).await
                    };
                    let mut stream = MessageStream::from(&conn);

                    peer.write_all(bytes).unwrap();

                    assert_eq!(stream.next().await.unwrap().unwrap_err(), error);
                    assert!(stream.next().await.is_none(), "the stream lives on");
                    let peer = Arc::new(registered(&runtime, peer, UnixOps).unwrap());
                    let (len, _) = Reader::new(peer).recvmsg(&mut [0]).await.unwrap();
                    assert_eq!(len, 0, "the peer got something");
                    assert!(conn.is_closed(), "the connection is open still");
                }
            }
        });
    }

    /// An invalid message ends a connection even while a send waits for its peer, which doesn't
    /// read. The send fails, and the peer sees the end of the connection. That is so even if a
    /// stream is full, and nothing takes its messages until the send is over.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn an_invalid_message_ends_a_send_that_waits_for_the_peer() {
        let big = &big_signal();
        let small = &Message::signal("/", "org.zbus.Test", "Small")
            .build(&())
            .unwrap();

        under_every_runtime(|runtime| async move {
            let (mut conn, mut peer, _) = over_a_half_of_your_own(&runtime, None, None).await;
            conn.set_max_queued(NonZeroUsize::MIN);
            let mut stream = MessageStream::from(&conn);
            let mut sending = pin!(conn.send(big));
            stuck(&runtime, sending.as_mut(), &peer).await;

            peer.write_all(small.data()).unwrap();
            peer.write_all(&[0; 16]).unwrap();

            let Err(Error::InputOutput(e)) = sending.await else {
                panic!("the send doesn't fail with an I/O error");
            };
            assert_eq!(e.kind(), ErrorKind::NotConnected);
            stream.next().await.unwrap().unwrap();
            stream.next().await.unwrap().unwrap_err();
            let peer = Arc::new(registered(&runtime, peer, UnixOps).unwrap());
            let mut peer = Reader::new(peer);
            let mut buffer = vec![0; big.data().len()];
            let mut received = 0;
            loop {
                let (len, _) = peer.recvmsg(&mut buffer).await.unwrap();
                if len == 0 {
                    break;
                }
                received += len;
            }
            assert!(received < buffer.len(), "the peer got the whole message");
        });
    }

    /// Too many file descriptors that belong to no message end a connection with an I/O error. The
    /// peer sees the end of the connection then too.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn too_many_file_descriptors_end_a_connection() {
        let msg = Message::signal("/", "org.zbus.Test", "Test")
            .build(&())
            .unwrap();

        under_every_runtime(|runtime| {
            let msg = &msg;

            async move {
                let (conn, peer, _) = over_a_half_of_your_own(&runtime, None, None).await;
                let stream = MessageStream::from(&conn);
                let (fd, _) = std::io::pipe().unwrap();

                // The header of the message doesn't count any.
                for _ in 0..4 {
                    zocket::Socket::new(&peer)
                        .send(&zocket::Message::new(msg.data()).with_fds(&[fd.as_fd()]))
                        .unwrap();
                }

                let error = stream.try_for_each(async |_| Ok(())).await.unwrap_err();
                assert!(
                    matches!(&error, Error::InputOutput(e) if e.kind() == ErrorKind::InvalidData),
                    "{error:?}"
                );
                let peer = Arc::new(registered(&runtime, peer, UnixOps).unwrap());
                let (len, _) = Reader::new(peer).recvmsg(&mut [0]).await.unwrap();
                assert_eq!(len, 0, "the peer got something");
                conn.closed().await;
            }
        });
    }

    /// The end of the input ends a connection too, but it leaves the socket open. So a peer that
    /// only shut down its writing end still gets the reply to its method call.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn a_peer_that_shut_down_its_writing_end_gets_its_reply() {
        let call = Message::method_call("/", "Test").build(&()).unwrap();

        under_every_runtime(|runtime| {
            let call = &call;

            async move {
                let (conn, mut peer, _) = over_a_half_of_your_own(&runtime, None, None).await;
                let mut stream = MessageStream::from(&conn);
                peer.write_all(call.data()).unwrap();
                peer.shutdown(Shutdown::Write).unwrap();

                let call = stream.next().await.unwrap().unwrap();
                conn.closed().await;
                let peer = Arc::new(registered(&runtime, peer, UnixOps).unwrap());
                let mut peer = Reader::new(peer);
                let mut receive = async || peer.receive_message(0, &mut vec![], &mut vec![]).await;
                // The reader has the time to close the socket here.
                let early = runtime.timeout(receive(), Duration::from_millis(100)).await;
                assert!(
                    matches!(&early, Err(Error::InputOutput(e)) if e.kind() == ErrorKind::TimedOut),
                    "{early:?}"
                );

                conn.reply(&call.header(), &()).await.unwrap();

                let reply = receive().await.unwrap();
                assert_eq!(reply.message_type(), Type::MethodReturn);
            }
        });
    }

    /// A read half of your own can't set the positions of the messages that it makes. The
    /// connection sets them.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn positions_over_a_read_half_of_your_own() {
        let msg = Message::signal("/", "org.zbus.Test", "Ticked")
            .build(&())
            .unwrap();
        let bytes = msg.data().repeat(3);

        under_every_runtime(|runtime| {
            let bytes = &bytes;

            async move {
                for is_bus in [false, true] {
                    let (conn, mut peer) = over_a_read_half(&runtime, is_bus, |reader| {
                        Box::new(Messages(Box::new(reader)))
                    })
                    .await;
                    let received = MessageStream::from(&conn).take(3);

                    peer.write_all(bytes).unwrap();

                    let positions = received.map(|msg| msg.unwrap().recv_position());
                    let positions: Vec<_> = positions.collect().await;
                    assert!(positions.is_sorted_by(|a, b| a < b), "{positions:?}");
                }
            }
        });
    }

    /// A connection that checks the bodies of the messages that it receives ends on one whose body
    /// doesn't hold what its signature says, after it handed on the messages before it.
    #[cfg(feature = "bus-impl")]
    #[test]
    #[timeout(15000)]
    fn invalid_body() {
        use crate::{Error, Message};

        let (c1, c2) = Channel::pair();
        futures_lite::future::block_on(async {
            let guid = Guid::generate();
            #[allow(deprecated)]
            let (receiver, sender) = futures_util::try_join!(
                Builder::authenticated_socket(c1, guid.clone())
                    .p2p()
                    .validate_bodies()
                    .runtime(TestRuntime::new())
                    .build(),
                Builder::authenticated_socket(c2, guid)
                    .p2p()
                    .runtime(TestRuntime::new())
                    .build(),
            )
            .unwrap();
            let mut stream = MessageStream::from(&receiver);
            // A signal whose body is a boolean of `bytes`.
            let signal = |bytes: &[u8]| {
                let builder = Message::signal("/org/zbus/Test", "org.zbus.Test", "Test");
                // SAFETY: The body carries no file descriptors, and the receiver is to check it.
                unsafe {
                    builder.build_raw_body(
                        bytes,
                        "b",
                        #[cfg(unix)]
                        vec![],
                    )
                }
                .unwrap()
            };

            sender.send(&signal(&[1, 0, 0, 0])).await.unwrap();
            sender.send(&signal(&[2, 0, 0, 0])).await.unwrap();
            let msg = stream.next().await.unwrap().unwrap();
            assert!(msg.body().deserialize::<bool>().unwrap());
            let error = stream.next().await.unwrap().unwrap_err();
            assert!(matches!(error, Error::Failure(_)), "{error:?}");
            receiver.closed().await;
            assert!(stream.next().await.is_none(), "the stream lives on");
        });
    }

    /// A connection to a bus, or a peer-to-peer one, and the other end of its socket. `make_half`
    /// makes the read half of the connection out of zbus's own.
    #[cfg(unix)]
    async fn over_a_read_half<M>(
        runtime: &Runtime,
        is_bus: bool,
        make_half: M,
    ) -> (Connection, UnixStream)
    where
        M: FnOnce(Reader<UnixOps>) -> Box<dyn ReadHalf>,
    {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let socket = Arc::new(registered(runtime, ours, UnixOps).unwrap());
        let split = Split::new(
            make_half(Reader::new(socket.clone())),
            Box::new(socket) as Box<dyn WriteHalf>,
        );
        let builder = Builder::authenticated_socket(split, Guid::generate());
        let builder = if is_bus { builder } else { builder.p2p() };

        (builder.on_runtime(runtime).build().await.unwrap(), theirs)
    }

    /// Makes a read half out of zbus's own.
    #[cfg(unix)]
    type MakeHalf = fn(Reader<UnixOps>) -> Box<dyn ReadHalf>;

    /// A read half of your own that makes the messages itself.
    #[cfg(unix)]
    #[derive(Debug)]
    struct Messages(Box<dyn ReadHalf>);

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl ReadHalf for Messages {
        async fn receive_message(
            &mut self,
            _seq: u64,
            bytes: &mut Vec<u8>,
            fds: &mut Vec<OwnedFd>,
        ) -> crate::Result<Message> {
            // Only zbus can set the position of a message, so each one is at position 0.
            self.0.receive_message(0, bytes, fds).await
        }
    }

    /// A read half of your own that leaves it to zbus to make messages of the bytes that it
    /// receives.
    #[cfg(unix)]
    #[derive(Debug)]
    struct Bytes(Reader<UnixOps>);

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl ReadHalf for Bytes {
        async fn recvmsg(&mut self, buffer: &mut [u8]) -> RecvmsgResult {
            self.0.recvmsg(buffer).await
        }
    }

    /// Puts a dot in the name of the member of a signal, `Ticked`.
    #[cfg(unix)]
    fn put_a_dot_in_the_member(bytes: &mut [u8]) {
        let member = bytes.windows(6).position(|name| name == b"Ticked");
        bytes[member.unwrap()] = b'.';
    }
}
