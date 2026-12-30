use serde::de::{self, DeserializeSeed, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor};

use crate::wire::{Array, Dict, Signature, Type, Variant};

/// Deserializes a property value directly from its in-memory representation.
#[doc(hidden)]
pub fn deserialize_for_property<'de, T>(value: &'de Variant<'_>) -> crate::Result<T>
where
    T: Type + serde::Deserialize<'de>,
{
    T::deserialize(ValueDeserializer::new(value, T::SIGNATURE, false))
}

struct ValueDeserializer<'de, 'sig> {
    value: &'de Variant<'de>,
    expected: &'sig Signature,
    unwrap_variant: bool,
    variant_payload: bool,
}

impl<'de, 'sig> ValueDeserializer<'de, 'sig> {
    fn new(value: &'de Variant<'de>, expected: &'sig Signature, unwrap_variant: bool) -> Self {
        Self {
            value,
            expected,
            unwrap_variant,
            variant_payload: false,
        }
    }

    fn actual(&self) -> &'de Variant<'de> {
        if self.unwrap_variant
            && self.expected != &Signature::Variant
            && let Variant::Variant(value) = self.value
        {
            return value;
        }

        self.value
    }

    fn check(&self) -> crate::Result<&'de Variant<'de>> {
        let value = self.actual();
        if self.expected == &Signature::Variant
            || signatures_compatible(value.value_signature(), self.expected, self.unwrap_variant)
        {
            Ok(value)
        } else {
            Err(crate::Error::signature_mismatch(
                value.value_signature(),
                &self.expected.to_string(),
            ))
        }
    }

    fn variant_access(&self) -> VariantSeqAccess<'de> {
        if self.unwrap_variant || self.variant_payload {
            VariantSeqAccess::new_existing(self.actual())
        } else {
            VariantSeqAccess::new(self.actual())
        }
    }

    #[cfg(feature = "option-as-array")]
    fn child(
        &self,
        value: &'de Variant<'de>,
        expected: &'sig Signature,
        unwrap_variant: bool,
    ) -> Self {
        Self::new(value, expected, unwrap_variant)
    }

    fn mismatch(&self, expected: &'static str) -> crate::Error {
        crate::Error::signature_mismatch(self.actual().value_signature(), expected)
    }

    fn bytes(&self) -> crate::Result<Vec<u8>> {
        let expected = self.expected_array_element()?;
        if expected != &Signature::U8 {
            return Err(self.mismatch("an array of bytes"));
        }

        let Variant::Array(array) = self.check()? else {
            return Err(self.mismatch("an array of bytes"));
        };
        if let Some(bytes) = array.bytes() {
            return Ok(bytes.to_vec());
        }
        array
            .elements()
            .map(|value| match Self::new(value, expected, true).check()? {
                Variant::U8(value) => Ok(*value),
                _ => Err(self.mismatch("an array of bytes")),
            })
            .collect()
    }

    fn expected_array_element(&self) -> crate::Result<&'sig Signature> {
        match self.expected {
            Signature::Array(element) => Ok(element.signature()),
            _ => Err(self.mismatch("an array")),
        }
    }
}

