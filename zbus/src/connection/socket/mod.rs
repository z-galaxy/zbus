//! The transport layer of a connection.
//!
//! Implement [`Socket`], and the [`ReadHalf`] and [`WriteHalf`] that it splits into, to run a
//! connection over a transport of your own.

#[cfg(feature = "p2p")]
pub mod channel;
#[cfg(feature = "p2p")]
pub use channel::Channel;

mod split;
pub(crate) use split::Writes;
pub use split::{BoxedSplit, Split};

use std::{io, mem};

#[cfg(unix)]
use crate::utils::FDS_MAX;
use crate::{
    Message,
    conn::AuthMechanism,
    fdo::ConnectionCredentials,
    log::trace,
    message::{Invalid, Received, header::MIN_MESSAGE_SIZE},
};
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

#[cfg(unix)]
pub(crate) type RecvmsgResult = io::Result<(usize, Vec<OwnedFd>)>;

#[cfg(not(unix))]
pub(crate) type RecvmsgResult = io::Result<usize>;

/// Trait representing some transport layer over which the DBus protocol can be used.
///
/// In order to allow simultaneous reading and writing, this trait requires you to split the socket
/// into a read half and a write half. The reader and writer halves can be any types that implement
/// [`ReadHalf`] and [`WriteHalf`] respectively.
///
/// A unix or TCP stream needs none of this: hand the socket itself to [`Builder::unix_stream`] or
/// [`Builder::tcp_stream`] and the connection drives it on its own runtime. Implement this trait
/// for a transport that is neither, such as a VSOCK stream, an in-process channel or a tunnel of
/// your own, and hand it to [`Builder::socket`] or [`Builder::authenticated_socket`].
///
/// # Example
///
/// An implementation for any stream of Tokio's, the `VsockStream` of the [tokio-vsock] crate
/// among them:
///
/// ```
/// # #[cfg(unix)]
/// # mod example {
/// use std::{
///     fmt::Debug,
///     io,
///     os::fd::{BorrowedFd, OwnedFd},
/// };
///
/// use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
/// use zbus::{
///     connection::{
///         AuthMechanism,
///         socket::{ReadHalf, Socket, Split, WriteHalf},
///     },
///     export::async_trait::async_trait,
/// };
///
/// /// A stream of Tokio's, as a socket for a connection to run over.
/// #[derive(Debug)]
/// pub struct Stream<S>(pub S);
///
/// impl<S> Socket for Stream<S>
/// where
///     S: AsyncRead + AsyncWrite + Debug + Send + Sync + 'static,
/// {
///     type ReadHalf = Reader<S>;
///     type WriteHalf = Writer<S>;
///
///     fn split(self) -> Split<Reader<S>, Writer<S>> {
///         let (read, write) = tokio::io::split(self.0);
///
///         Split::new(Reader(read), Writer(write))
///     }
/// }
///
/// /// The half of a `Stream` that a connection receives through.
/// #[derive(Debug)]
/// pub struct Reader<S>(tokio::io::ReadHalf<S>);
///
/// #[async_trait]
/// impl<S> ReadHalf for Reader<S>
/// where
///     S: AsyncRead + Debug + Send + Sync + 'static,
/// {
///     async fn recvmsg(&mut self, buffer: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
///         let read = self.0.read(buffer).await?;
///
///         // Only bytes come over the stream, never file descriptors.
///         Ok((read, vec![]))
///     }
///
///     fn auth_mechanism(&self) -> AuthMechanism {
///         // The peer has no credentials to check.
///         AuthMechanism::Anonymous
///     }
/// }
///
/// /// The half of a `Stream` that a connection sends through.
/// #[derive(Debug)]
/// pub struct Writer<S>(tokio::io::WriteHalf<S>);
///
/// #[async_trait]
/// impl<S> WriteHalf for Writer<S>
/// where
///     S: AsyncWrite + Debug + Send + Sync + 'static,
/// {
///     async fn sendmsg(&mut self, buffer: &[u8], _fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
///         // There are never any file descriptors to send: neither half says it can pass them,
///         // so the connection turns away any message that carries some.
///         self.0.write(buffer).await
///     }
///
///     async fn flush(&mut self) -> io::Result<()> {
///         // zbus calls this once it has handed over a whole message, so that a stream that
///         // buffers sends it on.
///         self.0.flush().await
///     }
///
///     async fn close(&mut self) -> io::Result<()> {
///         self.0.shutdown().await
///     }
///
///     fn can_resume_writes(&self) -> bool {
///         // `write` takes nothing in a call that is dropped before it returns, and `flush` sends
///         // on what a buffered stream holds, so a send can stop midway and go on later.
///         true
///     }
/// }
/// # }
/// #
/// # // Any stream of Tokio's carries a connection through the halves above, a buffered one too.
/// # #[cfg(all(unix, feature = "p2p"))]
/// # #[tokio::main]
/// # async fn main() -> zbus::Result<()> {
/// #     use tokio::io::BufStream;
/// #     use zbus::{Guid, connection::Builder};
/// #
/// #     let (p0, p1) = tokio::net::UnixStream::pair()?;
/// #     let (p0, p1) = (BufStream::new(p0), BufStream::new(p1));
/// #     let (_client, _server) = futures_util::try_join!(
/// #         Builder::socket(example::Stream(p0)).p2p().build(),
/// #         Builder::socket(example::Stream(p1)).server(Guid::generate()).p2p().build(),
/// #     )?;
/// #
/// #     Ok(())
/// # }
/// #
/// # #[cfg(not(all(unix, feature = "p2p")))]
/// # fn main() {}
/// ```
///
/// `Builder::socket(Stream(stream))` then builds a connection over `stream`. A stream of Tokio's
/// is driven by the Tokio runtime it was created in, so create the stream and build the
/// connection inside that runtime; with the `tokio` feature, the connection runs on that runtime
/// as well. As the peer on such a stream has no credentials to check, the read half asks for the
/// `ANONYMOUS` authentication mechanism, which a bus at the other end has to allow.
///
/// [`Builder::unix_stream`]: crate::connection::Builder::unix_stream
/// [`Builder::tcp_stream`]: crate::connection::Builder::tcp_stream
/// [`Builder::socket`]: crate::connection::Builder::socket
/// [`Builder::authenticated_socket`]: crate::connection::Builder::authenticated_socket
/// [tokio-vsock]: https://docs.rs/tokio-vsock
pub trait Socket {
    /// The type of the read half that [`Socket::split`] returns.
    type ReadHalf: ReadHalf;
    /// The type of the write half that [`Socket::split`] returns.
    type WriteHalf: WriteHalf;

