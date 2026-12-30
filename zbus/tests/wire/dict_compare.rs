use std::collections::HashMap;

use endi::NATIVE_ENDIAN;
use zbus::{
    Dict, Signature, Type, Variant,
    wire::{serialized::Context, to_bytes},
};

#[test]
fn dict_compare() {
    // the order in which a dict has been constructed must not play a role
    // https://github.com/z-galaxy/zbus/issues/484
    let mut dict1 = Dict::new(<&str>::SIGNATURE, Variant::SIGNATURE);
    dict1.add("first", Variant::new("value")).unwrap();
    dict1.add("second", Variant::new("value")).unwrap();

    let mut dict2 = Dict::new(<&str>::SIGNATURE, Variant::SIGNATURE);
    dict2.add("second", Variant::new("value")).unwrap();
    dict2.add("first", Variant::new("value")).unwrap();

    assert_eq!(dict1, dict2);
}

#[test]
fn signatures_as_keys() {
    let map = HashMap::from([
        (Signature::U8, 1_u32),
        (Signature::Str, 2),
        (Signature::array(Signature::U8), 3),
        (Signature::array(Signature::Str), 4),
    ]);
    let ctxt = Context::new(NATIVE_ENDIAN, 0);
    let encoded = to_bytes(ctxt, &Variant::from(Dict::from(map.clone()))).unwrap();
    let decoded: Variant<'_> = encoded.deserialize().unwrap().0;

    assert_eq!(decoded.downcast::<HashMap<Signature, u32>>().unwrap(), map);
}
