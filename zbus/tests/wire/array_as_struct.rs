//! Tests of types with the signature of an array whose elements are their fields.

use serde::{Deserialize, Serialize};
use zbus::{
    Type,
    wire::{
        LE,
        serialized::{Context, Data},
        to_bytes,
    },
};

#[test]
fn round_trip() {
    let pair = |n: u8| Pair(format!("first {n}"), format!("second {n}"));
    let pairs = (vec![pair(1), pair(2), pair(3)], 42u32);
    let encoded = to_bytes(Context::new(LE, 0), &pairs).unwrap();
    assert_eq!(encoded.deserialize().unwrap(), (pairs, encoded.len()));

    let addresses = vec![Address([1, 2, 3, 4]), Address([5, 6, 7, 8])];
    let encoded = to_bytes(Context::new(LE, 0), &addresses).unwrap();
    assert_eq!(encoded.deserialize().unwrap(), (addresses, encoded.len()));
}

#[test]
fn any_number_of_elements() {
    let elements = ["a", "bb", "ccc", "dddd"];

    for len in 0..=elements.len() {
        let elements = &elements[..len];
        let element = |i: usize| elements.get(i).copied().unwrap_or_default().to_string();
        let encoded = to_bytes(Context::new(LE, 0), &(elements, 42u32)).unwrap();

        let (decoded, _): ((UpToThree, u32), _) = encoded.deserialize().unwrap();
        let expected = UpToThree {
            first: element(0),
            second: element(1),
            third: element(2),
        };
        assert_eq!(decoded, (expected, 42));

        let decoded = encoded.deserialize::<(Pair, u32)>();
        if len < 2 {
            decoded.unwrap_err();
        } else {
            assert_eq!(decoded.unwrap().0, (Pair(element(0), element(1)), 42));
        }
    }
}

/// The declared length has to fit in the data, even if the type reads only some elements.
#[test]
fn truncated_array() {
    let ctxt = Context::new(LE, 0);
    let encoded = to_bytes(ctxt, &["a", "bb", "ccc"].as_slice()).unwrap();
    let truncated = Data::new(&encoded.bytes()[..encoded.len() - 1], ctxt);
    truncated.deserialize::<Pair>().unwrap_err();
}

/// Serde asks for two elements, and not whether there are more.
#[derive(Debug, Deserialize, PartialEq, Serialize, Type)]
#[zbus(signature = "as")]
struct Pair(String, String);

/// The same with four bytes.
#[derive(Debug, Deserialize, PartialEq, Serialize, Type)]
#[zbus(signature = "ay")]
struct Address([u8; 4]);

/// Serde asks for all three elements, even after it got `None` for one of them.
#[derive(Debug, Default, Deserialize, PartialEq, Type)]
#[serde(default)]
#[zbus(signature = "as")]
struct UpToThree {
    first: String,
    second: String,
    third: String,
}