    /// Split the socket into a read half and a write half.
    fn split(self) -> Split<Self::ReadHalf, Self::WriteHalf>
    where
        Self: Sized;
}

/// The read half of a socket.
///
/// See [`Socket`] for more details.
#[async_trait::async_trait]
pub trait ReadHalf: std::fmt::Debug + Send + Sync + 'static {
    /// Receive a message on the socket.
    ///
    /// This is the higher-level method to receive a full D-Bus message.
    ///
    /// The default implementation uses `recvmsg` to receive the message. Implementers should
    /// override either this or `recvmsg`. Note that if you override this method, zbus will not be
    /// able perform an authentication handshake and hence will skip the handshake. Therefore your
    /// implementation will only be useful for pre-authenticated connections or connections that do
    /// not require authentication.
    ///
    /// # Parameters
    ///
    /// - `seq`: The position of the message among those that the connection receives
    ///   ([`Message::recv_position`]). If the returned message has another position, the connection
    ///   sets this one on it.
    /// - `already_received_bytes`: Sometimes, zbus already received some bytes from the socket
    ///   belonging to the first message(s) (as part of the connection handshake process). This is
    ///   the buffer containing those bytes (if any). If you're implementing this method, most
    ///   likely you can safely ignore this parameter, unless you leave bytes in it on an error.
    /// - `already_received_fds`: Same goes for file descriptors belonging to first messages.
    ///
    /// # Errors
    ///
    /// An error ends the connection, unless it's about a message that the connection ignores: a
    /// well-formed message of an unknown type, or an invalid one from a bus
    /// ([`Connection::is_closed`]). For that, this method has to leave the whole message at the
    /// start of `already_received_bytes`, and its file descriptors at the start of
    /// `already_received_fds`. The connection takes them out. What is left goes to the next call of
    /// this method, which has to use it before anything that it reads from the socket. Otherwise,
    /// the messages after the ignored one are lost. The default implementation does all of this.
    ///
    /// [`Connection::is_closed`]: crate::Connection::is_closed
    async fn receive_message(
        &mut self,
        seq: u64,
        already_received_bytes: &mut Vec<u8>,
        #[cfg(unix)] already_received_fds: &mut Vec<OwnedFd>,
    ) -> crate::Result<Message> {
        // The primary header says how long the whole message is, so it is read on its own first.
        // Each read is straight into `already_received_bytes`, no further than the end of the
        // message, and into room for no more than `READ_MAX` bytes of it. The allocation grows as
        // the bytes of the message come in, up to its exact length.
        loop {
            let have = already_received_bytes.len();
            let want = if have < MIN_MESSAGE_SIZE {
                MIN_MESSAGE_SIZE
            } else {
                let len = Received::message_len(already_received_bytes)?;
                if have >= len {
                    let msg = take_message(
                        seq,
                        len,
                        already_received_bytes,
                        #[cfg(unix)]
                        already_received_fds,
                    )?;
                    match msg {
                        Some(msg) => return Ok(msg),
                        // The message is one to ignore, so the next one takes its place.
                        None => continue,
                    }
                }

                len
            };
            if already_received_bytes.capacity() == have {
                already_received_bytes.reserve_exact(room_for_more(have, want));
            }
            let end = want.min(already_received_bytes.capacity());
            let mut room = Room::new(already_received_bytes, end.min(have + READ_MAX));
            let received = self.recvmsg(room.unfilled()).await;
            #[cfg(unix)]
            let (read, fds) = received?;
            #[cfg(not(unix))]
            let read = received?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "failed to receive message",
                )
                .into());
            }
            room.filled(read);
            #[cfg(unix)]
            {
                // The descriptors wait in the order they came in, for the messages to take them.
                already_received_fds.extend(fds);
                if already_received_fds.len() > FDS_MAX {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "too many file descriptors that no header counts",
                    )
                    .into());
                }
            }
        }
    }

    /// Attempt to receive bytes from the socket.
    ///
    /// On success, returns the number of bytes read as well as a `Vec` containing
    /// any associated file descriptors.
    ///
    /// The default implementation simply panics. Implementers must override either `read_message`
    /// or this method.
    async fn recvmsg(&mut self, _buf: &mut [u8]) -> RecvmsgResult {
        unimplemented!("`ReadHalf` implementers must either override `read_message` or `recvmsg`");
    }

    /// Return whether passing file descriptors is supported.
    ///
    /// Default implementation returns `false`.
    fn can_pass_unix_fd(&self) -> bool {
        false
    }

    /// The peer credentials.
    async fn peer_credentials(&mut self) -> io::Result<ConnectionCredentials> {
        Ok(ConnectionCredentials::default())
    }

    /// The authentication mechanism to use for this socket on the target OS.
    ///
    /// Default is `AuthMechanism::External`.
    fn auth_mechanism(&self) -> AuthMechanism {
        AuthMechanism::External
    }

    /// Whether this half can take out what it read off the socket and is yet to return in a
    /// message, through [`ReadHalf::take_unread`], for its connection to be handed over.
    ///
    /// Only connections over the sockets that zbus drives are handed over, as the store that a
    /// hand-over goes to can't take one over a socket of your own (`Connection::hand_over`). So
    /// this is for the halves that zbus makes, and hidden: a half of your own has no use for it.
    ///
    /// A half that returns `true` promises four things:
    ///
    /// * [`ReadHalf::receive_message`] is cancel-safe. Its connection drops the future of a call
    ///   wherever it waits, and whatever the call read off the socket by then has to be kept,
    ///   either in `already_received_bytes` and `already_received_fds` or in the half, for
    ///   `take_unread` to take out.
    /// * `receive_message` takes `already_received_bytes` and `already_received_fds` ahead of
    ///   anything that it reads, or fails on them if it can't make messages of them, rather than
    ///   leave them behind. That is how a connection that takes over gets what the other one left
    ///   unread.
    /// * `receive_message` fails with an I/O error of kind
    ///   [`UnexpectedEof`](io::ErrorKind::UnexpectedEof) at the end of the input, once the peer
    ///   closed its end of the socket, as the default implementation does, and with no error of
    ///   that kind otherwise. A connection that comes to that end can still be handed over, with
    ///   what it read, as the peer took nothing away from that, while one that ends on any other
    ///   error can't.
    /// * Nothing underneath the half holds on to bytes of the socket that `take_unread` can't take
    ///   out, as a buffered stream does.
    ///
    /// A half that implements [`ReadHalf::recvmsg`] so that a call dropped while it waits loses
    /// nothing, and that reads nothing at the end of the input, and leaves `receive_message` to
    /// the default implementation, keeps the first three promises, and holds nothing for
    /// `take_unread` to take out: the default implementation keeps what it read of a message in
    /// `already_received_bytes` and `already_received_fds`, and never reads past the end of the
    /// message.
    ///
    /// The read half of a `Channel` returns `true`. A channel carries whole messages, so it takes
    /// the whole messages that it is given as already received ahead of those that come over the
    /// channel, and fails on part of one. The end of its input is the other end of the channel
    /// being closed.
    ///
    /// The default implementation returns `false`, for which a hand-over fails with
    /// [`Error::Unsupported`].
    ///
    /// This method is only available on Linux, with the `handover` feature.
    ///
    /// [`Error::Unsupported`]: crate::Error::Unsupported
    #[doc(hidden)]
    #[cfg(all(target_os = "linux", feature = "handover"))]
    fn can_take_unread(&self) -> bool {
        false
    }

    /// Move what this half read off the socket, and is yet to return in a message, to the end of
    /// `bytes`. Move the file descriptors that came in with it, and that no message took, to the
    /// end of `fds`. Both go in the order that they came in.
    ///
    /// `bytes` and `fds` hold the `already_received_bytes` and `already_received_fds` that a
    /// connection keeps for its next call to [`ReadHalf::receive_message`]. The connection calls
    /// this after `receive_message` failed. If `bytes` then start with a whole message that the
    /// connection ignores, and `fds` hold all of its file descriptors, the connection can drop that
    /// message. It then goes on with the messages after it. Otherwise, the connection ends.
    ///
    /// With the `handover` feature, on Linux, a connection also calls this once, as it stops
    /// reading for a hand-over, if `ReadHalf::can_take_unread` says that it can. That comes after
    /// its last call to `receive_message`. The connection may have dropped the future of that call
    /// while it waited.
    ///
    /// This is hidden because only the halves that zbus makes need it. The default implementation
    /// moves nothing. That suits a half that keeps nothing of its own from one call of
    /// `receive_message` to the next, such as one that leaves `receive_message` to the default
    /// implementation. If any other half fails on an invalid message that it keeps to itself, the
    /// connection ends.
    #[doc(hidden)]
    fn take_unread(&mut self, bytes: &mut Vec<u8>, #[cfg(unix)] fds: &mut Vec<OwnedFd>) {
        let _ = bytes;
        #[cfg(unix)]
        let _ = fds;
    }
}

