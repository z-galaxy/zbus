use std::marker::PhantomData;

use crate::{
    Message, Result, Signature, Type,
    wire::{
        DynamicDeserialize,
        container_depths::ContainerDepths,
        serialized::{self, Data},
    },
};

/// The body of a message.
///
/// This contains the bytes and the signature of the body.
#[derive(Clone, Debug)]
pub struct Body {
    data: Data<'static, 'static>,
    msg: Message,
}

impl Body {
    pub(super) fn new(data: Data<'static, 'static>, msg: Message) -> Self {
        Self { data, msg }
    }

    /// Deserialize the body using the contained signature.
    ///
    /// A body of a single structure, of signature `(su)`, holds the bytes of a body of its fields,
    /// `su`, so it also deserializes into what they do, such as a tuple of the fields.
    pub fn deserialize<'s, B>(&'s self) -> Result<B>
    where
        B: DynamicDeserialize<'s>,
    {
        let signature = self.signature();
        let (seed, container_depths) = match B::deserializer_for_signature(signature) {
            Ok(seed) => (seed, ContainerDepths::arguments()),
            Err(e) => {
                let Signature::Structure(fields) = signature else {
                    return Err(e);
                };
                let mut fields = fields.iter();
                let (Some(structure @ Signature::Structure(_)), None) =
                    (fields.next(), fields.next())
                else {
                    return Err(e);
                };
                // Without the arguments around it, the structure is a container on the wire.
                let seed = B::deserializer_for_signature(structure).map_err(|_| e)?;

                (seed, ContainerDepths::default())
            }
        };

        self.data
            .deserialize_with_seed_in(seed, container_depths)
            .map(|b| b.0)
    }

    /// Deserialize the body, ignoring its signature.
    ///
    /// Unlike [`Body::deserialize`], the signature of the body is not used to guide the
    /// deserialization: `B`'s own signature is assumed instead. This is useful when the body's
    /// signature is already known to match `B`, or when `B` deserializes from a signature that
    /// differs from the body's but is compatible with its encoding.
    ///
    /// Deserialization still fails with an error if the encoded bytes do not match what `B`
    /// expects, so this is not an unsafe or unchecked operation.
    ///
    /// The signature of the body still matters for the limits of the D-Bus specification on nested
    /// containers. A structure among the arguments is a container, but the list of the arguments
    /// isn't. The signature of the body tells which of the two `B` is.
    pub fn deserialize_ignore_signature<'d, 'm: 'd, B>(&'m self) -> Result<B>
    where
        B: serde::de::Deserialize<'d> + Type,
    {
        let container_depths = match self.arg_signature(0) {
            // `B` is this structure, and not the list of the arguments. So it's a container on the
            // wire.
            Some(Signature::Structure(_)) if !nests_like(B::SIGNATURE, self.signature()) => {
                ContainerDepths::default()
            }
            _ => ContainerDepths::arguments(),
        };

        self.data
            .deserialize_with_seed_in(PhantomData::<B>, container_depths)
            .map(|b| b.0)
    }

    /// Check that the body holds values of the types of its signature, as the D-Bus format lays
    /// them out.
    ///
    /// The header of a message is checked as zbus receives the message, but its body only as far as
    /// deserializing it reads it. A bus passes the bodies of messages on without deserializing
    /// them, and checks them with this instead, so as to pass on well-formed messages only.
    ///
    /// The values of header fields that zbus doesn't know are checked as well, in the same way as
    /// those in the body: zbus ignores such fields as it receives a message, but a bus passes them
    /// on with it.
    ///
    /// The body is checked from its first byte to its last: that each boolean is 0 or 1, each
    /// string is UTF-8, each object path and each signature is a valid one, and each of those ends
    /// with a 0 byte, the only one in it, each variant holds a value of a single complete type,
    /// each file descriptor is one of those that the header of the message says it brought, each
    /// array is 64 MiB long at most and its elements fill it, each padding byte is 0, that the
    /// signature of each variant nests no more than 32 arrays and 32 structures, as that of the
    /// body does, and that no value is in more than 64 containers, variants and dict entries
    /// included. For that, a variant counts as holding any value of its type, and an array as
    /// holding one even if it's empty, unless its elements are neither numbers nor file
    /// descriptors and it's not in a variant, as GLib has it.
    pub fn validate(&self) -> Result<()> {
        self.msg.validate_body()
    }

    /// The signature of the body.
    ///
    /// Only Unix has file descriptors. On other platforms, the signature has a `u32` (`u`) in the
    /// place of a file descriptor (`h`). The body holds each file descriptor as such a number.
    pub fn signature(&self) -> &Signature {
        self.msg.quick_fields().signature()
    }

    /// The length of the body in bytes.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Whether the body is empty.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Get a reference to the underlying byte encoding of the message.
    pub fn data(&self) -> &serialized::Data<'static, 'static> {
        &self.data
    }

    /// Reference to the message this body belongs to.
    pub fn message(&self) -> &Message {
        &self.msg
    }

    /// The signature of the argument at `index`, if there is one.
    pub(crate) fn arg_signature(&self, index: u8) -> Option<&Signature> {
        match self.signature() {
            Signature::Unit => None,
            Signature::Structure(signatures) => signatures.get(index.into()),
            // The only argument.
            signature => (index == 0).then_some(signature),
        }
    }
}

/// Whether `signature` has its structures where `other` has them.
///
/// The types of the other fields can differ, and a structure of `signature` can have fewer fields.
fn nests_like(signature: &Signature, other: &Signature) -> bool {
    match (signature, other) {
        (Signature::Structure(fields), Signature::Structure(others)) => {
            fields.len() <= others.len()
                && fields
                    .iter()
                    .zip(others.iter())
                    .all(|(field, other)| nests_like(field, other))
        }
        (Signature::Structure(_), _) | (_, Signature::Structure(_)) => false,
        _ => true,
    }
}