impl<'de, 'sig> de::Deserializer<'de> for ValueDeserializer<'de, 'sig> {
    type Error = crate::Error;

    fn deserialize_any<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        if self.expected == &Signature::Variant {
            return visitor.visit_seq(self.variant_access());
        }

        match self.check()? {
            Variant::U8(value) => visitor.visit_u8(*value),
            Variant::Bool(value) => visitor.visit_bool(*value),
            Variant::I16(value) => visitor.visit_i16(*value),
            Variant::U16(value) => visitor.visit_u16(*value),
            Variant::I32(value) => visitor.visit_i32(*value),
            Variant::U32(value) => visitor.visit_u32(*value),
            Variant::I64(value) => visitor.visit_i64(*value),
            Variant::U64(value) => visitor.visit_u64(*value),
            Variant::F64(value) => visitor.visit_f64(*value),
            Variant::Str(value) => visitor.visit_borrowed_str(value.as_str()),
            Variant::Signature(value) => visitor.visit_string(value.to_string()),
            Variant::ObjectPath(value) => visitor.visit_borrowed_str(value.as_str()),
            Variant::Array(array) => visitor.visit_seq(ArrayAccess::new(array, self.expected)),
            Variant::Dict(dict) => visitor.visit_map(DictAccess::new(dict, self.expected)),
            Variant::Structure(structure) => {
                visitor.visit_seq(StructureAccess::new(structure.fields(), self.expected))
            }
            #[cfg(unix)]
            Variant::Fd(fd) => visitor.visit_i32(std::os::fd::AsRawFd::as_raw_fd(fd)),
            // This is in the variant that `check` unwrapped.
            Variant::Variant(_) => Err(crate::Error::signature_mismatch(
                &Signature::Variant,
                &self.expected.to_string(),
            )),
        }
    }

    fn deserialize_bool<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        match self.check()? {
            Variant::Bool(value) => visitor.visit_bool(*value),
            _ => Err(self.mismatch("a boolean")),
        }
    }

    fn deserialize_i8<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        self.deserialize_i16(visitor)
    }

    fn deserialize_i16<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        match self.check()? {
            Variant::I16(value) => visitor.visit_i16(*value),
            _ => Err(self.mismatch("an int16")),
        }
    }

    fn deserialize_i32<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        match self.check()? {
            Variant::I32(value) => visitor.visit_i32(*value),
            #[cfg(unix)]
            Variant::Fd(value) => visitor.visit_i32(std::os::fd::AsRawFd::as_raw_fd(value)),
            _ => Err(self.mismatch("an int32")),
        }
    }

    fn deserialize_i64<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        match self.check()? {
            Variant::I64(value) => visitor.visit_i64(*value),
            _ => Err(self.mismatch("an int64")),
        }
    }

    fn deserialize_u8<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        match self.check()? {
            Variant::U8(value) => visitor.visit_u8(*value),
            _ => Err(self.mismatch("a byte")),
        }
    }

    fn deserialize_u16<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        match self.check()? {
            Variant::U16(value) => visitor.visit_u16(*value),
            _ => Err(self.mismatch("a uint16")),
        }
    }

    fn deserialize_u32<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        match self.check()? {
            Variant::U32(value) => visitor.visit_u32(*value),
            _ => Err(self.mismatch("a uint32")),
        }
    }

    fn deserialize_u64<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        match self.check()? {
            Variant::U64(value) => visitor.visit_u64(*value),
            _ => Err(self.mismatch("a uint64")),
        }
    }

    fn deserialize_f32<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        match self.check()? {
            Variant::F64(value) => {
                if value.is_finite() && *value > f32::MAX as f64 {
                    return Err(de::Error::invalid_value(
                        de::Unexpected::Float(*value),
                        &"Too large for f32",
                    ));
                }
                visitor.visit_f32(*value as f32)
            }
            _ => Err(self.mismatch("a float")),
        }
    }

    fn deserialize_f64<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        match self.check()? {
            Variant::F64(value) => visitor.visit_f64(*value),
            _ => Err(self.mismatch("a double")),
        }
    }

    fn deserialize_char<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        self.deserialize_str(visitor)
    }

    fn deserialize_str<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        match self.check()? {
            Variant::Str(value) => visitor.visit_borrowed_str(value.as_str()),
            Variant::Signature(value) => visitor.visit_string(value.to_string()),
            Variant::ObjectPath(value) => visitor.visit_borrowed_str(value.as_str()),
            _ => Err(self.mismatch("a string")),
        }
    }

    fn deserialize_string<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        self.deserialize_str(visitor)
    }

    fn deserialize_bytes<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        let bytes = self.bytes()?;
        visitor.visit_byte_buf(bytes)
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        self.deserialize_bytes(visitor)
    }

    fn deserialize_option<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        #[cfg(feature = "option-as-array")]
        {
            let value = self.check()?;
            let array = match value {
                Variant::Array(array) => array,
                _ => return Err(self.mismatch("an option array")),
            };
            let element_signature = self.expected_array_element()?;
            let mut elements = array.elements();
            match (elements.next(), elements.next()) {
                (None, _) => visitor.visit_none(),
                (Some(value), None) => {
                    visitor.visit_some(self.child(value, element_signature, true))
                }
                _ => Err(de::Error::invalid_length(
                    array.len(),
                    &"an option array of 0 or 1 item",
                )),
            }
        }
        #[cfg(not(feature = "option-as-array"))]
        {
            let _ = visitor;
            Err(de::Error::custom(
                "Can only decode Option<T> from a Variant if the `option-as-array` feature is \
                 enabled",
            ))
        }
    }

    fn deserialize_unit<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        self.check()?;
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V>(self, _name: &'static str, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        self.check()?;
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        if self.expected == &Signature::Variant {
            return visitor.visit_seq(self.variant_access());
        }
        match self.check()? {
            Variant::Array(array) => visitor.visit_seq(ArrayAccess::new(array, self.expected)),
            Variant::Structure(structure) => {
                visitor.visit_seq(StructureAccess::new(structure.fields(), self.expected))
            }
            Variant::U8(_) if self.expected == &Signature::U8 => visitor.visit_seq(EmptyAccess),
            _ => Err(self.mismatch("an array or structure")),
        }
    }

    fn deserialize_map<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        match self.check()? {
            Variant::Dict(dict) => visitor.visit_map(DictAccess::new(dict, self.expected)),
            _ => Err(self.mismatch("a dictionary")),
        }
    }

    fn deserialize_tuple<V>(self, _len: usize, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        if matches!(self.expected, Signature::Dict { .. }) {
            self.deserialize_map(visitor)
        } else {
            self.deserialize_seq(visitor)
        }
    }

    fn deserialize_enum<V>(
        self,
        name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        let value = self.check()?;
        let access = match value {
            Variant::Structure(structure) => {
                ValueEnumAccess::structure(structure.fields(), self.expected)?
            }
            _ => ValueEnumAccess::scalar(value, self.expected),
        };
        let _ = name;
        visitor.visit_enum(access)
    }

    fn deserialize_identifier<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        self.deserialize_any(visitor)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        self.deserialize_any(visitor)
    }

    fn is_human_readable(&self) -> bool {
        false
    }
}

