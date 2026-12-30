//! D-Bus Message.
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::{fmt, num::NonZeroU32, sync::Arc};

use crate::{
    Error, ObjectPath, Result,
    names::{BusName, ErrorName, InterfaceName, MemberName},
    utils::padding_for_8_bytes,
    wire::{
        Endian,
        serialized::{self, Context},
    },
};

mod builder;
pub use builder::Builder;

mod field_code;
#[cfg(not(fuzzing))]
pub(crate) use field_code::FieldCode;
// Public for the `header` fuzz target, a crate of its own. `cargo fuzz` sets `fuzzing`.
#[cfg(fuzzing)]
pub use field_code::FieldCode;

mod fields;
pub(crate) use fields::Fields;

mod body;
pub use body::Body;

pub(crate) mod header;
#[cfg(feature = "bus-impl")]
use crate::wire::MAX_ARRAY_LEN;
#[cfg(feature = "bus-impl")]
use header::PRIMARY_HEADER_SIZE;
pub use header::{EndianSig, Flags, Header, NATIVE_ENDIAN_SIG, PrimaryHeader, Type};
use header::{MAX_MESSAGE_SIZE, PROTOCOL_VERSION};
#[cfg(feature = "comms")]
use header::{MIN_MESSAGE_SIZE, message_len};

pub(crate) mod parser;
pub(crate) use parser::Arg;
use parser::{FieldPos, QuickFields};

/// A position in the stream of [`Message`] objects received by a single `zbus::Connection` (which
/// requires the `comms` feature).
///
/// Note: the relative ordering of values obtained from distinct connections is not specified; only
/// sequence numbers originating from the same connection should be compared.
#[derive(Debug, Default, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
pub struct Sequence {
    recv_seq: u64,
}

impl Sequence {
    /// A sequence number that is higher than any other; used by errors that terminate a stream.
    #[cfg(feature = "comms")]
    pub(crate) const LAST: Self = Self { recv_seq: u64::MAX };

    /// The position of the message number `recv_seq` of those that a connection received.
    #[cfg(feature = "comms")]
    pub(crate) fn at(recv_seq: u64) -> Self {
        Self { recv_seq }
    }
}

/// A D-Bus Message.
///
/// The contents of the message are stored in serialized format. To get the body of the message, use
/// the [`Message::body`] method, and use [`Body`] methods to deserialize it. You may also access
/// the header and other details with the various other getters.
///
/// Also provided are constructors for messages of different types. These will mainly be useful for
/// very advanced use cases as typically you will want to create a message for immediate dispatch
/// and hence use the API provided by `Connection::call_method` (which requires the `comms`
/// feature), even when using the low-level API.
///
/// **Note**: The message owns the received FDs and will close them when dropped. You can
/// deserialize the body (that you get using [`Message::body`]) to [`crate::OwnedFd`] if
/// you want to keep the FDs around after the containing message is dropped.
#[derive(Clone)]
pub struct Message {
    pub(super) inner: Arc<Inner>,
}

#[derive(Clone)]
pub(super) struct Inner {
    pub(crate) primary_header: PrimaryHeader,
    /// The fields of the header, as found in `bytes`, once they've been looked for.
    quick_fields: std::sync::OnceLock<QuickFields>,
    /// Where the arguments that match rules can ask for lie in `bytes`, once a rule asked for one.
    args: std::sync::OnceLock<Vec<Option<Arg<FieldPos>>>>,
    pub(crate) bytes: serialized::Data<'static, 'static>,
    pub(crate) body_offset: usize,
    pub(crate) recv_seq: Sequence,
}

impl Message {
    /// Create a builder for a message of type [`Type::MethodCall`].
    ///
    /// An invalid path or method name is reported by [`Builder::build`].
    #[must_use]
    pub fn method_call<'b, 'p: 'b, 'm: 'b, P, M>(path: P, method_name: M) -> Builder<'b>
    where
        P: TryInto<ObjectPath<'p>>,
        M: TryInto<MemberName<'m>>,
        P::Error: Into<Error>,
        M::Error: Into<Error>,
    {
        Builder::new(Type::MethodCall)
            .path(path)
            .member(method_name)
    }

