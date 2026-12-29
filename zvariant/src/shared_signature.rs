use std::{
    cmp::Ordering,
    fmt,
    hash::{Hash, Hasher},
    ops::Deref,
    ptr::NonNull,
    sync::Arc,
};

use crate::Signature;

/// The signature of a container. It can be a part of the signature of a container around it.
///
/// The signature of a container has those of the containers in it as its parts. If each container
/// held a copy of its own signature, the signatures of nested containers would take many times as
/// much memory as their values. So all containers of a value that we deserialize share the
/// signature of that value. Each points to its own part of it.
#[derive(Clone)]
pub(crate) struct SharedSignature {
    /// The signature that `part` is, or is a part of. `None` if `part` is static.
    whole: Option<Arc<Signature>>,
    /// The signature of the container.
    part: NonNull<Signature>,
}

impl SharedSignature {
    pub(crate) fn new(signature: Signature) -> Self {
        if let Some(signature) = basic(&signature) {
            return Self::from_static(signature);
        }
        let whole = Arc::new(signature);
        let part = NonNull::from(&*whole);

        Self {
            whole: Some(whole),
            part,
        }
    }

    pub(crate) fn from_static(signature: &'static Signature) -> Self {
        Self {
            whole: None,
            part: NonNull::from(signature),
        }
    }

    pub(crate) fn as_ref(&self) -> SignatureRef<'_> {
        SignatureRef {
            whole: self.whole.as_ref(),
            part: self,
        }
    }
}

// SAFETY: A `SharedSignature` only gives access to a `&Signature`. Any thread can have one because
// `Signature` is `Sync`. The last `SharedSignature` to go drops the `Signature`. Any thread can do
// that because `Signature` is `Send`.
unsafe impl Send for SharedSignature {}
// SAFETY: As for `Send`.
unsafe impl Sync for SharedSignature {}

impl Deref for SharedSignature {
    type Target = Signature;

    fn deref(&self) -> &Self::Target {
        // SAFETY: `part` points to a static signature, or to the signature in `whole` or a part of
        // it. The signature in `whole` stays where it is for as long as `self` holds the `Arc`.
        // Nothing changes it: nothing takes a `&mut` out of the `Arc`, and a `Signature` has no
        // interior mutability.
        unsafe { self.part.as_ref() }
    }
}

impl From<&Signature> for SharedSignature {
    fn from(signature: &Signature) -> Self {
        Self::new(signature.clone())
    }
}

impl From<SignatureRef<'_>> for SharedSignature {
    fn from(signature: SignatureRef<'_>) -> Self {
        Self {
            whole: signature.whole.cloned(),
            part: NonNull::from(signature.part),
        }
    }
}

// The traits treat a `SharedSignature` as the signature that it points to.
impl fmt::Debug for SharedSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

impl PartialEq for SharedSignature {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for SharedSignature {}

impl PartialOrd for SharedSignature {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SharedSignature {
    fn cmp(&self, other: &Self) -> Ordering {
        (**self).cmp(other)
    }
}

impl Hash for SharedSignature {
    fn hash<H>(&self, state: &mut H)
    where
        H: Hasher,
    {
        (**self).hash(state);
    }
}

/// The signature of a value, borrowed from a [`SharedSignature`] that it's a part of.
///
/// We make one for each value that we deserialize. That takes no allocation. Only a container makes
/// a [`SharedSignature`] of its own.
#[derive(Clone, Copy)]
pub(crate) struct SignatureRef<'s> {
    /// As in [`SharedSignature`].
    whole: Option<&'s Arc<Signature>>,
    /// The signature of the value.
    part: &'s Signature,
}

impl SignatureRef<'_> {
    /// The signature of the elements, if this is the signature of an array.
    pub(crate) fn element(self) -> Option<Self> {
        match self.part {
            Signature::Array(element) => Some(Self {
                part: element,
                ..self
            }),
            _ => None,
        }
    }