struct ArrayAccess<'de> {
    array: &'de Array<'de>,
    index: usize,
    expected: Signature,
}

impl<'de> ArrayAccess<'de> {
    fn new(array: &'de Array<'de>, expected: &Signature) -> Self {
        let expected = match expected {
            Signature::Array(element) => element.signature().clone(),
            _ => expected.clone(),
        };
        Self {
            array,
            index: 0,
            expected,
        }
    }
}

impl<'de> SeqAccess<'de> for ArrayAccess<'de> {
    type Error = crate::Error;

    fn next_element_seed<T>(&mut self, seed: T) -> crate::Result<Option<T::Value>>
    where
        T: DeserializeSeed<'de>,
    {
        let Some(value) = self.array.element(self.index) else {
            return Ok(None);
        };
        self.index += 1;
        seed.deserialize(ValueDeserializer::new(value, &self.expected, true))
            .map(Some)
    }
}

struct DictAccess<'de> {
    entries: Box<dyn Iterator<Item = (&'de Variant<'de>, &'de Variant<'de>)> + 'de>,
    key: Signature,
    value: Signature,
    pending_value: Option<&'de Variant<'de>>,
}

impl<'de> DictAccess<'de> {
    fn new(dict: &'de Dict<'de, 'de>, expected: &Signature) -> Self {
        let (key, value) = match expected {
            Signature::Dict { key, value } => (key.signature().clone(), value.signature().clone()),
            _ => (Signature::Variant, Signature::Variant),
        };
        Self {
            entries: Box::new(dict.iter()),
            key,
            value,
            pending_value: None,
        }
    }
}

impl<'de> MapAccess<'de> for DictAccess<'de> {
    type Error = crate::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> crate::Result<Option<K::Value>>
    where
        K: DeserializeSeed<'de>,
    {
        let Some((key, value)) = self.entries.next() else {
            return Ok(None);
        };
        self.pending_value = Some(value);
        seed.deserialize(ValueDeserializer::new(key, &self.key, false))
            .map(Some)
    }

    fn next_value_seed<V>(&mut self, seed: V) -> crate::Result<V::Value>
    where
        V: DeserializeSeed<'de>,
    {
        let value = self.pending_value.take().ok_or_else(|| {
            crate::Error::Failure("map value requested before map key".to_owned())
        })?;
        seed.deserialize(ValueDeserializer::new(value, &self.value, true))
    }
}

