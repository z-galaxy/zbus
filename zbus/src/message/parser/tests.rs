#[cfg(feature = "comms")]
use std::num::NonZeroU32;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use serde::de::IgnoredAny;
use test_log::test;

#[cfg(feature = "comms")]
use super::parse_invalid;
use super::{parse, parse_any_type, validate_header};
use crate::{
    Error, MaxDepthExceeded, ObjectPath, Signature, Variant,
    message::{FieldCode, Fields, Header, Message, PrimaryHeader, Type, header::MIN_MESSAGE_SIZE},
    names::{BusName, UniqueName, WellKnownName},
    wire::{
        BE, Endian, LE, MAX_ARRAY_LEN,
        serialized::{Context, Data},
        to_bytes,
    },
};

#[test]
fn same_as_decoding_a_header() {
    for bytes in headers() {
        parse(&bytes).unwrap();
        assert_same(&bytes);

        // Every change of one byte of the header to another value.
        let len = header_len(&bytes);
        let mut changed = bytes.clone();
        for i in 0..len {
            for value in VALUES {
                changed[i] = value;
                assert_same(&changed);
            }
            changed[i] = bytes[i];
        }

        // Every header cut short.
        for len in 0..len {
            assert_same(&bytes[..len]);
        }
    }
}

#[test]
fn fields_of_another_type() {
    // A member field whose value is an object path.
    let bytes = raw_header(&[3, 1, b'o', 0, 2, 0, 0, 0, b'/', b'a', 0]);
    assert_eq!(parse(&bytes).unwrap_err(), Error::InvalidField);
}

