#[cfg(unix)]
use crate::Fd;
use crate::Signature;
use std::num::NonZeroU32;
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use test_log::test;

use super::{MAX_MESSAGE_SIZE, Message, Received, Sequence, Type, parser};
use crate::{
    Error, Structure,
    wire::{Endian, StructureBuilder, serialized::Data},
};

#[test]
fn test() {
    #[cfg(unix)]
    let stdout = std::io::stdout();
    let m = Message::method_call("/", "do")
        .sender(":1.72")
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
    assert!(matches!(body.unwrap_err(), Error::SignatureMismatch(..)));

    assert_eq!(m.to_string(), "Method call do from :1.72");
    let r = Message::method_return(&m.header())
        .build(&("all fine!"))
        .unwrap();
    assert_eq!(r.to_string(), "Method return");
    let e = Message::error(&m.header(), "org.freedesktop.zbus.Error")
        .build(&("kaboom!", 32))
        .unwrap();
    assert_eq!(e.to_string(), "Error org.freedesktop.zbus.Error: kaboom!");
}

#[test]
fn error_for_serial() {
    let call = Message::method_call("/", "do")
        .sender(":1.72")
        .serial(NonZeroU32::new(5).unwrap())
        .build(&())
        .unwrap();
    let name = "org.freedesktop.zbus.Error";
    let from_header = Message::error(&call.header(), name)
        .build(&("kaboom!", 32))
        .unwrap();
    let sender = call.header().sender().unwrap().clone();
    let serial = call.header().primary().serial_num();

    let from_serial = Message::error_for_serial(sender, serial, name)
        .build(&("kaboom!", 32))
        .unwrap();

    let (expected, got) = (from_header.header(), from_serial.header());
    assert_eq!(got.message_type(), Type::Error);
    assert_eq!(got.destination(), expected.destination());
    assert_eq!(got.reply_serial(), Some(serial));
    assert_eq!(got.reply_serial(), expected.reply_serial());
    assert_eq!(got.error_name(), expected.error_name());
    assert_eq!(
        from_serial.body().deserialize::<(String, i32)>().unwrap(),
        from_header.body().deserialize::<(String, i32)>().unwrap(),
    );
    assert_eq!(
        from_serial.body().signature(),
        from_header.body().signature()
    );
}

/// Adding a sender fails where it would take the header fields past the 64 MiB that the
/// specification allows an array.
#[cfg(feature = "bus-impl")]
#[test]
fn with_sender_past_the_limit_of_the_header_fields() {
    use crate::{names::UniqueName, wire::MAX_ARRAY_LEN};

    let max = MAX_ARRAY_LEN as usize;
    // A path that leaves the header fields, with the member after it, 3 bytes short of 64 MiB.
    let path = format!("/{}", "a".repeat(max - 26));
    let msg = Message::method_call(path.as_str(), "Test")
        .build(&())
        .unwrap();
    let bytes = msg.data().bytes();
    let fields_len = msg.data().context().endian().read_u32(&bytes[12..16]) as usize;
    assert_eq!(fields_len, max - 3);

    let sender = UniqueName::try_from(":1.7").unwrap();
    #[allow(deprecated)]
    let error = msg.with_sender(&sender).unwrap_err();
    assert_eq!(error, Error::ExcessData);
}

