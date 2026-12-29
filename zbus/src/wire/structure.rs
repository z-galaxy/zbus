#![allow(unknown_lints)]
use serde::{
    de::{DeserializeSeed, Deserializer, Error, SeqAccess, Visitor},
    ser::{Serialize, SerializeTupleStruct, Serializer},
};
use std::fmt::{Display, Write};

use crate::wire::{
    DynamicDeserialize, DynamicType, OwnedVariant, Signature, Variant,
    shared_signature::SharedSignature, value_display_fmt, variant::SignatureSeed,
};

/// Use this to efficiently build a [`Structure`].
///
/// Create one with [`Structure::builder`].
///
/// [`Structure`]: struct.Structure.html
#[derive(Debug, Default, PartialEq)]
pub struct StructureBuilder<'a>(Vec<Variant<'a>>);

impl<'a> StructureBuilder<'a> {
    /// Create a new `StructureBuilder`.
    ///
    /// Same as `StructureBuilder::default()`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a new `StructureBuilder` with room for `num_fields` fields, and no more.
    pub(crate) fn with_capacity(num_fields: usize) -> Self {
        Self(Vec::with_capacity(num_fields))
    }

    /// Append `field` to `self`.
    ///
    /// This method returns `Self` so that you can use the builder pattern to create a complex
    /// structure.
    #[must_use]
    pub fn add_field<T>(self, field: T) -> Self
    where
        T: DynamicType + Into<Variant<'a>>,
    {
        self.append_field(Variant::new(field))
    }

    /// Append `field` to `self`.
    ///
    /// Identical to `add_field`, except the field must be in the form of a `Variant`.
    #[must_use]
    pub fn append_field<'e: 'a>(mut self, field: Variant<'e>) -> Self {
        self.0.push(field);

        self
    }

    /// Append `field` to `self`.
    ///
    /// Identical to `add_field`, except it makes changes in-place.
    pub fn push_field<T>(&mut self, field: T)
    where
        T: DynamicType + Into<Variant<'a>>,
    {
        self.push_value(Variant::new(field))
    }

    /// Append `field` to `self`.
    ///
    /// Identical to `append_field`, except it makes changes in-place.
    pub fn push_value<'e: 'a>(&mut self, field: Variant<'e>) {
        self.0.push(field)
    }

    /// Build the `Structure`.
    ///
    /// [`Structure`]: struct.Structure.html
    pub fn build(self) -> crate::Result<Structure<'a>> {
        if self.0.is_empty() {
            return Err(crate::Error::EmptyStructure);
        }

        let fields_signatures: Box<[Signature]> = self
            .0
            .iter()
            .map(Variant::value_signature)
            .cloned()
            .collect();
        let signature = Signature::structure(fields_signatures);

        Ok(Structure {
            fields: self.0,
            signature: SharedSignature::new(signature),
        })
    }

    /// Same as `build` except Signature is provided.
    pub(crate) fn build_with_signature<S>(self, signature: S) -> Structure<'a>
    where
        S: Into<SharedSignature>,
    {
        Structure {
            fields: self.0,
            signature: signature.into(),
        }
    }
}

/// Use this to deserialize a [`Structure`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructureSeed {
    signature: SharedSignature,
}

impl StructureSeed {
    /// Create a new `StructureSeed`
    ///
    /// The given signature must be a valid structure signature.
    #[must_use]
    pub fn new_unchecked(signature: &Signature) -> Self {
        StructureSeed {
            signature: signature.into(),
        }
    }
}

impl TryFrom<Signature> for StructureSeed {
    type Error = crate::Error;

    fn try_from(signature: Signature) -> Result<Self, crate::Error> {
        if !matches!(signature, Signature::Structure(_)) {
            return Err(crate::Error::IncorrectType);
        }

        Ok(StructureSeed {
            signature: SharedSignature::new(signature),
        })
    }
}

impl<'de> DeserializeSeed<'de> for StructureSeed {
    type Value = Structure<'de>;
    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_seq(StructureVisitor {
            signature: self.signature,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StructureVisitor {
    signature: SharedSignature,
}

impl<'de> Visitor<'de> for StructureVisitor {
    type Value = Structure<'de>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a Structure value")
    }

    fn visit_seq<V>(self, visitor: V) -> Result<Structure<'de>, V::Error>
    where
        V: SeqAccess<'de>,
    {
        SignatureSeed {
            signature: self.signature.as_ref(),
        }
        .visit_struct(visitor)
    }
}

/// A helper type to wrap structs in [`Variant`].
///
/// API is provided to convert from, and to tuples.
///
/// [`Variant`]: enum.Variant.html
#[derive(Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct Structure<'a> {
    fields: Vec<Variant<'a>>,
    signature: SharedSignature,
}

impl<'a> Structure<'a> {
    /// A builder for a new structure.
    ///
    /// ```
    /// use zbus::Structure;
    ///
    /// let name = String::from("hello");
    /// let structure = Structure::builder()
    ///     .add_field(name.as_str())
    ///     .add_field(42u32)
    ///     .build()?;
    /// assert_eq!(structure.signature(), "(su)");
    /// # Ok::<(), zbus::Error>(())
    /// ```
    #[must_use]
    pub fn builder() -> StructureBuilder<'a> {
        StructureBuilder::new()
    }

