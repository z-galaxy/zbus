use zbus::{
    Error, Signature, Variant, signature,
    wire::{LE, StructureBuilder, serialized::Context, serialized_size, to_bytes},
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
