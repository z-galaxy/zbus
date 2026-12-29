//! The primary header, the part of the header that every message has, of a fixed size.

use std::num::NonZeroU32;

use winnow::{Parser, token::any};

use super::{ByteOrder, Input, PResult, ParseError};
use crate::message::{Flags, PrimaryHeader, Type};

/// The primary header of a message in byte order `O`. `None` if the message is of a type that the
/// specification doesn't define.
///
/// `O` is the byte order that the endian signature, the first byte, gave, so that byte isn't
/// checked again.
pub(super) fn primary_header<O: ByteOrder>(
    input: &mut Input<'_>,
) -> PResult<Option<PrimaryHeader>> {
    (
        any,
        any.try_map(message_type),
        // Flags that the specification doesn't define are kept, as it asks for them to be ignored.
        any.map(Flags::from_bits_retain),
        any,
        O::u32,
        O::u32.try_map(serial_num),
    )
        .map(
            |(_, msg_type, flags, protocol_version, body_len, serial_num)| {
                msg_type.map(|msg_type| {
                    PrimaryHeader::from_parts(
                        O::ENDIAN_SIG,
                        msg_type,
                        flags,
                        protocol_version,
                        body_len,
                        serial_num,
                    )
                })
            },
        )
        .parse_next(input)
}

/// The type of a message, from its code. `None` for a code that the specification doesn't define.
///
/// The specification requires messages of unknown types to be ignored. It defines type 0 as
/// invalid, so that one is an error.
fn message_type(code: u8) -> Result<Option<Type>, ParseError> {
    match code {
        0 => Err(ParseError::MessageType),
        1 => Ok(Some(Type::MethodCall)),
        2 => Ok(Some(Type::MethodReturn)),
        3 => Ok(Some(Type::Error)),
        4 => Ok(Some(Type::Signal)),
        _ => Ok(None),
    }
}

/// The serial number of a message, which can't be 0.
fn serial_num(serial_num: u32) -> Result<NonZeroU32, ParseError> {
    NonZeroU32::new(serial_num).ok_or(ParseError::Serial)
}
