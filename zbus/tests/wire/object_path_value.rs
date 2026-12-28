use zbus::{
    ObjectPath, OwnedVariant, Variant,
    wire::{
        LE,
        serialized::{Context, Data},
    },
};

#[test]
fn object_path_value() {
    let o = ObjectPath::try_from("/hello/world").unwrap();
    basic_type_test!(LE, o, 17, ObjectPath<'_>, 4);

    // As Variant
    let v: Variant<'_> = o.into();
    assert_eq!(v.value_signature(), "o");
    let encoded = value_test!(LE, v, 21);
    let v = encoded.deserialize::<Variant<'_>>().unwrap().0;
    assert_eq!(
        v,
        Variant::ObjectPath(ObjectPath::try_from("/hello/world").unwrap())
    );
}

#[test]
fn invalid_object_path_in_value() {
    // The signature of the variant, the length of the path, the path, and the 0 that ends it.
    let bytes = b"\x01o\0\0\x03\0\0\0a/b\0";
    let data = Data::new(&bytes[..], Context::new(LE, 0));

    data.deserialize::<Variant<'_>>().unwrap_err();
    data.deserialize::<OwnedVariant>().unwrap_err();
}
