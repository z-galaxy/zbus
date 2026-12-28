use std::{
    collections::HashMap,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use event_listener::Event;
use tracing::{debug, instrument, trace};

use crate::{
    Executor, Message, OwnedMatchRule, Task,
    async_lock::Mutex,
    connection::{MsgBroadcaster, PendingMethodCalls},
    message::Type,
};

use super::socket::ReadHalf;

#[derive(Debug)]
pub(crate) struct SocketReader {
    socket: Box<dyn ReadHalf>,
    senders: Arc<Mutex<HashMap<Option<OwnedMatchRule>, MsgBroadcaster>>>,
    pending_method_calls: PendingMethodCalls,
    already_received_bytes: Vec<u8>,
    #[cfg(unix)]
    already_received_fds: Vec<std::os::fd::OwnedFd>,
    prev_seq: u64,
    socket_status: Arc<SocketStatus>,
}

impl SocketReader {
    pub fn new(
        socket: Box<dyn ReadHalf>,
        senders: Arc<Mutex<HashMap<Option<OwnedMatchRule>, MsgBroadcaster>>>,
        pending_method_calls: PendingMethodCalls,
        already_received_bytes: Vec<u8>,
        #[cfg(unix)] already_received_fds: Vec<std::os::fd::OwnedFd>,
        socket_status: Arc<SocketStatus>,
    ) -> Self {
        Self {
            socket,
            senders,
            pending_method_calls,
            already_received_bytes,
            #[cfg(unix)]
            already_received_fds,
            prev_seq: 0,
            socket_status,
        }
    }

    pub fn spawn(self, executor: &Executor<'_>) -> Task<()> {
        executor.spawn(self.receive_msg(), "socket reader")
    }

    // Keep receiving messages and put them on the queue.
    #[instrument(name = "socket reader", skip(self), level = "trace")]
    async fn receive_msg(mut self) {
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

            if msg.is_err() {
                senders.clear();
                self.socket_status.closed.store(true, Ordering::Release);
                self.socket_status.closed_event.notify(usize::MAX);
                trace!("Socket reading task stopped");

                return;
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
        self.socket_status.activity_event.notify(usize::MAX);
        let seq = self.prev_seq + 1;
        let msg = self
            .socket
            .receive_message(
                seq,
                &mut self.already_received_bytes,
                #[cfg(unix)]
                &mut self.already_received_fds,
            )
            .await?;
        self.prev_seq = seq;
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
    use futures_util::{StreamExt, future::join3, stream::FusedStream, try_join};
    use ntest::timeout;
    use test_log::test;

    use crate::{
        Guid, Message, MessageStream,
        connection::{
            Builder,
            socket::{
                Channel, ReadHalf, Socket, Split,
                channel::{Reader, Writer},
            },
        },
    };

    /// A connection whose reader panics ends. Nobody waits for it for good, even if someone else
    /// has the senders of the streams locked as the reader ends.
    #[test]
    #[timeout(15000)]
    fn a_reader_that_panics_ends_the_connection() {
        crate::utils::block_on(async {
            let guid = Guid::generate();
            let (channel, peer_channel) = Channel::pair();
            let (conn, peer) = try_join!(
                Builder::authenticated_socket(PanickingChannel(channel), guid.clone())
                    .unwrap()
                    .p2p()
                    .build(),
                Builder::authenticated_socket(peer_channel, guid)
                    .unwrap()
                    .p2p()
                    .build(),
            )
            .unwrap();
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
}
