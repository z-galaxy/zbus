//! The D-Bus encoding.
//!
//! This module holds the serde serializer and deserializer that implement the D-Bus wire format.
//! They are used through the functions of the [`wire`](crate::wire) module, such as
//! [`to_bytes`](crate::wire::to_bytes), and through
//! [`Data::deserialize`](crate::wire::serialized::Data::deserialize).

mod de;
pub(crate) use de::*;
mod ser;
pub use ser::*;

use crate::{
    Error, Result,
    wire::signature::{self, Signature},
};

/// Reject a signature that carries a type specific to GVariant before it reaches the D-Bus codec.
///
/// These types are the maybe (`m`) and the unit (`()`). They have no D-Bus wire representation, so
/// a signature containing one (whether given statically or read from a variant on the wire) is
/// invalid input rather than an internal invariant. It becomes reachable when
/// `zbus_utils/gvariant` is enabled — including transitively via a co-located `zgvariant` — so this
/// must return an error, not panic.
pub(crate) fn reject_gvariant_types(signature: &Signature) -> Result<()> {
    // On its own, the signature of the unit type is also that of `struct Foo();`. A value of such a
    // type is the body of a message without arguments.
    let is_unit = matches!(signature, Signature::Structure(fields) if fields.is_empty());

    if signature.contains_gvariant_type() && !is_unit {
        return Err(gvariant_type_in_dbus());
    }

    Ok(())
}

/// Parse the signature of the value in a variant.
///
/// The specification requires a single complete type. [`Signature::from_bytes`] is more lenient. It
/// takes no type for [`Signature::Unit`], and several types for a structure.
fn variant_signature(bytes: &[u8]) -> Result<Signature> {
    reject_gvariant_types_in_str(bytes)?;
    let signature = Signature::from_bytes(bytes)?;
    let is_single_type = match &signature {
        Signature::Unit => false,
        // The string form of a structure has parentheses. Several types in `bytes` have none
        // around them.
        Signature::Structure(_) => signature.string_len() == bytes.len(),
        _ => true,
    };
    if !is_single_type {
        return Err(Error::SignatureParse(signature::Error::InvalidSignature));
    }

    Ok(signature)
}

/// Reject a type specific to GVariant in a signature carried as a `g` or `v` value's string form.
///
/// This is the hot path (every variant on the wire), so it avoids re-parsing the string into a
/// `Signature`.
fn reject_gvariant_types_in_str(bytes: &[u8]) -> Result<()> {
    if signature::contains_gvariant_type(bytes) {
        return Err(gvariant_type_in_dbus());
    }

    Ok(())
}

/// The error of finding a type specific to GVariant where a D-Bus type is expected.
pub(crate) fn gvariant_type_in_dbus() -> Error {
    Error::Failure(
        "GVariant's maybe (`m`) and unit (`()`) types are not valid in the D-Bus format; use the \
         `zgvariant` crate for GVariant serialization"
            .to_owned(),
    )
}
