//! D-Bus type signatures.
//!
//! A [`Signature`] is the parsed form of a signature string, such as `a{sv}`. Its container types
//! are made up of [`Child`] and [`Fields`], [`Error`] is what parsing a signature can fail with
//! and [`validate`] checks a signature string.

use std::borrow::Cow;

use crate::wire::{Basic, Type};

pub use zbus_utils::signature::*;

impl Type for Signature {
    const SIGNATURE: &'static Signature = &Signature::Signature;
}

impl Basic for Signature {
    const SIGNATURE_CHAR: char = 'g';
    const SIGNATURE_STR: &'static str = "g";
}

impl From<Signature> for crate::Variant<'static> {
    fn from(value: Signature) -> Self {
        crate::Variant::Signature(value)
    }
}

/// The signature in `bytes` as a static one, if it's a single type code, such as `s` or `v`.
///
/// Most variants have such a signature. Looking it up takes much less time than parsing it with
/// [`Signature::from_bytes`].
pub(crate) const fn static_signature(bytes: &[u8]) -> Option<&'static Signature> {
    let [code] = bytes else {
        return None;
    };
    let signature = match code {
        b'y' => &Signature::U8,
        b'b' => &Signature::Bool,
        b'n' => &Signature::I16,
        b'q' => &Signature::U16,
        b'i' => &Signature::I32,
        b'u' => &Signature::U32,
        b'x' => &Signature::I64,
        b't' => &Signature::U64,
        b'd' => &Signature::F64,
        b's' => &Signature::Str,
        b'g' => &Signature::Signature,
        b'o' => &Signature::ObjectPath,
        b'v' => &Signature::Variant,
        #[cfg(unix)]
        b'h' => &Signature::Fd,
        _ => return None,
    };

    Some(signature)
}

/// Whether a type specific to GVariant appears within the signature string `bytes`.
///
/// The result is the same whether or not the parser accepts these types.
pub(crate) fn contains_gvariant_type(bytes: &[u8]) -> bool {
    // `m` is the maybe type constructor and appears nowhere else in the signature grammar. The unit
    // type is the only structure without fields.
    bytes.contains(&b'm') || bytes.windows(2).any(|codes| codes == b"()")
}

/// The signature in `bytes`, with only the types that [`Signature`] has on the platform.
///
/// Off Unix, it has no type for a file descriptor. This then puts the type `u32` in the place of
/// that type. A message holds a file descriptor as a `u32`: its index among those that came along
/// with the message.
pub(crate) fn platform_signature(bytes: &[u8]) -> Cow<'_, [u8]> {
    if cfg!(unix) || !bytes.contains(&b'h') {
        return Cow::Borrowed(bytes);
    }

    bytes
        .iter()
        .map(|code| if *code == b'h' { b'u' } else { *code })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_signatures_are_those_that_the_parser_gives() {
        for code in 0..=u8::MAX {
            let parsed = Signature::from_bytes(&[code]).ok();
            assert_eq!(static_signature(&[code]), parsed.as_ref(), "{code:#x}");
        }

        for signature in ["", "as", "ss", "(s)"] {
            assert_eq!(static_signature(signature.as_bytes()), None, "{signature}");
        }
    }
}