#[test]
fn decoding_fields_of_another_type() {
    // Decoding a header through serde refuses a field whose value is of another type than its code
    // calls for from the signature of its variant, before it reads the value, as the parser does: a
    // path field that holds an `ay` of 1 GiB, of which no byte follows, is refused for its type
    // rather than for running past the end of the bytes.
    let bytes = raw_header(&[1, 2, b'a', b'y', 0, 0, 0, 0, 0, 0, 0, 0x40]);
    let data = Data::new(&bytes[..], Context::new(LE, 0));
    let decoded = data.deserialize::<Header<'_>>();
    assert_eq!(
        decoded.unwrap_err(),
        Error::Failure("invalid value: string \"ay\", expected a value of signature `o`".into())
    );
    assert_eq!(parse(&bytes).unwrap_err(), Error::InvalidField);

    // A reply serial and a number of file descriptors are each a `u32`. A handle isn't one, even
    // off Unix, where zbus reads the handles in a body as `u32`s.
    for code in [FieldCode::ReplySerial, FieldCode::UnixFDs] {
        let bytes = raw_header(&[code as u8, 1, b'h', 0, 7, 0, 0, 0]);
        let data = Data::new(&bytes[..], Context::new(LE, 0));
        assert!(data.deserialize::<Header<'_>>().is_err(), "{code:?}");
        assert_eq!(parse(&bytes).unwrap_err(), Error::InvalidField, "{code:?}");
    }
}

#[test]
fn decoding_fields_in_a_self_describing_format() {
    // In a self-describing format, such as JSON, a variant is a map of its signature and its value.
    // A header goes through one and back, and the value of each field is read as the type that its
    // code calls for there too: a path field that holds an array of bytes, the last of which isn't
    // one, is refused as the array starts, rather than for that element.
    let msg = Message::method_call("/org/zbus/Test", "Ping")
        .interface("org.zbus.Test")
        .build(&(42u32, "Testtest"))
        .unwrap();
    let header = msg.header();
    let json = serde_json::to_string(&header).unwrap();
    let decoded: Header<'_> = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.path(), header.path());
    assert_eq!(decoded.interface(), header.interface());
    assert_eq!(decoded.member(), header.member());
    assert_eq!(decoded.signature(), header.signature());

    let path = r#"{"signature":"o","value":"/org/zbus/Test"}"#;
    assert!(json.contains(path), "{json}");
    let json = json.replace(path, r#"{"signature":"ay","value":[1,2,"x"]}"#);
    let error = serde_json::from_str::<Header<'_>>(&json).unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("invalid type: sequence, expected a string"),
        "{error}"
    );
}

#[test]
fn invalid_code() {
    // Code 0 isn't a valid one, so a field that has it makes the header invalid.
    let bytes = raw_header(&[0, 1, b's', 0, 1, 0, 0, 0, b'a', 0]);
    assert_eq!(parse(&bytes).unwrap_err(), Error::InvalidField);
    assert_same(&bytes);
}

#[test]
fn unknown_fields() {
    // A field with an unknown code is ignored, whatever type its value has and even if it comes
    // twice, and the fields after it are read. `headers` has more of them.
    let bytes = raw_header(&[
        10, 1, b's', 0, 1, 0, 0, 0, b'a', 0, 0, 0, 0, 0, 0, 0, //
        10, 1, b'u', 0, 7, 0, 0, 0, //
        3, 1, b's', 0, 4, 0, 0, 0, b'P', b'i', b'n', b'g', 0,
    ]);
    assert_eq!(header(&bytes).member().unwrap(), "Ping");
    assert_same(&bytes);

    // The file descriptor of a handle isn't looked up.
    let bytes = raw_header(&[10, 1, b'h', 0, 7, 0, 0, 0]);
    assert!(parse(&bytes).is_ok());
    assert_same(&bytes);
}

/// A field with an unknown code is ignored on every platform, even if its value holds handles. The
/// fields after it are read.
#[test]
fn handles_in_unknown_fields() {
    for field in [
        &[10, 1, b'h', 0, 7, 0, 0, 0][..],
        // In an array, in a structure, as the key of a dict, and in a variant in the variant.
        &[10, 2, b'a', b'h', 0, 0, 0, 0, 4, 0, 0, 0, 7, 0, 0, 0],
        &[10, 4, b'(', b'y', b'h', b')', 0, 0, 7, 0, 0, 0, 7, 0, 0, 0],
        &[
            10, 5, b'a', b'{', b'h', b'y', b'}', 0, 5, 0, 0, 0, 0, 0, 0, 0, //
            7, 0, 0, 0, 7, 0, 0, 0,
        ],
        &[10, 1, b'v', 0, 1, b'h', 0, 0, 7, 0, 0, 0, 0, 0, 0, 0],
    ] {
        let member = [&[3, 1, b's', 0, 4, 0, 0, 0], &b"Ping\0"[..]].concat();
        let bytes = raw_header(&[field, &member].concat());
        assert_eq!(header(&bytes).member().unwrap(), "Ping", "{field:?}");
        // The value is valid if the message has the file descriptor.
        assert!(validate_header(&bytes, 8).is_ok(), "{field:?}");
        assert!(!is_valid(&bytes), "{field:?}");
    }
}

#[test]
fn invalid_unknown_fields() {
    // Values that can't be skipped.
    for (field, error) in [
        // Of no type, of an invalid one, and with a signature that a 0 doesn't end.
        (&[10, 0, 0][..], Error::InvalidField),
        (&[10, 1, b'(', 0, 0, 0, 0, 0], Error::InvalidField),
        (&[10, 1, b'y', b'y', 7], Error::InvalidField),
        // An array whose elements are of no known type. So there's no telling their padding.
        (
            &[10, 2, b'a', b'z', 0, 0, 0, 0, 0, 0, 0, 0],
            Error::InvalidField,
        ),
        // Two values in a variant.
        (
            &[10, 2, b'u', b'u', 0, 0, 0, 0, 7, 0, 0, 0, 7, 0, 0, 0],
            Error::InvalidField,
        ),
        // A string, and an array, that run past the end of the fields.
        (
            &[10, 1, b's', 0, 2, 0, 0, 0, b'a', b'b'],
            Error::OutOfBounds,
        ),
        (
            &[10, 2, b'a', b'y', 0, 0, 0, 0, 2, 0, 0, 0, 7],
            Error::OutOfBounds,
        ),
    ] {
        let bytes = raw_header(field);
        assert_eq!(parse(&bytes).unwrap_err(), error, "{field:?}");
        assert_same(&bytes);
    }

    // Values that are skipped, and only found to be invalid as the header is validated.
    for field in [
        // A string that a 0 doesn't end, and one that isn't UTF-8.
        &[10, 1, b's', 0, 1, 0, 0, 0, b'a', b'b'][..],
        &[10, 1, b's', 0, 1, 0, 0, 0, 0xff, 0],
        // An object path that isn't one, and a boolean that is neither 0 nor 1.
        &[10, 1, b'o', 0, 1, 0, 0, 0, b'a', 0],
        &[10, 1, b'b', 0, 2, 0, 0, 0],
        // An array whose length isn't a multiple of the size of its elements.
        &[10, 2, b'a', b'u', 0, 0, 0, 0, 2, 0, 0, 0, 7, 0],
    ] {
        let bytes = raw_header(field);
        assert!(parse(&bytes).unwrap().2.unknown(), "{field:?}");
        assert!(!is_valid(&bytes), "{field:?}");
        assert_same(&bytes);
    }
}

#[test]
fn nesting_in_unknown_fields() {
    // Variants in each other, the last of which holds a `u64`, or a structure of one. A value can
    // be in 64 containers, 2 of which are the array of the fields and the structure of the field.
    // Decoding through serde counts the structure of the header as one too.
    for (signature, most) in [(&[1, b't', 0][..], 62), (&[3, b'(', b't', b')', 0], 61)] {
        for (variants, parses, decodes) in [
            (most - 1, true, true),
            (most, true, false),
            (most + 1, false, false),
        ] {
            let mut field = vec![10];
            field.extend([1, b'v', 0].repeat(variants - 1));
            field.extend(signature);
            field.resize(field.len().next_multiple_of(8), 0);
            field.extend(7u64.to_le_bytes());
            let bytes = raw_header(&field);
            let data = Data::new(&bytes, Context::new(LE, 0));
            let decoded = data.deserialize::<Header<'_>>();
            assert_eq!(parse(&bytes).is_ok(), parses, "{variants}");
            assert_eq!(is_valid(&bytes), parses, "{variants}");
            assert_eq!(decoded.is_ok(), decodes, "{variants}");
            assert_same(&bytes);
        }
    }
}

/// A field with an unknown code is ignored even if the type of its value has more nested arrays
/// than the specification allows. The fields after it are read. Not every bus counts the arrays in
/// a type the same way.
#[test]
fn arrays_nested_too_deep_in_unknown_fields() {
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
        let mut field = vec![10, signature.len().try_into().unwrap()];
        field.extend(&signature);
        field.push(0);
        let alignment = if signature[0] == b'(' { 8 } else { 4 };
        field.resize(field.len().next_multiple_of(alignment), 0);
        field.extend(value);
        let member = [3, 1, b's', 0, 4, 0, 0, 0, b'P', b'i', b'n', b'g', 0];
        let bytes = header_of(&[&field, &member]);

        assert_eq!(header(&bytes).member().unwrap(), "Ping", "{signature:?}");
        assert!(!is_valid(&bytes), "{signature:?}");
        assert_same(&bytes);
    }
}

