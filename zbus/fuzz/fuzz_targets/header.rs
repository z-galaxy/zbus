#![no_main]

use std::collections::HashSet;

use serde::de::IgnoredAny;
use zbus::{
    Message,
    message::{Header, Type},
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

    // The body of a message isn't looked at, except for where it ends.
    let (received, decoded) = match (received, decoded) {
        (Ok(received), Ok((decoded, len))) => {
            assert!(whole(&decoded, len, data, endian));

            (received, decoded)
        }
        (Err(_), Err(_)) => return,
        (Err(_), Ok((decoded, len))) if !whole(&decoded, len, data, endian) => return,
        // Decoding through serde looks up the file descriptor of a handle in a field that it
        // ignores, which the parser doesn't, and `data` comes with none.
        (Ok(_), Err(zbus::Error::UnknownFd)) => return,
        // Decoding a header through serde counts the structure of the header as a level of nesting,
        // where the parser starts from the array of the fields.
        (Ok(_), Err(zbus::Error::MaxDepthExceeded(_))) if !too_deep_alone(data, endian) => return,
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
        assert_eq!(new.body().data().bytes(), received.body().data().bytes());
    }
}

/// Whether a message whose header, `len` bytes long, decodes to `header` from the start of `data`,
/// in byte order `endian`, is whole, as a received message has to be beyond what decoding a header
/// through serde checks of its fields: of the only version of the protocol, with the fields that
/// its type requires, none of the known ones coming twice, with a 0 that ends each string and
/// signature in them, with a valid value of its type in the variant of each field that the parser
/// ignores, with padding of 0s after its header, with a body that ends where `data` does, and with
/// the file descriptors that its header says it brought, of which `data` has none.
fn whole(header: &Header<'_>, len: usize, data: &[u8], endian: Endian) -> bool {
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
        && canonical_fields(data, endian)
        && padded
        && ends
        && fds
}

/// Whether the fields of the header at the start of `data`, which decodes through serde, are what
/// the parser takes beyond what decoding through serde checks: values that the validator of bodies
/// takes, of which a 0 ends each string and signature, and in which the variant of each field is a
/// valid one of its type, with no known field coming twice.
fn canonical_fields(data: &[u8], endian: Endian) -> bool {
    let end = FIELDS_LEN.end + endian.read_u32(&data[FIELDS_LEN]) as usize;
    // From the serial number on, which starts on an 8-byte boundary as a body does, the header is a
    // `u` and an `a(yv)`.
    let fields = &data[SERIAL_START..end];
    let signature = zbus::Signature::try_from("ua(yv)").unwrap();
    // The message brings no file descriptors, so a handle makes it invalid here, where the parser
    // takes one in a field that it ignores. That's never asked, as decoding a header through serde
    // fails first on such a field, as it looks up the file descriptor, on Unix, and on the other
    // platforms, where a handle isn't a type, the parser rejects it too.
    // SAFETY: The body carries no file descriptors, and is checked before it's deserialized.
    let Ok(msg) = (unsafe {
        Message::signal("/org/zbus/Test", "org.zbus.Test", "Test")
            .endian(endian)
            .build_raw_body(
                fields,
                &signature,
                #[cfg(unix)]
                vec![],
            )
    }) else {
        return false;
    };
    let body = msg.body();
    if body.validate().is_err() {
        return false;
    }
    let Ok(((_, fields), _)) = body
        .data()
        .deserialize_for_signature::<_, (u32, Vec<(u8, IgnoredAny)>)>("(ua(yv))")
    else {
        return false;
    };
    let mut codes = HashSet::new();

    fields
        .iter()
        .all(|(code, _)| *code > UNIX_FDS || codes.insert(*code))
}

/// Whether the fields of the header at the start of `data` nest too deep for decoding them through
/// serde on their own, without the structure of the header around them.
fn too_deep_alone(data: &[u8], endian: Endian) -> bool {
    let end = FIELDS_LEN.end + endian.read_u32(&data[FIELDS_LEN]) as usize;
    let data = Data::new(&data[..end], Context::new(endian, 0));
    let fields = data
        .slice(FIELDS_LEN.start..)
        .deserialize_for_signature::<_, Vec<(u8, IgnoredAny)>>("a(yv)");

    matches!(fields, Err(zbus::Error::MaxDepthExceeded(_)))
}

/// Where the serial number lies in a message, on an 8-byte boundary.
const SERIAL_START: usize = 8;

/// The code of the last field that zbus knows (`FieldCode::UnixFDs`, which is `pub(crate)`).
const UNIX_FDS: u8 = 9;

/// Where the length of the body lies in a message.
const BODY_LEN: std::ops::Range<usize> = 4..8;

/// Where the length of the header fields lies in a message, which is followed by the fields.
const FIELDS_LEN: std::ops::Range<usize> = 12..16;
