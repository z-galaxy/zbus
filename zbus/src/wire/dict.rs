use std::{
    collections::{BTreeMap, HashMap},
    fmt::{Display, Write},
    hash::{BuildHasher, Hash},
};

use serde::ser::{Serialize, SerializeMap, Serializer};

use crate::{
    Error,
    wire::{
        Basic, DynamicType, Signature, Type, Variant, shared_signature::SharedSignature,
        value_display_fmt,
    },
};

/// A helper type to wrap dictionaries in a [`Variant`].
///
/// API is provided to convert from, and to a [`HashMap`].
///
/// [`Variant`]: enum.Variant.html#variant.Dict
/// [`HashMap`]: https://doc.rust-lang.org/std/collections/struct.HashMap.html
#[derive(Debug, Hash, PartialEq, PartialOrd, Eq, Ord)]
pub struct Dict<'k, 'v> {
    map: BTreeMap<Variant<'k>, Variant<'v>>,
    signature: SharedSignature,
}

impl<'k, 'v> Dict<'k, 'v> {
    /// Create a new empty `Dict`, given the signature of the keys and values.
    pub fn new(key_signature: &Signature, value_signature: &Signature) -> Self {
        let signature = Signature::dict(key_signature.clone(), value_signature.clone());

        Self {
            map: BTreeMap::new(),
            signature: SharedSignature::new(signature),
        }
    }

    /// Append `key` and `value` as a new entry.
    ///
    /// # Errors
    ///
    /// * if [`key.value_signature()`] doesn't match the key signature `self` was created for.
    /// * if [`value.value_signature()`] doesn't match the value signature `self` was created for.
    ///
    /// [`key.value_signature()`]: enum.Variant.html#method.value_signature
    /// [`value.value_signature()`]: enum.Variant.html#method.value_signature
    pub fn append<'kv: 'k, 'vv: 'v>(
        &mut self,
        key: Variant<'kv>,
        value: Variant<'vv>,
    ) -> Result<(), Error> {
        match &*self.signature {
            Signature::Dict { key: key_sig, .. }
                if key.value_signature() != key_sig.signature() =>
            {
                return Err(Error::signature_mismatch(
                    key.value_signature(),
                    &key_sig.signature().to_string(),
                ));
            }
            Signature::Dict {
                value: value_sig, ..
            } if value.value_signature() != value_sig.signature() => {
                return Err(Error::signature_mismatch(
                    value.value_signature(),
                    &value_sig.signature().to_string(),
                ));
            }
            Signature::Dict { .. } => (),
            _ => unreachable!("Incorrect `Dict` signature"),
        }

        self.map.insert(key, value);

        Ok(())
    }

    /// Add a new entry.
    pub fn add<K, V>(&mut self, key: K, value: V) -> Result<(), Error>
    where
        K: Basic + Into<Variant<'k>> + Ord,
        V: Into<Variant<'v>> + DynamicType,
    {
        self.append(Variant::new(key), Variant::new(value))
    }

    /// Get the value for the given key.
    pub fn get<'d, K, V>(&'d self, key: &'k K) -> Result<Option<V>, Error>
    where
        'd: 'k + 'v,
        &'k K: TryInto<Variant<'k>>,
        <&'k K as TryInto<Variant<'k>>>::Error: Into<crate::Error>,
        V: TryFrom<&'v Variant<'v>>,
        <V as TryFrom<&'v Variant<'v>>>::Error: Into<crate::Error>,
    {
        let key: Variant<'_> = key.try_into().map_err(Into::into)?;

        self.map.get(&key).map(|v| v.downcast_ref()).transpose()
    }

    /// Get the signature of this `Dict`.
    pub fn signature(&self) -> &Signature {
        &self.signature
    }

    pub(crate) fn try_to_owned(&self) -> crate::Result<Dict<'static, 'static>> {
        Ok(Dict {
            signature: self.signature.clone(),
            map: self
                .map
                .iter()
                .map(|(k, v)| {
                    Ok((
                        k.try_to_owned().map(Into::into)?,
                        v.try_to_owned().map(Into::into)?,
                    ))
                })
                .collect::<crate::Result<_>>()?,
        })
    }

    pub(crate) fn try_into_owned(self) -> crate::Result<Dict<'static, 'static>> {
        Ok(Dict {
            signature: self.signature,
            map: self
                .map
                .into_iter()
                .map(|(k, v)| {
                    Ok((
                        k.try_into_owned().map(Into::into)?,
                        v.try_into_owned().map(Into::into)?,
                    ))
                })
                .collect::<crate::Result<_>>()?,
        })
    }

    /// Try to clone the `Dict`.
    pub fn try_clone(&self) -> Result<Self, Error> {
        // An array of bytes in a `Variant` holds a cell that `Array::inner` fills, which neither
        // the order nor the hash of the `Variant` depends on.
        #[allow(clippy::mutable_key_type)]
        let entries = self
            .map
            .iter()
            .map(|(k, v)| Ok((k.try_clone()?, v.try_clone()?)))
            .collect::<Result<_, crate::Error>>()?;

        Ok(Self {
            map: entries,
            signature: self.signature.clone(),
        })
    }