struct StructureAccess<'de> {
    fields: &'de [Variant<'de>],
    signatures: Vec<Signature>,
    index: usize,
}

impl<'de> StructureAccess<'de> {
    fn new(fields: &'de [Variant<'de>], expected: &Signature) -> Self {
        let signatures = match expected {
            Signature::Structure(signatures) => signatures.iter().cloned().collect(),
            _ => vec![],
        };
        Self {
            fields,
            signatures,
            index: 0,
        }
    }
}

impl<'de> SeqAccess<'de> for StructureAccess<'de> {
    type Error = crate::Error;

    fn next_element_seed<T>(&mut self, seed: T) -> crate::Result<Option<T::Value>>
    where
        T: DeserializeSeed<'de>,
    {
        let Some(value) = self.fields.get(self.index) else {
            return Ok(None);
        };
        let Some(signature) = self.signatures.get(self.index) else {
            return Err(de::Error::invalid_length(self.fields.len(), &"a structure"));
        };
        self.index += 1;
        seed.deserialize(ValueDeserializer::new(value, signature, true))
            .map(Some)
    }
}

struct EmptyAccess;

impl<'de> SeqAccess<'de> for EmptyAccess {
    type Error = crate::Error;

    fn next_element_seed<T>(&mut self, _seed: T) -> crate::Result<Option<T::Value>>
    where
        T: DeserializeSeed<'de>,
    {
        Ok(None)
    }

    fn size_hint(&self) -> Option<usize> {
        Some(0)
    }
}

struct VariantSeqAccess<'de> {
    signature: Signature,
    value: &'de Variant<'de>,
    index: usize,
}

impl<'de> VariantSeqAccess<'de> {
    fn new(value: &'de Variant<'de>) -> Self {
        let signature = value.value_signature().clone();
        Self {
            signature,
            value,
            index: 0,
        }
    }

    fn new_existing(value: &'de Variant<'de>) -> Self {
        match value {
            Variant::Variant(value) => Self::new(value),
            value => Self::new(value),
        }
    }
}

impl<'de> SeqAccess<'de> for VariantSeqAccess<'de> {
    type Error = crate::Error;

    fn next_element_seed<T>(&mut self, seed: T) -> crate::Result<Option<T::Value>>
    where
        T: DeserializeSeed<'de>,
    {
        match self.index {
            0 => {
                self.index = 1;
                seed.deserialize(serde::de::value::StringDeserializer::<crate::Error>::new(
                    self.signature.to_string(),
                ))
                .map(Some)
            }
            1 => {
                self.index = 2;
                let mut de = ValueDeserializer::new(self.value, &self.signature, false);
                de.variant_payload = self.signature == Signature::Variant;
                seed.deserialize(de).map(Some)
            }
            _ => Ok(None),
        }
    }
}

struct ValueEnumAccess<'de> {
    discriminant: &'de Variant<'de>,
    discriminant_signature: Signature,
    payload: Option<&'de Variant<'de>>,
    payload_signature: Option<Signature>,
}

impl<'de> ValueEnumAccess<'de> {
    fn scalar(value: &'de Variant<'de>, expected: &Signature) -> Self {
        Self {
            discriminant: value,
            discriminant_signature: expected.clone(),
            payload: None,
            payload_signature: None,
        }
    }

    fn structure(value: &'de [Variant<'de>], expected: &Signature) -> crate::Result<Self> {
        let Signature::Structure(signatures) = expected else {
            return Err(crate::Error::signature_mismatch(
                expected,
                "an enum structure",
            ));
        };
        let Some(discriminant) = value.first() else {
            return Err(de::Error::invalid_length(0, &"an enum discriminant"));
        };
        let mut signatures = signatures.iter();
        let Some(discriminant_signature) = signatures.next() else {
            return Err(de::Error::invalid_length(0, &"an enum discriminant"));
        };
        let payload = value.get(1);
        let payload_signature = signatures.next();
        if payload.is_some() != payload_signature.is_some() {
            return Err(de::Error::invalid_length(value.len(), &"an enum payload"));
        }
        Ok(Self {
            discriminant,
            discriminant_signature: discriminant_signature.clone(),
            payload,
            payload_signature: payload_signature.cloned(),
        })
    }
}

