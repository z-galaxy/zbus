use std::{
    collections::HashMap,
    io,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use event_listener::Event;
use tracing::{debug, instrument, trace};

use crate::{
    Connection, Error, Executor, Message, OwnedMatchRule, Task,
    async_lock::Mutex,
    connection::{MsgBroadcaster, PendingMethodCalls},
    message::{Sequence, Type},
};

use super::socket::{ReadHalf, WriteHalf, take_ignored_message};

#[derive(Debug)]
pub(crate) struct SocketReader {
    socket: Box<dyn ReadHalf>,
    /// The write half of the socket, if the program still has the connection.
    socket_write: Weak<Mutex<Box<dyn WriteHalf>>>,
    senders: Arc<Mutex<HashMap<Option<OwnedMatchRule>, MsgBroadcaster>>>,
    pending_method_calls: PendingMethodCalls,
    already_received_bytes: Vec<u8>,
    #[cfg(unix)]
    already_received_fds: Vec<std::os::fd::OwnedFd>,
    prev_seq: u64,
    socket_status: Arc<SocketStatus>,
    /// Whether the connection is to a bus. Such a connection ignores invalid messages.
    is_bus: bool,
}

impl SocketReader {
    /// The reader of the messages of `conn`. The messages come in through `socket`, after what was
    /// already received of them.
    pub fn new(
        conn: &Connection,
        socket: Box<dyn ReadHalf>,
        already_received_bytes: Vec<u8>,
        #[cfg(unix)] already_received_fds: Vec<std::os::fd::OwnedFd>,
    ) -> Self {
        Self {
            socket,
            socket_write: Arc::downgrade(&conn.inner.socket_write),
            senders: conn.inner.msg_senders.clone(),
            pending_method_calls: conn.inner.pending_method_calls.clone(),
            already_received_bytes,
            #[cfg(unix)]
            already_received_fds,
            prev_seq: 0,
            socket_status: conn.inner.socket_status.clone(),
            is_bus: conn.is_bus(),
        }
    }

    pub fn spawn(self, executor: &Executor<'_>) -> Task<()> {
        executor.spawn(self.run(), "socket reader")
    }

    /// Receive messages until the connection ends. Then close the socket, if the connection ended
    /// on what the peer sent. The close waits for a write that is under way.
    ///
    /// The D-Bus specification requires a disconnect on a message of another major version of the
    /// protocol. It recommends one on any other invalid message.
    async fn run(self) {
        let socket_write = self.socket_write.clone();
        let error = self.receive_msg().await;
        if !is_about_input(&error) {
            return;
        }
        // The socket is closed already if the program dropped the connection.
        let Some(socket_write) = socket_write.upgrade() else {
            return;
        };
        if let Err(e) = socket_write.lock().await.close().await {
            debug!("Failed to close the socket: {e}");
        }
    }

    /// Keep receiving messages and put them on the queue, until reading fails.
    #[instrument(name = "socket reader", skip(self), level = "trace")]
    async fn receive_msg(mut self) -> Error {
        loop {
            trace!("Waiting for message on the socket..");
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
                }
            };

            let mut senders = self.senders.lock().await;
            for (rule, sender) in &*senders {
                if let Ok(msg) = &msg {
                    if let Some(rule) = rule.as_ref() {
                        match rule.matches(msg) {
                            Ok(true) => (),
                            Ok(false) => continue,
                            Err(e) => {
                                debug!("Error matching message against rule: {:?}", e);

                                continue;
                            }
                        }
                    }
                }

                if let Err(e) = sender.broadcast_direct(msg.clone()).await {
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
                senders.clear();
                self.socket_status.closed.store(true, Ordering::Release);
                self.socket_status.closed_event.notify(usize::MAX);
                trace!("Socket reading task stopped");

                return e;
            }
        }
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

    #[instrument(skip(self), level = "trace")]
    async fn read_socket(&mut self) -> crate::Result<Message> {
        let msg = loop {
            // Each read that starts is activity, also the one after a message that is ignored.
            self.socket_status.activity_event.notify(usize::MAX);
            let received = self
                .socket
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
        if msg.primary_header().protocol_version() != 1 {
            return Err(crate::Error::InvalidField);
        }

        // A `Channel` doesn't set the position of a message, and a read half of the program's own
        // can't.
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
        let ignored = take_ignored_message(&mut self.already_received_bytes, self.is_bus);
        let Some((header, fields)) = ignored else {
            return false;
        };
        debug!("Ignored a message: {error}");
        // The message takes a position too, so that a call fails on its reply in the right place
        // among the other messages.
        self.prev_seq += 1;
        if matches!(header.msg_type(), Type::MethodReturn | Type::Error) {
            // No other reply comes for the call.
            if let Some(serial) = fields.reply_serial() {
                let position = Sequence::at(self.prev_seq);
                self.pending_method_calls
                    .complete_call(serial, position, Err(error.clone()));
            }
        }

        true
    }
}

/// Ends the connection whenever the reader ends, however it ends.
///
/// The reader does the same itself if it fails to read a message. But if it panics, or if the
/// runtime drops its task, only this ends the connection.
///
/// The senders of the streams are behind an async lock. This can't wait for that lock, so it leaves
/// the senders alone. The streams check for themselves whether the reader has ended.
impl Drop for SocketReader {
    fn drop(&mut self) {
        self.fail_pending_method_calls(io::Error::other("Socket reader task has ended").into());
        self.socket_status.closed.store(true, Ordering::Release);
        // The streams end from here on. By then, the connection is closed.
        self.socket_status
            .reader_ended
            .store(true, Ordering::Release);
        self.socket_status.closed_event.notify(usize::MAX);
    }
}

/// Whether `error`, which the reader ended with, is about what the peer sent.
///
/// An I/O error is about the socket instead, unless its kind is `InvalidData`. That is the kind of
/// the error for the file descriptors of a message that come in parts, for example.
///
/// The end of the input is an I/O error of another kind. The socket stays open after it, as a peer
/// that only shut down its writing end still reads the replies to its calls.
fn is_about_input(error: &Error) -> bool {
    !matches!(error, Error::InputOutput(e) if e.kind() != io::ErrorKind::InvalidData)
}

/// Socket-related state shared between [`super::ConnectionInner`] and the socket reader task.
#[derive(Debug)]
pub(super) struct SocketStatus {
    pub activity_event: Event,
    pub closed: AtomicBool,
    pub closed_event: Event,
    /// Whether the reader has ended. No message comes after that.
    ///
    /// A connection that [`super::Connection::close`] closed has a reader until the reader fails
    /// to read from the socket.
    pub reader_ended: AtomicBool,
}

#[cfg(all(test, feature = "p2p"))]
mod tests {
    use std::pin::pin;
    #[cfg(unix)]
    use std::{
        io::ErrorKind,
        net::Shutdown,
        os::{
            fd::{AsFd, OwnedFd},
            unix::net,
        },
        time::Duration,
    };

    #[cfg(unix)]
    use enumflags2::BitFlags;
    #[cfg(unix)]
    use futures_util::future::join;
    use futures_util::{StreamExt, future::join3, poll, stream::FusedStream, try_join};
    use ntest::timeout;
    use test_log::test;
    #[cfg(all(unix, feature = "tokio"))]
    use tokio::net::UnixStream;
    #[cfg(unix)]
    use zvariant::{Fd, Signature};

    use crate::{
        Connection, Guid, Message, MessageStream,
        connection::{
            Builder,
            socket::{
                Channel, ReadHalf, Socket, Split,
                channel::{Reader, Writer},
            },
        },
        message::Type,
    };
    #[cfg(unix)]
    use crate::{Error, connection::socket::WriteHalf, timeout};

    /// A connection whose reader panics ends. Nobody waits for it for good, even if someone else
    /// has the senders of the streams locked as the reader ends.
    #[test]
    #[timeout(15000)]
    fn a_reader_that_panics_ends_the_connection() {
        crate::utils::block_on(async {
            let (conn, peer) = with_a_panicking_reader().await;
            let mut stream = MessageStream::from(&conn);
            let mut slow_stream = MessageStream::from(&conn);
            let mut peer_stream = MessageStream::from(&peer);
            let emit = |member| peer.emit_signal(None::<()>, "/", "org.zbus.Test", member, &());

            emit("Test").await.unwrap();
            stream.next().await.unwrap().unwrap();

            let call = conn.call_method(None::<()>, "/", None::<()>, "NoReply", &());
            let end_reader = async {
                // The reader ends once the peer has the call.
                peer_stream.next().await.unwrap().unwrap();
                let _senders = conn.inner.msg_senders.lock().await;
                emit("Panic").await.unwrap();
                conn.closed().await;
            };
            let (reply, item, ()) = join3(call, stream.next(), end_reader).await;

            reply.unwrap_err();
            assert!(item.is_none());
            // The stream that hasn't taken the first message yet gets it before it ends.
            slow_stream.next().await.unwrap().unwrap();
            assert!(slow_stream.next().await.is_none());
            assert!(slow_stream.is_terminated());
            // A new stream has nothing to wait for either.
            assert!(MessageStream::from(&conn).next().await.is_none());
        });
    }

    /// A method call isn't sent once the reader ended, as no reply can come in any more. That goes
    /// for a call that waited for its turn as the reader ended too. The connection can still send
    /// other messages.
    #[test]
    #[timeout(15000)]
    fn a_method_call_is_not_sent_once_the_reader_ended() {
        crate::utils::block_on(async {
            let (conn, peer) = with_a_panicking_reader().await;
            let mut peer_stream = MessageStream::from(&peer);
            let call = || conn.call_method(None::<()>, "/", None::<()>, "Test", &());
            let mut waiting = pin!(call());
            let panic = Message::signal("/", "org.zbus.Test", "Panic").unwrap();
            let panic = panic.build(&()).unwrap();

            {
                let _sending = conn.inner.socket_write.lock().await;
                assert!(poll!(&mut waiting).is_pending());
                // In a Flatpak, `Connection::emit_signal` would wait for the method call, which
                // holds the only permit of `SERIAL_NUM_SEMAPHORE`.
                peer.send(&panic).await.unwrap();
                conn.closed().await;
            }
            waiting.await.unwrap_err();
            call().await.unwrap_err();
            conn.emit_signal(None::<()>, "/", "org.zbus.Test", "Test", &())
                .await
                .unwrap();

            // The signal is the first message that the peer gets.
            let msg = peer_stream.next().await.unwrap().unwrap();
            assert_eq!(msg.message_type(), Type::Signal, "{msg:?}");
        });
    }

    /// A connection to a bus ignores an invalid message, along with its file descriptor. It then
    /// receives the next message with the file descriptor of that one.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn a_connection_to_a_bus_ignores_invalid_messages() {
        let pipes = [(); 2].map(|()| OwnedFd::from(std::io::pipe().unwrap().0));
        let [ignored, taken] = pipes.each_ref().map(|pipe| pipe.as_fd());
        let signal = || Message::signal("/", "org.zbus.Test", "Ticked").unwrap();
        let next = signal().build(&Fd::from(taken)).unwrap();
        // The name of a member can't have a dot in it. That goes for a message of an unknown type
        // too. Not every bus finds these.
        let mut member = signal().build(&Fd::from(ignored)).unwrap().data().to_vec();
        let name = member.windows(6).position(|name| name == b"Ticked");
        member[name.unwrap()] = b'.';
        let mut unknown_type = member.clone();
        unknown_type[1] = 5;
        let fds = vec![ignored.try_clone_to_owned().unwrap().into()];
        // SAFETY: The body is an empty array. No value in it refers to the file descriptor of the
        // message.
        let nested = unsafe { signal().build_raw_body(&[0; 4], too_deep(), fds) }.unwrap();

        crate::utils::block_on(async {
            let (conn, bus) = connection(true).await;
            let mut stream = MessageStream::from(&conn);
            let (_, mut write) = bus.split().take();
            for invalid in [&member[..], &unknown_type, &nested.data()[..]] {
                write.sendmsg(invalid, &[ignored]).await.unwrap();
                write.sendmsg(next.data(), &[taken]).await.unwrap();

                let msg = stream.next().await.unwrap().unwrap();

                assert_eq!(msg.data()[..], next.data()[..]);
                let inodes: Vec<_> = msg.data().fds().iter().map(inode).collect();
                assert_eq!(inodes, [inode(&taken)], "it took another descriptor");
            }
        });
    }

    /// A read half of your own can make the messages itself. A connection to a bus over such a half
    /// only ignores an invalid message that the half puts into the buffer of the connection.
    /// Otherwise, the error of the half ends the connection.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn a_read_half_of_your_own_to_a_bus() {
        let signal = || Message::signal("/", "org.zbus.Test", "Test").unwrap();
        // SAFETY: The body holds no file descriptors.
        let invalid = unsafe { signal().build_raw_body(&[0; 4], too_deep(), vec![]) }.unwrap();
        let valid = signal().build(&()).unwrap();
        let bytes = [&invalid.data()[..], &valid.data()[..]].concat();

        crate::utils::block_on(async {
            for clear_buffer_on_error in [false, true] {
                let (conn, bus) = over_a_read_half(true, |half| {
                    Box::new(Messages {
                        half,
                        clear_buffer_on_error,
                    })
                })
                .await;
                let mut stream = MessageStream::from(&conn);
                let (_, mut write) = bus.split().take();

                write.sendmsg(&bytes, &[]).await.unwrap();

                match stream.next().await.unwrap() {
                    Ok(msg) => {
                        assert!(!clear_buffer_on_error, "the connection goes on");
                        assert_eq!(msg.data()[..], valid.data()[..]);
                    }
                    Err(error) => {
                        assert!(clear_buffer_on_error, "the connection ended: {error:?}");
                        assert!(matches!(error, Error::Variant(_)), "{error:?}");
                    }
                }
            }
        });
    }

    /// A read half of your own can fail on a message of an unknown type, as there's no `Message`
    /// for it. The connection still ignores such a message, unless it's invalid and from the peer
    /// of a peer-to-peer connection.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn a_read_half_of_your_own_that_fails_on_unknown_types() {
        /// Fails on the first of the messages in `received`, once the peer sends a byte. It leaves
        /// them all in the buffer of the connection. `half` receives the messages after that.
        #[derive(Debug)]
        struct FailsOnce {
            half: Box<dyn ReadHalf>,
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

        let signal = Message::signal("/", "org.zbus.Test", "Ticked").unwrap();
        let next = signal.build(&()).unwrap();
        let mut unknown = next.data().to_vec();
        unknown[1] = 5;
        let mut invalid = unknown.clone();
        // The name of a member can't have a dot in it.
        let name = invalid.windows(6).position(|name| name == b"Ticked");
        invalid[name.unwrap()] = b'.';

        crate::utils::block_on(async {
            for (is_bus, first, is_ignored) in [
                (true, &unknown, true),
                (true, &invalid, true),
                (false, &unknown, true),
                (false, &invalid, false),
            ] {
                let received = Some([&first[..], &next.data()[..]].concat());
                let (conn, peer) =
                    over_a_read_half(is_bus, |half| Box::new(FailsOnce { half, received })).await;
                let mut stream = MessageStream::from(&conn);
                let (_, mut write) = peer.split().take();

                write.sendmsg(&[0], &[]).await.unwrap();

                let received = stream.next().await.unwrap();
                assert_eq!(received.is_ok(), is_ignored, "{is_bus}: {received:?}");
                if let Ok(msg) = received {
                    assert_eq!(msg.data()[..], next.data()[..]);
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
        let signal = Message::signal("/", "org.zbus.Test", "Test").unwrap();
        // SAFETY: The body holds no file descriptors.
        let invalid = unsafe { signal.build_raw_body(&[0; 4], too_deep(), vec![]) }.unwrap();

        crate::utils::block_on(async {
            let (conn, bus) = connection(true).await;
            let (_, mut write) = bus.split().take();
            // The start of the first read is activity too. It can end one of the two waits, but not
            // both.
            for _ in 0..2 {
                let activity = conn.monitor_activity();
                write.sendmsg(invalid.data(), &[]).await.unwrap();

                activity.await;
            }
        });
    }

    /// An invalid reply from a bus fails the method call that it replies to. The error says what is
    /// wrong with the reply. The connection and its other calls go on.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn an_invalid_reply_from_a_bus_fails_its_call() {
        crate::utils::block_on(async {
            let (conn, bus) = connection(true).await;
            let (mut read, mut write) = bus.split().take();
            let call = || conn.call_method(None::<()>, "/", None::<()>, "Test", &());
            let calls = async { (call().await, call().await) };
            let replies = async {
                for valid in [false, true] {
                    let call = read.receive_message(0, &mut vec![], &mut vec![]).await;
                    let reply = Message::method_return(&call.unwrap().header()).unwrap();
                    let reply = if valid {
                        reply.build(&())
                    } else {
                        // SAFETY: The body holds no file descriptors.
                        unsafe { reply.build_raw_body(&[0; 4], too_deep(), vec![]) }
                    };
                    write.sendmsg(reply.unwrap().data(), &[]).await.unwrap();
                }
            };

            let ((first, second), ()) = join(calls, replies).await;

            assert!(matches!(first.unwrap_err(), Error::Variant(_)));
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
        let signal = |number: u8| {
            let signal = Message::signal("/", "org.zbus.Test", "Ticked").unwrap();
            signal.build(&number).unwrap()
        };
        let number = |msg: Message| msg.body().deserialize::<u8>().unwrap();

        crate::utils::block_on(async {
            let over_your_own = over_a_read_half(true, |half| {
                Box::new(Messages {
                    half,
                    clear_buffer_on_error: false,
                })
            });
            for (conn, bus) in [connection(true).await, over_your_own.await] {
                let (mut read, mut write) = bus.split().take();
                let signals = MessageStream::from(&conn);
                let mut received = signals.clone();
                let reply = conn
                    .call_method_raw(None::<()>, "/", None::<()>, "Test", BitFlags::empty(), &())
                    .await
                    .unwrap()
                    .unwrap();

                let call = read.receive_message(0, &mut vec![], &mut vec![]).await;
                let invalid = Message::method_return(&call.unwrap().header()).unwrap();
                // SAFETY: The body holds no file descriptors.
                let invalid = unsafe { invalid.build_raw_body(&[0; 4], too_deep(), vec![]) };
                for msg in [signal(1), invalid.unwrap(), signal(2)] {
                    write.sendmsg(msg.data(), &[]).await.unwrap();
                }
                // Everything is queued once the last signal is.
                for i in [1, 2] {
                    assert_eq!(number(received.next().await.unwrap().unwrap()), i);
                }

                let joined = {
                    use ordered_stream::{FromFuture, OrderedStreamExt, join};

                    join(signals, FromFuture::from(reply)).into_stream()
                };
                let joined: Vec<_> = joined.take(3).map(|msg| msg.map(number)).collect().await;
                assert!(
                    matches!(joined[..], [Ok(1), Err(Error::Variant(_)), Ok(2)]),
                    "{joined:?}"
                );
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
        let signal = || Message::signal("/", "org.zbus.Test", "Test").unwrap();
        let mut another_version = signal().build(&()).unwrap().data().to_vec();
        another_version[3] = 2;
        // SAFETY: The body holds no file descriptors.
        let invalid = unsafe { signal().build_raw_body(&[0; 4], too_deep(), vec![]) }.unwrap();
        let error = too_deep().to_string().parse::<Signature>().unwrap_err();
        let invalid_signature = Error::from(error);

        crate::utils::block_on(async {
            for (is_bus, bytes, error) in [
                (true, &another_version[..], &Error::InvalidField),
                (false, &another_version, &Error::InvalidField),
                (false, invalid.data(), &invalid_signature),
            ] {
                let (conn, peer) = connection(is_bus).await;
                let mut stream = MessageStream::from(&conn);
                let (mut read, mut write) = peer.split().take();

                write.sendmsg(bytes, &[]).await.unwrap();

                assert_eq!(stream.next().await.unwrap().unwrap_err(), *error);
                assert!(stream.next().await.is_none(), "the stream lives on");
                let end = read.recvmsg(&mut [0]).await.unwrap_err();
                assert_eq!(end.kind(), ErrorKind::BrokenPipe);
                conn.closed().await;
            }
        });
    }

    /// File descriptors of a message that come in parts end a connection with an I/O error. The
    /// peer sees the end of the connection then too.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn file_descriptors_in_parts_end_a_connection() {
        let (fd, _) = std::io::pipe().unwrap();
        let msg = Message::signal("/", "org.zbus.Test", "Test").unwrap();
        let msg = msg.build(&()).unwrap();
        let (first, rest) = msg.data().split_at(20);

        crate::utils::block_on(async {
            let (conn, peer) = connection(false).await;
            let mut stream = MessageStream::from(&conn);
            let (mut read, mut write) = peer.split().take();

            for part in [first, rest] {
                write.sendmsg(part, &[fd.as_fd()]).await.unwrap();
            }

            let error = stream.next().await.unwrap().unwrap_err();
            assert!(
                matches!(&error, Error::InputOutput(e) if e.kind() == ErrorKind::InvalidData),
                "{error:?}"
            );
            let end = read.recvmsg(&mut [0]).await.unwrap_err();
            assert_eq!(end.kind(), ErrorKind::BrokenPipe);
            conn.closed().await;
        });
    }

    /// The end of the input ends a connection too, but it leaves the socket open. So a peer that
    /// only shut down its writing end still gets the reply to its method call.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn a_peer_that_shut_down_its_writing_end_gets_its_reply() {
        let call = Message::method_call("/", "Test").unwrap();
        let call = call.build(&()).unwrap();

        crate::utils::block_on(async {
            let (conn, peer) = connection(false).await;
            let mut stream = MessageStream::from(&conn);
            let socket = net::UnixStream::from(peer.as_fd().try_clone_to_owned().unwrap());
            let (mut read, mut write) = peer.split().take();

            write.sendmsg(call.data(), &[]).await.unwrap();
            socket.shutdown(Shutdown::Write).unwrap();

            let call = stream.next().await.unwrap().unwrap();
            conn.closed().await;
            let mut receive = async || read.receive_message(0, &mut vec![], &mut vec![]).await;
            // The reader has the time to close the socket here.
            let early = timeout::timeout(receive(), Duration::from_millis(100)).await;
            assert!(
                matches!(&early, Err(Error::InputOutput(e)) if e.kind() == ErrorKind::TimedOut),
                "{early:?}"
            );

            conn.reply(&call.header(), &()).await.unwrap();

            let reply = receive().await.unwrap();
            assert_eq!(reply.message_type(), Type::MethodReturn);
        });
    }

    /// A connection whose reader panics as it receives a message with the member `Panic`, and its
    /// peer.
    async fn with_a_panicking_reader() -> (Connection, Connection) {
        let guid = Guid::generate();
        let (channel, peer_channel) = Channel::pair();

        try_join!(
            Builder::authenticated_socket(PanickingChannel(channel), guid.clone())
                .unwrap()
                .p2p()
                .build(),
            Builder::authenticated_socket(peer_channel, guid)
                .unwrap()
                .p2p()
                .build(),
        )
        .unwrap()
    }

    /// A channel whose reader panics as it receives a message with the member `Panic`.
    struct PanickingChannel(Channel);

    impl Socket for PanickingChannel {
        type ReadHalf = PanickingReader;
        type WriteHalf = Writer;

        fn split(self) -> Split<Self::ReadHalf, Self::WriteHalf> {
            let (read, write) = self.0.split().take();

            Split::new(PanickingReader(read), write)
        }
    }

    #[derive(Debug)]
    struct PanickingReader(Reader);

    #[async_trait::async_trait]
    impl ReadHalf for PanickingReader {
        async fn receive_message(
            &mut self,
            seq: u64,
            already_received_bytes: &mut Vec<u8>,
            #[cfg(unix)] already_received_fds: &mut Vec<std::os::fd::OwnedFd>,
        ) -> crate::Result<Message> {
            let msg = self
                .0
                .receive_message(
                    seq,
                    already_received_bytes,
                    #[cfg(unix)]
                    already_received_fds,
                )
                .await?;
            assert_ne!(msg.header().member().unwrap(), "Panic");

            Ok(msg)
        }
    }

    /// A connection to a bus, or a peer-to-peer one, and the other end of its socket.
    #[cfg(unix)]
    async fn connection(is_bus: bool) -> (Connection, UnixStream) {
        over_a_read_half(is_bus, std::convert::identity).await
    }

    /// As `connection`, but `make_half` makes the read half of the connection out of zbus's own.
    #[cfg(unix)]
    async fn over_a_read_half<M>(is_bus: bool, make_half: M) -> (Connection, UnixStream)
    where
        M: FnOnce(Box<dyn ReadHalf>) -> Box<dyn ReadHalf>,
    {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (read, write) = ours.split().take();
        let split = Split::new(
            make_half(Box::new(read)),
            Box::new(write) as Box<dyn WriteHalf>,
        );
        let mut builder = Builder::authenticated_socket(split, Guid::generate()).unwrap();
        if !is_bus {
            builder = builder.p2p();
        }

        (builder.build().await.unwrap(), theirs)
    }

    /// A read half of your own that makes the messages itself.
    #[cfg(unix)]
    #[derive(Debug)]
    struct Messages {
        half: Box<dyn ReadHalf>,
        /// Whether it leaves no invalid message in the buffer of the connection.
        clear_buffer_on_error: bool,
    }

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
            let msg = self.half.receive_message(0, bytes, fds).await;
            if msg.is_err() && self.clear_buffer_on_error {
                bytes.clear();
            }

            msg
        }
    }

    #[cfg(all(unix, not(feature = "tokio")))]
    type UnixStream = async_io::Async<std::os::unix::net::UnixStream>;

    /// A signature that has more nested arrays than the specification allows.
    #[cfg(unix)]
    fn too_deep() -> Signature {
        (0..33).fold(Signature::U8, |child, _| Signature::array(child))
    }

    /// The inode of the file that `fd` is open on.
    #[cfg(unix)]
    fn inode(fd: &impl AsFd) -> u64 {
        use std::os::unix::fs::MetadataExt;

        let file = std::fs::File::from(fd.as_fd().try_clone_to_owned().unwrap());

        file.metadata().unwrap().ino()
    }
}
