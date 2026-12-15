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
pub(crate) use field_code::FieldCode;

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

pub(crate) mod parser;
use parser::QuickFields;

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

    /// The position itself, which is 1 for the first message that a connection received.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    pub(crate) fn get(self) -> u64 {
        self.recv_seq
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

pub(super) struct Inner {
    pub(crate) primary_header: PrimaryHeader,
    /// The fields of the header, as found in `bytes`, once they've been looked for.
    quick_fields: std::sync::OnceLock<QuickFields>,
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
    /// The message is checked as a connection checks the messages that it receives: its whole
    /// header, its protocol version, the fields that its type requires, and the padding after the
    /// header. The bytes must also end where the header says, and `fds` hold at least as many file
    /// descriptors as the header counts. The body is not checked against its signature:
    /// [`Body::validate`] does that.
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

        Ok(msg)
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
        let (primary_header, header_len, quick_fields) = parser::parse(&bytes)?;
        if Endian::from(primary_header.endian_sig()) != bytes.context().endian() {
            return Err(Error::IncorrectEndian);
        }
        let received = Received::checked(
            primary_header,
            header_len,
            quick_fields,
            &bytes,
            #[cfg(unix)]
            bytes.fds().len(),
        )?;

        // SAFETY: `bytes` are those that were just checked.
        Ok(unsafe { received.message_of(bytes, recv_seq) })
    }

    /// The message, at position `recv_seq` of those that a connection received.
    ///
    /// The position is set on the message itself, unless a clone of it is held elsewhere, such as
    /// by the sender of one that came over a channel, or by a stream of a connection that was
    /// handed over. That clone keeps its own position, so the message is then a new one, which
    /// shares the bytes and the file descriptors of this one, and what was parsed of them.
    #[cfg(any(feature = "p2p", all(target_os = "linux", feature = "handover")))]
    pub(crate) fn at_position(mut self, recv_seq: u64) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.recv_seq = Sequence { recv_seq };

            return self;
        }
        let inner = &self.inner;

        Self {
            inner: Arc::new(Inner {
                primary_header: inner.primary_header.clone(),
                quick_fields: inner.quick_fields.clone(),
                bytes: inner.bytes.clone(),
                body_offset: inner.body_offset,
                recv_seq: Sequence { recv_seq },
            }),
        }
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

    /// Check the body against its signature, as [`Body::validate`] does, without making a [`Body`]
    /// of it, which takes more than a check of a small body does.
    pub(crate) fn validate_body(&self) -> Result<()> {
        let bytes = self.inner.bytes.bytes();
        let quick_fields = self.quick_fields();
        #[cfg(unix)]
        let fds = quick_fields.unix_fds().unwrap_or(0);
        // Without file descriptors, a signature can't have them.
        #[cfg(not(unix))]
        let fds = 0;

        parser::validate_body(
            &bytes[self.inner.body_offset..],
            quick_fields.signature_bytes(bytes),
            self.inner.primary_header.endian_sig(),
            fds,
        )
    }

    /// Byte ranges of any header fields with unknown codes in [`Self::data`].
    ///
    /// Each range covers one `(code, variant)` struct from its code byte through the end of its
    /// variant value, excluding any 8-byte alignment padding before a following field. A bus
    /// implementation can drop these ranges when relaying a message while preserving 8-byte
    /// alignment between kept fields and before the body.
    ///
    /// This is only available when the `bus-impl` feature is enabled.
    #[cfg(feature = "bus-impl")]
    pub fn unknown_field_ranges(
        &self,
    ) -> impl ExactSizeIterator<Item = std::ops::Range<usize>> + DoubleEndedIterator + '_ {
        self.quick_fields().unknown_field_ranges()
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
                    bytes: new,
                    body_offset,
                    recv_seq: self.inner.recv_seq,
                }),
            }),
            // The fields after the sender field that the message had moved.
            Some(_) => Self::from_raw_parts(new, self.inner.recv_seq.recv_seq),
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
pub(crate) struct Received {
    primary_header: PrimaryHeader,
    quick_fields: QuickFields,
    body_offset: usize,
}

impl Received {
    /// Check the message of `bytes`, which start with it and end where it does, with `fds` file
    /// descriptors waiting for it, as [`Received::checked`] does.
    pub(crate) fn check(bytes: &[u8], #[cfg(unix)] fds: usize) -> Result<Self> {
        let (primary_header, header_len, quick_fields) = parser::parse(bytes)?;

        Self::checked(
            primary_header,
            header_len,
            quick_fields,
            bytes,
            #[cfg(unix)]
            fds,
        )
    }

    /// How many file descriptors the message takes: as many as its header counts.
    #[cfg(unix)]
    pub(crate) fn fds(&self) -> usize {
        self.quick_fields.unix_fds().unwrap_or(0) as usize
    }

