//! The header fields: an array of `(code, variant)` structures, whose code tells the one type that
//! the variant can hold, except for codes that the parser doesn't know, whose variants can hold
//! any type and are validated for wire well-formedness without being decoded or stored.

use std::num::NonZeroU32;

use winnow::{
    Parser,
    combinator::{dispatch, eof, repeat_till},
    stream::{Location, Stream},
    token::{any, take},
};
use zbus_utils::{
    names::{self, BusNameKind},
    object_path,
};

use super::{
    ByteOrder, Input, PResult, ParseError, QuickFields, body,
    quick_fields::{Field, FieldPos},
};
use crate::{Signature, message::FieldCode};

/// The header fields, up to the end of `input`, which is where the fields end.
pub(super) fn fields<O: ByteOrder>(input: &mut Input<'_>) -> PResult<QuickFields> {
    repeat_till(0.., padded_field::<O>, eof)
        .map(|(fields, _)| fields)
        .parse_next(input)
}

/// A field, and the padding before it. A field whose code is beyond those that the parser knows
/// has its variant validated and is then ignored, as the specification asks.
#[inline(always)]
fn padded_field<O: ByteOrder>(input: &mut Input<'_>) -> PResult<Field> {
    padding(input)?;
    if input.peek_token().is_some_and(|code| code > UNIX_FDS) {
        return unknown_field::<O>(input);
    }

    field::<O>(input)
}

/// A field whose code the parser doesn't know: the code followed by a variant of any type,
/// validated for wire well-formedness and then ignored rather than decoded or stored in
/// `QuickFields`.
// `padded_field` is `#[inline(always)]` inside `fields`, which loops over every header field of
// every parsed D-Bus message. Standard messages only carry known header field codes
// (`<= UNIX_FDS`), whereas unknown codes must validate an arbitrary D-Bus variant payload via
// `body::field_variant`, which pulls in the general body validator rather than the small
// fixed-type parsers in `field`. `#[cold]` hints to the compiler that unknown field codes are
// unlikely so branch layout favors known headers, and `#[inline(never)]` prevents the body
// validator from being inlined into `padded_field` and the `fields` loop, keeping the hot
// known-field path compact for the instruction cache.
#[cold]
#[inline(never)]
fn unknown_field<O: ByteOrder>(input: &mut Input<'_>) -> PResult<Field> {
    any(input)?;
    body::field_variant::<O>(input).map_err(|_| ParseError::Field)?;

    Ok(Field::Unknown)
}

/// The padding before a field, up to the next 8-byte boundary from the start of the message, all of
/// whose bytes must be 0.
#[inline(always)]
fn padding(input: &mut Input<'_>) -> PResult<()> {
    let len = input.current_token_start().wrapping_neg() % 8;
    take(len)
        .try_map(
            |padding: &[u8]| match padding.iter().find(|byte| **byte != 0) {
                Some(byte) => Err(ParseError::PaddingNot0(*byte)),
                None => Ok(()),
            },
        )
        .parse_next(input)
}

/// A header field, but for one of a code that the parser doesn't know: its code and the signature
/// of the variant that holds its value, then the value.
///
/// A field starts on an 8-byte boundary, and its code and the signature of its variant take 4
/// bytes, so a `u32` value, or the length of a string, needs no padding before it.
#[inline(always)]
fn field<O: ByteOrder>(input: &mut Input<'_>) -> PResult<Field> {
    dispatch! {(any, variant_signature);
        (PATH, b'o') => path::<O>.map(Field::Path),
        (INTERFACE, b's') => name::<O, _>(names::validate_interface_name).map(Field::Interface),
        (MEMBER, b's') => name::<O, _>(names::validate_member_name).map(Field::Member),
        (ERROR_NAME, b's') => name::<O, _>(names::validate_error_name).map(Field::ErrorName),
        (REPLY_SERIAL, b'u') => O::u32.try_map(reply_serial).map(Field::ReplySerial),
        (DESTINATION, b's') => bus_name::<O>.map(|(pos, unique)| Field::Destination { pos, unique }),
        (SENDER, b's') => name::<O, _>(names::validate_unique_name).map(Field::Sender),
        (SIGNATURE, b'g') => body_signature,
        (UNIX_FDS, b'u') => O::u32.map(Field::UnixFds),
        _ => invalid,
    }
    .parse_next(input)
}

