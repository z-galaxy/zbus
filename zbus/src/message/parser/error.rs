//! Why parsing a header fails.

use std::str::Utf8Error;

use serde::de::{Error as _, Unexpected};
use winnow::error::{FromExternalError, ParserError};

use super::Input;
use crate::{Error, MaxDepthExceeded, wire};

/// Why parsing a header failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ParseError {
    /// The header ends past the end of the bytes.
    Truncated,
    /// The header fields are longer than the 64 MiB that the specification allows an array.
    TooLarge,
    /// The first byte isn't an endian signature.
    Endian,
    /// The message type is unknown.
    MessageType,
    /// The serial number is 0.
    Serial,
    /// A padding byte isn't 0.
    PaddingNot0(u8),
    /// A field has code 0, a value of the wrong type, or a string or a signature that a 0
    /// doesn't end, comes more than once, or is a reply serial of 0.
    Field,
    /// A name is invalid, for the reason given.
    Name(&'static str),
    /// The path isn't a valid object path.
    ObjectPath,
    /// The signature of the body or of a variant is invalid.
    Signature,
    /// A boolean inside an unknown field's variant is neither 0 nor 1.
    Bool(u32),
    /// A string or a signature inside an unknown field's variant doesn't end with a 0.
    StringEnd(u8),
    /// A string inside an unknown field's variant contains an interior 0.
    StrNul,
    /// A string inside an unknown field's variant isn't valid UTF-8.
    Utf8(Utf8Error),
    /// A file descriptor inside an unknown field's variant isn't valid.
    Fd,
    /// An array inside an unknown field's variant has an invalid length.
    ArrayLen(u32),
    /// A value inside an unknown field's variant exceeds the maximum container depth.
    Depth,
}

impl ParserError<Input<'_>> for ParseError {
    type Inner = Self;

    /// The error of winnow's parsers that the parser uses, which only fail when the input ends:
    /// every other way to fail goes through `try_map`, and so through [`FromExternalError`].
    fn from_input(_input: &Input<'_>) -> Self {
        Self::Truncated
    }

    fn into_inner(self) -> std::result::Result<Self::Inner, Self> {
        Ok(self)
    }
}

impl FromExternalError<Input<'_>, ParseError> for ParseError {
    fn from_external_error(_input: &Input<'_>, error: ParseError) -> Self {
        error
    }
}

impl From<ParseError> for Error {
    fn from(error: ParseError) -> Self {
        match error {
            ParseError::Truncated => Error::OutOfBounds,
            ParseError::TooLarge => Error::ExcessData,
            ParseError::Endian => Error::IncorrectEndian,
            ParseError::MessageType | ParseError::Field => Error::InvalidField,
            ParseError::Serial => Error::InvalidSerial,
            ParseError::PaddingNot0(byte) => Error::PaddingNot0(byte),
            ParseError::Name(reason) => Error::InvalidName(reason),
            ParseError::ObjectPath => Error::InvalidObjectPath,
            ParseError::Signature => {
                Error::SignatureParse(wire::signature::Error::InvalidSignature)
            }
            ParseError::Bool(value) => {
                Error::invalid_value(Unexpected::Unsigned(value.into()), &"0 or 1")
            }
            ParseError::StringEnd(byte) => Error::invalid_value(
                Unexpected::Unsigned(byte.into()),
                &"the 0 that ends a string",
            ),
            ParseError::StrNul => {
                Error::invalid_value(Unexpected::Char('\0'), &"a string without a 0 in it")
            }
            ParseError::Utf8(e) => Error::Utf8(e),
            ParseError::Fd => Error::UnknownFd,
            ParseError::ArrayLen(len) => {
                Error::invalid_length(len as usize, &"a multiple of the size of the elements")
            }
            ParseError::Depth => Error::MaxDepthExceeded(MaxDepthExceeded::Container),
        }
    }
}