    /// Get a reference to all the fields of `self`.
    pub fn fields(&self) -> &[Variant<'a>] {
        &self.fields
    }

    /// Converts `self` to a `Vec` containing all its fields.
    pub fn into_fields(self) -> Vec<Variant<'a>> {
        self.fields
    }

    /// Get the signature of this `Structure`.
    pub fn signature(&self) -> &Signature {
        &self.signature
    }

    pub(crate) fn try_to_owned(&self) -> crate::Result<Structure<'static>> {
        Ok(Structure {
            fields: self
                .fields
                .iter()
                .map(|v| v.try_to_owned().map(Into::into))
                .collect::<crate::Result<_>>()?,
            signature: self.signature.clone(),
        })
    }

    pub(crate) fn try_into_owned(self) -> crate::Result<Structure<'static>> {
        Ok(Structure {
            fields: self
                .fields
                .into_iter()
                .map(|v| v.try_into_owned().map(Into::into))
                .collect::<crate::Result<_>>()?,
            signature: self.signature,
        })
    }

    /// Attempt to clone `self`.
    pub fn try_clone(&self) -> Result<Self, crate::Error> {
        let fields = self
            .fields
            .iter()
            .map(|v| v.try_clone())
            .collect::<crate::Result<Vec<_>>>()?;

        Ok(Self {
            fields,
            signature: self.signature.clone(),
        })
    }
}

impl Display for Structure<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        structure_display_fmt(self, f, true)
    }
}

pub(crate) fn structure_display_fmt(
    structure: &Structure<'_>,
    f: &mut std::fmt::Formatter<'_>,
    type_annotate: bool,
) -> std::fmt::Result {
    f.write_char('(')?;

    let fields = structure.fields();

    match fields.len() {
        0 => {}
        1 => {
            value_display_fmt(&fields[0], f, type_annotate)?;
            f.write_char(',')?;
        }
        _ => {
            for (i, field) in fields.iter().enumerate() {
                value_display_fmt(field, f, type_annotate)?;

                if i + 1 < fields.len() {
                    f.write_str(", ")?;
                }
            }
        }
    }

    f.write_char(')')
}

impl DynamicType for Structure<'_> {
    fn signature(&self) -> Signature {
        Signature::clone(&self.signature)
    }
}

impl DynamicType for StructureSeed {
    fn signature(&self) -> Signature {
        Signature::clone(&self.signature)
    }
}

impl<'a> DynamicDeserialize<'a> for Structure<'a> {
    type Deserializer = StructureSeed;

    fn deserializer_for_signature(signature: &Signature) -> crate::Result<Self::Deserializer> {
        let signature = match signature {
            Signature::Structure(_) => signature.clone(),
            s => Signature::structure([s.clone()]),
        };

        Ok(StructureSeed {
            signature: SharedSignature::new(signature),
        })
    }
}

impl Serialize for Structure<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut structure = serializer.serialize_tuple_struct("Structure", self.fields.len())?;
        for field in &self.fields {
            field.serialize_value_as_tuple_struct_field(&mut structure)?;
        }
        structure.end()
    }
}

