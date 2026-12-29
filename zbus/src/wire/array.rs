#![allow(unknown_lints)]
use serde::{
    de::{DeserializeSeed, Deserializer, SeqAccess, Visitor},
    ser::{Serialize, SerializeSeq, Serializer},
};
#[cfg(unix)]
use std::os::fd::AsFd;
use std::{
    cmp::Ordering,
    fmt::{self, Display, Write},
    hash::{Hash, Hasher},
    sync::OnceLock,
};

#[cfg(unix)]
use crate::wire::Fd;
use crate::{
    Error, Result,
    wire::{
        DynamicDeserialize, DynamicType, Signature, Type, Variant,
        shared_signature::SharedSignature,
        variant::{SignatureSeed, value_display_fmt},
    },
};

/// A helper type to wrap arrays in a [`Variant`].
///
/// API is provided to convert from, and to a [`Vec`].
///
/// Each of its elements is a [`Variant`] of its own, but for those of an array of bytes (`ay`),
/// which it holds as bytes: see [`Variant`'s documentation on memory](enum@Variant#memory).
///
/// [`Variant`]: enum.Variant.html#variant.Array
/// [`Vec`]: https://doc.rust-lang.org/std/vec/struct.Vec.html
#[derive(Debug, Hash, PartialEq, PartialOrd, Eq, Ord)]
pub struct Array<'a> {
    elements: Elements<'a>,
    signature: SharedSignature,
}

impl<'a> Array<'a> {
    /// Create a new empty `Array`, given the signature of the elements.
    pub fn new(element_signature: &Signature) -> Array<'a> {
        let signature = Signature::array(element_signature.clone());