impl<'de> EnumAccess<'de> for ValueEnumAccess<'de> {
    type Error = crate::Error;
    type Variant = ValueVariantAccess<'de>;

    fn variant_seed<V>(self, seed: V) -> crate::Result<(V::Value, Self::Variant)>
    where
        V: DeserializeSeed<'de>,
    {
        let variant = seed.deserialize(ValueDeserializer::new(
            self.discriminant,
            &self.discriminant_signature,
            false,
        ))?;
        Ok((
            variant,
            ValueVariantAccess {
                payload: self.payload,
                payload_signature: self.payload_signature,
            },
        ))
    }
}

struct ValueVariantAccess<'de> {
    payload: Option<&'de Variant<'de>>,
    payload_signature: Option<Signature>,
}

impl<'de> VariantAccess<'de> for ValueVariantAccess<'de> {
    type Error = crate::Error;

    fn unit_variant(self) -> crate::Result<()> {
        if self.payload.is_none() {
            Ok(())
        } else {
            Err(de::Error::invalid_length(2, &"a unit enum"))
        }
    }

    fn newtype_variant_seed<T>(self, seed: T) -> crate::Result<T::Value>
    where
        T: DeserializeSeed<'de>,
    {
        let Some((value, signature)) = self.payload.zip(self.payload_signature.as_ref()) else {
            return Err(de::Error::invalid_length(1, &"an enum payload"));
        };
        seed.deserialize(ValueDeserializer::new(value, signature, true))
    }

    fn tuple_variant<V>(self, _len: usize, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        self.fields_access(visitor)
    }

    fn struct_variant<V>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        self.fields_access(visitor)
    }
}

impl<'de> ValueVariantAccess<'de> {
    fn fields_access<V>(self, visitor: V) -> crate::Result<V::Value>
    where
        V: Visitor<'de>,
    {
        let Some((Variant::Structure(structure), Signature::Structure(signatures))) =
            self.payload.zip(self.payload_signature)
        else {
            return Err(de::Error::invalid_type(
                de::Unexpected::Other("non-structure enum payload"),
                &"a structure enum payload",
            ));
        };
        visitor.visit_seq(EnumFieldsAccess::new(
            structure.fields(),
            signatures.iter().cloned().collect(),
        ))
    }
}

struct EnumFieldsAccess<'de> {
    fields: &'de [Variant<'de>],
    signatures: Vec<Signature>,
    index: usize,
}

impl<'de> EnumFieldsAccess<'de> {
    fn new(fields: &'de [Variant<'de>], signatures: Vec<Signature>) -> Self {
        Self {
            fields,
            signatures,
            index: 0,
        }
    }
}

impl<'de> SeqAccess<'de> for EnumFieldsAccess<'de> {
    type Error = crate::Error;

    fn next_element_seed<T>(&mut self, seed: T) -> crate::Result<Option<T::Value>>
    where
        T: DeserializeSeed<'de>,
    {
        let Some(value) = self.fields.get(self.index) else {
            return Ok(None);
        };
        let Some(signature) = self.signatures.get(self.index) else {
            return Err(de::Error::invalid_length(
                self.fields.len(),
                &"an enum payload",
            ));
        };
        self.index += 1;
        seed.deserialize(ValueDeserializer::new(value, signature, true))
            .map(Some)
    }
}