#[cfg(feature = "bus-impl")]
#[test]
fn with_sender() {
    use crate::{
        names::UniqueName,
        wire::{BE, LE},
    };

    let sender = UniqueName::try_from(":busd.42").unwrap();
    for endian in [LE, BE] {
        #[cfg(unix)]
        let stdout = std::io::stdout();
        let call = || {
            Message::method_call("/org/zbus/Test", "Test")
                .destination("org.zbus.Test")
                .interface("org.zbus.Test")
                .endian(endian)
        };
        let built = call().build(&(7u32, "seven")).unwrap();
        let messages = [
            // Without a sender field, as most peers send messages to a bus.
            built.clone(),
            Message::signal("/org/zbus/Test", "org.zbus.Test", "Test")
                .endian(endian)
                .build(&())
                .unwrap(),
            Message::method_return(&built.header())
                .endian(endian)
                .build(&[7u8; 13])
                .unwrap(),
            Message::error(&built.header(), "org.zbus.Error")
                .endian(endian)
                .build(&"seven")
                .unwrap(),
            #[cfg(unix)]
            call().build(&(Fd::from(&stdout), 7u8)).unwrap(),
            // With another sender field, before the signature field, and with the same one.
            call().sender(":1.7").build(&"seven").unwrap(),
            call().sender(sender.clone()).build(&"seven").unwrap(),
            // With another sender field, as its last field, as the message has no body.
            Message::method_return(&built.header())
                .sender(":1.7")
                .endian(endian)
                .build(&())
                .unwrap(),
        ];
        for msg in messages {
            // A match rule finds the arguments of the new message, although they lie elsewhere.
            let args = [0, 1].map(|index| msg.arg(index));
            #[allow(deprecated)]
            let new = msg.with_sender(&sender).unwrap();
            assert_eq!([0, 1].map(|index| new.arg(index)), args);
            assert_eq!(new.header().sender(), Some(&sender));
            assert_eq!(new.body().data().bytes(), msg.body().data().bytes());
            assert_eq!(new.recv_position(), msg.recv_position());
            new.body().validate().unwrap();

            // The header is that of the message built with the sender, and a recipient reads
            // the same from the bytes of the new message.
            let header = msg.header();
            let signature = header.signature().clone();
            #[cfg(unix)]
            let fds = msg
                .data()
                .fds()
                .iter()
                .map(|fd| fd.try_to_owned().unwrap().into())
                .collect();
            let builder = super::Builder::from(header).sender(sender.clone());
            // SAFETY: The body and its file descriptors are those of a built message.
            let expected = unsafe {
                builder.build_raw_body(
                    msg.body().data().bytes(),
                    signature,
                    #[cfg(unix)]
                    fds,
                )
            }
            .unwrap();
            let received = Message::from_raw_parts(new.data().clone(), 0).unwrap();
            for header in [new.header(), received.header()] {
                assert_eq!(format!("{header:?}"), format!("{:?}", expected.header()));
            }
            #[cfg(unix)]
            assert_eq!(new.data().fds().len(), msg.data().fds().len());
        }
    }
}

/// A message that nothing else holds gets its position in place, and one held elsewhere
/// becomes a new message, which leaves the position of the one held elsewhere as it was. One that
/// is at the position already isn't copied.
#[cfg(feature = "comms")]
#[test]
fn at_position() {
    use std::sync::Arc;

    use super::Sequence;

    let msg = Message::method_call("/", "Test").build(&()).unwrap();
    let held = msg.clone();

    let msg = msg.at_position(0);
    assert!(Arc::ptr_eq(&msg.inner, &held.inner));

    let msg = msg.at_position(1);
    assert_eq!(msg.recv_position(), Sequence { recv_seq: 1 });
    assert_eq!(held.recv_position(), Sequence::default());
    assert!(!Arc::ptr_eq(&msg.inner, &held.inner));
    assert_eq!(msg.data().bytes(), held.data().bytes());

    drop(held);
    let inner = Arc::as_ptr(&msg.inner);
    let msg = msg.at_position(2);
    assert_eq!(msg.recv_position(), Sequence { recv_seq: 2 });
    assert_eq!(Arc::as_ptr(&msg.inner), inner, "the message was copied");
}

#[test]
fn invalid_path_field() {
    // `/org.zbus/Test` is not a valid object path, so a message with it as its path is
    // rejected as it's received, rather than reading its header failing later.
    let m = Message::method_call("/org/zbus/Test", "Ping")
        .build(&())
        .unwrap();
    let mut bytes = m.data().bytes().to_vec();
    let path = bytes
        .windows(14)
        .position(|w| w == b"/org/zbus/Test")
        .unwrap();
    bytes[path + 4] = b'.';
    let data = Data::new(bytes, m.data().context());

    let error = Message::from_raw_parts(data, 0).unwrap_err();
    assert_eq!(error, Error::InvalidObjectPath);
}

#[test]
fn protocol_version() {
    let m = Message::method_call("/org/zbus/Test", "Ping")
        .build(&())
        .unwrap();
    let mut bytes = m.data().bytes().to_vec();
    bytes[3] = 2;
    let data = Data::new(bytes, m.data().context());

    let error = Message::from_raw_parts(data, 0).unwrap_err();
    assert_eq!(error, Error::InvalidField);
}

