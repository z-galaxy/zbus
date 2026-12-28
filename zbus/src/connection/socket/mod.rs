#[cfg(feature = "p2p")]
pub mod channel;
#[cfg(feature = "p2p")]
pub use channel::Channel;

mod split;
pub use split::{BoxedSplit, Split};

#[cfg(unix)]
pub(crate) mod command;
#[cfg(unix)]
pub(crate) use command::Command;
mod tcp;
mod unix;
mod vsock;

#[cfg(feature = "async-io")]
use async_io::Async;
#[cfg(feature = "async-io")]
use std::sync::Arc;
use std::{io, mem};
use tracing::trace;

use crate::{
    Message,
    conn::AuthMechanism,
    fdo::ConnectionCredentials,
    message::{
        self, PrimaryHeader, QuickFields,
        header::{MIN_MESSAGE_SIZE, message_len},
    },
};
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use zvariant::{
    Endian,
    serialized::{self, Context},
};

#[cfg(unix)]
type RecvmsgResult = io::Result<(usize, Vec<OwnedFd>)>;

#[cfg(not(unix))]
type RecvmsgResult = io::Result<usize>;

/// Trait representing some transport layer over which the DBus protocol can be used.
///
/// In order to allow simultaneous reading and writing, this trait requires you to split the socket
/// into a read half and a write half. The reader and writer halves can be any types that implement
/// [`ReadHalf`] and [`WriteHalf`] respectively.
///
/// The crate provides implementations for `async_io` and `tokio`'s `UnixStream` wrappers if you
/// enable the corresponding crate features (`async_io` is enabled by default).
///
/// You can implement it manually to integrate with other runtimes or other dbus transports.  Feel
/// free to submit pull requests to add support for more runtimes to zbus itself so rust's orphan
/// rules don't force the use of a wrapper struct (and to avoid duplicating the work across many
/// projects).
pub trait Socket {
    type ReadHalf: ReadHalf;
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
    /// ([`Connection::is_closed`]). For that, this method has to put the whole message at the start
    /// of `already_received_bytes`, and drop its file descriptors. The connection takes the message
    /// out. What is left goes to the next call of this method, which has to use it before anything
    /// that it reads from the socket. Otherwise, the messages after the ignored one are lost. The
    /// default implementation does all of this.
    ///
    /// [`Connection::is_closed`]: crate::Connection::is_closed
    async fn receive_message(
        &mut self,
        seq: u64,
        already_received_bytes: &mut Vec<u8>,
        #[cfg(unix)] already_received_fds: &mut Vec<OwnedFd>,
    ) -> crate::Result<Message> {
        loop {
            #[cfg(unix)]
            let mut fds = vec![];
            let mut bytes = vec![];
            // The rest of these only goes back if the connection can go on after this message.
            let mut received = mem::take(already_received_bytes);
            read_up_to(
                self,
                MIN_MESSAGE_SIZE,
                &mut bytes,
                &mut received,
                #[cfg(unix)]
                &mut fds,
                #[cfg(unix)]
                already_received_fds,
            )
            .await?;

            // The D-Bus specification requires messages of unknown types to be ignored if they are
            // well-formed. So we take such a message for a signal. That checks the rest of the
            // message like that of any other. Nothing here checks that it has the fields of a
            // signal.
            let unknown_type = bytes[1] > message::Type::Signal as u8;
            if unknown_type {
                bytes[1] = message::Type::Signal as u8;
            }

            let (primary_header, fields_len) = PrimaryHeader::read(&bytes)?;
            // The D-Bus specification requires a message of another version of the protocol to end
            // the connection.
            if primary_header.protocol_version() != 1 {
                return Err(crate::Error::InvalidField);
            }

            // By this point we have a full primary header, so we know the exact length of the
            // complete message.
            let len = message_len(primary_header.body_len(), fields_len)?;
            read_up_to(
                self,
                len,
                &mut bytes,
                &mut received,
                #[cfg(unix)]
                &mut fds,
                #[cfg(unix)]
                already_received_fds,
            )
            .await?;

            // If we reach here, the message is complete.
            let endian = Endian::from(primary_header.endian_sig());

            #[cfg(unix)]
            if !already_received_fds.is_empty() {
                let msg = serialized::Data::new(&bytes, Context::new_dbus(endian, 0));
                let fields = QuickFields::read_numbers(&msg, fields_len)?;
                let num_fds = fields.unix_fds().unwrap_or(0) as usize;
                if num_fds > already_received_fds.len() {
                    return Err(crate::Error::MissingParameter("Missing file descriptors"));
                }
                // The rest of them belong to the messages after this one.
                fds.extend(already_received_fds.drain(..num_fds));
            }

            let ctxt = Context::new_dbus(endian, 0);
            #[cfg(unix)]
            let bytes = serialized::Data::new_fds(bytes, ctxt, fds);
            #[cfg(not(unix))]
            let bytes = serialized::Data::new(bytes, ctxt);
            let msg = Message::from_raw_parts(bytes.clone(), seq);
            if msg.is_err() {
                // The message goes back too. A connection to a bus can then ignore it.
                received.splice(..0, bytes.iter().copied());
            }
            *already_received_bytes = received;
            if !unknown_type || msg.is_err() {
                return msg;
            }
            trace!("Ignored a message of an unknown type");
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
    /// The default implementation uses `sendmsg` to send the message. Implementers should override
    /// either this or `sendmsg`.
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
        trace!("Sent message with serial: {}", serial);

        Ok(())
    }

    /// Attempt to send a message on the socket
    ///
    /// On success, return the number of bytes written. There may be a partial write, in
    /// which case the caller is responsible for sending the remaining data by calling this
    /// method again until everything is written or it returns an error of kind `WouldBlock`.
    ///
    /// If at least one byte has been written, then all the provided file descriptors will
    /// have been sent as well, and should not be provided again in subsequent calls.
    ///
    /// If the underlying transport does not support transmitting file descriptors, this
    /// will return `Err(ErrorKind::InvalidInput)`.
    ///
    /// The default implementation simply panics. Implementers must override either `send_message`
    /// or this method.
    async fn sendmsg(
        &mut self,
        _buffer: &[u8],
        #[cfg(unix)] _fds: &[BorrowedFd<'_>],
    ) -> io::Result<usize> {
        unimplemented!("`WriteHalf` implementers must either override `send_message` or `sendmsg`");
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
}

/// Read the rest of the first `len` bytes of a message, after those in `bytes`.
///
/// What the handshake already received comes first. The rest comes from `socket`. The file
/// descriptors that come along with it go in `fds`. Those that the handshake received stay in
/// `already_received_fds`.
async fn read_up_to<S>(
    socket: &mut S,
    len: usize,
    bytes: &mut Vec<u8>,
    already_received_bytes: &mut Vec<u8>,
    #[cfg(unix)] fds: &mut Vec<OwnedFd>,
    #[cfg(unix)] already_received_fds: &[OwnedFd],
) -> crate::Result<()>
where
    S: ReadHalf + ?Sized,
{
    let num_received = already_received_bytes.len().min(len - bytes.len());
    bytes.extend(already_received_bytes.drain(..num_received));

    let mut pos = bytes.len();
    while pos < len {
        if pos == bytes.len() {
            // The peer may never send as much as the header of the message says. So we double the
            // room each time that it's full, up to the length of the message.
            let room = (len - pos).min(pos.max(ROOM_MIN));
            bytes.reserve_exact(room);
            bytes.resize(pos + room, 0);
        }
        let received = socket.recvmsg(&mut bytes[pos..]).await?;
        #[cfg(unix)]
        let (read, received_fds) = received;
        #[cfg(unix)]
        if !received_fds.is_empty() {
            // The D-Bus specification has the peer send all the FDs of a message at the same time.
            // Those that the handshake received are of this message, as it didn't receive any of
            // the messages after this one.
            if !fds.is_empty() || !already_received_fds.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "received the file descriptors of a message in parts",
                )
                .into());
            }
            *fds = received_fds;
        }
        #[cfg(not(unix))]
        let read = received;
        if read == 0 {
            return Err(
                io::Error::new(io::ErrorKind::UnexpectedEof, "failed to receive message").into(),
            );
        }
        pos += read;
    }

    Ok(())
}