/// An invalid message tells how many file descriptors it has and which message it replies to. It
/// doesn't matter what is wrong with its other fields, nor where those are.
#[cfg(feature = "comms")]
#[test]
fn fields_of_an_invalid_message() {
    let nested = [&[8, 1, b'g', 0, 34][..], &[b'a'; 33], b"y\0"].concat();
    for invalid in [
        // A member that isn't a name, and one whose value isn't a string.
        &[3, 1, b's', 0, 4, 0, 0, 0, b'P', b'.', b'n', b'g', 0][..],
        &[3, 1, b'u', 0, 7, 0, 0, 0],
        // A destination that only some buses take for a unique name.
        &[6, 1, b's', 0, 2, 0, 0, 0, b':', b'1', 0],
        // The signature of a body that has more nested arrays than the specification allows.
        &nested,
        // The code that the specification defines as invalid.
        &[0, 1, b'u', 0, 7, 0, 0, 0],
    ] {
        for fields in [
            [&UNIX_FDS, &REPLY_SERIAL, invalid],
            [&REPLY_SERIAL, invalid, &UNIX_FDS],
            [invalid, &UNIX_FDS, &REPLY_SERIAL],
        ] {
            let bytes = header_of(&fields);
            assert!(parse(&bytes).is_err(), "{fields:?}");

            let parsed = parse_invalid(&bytes).unwrap();
            assert_eq!(parsed.unix_fds(), Some(2), "{fields:?}");
            assert_eq!(parsed.reply_serial(), NonZeroU32::new(7), "{fields:?}");
        }
    }
}