        Array {
            elements: Elements::default(),
            signature: SharedSignature::new(signature),
        }
    }

    pub(crate) fn new_full_signature<S>(signature: S) -> Array<'a>
    where
        S: Into<SharedSignature>,
    {
        let signature = signature.into();
        assert!(matches!(*signature, Signature::Array(_)));

        Array {
            elements: Elements::default(),
            signature,
        }
    }

    /// An array of bytes, whose signature is `signature`, that holds `bytes` as they are.
    pub(crate) fn from_bytes<S>(signature: S, bytes: Vec<u8>) -> Array<'a>
    where
        S: Into<SharedSignature>,
    {
        let signature = signature.into();
        debug_assert!(
            matches!(&*signature, Signature::Array(child) if child.signature() == &Signature::U8)
        );

        Array {
            elements: Elements::from_bytes(bytes),
            signature,
        }
    }

    /// Append `element`.
    ///
    /// # Errors
    ///
    /// if `element`'s signature doesn't match the element signature `self` was created for.
    pub fn append<'e: 'a>(&mut self, element: Variant<'e>) -> Result<()> {
        match &*self.signature {
            Signature::Array(child) if element.value_signature() != child.signature() => {
                return Err(Error::signature_mismatch(
                    element.value_signature(),
                    &child.signature().to_string(),
                ));
            }
            Signature::Array(_) => (),
            _ => unreachable!("Incorrect `Array` signature"),
        }

        self.elements.push(element);

        Ok(())
    }

    /// Get all the elements.
    ///
    /// An array of bytes (`ay`) holds its bytes as they are, so the first call on one, or the first
    /// dereference of it to a slice, makes a [`Variant`] of each byte, which takes 48 bytes on
    /// 64-bit targets, and the array keeps them for as long as it lives. The rest of the API, such
    /// as [`Array::get`] or the conversion to a `Vec<u8>`, works on the bytes.
    ///
    /// [`Variant`]: enum@Variant
    pub fn inner(&self) -> &[Variant<'a>] {
        match &self.elements {
            Elements::Variants(variants) => variants,
            Elements::Bytes(bytes) => bytes.variants(),
        }
    }

    /// Get the value at the given index.
    pub fn get<V>(&'a self, idx: usize) -> Result<Option<V>>
    where
        V: TryFrom<&'a Variant<'a>>,
        <V as TryFrom<&'a Variant<'a>>>::Error: Into<crate::Error>,
    {
        self.element(idx).map(|v| v.downcast_ref::<V>()).transpose()
    }

    /// Get the number of elements.
    pub fn len(&self) -> usize {
        self.elements.len()
    }

    /// Whether the `Array` has no elements.
    pub fn is_empty(&self) -> bool {
        self.elements.len() == 0
    }

    /// The signature of the `Array`.
    pub fn signature(&self) -> &Signature {
        &self.signature
    }

    /// Get the signature of the elements in the `Array`.
    pub fn element_signature(&self) -> &Signature {
        match &*self.signature {
            Signature::Array(child) => child.signature(),
            _ => unreachable!("Incorrect `Array` signature"),
        }
    }

    pub(crate) fn try_to_owned(&self) -> Result<Array<'static>> {
        Ok(Array {
            elements: self.elements.try_to_owned()?,
            signature: self.signature.clone(),
        })
    }

    pub(crate) fn try_into_owned(self) -> Result<Array<'static>> {
        Ok(Array {
            elements: self.elements.try_into_owned()?,
            signature: self.signature,
        })
    }

    /// Tries to clone the `Array`.
    pub fn try_clone(&self) -> crate::Result<Self> {
        Ok(Self {
            elements: self.elements.try_clone()?,
            signature: self.signature.clone(),
        })
    }

    /// The element at `index`, as a [`Variant`] even where the array holds bytes, without making
    /// the `Variant`s that [`Array::inner`] makes of them.
    pub(crate) fn element(&self, index: usize) -> Option<&Variant<'a>> {
        match &self.elements {
            Elements::Variants(variants) => variants.get(index),
            Elements::Bytes(bytes) => bytes.bytes.get(index).map(byte_variant),
        }
    }

    /// The elements, as [`Variant`]s even where the array holds bytes, without making the
    /// `Variant`s that [`Array::inner`] makes of them.
    pub(crate) fn elements(&self) -> Iter<'_, 'a> {
        self.elements.iter()
    }

    /// The bytes that an array of bytes holds, if it holds any.
    pub(crate) fn bytes(&self) -> Option<&[u8]> {
        match &self.elements {
            Elements::Variants(_) => None,
            Elements::Bytes(bytes) => Some(&bytes.bytes),
        }
    }
}

impl Display for Array<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        array_display_fmt(self, f, true)
    }
}

pub(crate) fn array_display_fmt(
    array: &Array<'_>,
    f: &mut std::fmt::Formatter<'_>,
    type_annotate: bool,
) -> std::fmt::Result {
    // Print as string if it is a bytestring (i.e., first nul character is the last byte)
    if let Some([leading @ .., b'\0']) = array.bytes()
        && !leading.contains(&b'\0')
    {
        // Escape the bytes one by one, as a Rust byte string literal does, rather than decoding
        // them as UTF-8, which would turn every invalid sequence into the same U+FFFD.
        // Unlike `escape_ascii`, keep `'` as it is: it needs no escaping inside double
        // quotes.
        f.write_str("b\"")?;
        for &byte in leading {
            if byte == b'\'' {
                f.write_char('\'')?;
            } else {
                write!(f, "{}", std::ascii::escape_default(byte))?;
            }
        }
        f.write_char('"')?;

        return Ok(());
    }

    if array.is_empty() {
        if type_annotate {
            write!(f, "@{} ", array.signature())?;
        }
        f.write_str("[]")?;
    } else {
        f.write_char('[')?;

        // Annotate only the first item as the rest will be of the same type.
        let mut type_annotate = type_annotate;

        for (i, item) in array.elements().enumerate() {
            value_display_fmt(item, f, type_annotate)?;
            type_annotate = false;

            if i + 1 < array.len() {
                f.write_str(", ")?;
            }
        }

        f.write_char(']')?;
    }

    Ok(())
}

