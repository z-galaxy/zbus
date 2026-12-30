//! The parser of the header of a message.
//!
//! The header of a D-Bus message is a primary header of a fixed size, then the length of an array
//! of header fields, and the fields. Each field is a `(code, variant)` structure, whose code, if
//! it's known, tells which field it is, and so the one type that its variant can hold: an object
//! path, a string, a signature or a `u32`. That leaves the header simple enough to go through with
//! a parser of its own, in a single pass, checking each known field once as it goes, and
//! [`QuickFields`] keeps where each string field lies in the message, so that the header can be
//! read again without checking its fields again.
//!
//! It accepts the headers that decoding a [`Header`](super::Header) through serde does, but for
//! those that libdbus rejects as well: one with a string or a signature that a 0 doesn't end
//! (except in what it skips of an unknown field), with a known field that comes more than once,
//! which serde takes the last value of, or with an unknown one whose variant has a signature of no
//! type, or of more than one. It also rejects one that runs past the end of its bytes, which serde
//! takes if all that's missing is the byte that ends its last string. Like serde, it doesn't check
//! the padding after the header. That padding is checked as a message is received, along with the
//! rest of what makes a message whole, such as the fields that its type requires.
//!
//! A field with an unknown code can hold a value of any type, and come more than once. It's
//! ignored, as the specification asks, and its value, which nothing reads, is only skipped. That
//! goes by the type codes of the value. The specification wants the value to be valid all the same,
//! though, and a bus such as busd passes it on, to clients that may end their connection on an
//! invalid one. So a bus checks it along with the body, through [`validate_header`].
//!
//! Decoding through serde skips the value as well, but goes over the elements of the arrays in it,
//! looks up the file descriptors of its handles on Unix, and allows it one level of nesting less,
//! as it counts the structure of the header as one. Serde also checks how deeply arrays and
//! structures are nested in the signature of the value. So it rejects some values that the parser
//! skips.
//!
//! It's made of winnow's combinators, but for the `u32`s, which are taken as 4 bytes and converted
//! at once: winnow's parsers of integers build them a byte at a time, which takes more
//! instructions.

mod args;
mod body;
mod byte_order;
mod error;
mod fields;
mod primary_header;
mod quick_fields;
#[cfg(test)]
mod tests;

pub(crate) use args::{Arg, args};
pub(crate) use body::validate as validate_body;
pub(crate) use quick_fields::{FieldPos, QuickFields};

#[cfg(feature = "comms")]
use winnow::stream::Stream;
use winnow::{LocatingSlice, Parser, binary::length_and_then};

use crate::{
    Error, Result,
    message::{PrimaryHeader, header::MIN_MESSAGE_SIZE},
    wire::MAX_ARRAY_LEN,
};
#[cfg(feature = "comms")]
use crate::{
    message::{EndianSig, header::PRIMARY_HEADER_SIZE},
    wire::Endian,
};
use byte_order::{BigEndian, ByteOrder, LittleEndian};
use error::ParseError;
use fields::fields;
#[cfg(feature = "comms")]
use fields::invalid_fields;
use primary_header::primary_header;

/// Parse the header of the message in `bytes`: its primary header, its length, and its fields.
///
/// What follows the fields, from the padding before the body on, isn't looked at.
pub(crate) fn parse(bytes: &[u8]) -> Result<(PrimaryHeader, usize, QuickFields)> {
    let (primary_header, len, quick_fields) = parse_any_type(bytes)?;
    let primary_header = primary_header.ok_or(ParseError::MessageType)?;

    Ok((primary_header, len, quick_fields))
}

/// Like [`parse`], for a message that can also be of a type that the specification doesn't define.
/// There's no primary header for a message of such a type.
///
/// The specification requires such a message to be ignored only if it's well-formed. So the rest of
/// its header is checked like that of any other message.
pub(crate) fn parse_any_type(bytes: &[u8]) -> Result<(Option<PrimaryHeader>, usize, QuickFields)> {
    let input = &mut Input::new(bytes);
    let header = match bytes.first() {
        Some(b'l') => header::<LittleEndian>(input),
        Some(b'B') => header::<BigEndian>(input),
        Some(_) => Err(ParseError::Endian),
        None => Err(ParseError::Truncated),
    };
    // A known field that comes more than once makes the header invalid, as it does with libdbus,
    // rather than one of its values be taken for that of the field.
    if let Ok((_, _, fields)) = &header
        && fields.repeated()
    {
        return Err(ParseError::Field.into());
    }

    header.map_err(Error::from)
}

