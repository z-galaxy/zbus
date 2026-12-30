use serde::Deserialize;
use zbus::{
    Error, Type, Variant,
    wire::{
        BE, LE,
        serialized::{Context, Data},
        to_bytes,
    },
};

#[test]
fn unit() {
    let ctxt = Context::new(BE, 0);
    let encoded = to_bytes(ctxt, &()).unwrap();
    assert_eq!(encoded.len(), 0, "invalid encoding using `to_bytes`");
    let _: () = encoded
        .deserialize()
        .expect("invalid decoding using `from_slice`")
        .0;
}

/// A type that has no use for the signature of a variant can read it as a unit.
#[test]
fn signature_of_a_variant_as_a_unit() {
    #[derive(Debug, Deserialize, PartialEq, Type)]
    #[zbus(signature = "v")]
    struct Value((), u8);

    let ctxt = Context::new(LE, 0);
    let encoded = to_bytes(ctxt, &(Variant::from(7u8), 8u8)).unwrap();
    let decoded: (Value, u8) = encoded.deserialize().unwrap().0;
    assert_eq!(decoded, (Value((), 7), 8));

    let empty = Data::new(&[][..], ctxt);
    assert_eq!(
        empty.deserialize::<Value>().unwrap_err(),
        Error::OutOfBounds
    );
}
