use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{Error, SeqAccess, Unexpected, Visitor},
    ser::{SerializeSeq, SerializeStruct},
};
use std::{borrow::Cow, num::NonZeroU32};
use winnow::{
    LocatingSlice, Parser,
    binary::length_take,
    combinator::{repeat, terminated},
    error::EmptyError,
    stream::{Location, Stream},
    token::{any, take},
};
use zbus_names::{BusName, ErrorName, InterfaceName, MemberName, UniqueName};
use zvariant::{Endian, ObjectPath, Signature, Type, Value, as_value, serialized};

use crate::{
    message::{FieldCode, Message, header::MIN_MESSAGE_SIZE},
    utils::padding_for_n_bytes,
};

/// A collection of [`Field`] instances.
///
/// [`Field`]: enum.Field.html
#[derive(Debug, Default, Clone, Type)]
#[zvariant(signature = "a(yv)")]
pub(crate) struct Fields<'f> {
    pub path: Option<ObjectPath<'f>>,
    pub interface: Option<InterfaceName<'f>>,
    pub member: Option<MemberName<'f>>,
    pub error_name: Option<ErrorName<'f>>,
    pub reply_serial: Option<NonZeroU32>,
    pub destination: Option<BusName<'f>>,
    pub sender: Option<UniqueName<'f>>,
    pub signature: Cow<'f, Signature>,
    pub unix_fds: Option<u32>,
}

impl Fields<'_> {
    /// Create an empty collection of fields.
    pub fn new() -> Self {
        Self::default()
    }
}

impl Serialize for Fields<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut seq = serializer.serialize_seq(None)?;
        if let Some(path) = &self.path {
            seq.serialize_element(&(FieldCode::Path, Value::from(path)))?;
        }
        if let Some(interface) = &self.interface {
            seq.serialize_element(&(FieldCode::Interface, Value::from(interface.as_str())))?;
        }
        if let Some(member) = &self.member {
            seq.serialize_element(&(FieldCode::Member, Value::from(member.as_str())))?;
        }
        if let Some(error_name) = &self.error_name {
            seq.serialize_element(&(FieldCode::ErrorName, Value::from(error_name.as_str())))?;
        }
        if let Some(reply_serial) = self.reply_serial {
            seq.serialize_element(&(FieldCode::ReplySerial, Value::from(reply_serial.get())))?;
        }
        if let Some(destination) = &self.destination {
            seq.serialize_element(&(FieldCode::Destination, Value::from(destination.as_str())))?;
        }
        if let Some(sender) = &self.sender {
            seq.serialize_element(&(FieldCode::Sender, Value::from(sender.as_str())))?;
        }
        if !matches!(&*self.signature, Signature::Unit) {
            seq.serialize_element(&(FieldCode::Signature, SignatureSerializer(&self.signature)))?;
        }
        if let Some(unix_fds) = self.unix_fds {
            seq.serialize_element(&(FieldCode::UnixFDs, Value::from(unix_fds)))?;
        }
        seq.end()
    }
}

/// Our special serializer for [`Value::Signature`].
///
/// Normally `Value` would use the default serializer for `Signature`, which will include the `()`
/// for strucutures but for body signature, that's what what the D-Bus expects so we do the same as
/// `Value` here, except we serialize signature value as string w/o the `()`.
#[derive(Debug, Type)]
#[zvariant(signature = "v")]
struct SignatureSerializer<'a>(&'a Signature);

impl Serialize for SignatureSerializer<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut structure = serializer.serialize_struct("Variant", 2)?;

        structure.serialize_field("signature", &Signature::Signature)?;

        let signature_str = self.0.to_string_no_parens();
        structure.serialize_field("value", &signature_str)?;

        structure.end()
    }
}

impl<'de: 'f, 'f> Deserialize<'de> for Fields<'f> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_seq(FieldsVisitor)
    }
}

struct FieldsVisitor;