    /// The signatures of the keys and the values, if this is the signature of a dictionary.
    pub(crate) fn entry(self) -> Option<(Self, Self)> {
        match self.part {
            Signature::Dict { key, value } => Some((
                Self { part: key, ..self },
                Self {
                    part: value,
                    ..self
                },
            )),
            _ => None,
        }
    }

    /// The signature of the field at `index`, if this is the signature of a structure with one.
    pub(crate) fn field(self, index: usize) -> Option<Self> {
        match self.part {
            Signature::Structure(fields) => fields.get(index).map(|field| Self {
                part: field,
                ..self
            }),
            _ => None,
        }
    }

    /// The signature of the value that there may be, if this is the signature of a maybe.
    #[cfg(feature = "gvariant")]
    pub(crate) fn maybe(self) -> Option<Self> {
        match self.part {
            Signature::Maybe(value) => Some(Self {
                part: value,
                ..self
            }),
            _ => None,
        }
    }
}

impl Deref for SignatureRef<'_> {
    type Target = Signature;

    fn deref(&self) -> &Self::Target {
        self.part
    }
}

/// `signature` as a static one, if it isn't that of a container. Sharing a static signature takes
/// no allocation.
fn basic(signature: &Signature) -> Option<&'static Signature> {
    let basic = match signature {
        Signature::Unit => &Signature::Unit,
        Signature::U8 => &Signature::U8,
        Signature::Bool => &Signature::Bool,
        Signature::I16 => &Signature::I16,
        Signature::U16 => &Signature::U16,
        Signature::I32 => &Signature::I32,
        Signature::U32 => &Signature::U32,
        Signature::I64 => &Signature::I64,
        Signature::U64 => &Signature::U64,
        Signature::F64 => &Signature::F64,
        Signature::Str => &Signature::Str,
        Signature::Signature => &Signature::Signature,
        Signature::ObjectPath => &Signature::ObjectPath,
        Signature::Variant => &Signature::Variant,
        #[cfg(unix)]
        Signature::Fd => &Signature::Fd,
        _ => return None,
    };

    Some(basic)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn a_part_outlives_the_signature_it_was_taken_from() {
        let parts = {
            let whole = SharedSignature::new("a{s(ua(yy))}".parse().unwrap());
            let (key, value) = whole.as_ref().entry().unwrap();
            let array = value.field(1).unwrap();

            [
                (key, "s"),
                (value, "(ua(yy))"),
                (array, "a(yy)"),
                (array.element().unwrap(), "(yy)"),
            ]
            .map(|(part, expected)| (SharedSignature::from(part), expected))
        };

        for (part, expected) in &parts {
            assert_eq!(**part, *expected);
        }

        // They can go to another thread. WASI has none.
        #[cfg(not(target_os = "wasi"))]
        for (part, expected) in parts {
            std::thread::spawn(move || assert_eq!(*part, expected))
                .join()
                .unwrap();
        }
    }

    #[test]
    fn only_containers_have_parts() {
        for (signature, has_element, has_entry, has_field) in [
            ("y", false, false, false),
            ("v", false, false, false),
            ("ay", true, false, false),
            ("a{sv}", false, true, false),
            ("(sv)", false, false, true),
        ] {
            let signature = SharedSignature::new(signature.parse().unwrap());
            let signature = signature.as_ref();
            assert_eq!(signature.element().is_some(), has_element);
            assert_eq!(signature.entry().is_some(), has_entry);
            assert_eq!(signature.field(0).is_some(), has_field);
        }
    }

    #[test]
    fn a_shared_signature_compares_hashes_and_formats_as_the_signature() {
        let whole = SharedSignature::new("a(yy)".parse().unwrap());
        let part = SharedSignature::from(whole.as_ref().element().unwrap());
        let signature = Signature::try_from("(yy)").unwrap();
        let own = SharedSignature::from(&signature);

        assert_eq!(part, own);
        assert_ne!(part, whole);
        assert_eq!(part.cmp(&own), Ordering::Equal);
        assert_eq!(format!("{part:?}"), format!("{signature:?}"));
        assert_eq!(HashSet::from([part, own]).len(), 1);
    }
}