/// A message of an unknown type is one to ignore if the rest of it is well-formed. There's no
/// `Message` for it. The specification defines type 0 as invalid.
#[test]
fn unknown_types() {
    let m = Message::method_call("/org/zbus/Test", "Ping")
        .build(&())
        .unwrap();
    let of_type = |msg_type| {
        let mut bytes = m.data().bytes().to_vec();
        bytes[1] = msg_type;

        bytes
    };
    let received = |bytes: Vec<u8>| -> crate::Result<Option<Message>> {
        let received = Received::check(
            &bytes,
            #[cfg(unix)]
            0,
        )?;

        // SAFETY: `bytes` are those that were just checked.
        Ok(unsafe {
            received.into_message(
                bytes,
                #[cfg(unix)]
                vec![],
                0,
            )
        })
    };

    for msg_type in [5, 255] {
        let bytes = of_type(msg_type);
        assert!(received(bytes.clone()).unwrap().is_none(), "{msg_type}");
        let data = Data::new(bytes, m.data().context());
        let error = Message::from_raw_parts(data, 0).unwrap_err();
        assert_eq!(error, Error::InvalidField, "{msg_type}");
    }

    assert_eq!(received(of_type(0)).unwrap_err(), Error::InvalidField);
    let mut malformed = of_type(5);
    let path = malformed
        .windows(14)
        .position(|w| w == b"/org/zbus/Test")
        .unwrap();
    malformed[path] = b'.';
    assert_eq!(received(malformed).unwrap_err(), Error::InvalidObjectPath);
}

#[test]
fn required_fields() {
    // A method call with only the fields that it requires, which aren't those that another
    // type of message requires.
    let m = Message::method_call("/org/zbus/Test", "Ping")
        .build(&())
        .unwrap();
    Message::from_raw_parts(m.data().clone(), 0).unwrap();
    for msg_type in [Type::MethodReturn, Type::Error, Type::Signal] {
        let mut bytes = m.data().bytes().to_vec();
        bytes[1] = msg_type as u8;
        let data = Data::new(bytes, m.data().context());

        let error = Message::from_raw_parts(data, 0).unwrap_err();
        assert_eq!(error, Error::MissingField, "{msg_type:?}");
    }

    // The builder makes a reply without a reply serial, if asked to.
    let reply = Message::method_return(&m.header())
        .reply_serial(None)
        .build(&())
        .unwrap();
    let error = Message::from_raw_parts(reply.data().clone(), 0).unwrap_err();
    assert_eq!(error, Error::MissingField);
}

#[test]
fn body_padding() {
    let m = Message::method_call("/org/zbus/Test", "Ping")
        .build(&"Pong")
        .unwrap();
    let (_, header_len, _) = parser::parse(m.data()).unwrap();
    assert_ne!(
        header_len, m.inner.body_offset,
        "the header needs no padding"
    );

    let mut bytes = m.data().bytes().to_vec();
    bytes[header_len] = 7;
    let data = Data::new(bytes, m.data().context());
    let error = Message::from_raw_parts(data, 0).unwrap_err();
    assert_eq!(error, Error::PaddingNot0(7));

    // Bytes that end with the header, without the padding after it.
    let bytes = m.data().bytes()[..header_len].to_vec();
    let data = Data::new(bytes, m.data().context());
    let error = Message::from_raw_parts(data, 0).unwrap_err();
    assert_eq!(error, Error::OutOfBounds);
}

#[cfg(unix)]
#[test]
fn missing_fds() {
    let stdout = std::io::stdout();
    let m = Message::method_call("/org/zbus/Test", "Ping")
        .build(&(Fd::from(&stdout), Fd::from(&stdout)))
        .unwrap();
    let fds = m
        .data()
        .fds()
        .iter()
        .map(|fd| fd.try_clone().unwrap())
        .collect::<Vec<_>>();
    let bytes = m.data().bytes().to_vec();
    let data = Data::new_fds(bytes.clone(), m.data().context(), fds);
    Message::from_raw_parts(data, 0).unwrap();

    let fds = vec![m.data().fds()[0].try_clone().unwrap()];
    let data = Data::new_fds(bytes, m.data().context(), fds);
    let error = Message::from_raw_parts(data, 0).unwrap_err();
    assert!(matches!(error, Error::MissingParameter(_)), "{error:?}");
}

