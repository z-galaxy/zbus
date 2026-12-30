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

/// Reject a signature that carries a GVariant maybe type before it reaches the D-Bus codec.
///
/// The maybe type has no D-Bus wire representation, so a signature containing one (whether given
/// statically or read from a variant on the wire) is invalid input rather than an internal
/// invariant. It becomes reachable when `zbus_utils/gvariant` is enabled — including
/// transitively via a co-located `zgvariant` 2.0 — so this must return an error, not panic.
pub(crate) fn reject_maybe(signature: &Signature) -> Result<()> {
    if signature.contains_gvariant_type() {
        return Err(maybe_not_in_dbus());
    }

    Ok(())
}

/// Reject a maybe type in a signature carried as a `g` or `v` value's string form.
///
/// This is the hot path (every variant on the wire), so it avoids re-parsing the string into a
/// `Signature`: `m` is the maybe type constructor and appears nowhere else in the signature
/// grammar, so its presence is an exact test for a maybe type.
pub(crate) fn reject_maybe_in_signature_str(bytes: &[u8]) -> Result<()> {
    if bytes.contains(&b'm') {
        return Err(maybe_not_in_dbus());
    }

    Ok(())
}

/// Parse the signature of the value in a variant.
///
/// The specification requires a single complete type. [`Signature::from_bytes`] is more lenient. It
/// takes no type for the unit type, and several types for a structure.
fn variant_signature(bytes: &[u8]) -> Result<Signature> {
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

/// The error of finding a maybe type where a D-Bus type is expected.
pub(crate) fn maybe_not_in_dbus() -> Error {
    Error::Failure(
        "GVariant `Maybe` types are not valid in the D-Bus format; use the `zgvariant` crate \
         for GVariant serialization"
            .to_owned(),
    )
}