/// An invalid message doesn't tell what goes with it if its fields can't be told apart, or if a
/// field that tells comes twice or has a wrong value.
#[cfg(feature = "comms")]
#[test]
fn fields_of_an_invalid_message_that_dont_tell() {
    for (fields, error) in [
        (&[&UNIX_FDS[..], &UNIX_FDS][..], Error::InvalidField),
        (&[&REPLY_SERIAL, &REPLY_SERIAL], Error::InvalidField),
        // An `i32` for a `u32`, and a serial number of 0.
        (&[&[9, 1, b'i', 0, 2, 0, 0, 0]], Error::InvalidField),
        (&[&[5, 1, b'i', 0, 7, 0, 0, 0]], Error::InvalidField),
        (&[&[5, 1, b'u', 0, 0, 0, 0, 0]], Error::InvalidField),
        // A value of no known type, one that runs past the end of the fields, and padding that
        // isn't 0.
        (&[&[3, 1, b'z', 0, 0, 0, 0, 0]], Error::InvalidField),
        (&[&[3, 1, b's', 0, 2, 0, 0, 0, b'P', 0]], Error::OutOfBounds),
        (
            &[&[3, 1, b'y', 0, 7, 1, 0, 0], &UNIX_FDS],
            Error::PaddingNot0(1),
        ),
    ] {
        let bytes = header_of(fields);
        assert_eq!(parse_invalid(&bytes).unwrap_err(), error, "{fields:?}");
    }
}

#[test]
fn ends_of_strings() {
    // A string ends with a 0, as does the signature of a variant, which libdbus checks, unlike
    // decoding a header through serde.
    let bytes = raw_header(&[3, 1, b's', 0, 4, 0, 0, 0, b'P', b'i', b'n', b'g', 0]);
    assert_eq!(header(&bytes).member().unwrap(), "Ping");
    for (i, byte) in [(3, b'x'), (12, b'y')] {
        let mut bytes = bytes.clone();
        bytes[MIN_MESSAGE_SIZE + i] = byte;
        assert_eq!(parse(&bytes).unwrap_err(), Error::InvalidField, "{bytes:?}");
    }
}

#[test]
fn repeated_fields() {
    // A known field that comes twice makes the header invalid, as it does with libdbus, and each of
    // them is checked.
    let mut fields = vec![
        3, 1, b's', 0, 4, 0, 0, 0, b'P', b'i', b'n', b'g', 0, 0, 0, 0,
    ];
    fields.extend([3, 1, b's', 0, 4, 0, 0, 0, b'P', b'o', b'n', b'g', 0]);
    let bytes = raw_header(&fields);
    assert_eq!(parse(&bytes).unwrap_err(), Error::InvalidField);

    fields[8] = b'0';
    let bytes = raw_header(&fields);
    assert!(matches!(parse(&bytes).unwrap_err(), Error::InvalidName(_)));
}