/// A message made of the bytes of another is the same message, in either byte order. Bytes
/// that end before or after where the header says that the message ends are an error.
#[test]
fn from_parts() {
    for endian in [Endian::Little, Endian::Big] {
        let msg = Message::method_call("/org/zbus/Test", "Test")
            .interface("org.zbus.Test")
            .endian(endian)
            .build(&(7u32, "seven"))
            .unwrap();
        let bytes = msg.data().to_vec();

        let copy = Message::from_parts(
            bytes.clone(),
            #[cfg(unix)]
            &mut vec![],
        )
        .unwrap();
        assert_eq!(copy.data().bytes(), msg.data().bytes());
        assert_eq!(copy.data().context().endian(), endian);
        assert_eq!(
            format!("{:?}", copy.header()),
            format!("{:?}", msg.header())
        );
        let body: (u32, String) = copy.body().deserialize().unwrap();
        assert_eq!(body, (7, "seven".to_string()));
        assert_eq!(copy.recv_position(), Sequence::default());

        // Too few bytes for a primary header, and for the whole message, and too many.
        for (bytes, expected) in [
            (bytes[..10].to_vec(), Error::OutOfBounds),
            (bytes[..bytes.len() - 1].to_vec(), Error::OutOfBounds),
            ([&bytes[..], &[0]].concat(), Error::ExcessData),
        ] {
            let error = Message::from_parts(
                bytes,
                #[cfg(unix)]
                &mut vec![],
            )
            .unwrap_err();

            assert_eq!(error, expected);
        }
    }
}

/// The specification limits the signature of a body to 255 bytes. So a body has 255 values at most.
#[test]
fn body_with_a_signature_longer_than_the_specification_allows() {
    let build = |num_values| {
        let body = (0..num_values)
            .fold(StructureBuilder::new(), |builder, _| builder.add_field(0u8))
            .build()
            .unwrap();
        Message::method_call("/", "Test").build(&body)
    };

    let msg = build(255).unwrap();
    let body = msg.body();
    assert_eq!(body.signature().to_string_no_parens(), "y".repeat(255));
    let values: Structure<'_> = body.deserialize().unwrap();
    assert_eq!(values.fields().len(), 255);

    assert_eq!(build(256).unwrap_err(), Error::ExcessData);
}

/// Making a message of its bytes fails if they exceed the 128 MiB that the specification allows
/// a message, even where they aren't checked to end where the header says.
#[test]
fn from_bytes_longer_than_the_specification_allows() {
    let msg = Message::method_call("/", "Test").build(&()).unwrap();
    // Zeros past the message, which the allocator hands over without writing them.
    let mut bytes = vec![0; MAX_MESSAGE_SIZE + 1];
    bytes[..msg.data().len()].copy_from_slice(msg.data().bytes());
    let data = Data::new(bytes, msg.data().context());

    // SAFETY: Nothing in it is unsafe.
    #[allow(deprecated)]
    let error = unsafe { Message::from_bytes(data) }.unwrap_err();
    assert_eq!(error, Error::ExcessData);
}

/// A message made of bytes takes as many of the first file descriptors as its header counts,
/// and leaves the others for the messages after it. A message whose header counts more than
/// there are, or that is invalid, is an error that takes none of them.
#[cfg(unix)]
#[test]
fn from_parts_with_fds() {
    let stdout = std::io::stdout();
    let fd = || Fd::from(&stdout);
    let msgs = [
        Message::method_call("/", "Two")
            .build(&(fd(), fd()))
            .unwrap(),
        Message::method_call("/", "None").build(&()).unwrap(),
        Message::method_call("/", "One").build(&fd()).unwrap(),
    ];
    // The descriptors of the three messages, and one more for a message after them.
    let mut fds: Vec<OwnedFd> = (0..4).map(|_| std::io::pipe().unwrap().0.into()).collect();
    let raw: Vec<_> = fds.iter().map(AsRawFd::as_raw_fd).collect();

    for (msg, expected) in msgs.iter().zip([&raw[..2], &[], &raw[2..3]]) {
        let copy = Message::from_parts(msg.data().to_vec(), &mut fds).unwrap();

        let taken: Vec<_> = copy
            .data()
            .fds()
            .iter()
            .map(|fd| fd.as_fd().as_raw_fd())
            .collect();
        assert_eq!(taken, expected);
    }
    let left: Vec<_> = fds.iter().map(AsRawFd::as_raw_fd).collect();
    assert_eq!(left, &raw[3..]);

    // A message that counts two descriptors, of which one is there, and one that counts the
    // one that is there, but whose protocol version doesn't exist.
    let mut invalid = msgs[2].data().to_vec();
    invalid[3] = 2;
    for bytes in [msgs[0].data().to_vec(), invalid] {
        let error = Message::from_parts(bytes, &mut fds).unwrap_err();

        assert!(
            matches!(error, Error::MissingParameter(_) | Error::InvalidField),
            "{error:?}"
        );
        assert_eq!(fds.len(), 1, "a descriptor was taken");
    }
}