    /// Create a builder for a message of type [`Type::Signal`].
    ///
    /// An invalid path, interface name or signal name is reported by [`Builder::build`].
    #[must_use]
    pub fn signal<'b, 'p: 'b, 'i: 'b, 'm: 'b, P, I, M>(
        path: P,
        iface: I,
        signal_name: M,
    ) -> Builder<'b>
    where
        P: TryInto<ObjectPath<'p>>,
        I: TryInto<InterfaceName<'i>>,
        M: TryInto<MemberName<'m>>,
        P::Error: Into<Error>,
        I::Error: Into<Error>,
        M::Error: Into<Error>,
    {
        Builder::new(Type::Signal)
            .path(path)
            .interface(iface)
            .member(signal_name)
    }

    /// Create a builder for a message of type [`Type::MethodReturn`].
    #[must_use]
    pub fn method_return(reply_to: &Header<'_>) -> Builder<'static> {
        Builder::new(Type::MethodReturn).reply_to(reply_to)
    }

    /// Create a builder for a message of type [`Type::Error`].
    ///
    /// An invalid error name is reported by [`Builder::build`].
    #[must_use]
    pub fn error<'b, 'e: 'b, E>(reply_to: &Header<'_>, name: E) -> Builder<'b>
    where
        E: TryInto<ErrorName<'e>>,
        E::Error: Into<Error>,
    {
        Builder::new(Type::Error)
            .reply_to(reply_to)
            .error_name(name)
    }

    /// Build an error reply from the caller and call serial when the original call header is
    /// unavailable.
    ///
    /// This creates a builder for a message of type [`Type::Error`]. The reply goes to `caller`,
    /// and answers the method call that has the serial number `serial`. A bus that keeps only a
    /// record of each call, and not the call itself, is one sender that needs this.
    ///
    /// [`Message::error`] takes the caller, the serial and the endianness from the header of the
    /// call. This function can't know the endianness of the call, so the message uses the native
    /// one unless [`Builder::endian`] sets another.
    ///
    /// An invalid caller name or error name is reported by [`Builder::build`].
    ///
    /// # Example
    ///
    /// ```
    /// use std::num::NonZeroU32;
    /// use zbus::message::Message;
    ///
    /// let serial = NonZeroU32::new(7).unwrap();
    /// let error = Message::error_for_serial(":1.42", serial, "org.zbus.Error.Failed")
    ///     .build(&("kaboom!",))
    ///     .unwrap();
    /// let header = error.header();
    ///
    /// assert_eq!(header.reply_serial(), Some(serial));
    /// assert_eq!(header.destination().unwrap().as_str(), ":1.42");
    /// assert_eq!(header.error_name().unwrap().as_str(), "org.zbus.Error.Failed");
    /// ```
    #[must_use]
    pub fn error_for_serial<'b, 'c: 'b, 'e: 'b, C, E>(
        caller: C,
        serial: NonZeroU32,
        name: E,
    ) -> Builder<'b>
    where
        C: TryInto<BusName<'c>>,
        E: TryInto<ErrorName<'e>>,
        C::Error: Into<Error>,
        E::Error: Into<Error>,
    {
        Builder::new(Type::Error)
            .destination(caller)
            .reply_serial(Some(serial))
            .error_name(name)
    }

    /// Create a message from bytes, like [`Message::from_parts`], but without checking that the
    /// bytes end where the header says, and with all the file descriptors that `bytes` carry, where
    /// [`Message::from_parts`] takes as many as the header counts and leaves the others.
    ///
    /// # Safety
    ///
    /// The caller has nothing to uphold: nothing in this method is unsafe.
    #[deprecated(
        since = "6.6.0",
        note = "Nothing in it is unsafe: use Message::from_parts, which takes the bytes and the file \
                descriptors of the message rather than `serialized::Data`. This will be removed in \
                zbus 7."
    )]
    pub unsafe fn from_bytes(bytes: serialized::Data<'static, 'static>) -> Result<Self> {
        Self::from_raw_parts(bytes, 0)
    }

    /// Create a message from its bytes and the file descriptors that it carries.
    ///
    /// `bytes` are those of the whole message, and no more. The message takes as many of the
    /// first of `fds` as its header counts ([`Header::unix_fds`]), and leaves the others in `fds`.
    ///
    /// A program that reads messages off its own socket finds where each of them ends with
    /// [`PrimaryHeader::parse_with_len`]. The file descriptors that come in wait for the messages,
    /// in the order that they came in: each message takes as many of the first of them as its
    /// header counts, whichever of its bytes they came with, as the reference implementation of
    /// D-Bus has it. So `fds` are those that wait, and those that the message doesn't take wait on
    /// in `fds` for the messages after it. Only the header tells how many the message takes, which
    /// is why this takes them out of `fds`, rather than be given exactly those of the message.
    ///
    /// The message is checked as a connection checks the messages that it receives: its header, its
    /// protocol version, the fields that its type requires, and the padding after the header. The
    /// bytes must also end where the header says, and `fds` hold at least as many file descriptors
    /// as the header counts. The body is not checked against its signature, nor are the values of
    /// header fields that zbus doesn't know, which it ignores: [`Body::validate`] checks both.
    ///
    /// The message keeps the allocation of `bytes`. It is at receive position 0
    /// ([`Message::recv_position`]), as no connection received it.
    ///
    /// The method takes `fds` on Unix only, where messages carry file descriptors.
    ///
    /// # Errors
    ///
    /// The error that tells what is wrong with the message, such as:
    ///
    /// * [`Error::OutOfBounds`] if `bytes` are fewer than the header says, and
    ///   [`Error::ExcessData`] if they are more;
    /// * [`Error::MissingParameter`] if `fds` are fewer than the header counts.
    ///
    /// On an error, nothing is taken out of `fds`.
    ///
    /// # Example
    ///
    /// A call that carries a file descriptor comes in, and so does a file descriptor of the message
    /// after it.
    ///
    /// ```
    /// # #[cfg(unix)]
    /// # fn main() -> zbus::Result<()> {
    /// use std::os::fd::OwnedFd;
    /// use zbus::{
    ///     message::{Message, PrimaryHeader},
    ///     wire::Fd,
    /// };
    ///
    /// let (input, _) = std::io::pipe()?;
    /// let sent = Message::method_call("/org/zbus/Example", "Read").build(&Fd::from(&input))?;
    /// let bytes = sent.data().to_vec();
    /// let mut fds: Vec<OwnedFd> = vec![input.into(), std::io::pipe()?.0.into()];
    ///
    /// // The bytes hold the whole call.
    /// let (_, len) = PrimaryHeader::parse_with_len(&bytes)?;
    /// assert_eq!(bytes.len(), len);
    ///
    /// // The call takes the file descriptor that its header counts, and leaves the other.
    /// let call = Message::from_parts(bytes, &mut fds)?;
    /// assert_eq!(call.header().member().unwrap().as_str(), "Read");
    /// assert_eq!(call.data().fds().len(), 1);
    /// assert_eq!(fds.len(), 1);
    /// # Ok(())
    /// # }
    /// #
    /// # #[cfg(not(unix))]
    /// # fn main() {}
    /// ```
    pub fn from_parts(bytes: Vec<u8>, #[cfg(unix)] fds: &mut Vec<OwnedFd>) -> Result<Self> {
        let (_, len) = PrimaryHeader::parse_with_len(&bytes)?;
        if bytes.len() < len {
            return Err(Error::OutOfBounds);
        }
        if bytes.len() > len {
            return Err(Error::ExcessData);
        }
        let received = Received::check(
            &bytes,
            #[cfg(unix)]
            fds.len(),
        )?;
        #[cfg(unix)]
        let fds = fds.drain(..received.fds()).collect();
        // SAFETY: `bytes` are those that were just checked.
        let msg = unsafe {
            received.into_message(
                bytes,
                #[cfg(unix)]
                fds,
                0,
            )
        };

        // There's no `Message` for a message of an unknown type. Such a message already failed
        // above, where its length was read.
        msg.ok_or(Error::InvalidField)
    }

    /// Create a message from its full contents.
    pub(crate) fn from_raw_parts(
        bytes: serialized::Data<'static, 'static>,
        recv_seq: u64,
    ) -> Result<Self> {
        // The parser enforces the limits of the specification on the header, and this its limit on
        // the message.
        if bytes.len() > MAX_MESSAGE_SIZE {
            return Err(Error::ExcessData);
        }
        let received = Received::check(
            &bytes,
            #[cfg(unix)]
            bytes.fds().len(),
        )?;
        // SAFETY: `bytes` are those that were just checked.
        let msg = unsafe { received.message_of(bytes, recv_seq) }.ok_or(Error::InvalidField)?;
        if Endian::from(msg.primary_header().endian_sig()) != msg.data().context().endian() {
            return Err(Error::IncorrectEndian);
        }

        Ok(msg)
    }

    /// The message, at position `recv_seq` of those that a connection received.
    ///
    /// The position is set on the message itself, unless a clone of it is held elsewhere, such as
    /// by the sender of one that came over a channel. That clone keeps its own position, so the
    /// message is then a new one, which shares the bytes and the file descriptors of this one, and
    /// what was parsed of them. A message that is at the position already stays as it is.
    #[cfg(feature = "comms")]
    pub(crate) fn at_position(mut self, recv_seq: u64) -> Self {
        let recv_seq = Sequence { recv_seq };
        if self.inner.recv_seq != recv_seq {
            Arc::make_mut(&mut self.inner).recv_seq = recv_seq;
        }

        self
    }

    /// The primary header of the message.
    ///
    /// This is the part of the message header that every message has, whatever its type.
    /// [`Message::header`] returns the message header as a whole.
    pub fn primary_header(&self) -> &PrimaryHeader {
        &self.inner.primary_header
    }

    /// The message header.
    pub fn header(&self) -> Header<'_> {
        // SAFETY: The quick fields of a message are only ever created from its own bytes.
        let fields = unsafe { self.quick_fields().fields(&self.inner.bytes) };

        Header::new(self.inner.primary_header.clone(), fields)
    }

    /// Whether the header has fields whose codes zbus doesn't know.
    ///
    /// The D-Bus specification asks the recipient of a message to accept and ignore such fields, as
    /// a later version of it may define them, so [`Message::header`] leaves them out. It recommends
    /// that a server that relays messages between clients that don't trust each other, such as a
    /// bus, remove them. They are still in the bytes of the message ([`Message::data`]), so a bus
    /// that passes these on unchanged passes the fields on too.
    pub fn has_unknown_header_fields(&self) -> bool {
        self.quick_fields().unknown()
    }

    /// The message type.
    pub fn message_type(&self) -> Type {
        self.inner.primary_header.msg_type()
    }

    /// The body that you can deserialize using [`Body::deserialize`].
    ///
    /// # Example
    ///
    /// ```
    /// # use zbus::message::Message;
    /// # (|| -> zbus::Result<()> {
    /// let send_body = (7i32, (2i32, "foo"), vec!["bar"]);
    /// let message = Message::method_call("/", "ping")
    ///     .destination("zbus.test")
    ///     .interface("zbus.test")
    ///     .build(&send_body)?;
    /// let header = message.header();
    /// let body = message.body();
    /// let body: zbus::Structure<'_> = body.deserialize()?;
    /// let fields = body.fields();
    /// assert!(matches!(fields[0], zbus::Variant::I32(7)));
    /// assert!(matches!(fields[1], zbus::Variant::Structure(_)));
    /// assert!(matches!(fields[2], zbus::Variant::Array(_)));
    ///
    /// let reply_body = Message::method_return(&header).build(&body)?.body();
    /// let reply_value : (i32, (i32, &str), Vec<String>) = reply_body.deserialize()?;
    ///
    /// assert_eq!(reply_value.0, 7);
    /// assert_eq!(reply_value.2.len(), 1);
    ///
    /// // A body of a single structure holds the structure, not its fields.
    /// let message = Message::method_call("/", "ping").build(&((2i32, "foo"),))?;
    /// let body = message.body();
    /// let body: zbus::Structure<'_> = body.deserialize()?;
    /// assert!(matches!(body.fields(), [zbus::Variant::Structure(_)]));
    /// # Ok(()) })().unwrap()
    /// ```
    pub fn body(&self) -> Body {
        Body::new(
            self.inner.bytes.slice(self.inner.body_offset..),
            self.clone(),
        )
    }

    /// Get a reference to the underlying byte encoding of the message.
    pub fn data(&self) -> &serialized::Data<'static, 'static> {
        &self.inner.bytes
    }

    /// Get the receive ordering of a message.
    ///
    /// This may be used to identify how two events were ordered on the bus. It only produces a
    /// useful ordering for messages that were produced by the same connection.
    ///
    /// This is completely unrelated to the serial number on the message, which is set by the peer
    /// and might not be ordered at all.
    pub fn recv_position(&self) -> Sequence {
        self.inner.recv_seq
    }

    /// Check the body, and the header fields that zbus ignores, as [`Body::validate`] does, without
    /// making a [`Body`], which takes more than a check of a small body does.
    pub(crate) fn validate_body(&self) -> Result<()> {
        let bytes = self.inner.bytes.bytes();
        let quick_fields = self.quick_fields();
        let fds = quick_fields.unix_fds().unwrap_or(0);
        // The parser checked the known fields already, and few messages have others.
        if quick_fields.unknown() {
            parser::validate_header(bytes, fds)?;
        }

        parser::validate_body(
            &bytes[self.inner.body_offset..],
            quick_fields.signature_bytes(bytes),
            self.inner.primary_header.endian_sig(),
            fds,
        )
    }

    /// The message, with `sender` for its sender field, in place of the one that it has, if any.
    ///
    /// A bus sets the sender field of each message that it passes on to the unique name of the peer
    /// that sent it, as most peers leave it out. The new message is a copy of the bytes of this
    /// one, with the field added, which takes much less than building the message anew with a
    /// [`Builder`] does.
    ///
    /// This is mainly provided for bus implementations, and hence only available when the
    /// `bus-impl` feature is enabled.
    #[cfg(feature = "bus-impl")]
    #[deprecated(
        since = "6.6.0",
        note = "Only a bus sets the sender of a peer's message, and a bus implements that itself. \
                This will be removed in zbus 7."
    )]
    pub fn with_sender(&self, sender: &crate::names::UniqueName<'_>) -> Result<Self> {
        let data = &self.inner.bytes;
        let bytes = data.bytes();
        let quick_fields = self.quick_fields();
        let endian = Endian::from(self.inner.primary_header.endian_sig());
        // The fields come after the primary header and their length, in an array of structures,
        // each of which starts on an 8-byte boundary.
        let fields_start = PRIMARY_HEADER_SIZE + 4;
        let fields_len = endian.read_u32(&bytes[PRIMARY_HEADER_SIZE..fields_start]) as usize;
        let fields_end = fields_start + fields_len;
        // The fields to keep: all of them, but for the sender field, if any, which takes 8 bytes
        // before the name, for its code, the signature of its value and the length of the name,
        // and the 0 after it.
        let (kept, rest) = match quick_fields.sender_range() {
            Some(name) => {
                let end = name.end + 1;
                let next = (end + padding_for_8_bytes(end)).min(fields_end);

                (fields_start..name.start - 8, next..fields_end)
            }
            None => (fields_start..fields_end, fields_end..fields_end),
        };
        let kept_end = fields_start + kept.len() + rest.len();
        let field_start = kept_end + padding_for_8_bytes(kept_end);
        let name = field_start + 8..field_start + 8 + sender.len();
        let new_fields_end = name.end + 1;
        let body_offset = new_fields_end + padding_for_8_bytes(new_fields_end);
        let body = &bytes[self.inner.body_offset..];
        let len = body_offset + body.len();
        // The specification limits a message to 128 MiB, and its header fields, an array, to 64
        // MiB.
        if len > MAX_MESSAGE_SIZE || new_fields_end - fields_start > MAX_ARRAY_LEN as usize {
            return Err(Error::ExcessData);
        }

        let u32_bytes = |value: usize| {
            let mut bytes = [0; 4];
            endian.write_u32(&mut bytes, value as u32);

            bytes
        };
        let mut new = Vec::with_capacity(len);
        new.extend_from_slice(&bytes[..PRIMARY_HEADER_SIZE]);
        new.extend_from_slice(&u32_bytes(new_fields_end - fields_start));
        new.extend_from_slice(&bytes[kept]);
        new.extend_from_slice(&bytes[rest]);
        new.resize(field_start, 0);
        // The code of the field, and the signature of its value: 1 type, a string.
        new.extend_from_slice(&[FieldCode::Sender as u8, 1, b's', 0]);
        new.extend_from_slice(&u32_bytes(sender.len()));
        new.extend_from_slice(sender.as_bytes());
        new.push(0);
        new.resize(body_offset, 0);
        new.extend_from_slice(body);

        #[cfg(unix)]
        let new = serialized::Data::new_fds(
            new,
            data.context(),
            data.fds()
                .iter()
                .map(|fd| fd.try_to_owned())
                .collect::<Result<Vec<_>>>()?,
        );
        #[cfg(not(unix))]
        let new = serialized::Data::new(new, data.context());

        match quick_fields.sender_range() {
            // The fields that the message keeps lie where they did, so that what parsing them found
            // holds of the new message, but for its sender field.
            None => Ok(Self {
                inner: Arc::new(Inner {
                    primary_header: self.inner.primary_header.clone(),
                    quick_fields: quick_fields.with_sender(name).into(),
                    args: std::sync::OnceLock::new(),
                    bytes: new,
                    body_offset,
                    recv_seq: self.inner.recv_seq,
                }),
            }),
            // The fields after the sender field that the message had moved.
            Some(_) => Self::from_raw_parts(new, self.inner.recv_seq.recv_seq),
        }
    }

    /// The bytes of the string, path or signature in the header field whose code is `code`, if the
    /// message has that field.
    ///
    /// [`Message::header`] makes values of all the fields. This makes none, so it takes less time.
    #[inline]
    pub(crate) fn field(&self, code: FieldCode) -> Option<&[u8]> {
        self.quick_fields().field(code, self.inner.bytes.bytes())
    }

    /// The argument at `index`, if a match rule can ask for it.
    ///
    /// The first call finds all such arguments. The message keeps where they lie.
    pub(crate) fn arg(&self, index: u8) -> Option<Arg<&[u8]>> {
        let bytes = self.inner.bytes.bytes();
        let args = self.inner.args.get_or_init(|| {
            let signature = self.quick_fields().signature_bytes(bytes);
            let endian = self.inner.primary_header.endian_sig().into();

            parser::args(bytes, self.inner.body_offset, signature, endian)
        });

        match args.get(usize::from(index)).copied()?? {
            Arg::Str(pos) => Some(Arg::Str(&bytes[pos.range()])),
            Arg::ObjectPath(pos) => Some(Arg::ObjectPath(&bytes[pos.range()])),
        }
    }

    fn quick_fields(&self) -> &QuickFields {
        // Only a message that zbus built has its header parsed this late, and its header is valid,
        // unless it was built with a name or path from an unchecked constructor, such as
        // `ObjectPath::from_str_unchecked`.
        self.inner.quick_fields.get_or_init(|| {
            let (_, _, quick_fields) =
                parser::parse(&self.inner.bytes).expect("Invalid field in a built message");

            quick_fields
        })
    }
}