#[test]
fn padding() {
    let mut fields = vec![
        3, 1, b's', 0, 4, 0, 0, 0, b'P', b'i', b'n', b'g', 0, 0, 0, 0,
    ];
    fields.extend([3, 1, b's', 0, 4, 0, 0, 0, b'P', b'o', b'n', b'g', 0]);
    fields[14] = 7;
    let bytes = raw_header(&fields);
    assert_eq!(parse(&bytes).unwrap_err(), Error::PaddingNot0(7));
}

#[test]
fn destinations() {
    for (destination, unique) in [
        (":1.42", true),
        // The bus itself has a unique name that looks like a well-known one.
        ("org.freedesktop.DBus", true),
        ("org.zbus.Test", false),
    ] {
        let msg = Message::method_call("/", "Ping")
            .destination(destination)
            .build(&())
            .unwrap();
        let header = header(msg.data());
        match header.destination().unwrap() {
            BusName::Unique(name) if unique => assert_eq!(name, destination),
            BusName::WellKnown(name) if !unique => assert_eq!(name, destination),
            name => panic!("{destination} parsed as {name:?}"),
        }
    }
}

#[test]
fn primary_header() {
    let mut bytes = raw_header(&[]);
    assert_eq!(header(&bytes).message_type(), Type::MethodCall);

    // Unknown flags are kept, and any protocol version is taken, which only a received message
    // is checked for.
    bytes[2] = 0x9;
    bytes[3] = 2;
    let primary = header(&bytes).into_primary();
    assert_eq!(primary.flags().bits(), 0x9);
    assert_eq!(primary.protocol_version(), 2);

    // There's no primary header for an unknown type. Type 0 is invalid.
    bytes[1] = 5;
    assert!(parse_any_type(&bytes).unwrap().0.is_none());
    assert_eq!(parse(&bytes).unwrap_err(), Error::InvalidField);
    bytes[1] = 0;
    assert_eq!(parse_any_type(&bytes).unwrap_err(), Error::InvalidField);
    bytes[1] = 1;

    bytes[8..12].copy_from_slice(&[0; 4]);
    assert_eq!(parse(&bytes).unwrap_err(), Error::InvalidSerial);

    bytes[0] = b'x';
    assert_eq!(parse(&bytes).unwrap_err(), Error::IncorrectEndian);
    assert_eq!(parse(&[]).unwrap_err(), Error::OutOfBounds);
}

#[test]
fn fields_past_the_end() {
    let mut bytes = raw_header(&[3, 1, b's', 0, 4, 0, 0, 0, b'P', b'i', b'n', b'g', 0]);
    bytes.pop();
    assert_eq!(parse(&bytes).unwrap_err(), Error::OutOfBounds);

    // A string that claims to run past the end of the fields.
    let bytes = raw_header(&[3, 1, b's', 0, 5, 0, 0, 0, b'P', b'i', b'n', b'g', 0]);
    assert_eq!(parse(&bytes).unwrap_err(), Error::OutOfBounds);
}

/// The header fields are an array, so the specification limits them to 64 MiB. Parsing refuses
/// longer ones by their length, before it reads them.
#[test]
fn fields_longer_than_the_specification_allows() {
    for (len, expected) in [
        (MAX_ARRAY_LEN + 1, Error::ExcessData),
        (u32::MAX, Error::ExcessData),
        // As long as the specification allows, which leaves fields to read that aren't there.
        (MAX_ARRAY_LEN, Error::OutOfBounds),
    ] {
        let mut bytes = raw_header(&[]);
        bytes[MIN_MESSAGE_SIZE - 4..].copy_from_slice(&len.to_le_bytes());

        assert_eq!(parse(&bytes).unwrap_err(), expected, "{len}");
    }
}