/// Bytes that don't start with a valid message are an error.
#[test]
fn from_parts_invalid() {
    let msg = Message::method_call("/", "Test").build(&()).unwrap();
    // An unknown endian signature, and a protocol version that doesn't exist.
    for (at, byte, expected) in [
        (0, b'x', Error::IncorrectEndian),
        (3, 2, Error::InvalidField),
    ] {
        let mut bytes = msg.data().to_vec();
        bytes[at] = byte;

        let error = Message::from_parts(
            bytes,
            #[cfg(unix)]
            &mut vec![],
        )
        .unwrap_err();

        assert_eq!(error, expected);
    }

    // A method call with nothing but its path, and one whose path holds an array of 4 bytes.
    for (field, expected) in [
        (
            &b"\x01\x01o\x00\x01\x00\x00\x00/\x00"[..],
            Error::MissingField,
        ),
        (
            &b"\x01\x02ay\x00\x00\x00\x00\x04\x00\x00\x00abcd"[..],
            Error::InvalidField,
        ),
    ] {
        let mut bytes = vec![b'l', 1, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0];
        bytes.extend_from_slice(&(field.len() as u32).to_le_bytes());
        bytes.extend_from_slice(field);
        // The empty body starts on an 8-byte boundary.
        bytes.resize(bytes.len().next_multiple_of(8), 0);

        let error = Message::from_parts(
            bytes,
            #[cfg(unix)]
            &mut vec![],
        )
        .unwrap_err();

        assert_eq!(error, expected);
    }
}

/// A message tells whether it has header fields that zbus doesn't know, which its header leaves
/// out.
#[test]
fn unknown_header_fields() {
    // The highest code that zbus knows, that of the number of file descriptors.
    let known = received_with(&[9, 1, b'u', 0, 0, 0, 0, 0], &[]);
    for msg in [with_body(&"a"), known] {
        assert!(!msg.has_unknown_header_fields(), "{msg:?}");
    }

    // The lowest code that it doesn't know, and the highest.
    for code in [10, 255] {
        let msg = received_with(&[code, 1, b'y', 0, 7], &[]);

        assert!(msg.has_unknown_header_fields(), "{code}");
        assert_eq!(msg.header().member().unwrap(), "m", "{code}");
    }
}

/// The value of a header field that zbus doesn't know is only checked along with the body.
#[test]
fn validating_unknown_header_fields() {
    // An object path, and one that isn't.
    for (path, valid) in [(b'/', true), (b'a', false)] {
        let msg = received_with(&[10, 1, b'o', 0, 1, 0, 0, 0, path, 0], &[]);

        assert_eq!(msg.body().validate().is_ok(), valid);
    }
}