/// Use this to deserialize an [Array].
pub struct ArraySeed {
    signature: SharedSignature,
    phantom: std::marker::PhantomData<()>,
}

impl ArraySeed {
    fn new(signature: &Signature) -> ArraySeed {
        ArraySeed {
            signature: signature.into(),
            phantom: std::marker::PhantomData,
        }
    }
}

impl DynamicType for Array<'_> {
    fn signature(&self) -> Signature {
        Signature::clone(&self.signature)
    }
}

impl DynamicType for ArraySeed {
    fn signature(&self) -> Signature {
        Signature::clone(&self.signature)
    }
}

impl<'a> DynamicDeserialize<'a> for Array<'a> {
    type Deserializer = ArraySeed;

    fn deserializer_for_signature(signature: &Signature) -> crate::Result<Self::Deserializer> {
        if !matches!(signature, Signature::Array(_)) {
            return Err(crate::Error::signature_mismatch(
                signature,
                "an array signature",
            ));
        };

        Ok(ArraySeed::new(signature))
    }
}

/// The elements, as [`Array::inner`] hands them out: the first dereference of an array of bytes
/// makes a [`Variant`](enum@Variant) of each byte.
impl<'a> std::ops::Deref for Array<'a> {
    type Target = [Variant<'a>];

    fn deref(&self) -> &Self::Target {
        self.inner()
    }
}

impl<'a, T> From<Vec<T>> for Array<'a>
where
    T: Type + Into<Variant<'a>>,
{
    fn from(values: Vec<T>) -> Self {
        let elements = Elements::collect(T::SIGNATURE, values.into_iter().map(Variant::new));

        Self {
            elements,
            signature: SharedSignature::from_static(Vec::<T>::SIGNATURE),
        }
    }
}

impl<'a, T> From<&[T]> for Array<'a>
where
    T: Type + Into<Variant<'a>> + Clone,
{
    fn from(values: &[T]) -> Self {
        let elements = Elements::collect(
            T::SIGNATURE,
            values.iter().map(|value| Variant::new(value.clone())),
        );

        Self {
            elements,
            signature: SharedSignature::from_static(<[T]>::SIGNATURE),
        }
    }
}

impl<'a, T> From<&Vec<T>> for Array<'a>
where
    T: Type + Into<Variant<'a>> + Clone,
{
    fn from(values: &Vec<T>) -> Self {
        Self::from(&values[..])
    }
}

/// An [`Fd`] can't be cloned infallibly, so the array borrows the file descriptors of `values`.
#[cfg(unix)]
impl<'a> From<&'a Vec<Fd<'_>>> for Array<'a> {
    fn from(values: &'a Vec<Fd<'_>>) -> Self {
        Self::from(&values[..])
    }
}

/// An [`Fd`] can't be cloned infallibly, so the array borrows the file descriptors of `values`.
#[cfg(unix)]
impl<'a> From<&'a [Fd<'_>]> for Array<'a> {
    fn from(values: &'a [Fd<'_>]) -> Self {
        let elements = values
            .iter()
            .map(|fd| Variant::Fd(Fd::Borrowed(fd.as_fd())))
            .collect();

        Self {
            elements: Elements::Variants(elements),
            signature: SharedSignature::from_static(<[Fd<'_>]>::SIGNATURE),
        }
    }
}

impl<'a, T> TryFrom<Array<'a>> for Vec<T>
where
    T: TryFrom<Variant<'a>>,
    T::Error: Into<crate::Error>,
{
    type Error = Error;

    fn try_from(v: Array<'a>) -> core::result::Result<Self, Self::Error> {
        match v.elements {
            Elements::Variants(variants) => variants
                .into_iter()
                .map(|e| {
                    if let Variant::Variant(v) = e {
                        T::try_from(*v)
                    } else {
                        T::try_from(e)
                    }
                    .map_err(Into::into)
                })
                .collect(),
            Elements::Bytes(bytes) => bytes
                .bytes
                .into_iter()
                .map(|byte| T::try_from(Variant::U8(byte)).map_err(Into::into))
                .collect(),
        }
    }
}

// TODO: this could be useful
// impl<'a, 'b, T> TryFrom<&'a Array<'b>> for Vec<T>

impl Serialize for Array<'_> {
    fn serialize<S>(&self, serializer: S) -> core::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.len()))?;
        match &self.elements {
            Elements::Variants(variants) => {
                for element in variants {
                    element.serialize_value_as_seq_element(&mut seq)?;
                }
            }
            Elements::Bytes(bytes) => {
                for byte in &bytes.bytes {
                    seq.serialize_element(byte)?;
                }
            }
        }