/// Parse the header of the invalid message in `bytes`. The result only has the fields that tell
/// what goes with the message: the number of file descriptors and the reply serial.
///
/// `bytes` must hold as many bytes of fields as the header says. This fails if the fields can't be
/// told apart, or if one of the two comes more than once.
#[cfg(feature = "comms")]
pub(crate) fn parse_invalid(bytes: &[u8]) -> Result<QuickFields> {
    let endian = Endian::from(EndianSig::try_from(bytes[0])?);
    let fields_len = endian.read_u32(&bytes[PRIMARY_HEADER_SIZE..MIN_MESSAGE_SIZE]);
    let input = &mut Input::new(&bytes[..MIN_MESSAGE_SIZE + fields_len as usize]);
    input.next_slice(MIN_MESSAGE_SIZE);
    let fields = invalid_fields(input, endian)?;
    if fields.repeated() {
        return Err(ParseError::Field.into());
    }

    Ok(fields)
}

/// Check the values in the header of the message in `bytes`, which [`parse`] parsed, as
/// [`validate_body`] checks those in a body. That includes the values of the fields with unknown
/// codes, which [`parse`] skips.
pub(crate) fn validate_header(bytes: &[u8], fds: u32) -> Result<()> {
    let (primary_header, fields_len) = parse_primary_header(bytes)?;
    let header = &bytes[..MIN_MESSAGE_SIZE + fields_len as usize];

    validate_body(header, b"yyyyuua(yv)", primary_header.endian_sig(), fds)
}

/// Parse the primary header at the start of `bytes`, and the length of the header fields after it.
pub(super) fn parse_primary_header(bytes: &[u8]) -> Result<(PrimaryHeader, u32)> {
    let input = &mut Input::new(bytes);
    let (primary_header, fields_len) = match bytes.first() {
        Some(b'l') => (primary_header::<LittleEndian>, LittleEndian::u32).parse_next(input),
        Some(b'B') => (primary_header::<BigEndian>, BigEndian::u32).parse_next(input),
        Some(_) => Err(ParseError::Endian),
        None => Err(ParseError::Truncated),
    }?;
    let primary_header = primary_header.ok_or(ParseError::MessageType)?;

    Ok((primary_header, fields_len))
}

/// The header of a message in byte order `O`: its primary header, then its fields, parsed from the
/// bytes up to where their length says they end, so that none can run past it. A message of an
/// unknown type has no primary header.
fn header<O: ByteOrder>(
    input: &mut Input<'_>,
) -> PResult<(Option<PrimaryHeader>, usize, QuickFields)> {
    (
        primary_header::<O>,
        length_and_then(fields_len::<O>, fields::<O>),
    )
        .with_span()
        .map(|((primary_header, fields), span)| (primary_header, span.end, fields))
        .parse_next(input)
}

/// The length of the header fields. They are an array, so the specification limits them to 64 MiB,
/// as it does any other array. That also keeps their end within a `u32`, in which the positions of
/// the fields are kept.
fn fields_len<O: ByteOrder>(input: &mut Input<'_>) -> PResult<u32> {
    O::u32
        .try_map(|len| {
            if len > MAX_ARRAY_LEN {
                return Err(ParseError::TooLarge);
            }

            Ok(len)
        })
        .parse_next(input)
}

/// The input of the parser: bytes from the start of a message, which knows its offset in them, for
/// the alignment of the fields and for where each lies.
type Input<'i> = LocatingSlice<&'i [u8]>;

/// A parser result, with [`ParseError`] as its error.
type PResult<T> = std::result::Result<T, ParseError>;