/// The write half of a socket.
///
/// See [`Socket`] for more details.
#[async_trait::async_trait]
pub trait WriteHalf: std::fmt::Debug + Send + Sync + 'static {
    /// Send a message on the socket.
    ///
    /// This is the higher-level method to send a full D-Bus message.
    ///
    /// The default implementation uses `sendmsg` to send the message, and then `flush`.
    /// Implementers should override either this or `sendmsg`. A connection over a half that can
    /// resume writes ([`WriteHalf::can_resume_writes`]) doesn't call this.
    async fn send_message(&mut self, msg: &Message) -> crate::Result<()> {
        let data = msg.data();
        let serial = msg.primary_header().serial_num();

        trace!("Sending message: {:?}", msg);
        let mut pos = 0;
        while pos < data.len() {
            #[cfg(unix)]
            let fds = if pos == 0 {
                data.fds().iter().map(|f| f.as_fd()).collect()
            } else {
                vec![]
            };
            pos += self
                .sendmsg(
                    &data[pos..],
                    #[cfg(unix)]
                    &fds,
                )
                .await?;
        }
        self.flush().await?;
        trace!("Sent message with serial: {}", serial);

        Ok(())
    }

    /// Send several messages on the socket, in order.
    ///
    /// This is the higher-level method to send several full D-Bus messages, which a socket may hand
    /// over with fewer writes than it takes to send them one by one.
    ///
    /// The default implementation sends them one by one with `send_message`. Implementers that can
    /// write several messages at once should override it. File descriptors travel with the write
    /// they are sent with, so a message with file descriptors has to go in a write of its own,
    /// which sends them along: a bus such as dbus-broker gives the file descriptors that come with
    /// a read to the message that the read ends in.
    ///
    /// If this fails, the messages before the one that it failed on have been sent in full, and
    /// that one may have been sent in part.
    ///
    /// A connection over a half that can resume writes ([`WriteHalf::can_resume_writes`]) doesn't
    /// call this.
    async fn send_messages(&mut self, msgs: &[Message]) -> crate::Result<()> {
        for msg in msgs {
            self.send_message(msg).await?;
        }

        Ok(())
    }

    /// Attempt to send a message on the socket
    ///
    /// On success, return the number of bytes written. There may be a partial write, in
    /// which case the caller is responsible for sending the remaining data by calling this
    /// method again until everything is written, or it fails.
    ///
    /// If at least one byte has been written, then all the provided file descriptors will
    /// have been sent as well, and should not be provided again in subsequent calls.
    ///
    /// If the underlying transport does not support transmitting file descriptors, this
    /// will return `Err(ErrorKind::InvalidInput)`.
    ///
    /// The default implementation simply panics. Implementers must override either `send_message`
    /// or this method. A half that can resume writes ([`WriteHalf::can_resume_writes`]) must
    /// override this one, which zbus then calls directly.
    async fn sendmsg(
        &mut self,
        _buffer: &[u8],
        #[cfg(unix)] _fds: &[BorrowedFd<'_>],
    ) -> io::Result<usize> {
        unimplemented!("`WriteHalf` implementers must either override `send_message` or `sendmsg`");
    }

    /// Flush whatever the socket holds on to of the bytes `sendmsg` was given.
    ///
    /// The default `send_message` calls this once it has handed a whole message to `sendmsg`, and a
    /// connection over a half that can resume writes ([`WriteHalf::can_resume_writes`]) once a send
    /// has handed it all of its messages. The authentication handshake calls it each time before
    /// it waits for the peer to answer, so the commands it pipelines go out together, and
    /// [`Connection::flush`] calls it last. A socket that holds on to what it is given, such as one
    /// over a buffered or encrypted stream, has to send it on here: zbus has no other way to flush
    /// it, and the peer would never see it otherwise.
    ///
    /// The default implementation does nothing, which suits a socket that sends what it is given
    /// right away.
    ///
    /// [`Connection::flush`]: crate::Connection::flush
    async fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// The dbus daemon on `freebsd` and `dragonfly` currently requires sending the zero byte
    /// as a separate message with SCM_CREDS, as part of the `EXTERNAL` authentication on unix
    /// sockets. This method is used by the authentication machinery in zbus to send this
    /// zero byte. Socket implementations based on unix sockets should implement this method.
    #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
    async fn send_zero_byte(&mut self) -> io::Result<Option<usize>> {
        Ok(None)
    }

    /// Close the socket.
    ///
    /// After this call, it is valid for all reading and writing operations to fail.
    async fn close(&mut self) -> io::Result<()>;

    /// Whether passing file descriptors is supported.
    ///
    /// Default implementation returns `false`.
    fn can_pass_unix_fd(&self) -> bool {
        false
    }

    /// The peer credentials.
    async fn peer_credentials(&mut self) -> io::Result<ConnectionCredentials> {
        Ok(ConnectionCredentials::default())
    }

    /// Whether writes through this half can be resumed: whether, once a send on the connection is
    /// dropped, or fails, in the middle of a message, the next send or [`Connection::flush`] can
    /// write the rest of that message.
    ///
    /// For that, zbus writes through [`WriteHalf::sendmsg`] itself, a message at a time, counting
    /// what each call takes, and calls neither [`WriteHalf::send_message`] nor
    /// [`WriteHalf::send_messages`]. A half that returns `true` promises that `sendmsg`:
    ///
    /// * takes the bytes that it is given as they are, in order, for the peer;
    /// * returns exactly how many of them it took;
    /// * sends the file descriptors that it is given along with the first byte that it takes;
    /// * takes nothing in a call whose future is dropped before it returns;
    ///
    /// and that [`WriteHalf::flush`] sends on all that `sendmsg` took and the half still holds, and
    /// loses none of it in a call whose future is dropped before it returns, which leaves it for
    /// the next call to `flush`.
    ///
    /// zbus hands `sendmsg` the file descriptors of each message along with its first byte, and
    /// calls `flush` once a send wrote all of its messages. A call to `sendmsg` that takes none of
    /// what it is given fails the send, with an I/O error of kind
    /// [`WriteZero`](io::ErrorKind::WriteZero). A send that is dropped, or that fails, midway
    /// leaves the rest of its message for the connection to write ahead of anything else, as
    /// [`Connection::send`] tells.
    ///
    /// With the `handover` feature, on Linux, once a hand-over of the connection is prepared
    /// (`Connection::prepare_hand_over`), a send drops the future of a call to `sendmsg` or `flush`
    /// that waits, rather than wait for it, and the connection keeps what is left, for a later send
    /// or [`Connection::flush`].
    ///
    /// The default implementation returns `false`, which suits a half that sends whole messages
    /// through `send_message` and `send_messages`. Over such a half, a send that is dropped, or
    /// that fails, in the middle of a message can leave part of it on the socket, after which the
    /// peer can make no sense of anything that the connection sends.
    ///
    /// With the `handover` feature, on Linux, `Connection::prepare_hand_over` returns `false` for
    /// a connection over such a half, as its sends have to wait for the half.
    ///
    /// zbus asks this once, as the connection is built.
    ///
    /// [`Connection::flush`]: crate::Connection::flush
    /// [`Connection::send`]: crate::Connection::send
    fn can_resume_writes(&self) -> bool {
        false
    }
}

