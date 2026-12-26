#![no_main]

use std::collections::HashSet;

use serde::de::IgnoredAny;
use zbus::{
    Error, MaxDepthExceeded, Message,
    message::{FieldCode, Header, Type},
    names::UniqueName,
    wire::{
        BE, Endian, LE,
        serialized::{Context, Data},
    },
};

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let endian = match data.first() {
        Some(b'B') => BE,
        _ => LE,
    };
    check(data, endian);

    // The lengths that most inputs give their fields and their body don't match the bytes after
    // them. So each input is also checked with lengths that do, for the fuzzer to get to the fields
    // sooner: once with fields as long as the bytes after them and no body, and once with the
    // fields of the input and a body as long as the bytes after them.
    if let Some(fields_len) = data.len().checked_sub(FIELDS_LEN.end) {
        let mut data = data.to_vec();
        endian.write_u32(&mut data[BODY_LEN], 0);
        endian.write_u32(&mut data[FIELDS_LEN], fields_len.try_into().unwrap());
        check(&data, endian);
    }
    if let Some(fields_len) = data.get(FIELDS_LEN) {
        // The body starts on an 8-byte boundary after the fields.
        let body_start =
            (FIELDS_LEN.end + endian.read_u32(fields_len) as usize).next_multiple_of(8);
        if let Some(body_len) = data.len().checked_sub(body_start) {
            let mut data = data.to_vec();
            endian.write_u32(&mut data[BODY_LEN], body_len.try_into().unwrap());
            check(&data, endian);
        }
    }
});

/// Check that a message decoded from `data` has the header that decoding a `Header` from it through
/// serde gives.
fn check(data: &[u8], endian: Endian) {
    let ctxt = Context::new(endian, 0);
    let received = Message::from_parts(
        data.to_vec(),
        #[cfg(unix)]
        &mut vec![],
    );
    let encoded = Data::new(data, ctxt);
    let decoded = encoded.deserialize::<Header<'_>>();

    // A bus passes on each message that `Body::validate` finds valid, along with the fields that
    // zbus doesn't know, so those have to be valid too.
    if let Ok(received) = &received
        && received.body().validate().is_ok()
    {
        assert!(is_valid(data, endian));
    }

    // Decoding through serde skips the byte that ends a string without checking that it's there,
    // so it takes a header whose last string ends right where the bytes do, without that byte,
    // while a message is never decoded from bytes that its header runs past.
    if data.len() >= FIELDS_LEN.end {
        let fields_len = endian.read_u32(&data[FIELDS_LEN]);
        if FIELDS_LEN.end + fields_len as usize > data.len() {
            assert!(received.is_err());

            return;
        }
    }

    let decoded = decoded.map(|(header, len)| (header, len, field_codes(data, endian)));

    // The body of a message isn't looked at, except for where it ends.
    let (received, decoded, codes) = match (received, decoded) {
        (Ok(received), Ok((decoded, len, codes))) => {
            assert!(whole(&decoded, len, &codes, data, endian));

            (received, decoded, codes)
        }
        (Err(_), Err(_)) => return,
        (Err(_), Ok((decoded, len, codes)))
            if !whole(&decoded, len, &codes, data, endian) || !is_valid(data, endian) =>
        {
            return;
        }
        // The value of a field with an unknown code is only skipped as a message is received, while
        // decoding through serde checks more of it, and allows it a level of nesting less.
        (Ok(_), Err(e))
            if !is_valid(data, endian)
                || e == Error::MaxDepthExceeded(MaxDepthExceeded::Container) =>
        {
            return;
        }
        (received, decoded) => panic!(
            "decoded as a message: {:?}, as a header: {:?}",
            received.map(|_| ()),
            decoded.map(|_| ()),
        ),
    };

    let primary = received.primary_header();
    let decoded_primary = decoded.primary();
    assert_eq!(primary.endian_sig(), decoded_primary.endian_sig());
    assert_eq!(primary.msg_type(), decoded_primary.msg_type());
    assert_eq!(primary.flags(), decoded_primary.flags());
    assert_eq!(
        primary.protocol_version(),
        decoded_primary.protocol_version()
    );
    assert_eq!(primary.body_len(), decoded_primary.body_len());
    assert_eq!(primary.serial_num(), decoded_primary.serial_num());

    let header = received.header();
    assert_eq!(header.path(), decoded.path());
    assert_eq!(header.interface(), decoded.interface());
    assert_eq!(header.member(), decoded.member());
    assert_eq!(header.error_name(), decoded.error_name());
    assert_eq!(header.reply_serial(), decoded.reply_serial());
    assert_eq!(header.destination(), decoded.destination());
    assert_eq!(header.sender(), decoded.sender());
    assert_eq!(header.signature(), decoded.signature());
    assert_eq!(header.unix_fds(), decoded.unix_fds());
    let unknown = codes.contains(&FieldCode::Unknown);
    assert_eq!(received.has_unknown_header_fields(), unknown);

    // A bus that sets the sender of the message gets the same header but for its sender, which a
    // recipient reads from the bytes of the new message as well. `Message::with_sender` is
    // deprecated, and checked until zbus 7 removes it.
    let sender = UniqueName::from_static_str_unchecked(":busd.42");
    #[allow(deprecated)]
    let new = received.with_sender(&sender).unwrap();
    let reread = Message::from_parts(
        new.data().to_vec(),
        #[cfg(unix)]
        &mut vec![],
    )
    .unwrap();
    for new in [&new, &reread] {
        let new_header = new.header();
        assert_eq!(new_header.sender(), Some(&sender));
        assert_eq!(new_header.path(), header.path());
        assert_eq!(new_header.interface(), header.interface());
        assert_eq!(new_header.member(), header.member());
        assert_eq!(new_header.error_name(), header.error_name());
        assert_eq!(new_header.reply_serial(), header.reply_serial());
        assert_eq!(new_header.destination(), header.destination());
        assert_eq!(new_header.signature(), header.signature());
        assert_eq!(new_header.unix_fds(), header.unix_fds());
        assert_eq!(new.has_unknown_header_fields(), unknown);
        assert_eq!(new.body().data().bytes(), received.body().data().bytes());
        assert_eq!(
            new.body().validate().is_ok(),
            received.body().validate().is_ok()
        );
    }
}