/// Check that parsing `bytes` finds what decoding a [`Header`] from them through serde does.
fn assert_same(bytes: &[u8]) {
    let parsed = parse(bytes);
    let endian = match bytes.first() {
        Some(b'B') => BE,
        _ => LE,
    };
    let data = Data::new(bytes, Context::new(endian, 0));
    let decoded = data.deserialize::<Header<'_>>();

    // Decoding through serde skips the byte that ends a string without checking that it's
    // there, so it takes a header whose last string ends right where the bytes do, without
    // that byte, while the parser rejects any header that runs past the end of the bytes.
    if bytes.len() >= MIN_MESSAGE_SIZE {
        let fields_len = endian.read_u32(&bytes[MIN_MESSAGE_SIZE - 4..MIN_MESSAGE_SIZE]);
        if MIN_MESSAGE_SIZE + fields_len as usize > bytes.len() {
            assert!(parsed.is_err(), "{bytes:?}: {parsed:?}");

            return;
        }
    }

    match (parsed, decoded) {
        (Ok((primary, len, quick_fields)), Ok((decoded, decoded_len))) => {
            assert_eq!(len, decoded_len);
            let codes = field_codes(bytes, endian);
            let unknown = codes.contains(&FieldCode::Unknown);
            assert_eq!(quick_fields.unknown(), unknown, "{bytes:?}");
            // Neither checks all of the value of an unknown field.
            assert!(unknown || canonical_fields(bytes, &codes), "{bytes:?}");
            // SAFETY: `quick_fields` were parsed from `bytes`.
            let fields = unsafe { quick_fields.fields(bytes) };
            assert_eq_headers(&Header::new(primary, fields), &decoded, bytes);
        }
        (Err(_), Err(_)) => (),
        // Decoding through serde doesn't check that strings end with a 0, that no known field comes
        // twice, nor that the variant of an unknown one has exactly one type.
        (Err(Error::InvalidField), Ok(_))
            if !canonical_fields(bytes, &field_codes(bytes, endian)) => {}
        // The parser only skips the value of an unknown field, of which decoding through serde
        // checks more, and which it allows a level of nesting less.
        (Ok((_, _, quick_fields)), Err(e))
            if quick_fields.unknown()
                && (!is_valid(bytes)
                    || e == Error::MaxDepthExceeded(MaxDepthExceeded::Container)) => {}
        // Where zbus_utils is built for GVariant as well, as building the whole workspace with all
        // its features has it, the parser takes the maybe type of GVariant in the signature of the
        // body, which decoding through serde rejects.
        (Ok(_), Err(e)) if e == crate::wire::dbus::maybe_not_in_dbus() => (),
        (parsed, decoded) => panic!("{bytes:?}: parsed: {parsed:?}, decoded: {decoded:?}"),
    }
}

/// Whether the fields of the header in `bytes`, which decodes through serde and whose fields have
/// `codes`, are valid beyond what decoding through serde checks: whether their values are, and no
/// known field comes twice.
fn canonical_fields(bytes: &[u8], codes: &[FieldCode]) -> bool {
    // A handle counts as valid here. If it didn't, a handle that decodes as the number of a known
    // field would go unnoticed.
    if validate_header(bytes, u32::MAX).is_err() {
        return false;
    }
    let mut known = HashSet::new();

    codes
        .iter()
        .all(|code| *code == FieldCode::Unknown || known.insert(*code as u8))
}

/// The codes of the fields of the header in `bytes`, which decodes through serde.
fn field_codes(bytes: &[u8], endian: Endian) -> Vec<FieldCode> {
    let data = Data::new(bytes, Context::new(endian, 0));
    let (fields, _) = data
        .slice(MIN_MESSAGE_SIZE - 4..)
        .deserialize_for_signature::<_, Vec<(FieldCode, IgnoredAny)>>("a(yv)")
        .unwrap();

    fields.into_iter().map(|(code, _)| code).collect()
}

/// Whether the values in the header in `bytes` are valid, with no file descriptors for the handles
/// among them.
fn is_valid(bytes: &[u8]) -> bool {
    validate_header(bytes, 0).is_ok()
}