/// Take the message that `bytes` start with, `len` bytes long, which is whole in them, out of them,
/// with as many of `fds` as its header counts. The result is `None` if the message is one to
/// ignore.
///
/// The message is checked where it lies, so that an error leaves both `bytes` and `fds` as they
/// are, and its header is parsed once.
pub(crate) fn take_message(
    seq: u64,
    len: usize,
    bytes: &mut Vec<u8>,
    #[cfg(unix)] fds: &mut Vec<OwnedFd>,
) -> crate::Result<Option<Message>> {
    let received = Received::check(
        &bytes[..len],
        #[cfg(unix)]
        fds.len(),
    )?;
    // Nothing is allocated when nothing follows the message.
    let rest = bytes.split_off(len);
    let bytes = mem::replace(bytes, rest);
    // The message takes as many of the descriptors that wait as its header counts, whichever of
    // its bytes they came with, as the reference implementation of D-Bus does.
    #[cfg(unix)]
    let fds = fds.drain(..received.fds()).collect();
    // SAFETY: `bytes` are the `len` that were checked, split off what followed them.
    let msg = unsafe {
        received.into_message(
            bytes,
            #[cfg(unix)]
            fds,
            seq,
        )
    };

    Ok(msg)
}

/// Drop the message that `bytes` start with, along with as many of `fds` as its header counts, if
/// the connection ignores the message. The result is what the message said.
///
/// Every connection ignores a valid message of an unknown type, as the D-Bus specification
/// requires. There's no [`Message`] for it, so a read half of the program's own can fail on it. A
/// connection to a bus (`is_bus`) also ignores an invalid message.
///
/// The result is `None` if `bytes` don't start with a whole message that the connection ignores.
/// It's also `None` if [`Invalid::parse`] fails on the message, or if the message lacks file
/// descriptors. `bytes` and `fds` then stay as they are.
pub(super) fn drop_ignored_message(
    bytes: &mut Vec<u8>,
    #[cfg(unix)] fds: &mut Vec<OwnedFd>,
    is_bus: bool,
) -> Option<Invalid> {
    let len = Received::message_len(bytes).ok()?;
    let message = bytes.get(..len)?;
    let checked = Received::check(
        message,
        #[cfg(unix)]
        fds.len(),
    );
    let is_ignored = match checked {
        // If the type is known, the read half failed on something else.
        Ok(received) => !received.has_known_type(),
        Err(_) => is_bus,
    };
    if !is_ignored {
        return None;
    }
    let invalid = Invalid::parse(message).ok()?;
    #[cfg(unix)]
    {
        if invalid.num_fds > fds.len() {
            return None;
        }
        fds.drain(..invalid.num_fds);
    }
    // Nothing is allocated when nothing follows the message. The allocation of the message is
    // freed.
    *bytes = bytes.split_off(len);

    Some(invalid)
}

