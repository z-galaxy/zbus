//! The parser of the arguments of a message, for match rules.
//!
//! A match rule can ask for some of the first arguments of a message, if they are strings or object
//! paths. A bus checks each message against the rules of all its clients. So the arguments are only
//! parsed once, and the message keeps where they lie.
//!
//! Nothing reads the arguments of other types, so the parser skips them. It skips an array in one
//! step, however long the array is.

use winnow::{
    Parser,
    combinator::{preceded, repeat},
    stream::Stream,
};

use super::{
    Input, PResult,
    fields::{nul_terminated, padding, skip_value, u32},
    quick_fields::FieldPos,
};
use crate::{match_rule::MAX_ARGS, wire::Endian};

/// Where the arguments that a match rule can ask for lie in `bytes`, those of a message whose body
/// starts at `body_offset`.
///
/// `signature` must be that of the body, and valid. The result has an item for each of the first
/// [`MAX_ARGS`] arguments. It's `None` for those that are neither strings nor object paths.
///
/// The body doesn't have to be valid. The parser stops at an argument whose end it can't tell, or
/// whose padding isn't 0. The result has no item for that argument, nor for those after it.
pub(crate) fn args(
    bytes: &[u8],
    body_offset: usize,
    mut signature: &[u8],
    endian: Endian,
) -> Vec<Option<Arg<FieldPos>>> {
    let input = &mut Input::new(bytes);
    input.next_slice(body_offset);
    let arg = |input: &mut Input<'_>| -> PResult<_> {
        let (arg, rest) = match signature {
            [b's', rest @ ..] => (Some(Arg::Str(string(input, endian)?)), rest),
            [b'o', rest @ ..] => (Some(Arg::ObjectPath(string(input, endian)?)), rest),
            _ => (None, skip_value(input, signature, endian, 0)?),
        };
        signature = rest;

        Ok(arg)
    };

    // `skip_value` fails at the end of the signature, so this ends there.
    repeat(0..=usize::from(MAX_ARGS), arg)
        .parse_next(input)
        .unwrap_or_default()
}

/// An argument that a match rule can ask for, by its type: its bytes, or where they lie in the
/// message.
///
/// The bytes aren't checked to be a valid string or object path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Arg<T> {
    Str(T),
    ObjectPath(T),
}

