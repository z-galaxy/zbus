//! Two types of GVariant are not valid in the D-Bus wire format: the maybe (`m`) and the unit
//! (`()`). A signature with such a type can still be parsed when `zbus_utils/gvariant` is enabled
//! elsewhere in the graph, e.g. by `zgvariant`. So the D-Bus serializer and deserializer must
//! reject it with an error rather than panicking or emitting invalid data. Such a type can enter as
//! the codec's layout signature, or dynamically as the content of a `g` (signature) or `v`
//! (variant) value.

use serde::{Deserialize, Serialize, de::IgnoredAny};
use zbus::{
    Signature, Type, Variant, as_variant,
    wire::{
        Array, LE,
        serialized::{Context, Data},
        to_bytes, to_bytes_for_signature,
    },
};

#[test]
fn dbus_deserialize_rejects_layout_signatures() {
    for sig in layout_signatures() {
        let bytes = [0u8, 0, 0, 0];
        let ctxt = Context::new(LE, 0);
        let data = Data::new(&bytes[..], ctxt);
        let res: zbus::Result<(Vec<i32>, usize)> = data.deserialize_for_signature(&sig);
        assert_rejected(res, &format!("deserialize layout `{sig}`"));
    }
}

#[test]
fn dbus_serialize_rejects_layout_signatures() {
    for sig in layout_signatures() {
        let ctxt = Context::new(LE, 0);
        assert_rejected(
            to_bytes_for_signature(ctxt, &sig, &0u8),
            &format!("serialize layout `{sig}`"),
        );
    }
}

// A `g` (signature) *value* whose content carries such a type: the codec's layout is `g`, so this
// exercises the dynamic string-value branch rather than the layout check.
#[test]
fn dbus_rejects_signature_values() {
    let ctxt = Context::new(LE, 0);
    for s in SIGNATURES {
        assert_rejected(
            to_bytes_for_signature(ctxt, Signature::Signature, s),
            &format!("serialize `g` value {s:?}"),
        );

        let data = Data::new(signature_value(s), ctxt);
        assert_rejected(
            data.deserialize::<Signature>(),
            &format!("deserialize `g` value {s:?}"),
        );
    }
}

// An actual `v` (variant) whose embedded signature carries such a type: the layout is `v`, and the
// type only appears in the signature read off the wire. The zeros after the signature are enough
// for the padding and the length of an array, so that, absent the dynamic check, deserialization
// would reach the alignment of the array's elements.
#[test]
fn dbus_rejects_variants() {
    let ctxt = Context::new(LE, 0);
    for s in SIGNATURES {
        let mut bytes = signature_value(s);
        bytes.extend([0; 16]);
        let data = Data::new(bytes, ctxt);
        assert_rejected(
            data.deserialize::<Variant<'_>>(),
            &format!("deserialize variant of {s:?}"),
        );
        // A program can skip a variant without a look at its value.
        assert_rejected(
            data.deserialize_for_signature::<_, IgnoredAny>(Signature::Variant),
            &format!("skip variant of {s:?}"),
        );
    }

    let units = Variant::from(Array::new(&Signature::structure([])));
    assert_rejected(to_bytes(ctxt, &units), "serialize variant of `a()`");
}

// On its own, the signature of GVariant's unit type is also that of `struct Empty();`. A value of
// it takes no bytes, so it can be the body of a message without arguments.
#[test]
fn dbus_accepts_types_without_fields() {
    let encoded = to_bytes(Context::new(LE, 0), &Empty()).unwrap();
    assert!(encoded.is_empty());
    assert_eq!(encoded.deserialize::<Empty>().unwrap().0, Empty());
}

// A variant comes with its signature in other formats too, such as JSON. To these, that signature
// and a `g` value are strings like any other, so the variant must reject these types itself.
#[test]
fn json_rejects_variants() {
    for s in SIGNATURES {
        for json in [
            format!(r#"{{"signature":"{s}","value":[]}}"#),
            format!(r#"{{"signature":"g","value":"{s}"}}"#),
        ] {
            let err = serde_json::from_str::<Variant<'_>>(&json).unwrap_err();
            assert!(
                err.to_string().contains("Invalid signature"),
                "{json}: {err}"
            );
        }
    }

    // `as_variant::Deserialize` checks the signature that comes with the value too.
    let json = serde_json::to_string(&as_variant::Serialize(&vec![Empty()])).unwrap();
    assert!(serde_json::from_str::<as_variant::Deserialize<'_, Vec<Empty>>>(&json).is_err());
}

// The builder writes the signature of the body into the header, as a `g` value.
#[cfg(feature = "core")]
#[test]
fn message_builder_rejects_body_signatures() {
    let msg = zbus::Message::method_call("/", "M").build(&(Empty(), 1u32));
    assert_rejected(msg, "build message with a body of `()u`");
}

// The body signature in a message header is a `g` value in the header's fields array. The message
// is a little-endian method call of `M` on `/`, with a signature field and an empty body.
#[cfg(feature = "core")]
#[test]
fn message_header_rejects_body_signatures() {
    use zbus::message::Message;

    for (signature, is_valid) in [("ii", true), ("mi", false), ("()", false)] {
        let mut bytes = vec![b'l', 1, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 40, 0, 0, 0];
        bytes.extend_from_slice(&[1, 1, b'o', 0, 1, 0, 0, 0, b'/', 0, 0, 0, 0, 0, 0, 0]);
        bytes.extend_from_slice(&[3, 1, b's', 0, 1, 0, 0, 0, b'M', 0, 0, 0, 0, 0, 0, 0]);
        bytes.extend_from_slice(&[8, 1, b'g', 0]);
        bytes.extend(signature_value(signature));
        let msg = Message::from_parts(
            bytes,
            #[cfg(unix)]
            &mut vec![],
        );
        assert_eq!(msg.is_ok(), is_valid, "{signature:?}: {msg:?}");
    }
}

// A `g` value on the wire: length byte, the signature, trailing nul.
fn signature_value(signature: &str) -> Vec<u8> {
    let mut bytes = vec![signature.len() as u8];
    bytes.extend(signature.as_bytes());
    bytes.push(0);

    bytes
}

// Those of `SIGNATURES` that the parser accepts. Without `zbus_utils/gvariant`, there are none, so
// the hazard cannot arise and there is nothing to assert.
fn layout_signatures() -> impl Iterator<Item = Signature> {
    SIGNATURES
        .iter()
        // On its own, the unit type is also the signature of `Empty`.
        .filter(|s| **s != "()")
        .filter_map(|s| Signature::try_from(*s).ok())
}

// The D-Bus boundary's own rejection carries this wording, distinct from the direct-`Maybe`
// deserialize fallback, so asserting it confirms the intended branch fired (not merely any error).
fn assert_rejected<T>(res: zbus::Result<T>, ctx: &str) {
    let err = res
        .err()
        .unwrap_or_else(|| panic!("{ctx}: expected an error, got Ok"));
    let msg = err.to_string();
    assert!(
        msg.contains("not valid in the D-Bus format"),
        "{ctx}: unexpected error: {msg}"
    );
}

#[derive(Debug, Deserialize, PartialEq, Serialize, Type)]
struct Empty();

// The types nested at every position a D-Bus container can reach.
const SIGNATURES: &[&str] = &[
    "mi", "ami", "(mi)", "a{smi}", "()", "a()", "(())", "(i())", "a{s()}",
];