fn assert_eq_headers(parsed: &Header<'_>, decoded: &Header<'_>, bytes: &[u8]) {
    let (primary, decoded_primary) = (parsed.primary(), decoded.primary());
    assert_eq!(
        primary.endian_sig(),
        decoded_primary.endian_sig(),
        "{bytes:?}"
    );
    assert_eq!(primary.msg_type(), decoded_primary.msg_type(), "{bytes:?}");
    assert_eq!(primary.flags(), decoded_primary.flags(), "{bytes:?}");
    assert_eq!(
        primary.protocol_version(),
        decoded_primary.protocol_version(),
        "{bytes:?}"
    );
    assert_eq!(primary.body_len(), decoded_primary.body_len(), "{bytes:?}");
    assert_eq!(
        primary.serial_num(),
        decoded_primary.serial_num(),
        "{bytes:?}"
    );

    assert_eq!(parsed.path(), decoded.path(), "{bytes:?}");
    assert_eq!(parsed.interface(), decoded.interface(), "{bytes:?}");
    assert_eq!(parsed.member(), decoded.member(), "{bytes:?}");
    assert_eq!(parsed.error_name(), decoded.error_name(), "{bytes:?}");
    assert_eq!(parsed.reply_serial(), decoded.reply_serial(), "{bytes:?}");
    assert_eq!(parsed.destination(), decoded.destination(), "{bytes:?}");
    assert_eq!(parsed.sender(), decoded.sender(), "{bytes:?}");
    assert_eq!(parsed.signature(), decoded.signature(), "{bytes:?}");
    assert_eq!(parsed.unix_fds(), decoded.unix_fds(), "{bytes:?}");
}

/// The header of the message in `bytes`, which must be valid.
fn header(bytes: &[u8]) -> Header<'_> {
    let (primary, _, quick_fields) = parse(bytes).unwrap();
    // SAFETY: `quick_fields` were parsed from `bytes`.
    let fields = unsafe { quick_fields.fields(bytes) };
    // The fields borrow `quick_fields`, which goes out of scope, so they're copied.
    let fields = Fields {
        path: fields.path.map(|path| path.to_owned()),
        interface: fields.interface.map(|name| name.to_owned()),
        member: fields.member.map(|name| name.to_owned()),
        error_name: fields.error_name.map(|name| name.to_owned()),
        reply_serial: fields.reply_serial,
        destination: fields.destination.map(|name| name.to_owned()),
        sender: fields.sender.map(|name| name.to_owned()),
        signature: Cow::Owned(fields.signature.into_owned()),
        unix_fds: fields.unix_fds,
    };

    Header::new(primary, fields)
}

/// The length of the header at the start of `bytes`, which must be valid.
fn header_len(bytes: &[u8]) -> usize {
    let (_, len, _) = parse(bytes).unwrap();

    len
}

/// Like `raw_header`, but this puts each of `fields` on an 8-byte boundary. Every field has to
/// start on one.
fn header_of(fields: &[&[u8]]) -> Vec<u8> {
    let mut bytes = vec![];
    for field in fields {
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        bytes.extend(*field);
    }

    raw_header(&bytes)
}

/// A little-endian header of a method call, with `fields` as the bytes of its fields.
fn raw_header(fields: &[u8]) -> Vec<u8> {
    let mut bytes = vec![b'l', 1, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0];
    bytes.extend(u32::try_from(fields.len()).unwrap().to_le_bytes());
    bytes.extend(fields);

    bytes
}

/// The bytes of a field that says that 2 file descriptors go with the message.
#[cfg(feature = "comms")]
const UNIX_FDS: [u8; 8] = [9, 1, b'u', 0, 2, 0, 0, 0];
/// The bytes of a field that says that the message replies to the one with serial number 7.
#[cfg(feature = "comms")]
const REPLY_SERIAL: [u8; 8] = [5, 1, b'u', 0, 7, 0, 0, 0];

