//! D-Bus Message.
use std::{borrow::Cow, fmt, sync::Arc};

use zbus_names::{ErrorName, InterfaceName, MemberName};
use zvariant::{Endian, serialized};

use crate::{Error, Result, utils::padding_for_8_bytes, zvariant::ObjectPath};

mod builder;
pub use builder::Builder;

mod field_code;
pub(crate) use field_code::FieldCode;

mod fields;
pub(crate) use fields::{Fields, QuickFields};

mod body;
pub use body::Body;

pub(crate) mod header;
use header::MIN_MESSAGE_SIZE;
pub use header::{EndianSig, Flags, Header, NATIVE_ENDIAN_SIG, PrimaryHeader, Type};

/// A position in the stream of [`Message`] objects received by a single [`zbus::Connection`].
///
/// Note: the relative ordering of values obtained from distinct [`zbus::Connection`] objects is
/// not specified; only sequence numbers originating from the same connection should be compared.
#[derive(Debug, Default, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
pub struct Sequence {
    recv_seq: u64,
}

impl Sequence {
    /// A sequence number that is higher than any other; used by errors that terminate a stream.
    pub(crate) const LAST: Self = Self { recv_seq: u64::MAX };

    /// The position of the message number `recv_seq` of those that a connection received.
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
/// and hence use the API provided by [`crate::connection::Connection::call_method`], even when
/// using the low-level API.
///
/// **Note**: The message owns the received FDs and will close them when dropped. You can
/// deserialize the body (that you get using [`Message::body`]) to [`zvariant::OwnedFd`] if you want
/// to keep the FDs around after the containing message is dropped.
#[derive(Clone)]
pub struct Message {
    pub(super) inner: Arc<Inner>,
}

#[derive(Clone)]
pub(super) struct Inner {
    pub(crate) primary_header: PrimaryHeader,
    pub(crate) quick_fields: std::sync::OnceLock<QuickFields>,
    pub(crate) bytes: serialized::Data<'static, 'static>,
    pub(crate) body_offset: usize,
    pub(crate) recv_seq: Sequence,
}

impl Message {
    /// Create a builder for a message of type [`Type::MethodCall`].
    pub fn method_call<'b, 'p: 'b, 'm: 'b, P, M>(path: P, method_name: M) -> Result<Builder<'b>>
    where
        P: TryInto<ObjectPath<'p>>,
        M: TryInto<MemberName<'m>>,
        P::Error: Into<Error>,
        M::Error: Into<Error>,
    {
        Builder::new(Type::MethodCall)
            .path(path)?
            .member(method_name)
    }

    /// Create a builder for a message of type [`Type::Signal`].
    pub fn signal<'b, 'p: 'b, 'i: 'b, 'm: 'b, P, I, M>(
        path: P,
        iface: I,
        signal_name: M,
    ) -> Result<Builder<'b>>
    where
        P: TryInto<ObjectPath<'p>>,
        I: TryInto<InterfaceName<'i>>,
        M: TryInto<MemberName<'m>>,
        P::Error: Into<Error>,
        I::Error: Into<Error>,
        M::Error: Into<Error>,
    {
        Builder::new(Type::Signal)
            .path(path)?
            .interface(iface)?
            .member(signal_name)
    }

    /// Create a builder for a message of type [`Type::MethodReturn`].
    pub fn method_return(reply_to: &Header<'_>) -> Result<Builder<'static>> {
        Builder::new(Type::MethodReturn).reply_to(reply_to)
    }

    /// Create a builder for a message of type [`Type::Error`].
    pub fn error<'b, 'e: 'b, E>(reply_to: &Header<'_>, name: E) -> Result<Builder<'b>>
    where
        E: TryInto<ErrorName<'e>>,
        E::Error: Into<Error>,
    {
        Builder::new(Type::Error)
            .reply_to(reply_to)?
            .error_name(name)
    }

    /// Create a message from bytes.
    ///
    /// **Note:** Since the message is not constructed by zbus, the receive sequence,
    /// which can be acquired from [`Message::recv_position`], is not applicable and hence set
    /// to `0`.
    ///
    /// # Safety
    ///
    /// This method is unsafe as bytes may have an invalid encoding.
    pub unsafe fn from_bytes(bytes: serialized::Data<'static, 'static>) -> Result<Self> {
        Self::from_raw_parts(bytes, 0)
    }

