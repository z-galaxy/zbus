//! Values that don't fit the signature that they are serialized with.

use serde::Serialize;
use zbus::{
    Error, Variant,
    wire::{LE, serialized::Context, to_bytes_for_signature},
};

/// `y` is the signature of a struct without fields.
#[test]
fn fields_as_a_byte() {
    #[derive(Serialize)]
    struct Fields {
        field: u8,
    }
    #[derive(Serialize)]
    struct NoFields {}

    for error in [
        error("y", &Fields { field: 1 }),
        error("y", &(1u8, 2u8)),
        error("y", &Variant::from(1u8)),
    ] {
        assert!(matches!(error, Error::SignatureMismatch(..)), "{error:?}");
    }
    let encoded = to_bytes_for_signature(Context::new(LE, 0), "y", &NoFields {}).unwrap();
    assert_eq!(encoded.bytes(), [0]);
}

/// The fields of a tuple have no names to use as the keys of a dict.
#[test]
fn tuple_as_a_dict() {
    for error in [error("a{sy}", &(1u8, 2u8)), error("a{sy}", &[0u8; 0])] {
        assert!(matches!(error, Error::SignatureMismatch(..)), "{error:?}");
    }
}

#[cfg(not(feature = "option-as-array"))]
#[test]
fn option() {
    for error in [error("ay", &Some(1u8)), error("ay", &None::<u8>)] {
        assert!(matches!(error, Error::Failure(..)), "{error:?}");
    }
}

fn error<T>(signature: &str, value: &T) -> Error
where
    T: Serialize,
{
    to_bytes_for_signature(Context::new(LE, 0), signature, value).unwrap_err()
}