        seq.end()
    }
}

impl<'de> DeserializeSeed<'de> for ArraySeed {
    type Value = Array<'de>;
    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_seq(ArrayVisitor {
            signature: self.signature,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ArrayVisitor {
    signature: SharedSignature,
}

impl<'de> Visitor<'de> for ArrayVisitor {
    type Value = Array<'de>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("an Array value")
    }

    fn visit_seq<V>(self, visitor: V) -> std::result::Result<Array<'de>, V::Error>
    where
        V: SeqAccess<'de>,
    {
        SignatureSeed {
            signature: self.signature.as_ref(),
        }
        .visit_array(visitor)
    }
}

/// The elements of an [`Array`].
///
/// An array of bytes holds its bytes as they are once it has any, rather than a [`Variant`] of
/// each, which takes 48 bytes on 64-bit targets. The traits treat the elements as `Variant`s,
/// whatever the array holds, so that `Array` derives them as it did when it held only `Variant`s.
enum Elements<'a> {
    Variants(Vec<Variant<'a>>),
    // Boxed, so that an `Array`, and so a `Variant`, takes no more memory than with `Variants`.
    Bytes(Box<Bytes>),
}

impl<'a> Elements<'a> {
    /// The elements of an array whose elements have `element_signature`, out of `values`.
    fn collect<I>(element_signature: &Signature, values: I) -> Self
    where
        I: IntoIterator<Item = Variant<'a>>,
    {
        let mut values = values.into_iter();
        if element_signature != &Signature::U8 {
            return Elements::Variants(values.collect());
        }

        let mut bytes = Vec::with_capacity(values.size_hint().0);
        while let Some(value) = values.next() {
            let Variant::U8(byte) = value else {
                // A type whose signature is that of a byte but whose values convert to another
                // kind of `Variant`: hold every value as a `Variant`, as the array used to.
                let mut variants: Vec<_> = bytes.into_iter().map(Variant::U8).collect();
                variants.push(value);
                variants.extend(values);

                return Elements::Variants(variants);
            };
            bytes.push(byte);
        }

        Elements::from_bytes(bytes)
    }

    fn from_bytes(bytes: Vec<u8>) -> Self {
        if bytes.is_empty() {
            // Holding no bytes takes no allocation, unlike the box.
            return Elements::default();
        }

        Elements::Bytes(Box::new(Bytes {
            bytes,
            variants: OnceLock::new(),
        }))
    }

    fn push(&mut self, element: Variant<'a>) {
        *self = match (std::mem::take(self), element) {
            (Elements::Bytes(mut bytes), Variant::U8(byte)) => {
                bytes.push(byte);

                Elements::Bytes(bytes)
            }
            (Elements::Variants(variants), Variant::U8(byte)) if variants.is_empty() => {
                Elements::from_bytes(vec![byte])
            }
            (Elements::Variants(mut variants), element) => {
                variants.push(element);

                Elements::Variants(variants)
            }
            // Only a byte has the signature of the elements of an array of bytes, so this is only
            // here for the match to be exhaustive.
            (Elements::Bytes(bytes), element) => {
                let mut variants: Vec<_> = bytes.bytes.into_iter().map(Variant::U8).collect();
                variants.push(element);

                Elements::Variants(variants)
            }
        };
    }

    fn len(&self) -> usize {
        match self {
            Elements::Variants(variants) => variants.len(),
            Elements::Bytes(bytes) => bytes.bytes.len(),
        }
    }

    fn iter(&self) -> Iter<'_, 'a> {
        match self {
            Elements::Variants(variants) => Iter::Variants(variants.iter()),
            Elements::Bytes(bytes) => Iter::Bytes(bytes.bytes.iter()),
        }
    }

    fn try_to_owned(&self) -> Result<Elements<'static>> {
        match self {
            Elements::Variants(variants) => variants
                .iter()
                .map(|v| v.try_to_owned().map(Into::into))
                .collect::<Result<_>>()
                .map(Elements::Variants),
            Elements::Bytes(bytes) => Ok(Elements::from_bytes(bytes.bytes.clone())),
        }
    }

    fn try_into_owned(self) -> Result<Elements<'static>> {
        match self {
            Elements::Variants(variants) => variants
                .into_iter()
                .map(|v| v.try_into_owned().map(Into::into))
                .collect::<Result<_>>()
                .map(Elements::Variants),
            Elements::Bytes(bytes) => Ok(Elements::Bytes(bytes)),
        }
    }