/// The most that a read of the default [`ReadHalf::receive_message`] has room for.
///
/// The room is zero-filled before each read, and what the read leaves of it is given up after,
/// so a read costs zero-filling up to this much, however little it brings in. A message longer
/// than this is read in pieces of no more than this.
const READ_MAX: usize = 64 * 1024;

/// How much room to add to the allocation of a message once the `have` bytes of the message that
/// came in have filled it. The whole message is `len` bytes long.
///
/// The peer may never send as much as the header of the message says. So the allocation doubles
/// each time that it's full, from [`ROOM_MIN`] on, up to the length of the message. It then stays
/// in proportion to what came in.
pub(crate) fn room_for_more(have: usize, len: usize) -> usize {
    (len - have).min(have.max(ROOM_MIN))
}

/// The least room that [`room_for_more`] adds, unless less of the message is left.
///
/// This is more than a Unix socket holds by default on Linux, so one read can take all of that in.
/// Most messages longer than the buffer of a reader get their exact length at once.
const ROOM_MIN: usize = 256 * 1024;

/// Room at the end of a buffer for a read to fill, which the buffer gives up again when this is
/// dropped, but for what the read is said to have filled.
///
/// A read that fails, or whose future is dropped while it waits, then leaves the buffer as it
/// found it.
struct Room<'b> {
    bytes: &'b mut Vec<u8>,
    /// How long `bytes` stays when this is dropped.
    keep: usize,
}

impl<'b> Room<'b> {
    /// Room in `bytes` after what they hold, up to a length of `len`.
    fn new(bytes: &'b mut Vec<u8>, len: usize) -> Self {
        let keep = bytes.len();
        bytes.resize(len, 0);

        Self { bytes, keep }
    }

    /// The part of the room that the read is yet to fill.
    fn unfilled(&mut self) -> &mut [u8] {
        &mut self.bytes[self.keep..]
    }

    /// Keeps the next `len` bytes of the room, which a read filled.
    fn filled(&mut self, len: usize) {
        self.keep += len;
    }
}

impl Drop for Room<'_> {
    fn drop(&mut self) {
        self.bytes.truncate(self.keep);
    }
}

#[async_trait::async_trait]
impl ReadHalf for Box<dyn ReadHalf> {
    fn can_pass_unix_fd(&self) -> bool {
        (**self).can_pass_unix_fd()
    }

    async fn receive_message(
        &mut self,
        seq: u64,
        already_received_bytes: &mut Vec<u8>,
        #[cfg(unix)] already_received_fds: &mut Vec<OwnedFd>,
    ) -> crate::Result<Message> {
        (**self)
            .receive_message(
                seq,
                already_received_bytes,
                #[cfg(unix)]
                already_received_fds,
            )
            .await
    }

    async fn recvmsg(&mut self, buf: &mut [u8]) -> RecvmsgResult {
        (**self).recvmsg(buf).await
    }

    async fn peer_credentials(&mut self) -> io::Result<ConnectionCredentials> {
        (**self).peer_credentials().await
    }

    fn auth_mechanism(&self) -> AuthMechanism {
        (**self).auth_mechanism()
    }

    #[cfg(all(target_os = "linux", feature = "handover"))]
    fn can_take_unread(&self) -> bool {
        (**self).can_take_unread()
    }

    fn take_unread(&mut self, bytes: &mut Vec<u8>, #[cfg(unix)] fds: &mut Vec<OwnedFd>) {
        (**self).take_unread(
            bytes,
            #[cfg(unix)]
            fds,
        )
    }
}

#[async_trait::async_trait]
impl WriteHalf for Box<dyn WriteHalf> {
    async fn send_message(&mut self, msg: &Message) -> crate::Result<()> {
        (**self).send_message(msg).await
    }

    async fn send_messages(&mut self, msgs: &[Message]) -> crate::Result<()> {
        (**self).send_messages(msgs).await
    }

    async fn sendmsg(
        &mut self,
        buffer: &[u8],
        #[cfg(unix)] fds: &[BorrowedFd<'_>],
    ) -> io::Result<usize> {
        (**self)
            .sendmsg(
                buffer,
                #[cfg(unix)]
                fds,
            )
            .await
    }

    async fn flush(&mut self) -> io::Result<()> {
        (**self).flush().await
    }

    #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
    async fn send_zero_byte(&mut self) -> io::Result<Option<usize>> {
        (**self).send_zero_byte().await
    }

    async fn close(&mut self) -> io::Result<()> {
        (**self).close().await
    }

    fn can_pass_unix_fd(&self) -> bool {
        (**self).can_pass_unix_fd()
    }

    async fn peer_credentials(&mut self) -> io::Result<ConnectionCredentials> {
        (**self).peer_credentials().await
    }

    fn can_resume_writes(&self) -> bool {
        (**self).can_resume_writes()
    }
}

