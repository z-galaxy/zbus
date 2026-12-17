use serde::{Serialize, de::DeserializeOwned};

use crate::{
    Error, Result,
    wire::{
        LE, Signature, Type,
        serialized::{Context, Data},
        to_bytes,
    },
};

/// The state of an interface, which a hand-over of its connection carries to the connection that
/// takes over: a value in the D-Bus format, little-endian, with its signature.
///
/// The `#[interface]` macro saves it through the method of the interface that `#[zbus(save)]`
/// marks, and reads it for the one that `#[zbus(resume)]` marks.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct InterfaceState {
    /// The signature of the value, as a string, as a record of a hand-over holds it.
    pub(crate) signature: String,
    /// The value, in the D-Bus format, little-endian, from position 0.
    pub(crate) data: Data<'static, 'static>,
}

impl InterfaceState {
    /// `state`, in the D-Bus format.
    ///
    /// It fails as the serialization of `state` fails, and with an I/O error
    /// ([`Error::InputOutput`]) of kind [`InvalidInput`](std::io::ErrorKind::InvalidInput) for a
    /// state that carries file descriptors, which a hand-over doesn't save.
    pub fn save<T>(state: &T) -> Result<Self>
    where
        T: Serialize + Type,
    {
        let data = to_bytes(Context::new(LE, 0), state)?;
        #[cfg(unix)]
        if !data.fds().is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the state of an interface carries file descriptors, which a hand-over doesn't \
                 save",
            )
            .into());
        }

        Ok(Self {
            signature: T::SIGNATURE.to_string(),
            data,
        })
    }

    /// The value that the state holds, which is to be a `T`: of the signature of `T`, and nothing
    /// more.
    ///
    /// It fails with [`Error::SignatureMismatch`] for a state of another signature, as one that
    /// another version of the program saved can be, with [`Error::ExcessData`] for one whose bytes
    /// go on after the value, and as the deserialization of the value fails.
    pub fn read<T>(&self) -> Result<T>
    where
        T: DeserializeOwned + Type,
    {
        // Compared as signatures: a signature of a structure equals the string of its fields
        // alone too, so a state of one `u64` would pass for a structure of one.
        let signature = Signature::try_from(self.signature.as_str())?;
        if *T::SIGNATURE != signature {
            return Err(Error::SignatureMismatch(
                signature,
                format!("`{}`", T::SIGNATURE),
            ));
        }
        let (state, read) = self.data.deserialize::<T>()?;
        if read != self.data.len() {
            return Err(Error::ExcessData);
        }

        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::{
        Error,
        wire::{
            DeserializeDict, LE, SerializeDict, Type,
            serialized::{Context, Data},
        },
    };

    use super::InterfaceState;

    #[test]
    fn a_state_reads_back_as_it_was_saved() {
        let state = (42u64, String::from("hello"), vec![1u8, 2, 3]);

        let saved = InterfaceState::save(&state).unwrap();

        assert_eq!(saved.signature, "(tsay)");
        assert_eq!(saved.read::<(u64, String, Vec<u8>)>().unwrap(), state);
    }

    #[test]
    fn a_state_of_another_signature_is_refused() {
        let saved = InterfaceState::save(&42u64).unwrap();

        let read = saved.read::<u32>();

        assert!(
            matches!(read, Err(Error::SignatureMismatch(..))),
            "{read:?}"
        );
    }

    /// A structure of one field is of another signature than the field alone, though the two have
    /// the same bytes.
    #[test]
    fn a_state_isnt_read_as_a_structure_of_one_field() {
        let read = InterfaceState::save(&42u64).unwrap().read::<(u64,)>();

        assert!(
            matches!(read, Err(Error::SignatureMismatch(..))),
            "{read:?}"
        );

        let read = InterfaceState::save(&vec![42u64])
            .unwrap()
            .read::<Vec<(u64,)>>();

        assert!(
            matches!(read, Err(Error::SignatureMismatch(..))),
            "{read:?}"
        );
    }

    #[test]
    fn a_state_with_bytes_after_its_value_is_refused() {
        let saved = InterfaceState::save(&42u32).unwrap();
        let bytes = [saved.data.bytes(), &[0; 4]].concat();
        let saved = InterfaceState {
            data: Data::new(bytes, Context::new(LE, 0)),
            ..saved
        };

        let read = saved.read::<u32>();

        assert!(matches!(read, Err(Error::ExcessData)), "{read:?}");
    }

    /// A state that changes across versions of a program is a dict whose added fields are
    /// `Option`s: a later version reads the state of an earlier one, whose dict lacks them, and an
    /// earlier version reads that of a later one, whose dict has fields that it lacks.
    #[test]
    fn a_dict_state_reads_across_versions() {
        #[derive(SerializeDict, DeserializeDict, Type, Debug, PartialEq)]
        #[zbus(signature = "dict")]
        struct Before {
            greetings: u64,
        }
        #[derive(SerializeDict, DeserializeDict, Type, Debug, PartialEq)]
        #[zbus(signature = "dict")]
        struct After {
            greetings: u64,
            names: Option<HashMap<String, u64>>,
        }

        let saved = InterfaceState::save(&Before { greetings: 3 }).unwrap();

        assert_eq!(
            saved.read::<After>().unwrap(),
            After {
                greetings: 3,
                names: None,
            },
        );

        let saved = InterfaceState::save(&After {
            greetings: 4,
            names: Some(HashMap::from([("you".to_string(), 1)])),
        })
        .unwrap();

        assert_eq!(saved.read::<Before>().unwrap(), Before { greetings: 4 });
    }

    #[cfg(unix)]
    #[test]
    fn a_state_with_file_descriptors_is_not_saved() {
        use std::{io, os::fd::OwnedFd};

        use crate::wire::OwnedFd as WireFd;

        let fd: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();

        let saved = InterfaceState::save(&WireFd::from(fd));

        assert!(
            matches!(&saved, Err(Error::InputOutput(e)) if e.kind() == io::ErrorKind::InvalidInput),
            "{saved:?}",
        );
    }
}