/// Headers with every field, of every type of message, and with unknown fields, in both byte
/// orders.
fn headers() -> Vec<Vec<u8>> {
    let mut headers = vec![];
    for endian in [Endian::Little, Endian::Big] {
        let call = Message::method_call("/org/zbus/Test", "Ping")
            .destination("org.zbus.Test")
            .interface("org.zbus.Test")
            .sender(":1.42")
            .endian(endian)
            .build(&(42u32, "Testtest"))
            .unwrap();
        let call_header = call.header();
        let signal = Message::signal("/org/zbus/Test", "org.zbus.Test", "PropertiesChanged")
            .sender(":1.42")
            .endian(endian)
            .build(&(
                "org.zbus.Test",
                HashMap::from([("Answer", Variant::from(42u32))]),
                vec!["Question"],
            ))
            .unwrap();
        let method_return = Message::method_return(&call_header)
            .sender("org.freedesktop.DBus")
            .build(&())
            .unwrap();
        let error = Message::error(&call_header, "org.zbus.Error")
            .build(&"kaboom")
            .unwrap();
        // A body of a single structure, whose signature the parser keeps apart from that of a
        // body of its fields.
        let one_structure = Message::method_call("/org/zbus/Test", "Ping")
            .endian(endian)
            .build(&((42u32, "Testtest"),))
            .unwrap();
        for msg in [&call, &signal, &method_return, &error, &one_structure] {
            headers.push(msg.data().bytes().to_vec());
        }

        // Every field at once, which the builder doesn't make: the number of file descriptors
        // is only set by passing them.
        let fields = Fields {
            path: Some("/org/zbus/Test".try_into().unwrap()),
            interface: Some("org.zbus.Test".try_into().unwrap()),
            member: Some("Ping".try_into().unwrap()),
            error_name: Some("org.zbus.Error".try_into().unwrap()),
            reply_serial: Some(7.try_into().unwrap()),
            destination: Some(BusName::WellKnown(
                WellKnownName::try_from("org.zbus.Test").unwrap(),
            )),
            sender: Some(UniqueName::try_from(":1.42").unwrap()),
            signature: Cow::Owned(Signature::try_from("a{sv}(is)").unwrap()),
            unix_fds: Some(1),
        };
        let mut primary = PrimaryHeader::new(Type::MethodCall, 0);
        primary.set_endian_sig(endian.into());
        let header = Header::new(primary.clone(), fields);
        let ctxt = Context::new(endian, 0);
        headers.push(to_bytes(ctxt, &header).unwrap().bytes().to_vec());

        // Unknown fields, of types that no known field has, among known ones. The length of each
        // array in the first is followed by padding, even that of the empty one.
        let path = ObjectPath::try_from("/org/zbus/Test").unwrap();
        let fields = vec![
            (
                10,
                Variant::from((vec![7i64], Vec::<i64>::new(), 7u8, "x", Signature::U8, 7i16)),
            ),
            (FieldCode::Path as u8, Variant::from(path)),
            (0x80, Variant::Variant(Box::new(Variant::from(7u32)))),
            (FieldCode::Member as u8, Variant::from("Ping")),
            (0xff, Variant::from(HashMap::from([("Answer", 42u32)]))),
            (10, Variant::from(vec![1u8, 2, 3])),
        ];
        headers.push(to_bytes(ctxt, &(primary, fields)).unwrap().bytes().to_vec());
    }

    headers
}

/// What the bytes of a header are changed to: the codes of the fields and of the types, what
/// names and paths are made of, and others.
const VALUES: [u8; 38] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 0x7f, 0x80, 0xff, b'B', b'l', b'o', b's', b'g', b'u', b'v',
    b'y', b'a', b'(', b')', b'{', b'}', b'm', b'h', b'.', b'/', b':', b'-', b'_', b'0', b'A', b'z',
    b' ',
];