/// Take the message that [`ReadHalf::receive_message`] failed on out of `bytes`, if the connection
/// ignores it. The default implementation puts it back there.
///
/// Every connection ignores a valid message of an unknown type, as the D-Bus specification
/// requires. There's no [`Message`] for it, so a read half of the program's own can fail on it. A
/// connection to a bus (`is_bus`) also ignores an invalid message.
///
/// The result is what the message says of itself, but only the fields that are numbers. It's `None`
/// if `bytes` don't start with a whole message that the connection ignores. It's also `None` for a
/// message of another version of the protocol. The D-Bus specification requires a connection to end
/// on such a message.
pub(super) fn take_ignored_message(
    bytes: &mut Vec<u8>,
    is_bus: bool,
) -> Option<(PrimaryHeader, QuickFields)> {
    // `PrimaryHeader::read` fails on an unknown type. So a message of one is taken for a signal, as
    // in `ReadHalf::receive_message`.
    let mut start = *bytes.first_chunk::<MIN_MESSAGE_SIZE>()?;
    let unknown_type = start[1] > message::Type::Signal as u8;
    if unknown_type {
        start[1] = message::Type::Signal as u8;
    }
    let (primary_header, fields_len) = PrimaryHeader::read(&start).ok()?;
    let len = message_len(primary_header.body_len(), fields_len).ok()?;
    if len > bytes.len() || primary_header.protocol_version() != 1 {
        return None;
    }
    let ctxt = Context::new_dbus(Endian::from(primary_header.endian_sig()), 0);
    let msg = serialized::Data::new(&bytes[..len], ctxt);
    let is_ignored = match QuickFields::read(&msg, fields_len) {
        // If the type is known, the read half failed on something else.
        Ok(_) => unknown_type,
        Err(_) => is_bus,
    };
    if !is_ignored {
        return None;
    }
    let fields = QuickFields::read_numbers(&msg, fields_len).ok()?;
    // The allocation of the message is freed.
    *bytes = bytes.split_off(len);

    Some((primary_header, fields))
}