/// A message whose bytes were checked where they lie, before they are taken out of what was read,
/// as a connection checks a message that it receives: what was parsed of them, which the message is
/// then made of, so that its header is parsed once.
///
/// The message can also be of a type that the specification doesn't define. The specification
/// requires such a message to be ignored if it's well-formed. A connection takes it out of what was
/// read along with its file descriptors. It then goes on with the next message.
pub(crate) struct Received {
    /// The primary header, unless the message is one to ignore.
    primary_header: Option<PrimaryHeader>,
    quick_fields: QuickFields,
    body_offset: usize,
}

impl Received {
    /// The length of the message that starts `bytes`, whatever its type. This needs the first 16
    /// bytes.
    ///
    /// This only checks the byte order and the lengths in those bytes. [`Received::check`] checks
    /// the whole message.
    #[cfg(feature = "comms")]
    pub(crate) fn message_len(bytes: &[u8]) -> Result<usize> {
        let start = bytes
            .first_chunk::<MIN_MESSAGE_SIZE>()
            .ok_or(Error::OutOfBounds)?;
        let endian = Endian::from(EndianSig::try_from(start[0])?);

        message_len(endian.read_u32(&start[4..8]), endian.read_u32(&start[12..]))
    }

    /// Check the message that `bytes` hold, with `fds` file descriptors waiting for it. `bytes`
    /// start with the message and end where it does.
    ///
    /// Parsing the header checks each of its fields. This also checks what makes the message whole:
    /// its protocol version, the fields that its type requires, and the padding between its header
    /// and its body, which must be 0. On Unix, `fds` must be no less than the number of file
    /// descriptors that its header counts.
    ///
    /// Only a received message is checked so: one that zbus builds may lack a field that the
    /// specification requires, if it was built so.
    pub(crate) fn check(bytes: &[u8], #[cfg(unix)] fds: usize) -> Result<Self> {
        let (primary_header, header_len, quick_fields) = parser::parse_any_type(bytes)?;
        // The fourth byte is the version, whatever the type of the message.
        if bytes[3] != PROTOCOL_VERSION {
            return Err(Error::InvalidField);
        }
        if let Some(primary_header) = &primary_header {
            quick_fields.check_required(primary_header.msg_type())?;
        }
        let body_offset = header_len + padding_for_8_bytes(header_len);
        let Some(padding) = bytes.get(header_len..body_offset) else {
            return Err(Error::OutOfBounds);
        };
        if let Some(byte) = padding.iter().find(|byte| **byte != 0) {
            return Err(Error::PaddingNot0(*byte));
        }
        let received = Self {
            primary_header,
            quick_fields,
            body_offset,
        };
        #[cfg(unix)]
        if fds < received.fds() {
            return Err(Error::MissingParameter("Missing file descriptors"));
        }

        Ok(received)
    }