impl<'de> Visitor<'de> for FieldsVisitor {
    type Value = Fields<'de>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("D-Bus message header fields")
    }

    fn visit_seq<V>(self, mut visitor: V) -> Result<Fields<'de>, V::Error>
    where
        V: SeqAccess<'de>,
    {
        let mut fields = Fields::new();
        while let Some((code, value)) = visitor.next_element::<(FieldCode, Value<'de>)>()? {
            match code {
                FieldCode::Path => {
                    fields.path = Some(ObjectPath::try_from(value).map_err(V::Error::custom)?)
                }
                FieldCode::Interface => {
                    fields.interface =
                        Some(InterfaceName::try_from(value).map_err(V::Error::custom)?)
                }
                FieldCode::Member => {
                    fields.member = Some(MemberName::try_from(value).map_err(V::Error::custom)?)
                }
                FieldCode::ErrorName => {
                    fields.error_name = Some(ErrorName::try_from(value).map_err(V::Error::custom)?)
                }
                FieldCode::ReplySerial => {
                    let value = u32::try_from(value)
                        .map_err(V::Error::custom)
                        .and_then(|v| v.try_into().map_err(V::Error::custom))?;
                    fields.reply_serial = Some(value)
                }
                FieldCode::Destination => {
                    fields.destination = Some(BusName::try_from(value).map_err(V::Error::custom)?)
                }
                FieldCode::Sender => {
                    fields.sender = Some(UniqueName::try_from(value).map_err(V::Error::custom)?)
                }
                FieldCode::Signature => {
                    fields.signature =
                        Cow::Owned(Signature::try_from(value).map_err(V::Error::custom)?)
                }
                FieldCode::UnixFDs => {
                    fields.unix_fds = Some(u32::try_from(value).map_err(V::Error::custom)?)
                }
                FieldCode::Invalid => {
                    return Err(V::Error::invalid_value(
                        Unexpected::Unsigned(0),
                        &"the code of a header field",
                    ));
                }
                FieldCode::Unknown => (),
            }
        }

        Ok(fields)
    }
}

/// A byte range of a field in a Message, used in [`QuickFields`].
///
/// Some invalid encodings (end = 0) are used to indicate "not cached" and "not present".
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct FieldPos {
    start: u32,
    end: u32,
}

impl FieldPos {
    pub fn new_not_present() -> Self {
        Self { start: 1, end: 0 }
    }

    pub fn build(msg_buf: &[u8], field_buf: &str) -> Option<Self> {
        let buf_start = msg_buf.as_ptr() as usize;
        let field_start = field_buf.as_ptr() as usize;
        let offset = field_start.checked_sub(buf_start)?;
        if offset <= msg_buf.len() && offset + field_buf.len() <= msg_buf.len() {
            Some(Self {
                start: offset.try_into().ok()?,
                end: (offset + field_buf.len()).try_into().ok()?,
            })
        } else {
            None
        }
    }

    pub fn new<T>(msg_buf: &[u8], field: &T) -> Self
    where
        T: std::ops::Deref<Target = str>,
    {
        Self::build(msg_buf, field).unwrap_or_else(Self::new_not_present)
    }

    /// Reassemble a previously cached field.
    ///
    /// **NOTE**: The caller must ensure that the `msg_buff` is the same one `build` was called for.
    /// Otherwise, you'll get a panic.
    pub fn read<'m, T>(&self, msg_buf: &'m [u8]) -> Option<T>
    where
        T: TryFrom<&'m str>,
        T::Error: std::fmt::Debug,
    {
        match self {
            Self {
                start: 0..=1,
                end: 0,
            } => None,
            Self { start, end } => {
                let s = std::str::from_utf8(&msg_buf[(*start as usize)..(*end as usize)])
                    .expect("Invalid utf8 when reconstructing string");
                // We already check the fields during the construction of `Self`.
                T::try_from(s)
                    .map(Some)
                    .expect("Invalid field reconstruction")
            }
        }
    }
}

/// A cache of the Message header fields.
#[derive(Debug, Default, Clone)]
pub(crate) struct QuickFields {
    path: FieldPos,
    interface: FieldPos,
    member: FieldPos,
    error_name: FieldPos,
    reply_serial: Option<NonZeroU32>,
    destination: FieldPos,
    sender: FieldPos,
    signature: Signature,
    unix_fds: Option<u32>,
}