/// The least room to make for the rest of a message, unless less of it is left.
///
/// This is more than a Unix socket holds by default on Linux, so one read can take all of that in.
const ROOM_MIN: usize = 256 * 1024;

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
}

#[async_trait::async_trait]
impl WriteHalf for Box<dyn WriteHalf> {
    async fn send_message(&mut self, msg: &Message) -> crate::Result<()> {
        (**self).send_message(msg).await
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
}

#[cfg(feature = "async-io")]
impl<T> Socket for Async<T>
where
    T: std::fmt::Debug + Send + Sync,
    Arc<Async<T>>: ReadHalf + WriteHalf,
{
    type ReadHalf = Arc<Async<T>>;
    type WriteHalf = Arc<Async<T>>;

    fn split(self) -> Split<Self::ReadHalf, Self::WriteHalf> {
        let arc = Arc::new(self);

        Split {
            read: arc.clone(),
            write: arc,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::fd::AsRawFd;
    use test_log::test;
    use zvariant::Fd;

    use super::*;
    use crate::block_on;

    #[test]
    fn unknown_types() {
        let msg = msg_with_fd();
        // The same message with another type, and with another code of the first header field.
        let with = |msg_type, code| {
            let mut bytes = msg.data().to_vec();
            bytes[1] = msg_type;
            bytes[MIN_MESSAGE_SIZE] = code;

            bytes
        };
        let code = msg.data()[MIN_MESSAGE_SIZE];

        // Messages of unknown types are ignored, along with their FDs, up to the next message.
        let mut bytes = [with(5, code), with(255, code), msg.data().to_vec()].concat();
        let mut fds: Vec<_> = (0..3).flat_map(|_| fds_of(&msg)).collect();
        let fd = fds[2].as_raw_fd();
        let received = receive(&mut bytes, &mut fds).unwrap();
        assert_eq!(received.data()[..], msg.data()[..]);
        assert_eq!(received.data().fds().len(), 1);
        assert_eq!(received.data().fds()[0].as_raw_fd(), fd);
        assert!(bytes.is_empty() && fds.is_empty());

        // Malformed ones still end the connection, such as one with an invalid field, and one of
        // another version of the protocol. So does a message of type 0, which is invalid.
        let mut another_version = with(5, code);
        another_version[3] = 2;
        for mut bytes in [with(5, 0), another_version, with(0, code)] {
            receive(&mut bytes, &mut fds_of(&msg)).unwrap_err();
        }
    }

    #[test]
    fn unknown_field_and_early_fds() {
        let msg = msg_with_fd();
        let (_, fields_len) = PrimaryHeader::read(msg.data()).unwrap();
        // The same message with an extra field ahead of the others: a handle, with an unknown code.
        let mut bytes = msg.data().to_vec();
        bytes[12..16].copy_from_slice(&(fields_len + 8).to_ne_bytes());
        bytes.splice(16..16, [10, 1, b'h', 0, 7, 0, 0, 0]);
        let mut fds = fds_of(&msg);

        let msg = receive(&mut bytes, &mut fds).unwrap();
        assert_eq!(msg.header().member().unwrap(), "Ping");
        assert_eq!(msg.data().fds().len(), 1);
    }

    #[test]
    fn early_fds_of_a_later_message() {
        // The peer sent two messages right after the handshake. Only the second has an FD.
        let first = Message::method_call("/", "First")
            .unwrap()
            .build(&())
            .unwrap();
        let second = msg_with_fd();
        let mut bytes = [&first.data()[..], &second.data()[..]].concat();
        let mut fds = fds_of(&second);

        let msg = receive(&mut bytes, &mut fds).unwrap();
        assert_eq!(msg.header().member().unwrap(), "First");
        assert!(msg.data().fds().is_empty());
        let msg = receive(&mut bytes, &mut fds).unwrap();
        assert_eq!(msg.header().member().unwrap(), "Ping");
        assert_eq!(msg.data().fds().len(), 1);
        assert!(bytes.is_empty() && fds.is_empty());
    }

    #[test]
    fn fewer_early_fds_than_the_header_says() {
        let msg = msg_with_fd();
        let mut bytes = msg.data().to_vec();
        // The number of FDs is the last field of the header.
        let (_, fields_len) = PrimaryHeader::read(&bytes).unwrap();
        let fields_end = MIN_MESSAGE_SIZE + fields_len as usize;
        bytes[fields_end - 4..fields_end].copy_from_slice(&2u32.to_ne_bytes());

        let error = receive(&mut bytes, &mut fds_of(&msg)).unwrap_err();
        assert!(matches!(error, crate::Error::MissingParameter(_)));
    }

    #[test]
    fn another_protocol_version() {
        let msg = Message::method_call("/", "Ping")
            .unwrap()
            .build(&())
            .unwrap();
        let mut bytes = msg.data().to_vec();
        bytes[3] = 2;

        let error = receive(&mut bytes, &mut vec![]).unwrap_err();
        assert!(matches!(error, crate::Error::InvalidField));
    }

    #[test]
    fn early_invalid_message() {
        // The peer sent an invalid message right after the handshake, and a valid one after it.
        // Each has an FD.
        let next = msg_with_fd();
        let invalid = with_invalid_member(&next);
        let mut bytes = [&invalid[..], &next.data()[..]].concat();
        let mut fds: Vec<_> = (0..2).flat_map(|_| fds_of(&next)).collect();
        let fd = fds[1].as_raw_fd();

        receive(&mut bytes, &mut fds).unwrap_err();
        // The message is still there. A connection to a bus can then ignore it.
        assert!(take_ignored_message(&mut bytes, true).is_some());

        let received = receive(&mut bytes, &mut fds).unwrap();
        assert_eq!(received.data()[..], next.data()[..]);
        assert_eq!(received.data().fds().len(), 1);
        assert_eq!(received.data().fds()[0].as_raw_fd(), fd);
        assert!(bytes.is_empty() && fds.is_empty());
    }

    #[test]
    fn messages_of_an_unknown_type() {
        // The default `receive_message` only fails on the invalid one. A read half of the program's
        // own can fail on the valid one too.
        let msg = msg_with_fd();
        let [mut valid, mut invalid] = [msg.data().to_vec(), with_invalid_member(&msg)];
        valid[1] = 5;
        invalid[1] = 5;
        for (unknown, is_bus, is_ignored) in [
            (&valid, true, true),
            (&valid, false, true),
            (&invalid, true, true),
            (&invalid, false, false),
        ] {
            let bytes = [&unknown[..], &msg.data()[..]].concat();
            let mut left = bytes.clone();

            let ignored = take_ignored_message(&mut left, is_bus);

            assert_eq!(ignored.is_some(), is_ignored, "{is_bus}: {unknown:?}");
            assert_eq!(left, if is_ignored { &msg.data()[..] } else { &bytes });
        }
    }

    #[test]
    fn messages_not_to_ignore() {
        let msg = msg_with_fd();
        let invalid = with_invalid_member(&msg);
        let mut another_version = invalid.clone();
        another_version[3] = 2;
        for bytes in [
            &[],
            &msg.data()[..],
            &another_version,
            // Parts of an invalid message.
            &invalid[..10],
            &invalid[..invalid.len() - 1],
        ] {
            let mut left = bytes.to_vec();
            assert!(take_ignored_message(&mut left, true).is_none(), "{bytes:?}");
            assert_eq!(left, bytes);
        }

        // No message has the serial number 0. So there's no telling which call this replies to.
        let reply = Message::method_return(&msg.header()).unwrap();
        let mut bytes = reply.build(&()).unwrap().data().to_vec();
        let field = [5, 1, b'u', 0];
        let field = bytes.windows(4).position(|bytes| bytes == field).unwrap();
        bytes[field + 4..][..4].fill(0);
        receive(&mut bytes, &mut vec![]).unwrap_err();
        assert!(take_ignored_message(&mut bytes, true).is_none());

        // There's no telling where a message of no known byte order ends. That goes even if an
        // invalid message follows its start.
        let mut bytes = [&invalid[..MIN_MESSAGE_SIZE], &invalid].concat();
        bytes[0] = b'x';
        receive(&mut bytes, &mut vec![]).unwrap_err();
        assert!(take_ignored_message(&mut bytes, true).is_none());
    }

    #[test]
    fn room_for_a_long_message() {
        // A socket that a message comes in on in pieces.
        #[derive(Debug)]
        struct Pieces(Message, usize);
        #[async_trait::async_trait]
        impl ReadHalf for Pieces {
            async fn recvmsg(&mut self, buf: &mut [u8]) -> RecvmsgResult {
                let Self(msg, pos) = self;
                // There's only room for about as much again as came in, whatever the header says.
                assert!(buf.len() <= (*pos).max(256 * 1024), "{pos}: {}", buf.len());
                let len = buf.len().min(50 * 1024);
                buf[..len].copy_from_slice(&msg.data()[*pos..][..len]);
                *pos += len;

                Ok((len, vec![]))
            }
        }

        let msg = Message::method_call("/", "Ping")
            .unwrap()
            .build(&vec![7u8; 1024 * 1024])
            .unwrap();
        let mut socket = Pieces(msg.clone(), 0);
        let received = block_on(socket.receive_message(0, &mut vec![], &mut vec![])).unwrap();
        assert_eq!(received.data()[..], msg.data()[..]);
    }

    #[test]
    fn fds_in_parts() {
        // A socket that a message comes in on a byte at a time, each along with an FD.
        #[derive(Debug)]
        struct Parts(Message, usize);
        #[async_trait::async_trait]
        impl ReadHalf for Parts {
            async fn recvmsg(&mut self, buf: &mut [u8]) -> RecvmsgResult {
                let Self(msg, pos) = self;
                buf[0] = msg.data()[*pos];
                *pos += 1;

                Ok((1, fds_of(msg)))
            }
        }

        let msg = msg_with_fd();
        let mut socket = Parts(msg.clone(), 0);
        block_on(socket.receive_message(0, &mut vec![], &mut vec![])).unwrap_err();
        assert_eq!(socket.1, 2);

        // The same if the first part came in along with the handshake.
        let mut socket = Parts(msg.clone(), 1);
        let mut bytes = msg.data()[..1].to_vec();
        block_on(socket.receive_message(0, &mut bytes, &mut fds_of(&msg))).unwrap_err();
        assert_eq!(socket.1, 2);
    }

    /// Receive a message that the handshake already received, along with its FDs.
    fn receive(bytes: &mut Vec<u8>, fds: &mut Vec<OwnedFd>) -> crate::Result<Message> {
        #[derive(Debug)]
        struct NoInput;
        #[async_trait::async_trait]
        impl ReadHalf for NoInput {}

        block_on(NoInput.receive_message(0, bytes, fds))
    }

    /// A call of a method named `Ping`, whose argument is an FD.
    fn msg_with_fd() -> Message {
        Message::method_call("/", "Ping")
            .unwrap()
            .build(&Fd::from(&io::stdout()))
            .unwrap()
    }

    /// The bytes of the message of `msg_with_fd`, with a dot in the name of the method.
    fn with_invalid_member(msg: &Message) -> Vec<u8> {
        let mut bytes = msg.data().to_vec();
        let name = bytes.windows(4).position(|name| name == b"Ping");
        bytes[name.unwrap() + 1] = b'.';

        bytes
    }

    /// Duplicates of the FDs of a message.
    fn fds_of(msg: &Message) -> Vec<OwnedFd> {
        msg.data()
            .fds()
            .iter()
            .map(|fd| fd.as_fd().try_clone_to_owned().unwrap())
            .collect()
    }
}
