use zvariant::{
    LE, Value,
    serialized::{Context, Data},
    to_bytes,
};

#[macro_use]
mod common {
    include!("common.rs");
}

#[test]
fn str_value() {
    let string = String::from("hello world");
    basic_type_test!(LE, DBus, string, 16, String, 4);
    basic_type_test!(LE, DBus, string, 16, &str, 4);

    // GVariant format now
    #[cfg(feature = "gvariant")]
    basic_type_test!(LE, GVariant, string, 12, String, 1);

    let string = "hello world";
    basic_type_test!(LE, DBus, string, 16, &str, 4);
    basic_type_test!(LE, DBus, string, 16, String, 4);

    // As Value
    let v: Value<'_> = string.into();
    assert_eq!(v.value_signature(), "s");
    assert_eq!(v, Value::new("hello world"));
    value_test!(LE, DBus, v, 20);
    #[cfg(feature = "gvariant")]
    value_test!(LE, GVariant, v, 14);

    let v: String = v.try_into().unwrap();
    assert_eq!(v, "hello world");

    // Characters are treated as strings
    basic_type_test!(LE, DBus, 'c', 6, char, 4);
    #[cfg(feature = "gvariant")]
    basic_type_test!(LE, GVariant, 'c', 2, char, 1);

    // As Value
    let v: Value<'_> = "c".into();
    assert_eq!(v.value_signature(), "s");
    let ctxt = Context::new_dbus(LE, 0);
    let encoded = to_bytes(ctxt, &v).unwrap();
    assert_eq!(encoded.len(), 10);
    let (v, _) = encoded.deserialize::<Value<'_>>().unwrap();
    assert_eq!(v, Value::new("c"));
}

#[test]
fn string_longer_than_the_data() {
    // On a 32-bit platform, the end of the second one is past the greatest `usize`.
    for len in [7, u32::MAX] {
        let bytes = [&len.to_le_bytes()[..], b"hello\0"].concat();
        let data = Data::new(bytes, Context::new_dbus(LE, 0));
        data.deserialize::<&str>().unwrap_err();
    }
}