/// Whether a message whose header, `len` bytes long, decodes to `header` from the start of `data`,
/// in byte order `endian`, is whole, as a received message has to be beyond what decoding a header
/// through serde checks of its fields: of the only version of the protocol, with the fields that
/// its type requires, all of them canonical, with padding of 0s after its header, with a body that
/// ends where `data` does, and with the file descriptors that its header says it brought, of which
/// `data` has none.
///
/// `codes` holds the code of each field in the bytes of the header, in order. Unlike `header`, it
/// tells of the fields that come twice, and of those with an unknown code.
fn whole(
    header: &Header<'_>,
    len: usize,
    codes: &[FieldCode],
    data: &[u8],
    endian: Endian,
) -> bool {
    let required = match header.message_type() {
        Type::MethodCall => header.path().is_some() && header.member().is_some(),
        Type::MethodReturn => header.reply_serial().is_some(),
        Type::Error => header.error_name().is_some() && header.reply_serial().is_some(),
        Type::Signal => {
            header.path().is_some() && header.interface().is_some() && header.member().is_some()
        }
    };
    let padded = data
        .get(len..len.next_multiple_of(8))
        .is_some_and(|padding| padding.iter().all(|byte| *byte == 0));
    let body_len = header.primary().body_len() as usize;
    let ends = len.next_multiple_of(8).checked_add(body_len) == Some(data.len());
    let fds = !cfg!(unix) || header.unix_fds().unwrap_or(0) == 0;

    header.primary().protocol_version() == 1
        && required
        && canonical_fields(codes, data, endian)
        && padded
        && ends
        && fds
}

/// Whether no known field comes twice in the header at the start of `data`, which decodes through
/// serde and whose fields have `codes`, and the values of its fields are valid, unless it has an
/// unknown one, whose value is only skipped as a message is received.
fn canonical_fields(codes: &[FieldCode], data: &[u8], endian: Endian) -> bool {
    let mut known = HashSet::new();
    let repeated = codes
        .iter()
        .any(|code| *code != FieldCode::Unknown && !known.insert(*code as u8));
    let unknown = codes.contains(&FieldCode::Unknown);

    !repeated && (unknown || is_valid(data, endian))
}

/// The codes of the fields in the header at the start of `data`, which decodes through serde.
fn field_codes(data: &[u8], endian: Endian) -> Vec<FieldCode> {
    let encoded = Data::new(data, Context::new(endian, 0));
    let (fields, _) = encoded
        .slice(FIELDS_LEN.start..)
        .deserialize_for_signature::<_, Vec<(FieldCode, IgnoredAny)>>("a(yv)")
        .unwrap();

    fields.into_iter().map(|(code, _)| code).collect()
}

/// Whether the values in the header at the start of `data` are valid, as those of a body would be,
/// with no file descriptors for the handles among them.
fn is_valid(data: &[u8], endian: Endian) -> bool {
    let end = FIELDS_LEN.end + endian.read_u32(&data[FIELDS_LEN]) as usize;
    let header = &data[..end];
    // SAFETY: The body, which may be invalid, is only checked.
    let msg = unsafe {
        Message::signal("/", "org.zbus.Test", "Test")
            .endian(endian)
            .build_raw_body(
                header,
                "yyyyuua(yv)",
                #[cfg(unix)]
                vec![],
            )
    }
    .unwrap();

    msg.body().validate().is_ok()
}

/// Where the length of the body lies in a message.
const BODY_LEN: std::ops::Range<usize> = 4..8;

/// Where the length of the header fields lies in a message, which is followed by the fields.
const FIELDS_LEN: std::ops::Range<usize> = 12..16;