/// The signature of the variant that holds the value of a known field, which is a single type for
/// each of them: the code of that type.
#[inline(always)]
fn variant_signature(input: &mut Input<'_>) -> PResult<u8> {
    take(3usize)
        .try_map(|signature: &[u8]| match signature {
            [1, value_type, 0] => Ok(*value_type),
            _ => Err(ParseError::Field),
        })
        .parse_next(input)
}

/// The value of the path field: an object path.
#[inline(always)]
fn path<O: ByteOrder>(input: &mut Input<'_>) -> PResult<FieldPos> {
    string::<O>
        .try_map(|(pos, path)| match object_path::validate(path) {
            Ok(()) => Ok(pos),
            Err(_) => Err(ParseError::ObjectPath),
        })
        .parse_next(input)
}

/// The value of a field that holds a name, which `validate` checks.
#[inline(always)]
fn name<'i, O, V>(validate: V) -> impl Parser<Input<'i>, FieldPos, ParseError>
where
    O: ByteOrder,
    V: Fn(&[u8]) -> Result<(), &'static str>,
{
    string::<O>.try_map(move |(pos, name)| validate(name).map(|()| pos).map_err(ParseError::Name))
}

/// The value of the destination field: a bus name, and whether it's a unique name.
#[inline(always)]
fn bus_name<O: ByteOrder>(input: &mut Input<'_>) -> PResult<(FieldPos, bool)> {
    string::<O>
        .try_map(|(pos, name)| match names::validate_bus_name(name) {
            Ok(kind) => Ok((pos, kind == BusNameKind::Unique)),
            Err(reason) => Err(ParseError::Name(reason)),
        })
        .parse_next(input)
}

/// A string: its length, its bytes, and the 0 that ends it. Where it lies in the message, and its
/// bytes.
#[inline(always)]
fn string<'i, O: ByteOrder>(input: &mut Input<'i>) -> PResult<(FieldPos, &'i [u8])> {
    let len = O::u32(input)?;

    nul_terminated(input, len as usize)
}

/// The value of the reply serial field: the serial number of the message that this one replies
/// to, which can't be 0.
fn reply_serial(serial: u32) -> Result<NonZeroU32, ParseError> {
    NonZeroU32::new(serial).ok_or(ParseError::Field)
}

/// The value of the signature field: the signature of the body, of 255 bytes at most, as its length
/// takes a single byte, then the 0 that ends it.
#[inline(always)]
fn body_signature(input: &mut Input<'_>) -> PResult<Field> {
    let len = any(input)?;
    let (pos, signature) = nul_terminated(input, len.into())?;

    Signature::from_message_body_bytes(signature)
        .map(|signature| Field::signature(signature, pos))
        .map_err(|_| ParseError::Signature)
}

/// The next `len` bytes, then the 0 that ends them, as it does a string or a signature: where the
/// bytes lie in the message, and the bytes.
#[inline(always)]
fn nul_terminated<'i>(input: &mut Input<'i>, len: usize) -> PResult<(FieldPos, &'i [u8])> {
    // As `len` is less than the length of what's left, it's less than `usize::MAX`.
    if input.eof_offset() <= len {
        return Err(ParseError::Truncated);
    }
    let start = input.current_token_start();
    match input.next_slice(len + 1).split_last() {
        Some((0, bytes)) => Ok((FieldPos::new(start, start + len), bytes)),
        _ => Err(ParseError::Field),
    }
}

/// A field of code 0, or of a known code whose value is of another type than the code calls for.
fn invalid(_input: &mut Input<'_>) -> PResult<Field> {
    Err(ParseError::Field)
}

const PATH: u8 = FieldCode::Path as u8;
const INTERFACE: u8 = FieldCode::Interface as u8;
const MEMBER: u8 = FieldCode::Member as u8;
const ERROR_NAME: u8 = FieldCode::ErrorName as u8;
const REPLY_SERIAL: u8 = FieldCode::ReplySerial as u8;
const DESTINATION: u8 = FieldCode::Destination as u8;
const SENDER: u8 = FieldCode::Sender as u8;
const SIGNATURE: u8 = FieldCode::Signature as u8;
const UNIX_FDS: u8 = FieldCode::UnixFDs as u8;