macro_rules! tuple_impls {
    ($($len:expr => ($($n:tt $name:ident)+))+) => {
        $(
            impl<'a, $($name),+> From<($($name),+,)> for Structure<'a>
            where
                $($name: DynamicType + Into<Variant<'a>>,)+
            {
                #[inline]
                fn from(value: ($($name),+,)) -> Self {
                    Self::builder()
                    $(
                        .add_field(value. $n)
                    )+
                    .build().unwrap()
                }
            }

            impl<'a, E, $($name),+> TryFrom<Structure<'a>> for ($($name),+,)
            where
                $($name: TryFrom<Variant<'a>, Error = E>,)+
                crate::Error: From<E>,

            {
                type Error = crate::Error;

                fn try_from(s: Structure<'a>) -> core::result::Result<Self, Self::Error> {
                    let mut fields = s.fields.into_iter();

                    Ok((
                    $(
                        $name::try_from(fields.next().ok_or(crate::Error::IncorrectType)?)?,
                    )+
                    ))
                }
            }

            impl<'a, E, $($name),+> TryFrom<&Variant<'a>> for ($($name),+,)
            where
                $($name: TryFrom<Variant<'a>, Error = E>,)+
                crate::Error: From<E>,

            {
                type Error = crate::Error;

                fn try_from(v: &Variant<'a>) -> core::result::Result<Self, Self::Error> {
                    Self::try_from(Structure::try_from(v)?)
                }
            }

            impl<'a, E, $($name),+> TryFrom<Variant<'a>> for ($($name),+,)
            where
                $($name: TryFrom<Variant<'a>, Error = E>,)+
                crate::Error: From<E>,

            {
                type Error = crate::Error;

                fn try_from(v: Variant<'a>) -> core::result::Result<Self, Self::Error> {
                    Self::try_from(Structure::try_from(v)?)
                }
            }

            impl<E, $($name),+> TryFrom<OwnedVariant> for ($($name),+,)
            where
                $($name: TryFrom<Variant<'static>, Error = E>,)+
                crate::Error: From<E>,

            {
                type Error = crate::Error;

                fn try_from(v: OwnedVariant) -> core::result::Result<Self, Self::Error> {
                    Self::try_from(Variant::from(v))
                }
            }
        )+
    }
}

tuple_impls! {
    1 => (0 T0)
    2 => (0 T0 1 T1)
    3 => (0 T0 1 T1 2 T2)
    4 => (0 T0 1 T1 2 T2 3 T3)
    5 => (0 T0 1 T1 2 T2 3 T3 4 T4)
    6 => (0 T0 1 T1 2 T2 3 T3 4 T4 5 T5)
    7 => (0 T0 1 T1 2 T2 3 T3 4 T4 5 T5 6 T6)
    8 => (0 T0 1 T1 2 T2 3 T3 4 T4 5 T5 6 T6 7 T7)
    9 => (0 T0 1 T1 2 T2 3 T3 4 T4 5 T5 6 T6 7 T7 8 T8)
    10 => (0 T0 1 T1 2 T2 3 T3 4 T4 5 T5 6 T6 7 T7 8 T8 9 T9)
    11 => (0 T0 1 T1 2 T2 3 T3 4 T4 5 T5 6 T6 7 T7 8 T8 9 T9 10 T10)
    12 => (0 T0 1 T1 2 T2 3 T3 4 T4 5 T5 6 T6 7 T7 8 T8 9 T9 10 T10 11 T11)
    13 => (0 T0 1 T1 2 T2 3 T3 4 T4 5 T5 6 T6 7 T7 8 T8 9 T9 10 T10 11 T11 12 T12)
    14 => (0 T0 1 T1 2 T2 3 T3 4 T4 5 T5 6 T6 7 T7 8 T8 9 T9 10 T10 11 T11 12 T12 13 T13)
    15 => (0 T0 1 T1 2 T2 3 T3 4 T4 5 T5 6 T6 7 T7 8 T8 9 T9 10 T10 11 T11 12 T12 13 T13 14 T14)
    16 => (0 T0 1 T1 2 T2 3 T3 4 T4 5 T5 6 T6 7 T7 8 T8 9 T9 10 T10 11 T11 12 T12 13 T13 14 T14 15 T15)
}

/// Owned [`Structure`]
#[derive(Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct OwnedStructure(pub Structure<'static>);

/// Use this to deserialize an [`OwnedStructure`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedStructureSeed(SharedSignature);

impl DynamicType for OwnedStructure {
    fn signature(&self) -> Signature {
        self.0.signature().clone()
    }
}

impl DynamicType for OwnedStructureSeed {
    fn signature(&self) -> Signature {
        Signature::clone(&self.0)
    }
}

impl DynamicDeserialize<'_> for OwnedStructure {
    type Deserializer = OwnedStructureSeed;

    fn deserializer_for_signature(signature: &Signature) -> crate::Result<Self::Deserializer> {
        Structure::deserializer_for_signature(signature)
            .map(|StructureSeed { signature, .. }| OwnedStructureSeed(signature))
    }
}

impl<'de> DeserializeSeed<'de> for OwnedStructureSeed {
    type Value = OwnedStructure;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer
            .deserialize_seq(StructureVisitor { signature: self.0 })
            .and_then(|s| match s.try_to_owned() {
                Ok(s) => Ok(OwnedStructure(s)),
                Err(e) => Err(D::Error::custom(e)),
            })
    }
}

impl Serialize for OwnedStructure {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.0.serialize(serializer)
    }
}