/// Off Unix, file descriptors in a body are read as the `u32`s that they are in the bytes of the
/// message. So are those in a variant.
#[cfg(not(unix))]
#[test]
fn file_descriptors_in_a_body() {
    use crate::{Variant, as_variant, message::Header};

    let msg = received(b"ah", &[4, 0, 0, 0, 7, 0, 0, 0]);
    assert_eq!(msg.header().signature(), "au");
    let (header, _) = msg.data().deserialize::<Header<'_>>().unwrap();
    assert_eq!(header.signature(), "au");
    assert_eq!(msg.body().signature(), "au");
    assert_eq!(msg.body().deserialize::<Vec<u32>>().unwrap(), [7]);

    let body = received(b"v", &[1, b'h', 0, 0, 7, 0, 0, 0]).body();
    assert_eq!(body.deserialize::<Variant<'_>>().unwrap(), Variant::U32(7));
    // Expecting a `u32` in the variant is an error, as it is on Unix.
    let value = body.deserialize::<as_variant::Deserialize<'_, u32>>();
    assert!(value.is_err());
    // An empty array, so only the signature has the type.
    let body = received(
        b"v",
        &[4, b'a', b'(', b'h', b')', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    )
    .body();
    let array = body.deserialize::<Variant<'_>>().unwrap();
    assert_eq!(array.value_signature(), "a(u)");
}

/// A body is sent as the values that it holds, one after the other, and read back with the
/// signature of what it was built from: a structure that is the whole body is its fields, but
/// a body of one structure stays one.
#[test]
fn body_signatures() {
    use crate::signature;

    let su = signature!("(su)");
    let one_structure = Signature::structure([su.clone()]);
    let cases = [
        (with_body(&()), "", Signature::Unit),
        (with_body(&"a"), "s", Signature::Str),
        // A single value in a tuple is the value alone.
        (with_body(&("a",)), "s", Signature::Str),
        (with_body(&("a", 7u32)), "su", su.clone()),
        (with_body(&pair()), "su", su.clone()),
        (with_body(&(pair(),)), "(su)", one_structure.clone()),
        (
            with_body(&((pair(),),)),
            "((su))",
            Signature::structure([Signature::structure([su.clone()])]),
        ),
        (with_body(&Wrapper { pair: pair() }), "(su)", one_structure),
    ];

    for (msg, sent, reported) in cases {
        assert_eq!(sent_signature(&msg), sent);
        assert_eq!(msg.body().signature(), &reported, "{sent}");
        assert_eq!(msg.header().signature(), &reported, "{sent}");
    }
}

/// A body of one structure has the bytes of a body of its fields: only the signature tells
/// them apart.
#[test]
fn one_structure_and_its_fields_have_the_same_bytes() {
    let one = with_body(&(pair(),));
    let fields = with_body(&pair());

    assert_eq!(one.body().data().bytes(), fields.body().data().bytes());
}

/// A received body of one structure, `(su)`, is told from one of its fields, `su`, and either
/// deserializes into the structure, or into its fields, as a peer's body may have either.
#[test]
fn received_body_of_one_structure() {
    let su = crate::signature!("(su)");

    for (signature, reported, fields) in [
        (&b"(su)"[..], Signature::structure([su.clone()]), 1),
        (b"su", su, 2),
    ] {
        let msg = received(signature, &[1, 0, 0, 0, b'a', 0, 0, 0, 7, 0, 0, 0]);
        let body = msg.body();
        let name = String::from_utf8_lossy(signature);

        assert_eq!(body.signature(), &reported, "{name}");
        let structure: crate::Structure<'_> = body.deserialize().unwrap();
        assert_eq!(structure.fields().len(), fields, "{name}");
        assert_eq!(body.deserialize::<Pair>().unwrap(), pair(), "{name}");
        assert_eq!(body.deserialize::<(Pair,)>().unwrap(), (pair(),), "{name}");
        let (s, u) = body.deserialize::<(String, u32)>().unwrap();
        assert_eq!((s.as_str(), u), ("a", 7), "{name}");
        let crate::DynamicTuple((s, u)) = body
            .deserialize::<crate::DynamicTuple<(String, u32)>>()
            .unwrap();
        assert_eq!((s.as_str(), u), ("a", 7), "{name}");
    }
}

/// The fields of a structure keep their signatures, of which a structure of one field isn't
/// that field's, as their alignments differ, whether in a body or not.
#[test]
fn nested_structures_keep_their_signatures() {
    use crate::wire::{DynamicTuple, LE, serialized::Context, to_bytes};

    let msg = with_body(&((7u32,), (9u32,)));
    let msg = received(sent_signature(&msg).as_bytes(), msg.body().data().bytes());
    assert!(
        msg.body()
            .deserialize::<DynamicTuple<(u32, u32)>>()
            .is_err()
    );
    let DynamicTuple(fields) = msg
        .body()
        .deserialize::<DynamicTuple<((u32,), (u32,))>>()
        .unwrap();
    assert_eq!(fields, ((7,), (9,)));

    let data = to_bytes(Context::new(LE, 4), &(7u32,)).unwrap();
    assert!(
        data.deserialize_for_dynamic_signature::<_, u32>("(u)")
            .is_err()
    );

    // A body of a single value still deserializes into a structure of the value alone.
    let msg = with_body(&7u32);
    assert_eq!(msg.body().deserialize::<(u32,)>().unwrap(), (7,));
}

/// An empty tuple struct (`struct Empty();`) is the body of a message without arguments.
#[test]
fn body_of_an_empty_tuple_struct() {
    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize, crate::Type)]
    struct Empty();

    let msg = with_body(&Empty());
    assert_eq!(sent_signature(&msg), "");
    assert_eq!(msg.body().deserialize::<Empty>().unwrap(), Empty());

    // This message has an argument.
    let msg = with_body(&7u32);
    msg.body().deserialize::<Empty>().unwrap_err();
}

