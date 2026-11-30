use zbus::{
    Error,
    wire::{
        LE,
        serialized::{Context, Data},
        serialized_size,
    },
};

#[test]
fn serializing_arrays_longer_than_the_specification_allows() {
    let ctxt = Context::new(LE, 0);

    // Its length, and the padding that aligns its first element to 8 bytes, come before it.
    let longest = vec![0u64; MAX_ARRAY_LEN / 8];
    assert_eq!(*serialized_size(ctxt, &longest).unwrap(), 8 + MAX_ARRAY_LEN);

    let too_long = vec![0u64; MAX_ARRAY_LEN / 8 + 1];
    assert!(matches!(
        serialized_size(ctxt, &too_long),
        Err(Error::ExcessData)
    ));
}

/// Bytes are serialized as the elements of an array, in one go, rather than one by one.
#[test]
#[cfg(feature = "serde_bytes")]
fn serializing_bytes_longer_than_the_specification_allows() {
    use serde_bytes::Bytes;

    let ctxt = Context::new(LE, 0);

    let longest = vec![0u8; MAX_ARRAY_LEN];
    let size = serialized_size(ctxt, Bytes::new(&longest)).unwrap();
    assert_eq!(*size, 4 + MAX_ARRAY_LEN);

    let too_long = vec![0u8; MAX_ARRAY_LEN + 1];
    assert!(matches!(
        serialized_size(ctxt, Bytes::new(&too_long)),
        Err(Error::ExcessData)
    ));
}

/// Deserializing refuses an array longer than the specification allows by its length, before it
/// reads the elements, as elements and as bytes.
#[test]
fn deserializing_arrays_longer_than_the_specification_allows() {
    let ctxt = Context::new(LE, 0);

    let too_long = u32::try_from(MAX_ARRAY_LEN + 1).unwrap().to_le_bytes();
    let data = Data::new(&too_long[..], ctxt);
    assert!(matches!(
        data.deserialize::<Vec<u64>>(),
        Err(Error::ExcessData)
    ));
    assert!(matches!(
        data.deserialize::<&[u8]>(),
        Err(Error::ExcessData)
    ));

    // As long as the specification allows. The allocator hands the zeros over without writing them.
    let mut longest = vec![0; 4 + MAX_ARRAY_LEN];
    longest[..4].copy_from_slice(&u32::try_from(MAX_ARRAY_LEN).unwrap().to_le_bytes());
    let data = Data::new(&longest[..], ctxt);
    let (bytes, _) = data.deserialize::<&[u8]>().unwrap();
    assert_eq!(bytes.len(), MAX_ARRAY_LEN);
}

/// The most bytes that the specification allows the elements of an array to take: 64 MiB.
const MAX_ARRAY_LEN: usize = 64 * 1024 * 1024;