impl QuickFields {
    /// Read the header fields, which take `fields_len` bytes, of the message whose bytes are `msg`.
    ///
    /// Those with unknown codes are ignored, as the D-Bus specification requires.
    pub fn read(msg: &serialized::Data<'_, '_>, fields_len: u32) -> crate::Result<Self> {
        let end = MIN_MESSAGE_SIZE.saturating_add(fields_len as usize);
        if end > msg.len() {
            return Err(crate::Error::InvalidField);
        }

        let mut fields = Self::default();
        let mut pos = MIN_MESSAGE_SIZE;
        while pos < end {
            let field = msg.slice(pos..end);
            let ((code,), _) = field.deserialize()?;
            match code {
                FieldCode::Path => {
                    let path: ObjectPath<'_> = read_value(&field, &mut pos)?;
                    fields.path = FieldPos::new(msg, &path);
                }
                FieldCode::Interface => {
                    let name: &str = read_value(&field, &mut pos)?;
                    fields.interface = FieldPos::new(msg, &InterfaceName::try_from(name)?);
                }
                FieldCode::Member => {
                    let name: &str = read_value(&field, &mut pos)?;
                    fields.member = FieldPos::new(msg, &MemberName::try_from(name)?);
                }
                FieldCode::ErrorName => {
                    let name: &str = read_value(&field, &mut pos)?;
                    fields.error_name = FieldPos::new(msg, &ErrorName::try_from(name)?);
                }
                FieldCode::ReplySerial => {
                    let serial = NonZeroU32::new(read_value(&field, &mut pos)?);
                    fields.reply_serial = Some(serial.ok_or(crate::Error::InvalidSerial)?);
                }
                FieldCode::Destination => {
                    let name: &str = read_value(&field, &mut pos)?;
                    fields.destination = FieldPos::new(msg, &BusName::try_from(name)?);
                }
                FieldCode::Sender => {
                    let name: &str = read_value(&field, &mut pos)?;
                    fields.sender = FieldPos::new(msg, &UniqueName::try_from(name)?);
                }
                FieldCode::Signature => {
                    let SignatureStr(signature) = read_value(&field, &mut pos)?;
                    fields.signature = parse_signature(signature)?;
                }
                FieldCode::UnixFDs => fields.unix_fds = Some(read_value(&field, &mut pos)?),
                FieldCode::Invalid => return Err(crate::Error::InvalidField),
                FieldCode::Unknown => pos = skip_field(&msg.slice(..end), pos)?,
            }
        }
        // zvariant takes a string whose last byte, the 0 that ends it, is past the end of its
        // input.
        if pos > end {
            return Err(crate::Error::InvalidField);
        }

        Ok(fields)
    }

    /// Read only the header fields of the message in `msg` that are numbers: how many file
    /// descriptors the message has, and which message it replies to. The fields take `fields_len`
    /// bytes.
    ///
    /// The other fields are skipped. So this also reads the fields of an invalid message, whatever
    /// is wrong with the others. It only fails if the fields can't be told apart, or if one of the
    /// two is invalid.
    pub fn read_numbers(msg: &serialized::Data<'_, '_>, fields_len: u32) -> crate::Result<Self> {
        let end = MIN_MESSAGE_SIZE + fields_len as usize;
        let mut fields = Self::default();
        let mut pos = MIN_MESSAGE_SIZE;
        while pos < end {
            let field = msg.slice(pos..end);
            let ((code,), _) = field.deserialize()?;
            match code {
                FieldCode::ReplySerial => {
                    let serial = NonZeroU32::new(read_value(&field, &mut pos)?);
                    fields.reply_serial = Some(serial.ok_or(crate::Error::InvalidSerial)?);
                }
                FieldCode::UnixFDs => fields.unix_fds = Some(read_value(&field, &mut pos)?),
                _ => pos = skip_field(&msg.slice(..end), pos)?,
            }
        }

        Ok(fields)
    }

    pub fn path<'m>(&self, msg: &'m Message) -> Option<ObjectPath<'m>> {
        self.path.read(msg.data())
    }

    pub fn interface<'m>(&self, msg: &'m Message) -> Option<InterfaceName<'m>> {
        self.interface.read(msg.data())
    }

    pub fn member<'m>(&self, msg: &'m Message) -> Option<MemberName<'m>> {
        self.member.read(msg.data())
    }

    pub fn error_name<'m>(&self, msg: &'m Message) -> Option<ErrorName<'m>> {
        self.error_name.read(msg.data())
    }

    pub fn reply_serial(&self) -> Option<NonZeroU32> {
        self.reply_serial
    }

    pub fn destination<'m>(&self, msg: &'m Message) -> Option<BusName<'m>> {
        self.destination.read(msg.data())
    }

    pub fn sender<'m>(&self, msg: &'m Message) -> Option<UniqueName<'m>> {
        self.sender.read(msg.data())
    }

    pub fn signature(&self) -> &Signature {
        &self.signature
    }

    pub fn unix_fds(&self) -> Option<u32> {
        self.unix_fds
    }
}

/// Read the value of the field that `field` starts with. The value must be a `T`. This advances
/// `pos` past the field.
fn read_value<'f, T>(field: &'f serialized::Data<'_, '_>, pos: &mut usize) -> crate::Result<T>
where
    T: Deserialize<'f> + Type + 'f,
{
    let ((_, value), len) = field.deserialize::<(FieldCode, as_value::Deserialize<'_, T>)>()?;
    *pos += len;

    Ok(value.0)
}

/// A signature that is yet to be parsed.
#[derive(Deserialize, Type)]
#[zvariant(signature = "g")]
struct SignatureStr<'s>(&'s str);

/// Parse a signature in the header of a message.
///
/// Off Unix, zvariant has no type for a file descriptor. There, this puts the type `u32` in the
/// place of that type. The body of a message holds a file descriptor as a `u32`: its index among
/// those that came along with the message.
fn parse_signature(signature: &str) -> Result<Signature, zvariant::signature::Error> {
    #[cfg(not(unix))]
    let signature = signature.replace('h', "u");

    signature.parse()
}

