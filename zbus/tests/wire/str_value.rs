use zbus::{
    Error, Variant,
    wire::{
        LE,
        serialized::{Context, Data},
        to_bytes,
    },
};

#[test]
fn str_value() {
    let string = String::from("hello world");
    basic_type_test!(LE, string, 16, String, 4);
    basic_type_test!(LE, string, 16, &str, 4);

    let string = "hello world";
    basic_type_test!(LE, string, 16, &str, 4);
    basic_type_test!(LE, string, 16, String, 4);

    // As Variant
    let v: Variant<'_> = string.into();
    assert_eq!(v.value_signature(), "s");
    assert_eq!(v, Variant::new("hello world"));
    value_test!(LE, v, 20);

    let v: String = v.try_into().unwrap();
    assert_eq!(v, "hello world");

    // Characters are treated as strings
    basic_type_test!(LE, 'c', 6, char, 4);

    // As Variant
    let v: Variant<'_> = "c".into();
    assert_eq!(v.value_signature(), "s");
    let ctxt = Context::new(LE, 0);
    let encoded = to_bytes(ctxt, &v).unwrap();
    assert_eq!(encoded.len(), 10);
    let (v, _) = encoded.deserialize::<Variant<'_>>().unwrap();
    assert_eq!(v, Variant::new("c"));
}

#[test]
fn string_longer_than_the_data() {
    // On a 32-bit platform, the end of the second one is past the greatest `usize`.
    for len in [7, u32::MAX] {
        let bytes = [&len.to_le_bytes()[..], b"hello\0"].concat();
        let data = Data::new(bytes, Context::new(LE, 0));
        data.deserialize::<&str>().unwrap_err();
    }
}

#[test]
fn bytes_that_are_no_string() {
    let decode = |bytes: &[u8]| {
        let len = u32::try_from(bytes.len()).unwrap().to_le_bytes();
        let data = Data::new([&len, bytes, &[0]].concat(), Context::new(LE, 0));
        data.deserialize::<String>().map(|(string, _)| string)
    };

    assert_eq!(decode("höher".as_bytes()).unwrap(), "höher");
    for with_nul in [&b"\0"[..], b"a\0b", "ö\0".as_bytes()] {
        let error = decode(with_nul).unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid value: null byte, expected a string without null bytes"
        );
    }
    assert!(matches!(decode(b"a\xff").unwrap_err(), Error::Utf8(_)));
}