/// The structure of a body's arguments isn't a container on the wire: a body of the deepest
/// structure that a signature can hold, alone or after another argument, deserializes as
/// [`Body::validate`] takes it, and a message can be built with it.
#[test]
fn deepest_structures_in_a_body() {
    let deepest = [vec![b'('; 32], vec![b'u'], vec![b')'; 32]].concat();

    for (signature, body) in [
        (deepest.clone(), &[7, 0, 0, 0][..]),
        (
            [&b"s"[..], &deepest].concat(),
            &[1, 0, 0, 0, b'a', 0, 0, 0, 7, 0, 0, 0],
        ),
    ] {
        let msg = received(&signature, body);
        let body = msg.body();
        let name = String::from_utf8_lossy(&signature);

        body.validate().unwrap();
        let structure = body
            .deserialize::<crate::Structure<'_>>()
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let built = Message::method_call("/", "m")
            .endian(Endian::Little)
            .build(&structure)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(built.body().data().bytes(), body.data().bytes(), "{name}");
    }
}

/// A body of one structure that deserializes into the structure's type, without the
/// arguments around it, is in as many containers as [`Body::validate`] counts: a structure can
/// contain at most 63 nested variants.
#[test]
fn deepest_variants_in_a_body_of_one_structure() {
    for (variants, valid) in [(63, true), (64, false)] {
        let msg = received(b"(v)", &variants_after(&[], variants));
        let body = msg.body();

        assert_eq!(body.validate().is_ok(), valid, "{variants}");
        let typed = body.deserialize::<(crate::Variant<'_>,)>();
        assert_eq!(typed.is_ok(), valid, "{variants}: {typed:?}");
        let structure = body.deserialize::<crate::Structure<'_>>();
        assert_eq!(structure.is_ok(), valid, "{variants}: {structure:?}");

        // The same body, built.
        let built = Message::method_call("/", "m").build(&((in_variants(variants),),));
        assert_eq!(built.is_ok(), valid, "{variants}: {built:?}");
    }
}

/// Ignoring the signature of a body, its values are in as many containers as [`Body::validate`]
/// counts, too. That goes for the type of the arguments and for the type of a structure that comes
/// first, even if either reads an object path as a string.
#[test]
fn deepest_variants_ignoring_the_signature() {
    /// Check that `B` reads `deepest` nested variants between `start` and `end`, but no more.
    fn check<B>(signature: &str, start: &[u8], end: &[u8], deepest: usize)
    where
        B: crate::Type + serde::de::DeserializeOwned + std::fmt::Debug,
    {
        for (variants, valid) in [(deepest, true), (deepest + 1, false)] {
            let body = [&variants_after(start, variants), end].concat();
            let msg = received(signature.as_bytes(), &body);
            let body = msg.body();

            assert_eq!(body.validate().is_ok(), valid, "{signature}: {variants}");
            let value = body.deserialize_ignore_signature::<B>();
            assert_eq!(value.is_ok(), valid, "{signature}: {variants}: {value:?}");
        }
    }
    type V = crate::OwnedVariant;
    let path = &[1, 0, 0, 0, b'/', 0];

    // The arguments.
    check::<(V,)>("v", &[], &[], 64);
    check::<((V,),)>("(v)", &[], &[], 63);
    check::<(String, V)>("ov", path, &[], 64);
    check::<((String, V),)>("(ov)", path, &[], 63);
    check::<(((String, V),),)>("((ov))", path, &[], 62);
    // The structure that comes first.
    check::<(V,)>("(v)", &[], &[], 63);
    check::<(String, V)>("(ov)", path, &[], 63);
    check::<(String, V)>("(ov)y", path, &[7], 63);
    check::<((String, V),)>("((ov))", path, &[], 62);
}

/// An enum variant with named fields is in two structures: that of its index and its data, and that
/// of its fields. So such a field can contain at most 62 nested variants.
#[test]
fn deepest_variants_in_an_enum() {
    #[derive(serde::Serialize, serde::Deserialize, crate::Type)]
    enum Op {
        Set { value: crate::OwnedVariant },
    }

    for (variants, valid) in [(62, true), (63, false)] {
        let value = in_variants(variants).try_into().unwrap();
        let built = Message::method_call("/", "m").build(&(Op::Set { value },));
        assert_eq!(built.is_ok(), valid, "{variants}: {built:?}");

        if let Ok(msg) = built {
            msg.body().validate().unwrap();
            msg.body().deserialize::<(Op,)>().unwrap();
            msg.body().deserialize_ignore_signature::<(Op,)>().unwrap();
        }
    }
}

/// The bytes of `start`, and then of the number 7 in `n` variants, each of which holds the one
/// inside it.
fn variants_after(start: &[u8], n: usize) -> Vec<u8> {
    let mut bytes = [start, &[1, b'v', 0].repeat(n - 1), &[1, b'u', 0]].concat();
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    bytes.extend(7u32.to_le_bytes());

    bytes
}

/// The number 7 in `n` variants, each of which holds the one inside it.
fn in_variants(n: usize) -> crate::Variant<'static> {
    (1..n).fold(7u32.into(), |value, _| {
        crate::Variant::Variant(Box::new(value))
    })
}