    /// The message, of the bytes that were checked and of the file descriptors that it takes, at
    /// position `recv_seq` of those that a connection received.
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
    ) -> Message {
        #[cfg(unix)]
        debug_assert_eq!(
            fds.len(),
            self.fds(),
            "the message takes the FDs that it counts"
        );
        let ctxt = Context::new(self.primary_header.endian_sig().into(), 0);
        #[cfg(unix)]
        let bytes = serialized::Data::new_fds(bytes, ctxt, fds);
        #[cfg(not(unix))]
        let bytes = serialized::Data::new(bytes, ctxt);

        // SAFETY: The caller ensures that `bytes` are those that were checked.
        unsafe { self.message_of(bytes, recv_seq) }
    }

    /// Check what makes the message whose header, `header_len` bytes of `bytes`, was parsed into
    /// `primary_header` and `quick_fields` whole: its header, as [`check_header`] checks it, the
    /// padding between its header and its body, which must be 0, and, on Unix, that the `fds` file
    /// descriptors that came with it are no fewer than its header counts.
    fn checked(
        primary_header: PrimaryHeader,
        header_len: usize,
        quick_fields: QuickFields,
        bytes: &[u8],
        #[cfg(unix)] fds: usize,
    ) -> Result<Self> {
        check_header(&primary_header, &quick_fields)?;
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

    /// The message of `bytes`, at position `recv_seq`.
    ///
    /// # Safety
    ///
    /// `bytes` must be those that were checked, as for [`Received::into_message`].
    unsafe fn message_of(
        self,
        bytes: serialized::Data<'static, 'static>,
        recv_seq: u64,
    ) -> Message {
        Message {
            inner: Arc::new(Inner {
                primary_header: self.primary_header,
                quick_fields: self.quick_fields.into(),
                bytes,
                body_offset: self.body_offset,
                recv_seq: Sequence { recv_seq },
            }),
        }
    }
}