    fn try_clone(&self) -> Result<Self> {
        match self {
            Elements::Variants(variants) => variants
                .iter()
                .map(|v| v.try_clone())
                .collect::<Result<_>>()
                .map(Elements::Variants),
            Elements::Bytes(bytes) => Ok(Elements::from_bytes(bytes.bytes.clone())),
        }
    }
}

impl Default for Elements<'_> {
    fn default() -> Self {
        Elements::Variants(Vec::new())
    }
}

impl fmt::Debug for Elements<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl Hash for Elements<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // As a slice of `Variant`s hashes, whatever the array holds.
        state.write_usize(self.len());
        for element in self.iter() {
            element.hash(state);
        }
    }
}

impl PartialEq for Elements<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Elements::Variants(variants), Elements::Variants(other)) => variants == other,
            (Elements::Bytes(bytes), Elements::Bytes(other)) => bytes.bytes == other.bytes,
            _ => self.iter().eq(other.iter()),
        }
    }
}

impl Eq for Elements<'_> {}

// As derived for `Array` when it held a `Vec<Variant>`: the partial order of `Variant`s is not
// their total order, as an `f64` that is NaN has no place in the former.
#[allow(clippy::non_canonical_partial_ord_impl)]
impl PartialOrd for Elements<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Elements::Variants(variants), Elements::Variants(other)) => {
                variants.partial_cmp(other)
            }
            (Elements::Bytes(bytes), Elements::Bytes(other)) => {
                bytes.bytes.partial_cmp(&other.bytes)
            }
            _ => self.iter().partial_cmp(other.iter()),
        }
    }
}

impl Ord for Elements<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Elements::Variants(variants), Elements::Variants(other)) => variants.cmp(other),
            (Elements::Bytes(bytes), Elements::Bytes(other)) => bytes.bytes.cmp(&other.bytes),
            _ => self.iter().cmp(other.iter()),
        }
    }
}

/// The elements of an array of bytes.
struct Bytes {
    bytes: Vec<u8>,
    /// The bytes as `Variant`s, made by the first call of [`Array::inner`], which hands out a
    /// slice of them.
    variants: OnceLock<Vec<Variant<'static>>>,
}

impl Bytes {
    fn push(&mut self, byte: u8) {
        self.bytes.push(byte);
        // Keep the `Variant`s that `Array::inner` made in step, rather than make them all again.
        if let Some(variants) = self.variants.get_mut() {
            variants.push(Variant::U8(byte));
        }
    }