/// The inode of the file that `fd` is open on.
#[cfg(all(test, unix))]
pub(super) fn inode(fd: &impl AsFd) -> u64 {
    use std::os::unix::fs::MetadataExt;

    std::fs::File::from(fd.as_fd().try_clone_to_owned().unwrap())
        .metadata()
        .unwrap()
        .ino()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use futures_lite::future::{block_on, poll_once};
    use ntest::timeout;
    use test_log::test;

    use super::*;
    use crate::message::Type;
    #[cfg(unix)]
    use crate::{Error, Fd};

    /// Messages that come in a few bytes at a time come out whole and in order, however often the
    /// call that receives one is dropped while it waits for more of it, and another made in its
    /// place. What is read of a message that is yet to come in whole stays in the bytes that the
    /// calls are given.
    #[test]
    #[timeout(15000)]
    fn messages_come_out_whole_from_calls_dropped_while_they_wait() {
        let msgs = [
            Message::method_call("/", "Ping")
                .interface("org.freedesktop.DBus.Peer")
                .build(&())
                .unwrap(),
            Message::signal("/", "org.zbus.Test", "Signal")
                .build(&"a string")
                .unwrap(),
            Message::method_call("/", "Test")
                .build(&vec![7u8; 100])
                .unwrap(),
            Message::method_call("/", "Test")
                .build(&(1u32, "more"))
                .unwrap(),
        ];
        let next = Message::method_call("/", "Test")
            .build(&vec![8u8; 100])
            .unwrap();
        let partial = &next.data()[..20];
        let written = [
            msgs.iter().flat_map(|msg| msg.data().to_vec()).collect(),
            partial.to_vec(),
        ]
        .concat();
        // The handshake leaves what it read past its own end for the first call, here all of the
        // first message and the start of the second.
        let mut bytes = written[..msgs[0].data().len() + 5].to_vec();
        // The rest comes in reads of 1, 2 and 3 bytes in turn.
        let mut reads = pieces(&written[bytes.len()..], &[1, 2, 3]);

        let mut half = Scripted::default();
        #[cfg(unix)]
        let mut fds = vec![];
        let mut received = vec![];
        while received.len() < msgs.len() {
            let polled = half.receive(
                &mut bytes,
                #[cfg(unix)]
                &mut fds,
            );
            match polled {
                Some(msg) => received.push(msg.unwrap()),
                // The call was dropped, and the peer sends a little more.
                None => half.push(reads.pop_front().expect("a call waits with all of it read")),
            }
        }
        // The rest is the start of a message, which a call takes in, and then waits for more of.
        half.reads.extend(reads.into_iter().map(Read::from));
        let polled = half.receive(
            &mut bytes,
            #[cfg(unix)]
            &mut fds,
        );

        assert!(polled.is_none(), "a message came out of part of one");
        assert!(half.reads.is_empty(), "a call left reads alone");
        for (received, sent) in received.iter().zip(&msgs) {
            assert_eq!(&received.data()[..], &sent.data()[..]);
        }
        assert_eq!(bytes, partial);
    }

    /// A message several times longer than `READ_MAX` comes out whole, with the call that
    /// receives it dropped each time it waits for more of it, however its reads fall across the
    /// room of each. No read is given room for more than `READ_MAX` bytes.
    #[test]
    #[timeout(15000)]
    fn a_long_message_comes_out_whole_in_reads_of_no_more_than_read_max() {
        let msg = Message::method_call("/", "Test")
            .build(&vec![7u8; 3 * READ_MAX + READ_MAX / 2])
            .unwrap();
        // The message comes in reads of just under, just over and over twice `READ_MAX` in turn.
        let mut reads = pieces(
            &msg.data()[..],
            &[READ_MAX - 1, READ_MAX + 1, 2 * READ_MAX + 3],
        );

        let mut half = Scripted::default();
        let mut bytes = vec![];
        #[cfg(unix)]
        let mut fds = vec![];
        let received = loop {
            let polled = half.receive(
                &mut bytes,
                #[cfg(unix)]
                &mut fds,
            );
            match polled {
                Some(received) => break received.unwrap(),
                // The call was dropped, and the peer sends more.
                None => half.push(reads.pop_front().expect("a call waits with all of it read")),
            }
        };

        assert_eq!(&received.data()[..], &msg.data()[..]);
        assert!(bytes.is_empty(), "bytes were left over");
        assert_eq!(half.largest_room, READ_MAX);
    }

    /// The allocation of a message grows as the message comes in, up to the length of the message.
    #[test]
    #[timeout(15000)]
    fn a_message_takes_memory_as_it_comes_in() {
        let msg = Message::method_call("/", "Test")
            .build(&vec![7u8; 1024 * 1024])
            .unwrap();
        let len = msg.data().len();
        let mut half = Scripted::default();
        let mut bytes = vec![];
        #[cfg(unix)]
        let mut fds = vec![];

        let mut have = 0;
        for piece in pieces(&msg.data()[..], &[READ_MAX]) {
            have += piece.len();
            half.push(piece);
            let received = half.receive(
                &mut bytes,
                #[cfg(unix)]
                &mut fds,
            );

            assert_eq!(received.is_some(), have == len);
            let room = bytes.capacity();
            assert!(
                room <= len.min(have + have.max(ROOM_MIN)),
                "{room} bytes for the {have} bytes of the message in",
            );
        }
    }

    /// Each message takes as many of the file descriptors that came in as its header counts, in
    /// the order that they came in: those that came with any of its bytes, after those that came
    /// before it and that no message took.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn messages_take_as_many_fds_as_their_headers_count() {
        // The pipes are told apart by their inodes.
        let pipes = [(); 4].map(|()| pipe());
        let inodes = pipes.each_ref().map(inode);
        let fd = |i: usize| Fd::from(pipes[i].as_fd());
        // Message 0 counts one descriptor, message 1 two, message 2 none and message 3 one.
        let msgs = [
            Message::method_call("/", "Test")
                .build(&(0u32, fd(0)))
                .unwrap(),
            Message::method_call("/", "Test")
                .build(&(1u32, fd(1), fd(2)))
                .unwrap(),
            Message::method_call("/", "Test").build(&2u32).unwrap(),
            Message::method_call("/", "Test")
                .build(&(3u32, fd(3)))
                .unwrap(),
        ];
        // The first byte of message 0 comes with the descriptors of messages 0 and 1, and the body
        // of message 3 with its own.
        let (start, body) = msgs[3].data().split_at(20);
        let mut half = Scripted::default();
        half.push_with_fds(msgs[0].data()[..1].to_vec(), clones(&pipes[..3]));
        half.push(
            [
                &msgs[0].data()[1..],
                &msgs[1].data()[..],
                &msgs[2].data()[..],
                start,
            ]
            .concat(),
        );
        half.push_with_fds(body.to_vec(), clones(&pipes[3..]));

        let (mut bytes, mut fds) = (vec![], vec![]);
        let mut received_with = vec![];
        for sent in &msgs {
            let received = half
                .receive(&mut bytes, &mut fds)
                .expect("a call waits with the message read")
                .unwrap();
            assert_eq!(&received.data()[..], &sent.data()[..]);
            let fds = received.data().fds().iter().map(inode);
            received_with.push(
                fds.map(|inode| inodes.iter().position(|i| *i == inode).unwrap())
                    .collect::<Vec<_>>(),
            );
        }

        assert_eq!(
            received_with,
            [&[0][..], &[1, 2], &[], &[3]],
            "the descriptors went with other messages than their own",
        );
        assert!(fds.is_empty(), "descriptors were left over");
    }

    /// A message of an unknown type is ignored, along with the file descriptors that its header
    /// counts. The next message is received with its own file descriptors.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn a_message_of_an_unknown_type_is_ignored() {
        let pipes = [pipe(), pipe()];
        let [unknown, msg] = pipes.each_ref().map(|pipe| {
            Message::method_call("/", "Test")
                .build(&Fd::from(pipe.as_fd()))
                .unwrap()
        });
        let mut unknown = unknown.data().to_vec();
        unknown[1] = 5;
        let mut half = Scripted::default();
        half.push_with_fds([&unknown, &msg.data()[..]].concat(), clones(&pipes));
        let (mut bytes, mut fds) = (vec![], vec![]);

        let received = half
            .receive(&mut bytes, &mut fds)
            .expect("a call waits with the message read")
            .unwrap();

        assert_eq!(&received.data()[..], &msg.data()[..]);
        let inodes: Vec<_> = received.data().fds().iter().map(inode).collect();
        assert_eq!(
            inodes,
            [inode(&pipes[1])],
            "the message took another descriptor"
        );
        assert!(bytes.is_empty() && fds.is_empty());
    }

    /// A message whose header counts more file descriptors than came in is an error, rather than
    /// a panic, whichever of them the handshake read, and so is an invalid one. Either stays where
    /// it is, with the descriptors.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn a_message_with_fewer_fds_than_its_header_counts_is_an_error() {
        let pipes = [pipe(), pipe()];
        let msg = Message::method_call("/", "Test")
            .build(&(Fd::from(pipes[0].as_fd()), Fd::from(pipes[1].as_fd())))
            .unwrap();
        // A protocol version that doesn't exist makes the message invalid.
        let mut invalid = msg.data().to_vec();
        invalid[3] = 2;

        for sent in [msg.data().to_vec(), invalid] {
            let mut half = Scripted::default();
            half.push(sent.clone());
            let mut bytes = vec![];
            // The handshake read one of the descriptors, and the other never comes.
            let mut fds = clones(&pipes[..1]);

            let received = half
                .receive(&mut bytes, &mut fds)
                .expect("a call waits with the message read");

            match received {
                Err(Error::MissingParameter(_)) if sent == msg.data().bytes() => (),
                Err(Error::InvalidField) if sent != msg.data().bytes() => (),
                received => panic!("{received:?}"),
            }
            assert_eq!(bytes, sent);
            assert_eq!(fds.len(), 1, "the descriptor was taken");
        }
    }

    /// An invalid message is only dropped if all of it came in and it tells what goes with it. What
    /// follows the message stays.
    #[test]
    fn only_a_whole_invalid_message_is_dropped() {
        let msg = Message::method_call("/", "Test").build(&()).unwrap();
        let valid = msg.data().to_vec();
        // The serial number of a message can't be 0.
        let mut invalid = valid.clone();
        invalid[8..12].fill(0);
        let with = |at: usize, byte| {
            let mut bytes = invalid.clone();
            bytes[at] = byte;

            bytes
        };

        for bytes in [
            vec![],
            valid.clone(),
            // Parts of an invalid message.
            invalid[..10].to_vec(),
            invalid[..invalid.len() - 1].to_vec(),
            // One has no known byte order, so there's no telling its length. The other one is of
            // another version of the protocol.
            with(0, b'x'),
            with(3, 2),
        ] {
            let mut left = bytes.clone();
            let dropped = drop_ignored_message(
                &mut left,
                #[cfg(unix)]
                &mut vec![],
                true,
            );
            assert!(dropped.is_none(), "{bytes:?}");
            assert_eq!(left, bytes);
        }

        let mut left = [&invalid[..], &valid].concat();
        let dropped = drop_ignored_message(
            &mut left,
            #[cfg(unix)]
            &mut vec![],
            true,
        );
        assert!(dropped.is_some());
        assert_eq!(left, valid);
    }

    /// A valid message of an unknown type is dropped, as a read half of the program's own can fail
    /// on it. An invalid one is only dropped if it's from a bus. What follows the message stays.
    #[test]
    fn a_message_of_an_unknown_type_is_dropped() {
        let msg = Message::method_call("/", "Test").build(&()).unwrap();
        let next = msg.data().to_vec();
        let mut unknown = next.clone();
        unknown[1] = 5;
        // The serial number of a message can't be 0.
        let mut invalid = unknown.clone();
        invalid[8..12].fill(0);

        for (sent, is_bus, is_ignored) in [
            (&unknown, true, true),
            (&unknown, false, true),
            (&invalid, true, true),
            (&invalid, false, false),
        ] {
            let bytes = [&sent[..], &next].concat();
            let mut left = bytes.clone();

            let dropped = drop_ignored_message(
                &mut left,
                #[cfg(unix)]
                &mut vec![],
                is_bus,
            );

            assert_eq!(dropped.is_some(), is_ignored, "{is_bus}: {sent:?}");
            assert_eq!(left, if is_ignored { &next } else { &bytes }[..]);
        }
    }

    /// An invalid message is dropped with as many file descriptors as its header counts. It stays
    /// if fewer came in. The next message is received with its own file descriptors.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn an_invalid_message_is_dropped_with_its_descriptors() {
        let pipes = [(); 3].map(|()| pipe());
        let fd = |i: usize| Fd::from(pipes[i].as_fd());
        let msg = Message::method_call("/", "Test")
            .build(&(fd(0), fd(1)))
            .unwrap();
        // The serial number of a message can't be 0.
        let mut invalid = msg.data().to_vec();
        invalid[8..12].fill(0);
        let next = Message::method_call("/", "Test").build(&fd(2)).unwrap();
        let mut half = Scripted::default();
        half.push_with_fds([&invalid, &next.data()[..]].concat(), clones(&pipes));
        let (mut bytes, mut fds) = (vec![], vec![]);
        let received = half
            .receive(&mut bytes, &mut fds)
            .expect("a call waits with the message read");
        assert_eq!(received.unwrap_err(), Error::InvalidSerial);

        let mut too_few = clones(&pipes[..1]);
        assert!(drop_ignored_message(&mut bytes, &mut too_few, true).is_none());
        assert_eq!(bytes, invalid);
        assert_eq!(too_few.len(), 1, "the descriptor was taken");
        assert!(drop_ignored_message(&mut bytes, &mut fds, true).is_some());
        let received = half
            .receive(&mut bytes, &mut fds)
            .expect("a call waits with the message read")
            .unwrap();

        assert_eq!(&received.data()[..], &next.data()[..]);
        let inodes: Vec<_> = received.data().fds().iter().map(inode).collect();
        assert_eq!(
            inodes,
            [inode(&pipes[2])],
            "the message took another descriptor"
        );
        assert!(bytes.is_empty() && fds.is_empty());
    }

    /// An invalid message tells which call it replies to, if it's a reply.
    #[test]
    fn an_invalid_reply_tells_which_call_it_replies_to() {
        let call = Message::method_call("/", "Test").build(&()).unwrap();
        let reply = Message::method_return(&call.header()).build(&()).unwrap();
        let serial = call.primary_header().serial_num();

        for (msg_type, reply_serial) in [
            (Type::MethodReturn, Some(serial)),
            (Type::Error, Some(serial)),
            // A signal doesn't reply to anything, whatever its fields say.
            (Type::Signal, None),
        ] {
            let mut bytes = reply.data().to_vec();
            bytes[1] = msg_type as u8;
            // The serial number of a message can't be 0.
            bytes[8..12].fill(0);

            let dropped = drop_ignored_message(
                &mut bytes,
                #[cfg(unix)]
                &mut vec![],
                true,
            );
            assert_eq!(dropped.unwrap().reply_serial, reply_serial, "{msg_type:?}");
        }
    }

    /// File descriptors that no header counts wait for the messages after them to take them, but
    /// no more than `FDS_MAX` of them.
    #[cfg(unix)]
    #[test]
    #[timeout(15000)]
    fn more_than_fds_max_waiting_fds_are_an_error() {
        allow_open_fds(2 * FDS_MAX as libc::rlim_t);
        let pipe = pipe();
        let msg = Message::method_call("/", "Test").build(&()).unwrap();
        let mut half = Scripted::default();
        let extra = (0..FDS_MAX).map(|_| pipe.try_clone().unwrap()).collect();
        half.push_with_fds(msg.data().to_vec(), extra);
        half.push_with_fds(msg.data().to_vec(), clones(&[pipe]));
        let (mut bytes, mut fds) = (vec![], vec![]);

        let first = half
            .receive(&mut bytes, &mut fds)
            .expect("a call waits with the message read");
        let second = half
            .receive(&mut bytes, &mut fds)
            .expect("a call waits with the message read");

        assert_eq!(&first.unwrap().data()[..], &msg.data()[..]);
        assert!(
            matches!(&second, Err(Error::InputOutput(e)) if e.kind() == io::ErrorKind::InvalidData),
            "{second:?}",
        );
    }

    /// A read half that hands out the reads of a script, and waits for ever once it is out, as a
    /// socket whose peer sends nothing more.
    ///
    /// A read that has less room than the next one of the script takes in what it has room for,
    /// and leaves the rest for the next, which no descriptors come with: the kernel hands them over
    /// with the first read that takes in any of the bytes that they came with.
    #[derive(Debug, Default)]
    struct Scripted {
        reads: VecDeque<Read>,
        /// The most room that a read was given.
        largest_room: usize,
    }

    impl Scripted {
        /// What a call to the default `receive_message` comes to before it waits, if anything. A
        /// call that waits is dropped.
        fn receive(
            &mut self,
            bytes: &mut Vec<u8>,
            #[cfg(unix)] fds: &mut Vec<OwnedFd>,
        ) -> Option<crate::Result<Message>> {
            let call = self.receive_message(
                0,
                bytes,
                #[cfg(unix)]
                fds,
            );

            block_on(poll_once(call))
        }

        /// Adds a read of `bytes` to the end of the script, which no descriptors come with.
        fn push(&mut self, bytes: Vec<u8>) {
            self.reads.push_back(Read::from(bytes));
        }

        /// Adds a read of `bytes` to the end of the script, which `fds` come with.
        #[cfg(unix)]
        fn push_with_fds(&mut self, bytes: Vec<u8>, fds: Vec<OwnedFd>) {
            self.reads.push_back(Read { bytes, fds });
        }
    }

    #[async_trait::async_trait]
    impl ReadHalf for Scripted {
        async fn recvmsg(&mut self, buffer: &mut [u8]) -> RecvmsgResult {
            self.largest_room = self.largest_room.max(buffer.len());
            let Some(mut read) = self.reads.pop_front() else {
                return std::future::pending().await;
            };
            let len = read.bytes.len().min(buffer.len());
            buffer[..len].copy_from_slice(&read.bytes[..len]);
            if len < read.bytes.len() {
                self.reads.push_front(Read::from(read.bytes.split_off(len)));
            }

            #[cfg(unix)]
            let received = (len, read.fds);
            #[cfg(not(unix))]
            let received = len;

            Ok(received)
        }
    }

    /// A read of a script: the bytes that it takes in, and the file descriptors that come with
    /// them.
    #[derive(Debug)]
    struct Read {
        bytes: Vec<u8>,
        #[cfg(unix)]
        fds: Vec<OwnedFd>,
    }

    impl From<Vec<u8>> for Read {
        /// A read of `bytes`, which no descriptors come with.
        fn from(bytes: Vec<u8>) -> Self {
            Self {
                bytes,
                #[cfg(unix)]
                fds: vec![],
            }
        }
    }

    /// `bytes` cut into the reads that they come in: one of each of `sizes` in turn, over and over,
    /// but for the last, which takes what is left.
    fn pieces(mut bytes: &[u8], sizes: &[usize]) -> VecDeque<Vec<u8>> {
        let mut sizes = sizes.iter().cycle();
        let mut pieces = VecDeque::new();
        while !bytes.is_empty() {
            let (piece, rest) = bytes.split_at((*sizes.next().unwrap()).min(bytes.len()));
            pieces.push_back(piece.to_vec());
            bytes = rest;
        }

        pieces
    }

    /// The read end of a new pipe, whose write end is closed.
    #[cfg(unix)]
    fn pipe() -> OwnedFd {
        std::io::pipe().unwrap().0.into()
    }

    /// New descriptors of the files that `fds` are open on.
    #[cfg(unix)]
    fn clones(fds: &[OwnedFd]) -> Vec<OwnedFd> {
        fds.iter().map(|fd| fd.try_clone().unwrap()).collect()
    }

    /// Raises the limit on the descriptors that the process may have open to `count`, if it is
    /// lower: the limit of 1024 that many systems set leaves no room for a test that has that many
    /// open, besides those of the others.
    #[cfg(unix)]
    fn allow_open_fds(count: libc::rlim_t) {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is the `rlimit` that the call writes.
        let ret = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
        assert!(ret == 0, "{}", std::io::Error::last_os_error());
        // `RLIM_INFINITY`, the limit of a process that has none, is above any count.
        if limit.rlim_cur < count {
            limit.rlim_cur = count;
            // SAFETY: `limit` is the `rlimit` that the call reads.
            let ret = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
            assert!(
                ret == 0,
                "too low a hard limit on open descriptors: {}",
                std::io::Error::last_os_error(),
            );
        }
    }
}