/// A string or an object path: its padding, its length, its bytes, and the 0 that ends them. The
/// result is where the bytes lie in the message.
fn string(input: &mut Input<'_>, endian: Endian) -> PResult<FieldPos> {
    let len = preceded(padding(4), u32(endian)).parse_next(input)?;

    nul_terminated(input, len as usize).map(|(pos, _)| pos)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde::Serialize;
    use test_log::test;

    use super::{Arg, FieldPos, MAX_ARGS, args};
    use crate::{
        Message, ObjectPath, Signature, Structure, Variant,
        wire::{BE, DynamicType, Endian, LE},
    };

    #[test]
    fn strings_among_values_of_each_type() {
        let values = [
            Variant::from(7u8),
            true.into(),
            7i16.into(),
            7u16.into(),
            7i32.into(),
            7u32.into(),
            7i64.into(),
            7u64.into(),
            7.0f64.into(),
            "seven".into(),
            ObjectPath::try_from("/seven").unwrap().into(),
            Signature::try_from("a{sv}(yx)").unwrap().into(),
            vec![7u8; 7].into(),
            // The padding before the first element is there even if the array is empty.
            Vec::<u64>::new().into(),
            vec!["se", "ven"].into(),
            vec![(7u8, 7i64)].into(),
            HashMap::from([("seven", Variant::from(7u8))]).into(),
            (7u8, ("seven", 7i64), 7u8).into(),
            Variant::Variant(Box::new(7u8.into())),
            Variant::Variant(Box::new(vec![(7u8, 7i64)].into())),
        ];
        let path = ObjectPath::try_from("/path").unwrap();

        for endian in [LE, BE] {
            for value in &values {
                let expected = match value {
                    Variant::Str(value) => Some(Arg::Str(value.as_bytes())),
                    Variant::ObjectPath(value) => Some(Arg::ObjectPath(value.as_bytes())),
                    _ => None,
                };
                let body = Structure::builder()
                    .append_field(value.clone())
                    .add_field("string")
                    .append_field(value.clone())
                    .add_field(path.clone())
                    .build()
                    .unwrap();
                let msg = message(&body, endian);

                assert_eq!(
                    [0, 1, 2, 3, 4].map(|index| msg.arg(index)),
                    [
                        expected,
                        Some(Arg::Str(b"string")),
                        expected,
                        Some(Arg::ObjectPath(b"/path")),
                        None
                    ],
                    "{msg:?}"
                );
            }
        }
    }

    #[test]
    fn body_cut_short() {
        let path = ObjectPath::try_from("/a").unwrap();
        let msg = message(&("a", "bcd", 7u64, "", path), LE);
        // Where each argument ends in the body. The 0 that ends a string is part of it.
        let ends = [6, 16, 24, 29, 39];
        assert_eq!(msg.body().len(), 39);
        let bytes = msg.data().bytes();
        let all = args_in(bytes, &msg);
        assert_eq!(all.len(), ends.len());

        for len in 0..=39 {
            let num_args = ends.iter().filter(|end| **end <= len).count();
            let cut = &bytes[..msg.inner.body_offset + len];
            assert_eq!(args_in(cut, &msg), all[..num_args], "{len}");
        }
    }

    #[test]
    fn array_of_another_length() {
        let msg = message(&("a", [7u8; 4].as_slice(), "b"), LE);
        let all = args_in(msg.data().bytes(), &msg);
        assert_eq!(all.len(), 3);
        // The length of the array is 8 bytes into the body, and 10 bytes follow it.
        assert_eq!(msg.body().len(), 22);
        let array = msg.inner.body_offset + 8;

        // An array of 10 bytes leaves nothing for the last string. A longer one goes past the end.
        for (len, num_args) in [(4u32, 3), (10, 2), (11, 1), (u32::MAX, 1)] {
            let mut bytes = msg.data().to_vec();
            bytes[array..array + 4].copy_from_slice(&len.to_le_bytes());
            assert_eq!(args_in(&bytes, &msg), all[..num_args], "{len}");
        }
    }

    #[test]
    fn padding_that_is_not_0() {
        let msg = message(&("a", 7u8, "b"), LE);
        let all = args_in(msg.data().bytes(), &msg);
        // The number is the seventh byte of the body. A padding byte follows it.
        let mut bytes = msg.data().to_vec();
        bytes[msg.inner.body_offset + 7] = 1;

        assert_eq!(args_in(&bytes, &msg), all[..2]);
    }

    #[test]
    fn more_arguments_than_a_rule_can_ask_for() {
        let body = (0..=MAX_ARGS)
            .fold(Structure::builder(), |body, _| body.add_field("a"))
            .build()
            .unwrap();
        let msg = message(&body, LE);

        assert!(msg.arg(MAX_ARGS - 1).is_some());
        assert!(msg.arg(MAX_ARGS).is_none());
    }

    /// Where the arguments lie in `bytes`, which are those of `msg` but for their body.
    fn args_in(bytes: &[u8], msg: &Message) -> Vec<Option<Arg<FieldPos>>> {
        let signature = msg.quick_fields().signature_bytes(bytes);
        let endian = msg.primary_header().endian_sig().into();

        args(bytes, msg.inner.body_offset, signature, endian)
    }

    fn message<B>(body: &B, endian: Endian) -> Message
    where
        B: Serialize + DynamicType,
    {
        Message::signal("/org/zbus", "org.zbus.Test", "Test")
            .endian(endian)
            .build(body)
            .unwrap()
    }
}