    fn variants(&self) -> &[Variant<'static>] {
        self.variants
            .get_or_init(|| self.bytes.iter().map(|byte| Variant::U8(*byte)).collect())
    }
}

/// An iterator over the elements of an [`Array`], as [`Variant`]s.
pub(crate) enum Iter<'s, 'a> {
    Variants(std::slice::Iter<'s, Variant<'a>>),
    Bytes(std::slice::Iter<'s, u8>),
}

impl<'s, 'a> Iterator for Iter<'s, 'a> {
    type Item = &'s Variant<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Iter::Variants(variants) => variants.next(),
            Iter::Bytes(bytes) => bytes.next().map(byte_variant),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Iter::Variants(variants) => variants.size_hint(),
            Iter::Bytes(bytes) => bytes.size_hint(),
        }
    }
}

fn byte_variant(byte: &u8) -> &'static Variant<'static> {
    &BYTE_VARIANTS[usize::from(*byte)]
}

/// A [`Variant::U8`] of each byte, which an array that holds bytes hands out references to.
static BYTE_VARIANTS: [Variant<'static>; 256] = byte_variants();

const fn byte_variants() -> [Variant<'static>; 256] {
    let mut variants = [const { Variant::U8(0) }; 256];
    let mut byte = 0;
    while byte < variants.len() {
        // A const fn can't drop a `Variant`, which has drop glue, so forget the one replaced: a
        // `Variant::U8` holds nothing to drop.
        std::mem::forget(std::mem::replace(
            &mut variants[byte],
            Variant::U8(byte as u8),
        ));
        byte += 1;
    }

    variants
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        hash::{DefaultHasher, Hash, Hasher},
        panic::{RefUnwindSafe, UnwindSafe},
    };

    use static_assertions::assert_impl_all;

    use super::*;
    use crate::wire::{
        LE, OwnedVariant, as_variant::deserialize_for_property, serialized::Context, to_bytes,
    };

    assert_impl_all!(Array<'static>: Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(Variant<'static>: Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);

    #[test]
    fn arrays_and_variants_are_covariant() {
        fn shorten<'a>(array: Array<'static>, value: Variant<'static>) -> (Array<'a>, Variant<'a>) {
            (array, value)
        }
        let _ = shorten(Array::new(&Signature::U8), Variant::U8(0));
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn a_variant_takes_48_bytes() {
        assert_eq!(std::mem::size_of::<Variant<'static>>(), 48);
    }

    #[test]
    fn an_array_of_bytes_holds_them_as_they_are_where_it_is_made() {
        let ctxt = Context::new(LE, 0);
        let encoded = to_bytes(ctxt, &Variant::from(vec![1_u8, 2, 3])).unwrap();
        assert_eq!(&*encoded, [2, b'a', b'y', 0, 3, 0, 0, 0, 1, 2, 3]);
        let (decoded, _) = encoded.deserialize::<Variant<'_>>().unwrap();
        let (owned, _) = encoded.deserialize::<OwnedVariant>().unwrap();
        let dict = to_bytes(
            ctxt,
            &HashMap::from([("bytes", Variant::from(vec![1_u8, 2, 3]))]),
        )
        .unwrap();
        let (dict, _) = dict.deserialize::<HashMap<String, OwnedVariant>>().unwrap();
        let mut appended = Array::new(&Signature::U8);
        for byte in [1, 2, 3] {
            appended.append(Variant::U8(byte)).unwrap();
        }

        let arrays = [
            Array::from(vec![1_u8, 2, 3]),
            Array::from(&[1_u8, 2, 3][..]),
            array(&Variant::from(vec![1_u8, 2, 3])),
            array(&decoded),
            array(&owned),
            array(&dict["bytes"]),
            array(&Variant::from(
                crate::wire::as_variant::to_owned_variant(&vec![1_u8, 2, 3]).unwrap(),
            )),
            appended,
        ];
        for array in &arrays {
            assert!(array.holds_bytes());
            assert_eq!(array, &arrays[0]);
            assert_eq!(array.signature(), "ay");
            assert_eq!(array.len(), 3);
            assert_eq!(array.get::<u8>(2).unwrap(), Some(3));
            assert_eq!(array.get::<u8>(3).unwrap(), None);
            assert!(!array.made_variants());
        }
    }

    #[test]
    fn an_empty_array_of_bytes_holds_nothing() {
        let ctxt = Context::new(LE, 0);
        let encoded = to_bytes(ctxt, &Variant::from(Vec::<u8>::new())).unwrap();
        let (decoded, _) = encoded.deserialize::<Variant<'_>>().unwrap();

        for array in [Array::from(Vec::<u8>::new()), array(&decoded)] {
            assert!(!array.holds_bytes());
            assert_eq!(array, Array::new(&Signature::U8));
            assert_eq!(array.to_string(), "@ay []");
        }
    }

    #[test]
    fn the_api_of_an_array_of_bytes_makes_no_variants_but_inner() {
        let bytes = Array::from(vec![b'h', b'i', 0]);
        let other = Array::from(vec![1_u8, 2]);

        assert_eq!(bytes.to_string(), "b\"hi\"");
        assert_eq!(other.to_string(), "[byte 0x01, 0x02]");
        let elements = vec![Variant::U8(1), Variant::U8(2)];
        let before = Before {
            elements: &elements,
            signature: other.signature(),
        };
        assert_eq!(format!("{other:?}"), format!("{before:?}"));
        assert_eq!(format!("{other:#?}"), format!("{before:#?}"));
        let mut hasher = DefaultHasher::new();
        elements.hash(&mut hasher);
        other.signature().hash(&mut hasher);
        assert_eq!(hash(&other), hasher.finish());
        assert!(bytes > other);
        assert_eq!(bytes.cmp(&other), Ordering::Greater);
        assert_ne!(bytes, other);
        let ctxt = Context::new(LE, 0);
        to_bytes(ctxt, &Variant::Array(other.try_clone().unwrap())).unwrap();
        assert_eq!(
            serde_json::to_string(&Variant::Array(other.try_clone().unwrap())).unwrap(),
            r#"{"signature":"ay","value":[1,2]}"#,
        );
        let clone = other.try_clone().unwrap();
        let owned = other.try_to_owned().unwrap();
        let value = Variant::Array(other.try_clone().unwrap());
        assert_eq!(deserialize_for_property::<Vec<u8>>(&value).unwrap(), [1, 2]);
        #[derive(Debug, PartialEq, serde::Deserialize, Type)]
        struct Byte(u8);
        assert_eq!(
            deserialize_for_property::<Vec<Byte>>(&value).unwrap(),
            [Byte(1), Byte(2)],
        );
        #[cfg(feature = "serde_bytes")]
        assert_eq!(
            deserialize_for_property::<serde_bytes::ByteBuf>(&value).unwrap(),
            serde_bytes::ByteBuf::from(vec![1, 2]),
        );
        let Variant::Array(value) = value else {
            unreachable!()
        };
        for array in [&bytes, &other, &clone, &owned, &value] {
            assert!(array.holds_bytes());
            assert!(!array.made_variants());
        }
        assert_eq!(Vec::<u8>::try_from(other).unwrap(), [1, 2]);
    }

    #[cfg(feature = "option-as-array")]
    #[test]
    fn an_array_of_bytes_reads_as_an_option_without_variants() {
        let some = Variant::from(vec![7_u8]);
        let many = Variant::from(vec![7_u8, 8]);

        assert_eq!(
            deserialize_for_property::<Option<u8>>(&some).unwrap(),
            Some(7)
        );
        deserialize_for_property::<Option<u8>>(&many).unwrap_err();
        assert_eq!(
            deserialize_for_property::<Option<u8>>(&Variant::from(Vec::<u8>::new())).unwrap(),
            None,
        );
        for value in [some, many] {
            assert!(array(&value).holds_bytes());
            let Variant::Array(array) = value else {
                unreachable!()
            };
            assert!(!array.made_variants());
        }
    }

    #[test]
    fn inner_makes_the_variants_of_an_array_of_bytes_once_and_keeps_them_in_step() {
        let mut array = Array::from(vec![1_u8, 2]);

        assert_eq!(array.inner(), [Variant::U8(1), Variant::U8(2)]);
        assert!(array.made_variants());
        let first = array.inner().as_ptr();
        assert_eq!(array.inner().as_ptr(), first);
        array.append(Variant::U8(3)).unwrap();
        assert_eq!(&array[..], [Variant::U8(1), Variant::U8(2), Variant::U8(3)]);
        assert_eq!(array.bytes(), Some(&[1, 2, 3][..]));
    }

    #[test]
    fn arrays_that_hold_their_elements_differently_compare_as_variants() {
        let mixed = Array::from(vec![MaybeByte(Some(1)), MaybeByte(None)]);
        let bytes = Array::from(vec![1_u8, 2]);
        let mixed_variants = [Variant::U8(1), Variant::U16(0)];
        let byte_variants = [Variant::U8(1), Variant::U8(2)];

        assert!(!mixed.holds_bytes());
        assert_eq!(mixed.inner(), mixed_variants);
        assert_eq!(mixed.signature(), bytes.signature());
        assert_ne!(mixed, bytes);
        assert_eq!(
            mixed.partial_cmp(&bytes),
            mixed_variants.partial_cmp(&byte_variants)
        );
        assert_eq!(mixed.cmp(&bytes), mixed_variants.cmp(&byte_variants));
        assert_eq!(bytes.cmp(&mixed), byte_variants.cmp(&mixed_variants));
        assert_eq!(
            Array::from(&[MaybeByte(Some(1)), MaybeByte(None)][..]),
            mixed
        );
        let empty = Array::from(Vec::<MaybeByte>::new());
        assert_eq!(empty, Array::new(&Signature::U8));
        assert_eq!(hash(&empty), hash(&Array::new(&Signature::U8)));
    }

    #[test]
    fn an_array_of_bytes_deserializes_from_json() {
        let value: Variant<'_> =
            serde_json::from_str(r#"{"signature":"ay","value":[1,2]}"#).unwrap();

        let array = array(&value);
        assert!(array.holds_bytes());
        assert_eq!(array, Array::from(vec![1_u8, 2]));
    }

    impl Array<'_> {
        fn holds_bytes(&self) -> bool {
            matches!(self.elements, Elements::Bytes(_))
        }

        fn made_variants(&self) -> bool {
            matches!(&self.elements, Elements::Bytes(bytes) if bytes.variants.get().is_some())
        }
    }

    /// An `Array` as `Debug` formatted it when it held only `Variant`s.
    struct Before<'a> {
        elements: &'a [Variant<'a>],
        signature: &'a Signature,
    }

    impl fmt::Debug for Before<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Array")
                .field("elements", &self.elements)
                .field("signature", &self.signature)
                .finish()
        }
    }

    /// A type whose signature is that of a byte, but whose values aren't all bytes as `Variant`s.
    #[derive(Clone)]
    struct MaybeByte(Option<u8>);

    impl Type for MaybeByte {
        const SIGNATURE: &'static Signature = &Signature::U8;
    }

    impl From<MaybeByte> for Variant<'_> {
        fn from(value: MaybeByte) -> Self {
            match value.0 {
                Some(byte) => Variant::U8(byte),
                None => Variant::U16(0),
            }
        }
    }

    fn array(value: &Variant<'_>) -> Array<'static> {
        let Variant::Array(array) = value else {
            panic!("expected an array, got {value:?}");
        };
        array.try_clone().unwrap().try_into_owned().unwrap()
    }

    fn hash(value: &impl Hash) -> u64 {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }
}