    /// Create a message from its full contents.
    pub(crate) fn from_raw_parts(
        bytes: serialized::Data<'static, 'static>,
        recv_seq: u64,
    ) -> Result<Self> {
        if bytes.len() < MIN_MESSAGE_SIZE {
            return Err(Error::InvalidField);
        }
        let endian = Endian::from(EndianSig::try_from(bytes[0])?);
        if endian != bytes.context().endian() {
            return Err(Error::IncorrectEndian);
        }

        let (primary_header, fields_len) = PrimaryHeader::read_from_data(&bytes)?;
        let quick_fields = QuickFields::read(&bytes, fields_len)?.into();
        let header_len = MIN_MESSAGE_SIZE + fields_len as usize;
        let body_offset = header_len + padding_for_8_bytes(header_len);
        if body_offset > bytes.len() {
            return Err(Error::InvalidField);
        }

        Ok(Self {
            inner: Arc::new(Inner {
                primary_header,
                quick_fields,
                bytes,
                body_offset,
                recv_seq: Sequence { recv_seq },
            }),
        })
    }

    /// The message, at position `recv_seq` of those that a connection received.
    ///
    /// The position is set on the message itself, unless a clone of it is held elsewhere, such as
    /// by the sender of one that came over a channel. That clone keeps its own position. The
    /// message is then a new one. It shares the bytes and the file descriptors of this one. A
    /// message that is at the position already stays as it is.
    pub(crate) fn at_position(mut self, recv_seq: u64) -> Self {
        let recv_seq = Sequence { recv_seq };
        if self.inner.recv_seq != recv_seq {
            Arc::make_mut(&mut self.inner).recv_seq = recv_seq;
        }

        self
    }

    pub fn primary_header(&self) -> &PrimaryHeader {
        &self.inner.primary_header
    }

    /// The message header.
    pub fn header(&self) -> Header<'_> {
        let quick_fields = self.quick_fields();
        let fields = Fields {
            path: quick_fields.path(self),
            interface: quick_fields.interface(self),
            member: quick_fields.member(self),
            error_name: quick_fields.error_name(self),
            reply_serial: quick_fields.reply_serial(),
            destination: quick_fields.destination(self),
            sender: quick_fields.sender(self),
            signature: Cow::Borrowed(quick_fields.signature()),
            unix_fds: quick_fields.unix_fds(),
        };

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
    /// let message = Message::method_call("/", "ping")?
    ///     .destination("zbus.test")?
    ///     .interface("zbus.test")?
    ///     .build(&send_body)?;
    /// let header = message.header();
    /// let body = message.body();
    /// let body: zbus::zvariant::Structure = body.deserialize()?;
    /// let fields = body.fields();
    /// assert!(matches!(fields[0], zvariant::Value::I32(7)));
    /// assert!(matches!(fields[1], zvariant::Value::Structure(_)));
    /// assert!(matches!(fields[2], zvariant::Value::Array(_)));
    ///
    /// let reply_body = Message::method_return(&header)?.build(&body)?.body();
    /// let reply_value : (i32, (i32, &str), Vec<String>) = reply_body.deserialize()?;
    ///
    /// assert_eq!(reply_value.0, 7);
    /// assert_eq!(reply_value.2.len(), 1);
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
    /// useful ordering for messages that were produced by the same [`zbus::Connection`].
    ///
    /// This is completely unrelated to the serial number on the message, which is set by the peer
    /// and might not be ordered at all.
    pub fn recv_position(&self) -> Sequence {
        self.inner.recv_seq
    }

