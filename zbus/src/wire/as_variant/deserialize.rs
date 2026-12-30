use core::str;
use std::marker::PhantomData;

use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use crate::wire::{
    Signature, Type,
    variant::{Field, reject_gvariant_types},
};

/// A wrapper to deserialize a value to `T: Type + serde::Deserialize`.
///
/// When the type of a value is well-known, you may avoid the cost and complexity of wrapping to a
/// generic [`enum@crate::Variant`] and instead use this wrapper.
///
/// In formats other than D-Bus, such as JSON, this wrapper only checks the signature that comes
/// with the value. `T` decides whether the value itself is valid. For example, a [`Signature`]
/// accepts GVariant's types there if the program also uses zgvariant. Encoding such a value for
/// D-Bus fails.
///
/// ```
/// # use zbus::{as_variant::{Deserialize, Serialize}, wire::{LE, serialized::Context, to_bytes}};
/// #
/// # let ctxt = Context::new(LE, 0);
/// # let array = [0, 1, 2];
/// # let v = Serialize(&array);
/// # let encoded = to_bytes(ctxt, &v).unwrap();
/// let decoded: Deserialize<[u8; 3]> = encoded.deserialize().unwrap().0;
/// # assert_eq!(decoded.0, array);
/// ```
pub struct Deserialize<'de, T: Type + serde::Deserialize<'de>>(
    pub T,
    std::marker::PhantomData<&'de T>,
);

impl<'de, T: Type + serde::Deserialize<'de>> serde::Deserialize<'de> for Deserialize<'de, T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // `Variant`/`OwnedVariant` (and any other type whose signature is already `v`) deserialize
        // themselves from a variant, so the extra unwrapping below would expect a
        // variant-of-variant. Just delegate to their own `Deserialize` impl in that case.
        if T::SIGNATURE == &Signature::Variant {
            return Ok(Deserialize(T::deserialize(deserializer)?, PhantomData));
        }

        Ok(Deserialize(
            deserializer.deserialize_struct(
                "Variant",
                FIELDS,
                DeserializeValueVisitor(PhantomData),
            )?,
            PhantomData,
        ))
    }
}

const SIGNATURE: &str = "signature";
const VALUE: &str = "value";
const FIELDS: &[&str] = &[SIGNATURE, VALUE];

struct DeserializeValueVisitor<T>(PhantomData<T>);

impl<'de, T: Type + serde::Deserialize<'de>> Visitor<'de> for DeserializeValueVisitor<T> {
    type Value = T;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Variant")
    }

    fn visit_seq<V>(self, mut seq: V) -> Result<Self::Value, V::Error>
    where
        V: SeqAccess<'de>,
    {
        let sig: Signature = seq
            .next_element()?
            .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
        check_signature::<T, _>(&sig)?;

        seq.next_element()?
            .ok_or_else(|| serde::de::Error::invalid_length(1, &self))
    }

    // `Serialize` writes a struct, which the D-Bus format hands back as the sequence above but a
    // self-describing format hands back as a map, in whatever order the producer wrote the two
    // fields. `T` is known here, so the value can be read whenever it turns up and the signature
    // only has to be checked against it.
    fn visit_map<V>(self, mut map: V) -> Result<Self::Value, V::Error>
    where
        V: MapAccess<'de>,
    {
        let mut seen_signature = false;
        let mut value: Option<T> = None;

        while let Some(field) = map.next_key()? {
            match field {
                Field::Signature => {
                    if seen_signature {
                        return Err(serde::de::Error::duplicate_field(SIGNATURE));
                    }
                    check_signature::<T, _>(&map.next_value()?)?;
                    seen_signature = true;
                }
                Field::Value => {
                    if value.is_some() {
                        return Err(serde::de::Error::duplicate_field(VALUE));
                    }
                    value = Some(map.next_value()?);
                }
                Field::Unknown => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }

        if !seen_signature {
            return Err(serde::de::Error::missing_field(SIGNATURE));
        }
        value.ok_or_else(|| serde::de::Error::missing_field(VALUE))
    }
}

/// Check that the signature that came with a value is that of `T`, and has no type that is
/// specific to GVariant.
fn check_signature<T, E>(signature: &Signature) -> Result<(), E>
where
    T: Type,
    E: serde::de::Error,
{
    reject_gvariant_types(signature)?;
    if signature == T::SIGNATURE {
        return Ok(());
    }

    Err(E::invalid_value(
        serde::de::Unexpected::Str(&signature.to_string()),
        &format!("a value of signature `{}`", T::SIGNATURE).as_str(),
    ))
}

impl<'de, T: Type + serde::Deserialize<'de>> Type for Deserialize<'de, T> {
    const SIGNATURE: &'static Signature = &Signature::Variant;
}

/// Deserialize a value as a [`enum@zbus::Variant`].
pub fn deserialize<'de, T, D>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: serde::Deserialize<'de> + Type + 'de,
{
    use serde::Deserialize as _;

    Deserialize::deserialize(deserializer).map(|v| v.0)
}

/// Deserialize an optional value as a [`enum@zbus::Variant`].
pub fn deserialize_optional<'de, T, D>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::Deserialize<'de> + Type + 'de,
{
    deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::as_variant::Serialize;

    // `Serialize` writes a struct. D-Bus reads that back as a sequence; a self-describing format
    // reads it back as a map, so both visitors have to exist for a value to survive a trip through
    // one of those.
    #[test]
    fn round_trips_through_a_self_describing_format() {
        let json = serde_json::to_string(&Serialize(&42u32)).unwrap();
        assert_eq!(json, r#"{"signature":"u","value":42}"#);

        let Deserialize(value, _) = serde_json::from_str::<Deserialize<'_, u32>>(&json).unwrap();
        assert_eq!(value, 42);
    }

    #[test]
    fn reads_the_fields_in_either_order() {
        let Deserialize(value, _) =
            serde_json::from_str::<Deserialize<'_, u32>>(r#"{"value":42,"signature":"u"}"#)
                .unwrap();
        assert_eq!(value, 42);
    }

    #[test]
    fn reads_the_names_that_zvariant_4_wrote() {
        let json = r#"{"zvariant::Value::Signature":"u","zvariant::Value::Value":42}"#;
        let Deserialize(value, _) = serde_json::from_str::<Deserialize<'_, u32>>(json).unwrap();
        assert_eq!(value, 42);
    }

    #[test]
    fn still_checks_the_signature_from_a_map() {
        // The signature is checked before the value, unless that comes first.
        for json in [
            r#"{"signature":"s","value":"a"}"#,
            r#"{"value":42,"signature":"s"}"#,
        ] {
            let err = serde_json::from_str::<Deserialize<'_, u32>>(json)
                .err()
                .expect("a signature that is not `u` should be refused");
            assert!(err.to_string().contains("signature `u`"), "{err}");
        }

        let err = serde_json::from_str::<Deserialize<'_, u32>>(r#"{"value":42}"#)
            .err()
            .expect("a map without a signature should be refused");
        assert!(
            err.to_string().contains("missing field `signature`"),
            "{err}"
        );
    }

    #[test]
    fn refuses_a_field_that_comes_twice_before_reading_it_again() {
        for (json, field) in [
            (r#"{"signature":"u","signature":"s","value":42}"#, SIGNATURE),
            (r#"{"signature":"u","value":42,"value":"a"}"#, VALUE),
        ] {
            let err = serde_json::from_str::<Deserialize<'_, u32>>(json)
                .err()
                .expect("a field that comes twice should be refused");
            let expected = format!("duplicate field `{field}`");
            assert!(err.to_string().contains(&expected), "{err}");
        }
    }
}