    /// Whether the specification defines the type of the message. If it doesn't, the message is one
    /// to ignore.
    #[cfg(feature = "comms")]
    pub(crate) fn has_known_type(&self) -> bool {
        self.primary_header.is_some()
    }

    /// How many file descriptors the message takes: as many as its header counts.
    #[cfg(unix)]
    pub(crate) fn fds(&self) -> usize {
        self.quick_fields.unix_fds().unwrap_or(0) as usize
    }

    /// The message, of the bytes that were checked and of the file descriptors that it takes, at
    /// position `recv_seq` of those that a connection received. `None` if it's one to ignore.
    ///
    /// # Safety
    ///
    /// `bytes` must be those that were checked, as the message reads the names in its header out
    /// of them where they were found, without checking them again.
    pub(crate) unsafe fn into_message(
        self,
        bytes: Vec<u8>,
        #[cfg(unix)] fds: Vec<OwnedFd>,
        recv_seq: u64,
    ) -> Option<Message> {
        #[cfg(unix)]
        debug_assert_eq!(
            fds.len(),
            self.fds(),
            "the message takes the FDs that it counts"
        );
        let endian = Endian::from(self.primary_header.as_ref()?.endian_sig());
        let ctxt = Context::new(endian, 0);
        #[cfg(unix)]
        let bytes = serialized::Data::new_fds(bytes, ctxt, fds);
        #[cfg(not(unix))]
        let bytes = serialized::Data::new(bytes, ctxt);

        // SAFETY: The caller ensures that `bytes` are those that were checked.
        unsafe { self.message_of(bytes, recv_seq) }
    }