    /// Create a new empty `Dict`, given the complete signature.
    pub(crate) fn new_full_signature<S>(signature: S) -> Self
    where
        S: Into<SharedSignature>,
    {
        let signature = signature.into();
        assert!(matches!(*signature, Signature::Dict { .. }));

        Self {
            map: BTreeMap::new(),
            signature,
        }
    }

    /// An iterator over the entries, as pairs of a key and its value, in the order of the keys.
    pub fn iter(&self) -> impl Iterator<Item = (&Variant<'k>, &Variant<'v>)> {
        self.map.iter()
    }

    /// An iterator over the entries, as pairs of a key and a mutable reference to its value, in the
    /// order of the keys.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&Variant<'k>, &mut Variant<'v>)> {
        self.map.iter_mut()
    }

    // TODO: Provide more API like https://docs.rs/toml/0.5.5/toml/map/struct.Map.html
}

impl Display for Dict<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        dict_display_fmt(self, f, true)
    }
}

impl<'k, 'v> IntoIterator for Dict<'k, 'v> {
    type Item = (Variant<'k>, Variant<'v>);
    type IntoIter = <BTreeMap<Variant<'k>, Variant<'v>> as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.map.into_iter()
    }
}

pub(crate) fn dict_display_fmt(
    dict: &Dict<'_, '_>,
    f: &mut std::fmt::Formatter<'_>,
    type_annotate: bool,
) -> std::fmt::Result {
    if dict.map.is_empty() {
        if type_annotate {
            write!(f, "@{} ", dict.signature())?;
        }
        f.write_str("{}")?;
    } else {
        f.write_char('{')?;

        // Annotate only the first entry as the rest will be of the same type.
        let mut type_annotate = type_annotate;

        for (i, (key, value)) in dict.map.iter().enumerate() {
            value_display_fmt(key, f, type_annotate)?;
            f.write_str(": ")?;
            value_display_fmt(value, f, type_annotate)?;
            type_annotate = false;

            if i + 1 < dict.map.len() {
                f.write_str(", ")?;
            }
        }

        f.write_char('}')?;
    }

    Ok(())
}

impl Serialize for Dict<'_, '_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(self.map.len()))?;
        for (key, value) in self.map.iter() {
            key.serialize_value_as_dict_key(&mut map)?;
            value.serialize_value_as_dict_value(&mut map)?;
        }

        map.end()
    }
}

// Conversion of Dict to Map types
macro_rules! from_dict {
    ($ty:ident <K $(: $kbound1:ident $(+ $kbound2:ident)*)*, V $(, $typaram:ident)*>) => {
        impl<'k, 'v, K, V $(, $typaram)*> TryFrom<Dict<'k, 'v>> for $ty<K, V $(, $typaram)*>
        where
            K: Basic + TryFrom<Variant<'k>> $(+ $kbound1 $(+ $kbound2)*)*,
            V: TryFrom<Variant<'v>>,
            K::Error: Into<crate::Error>,
            V::Error: Into<crate::Error>,
            $($typaram: BuildHasher + Default,)*
        {
            type Error = Error;

            fn try_from(v: Dict<'k, 'v>) -> Result<Self, Self::Error> {
                v.map.into_iter().map(|(key, value)| {
                    let key = if let Variant::Variant(v) = key {
                        K::try_from(*v)
                    } else {
                        K::try_from(key)
                    }
                    .map_err(Into::into)?;

                    let value = if let Variant::Variant(v) = value {
                        V::try_from(*v)
                    } else {
                        V::try_from(value)
                    }
                    .map_err(Into::into)?;

                    Ok((key, value))
                }).collect::<Result<_, _>>()
            }
        }
    };
}
from_dict!(HashMap<K: Eq + Hash, V, H>);
from_dict!(BTreeMap<K: Ord, V>);

// TODO: this could be useful
// impl<'d, 'k, 'v, K, V, H> TryFrom<&'d Dict<'k, 'v>> for HashMap<&'k K, &'v V, H>

// Conversion of Hashmap to Dict
macro_rules! to_dict {
    ($ty:ident <K $(: $kbound1:ident $(+ $kbound2:ident)*)*, V $(, $typaram:ident)*>) => {
        impl<'k, 'v, K, V $(, $typaram)*> From<$ty<K, V $(, $typaram)*>> for Dict<'k, 'v>
        where
            K: Basic + Into<Variant<'k>>,
            V: Type + Into<Variant<'v>>,
            $($typaram: BuildHasher,)*
        {
            fn from(value: $ty<K, V $(, $typaram)*>) -> Self {
                // An array of bytes in a `Variant` holds a cell that `Array::inner` fills, which
                // neither the order nor the hash of the `Variant` depends on.
                #[allow(clippy::mutable_key_type)]
                let entries = value
                    .into_iter()
                    .map(|(key, value)| (Variant::new(key), Variant::new(value)))
                    .collect();
                let signature = const { &Signature::static_dict(K::SIGNATURE, V::SIGNATURE) };

                Self {
                    map: entries,
                    signature: SharedSignature::from_static(signature),
                }
            }
        }
    };
}
to_dict!(HashMap<K: Eq + Hash, V, H>);
to_dict!(BTreeMap<K: Ord, V>);