    fn quick_fields(&self) -> &QuickFields {
        self.inner.quick_fields.get_or_init(|| {
            let bytes = &self.inner.bytes;
            // SAFETY: We ensure that by the time `quick_fields` is called, the header has already
            // been checked.
            let (_, fields_len) = PrimaryHeader::read_from_data(bytes).unwrap();

            QuickFields::read(bytes, fields_len).unwrap()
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
            zvariant::Signature::Unit => (),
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
                let msg = body.deserialize_unchecked::<&str>();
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
    use std::os::fd::{AsFd, AsRawFd};
    use std::{collections::HashMap, sync::Arc};
    use test_log::test;
    #[cfg(unix)]
    use zvariant::Fd;
    use zvariant::{
        Endian, ObjectPath, Signature, Value,
        serialized::{Context, Data},
        to_bytes,
    };

    use super::{EndianSig, Header, Message, Sequence, Type};
    use crate::Error;

    /// A message that nothing else holds gets its position in place. One that is held elsewhere
    /// becomes a new message, and the other one keeps its position. One that is at the position
    /// already isn't copied.
    #[test]
    fn at_position() {
        let msg = Message::method_call("/", "Test").unwrap();
        let msg = msg.build(&()).unwrap();
        let msg = {
            let held = msg.clone();

            let msg = msg.at_position(0);
            assert!(Arc::ptr_eq(&msg.inner, &held.inner));

            let msg = msg.at_position(1);
            assert_eq!(msg.recv_position(), Sequence { recv_seq: 1 });
            assert_eq!(held.recv_position(), Sequence::default());
            assert!(!Arc::ptr_eq(&msg.inner, &held.inner));
            assert_eq!(msg.data()[..], held.data()[..]);

            msg
        };

        let inner = Arc::as_ptr(&msg.inner);
        let msg = msg.at_position(2);
        assert_eq!(msg.recv_position(), Sequence { recv_seq: 2 });
        assert_eq!(Arc::as_ptr(&msg.inner), inner, "the message was copied");
    }

    #[test]
    fn test() {
        #[cfg(unix)]
        let stdout = std::io::stdout();
        let m = Message::method_call("/", "do")
            .unwrap()
            .sender(":1.72")
            .unwrap()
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
        assert!(matches!(
            body.unwrap_err(),
            Error::Variant(zvariant::Error::SignatureMismatch { .. })
        ));

        assert_eq!(m.to_string(), "Method call do from :1.72");
        let r = Message::method_return(&m.header())
            .unwrap()
            .build(&("all fine!"))
            .unwrap();
        assert_eq!(r.to_string(), "Method return");
        let e = Message::error(&m.header(), "org.freedesktop.zbus.Error")
            .unwrap()
            .build(&("kaboom!", 32))
            .unwrap();
        assert_eq!(e.to_string(), "Error org.freedesktop.zbus.Error: kaboom!");
    }

    #[test]
    fn unknown_header_fields() {
        // Fields with unknown codes are ignored, whatever their values, and the known fields around
        // them are read.
        let path = Value::from(ObjectPath::from_static_str_unchecked("/"));
        let member = Value::from("Ping");
        let signature = Value::from(Signature::U32);
        for value in [
            Value::from("a"),
            Value::from(Signature::U32),
            Value::from(vec![(1u8, 2u64)]),
            Value::from(HashMap::from([("a", 1u16)])),
            Value::from((1u8, true, Value::Value(Box::new(Value::from(2i64))))),
        ] {
            for endian in [Endian::Little, Endian::Big] {
                let ctxt = Context::new_dbus(endian, 0);
                let fields = [
                    (10u8, &value),
                    (1, &path),
                    (255, &value),
                    (3, &member),
                    (8, &signature),
                    (10, &value),
                ];
                let endian_sig = EndianSig::from(endian);
                let header = (
                    endian_sig,
                    Type::MethodCall,
                    0u8,
                    1u8,
                    4u32,
                    1u32,
                    &fields[..],
                );
                let bytes = to_bytes(ctxt, &header).unwrap();
                let (header, _) = bytes.deserialize::<Header<'_>>().unwrap();
                assert_eq!(header.member().unwrap(), "Ping", "{value:?}");

                let mut bytes = bytes.to_vec();
                bytes.resize(bytes.len().next_multiple_of(8), 0);
                bytes.extend([7; 4]);
                let msg = Message::from_raw_parts(Data::new(bytes, ctxt), 0).unwrap();
                assert_eq!(msg.header().path().unwrap(), "/", "{value:?}");
                assert_eq!(msg.header().member().unwrap(), "Ping", "{value:?}");
                assert_eq!(msg.body().deserialize::<u32>().unwrap(), 0x07070707);
            }
        }
    }

    #[test]
    fn handles_in_unknown_header_fields() {
        // A bus may forward a handle without its file descriptor. On non-Unix targets, zvariant has
        // no handle type.
        for field in [
            &[10, 1, b'h', 0, 7, 0, 0, 0][..],
            &[10, 2, b'a', b'h', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[10, 4, b'(', b'y', b'h', b')', 0, 0, 7, 0, 0, 0, 7, 0, 0, 0],
        ] {
            let member = [&[3, 1, b's', 0, 4, 0, 0, 0], &b"Ping\0"[..]].concat();
            let bytes = method_call(&[field, &member].concat());
            let msg = Message::from_raw_parts(bytes, 0).unwrap();
            assert_eq!(msg.header().member().unwrap(), "Ping", "{field:?}");
        }
    }

    /// Off Unix, file descriptors in a body are read as the `u32`s that they are in the bytes of
    /// the message.
    #[cfg(not(unix))]
    #[test]
    fn file_descriptors_in_a_body() {
        let mut bytes = method_call(&[8, 1, b'g', 0, 2, b'a', b'h', 0]).to_vec();
        let body = [4, 0, 0, 0, 7, 0, 0, 0];
        bytes[4] = body.len() as u8;
        bytes.extend(body);
        let data = Data::new(bytes, Context::new_dbus(Endian::Little, 0));
        let msg = Message::from_raw_parts(data, 0).unwrap();

        assert_eq!(msg.header().signature(), "au");
        assert_eq!(msg.body().signature(), "au");
        assert_eq!(msg.body().deserialize::<Vec<u32>>().unwrap(), [7]);
    }

    #[test]
    fn nesting_in_unknown_header_fields() {
        // A value can be in 64 containers, 2 of which are the array of the fields and the structure
        // of the field.
        for (variants, valid) in [(62, true), (63, false), (10_000, false)] {
            let mut field = vec![10];
            field.extend([1, b'v', 0].repeat(variants - 1));
            field.extend([1, b'y', 0, 7]);
            let msg = Message::from_raw_parts(method_call(&field), 0);
            assert_eq!(msg.is_ok(), valid, "{variants}");
        }

        // The most nested arrays and structures that a signature can have.
        let signature = ["a".repeat(32), "(".repeat(32), "y".into(), ")".repeat(32)].concat();
        let mut field = vec![10, 97];
        field.extend(signature.as_bytes());
        field.extend([0; 5]);
        Message::from_raw_parts(method_call(&field), 0).unwrap();
    }

    /// A field with an unknown code is ignored even if the type of its value has more nested arrays
    /// than the specification allows. The field after it is read. Not every bus counts the arrays
    /// in a type the same way.
    #[test]
    fn arrays_nested_too_deep_in_unknown_header_fields() {
        // An array of an empty array.
        let array = [4, 0, 0, 0, 0, 0, 0, 0];
        for (signature, value) in [
            ([&[b'a'; 33][..], b"y"].concat(), &array[..]),
            // As many as a signature has room for.
            ([&[b'a'; 254][..], b"y"].concat(), &array),
            // The first field of a structure in an array, and one of a structure between others.
            ([&b"a("[..], &[b'a'; 32], b"y)"].concat(), &[0; 8]),
            (
                [&b"(ut"[..], &[b'a'; 33], b"(yv)u)"].concat(),
                &[
                    7, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, //
                    4, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0,
                ],
            ),
        ] {
            let mut fields = vec![10, signature.len().try_into().unwrap()];
            fields.extend(&signature);
            fields.push(0);
            let alignment = if signature[0] == b'(' { 8 } else { 4 };
            fields.resize(fields.len().next_multiple_of(alignment), 0);
            fields.extend(value);
            fields.resize(fields.len().next_multiple_of(8), 0);
            fields.extend([3, 1, b's', 0, 4, 0, 0, 0]);
            fields.extend(b"Ping\0");

            let msg = Message::from_raw_parts(method_call(&fields), 0).unwrap();
            assert_eq!(msg.header().member().unwrap(), "Ping", "{signature:?}");
        }
    }

    #[test]
    fn invalid_header_fields() {
        for field in [
            // Values of no type, of an invalid one, and of a type that only GVariant has.
            &[10, 0, 0][..],
            &[10, 1, b'(', 0, 0, 0, 0, 0],
            &[10, 2, b'm', b'y', 0, 7],
            // An array whose elements are of no known type. So there's no telling their padding.
            &[10, 2, b'a', b'z', 0, 0, 0, 0, 0, 0, 0, 0],
            // Two values in a variant.
            &[10, 2, b'u', b'u', 0, 0, 0, 0, 7, 0, 0, 0, 7, 0, 0, 0],
            // A signature without the 0 that ends it, and padding that isn't 0.
            &[10, 1, b'y', b'y', 7],
            &[10, 1, b't', 0, 0, 0, 0, 1, 7, 0, 0, 0, 0, 0, 0, 0],
            // Values that run past the end of the fields, the last of them of a known field.
            &[10],
            &[10, 1, b's', 0, 2, 0, 0, 0, b'a', b'b'],
            &[10, 2, b'a', b'y', 0, 0, 0, 0, 2, 0, 0, 0, 7],
            &[3, 1, b's', 0, 2, 0, 0, 0, b'a', b'b'],
        ] {
            let msg = Message::from_raw_parts(method_call(field), 0);
            assert!(msg.is_err(), "{field:?}");
        }
    }

    #[test]
    fn values_of_known_header_fields() {
        // The code and the type of each field with a string, a value that's valid for it, and two
        // that aren't.
        for (code, ty, valid, invalid) in [
            (1, b'o', "/org/zbus", ["org/zbus", "/org/"]),
            (2, b's', "org.zbus.Test", ["Test", "org.zbus.1"]),
            (3, b's', "Ping", ["", "org.zbus.Ping"]),
            (4, b's', "org.zbus.Error", ["Error", "org..Error"]),
            (6, b's', "org.zbus.Test", ["Test", ":1"]),
            (7, b's', ":1.72", ["org.zbus.Test", ""]),
        ] {
            let parse = |ty, value: &str| {
                let mut field = vec![code, 1, ty, 0];
                field.extend((value.len() as u32).to_le_bytes());
                field.extend(value.as_bytes());
                field.push(0);

                Message::from_raw_parts(method_call(&field), 0)
            };

            assert!(parse(ty, valid).is_ok(), "{code}");
            for value in invalid {
                assert!(parse(ty, value).is_err(), "{code}: {value}");
            }
            // The same value, but of the other type.
            let other = if ty == b's' { b'o' } else { b's' };
            assert!(parse(other, valid).is_err(), "{code}");
        }

        // A serial number and a number of FDs. The former can't be 0, but the latter can.
        for (code, value, valid) in [(5, 1, true), (5, 0, false), (9, 0, true)] {
            for (ty, valid) in [(b'u', valid), (b'i', false)] {
                let msg = method_call(&[code, 1, ty, 0, value, 0, 0, 0]);
                assert_eq!(Message::from_raw_parts(msg, 0).is_ok(), valid, "{code}");
            }
        }
    }

    #[test]
    fn invalid_header_field_code() {
        // A field with the code of a member name, and the same one with code 0, which is invalid.
        for (code, valid) in [(3, true), (0, false)] {
            let bytes = method_call(&[code, 1, b's', 0, 1, 0, 0, 0, b'a', 0]);
            assert_eq!(bytes.deserialize::<Header<'_>>().is_ok(), valid);
            assert_eq!(Message::from_raw_parts(bytes, 0).is_ok(), valid);
        }
    }

    #[test]
    fn incomplete_headers() {
        let msg = method_call(&[3, 1, b's', 0, 1, 0, 0, 0, b'a', 0]);
        assert!(msg.len() > 26);
        // The header ends with the padding that comes before the body, even if there's no body.
        for len in 0..msg.len() {
            let data = Data::new(msg[..len].to_vec(), msg.context());
            Message::from_raw_parts(data, 0).unwrap_err();
        }
    }

    /// Build a little-endian method call from the encoded header fields.
    fn method_call(fields: &[u8]) -> Data<'static, 'static> {
        let mut bytes = vec![b'l', 1, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0];
        bytes.extend((fields.len() as u32).to_le_bytes());
        bytes.extend(fields);
        bytes.resize(bytes.len().next_multiple_of(8), 0);

        Data::new(bytes, Context::new_dbus(Endian::Little, 0))
    }
}