/// Check what makes the header of a message whole, beyond each of its fields, which parsing the
/// header checks: its protocol version, and the fields that its type requires.
///
/// Only a received message is checked so: one that zbus builds may lack a field that the
/// specification requires, if it was built so.
fn check_header(primary_header: &PrimaryHeader, quick_fields: &QuickFields) -> Result<()> {
    if primary_header.protocol_version() != PROTOCOL_VERSION {
        return Err(Error::InvalidField);
    }

    quick_fields.check_required(primary_header.msg_type())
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
mod tests {
    #[cfg(unix)]
    use crate::Fd;
    use crate::Signature;
    use std::num::NonZeroU32;
    #[cfg(unix)]
    use std::os::fd::{AsFd, AsRawFd, OwnedFd};
    use test_log::test;

    use super::{MAX_MESSAGE_SIZE, Message, Sequence, Type, parser};
    use crate::{
        Error,
        wire::{Endian, serialized::Data},
    };

    #[test]
    fn test() {
        #[cfg(unix)]
        let stdout = std::io::stdout();
        let m = Message::method_call("/", "do")
            .sender(":1.72")
            .build(&(
                #[cfg(unix)]
                Fd::from(&stdout),
                "foo",
            ))
            .unwrap();
        #[cfg(unix)]
        assert_eq!(
            m.body().signature(),
            &Signature::static_structure(&[&Signature::Fd, &Signature::Str]),
        );
        #[cfg(not(unix))]
        assert_eq!(m.body().signature(), &Signature::Str,);
        #[cfg(unix)]
        {
            let fds = m.data().fds();
            assert_eq!(fds.len(), 1);
            // FDs get dup'ed so it has to be a different FD now.
            assert_ne!(fds[0].as_fd().as_raw_fd(), stdout.as_raw_fd());
        }

        let body: Result<u32, Error> = m.body().deserialize();
        assert!(matches!(body.unwrap_err(), Error::SignatureMismatch(..)));

        assert_eq!(m.to_string(), "Method call do from :1.72");
        let r = Message::method_return(&m.header())
            .build(&("all fine!"))
            .unwrap();
        assert_eq!(r.to_string(), "Method return");
        let e = Message::error(&m.header(), "org.freedesktop.zbus.Error")
            .build(&("kaboom!", 32))
            .unwrap();
        assert_eq!(e.to_string(), "Error org.freedesktop.zbus.Error: kaboom!");
    }

    #[test]
    fn error_for_serial() {
        let call = Message::method_call("/", "do")
            .sender(":1.72")
            .serial(NonZeroU32::new(5).unwrap())
            .build(&())
            .unwrap();
        let name = "org.freedesktop.zbus.Error";
        let from_header = Message::error(&call.header(), name)
            .build(&("kaboom!", 32))
            .unwrap();
        let sender = call.header().sender().unwrap().clone();
        let serial = call.header().primary().serial_num();

        let from_serial = Message::error_for_serial(sender, serial, name)
            .build(&("kaboom!", 32))
            .unwrap();

        let (expected, got) = (from_header.header(), from_serial.header());
        assert_eq!(got.message_type(), Type::Error);
        assert_eq!(got.destination(), expected.destination());
        assert_eq!(got.reply_serial(), Some(serial));
        assert_eq!(got.reply_serial(), expected.reply_serial());
        assert_eq!(got.error_name(), expected.error_name());
        assert_eq!(
            from_serial.body().deserialize::<(String, i32)>().unwrap(),
            from_header.body().deserialize::<(String, i32)>().unwrap(),
        );
        assert_eq!(
            from_serial.body().signature(),
            from_header.body().signature()
        );
    }

    /// Adding a sender fails where it would take the header fields past the 64 MiB that the
    /// specification allows an array.
    #[cfg(feature = "bus-impl")]
    #[test]
    fn with_sender_past_the_limit_of_the_header_fields() {
        use crate::{names::UniqueName, wire::MAX_ARRAY_LEN};

        let max = MAX_ARRAY_LEN as usize;
        // A path that leaves the header fields, with the member after it, 3 bytes short of 64 MiB.
        let path = format!("/{}", "a".repeat(max - 26));
        let msg = Message::method_call(path.as_str(), "Test")
            .build(&())
            .unwrap();
        let bytes = msg.data().bytes();
        let fields_len = msg.data().context().endian().read_u32(&bytes[12..16]) as usize;
        assert_eq!(fields_len, max - 3);

        let sender = UniqueName::try_from(":1.7").unwrap();
        #[allow(deprecated)]
        let error = msg.with_sender(&sender).unwrap_err();
        assert_eq!(error, Error::ExcessData);
    }

    #[cfg(feature = "bus-impl")]
    #[test]
    fn with_sender() {
        use crate::{
            names::UniqueName,
            wire::{BE, LE},
        };

        let sender = UniqueName::try_from(":busd.42").unwrap();
        for endian in [LE, BE] {
            #[cfg(unix)]
            let stdout = std::io::stdout();
            let call = || {
                Message::method_call("/org/zbus/Test", "Test")
                    .destination("org.zbus.Test")
                    .interface("org.zbus.Test")
                    .endian(endian)
            };
            let built = call().build(&(7u32, "seven")).unwrap();
            let messages = [
                // Without a sender field, as most peers send messages to a bus.
                built.clone(),
                Message::signal("/org/zbus/Test", "org.zbus.Test", "Test")
                    .endian(endian)
                    .build(&())
                    .unwrap(),
                Message::method_return(&built.header())
                    .endian(endian)
                    .build(&[7u8; 13])
                    .unwrap(),
                Message::error(&built.header(), "org.zbus.Error")
                    .endian(endian)
                    .build(&"seven")
                    .unwrap(),
                #[cfg(unix)]
                call().build(&(Fd::from(&stdout), 7u8)).unwrap(),
                // With another sender field, before the signature field, and with the same one.
                call().sender(":1.7").build(&"seven").unwrap(),
                call().sender(sender.clone()).build(&"seven").unwrap(),
                // With another sender field, as its last field, as the message has no body.
                Message::method_return(&built.header())
                    .sender(":1.7")
                    .endian(endian)
                    .build(&())
                    .unwrap(),
            ];
            for msg in messages {
                #[allow(deprecated)]
                let new = msg.with_sender(&sender).unwrap();
                assert_eq!(new.header().sender(), Some(&sender));
                assert_eq!(new.body().data().bytes(), msg.body().data().bytes());
                assert_eq!(new.recv_position(), msg.recv_position());
                new.body().validate().unwrap();

                // The header is that of the message built with the sender, and a recipient reads
                // the same from the bytes of the new message.
                let header = msg.header();
                let signature = header.signature().clone();
                #[cfg(unix)]
                let fds = msg
                    .data()
                    .fds()
                    .iter()
                    .map(|fd| fd.try_to_owned().unwrap().into())
                    .collect();
                let builder = super::Builder::from(header).sender(sender.clone());
                // SAFETY: The body and its file descriptors are those of a built message.
                let expected = unsafe {
                    builder.build_raw_body(
                        msg.body().data().bytes(),
                        signature,
                        #[cfg(unix)]
                        fds,
                    )
                }
                .unwrap();
                let received = Message::from_raw_parts(new.data().clone(), 0).unwrap();
                for header in [new.header(), received.header()] {
                    assert_eq!(format!("{header:?}"), format!("{:?}", expected.header()));
                }
                #[cfg(unix)]
                assert_eq!(new.data().fds().len(), msg.data().fds().len());
            }
        }
    }

    #[cfg(feature = "bus-impl")]
    #[test]
    fn strip_unknown_fields_using_ranges() {
        use crate::wire::{BE, LE, serialized::Context};

        for endian in [LE, BE] {
            let u32_bytes = |v: u32| match endian {
                LE => v.to_le_bytes(),
                BE => v.to_be_bytes(),
            };
            let u64_bytes = |v: u64| match endian {
                LE => v.to_le_bytes(),
                BE => v.to_be_bytes(),
            };

            // Build header fields with unknown fields before, between, and after known fields:
            // - 10: string "a"
            // - Path (1): "/org/zbus/Test"
            // - 11: uint64 0x1122334455667788 (inner 8-byte alignment)
            // - Member (3): "Ping"
            // - Signature (8): "au" (8 bytes; ends on an 8-byte boundary)
            // - 12: struct (ys) = (7, "ok")
            let mut fields = Vec::new();
            let push_str_field = |buf: &mut Vec<u8>, code: u8, sig_char: u8, s: &[u8]| {
                buf.extend([code, 1, sig_char, 0]);
                buf.extend(u32_bytes(s.len() as u32));
                buf.extend(s);
                buf.push(0);
            };
            let pad8 = |buf: &mut Vec<u8>| {
                let rem = buf.len() % 8;
                if rem != 0 {
                    buf.resize(buf.len() + (8 - rem), 0);
                }
            };

            push_str_field(&mut fields, 10, b's', b"a");
            pad8(&mut fields);
            push_str_field(&mut fields, 1, b'o', b"/org/zbus/Test");
            pad8(&mut fields);
            fields.extend([11, 1, b't', 0, 0, 0, 0, 0]);
            fields.extend(u64_bytes(0x1122_3344_5566_7788));
            pad8(&mut fields);
            push_str_field(&mut fields, 3, b's', b"Ping");
            pad8(&mut fields);
            fields.extend([8, 1, b'g', 0, 2, b'a', b'u', 0]);
            fields.extend([12, 4, b'(', b'y', b's', b')', 0, 0, 7, 0, 0, 0]);
            fields.extend(u32_bytes(2));
            fields.extend(b"ok\0");

            let fields_len = fields.len();
            let mut body_bytes = Vec::new();
            body_bytes.extend(u32_bytes(4));
            body_bytes.extend(u32_bytes(42));
            let mut raw = Vec::new();
            raw.extend([crate::message::EndianSig::from(endian) as u8, 1, 0, 1]);
            raw.extend(u32_bytes(body_bytes.len() as u32));
            raw.extend(u32_bytes(1)); // serial
            raw.extend(u32_bytes(fields_len as u32));
            raw.extend(&fields);
            pad8(&mut raw);
            let body_offset = raw.len();
            raw.extend(&body_bytes);

            let msg = Message::from_raw_parts(Data::new(raw, Context::new(endian, 0)), 0).unwrap();
            let ranges: Vec<_> = msg.unknown_field_ranges().collect();
            assert_eq!(ranges.len(), 3);
            assert_eq!(msg.header().path().unwrap(), "/org/zbus/Test");
            assert_eq!(msg.header().member().unwrap(), "Ping");

            // Strip the unknown fields using the reported ranges, re-aligning kept fields to 8.
            let bytes = msg.data().bytes();
            let fields_start = super::PRIMARY_HEADER_SIZE + 4;
            let orig_fields_end = fields_start
                + endian.read_u32(&bytes[super::PRIMARY_HEADER_SIZE..fields_start]) as usize;
            let mut stripped_fields = Vec::new();
            let mut pos = fields_start;
            for range in &ranges {
                if pos < range.start {
                    stripped_fields.extend_from_slice(&bytes[pos..range.start]);
                }
                // Advance past the unknown field and its trailing inter-field padding.
                pos = range.end;
                let rem = (pos - fields_start) % 8;
                if rem != 0 {
                    pos = (pos + (8 - rem)).min(orig_fields_end);
                }
            }
            if pos < orig_fields_end {
                stripped_fields.extend_from_slice(&bytes[pos..orig_fields_end]);
            }

            // Reassemble the relayed message and verify zero unknown fields remain.
            let mut relayed = bytes[..super::PRIMARY_HEADER_SIZE].to_vec();
            relayed.extend(u32_bytes(stripped_fields.len() as u32));
            relayed.extend(&stripped_fields);
            pad8(&mut relayed);
            relayed.extend_from_slice(&bytes[body_offset..]);

            let relayed_msg =
                Message::from_raw_parts(Data::new(relayed, Context::new(endian, 0)), 0).unwrap();
            assert_eq!(relayed_msg.unknown_field_ranges().len(), 0);
            assert_eq!(relayed_msg.header().path().unwrap(), "/org/zbus/Test");
            assert_eq!(relayed_msg.header().member().unwrap(), "Ping");
            assert_eq!(
                relayed_msg.body().deserialize::<Vec<u32>>().unwrap(),
                vec![42]
            );
        }
    }

    /// A message that nothing else holds gets its position in place, and one held elsewhere
    /// becomes a new message, which leaves the position of the one held elsewhere as it was.
    #[cfg(feature = "p2p")]
    #[test]
    fn at_position() {
        use std::sync::Arc;

        use super::Sequence;

        let msg = Message::method_call("/", "Test").build(&()).unwrap();
        let held = msg.clone();

        let msg = msg.at_position(1);
        assert_eq!(msg.recv_position(), Sequence { recv_seq: 1 });
        assert_eq!(held.recv_position(), Sequence::default());
        assert!(!Arc::ptr_eq(&msg.inner, &held.inner));
        assert_eq!(msg.data().bytes(), held.data().bytes());

        drop(held);
        let inner = Arc::as_ptr(&msg.inner);
        let msg = msg.at_position(2);
        assert_eq!(msg.recv_position(), Sequence { recv_seq: 2 });
        assert_eq!(Arc::as_ptr(&msg.inner), inner, "the message was copied");
    }

    #[test]
    fn invalid_path_field() {
        // `/org.zbus/Test` is not a valid object path, so a message with it as its path is
        // rejected as it's received, rather than reading its header failing later.
        let m = Message::method_call("/org/zbus/Test", "Ping")
            .build(&())
            .unwrap();
        let mut bytes = m.data().bytes().to_vec();
        let path = bytes
            .windows(14)
            .position(|w| w == b"/org/zbus/Test")
            .unwrap();
        bytes[path + 4] = b'.';
        let data = Data::new(bytes, m.data().context());

        let error = Message::from_raw_parts(data, 0).unwrap_err();
        assert_eq!(error, Error::InvalidObjectPath);
    }

    #[test]
    fn protocol_version() {
        let m = Message::method_call("/org/zbus/Test", "Ping")
            .build(&())
            .unwrap();
        let mut bytes = m.data().bytes().to_vec();
        bytes[3] = 2;
        let data = Data::new(bytes, m.data().context());

        let error = Message::from_raw_parts(data, 0).unwrap_err();
        assert_eq!(error, Error::InvalidField);
    }

    #[test]
    fn required_fields() {
        // A method call with only the fields that it requires, which aren't those that another
        // type of message requires.
        let m = Message::method_call("/org/zbus/Test", "Ping")
            .build(&())
            .unwrap();
        Message::from_raw_parts(m.data().clone(), 0).unwrap();
        for msg_type in [Type::MethodReturn, Type::Error, Type::Signal] {
            let mut bytes = m.data().bytes().to_vec();
            bytes[1] = msg_type as u8;
            let data = Data::new(bytes, m.data().context());

            let error = Message::from_raw_parts(data, 0).unwrap_err();
            assert_eq!(error, Error::MissingField, "{msg_type:?}");
        }

        // The builder makes a reply without a reply serial, if asked to.
        let reply = Message::method_return(&m.header())
            .reply_serial(None)
            .build(&())
            .unwrap();
        let error = Message::from_raw_parts(reply.data().clone(), 0).unwrap_err();
        assert_eq!(error, Error::MissingField);
    }

    #[test]
    fn body_padding() {
        let m = Message::method_call("/org/zbus/Test", "Ping")
            .build(&"Pong")
            .unwrap();
        let (_, header_len, _) = parser::parse(m.data()).unwrap();
        assert_ne!(
            header_len, m.inner.body_offset,
            "the header needs no padding"
        );

        let mut bytes = m.data().bytes().to_vec();
        bytes[header_len] = 7;
        let data = Data::new(bytes, m.data().context());
        let error = Message::from_raw_parts(data, 0).unwrap_err();
        assert_eq!(error, Error::PaddingNot0(7));

        // Bytes that end with the header, without the padding after it.
        let bytes = m.data().bytes()[..header_len].to_vec();
        let data = Data::new(bytes, m.data().context());
        let error = Message::from_raw_parts(data, 0).unwrap_err();
        assert_eq!(error, Error::OutOfBounds);
    }

    #[cfg(unix)]
    #[test]
    fn missing_fds() {
        let stdout = std::io::stdout();
        let m = Message::method_call("/org/zbus/Test", "Ping")
            .build(&(Fd::from(&stdout), Fd::from(&stdout)))
            .unwrap();
        let fds = m
            .data()
            .fds()
            .iter()
            .map(|fd| fd.try_clone().unwrap())
            .collect::<Vec<_>>();
        let bytes = m.data().bytes().to_vec();
        let data = Data::new_fds(bytes.clone(), m.data().context(), fds);
        Message::from_raw_parts(data, 0).unwrap();

        let fds = vec![m.data().fds()[0].try_clone().unwrap()];
        let data = Data::new_fds(bytes, m.data().context(), fds);
        let error = Message::from_raw_parts(data, 0).unwrap_err();
        assert!(matches!(error, Error::MissingParameter(_)), "{error:?}");
    }

    /// A message made of the bytes of another is the same message, in either byte order. Bytes
    /// that end before or after where the header says that the message ends are an error.
    #[test]
    fn from_parts() {
        for endian in [Endian::Little, Endian::Big] {
            let msg = Message::method_call("/org/zbus/Test", "Test")
                .interface("org.zbus.Test")
                .endian(endian)
                .build(&(7u32, "seven"))
                .unwrap();
            let bytes = msg.data().to_vec();

            let copy = Message::from_parts(
                bytes.clone(),
                #[cfg(unix)]
                &mut vec![],
            )
            .unwrap();
            assert_eq!(copy.data().bytes(), msg.data().bytes());
            assert_eq!(copy.data().context().endian(), endian);
            assert_eq!(
                format!("{:?}", copy.header()),
                format!("{:?}", msg.header())
            );
            let body: (u32, String) = copy.body().deserialize().unwrap();
            assert_eq!(body, (7, "seven".to_string()));
            assert_eq!(copy.recv_position(), Sequence::default());

            // Too few bytes for a primary header, and for the whole message, and too many.
            for (bytes, expected) in [
                (bytes[..10].to_vec(), Error::OutOfBounds),
                (bytes[..bytes.len() - 1].to_vec(), Error::OutOfBounds),
                ([&bytes[..], &[0]].concat(), Error::ExcessData),
            ] {
                let error = Message::from_parts(
                    bytes,
                    #[cfg(unix)]
                    &mut vec![],
                )
                .unwrap_err();

                assert_eq!(error, expected);
            }
        }
    }

    /// Making a message of its bytes fails if they exceed the 128 MiB that the specification allows
    /// a message, even where they aren't checked to end where the header says.
    #[test]
    fn from_bytes_longer_than_the_specification_allows() {
        let msg = Message::method_call("/", "Test").build(&()).unwrap();
        // Zeros past the message, which the allocator hands over without writing them.
        let mut bytes = vec![0; MAX_MESSAGE_SIZE + 1];
        bytes[..msg.data().len()].copy_from_slice(msg.data().bytes());
        let data = Data::new(bytes, msg.data().context());

        // SAFETY: Nothing in it is unsafe.
        #[allow(deprecated)]
        let error = unsafe { Message::from_bytes(data) }.unwrap_err();
        assert_eq!(error, Error::ExcessData);
    }

    /// A message made of bytes takes as many of the first file descriptors as its header counts,
    /// and leaves the others for the messages after it. A message whose header counts more than
    /// there are, or that is invalid, is an error that takes none of them.
    #[cfg(unix)]
    #[test]
    fn from_parts_with_fds() {
        let stdout = std::io::stdout();
        let fd = || Fd::from(&stdout);
        let msgs = [
            Message::method_call("/", "Two")
                .build(&(fd(), fd()))
                .unwrap(),
            Message::method_call("/", "None").build(&()).unwrap(),
            Message::method_call("/", "One").build(&fd()).unwrap(),
        ];
        // The descriptors of the three messages, and one more for a message after them.
        let mut fds: Vec<OwnedFd> = (0..4).map(|_| std::io::pipe().unwrap().0.into()).collect();
        let raw: Vec<_> = fds.iter().map(AsRawFd::as_raw_fd).collect();

        for (msg, expected) in msgs.iter().zip([&raw[..2], &[], &raw[2..3]]) {
            let copy = Message::from_parts(msg.data().to_vec(), &mut fds).unwrap();

            let taken: Vec<_> = copy
                .data()
                .fds()
                .iter()
                .map(|fd| fd.as_fd().as_raw_fd())
                .collect();
            assert_eq!(taken, expected);
        }
        let left: Vec<_> = fds.iter().map(AsRawFd::as_raw_fd).collect();
        assert_eq!(left, &raw[3..]);

        // A message that counts two descriptors, of which one is there, and one that counts the
        // one that is there, but whose protocol version doesn't exist.
        let mut invalid = msgs[2].data().to_vec();
        invalid[3] = 2;
        for bytes in [msgs[0].data().to_vec(), invalid] {
            let error = Message::from_parts(bytes, &mut fds).unwrap_err();

            assert!(
                matches!(error, Error::MissingParameter(_) | Error::InvalidField),
                "{error:?}"
            );
            assert_eq!(fds.len(), 1, "a descriptor was taken");
        }
    }

    /// Bytes that don't start with a valid message are an error.
    #[test]
    fn from_parts_invalid() {
        let msg = Message::method_call("/", "Test").build(&()).unwrap();
        // An unknown endian signature, and a protocol version that doesn't exist.
        for (at, byte, expected) in [
            (0, b'x', Error::IncorrectEndian),
            (3, 2, Error::InvalidField),
        ] {
            let mut bytes = msg.data().to_vec();
            bytes[at] = byte;

            let error = Message::from_parts(
                bytes,
                #[cfg(unix)]
                &mut vec![],
            )
            .unwrap_err();

            assert_eq!(error, expected);
        }

        // A method call with nothing but its path, and one whose path holds an array of 4 bytes.
        for (field, expected) in [
            (
                &b"\x01\x01o\x00\x01\x00\x00\x00/\x00"[..],
                Error::MissingField,
            ),
            (
                &b"\x01\x02ay\x00\x00\x00\x00\x04\x00\x00\x00abcd"[..],
                Error::InvalidField,
            ),
        ] {
            let mut bytes = vec![b'l', 1, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0];
            bytes.extend_from_slice(&(field.len() as u32).to_le_bytes());
            bytes.extend_from_slice(field);
            // The empty body starts on an 8-byte boundary.
            bytes.resize(bytes.len().next_multiple_of(8), 0);

            let error = Message::from_parts(
                bytes,
                #[cfg(unix)]
                &mut vec![],
            )
            .unwrap_err();

            assert_eq!(error, expected);
        }
    }

    /// A body is sent as the values that it holds, one after the other, and read back with the
    /// signature of what it was built from: a structure that is the whole body is its fields, but
    /// a body of one structure stays one.
    #[test]
    fn body_signatures() {
        use crate::signature;

        let su = signature!("(su)");
        let one_structure = Signature::structure([su.clone()]);
        let cases = [
            (with_body(&()), "", Signature::Unit),
            (with_body(&"a"), "s", Signature::Str),
            // A single value in a tuple is the value alone.
            (with_body(&("a",)), "s", Signature::Str),
            (with_body(&("a", 7u32)), "su", su.clone()),
            (with_body(&pair()), "su", su.clone()),
            (with_body(&(pair(),)), "(su)", one_structure.clone()),
            (
                with_body(&((pair(),),)),
                "((su))",
                Signature::structure([Signature::structure([su.clone()])]),
            ),
            (with_body(&Wrapper { pair: pair() }), "(su)", one_structure),
        ];

        for (msg, sent, reported) in cases {
            assert_eq!(sent_signature(&msg), sent);
            assert_eq!(msg.body().signature(), &reported, "{sent}");
            assert_eq!(msg.header().signature(), &reported, "{sent}");
        }
    }

    /// A body of one structure has the bytes of a body of its fields: only the signature tells
    /// them apart.
    #[test]
    fn one_structure_and_its_fields_have_the_same_bytes() {
        let one = with_body(&(pair(),));
        let fields = with_body(&pair());

        assert_eq!(one.body().data().bytes(), fields.body().data().bytes());
    }

    /// A received body of one structure, `(su)`, is told from one of its fields, `su`, and either
    /// deserializes into the structure, or into its fields, as a peer's body may have either.
    #[test]
    fn received_body_of_one_structure() {
        let su = crate::signature!("(su)");

        for (signature, reported, fields) in [
            (&b"(su)"[..], Signature::structure([su.clone()]), 1),
            (b"su", su, 2),
        ] {
            let msg = received(signature, &[1, 0, 0, 0, b'a', 0, 0, 0, 7, 0, 0, 0]);
            let body = msg.body();
            let name = String::from_utf8_lossy(signature);

            assert_eq!(body.signature(), &reported, "{name}");
            let structure: crate::Structure<'_> = body.deserialize().unwrap();
            assert_eq!(structure.fields().len(), fields, "{name}");
            assert_eq!(body.deserialize::<Pair>().unwrap(), pair(), "{name}");
            assert_eq!(body.deserialize::<(Pair,)>().unwrap(), (pair(),), "{name}");
            let (s, u) = body.deserialize::<(String, u32)>().unwrap();
            assert_eq!((s.as_str(), u), ("a", 7), "{name}");
            let crate::DynamicTuple((s, u)) = body
                .deserialize::<crate::DynamicTuple<(String, u32)>>()
                .unwrap();
            assert_eq!((s.as_str(), u), ("a", 7), "{name}");
        }
    }

    /// The fields of a structure keep their signatures, of which a structure of one field isn't
    /// that field's, as their alignments differ, whether in a body or not.
    #[test]
    fn nested_structures_keep_their_signatures() {
        use crate::wire::{DynamicTuple, LE, serialized::Context, to_bytes};

        let msg = with_body(&((7u32,), (9u32,)));
        let msg = received(sent_signature(&msg).as_bytes(), msg.body().data().bytes());
        assert!(
            msg.body()
                .deserialize::<DynamicTuple<(u32, u32)>>()
                .is_err()
        );
        let DynamicTuple(fields) = msg
            .body()
            .deserialize::<DynamicTuple<((u32,), (u32,))>>()
            .unwrap();
        assert_eq!(fields, ((7,), (9,)));

        let data = to_bytes(Context::new(LE, 4), &(7u32,)).unwrap();
        assert!(
            data.deserialize_for_dynamic_signature::<_, u32>("(u)")
                .is_err()
        );

        // A body of a single value still deserializes into a structure of the value alone.
        let msg = with_body(&7u32);
        assert_eq!(msg.body().deserialize::<(u32,)>().unwrap(), (7,));
    }

    /// The structure of a body's arguments isn't a container on the wire: a body of the deepest
    /// structure that a signature can hold, alone or after another argument, deserializes as
    /// [`Body::validate`] takes it.
    #[test]
    fn deepest_structures_in_a_body() {
        let deepest = [vec![b'('; 32], vec![b'u'], vec![b')'; 32]].concat();

        for (signature, body) in [
            (deepest.clone(), &[7, 0, 0, 0][..]),
            (
                [&b"s"[..], &deepest].concat(),
                &[1, 0, 0, 0, b'a', 0, 0, 0, 7, 0, 0, 0],
            ),
        ] {
            let msg = received(&signature, body);
            let body = msg.body();
            let name = String::from_utf8_lossy(&signature);

            body.validate().unwrap();
            body.deserialize::<crate::Structure<'_>>()
                .unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    /// A body of one structure that deserializes into the structure's type, without the
    /// arguments around it, is in as many containers as [`Body::validate`] counts: a structure can
    /// contain at most 63 nested variants.
    #[test]
    fn deepest_variants_in_a_body_of_one_structure() {
        for (variants, valid) in [(63, true), (64, false)] {
            let mut body = [1, b'v', 0].repeat(variants - 1);
            body.extend([1, b'u', 0]);
            body.resize(body.len().next_multiple_of(4), 0);
            body.extend(7u32.to_le_bytes());
            let msg = received(b"(v)", &body);
            let body = msg.body();

            assert_eq!(body.validate().is_ok(), valid, "{variants}");
            let typed = body.deserialize::<(crate::Variant<'_>,)>();
            assert_eq!(typed.is_ok(), valid, "{variants}: {typed:?}");
            let structure = body.deserialize::<crate::Structure<'_>>();
            assert_eq!(structure.is_ok(), valid, "{variants}: {structure:?}");
        }
    }

    /// Two fields, as the body of a message or as a structure in it.
    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize, crate::Type)]
    struct Pair {
        s: String,
        u: u32,
    }

    /// A structure whose only field is a structure.
    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize, crate::Type)]
    struct Wrapper {
        pair: Pair,
    }

    fn pair() -> Pair {
        Pair {
            s: "a".into(),
            u: 7,
        }
    }

    /// The signature of the body of `msg` as its header carries it.
    fn sent_signature(msg: &Message) -> String {
        let bytes = msg.data().bytes();

        String::from_utf8(msg.quick_fields().signature_bytes(bytes).to_vec()).unwrap()
    }

    /// A message with `body`.
    fn with_body<B>(body: &B) -> Message
    where
        B: serde::Serialize + crate::wire::DynamicType,
    {
        Message::method_call("/", "m").build(body).unwrap()
    }

    /// A little-endian method call to `/` of member `m`, as received, with `body` under
    /// `signature`.
    fn received(signature: &[u8], body: &[u8]) -> Message {
        let mut fields = vec![1, 1, b'o', 0, 1, 0, 0, 0, b'/', 0, 0, 0, 0, 0, 0, 0];
        fields.extend([3, 1, b's', 0, 1, 0, 0, 0, b'm', 0, 0, 0, 0, 0, 0, 0]);
        fields.extend([8, 1, b'g', 0, u8::try_from(signature.len()).unwrap()]);
        fields.extend(signature);
        fields.push(0);

        let mut bytes = vec![b'l', 1, 0, 1];
        bytes.extend(u32::try_from(body.len()).unwrap().to_le_bytes());
        bytes.extend([1, 0, 0, 0]);
        bytes.extend(u32::try_from(fields.len()).unwrap().to_le_bytes());
        bytes.extend(&fields);
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        bytes.extend(body);

        Message::from_parts(
            bytes,
            #[cfg(unix)]
            &mut vec![],
        )
        .unwrap()
    }
}