/// Two fields, as the body of a message or as a structure in it.
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize, crate::Type)]
struct Pair {
    s: String,
    u: u32,
}

/// A structure whose only field is a structure.
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize, crate::Type)]
struct Wrapper {
    pair: Pair,
}

fn pair() -> Pair {
    Pair {
        s: "a".into(),
        u: 7,
    }
}

/// The signature of the body of `msg` as its header carries it.
fn sent_signature(msg: &Message) -> String {
    let bytes = msg.data().bytes();

    String::from_utf8(msg.quick_fields().signature_bytes(bytes).to_vec()).unwrap()
}

/// A message with `body`.
fn with_body<B>(body: &B) -> Message
where
    B: serde::Serialize + crate::wire::DynamicType,
{
    Message::method_call("/", "m").build(body).unwrap()
}

/// A little-endian method call to `/` of member `m`, as received, with `body` under
/// `signature`.
fn received(signature: &[u8], body: &[u8]) -> Message {
    let mut field = vec![8, 1, b'g', 0, u8::try_from(signature.len()).unwrap()];
    field.extend(signature);
    field.push(0);

    received_with(&field, body)
}

/// A little-endian method call to `/` of member `m`, as received, with `field` as the bytes of
/// the last field of its header, and with `body`.
fn received_with(field: &[u8], body: &[u8]) -> Message {
    let mut fields = vec![1, 1, b'o', 0, 1, 0, 0, 0, b'/', 0, 0, 0, 0, 0, 0, 0];
    fields.extend([3, 1, b's', 0, 1, 0, 0, 0, b'm', 0, 0, 0, 0, 0, 0, 0]);
    fields.extend(field);

    let mut bytes = vec![b'l', 1, 0, 1];
    bytes.extend(u32::try_from(body.len()).unwrap().to_le_bytes());
    bytes.extend([1, 0, 0, 0]);
    bytes.extend(u32::try_from(fields.len()).unwrap().to_le_bytes());
    bytes.extend(&fields);
    bytes.resize(bytes.len().next_multiple_of(8), 0);
    bytes.extend(body);

    Message::from_parts(
        bytes,
        #[cfg(unix)]
        &mut vec![],
    )
    .unwrap()
}