/// Skip the field at `pos` in `header`, whatever the type of its value, and return where it ends.
///
/// The value isn't decoded, as zvariant fails to decode some of the values that a bus passes on,
/// such as a handle whose file descriptor doesn't come with the message.
fn skip_field(header: &serialized::Data<'_, '_>, pos: usize) -> crate::Result<usize> {
    let mut input = LocatingSlice::new(header.bytes());
    input.next_slice(pos);
    // The variant is in the array of the fields, and in the structure of its field.
    let variant = |input: &mut _| skip_variant(input, header.context().endian(), 2);

    (padding(8), any, variant)
        .parse_next(&mut input)
        .map(|_| input.current_token_start())
        .map_err(|_| crate::Error::InvalidField)
}

/// Skip a variant in `depth` containers: the signature of its value, then the value.
fn skip_variant(input: &mut Input<'_>, endian: Endian, depth: u8) -> Result<(), EmptyError> {
    let signature = terminated(length_take(any), 0).parse_next(input)?;

    match skip_value(input, signature, endian, depth + 1)? {
        [] => Ok(()),
        // The signature of a variant is that of a single type.
        _ => Err(EmptyError),
    }
}

/// Skip a value of the first complete type of `signature`, in `depth` containers. The result is the
/// rest of `signature`.
///
/// Nothing reads the value. So this only checks its padding and what tells where it ends. An array
/// is skipped as a whole, whatever the type of its elements. That type can have more nested arrays
/// than the specification allows.
fn skip_value<'s>(
    input: &mut Input<'_>,
    signature: &'s [u8],
    endian: Endian,
    depth: u8,
) -> Result<&'s [u8], EmptyError> {
    // A value can be in no more containers, which also keeps the recursion bounded.
    if depth > MAX_DEPTH {
        return Err(EmptyError);
    }
    let (&code, mut rest) = signature.split_first().ok_or(EmptyError)?;
    padding(alignment(code)).parse_next(input)?;
    let len = take(4usize).map(|len: &[u8]| endian.read_u32(len));

    match code {
        // The length of a string, or of a signature, doesn't count the 0 that ends it.
        b's' | b'o' => (length_take(len), any).void().parse_next(input)?,
        b'g' => (length_take(any), any).void().parse_next(input)?,
        b'v' => skip_variant(input, endian, depth)?,
        // The length of an array doesn't count the padding before its first element.
        b'a' => {
            let element_len = complete_type_len(rest)?;
            length_take(terminated(len, padding(alignment(rest[0]))))
                .void()
                .parse_next(input)?;
            rest = &rest[element_len..];
        }
        b'(' => {
            while !rest.starts_with(b")") {
                rest = skip_value(input, rest, endian, depth + 1)?;
            }
            rest = &rest[1..];
        }
        // The values of the other basic types are of a fixed size. That size is their alignment.
        code if is_basic(code) => take(alignment(code)).void().parse_next(input)?,
        _ => return Err(EmptyError),
    }

    Ok(rest)
}

/// The length of the first complete type of `signature`.
fn complete_type_len(signature: &[u8]) -> Result<usize, EmptyError> {
    match signature.first() {
        Some(b'a') => Ok(1 + complete_type_len(&signature[1..])?),
        Some(b'(' | b'{') => {
            let mut len = 1;
            while !matches!(signature.get(len), Some(b')' | b'}')) {
                len += complete_type_len(&signature[len..])?;
            }

            Ok(len + 1)
        }
        Some(&code) if is_basic(code) => Ok(1),
        _ => Err(EmptyError),
    }
}

/// Whether `code` is that of a basic type, or of a variant: a complete type of a single code.
fn is_basic(code: u8) -> bool {
    b"ybnqiuhxtdsogv".contains(&code)
}

/// The alignment of a value of the type whose code is `code`.
fn alignment(code: u8) -> usize {
    match code {
        b'y' | b'g' | b'v' => 1,
        b'n' | b'q' => 2,
        b'x' | b't' | b'd' | b'(' | b'{' => 8,
        _ => 4,
    }
}

/// Skip the padding up to the next multiple of `alignment`, counted from the start of the message.
/// All bytes of the padding must be 0.
fn padding<'i>(alignment: usize) -> impl Parser<Input<'i>, (), EmptyError> {
    move |input: &mut Input<'i>| {
        let len = padding_for_n_bytes(input.current_token_start(), alignment);

        repeat(len, 0).parse_next(input)
    }
}

/// The bytes of a message, from its start on, as the alignment of each value is relative to that.
type Input<'i> = LocatingSlice<&'i [u8]>;

/// How many containers a value can be in, according to the D-Bus specification.
const MAX_DEPTH: u8 = 64;
