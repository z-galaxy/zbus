#![cfg(feature = "option-as-array")]

use zbus::{
    Error,
    wire::{
        BE, LE,
        serialized::{Context, Data},
        to_bytes,
    },
};

/// An array reads as an `Option` if it holds no more than one element, whatever follows it.
#[test]
fn deserializing_an_array_as_an_option() {
    for endian in [LE, BE] {
        let ctxt = Context::new(endian, 0);
        let read = |array: &[u32]| {
            let encoded = to_bytes(ctxt, &(array, 0u32, 42u64)).unwrap();

            encoded
                .deserialize::<(Option<u32>, u32, u64)>()
                .map(|(values, _)| values)
        };

        assert_eq!(read(&[]).unwrap(), (None, 0, 42));
        assert_eq!(read(&[7]).unwrap(), (Some(7), 0, 42));
        assert_eq!(read(&[7, 9]).unwrap_err(), Error::ExcessData);
    }
}

/// The element of the array can't be longer than the array.
#[test]
fn deserializing_a_truncated_array_as_an_option() {
    let data = Data::new(&[2, 0, 0, 0, 7, 0, 0, 0][..], Context::new(LE, 0));

    assert_eq!(
        data.deserialize::<Option<u32>>().unwrap_err(),
        Error::ExcessData
    );
}