fn signatures_compatible(actual: &Signature, expected: &Signature, unwrap_variant: bool) -> bool {
    if actual == expected {
        return true;
    }
    if unwrap_variant && actual == &Signature::Variant && expected != &Signature::Variant {
        return true;
    }

    match (actual, expected) {
        (Signature::Array(actual), Signature::Array(expected)) => {
            signatures_compatible(actual.signature(), expected.signature(), true)
        }
        (
            Signature::Dict {
                key: actual_key,
                value: actual_value,
            },
            Signature::Dict {
                key: expected_key,
                value: expected_value,
            },
        ) => {
            signatures_compatible(actual_key.signature(), expected_key.signature(), false)
                && signatures_compatible(actual_value.signature(), expected_value.signature(), true)
        }
        (Signature::Structure(actual), Signature::Structure(expected)) => {
            actual.len() == expected.len()
                && actual
                    .iter()
                    .zip(expected.iter())
                    .all(|(actual, expected)| signatures_compatible(actual, expected, false))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde::Deserialize;

    use super::*;
    use crate::wire::{Array, OwnedVariant, Structure, Type};

    fn convert_property_value<T>(value: &Variant<'_>) -> T
    where
        T: for<'de> Deserialize<'de> + Type,
    {
        deserialize_for_property(value).unwrap()
    }

    #[test]
    fn unwraps_array_variants() {
        let mut array = Array::new(&Signature::Variant);
        array
            .append(Variant::Variant(Box::new(Variant::from("one"))))
            .unwrap();
        array
            .append(Variant::Variant(Box::new(Variant::from("two"))))
            .unwrap();

        assert_eq!(
            convert_property_value::<Vec<String>>(&Variant::Array(array)),
            ["one", "two"]
        );
    }

    #[test]
    fn rejects_variants_in_unwrapped_variants() {
        // An untagged enum tells its variants apart by the type of the value, so it deserializes
        // a value of any type.
        #[derive(Debug, PartialEq, Deserialize, Type)]
        #[serde(untagged)]
        #[zbus(signature = "u")]
        enum Untagged {
            Number(u32),
        }

        let in_variant = |value| Variant::Variant(Box::new(value));
        let array_of = |value| {
            let mut array = Array::new(&Signature::Variant);
            array.append(value).unwrap();
            Variant::Array(array)
        };

        let array = array_of(in_variant(Variant::from(42_u32)));
        assert_eq!(
            convert_property_value::<Vec<Untagged>>(&array),
            [Untagged::Number(42)]
        );
        assert_eq!(convert_property_value::<Vec<u32>>(&array), [42]);

        let array = array_of(in_variant(in_variant(Variant::from(42_u32))));
        deserialize_for_property::<Vec<Untagged>>(&array).unwrap_err();
        deserialize_for_property::<Vec<u32>>(&array).unwrap_err();
    }

    #[test]
    fn unwraps_variants_in_nested_containers() {
        let mut inner = Array::new(&Signature::Variant);
        inner
            .append(Variant::Variant(Box::new(Variant::from("value"))))
            .unwrap();
        let mut outer = Array::new(inner.signature());
        outer.append(Variant::Array(inner)).unwrap();
        let structure = Structure::builder()
            .append_field(Variant::Array(outer))
            .build()
            .unwrap();
        let decoded: (Vec<Vec<String>>,) = convert_property_value(&Variant::Structure(structure));

        assert_eq!(decoded.0, [vec!["value".to_string()]]);
    }

    #[test]
    fn unwraps_dict_variants() {
        let mut dict = Dict::new(&Signature::Str, &Signature::Variant);
        dict.append(
            Variant::from("key"),
            Variant::Variant(Box::new(Variant::from("value"))),
        )
        .unwrap();

        assert_eq!(
            convert_property_value::<HashMap<String, String>>(&Variant::Dict(dict))["key"],
            "value"
        );
    }

    #[test]
    fn unwraps_variants_in_nested_dicts() {
        let mut properties = Dict::new(&Signature::Str, &Signature::Variant);
        properties
            .append(
                Variant::from("ssid"),
                Variant::Variant(Box::new(Variant::from("home"))),
            )
            .unwrap();
        let mut interfaces = Dict::new(&Signature::Str, properties.signature());
        interfaces
            .append(Variant::from("802-11-wireless"), Variant::Dict(properties))
            .unwrap();

        let decoded: HashMap<String, HashMap<String, String>> =
            convert_property_value(&Variant::Dict(interfaces));
        assert_eq!(decoded["802-11-wireless"]["ssid"], "home");
    }

    #[test]
    fn rejects_unrelated_empty_containers() {
        let array = Variant::Array(Array::new(&Signature::I32));
        assert!(deserialize_for_property::<Vec<String>>(&array).is_err());

        let dict = Variant::Dict(Dict::new(&Signature::I32, &Signature::Str));
        assert!(deserialize_for_property::<HashMap<String, String>>(&dict).is_err());
    }

    #[test]
    fn preserves_variant_values() {
        let value = Variant::U32(42);
        let decoded: Variant<'_> = deserialize_for_property(&value).unwrap();
        assert_eq!(decoded, Variant::U32(42));

        let decoded = convert_property_value::<OwnedVariant>(&value);
        assert_eq!(decoded, OwnedVariant::from(42_u32));

        let value = Variant::Variant(Box::new(Variant::U32(42)));
        let decoded = convert_property_value::<OwnedVariant>(&value);
        assert_eq!(decoded, OwnedVariant::try_from(value).unwrap());
    }

    #[test]
    fn unwraps_variant_structure_and_enum_fields() {
        #[derive(Debug, PartialEq, serde::Deserialize, serde::Serialize, crate::Type)]
        struct WithValue(u32, OwnedVariant);

        #[derive(Debug, PartialEq, serde::Deserialize, serde::Serialize, crate::Type)]
        enum NewType {
            First(OwnedVariant),
            Second(OwnedVariant),
        }

        #[derive(Debug, PartialEq, serde::Deserialize, serde::Serialize, crate::Type)]
        enum Fields {
            First(u8, OwnedVariant),
            Second { y: u8, value: OwnedVariant },
        }

        #[derive(Debug, PartialEq, serde::Deserialize, serde::Serialize, crate::Type)]
        enum WithStruct {
            First(WithValue),
            Second(WithValue),
        }

        let value = WithValue(7, OwnedVariant::from(42_u32));
        let serialized = Variant::from(super::super::to_owned_variant(&value).unwrap());
        assert_eq!(convert_property_value::<WithValue>(&serialized), value);

        let value = NewType::Second(OwnedVariant::from(42_u32));
        let serialized = Variant::from(super::super::to_owned_variant(&value).unwrap());
        assert_eq!(convert_property_value::<NewType>(&serialized), value);

        let value = Fields::Second {
            y: 7,
            value: OwnedVariant::from(42_u32),
        };
        let serialized = Variant::from(super::super::to_owned_variant(&value).unwrap());
        assert_eq!(convert_property_value::<Fields>(&serialized), value);

        let value = WithStruct::Second(WithValue(7, OwnedVariant::from(42_u32)));
        let serialized = Variant::from(super::super::to_owned_variant(&value).unwrap());
        assert_eq!(convert_property_value::<WithStruct>(&serialized), value);
    }

    #[test]
    fn borrows_strings_from_values() {
        let value = Variant::from("borrowed");
        let decoded: &str = deserialize_for_property(&value).unwrap();
        assert_eq!(decoded, "borrowed");
    }

    #[test]
    fn deserializes_signatures() {
        let value = Variant::Signature(Signature::try_from("a{sv}").unwrap());
        assert_eq!(
            deserialize_for_property::<Signature>(&value).unwrap(),
            Signature::try_from("a{sv}").unwrap()
        );
    }

    #[test]
    fn deserializes_repr_enums() {
        #[repr(u32)]
        #[derive(Debug, PartialEq, crate::Type, serde_repr::Deserialize_repr)]
        enum Kind {
            First = 1,
            Second = 2,
        }

        let value = Variant::U32(2);
        assert_eq!(
            deserialize_for_property::<Kind>(&value).unwrap(),
            Kind::Second
        );
    }

    #[test]
    fn deserializes_wire_enum_representations() {
        #[derive(Debug, PartialEq, crate::Type, serde::Deserialize)]
        enum Unit {
            First,
            Second,
        }

        let value = Variant::U32(1);
        assert_eq!(
            deserialize_for_property::<Unit>(&value).unwrap(),
            Unit::Second
        );

        #[derive(Debug, PartialEq, crate::Type, serde::Deserialize)]
        #[zbus(signature = "s")]
        #[serde(rename_all = "snake_case")]
        enum StringUnit {
            First,
            Second,
        }

        let value = Variant::from("second");
        assert_eq!(
            deserialize_for_property::<StringUnit>(&value).unwrap(),
            StringUnit::Second
        );

        #[derive(Debug, PartialEq, crate::Type, serde::Deserialize)]
        enum NewType {
            First(f64),
            Second(f64),
        }

        let value = Structure::builder()
            .append_field(Variant::U32(1))
            .append_field(Variant::F64(2.5))
            .build()
            .unwrap();
        assert_eq!(
            deserialize_for_property::<NewType>(&Variant::Structure(value)).unwrap(),
            NewType::Second(2.5)
        );

        #[derive(Debug, PartialEq, crate::Type, serde::Deserialize)]
        enum Fields {
            First(u8, u32),
            Second { y: u8, t: u32 },
        }

        let payload = Structure::builder()
            .append_field(Variant::U8(3))
            .append_field(Variant::U32(4))
            .build()
            .unwrap();
        let value = Structure::builder()
            .append_field(Variant::U32(1))
            .append_field(Variant::Structure(payload))
            .build()
            .unwrap();
        assert_eq!(
            deserialize_for_property::<Fields>(&Variant::Structure(value)).unwrap(),
            Fields::Second { y: 3, t: 4 }
        );
    }

    #[test]
    fn deserializes_value_containers_and_dict_structs() {
        #[derive(Debug, PartialEq, crate::DeserializeDict, crate::Type)]
        #[zbus(signature = "dict")]
        struct DictStruct {
            count: u32,
            name: String,
        }

        let mut dict = Dict::new(&Signature::Str, &Signature::Variant);
        dict.append(Variant::from("count"), Variant::new(Variant::from(7_u32)))
            .unwrap();
        dict.append(Variant::from("name"), Variant::new(Variant::from("dict")))
            .unwrap();
        assert_eq!(
            deserialize_for_property::<DictStruct>(&Variant::Dict(dict)).unwrap(),
            DictStruct {
                count: 7,
                name: "dict".to_owned(),
            }
        );

        let mut array = Array::new(&Signature::Variant);
        array.append(Variant::new(Variant::from("first"))).unwrap();
        array.append(Variant::new(Variant::from(42_u32))).unwrap();
        assert_eq!(
            deserialize_for_property::<Vec<Variant<'_>>>(&Variant::Array(array)).unwrap(),
            [Variant::from("first"), Variant::from(42_u32)],
        );
    }

    #[test]
    fn deserializes_empty_structs() {
        #[derive(serde::Deserialize, crate::Type)]
        struct Empty {}

        deserialize_for_property::<Empty>(&Variant::U8(0)).unwrap();
    }

    #[cfg(feature = "serde_bytes")]
    #[test]
    fn deserializes_variant_wrapped_bytes() {
        let mut values = Array::new(&Signature::Variant);
        for byte in [1_u8, 2, 3] {
            values
                .append(Variant::Variant(Box::new(Variant::from(byte))))
                .unwrap();
        }

        assert_eq!(
            deserialize_for_property::<serde_bytes::ByteBuf>(&Variant::Array(values)).unwrap(),
            serde_bytes::ByteBuf::from(vec![1, 2, 3]),
        );
    }

    #[cfg(feature = "option-as-array")]
    #[test]
    fn deserializes_option_arrays() {
        let some = Variant::Array(Array::from(vec![42_i32]));
        let none = Variant::Array(Array::new(&Signature::I32));
        let mut variants = Array::new(&Signature::Variant);
        variants
            .append(Variant::Variant(Box::new(Variant::from(42_i32))))
            .unwrap();
        assert_eq!(
            deserialize_for_property::<Option<i32>>(&some).unwrap(),
            Some(42)
        );
        assert_eq!(
            deserialize_for_property::<Option<i32>>(&none).unwrap(),
            None
        );
        assert_eq!(
            deserialize_for_property::<Option<i32>>(&Variant::Array(variants)).unwrap(),
            Some(42)
        );
    }
}
