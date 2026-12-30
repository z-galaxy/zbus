use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use zbus::{
    Error, Type,
    wire::{BE, LE, serialized::Context, to_bytes, to_bytes_for_signature},
};

#[test]
fn enums() {
    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    enum Unit {
        Variant1,
        Variant2,
        Variant3,
    }

    let ctxts_n_expected_lens = [[
        (Context::new(zbus::wire::BE, 0), 4usize),
        (Context::new(zbus::wire::BE, 1), 7),
        (Context::new(zbus::wire::BE, 2), 6),
        (Context::new(zbus::wire::BE, 3), 5),
        (Context::new(zbus::wire::BE, 4), 4),
    ]];
    for ctxts_n_expected_len in ctxts_n_expected_lens {
        for (ctxt, expected_len) in ctxts_n_expected_len {
            let encoded = to_bytes_for_signature(ctxt, "u", &Unit::Variant2).unwrap();
            assert_eq!(encoded.len(), expected_len);
            let decoded: Unit = encoded.deserialize_for_signature("u").unwrap().0;
            assert_eq!(decoded, Unit::Variant2);
        }
    }

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    enum NewType<'s> {
        Variant1(&'s str),
        Variant2(&'s str),
        Variant3(&'s str),
    }

    let ctxts_n_expected_lens = [[
        (Context::new(zbus::wire::BE, 0), 14usize),
        (Context::new(zbus::wire::BE, 1), 21),
        (Context::new(zbus::wire::BE, 2), 20),
        (Context::new(zbus::wire::BE, 3), 19),
        (Context::new(zbus::wire::BE, 4), 18),
    ]];
    for ctxts_n_expected_len in ctxts_n_expected_lens {
        for (ctxt, expected_len) in ctxts_n_expected_len {
            let encoded =
                to_bytes_for_signature(ctxt, "(us)", &NewType::Variant2("hello")).unwrap();
            assert_eq!(encoded.len(), expected_len);
            let decoded: NewType<'_> = encoded.deserialize_for_signature("(us)").unwrap().0;
            assert_eq!(decoded, NewType::Variant2("hello"));
        }
    }

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    enum Structs {
        Tuple(u8, u32),
        Struct { y: u8, t: u32 },
    }

    let ctxts_n_expected_lens = [[
        (Context::new(zbus::wire::BE, 0), 16usize),
        (Context::new(zbus::wire::BE, 1), 23),
        (Context::new(zbus::wire::BE, 2), 22),
        (Context::new(zbus::wire::BE, 3), 21),
        (Context::new(zbus::wire::BE, 4), 20),
    ]];
    // TODO: Provide convenience API to create complex signatures
    let signature = "(u(yu))";
    for ctxts_n_expected_len in ctxts_n_expected_lens {
        for (ctxt, expected_len) in ctxts_n_expected_len {
            let encoded = to_bytes_for_signature(ctxt, signature, &Structs::Tuple(42, 42)).unwrap();
            assert_eq!(encoded.len(), expected_len);
            let decoded: Structs = encoded.deserialize_for_signature(signature).unwrap().0;
            assert_eq!(decoded, Structs::Tuple(42, 42));

            let s = Structs::Struct { y: 42, t: 42 };
            let encoded = to_bytes_for_signature(ctxt, signature, &s).unwrap();
            assert_eq!(encoded.len(), expected_len);
            let decoded: Structs = encoded.deserialize_for_signature(signature).unwrap().0;
            assert_eq!(decoded, Structs::Struct { y: 42, t: 42 });
        }
    }
}

// A unit variant is no structure. If it could serialize with the signature of one that starts with
// a string, the data would hold the index of the variant in place of that string.
#[test]
fn unit_variant_with_signature_of_structure() {
    assert_mismatch("(s)", &Unit::First);
}

// Each variant is a structure. No more than 32 structures can be nested, but an array or a dict can
// hold more variants than that.
#[test]
fn arrays_of_variants_with_data() {
    let variants = |_| [NewType::Name("a".into()), NewType::Path("bc".into())];
    let tuples = |_| [(0u32, "a"), (1, "bc")];
    assert_same_encoding(
        &(0..20).flat_map(variants).collect::<Vec<_>>(),
        &(0..20).flat_map(tuples).collect::<Vec<_>>(),
    );

    let variants = |_| {
        [
            Fields::Tuple(7, "a".into()),
            Fields::Struct {
                id: 8,
                name: "bc".into(),
            },
        ]
    };
    let tuples = |_| [(0u32, (7u8, "a")), (1, (8, "bc"))];
    assert_same_encoding(
        &(0..20).flat_map(variants).collect::<Vec<_>>(),
        &(0..20).flat_map(tuples).collect::<Vec<_>>(),
    );

    let variants = (0..40u8).map(|key| (key, NewType::Path("bc".into())));
    let tuples = (0..40u8).map(|key| (key, (1u32, "bc")));
    assert_same_encoding(
        &variants.collect::<BTreeMap<_, _>>(),
        &tuples.collect::<BTreeMap<_, _>>(),
    );
}

#[derive(Serialize)]
enum Unit {
    First,
}

#[derive(Serialize, Type)]
enum NewType {
    Name(String),
    Path(String),
}

#[derive(Serialize, Type)]
enum Fields {
    Tuple(u8, String),
    Struct { id: u8, name: String },
}

/// Assert that a value with enum variants in it encodes to the same bytes as the tuples that these
/// variants stand for.
///
/// The tuple that a variant stands for has two fields: the index of the variant and its data.
fn assert_same_encoding<E, T>(value: &E, tuples: &T)
where
    E: Serialize + Type,
    T: Serialize + Type,
{
    assert_eq!(E::SIGNATURE, T::SIGNATURE);

    for endian in [LE, BE] {
        for position in 0..8 {
            let ctxt = Context::new(endian, position);
            let expected = to_bytes(ctxt, tuples).unwrap();
            let encoded = to_bytes(ctxt, value).unwrap();
            assert_eq!(encoded.bytes(), expected.bytes());
        }
    }
}

/// Assert that `value` doesn't serialize with `signature`, because that isn't its signature.
fn assert_mismatch<T>(signature: &str, value: &T)
where
    T: Serialize,
{
    let error = to_bytes_for_signature(Context::new(LE, 0), signature, value).unwrap_err();
    assert!(matches!(error, Error::SignatureMismatch(..)), "{error:?}");
}