    /// The message of `bytes`, at position `recv_seq`. `None` if it's one to ignore.
    ///
    /// # Safety
    ///
    /// `bytes` must be those that were checked, as for [`Received::into_message`].
    unsafe fn message_of(
        self,
        bytes: serialized::Data<'static, 'static>,
        recv_seq: u64,
    ) -> Option<Message> {
        Some(Message {
            inner: Arc::new(Inner {
                primary_header: self.primary_header?,
                quick_fields: self.quick_fields.into(),
                args: std::sync::OnceLock::new(),
                bytes,
                body_offset: self.body_offset,
                recv_seq: Sequence { recv_seq },
            }),
        })
    }
}

/// What goes with a message that [`Received::check`] fails on. A connection that ignores such a
/// message has to know this to go on with the messages after it.
#[cfg(feature = "comms")]
pub(crate) struct Invalid {
    /// How many file descriptors the message takes: as many as its header counts.
    #[cfg(unix)]
    pub(crate) num_fds: usize,
    /// The serial number of the call that the message replies to, if it's a reply.
    pub(crate) reply_serial: Option<NonZeroU32>,
}

#[cfg(feature = "comms")]
impl Invalid {
    /// What goes with the message that `bytes` hold. `bytes` start with the message and end where
    /// it does.
    ///
    /// This fails if the message is of another version of the protocol. The specification requires
    /// a connection to end on such a message. This also fails if the message doesn't tell what goes
    /// with it. Its fields then can't be told apart, or one of those that tell comes twice or has a
    /// wrong value.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes[3] != PROTOCOL_VERSION {
            return Err(Error::InvalidField);
        }
        let fields = parser::parse_invalid(bytes)?;
        let is_reply = [Type::MethodReturn, Type::Error]
            .map(|t| t as u8)
            .contains(&bytes[1]);

        Ok(Self {
            #[cfg(unix)]
            num_fds: fields.unix_fds().unwrap_or(0) as usize,
            reply_serial: fields.reply_serial().filter(|_| is_reply),
        })
    }
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut msg = f.debug_struct("Msg");
        let h = self.header();
        msg.field("type", &h.message_type());
        msg.field("serial", &self.primary_header().serial_num());
        if let Some(sender) = h.sender() {
            msg.field("sender", &sender);
        }
        if let Some(serial) = h.reply_serial() {
            msg.field("reply-serial", &serial);
        }
        if let Some(path) = h.path() {
            msg.field("path", &path);
        }
        if let Some(iface) = h.interface() {
            msg.field("iface", &iface);
        }
        if let Some(member) = h.member() {
            msg.field("member", &member);
        }
        match self.body().signature() {
            crate::Signature::Unit => (),
            s => {
                msg.field("body", &s);
            }
        }
        #[cfg(unix)]
        {
            msg.field("fds", &self.data().fds());
        }
        msg.finish()
    }
}

impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header = self.header();
        let (ty, error_name, sender, member) = (
            header.message_type(),
            header.error_name(),
            header.sender(),
            header.member(),
        );

        match ty {
            Type::MethodCall => {
                write!(f, "Method call")?;
                if let Some(m) = member {
                    write!(f, " {m}")?;
                }
            }
            Type::MethodReturn => {
                write!(f, "Method return")?;
            }
            Type::Error => {
                write!(f, "Error")?;
                if let Some(e) = error_name {
                    write!(f, " {e}")?;
                }

                let body = self.body();
                let msg = body.deserialize_ignore_signature::<&str>();
                if let Ok(msg) = msg {
                    write!(f, ": {msg}")?;
                }
            }
            Type::Signal => {
                write!(f, "Signal")?;
                if let Some(m) = member {
                    write!(f, " {m}")?;
                }
            }
        }

        if let Some(s) = sender {
            write!(f, " from {s}")?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests;
