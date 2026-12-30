use serde::de::IgnoredAny;
use zbus::{
    Error, Signature, Variant, signature,
    wire::{
        LE, StructureBuilder, as_variant,
        serialized::{Context, Data},
        serialized_size, to_bytes,
    },
};

#[test]
fn signature() {
    let sig: Signature = signature!("yys");

    // Structure will always add () around the signature if it's a struct.
    basic_type_test!(LE, sig, 7, Signature, 1);

    // As Variant
    let v: Variant<'_> = sig.into();
    assert_eq!(v.value_signature(), "g");
    let encoded = value_test!(LE, v, 10);
    let v = encoded.deserialize::<Variant<'_>>().unwrap().0;
    assert_eq!(v, Variant::Signature(signature!("yys")));
}

/// The specification limits a signature to 255 bytes. The parentheses of a structure count too.
#[test]
fn serializing_signatures_longer_than_the_specification_allows() {
    let ctxt = Context::new(LE, 0);
    let structure = |num_fields| {
        (0..num_fields)
            .fold(StructureBuilder::new(), |builder, _| builder.add_field(0u8))
            .build()
            .unwrap()
    };

    let longest = structure(253);
    let encoded = to_bytes(ctxt, longest.signature()).unwrap();
    assert_eq!(encoded.len(), 1 + 255 + 1);
    let decoded: Signature = encoded.deserialize().unwrap().0;
    assert_eq!(decoded, *longest.signature());
    let longest = Variant::from(longest);
    let encoded = to_bytes(ctxt, &longest).unwrap();
    assert_eq!(encoded.deserialize::<Variant<'_>>().unwrap().0, longest);

    let too_long = structure(254);
    // The encoding of a structure leaves out its signature.
    assert_eq!(*serialized_size(ctxt, &too_long).unwrap(), 254);
    assert_eq!(
        to_bytes(ctxt, too_long.signature()).unwrap_err(),
        Error::ExcessData
    );
    let too_long = Variant::from(too_long);
    assert_eq!(to_bytes(ctxt, &too_long).unwrap_err(), Error::ExcessData);
    assert_eq!(
        serialized_size(ctxt, &too_long).unwrap_err(),
        Error::ExcessData
    );
}

/// The specification requires the value in a variant to be of a single complete type.
#[test]
fn variants_of_no_type_or_several() {
    let ctxt = Context::new(LE, 0);
    // A variant whose value is 2 bytes, at the alignment of a structure.
    let variant = |signature: &str| {
        let mut bytes = vec![signature.len() as u8];
        bytes.extend(signature.as_bytes());
        bytes.push(0);
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        bytes.extend([7, 8]);

        Data::new(bytes, ctxt)
    };
    fn is_refused<T>(result: zbus::Result<T>) -> bool {
        matches!(result, Err(Error::SignatureParse(_)))
    }

    let data = variant("(yy)");
    let expected = Variant::new((7u8, 8u8));
    assert_eq!(data.deserialize::<Variant<'_>>().unwrap().0, expected);

    for signature in ["", "yy", "(y)(y)"] {
        let data = variant(signature);
        assert!(is_refused(data.deserialize::<Variant<'_>>()));
        // A program can skip a variant without a look at its value.
        assert!(is_refused(
            data.deserialize_for_signature::<_, IgnoredAny>(Signature::Variant)
        ));
    }
    assert!(is_refused(
        variant("").deserialize::<as_variant::Deserialize<'_, ()>>()
    ));
    assert!(is_refused(
        variant("yy").deserialize::<as_variant::Deserialize<'_, (u8, u8)>>()
    ));

    assert!(is_refused(to_bytes(ctxt, &as_variant::Serialize(&()))));
}
