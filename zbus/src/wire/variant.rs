use core::{
    cmp::Ordering,
    fmt::{Display, Write},
    hash::{Hash, Hasher},
    marker::PhantomData,
    mem::discriminant,
    str,
};

use serde::{
    de::{
        Deserialize, DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess,
        Unexpected, Visitor,
    },
    ser::{
        Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeTupleStruct, Serializer,
    },
};

use crate::wire::{
    Array, Dict, DynamicType, ObjectPath, OwnedVariant, Signature, Str, Structure,
    StructureBuilder, Type, array_display_fmt, dict_display_fmt,
    shared_signature::{SharedSignature, SignatureRef},
    signature::platform_signature,
    structure_display_fmt,
};

#[cfg(unix)]
use crate::Fd;

/// A generic container, in the form of an enum that holds exactly one value of any of the other
/// types.
///
/// Note that this type corresponds to the `VARIANT` data type defined by the [D-Bus specification]
/// and as such, its encoding is not the same as that of the enclosed value.
///
/// # Examples
///
/// ```
/// use zbus::{Variant, wire::{LE, serialized::Context, to_bytes}};
///
/// // Create a Variant from an i16
/// let v = Variant::new(i16::MAX);
///
/// // Encode it
/// let ctxt = Context::new(LE, 0);
/// let encoding = to_bytes(ctxt, &v).unwrap();
///
/// // Decode it back
/// let v: Variant = encoding.deserialize().unwrap().0;
///
/// // Check everything is as expected
/// assert_eq!(i16::try_from(&v).unwrap(), i16::MAX);
/// ```
///
/// Now let's try a more complicated example:
///
/// ```
/// use zbus::wire::{to_bytes, serialized::Context, LE};
/// use zbus::{Str, Structure, Variant};
///
/// // Create a Variant from a tuple this time
/// let v = Variant::new((i16::MAX, "hello", true));
///
/// // Same drill as previous example
/// let ctxt = Context::new(LE, 0);
/// let encoding = to_bytes(ctxt, &v).unwrap();
/// let v: Variant = encoding.deserialize().unwrap().0;
///
/// // Check everything is as expected
/// let s = Structure::try_from(v).unwrap();
/// assert_eq!(
///     <(i16, Str, bool)>::try_from(s).unwrap(),
///     (i16::MAX, Str::from("hello"), true),
/// );
/// ```
///
/// # Memory
///
/// A `Variant` takes 48 bytes on 64-bit targets, and 24 on 32-bit ones, whatever the type of its
/// value, and holds each value of an array, a dictionary or a structure as a `Variant` of its own,
/// but for the bytes of an array of bytes (`ay`), which it holds as they are (see
/// [`Array::inner`]). Most D-Bus messages are small, so this rarely matters, but a large array of
/// small values takes many times as much memory as a `Variant` as it does in a message: an array of
/// `u16`s (`aq`) at least 24 times as much on 64-bit targets, and 12 times on 32-bit ones. Where
/// you know the type of a value, deserialize it as that type instead, such as an `aq` as a
/// `Vec<u16>`.
///
/// The same goes for the values that a service receives: the `Set` method of the
/// `org.freedesktop.DBus.Properties` interface, which every object that a zbus service serves has,
/// takes the value of a property as a `Variant`, as does a method that takes a `Variant`, an
/// [`OwnedVariant`] or a value that holds one, such as a dictionary of `OwnedVariant`s for an
/// `a{sv}`. See [#2175] for holding such values in less memory.
///
/// [D-Bus specification]: https://dbus.freedesktop.org/doc/dbus-specification.html#container-types
/// [`OwnedVariant`]: struct@OwnedVariant
/// [#2175]: https://github.com/z-galaxy/zbus/issues/2175
#[derive(Debug, PartialEq, PartialOrd)]
pub enum Variant<'a> {
    // Simple types
    /// A `BYTE` (`y`).
    U8(u8),
    /// A `BOOLEAN` (`b`).
    Bool(bool),
    /// An `INT16` (`n`).
    I16(i16),
    /// A `UINT16` (`q`).
    U16(u16),
    /// An `INT32` (`i`).
    I32(i32),
    /// A `UINT32` (`u`). On platforms other than Unix, also a `UNIX_FD` (`h`), which a message
    /// holds as such a number.
    U32(u32),
    /// An `INT64` (`x`).
    I64(i64),
    /// A `UINT64` (`t`).
    U64(u64),
    /// A `DOUBLE` (`d`).
    F64(f64),
    /// A `STRING` (`s`).
    Str(Str<'a>),
    /// A `SIGNATURE` (`g`).
    Signature(Signature),
    /// An `OBJECT_PATH` (`o`).
    ObjectPath(ObjectPath<'a>),
    /// A `VARIANT` (`v`), holding another variant.
    Variant(Box<Variant<'a>>),

    // Container types
    /// An `ARRAY` (`a`) of values of one type.
    Array(Array<'a>),
    /// An `ARRAY` of `DICT_ENTRY` (`a{..}`), that is, a dictionary.
    Dict(Dict<'a, 'a>),
    /// A `STRUCT` (`(..)`).
    Structure(Structure<'a>),

    /// A `UNIX_FD` (`h`).
    #[cfg(unix)]
    Fd(Fd<'a>),
}

impl Hash for Variant<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        discriminant(self).hash(state);
        match self {
            Self::U8(inner) => inner.hash(state),
            Self::Bool(inner) => inner.hash(state),
            Self::I16(inner) => inner.hash(state),
            Self::U16(inner) => inner.hash(state),
            Self::I32(inner) => inner.hash(state),
            Self::U32(inner) => inner.hash(state),
            Self::I64(inner) => inner.hash(state),
            Self::U64(inner) => inner.hash(state),
            // To hold the +0.0 == -0.0 => hash(+0.0) == hash(-0.0) property.
            // See https://doc.rust-lang.org/beta/std/hash/trait.Hash.html#hash-and-eq
            Self::F64(inner) if *inner == 0. => 0f64.to_le_bytes().hash(state),
            Self::F64(inner) => inner.to_le_bytes().hash(state),
            Self::Str(inner) => inner.hash(state),
            Self::Signature(inner) => inner.hash(state),
            Self::ObjectPath(inner) => inner.hash(state),
            Self::Variant(inner) => inner.hash(state),
            Self::Array(inner) => inner.hash(state),
            Self::Dict(inner) => inner.hash(state),
            Self::Structure(inner) => inner.hash(state),
            #[cfg(unix)]
            Self::Fd(inner) => inner.hash(state),
        }
    }
}

impl Eq for Variant<'_> {}

impl Ord for Variant<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.partial_cmp(other)
            .unwrap_or_else(|| match (self, other) {
                (Self::F64(lhs), Self::F64(rhs)) => lhs.total_cmp(rhs),
                // `partial_cmp` returns `Some(_)` if either the discriminants are different
                // or if both the left hand side and right hand side is `Self::F64(_)`. We can only
                // reach this arm, if only one of the sides is `Self::F64(_)`. So we can just
                // pretend the ordering is equal.
                _ => Ordering::Equal,
            })
    }
}

macro_rules! serialize_value {
    ($self:ident $serializer:ident.$method:ident $($first_arg:expr)*) => {
        match $self {
            Variant::U8(value) => $serializer.$method($($first_arg,)* value),
            Variant::Bool(value) => $serializer.$method($($first_arg,)* value),
            Variant::I16(value) => $serializer.$method($($first_arg,)* value),
            Variant::U16(value) => $serializer.$method($($first_arg,)* value),
            Variant::I32(value) => $serializer.$method($($first_arg,)* value),
            Variant::U32(value) => $serializer.$method($($first_arg,)* value),
            Variant::I64(value) => $serializer.$method($($first_arg,)* value),
            Variant::U64(value) => $serializer.$method($($first_arg,)* value),
            Variant::F64(value) => $serializer.$method($($first_arg,)* value),
            Variant::Str(value) => $serializer.$method($($first_arg,)* value),
            Variant::Signature(value) => $serializer.$method($($first_arg,)* value),
            Variant::ObjectPath(value) => $serializer.$method($($first_arg,)* value),
            Variant::Variant(value) => $serializer.$method($($first_arg,)* value),

            // Container types
            Variant::Array(value) => $serializer.$method($($first_arg,)* value),
            Variant::Dict(value) => $serializer.$method($($first_arg,)* value),
            Variant::Structure(value) => $serializer.$method($($first_arg,)* value),

            #[cfg(unix)]
            Variant::Fd(value) => $serializer.$method($($first_arg,)* value),
        }
    }
}

impl<'a> Variant<'a> {
    /// Make a [`Variant`] for a given value.
    ///
    /// In general, you can use [`Into`] trait on basic types, except
    /// when you explicitly need to wrap [`Variant`] itself, in which
    /// case this constructor comes handy.
    ///
    /// # Examples
    ///
    /// ```
    /// use zbus::Variant;
    ///
    /// let s = Variant::new("hello");
    /// let u: Variant = 51.into();
    /// assert_ne!(s, u);
    /// ```
    ///
    /// [`Variant`]: enum.Variant.html
    /// [`Into`]: https://doc.rust-lang.org/std/convert/trait.Into.html
    pub fn new<T>(value: T) -> Self
    where
        T: Into<Self> + DynamicType,
    {
        // With specialization, we wouldn't have this
        if value.signature() == Signature::Variant {
            Self::Variant(Box::new(value.into()))
        } else {
            value.into()
        }
    }

    /// Make a [`Variant::Variant`], the variant holding a variant, under its pre-6.0 name.
    ///
    /// Before zbus 6.0, this type was named `Value` and so was this variant. This function keeps
    /// expressions like `Value::Value(inner)` compiling through the deprecated
    /// `zbus::zvariant::Value` alias. A pattern can not name a function, so matching on the
    /// variant needs its new name, [`Variant::Variant`].
    ///
    /// # Examples
    ///
    /// ```
    /// # #![allow(deprecated)]
    /// use zbus::Variant;
    ///
    /// let nested = Variant::Value(Box::new(Variant::U32(42)));
    /// assert_eq!(nested, Variant::Variant(Box::new(Variant::U32(42))));
    /// ```
    #[deprecated(since = "6.0.0", note = "use `Variant::Variant` instead")]
    #[allow(non_snake_case)]
    pub fn Value(inner: Box<Variant<'a>>) -> Self {
        Self::Variant(inner)
    }

    /// Try to create an owned version of `self`.
    ///
    /// # Errors
    ///
    /// This method can currently only fail on Unix platforms for [`Variant::Fd`] variant. This
    /// happens when the current process exceeds the maximum number of open file descriptors.
    pub fn try_to_owned(&self) -> crate::Result<OwnedVariant> {
        Ok(OwnedVariant(match self {
            Variant::U8(v) => Variant::U8(*v),
            Variant::Bool(v) => Variant::Bool(*v),
            Variant::I16(v) => Variant::I16(*v),
            Variant::U16(v) => Variant::U16(*v),
            Variant::I32(v) => Variant::I32(*v),
            Variant::U32(v) => Variant::U32(*v),
            Variant::I64(v) => Variant::I64(*v),
            Variant::U64(v) => Variant::U64(*v),
            Variant::F64(v) => Variant::F64(*v),
            Variant::Str(v) => Variant::Str(v.to_owned()),
            Variant::Signature(v) => Variant::Signature(v.to_owned()),
            Variant::ObjectPath(v) => Variant::ObjectPath(v.to_owned()),
            Variant::Variant(v) => {
                let o = OwnedVariant::try_from(&**v)?;
                Variant::Variant(Box::new(o.into_inner()))
            }

            Variant::Array(v) => Variant::Array(v.try_to_owned()?),
            Variant::Dict(v) => Variant::Dict(v.try_to_owned()?),
            Variant::Structure(v) => Variant::Structure(v.try_to_owned()?),
            #[cfg(unix)]
            Variant::Fd(v) => Variant::Fd(v.try_to_owned()?),
        }))
    }

    /// Creates an owned value from `self`.
    ///
    /// This method can currently only fail on Unix platforms for [`Variant::Fd`] variant containing
    /// an [`Fd::Owned`] variant. This happens when the current process exceeds the maximum number
    /// of open file descriptors.
    ///
    /// Results in an extra allocation if the value contains borrowed data.
    pub fn try_into_owned(self) -> crate::Result<OwnedVariant> {
        Ok(OwnedVariant(match self {
            Variant::U8(v) => Variant::U8(v),
            Variant::Bool(v) => Variant::Bool(v),
            Variant::I16(v) => Variant::I16(v),
            Variant::U16(v) => Variant::U16(v),
            Variant::I32(v) => Variant::I32(v),
            Variant::U32(v) => Variant::U32(v),
            Variant::I64(v) => Variant::I64(v),
            Variant::U64(v) => Variant::U64(v),
            Variant::F64(v) => Variant::F64(v),
            Variant::Str(v) => Variant::Str(v.into_owned()),
            Variant::Signature(v) => Variant::Signature(v),
            Variant::ObjectPath(v) => Variant::ObjectPath(v.into_owned()),
            Variant::Variant(v) => Variant::Variant(Box::new(v.try_into_owned()?.into())),
            Variant::Array(v) => Variant::Array(v.try_into_owned()?),
            Variant::Dict(v) => Variant::Dict(v.try_into_owned()?),
            Variant::Structure(v) => Variant::Structure(v.try_into_owned()?),
            #[cfg(unix)]
            Variant::Fd(v) => Variant::Fd(v.try_to_owned()?),
        }))
    }

    /// Get the signature of the enclosed value.
    pub fn value_signature(&self) -> &Signature {
        match self {
            Variant::U8(_) => u8::SIGNATURE,
            Variant::Bool(_) => bool::SIGNATURE,
            Variant::I16(_) => i16::SIGNATURE,
            Variant::U16(_) => u16::SIGNATURE,
            Variant::I32(_) => i32::SIGNATURE,
            Variant::U32(_) => u32::SIGNATURE,
            Variant::I64(_) => i64::SIGNATURE,
            Variant::U64(_) => u64::SIGNATURE,
            Variant::F64(_) => f64::SIGNATURE,
            Variant::Str(_) => <&str>::SIGNATURE,
            Variant::Signature(_) => Signature::SIGNATURE,
            Variant::ObjectPath(_) => ObjectPath::SIGNATURE,
            Variant::Variant(_) => &Signature::Variant,

            // Container types
            Variant::Array(value) => value.signature(),
            Variant::Dict(value) => value.signature(),
            Variant::Structure(value) => value.signature(),

            #[cfg(unix)]
            Variant::Fd(_) => Fd::SIGNATURE,
        }
    }

    /// Try to clone the value.
    ///
    /// # Errors
    ///
    /// This method can currently only fail on Unix platforms for [`Variant::Fd`] variant containing
    /// an [`Fd::Owned`] variant. This happens when the current process exceeds the maximum number
    /// of open file descriptors.
    pub fn try_clone(&self) -> crate::Result<Self> {
        Ok(match self {
            Variant::U8(v) => Variant::U8(*v),
            Variant::Bool(v) => Variant::Bool(*v),
            Variant::I16(v) => Variant::I16(*v),
            Variant::U16(v) => Variant::U16(*v),
            Variant::I32(v) => Variant::I32(*v),
            Variant::U32(v) => Variant::U32(*v),
            Variant::I64(v) => Variant::I64(*v),
            Variant::U64(v) => Variant::U64(*v),
            Variant::F64(v) => Variant::F64(*v),
            Variant::Str(v) => Variant::Str(v.clone()),
            Variant::Signature(v) => Variant::Signature(v.clone()),
            Variant::ObjectPath(v) => Variant::ObjectPath(v.clone()),
            Variant::Variant(v) => Variant::Variant(Box::new(v.try_clone()?)),
            Variant::Array(v) => Variant::Array(v.try_clone()?),
            Variant::Dict(v) => Variant::Dict(v.try_clone()?),
            Variant::Structure(v) => Variant::Structure(v.try_clone()?),
            #[cfg(unix)]
            Variant::Fd(v) => Variant::Fd(v.try_clone()?),
        })
    }

    pub(crate) fn serialize_value_as_struct_field<S>(
        &self,
        name: &'static str,
        serializer: &mut S,
    ) -> Result<(), S::Error>
    where
        S: SerializeStruct,
    {
        serialize_value!(self serializer.serialize_field name)
    }

    pub(crate) fn serialize_value_as_tuple_struct_field<S>(
        &self,
        serializer: &mut S,
    ) -> Result<(), S::Error>
    where
        S: SerializeTupleStruct,
    {
        serialize_value!(self serializer.serialize_field)
    }

    // Really crappy that we need to do this separately for struct and seq cases. :(
    pub(crate) fn serialize_value_as_seq_element<S>(
        &self,
        serializer: &mut S,
    ) -> Result<(), S::Error>
    where
        S: SerializeSeq,
    {
        serialize_value!(self serializer.serialize_element)
    }

    pub(crate) fn serialize_value_as_dict_key<S>(&self, serializer: &mut S) -> Result<(), S::Error>
    where
        S: SerializeMap,
    {
        serialize_value!(self serializer.serialize_key)
    }

    pub(crate) fn serialize_value_as_dict_value<S>(
        &self,
        serializer: &mut S,
    ) -> Result<(), S::Error>
    where
        S: SerializeMap,
    {
        serialize_value!(self serializer.serialize_value)
    }

    /// Try to get the underlying type `T`.
    ///
    /// Note that [`TryFrom<Variant>`] is implemented for various types, and it's usually best to
    /// use that instead. However, in generic code where you also want to unwrap
    /// [`Variant::Variant`], you should use this function (because [`TryFrom<Variant>`] can not
    /// be implemented for `Variant` itself as [`From<Variant>`] is implicitly implemented for
    /// `Variant`).
    ///
    /// # Examples
    ///
    /// ```
    /// use zbus::{Error, Result, Variant};
    ///
    /// fn value_vec_to_type_vec<'a, T>(values: Vec<Variant<'a>>) -> Result<Vec<T>>
    /// where
    ///     T: TryFrom<Variant<'a>>,
    ///     <T as TryFrom<Variant<'a>>>::Error: Into<Error>,
    /// {
    ///     let mut res = vec![];
    ///     for value in values.into_iter() {
    ///         res.push(value.downcast()?);
    ///     }
    ///
    ///     Ok(res)
    /// }
    ///
    /// // Let's try u32 values first
    /// let v = vec![Variant::U32(42), Variant::U32(43)];
    /// let v = value_vec_to_type_vec::<u32>(v).unwrap();
    /// assert_eq!(v[0], 42);
    /// assert_eq!(v[1], 43);
    ///
    /// // Now try Variant values
    /// let v = vec![Variant::new(Variant::U32(42)), Variant::new(Variant::U32(43))];
    /// let v = value_vec_to_type_vec::<Variant>(v).unwrap();
    /// assert_eq!(v[0], Variant::U32(42));
    /// assert_eq!(v[1], Variant::U32(43));
    /// ```
    ///
    /// [`Variant::Variant`]: enum.Variant.html#variant.Variant
    /// [`TryFrom<Variant>`]: https://doc.rust-lang.org/std/convert/trait.TryFrom.html
    /// [`From<Variant>`]: https://doc.rust-lang.org/std/convert/trait.From.html
    pub fn downcast<T>(self) -> Result<T, crate::Error>
    where
        T: TryFrom<Variant<'a>>,
        <T as TryFrom<Variant<'a>>>::Error: Into<crate::Error>,
    {
        if let Variant::Variant(v) = self {
            T::try_from(*v)
        } else {
            T::try_from(self)
        }
        .map_err(Into::into)
    }

    /// Try to get the underlying type `T`.
    ///
    /// Same as [`downcast`] except it doesn't consume `self` and hence requires
    /// `T: TryFrom<&Variant<_>>`.
    ///
    /// # Examples
    ///
    /// ```
    /// use zbus::{Error, Result, Variant};
    ///
    /// fn value_vec_to_type_vec<'a, T>(values: &'a Vec<Variant<'a>>) -> Result<Vec<&'a T>>
    /// where
    ///     &'a T: TryFrom<&'a Variant<'a>>,
    ///     <&'a T as TryFrom<&'a Variant<'a>>>::Error: Into<Error>,
    /// {
    ///     let mut res = vec![];
    ///     for value in values.into_iter() {
    ///         res.push(value.downcast_ref()?);
    ///     }
    ///
    ///     Ok(res)
    /// }
    ///
    /// // Let's try u32 values first
    /// let v = vec![Variant::U32(42), Variant::U32(43)];
    /// let v = value_vec_to_type_vec::<u32>(&v).unwrap();
    /// assert_eq!(*v[0], 42);
    /// assert_eq!(*v[1], 43);
    ///
    /// // Now try Variant values
    /// let v = vec![Variant::new(Variant::U32(42)), Variant::new(Variant::U32(43))];
    /// let v = value_vec_to_type_vec::<Variant>(&v).unwrap();
    /// assert_eq!(*v[0], Variant::U32(42));
    /// assert_eq!(*v[1], Variant::U32(43));
    /// ```
    ///
    /// [`downcast`]: enum.Variant.html#method.downcast
    pub fn downcast_ref<T>(&'a self) -> Result<T, crate::Error>
    where
        T: TryFrom<&'a Variant<'a>>,
        <T as TryFrom<&'a Variant<'a>>>::Error: Into<crate::Error>,
    {
        if let Variant::Variant(v) = self {
            <T>::try_from(v)
        } else {
            <T>::try_from(self)
        }
        .map_err(Into::into)
    }
}

impl Display for Variant<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        value_display_fmt(self, f, true)
    }
}

/// Implemented based on https://gitlab.gnome.org/GNOME/glib/-/blob/e1d47f0b0d0893ac9171e24cc7bf635495376546/glib/gvariant.c#L2213
pub(crate) fn value_display_fmt(
    value: &Variant<'_>,
    f: &mut std::fmt::Formatter<'_>,
    type_annotate: bool,
) -> std::fmt::Result {
    match value {
        Variant::U8(num) => {
            if type_annotate {
                f.write_str("byte ")?;
            }
            write!(f, "0x{num:02x}")
        }
        Variant::Bool(boolean) => {
            write!(f, "{boolean}")
        }
        Variant::I16(num) => {
            if type_annotate {
                f.write_str("int16 ")?;
            }
            write!(f, "{num}")
        }
        Variant::U16(num) => {
            if type_annotate {
                f.write_str("uint16 ")?;
            }
            write!(f, "{num}")
        }
        Variant::I32(num) => {
            // Never annotate this type because it is the default for numbers
            write!(f, "{num}")
        }
        Variant::U32(num) => {
            if type_annotate {
                f.write_str("uint32 ")?;
            }
            write!(f, "{num}")
        }
        Variant::I64(num) => {
            if type_annotate {
                f.write_str("int64 ")?;
            }
            write!(f, "{num}")
        }
        Variant::U64(num) => {
            if type_annotate {
                f.write_str("uint64 ")?;
            }
            write!(f, "{num}")
        }
        Variant::F64(num) => {
            if num.fract() == 0. {
                // Add a dot to make it clear that this is a float
                write!(f, "{num}.")
            } else {
                write!(f, "{num}")
            }
        }
        Variant::Str(string) => {
            write!(f, "{:?}", string.as_str())
        }
        Variant::Signature(val) => {
            if type_annotate {
                f.write_str("signature ")?;
            }
            write!(f, "{:?}", val.to_string())
        }
        Variant::ObjectPath(val) => {
            if type_annotate {
                f.write_str("objectpath ")?;
            }
            write!(f, "{:?}", val.as_str())
        }
        Variant::Variant(child) => {
            f.write_char('<')?;

            // Always annotate types in nested variants, because they are (by nature) of
            // variable type.
            value_display_fmt(child, f, true)?;

            f.write_char('>')?;
            Ok(())
        }
        Variant::Array(array) => array_display_fmt(array, f, type_annotate),
        Variant::Dict(dict) => dict_display_fmt(dict, f, type_annotate),
        Variant::Structure(structure) => structure_display_fmt(structure, f, type_annotate),
        #[cfg(unix)]
        Variant::Fd(handle) => {
            if type_annotate {
                f.write_str("handle ")?;
            }
            write!(f, "{handle}")
        }
    }
}

impl Serialize for Variant<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        // Serializer implementation needs to ensure padding isn't added for Variant.
        let mut structure = serializer.serialize_struct("Variant", 2)?;

        let signature = self.value_signature();
        structure.serialize_field("signature", &signature)?;

        self.serialize_value_as_struct_field("value", &mut structure)?;

        structure.end()
    }
}

impl<'de: 'a, 'a> Deserialize<'de> for Variant<'a> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let visitor = ValueVisitor;

        deserializer.deserialize_any(visitor)
    }
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Variant<'de>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a Variant")
    }

    fn visit_seq<V>(self, mut visitor: V) -> Result<Variant<'de>, V::Error>
    where
        V: SeqAccess<'de>,
    {
        let signature = visitor
            .next_element_seed(ValueSignatureSeed)?
            .ok_or_else(|| {
                Error::invalid_value(Unexpected::Other("nothing"), &"a Variant signature")
            })?;
        let signature = SharedSignature::new(signature);
        let seed = ValueSeed::<Variant<'_>> {
            signature: signature.as_ref(),
            phantom: PhantomData,
        };

        visitor
            .next_element_seed(seed)?
            .ok_or_else(|| Error::invalid_value(Unexpected::Other("nothing"), &"a Variant value"))
    }

    fn visit_map<V>(self, mut map: V) -> Result<Variant<'de>, V::Error>
    where
        V: MapAccess<'de>,
    {
        let mut signature = None;
        let mut value = None;

        while let Some(field) = map.next_key()? {
            match field {
                Field::Signature => {
                    if signature.is_some() {
                        return Err(Error::duplicate_field("signature"));
                    }
                    let new = map.next_value_seed(ValueSignatureSeed)?;
                    signature = Some(SharedSignature::new(new));
                }
                Field::Value => {
                    if value.is_some() {
                        return Err(Error::duplicate_field("value"));
                    }
                    // The signature tells the type of the value, so it has to be known by now.
                    let Some(signature) = &signature else {
                        return Err(Error::custom(
                            "the `signature` of a Variant has to come before its `value`",
                        ));
                    };
                    let seed = ValueSeed::<Variant<'_>> {
                        signature: signature.as_ref(),
                        phantom: PhantomData,
                    };
                    value = Some(map.next_value_seed(seed)?);
                }
                Field::Unknown => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }

        if signature.is_none() {
            return Err(Error::missing_field("signature"));
        }
        value.ok_or_else(|| Error::missing_field("value"))
    }
}

/// The fields of a variant, in the formats that name them.
pub(crate) enum Field {
    Signature,
    Value,
    Unknown,
}

impl<'de> Deserialize<'de> for Field {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // Not `deserialize_identifier`, which fails on the keys of a map in RON.
        deserializer.deserialize_any(FieldVisitor)
    }
}

struct FieldVisitor;

impl Visitor<'_> for FieldVisitor {
    type Value = Field;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a field of a Variant")
    }

    fn visit_str<E>(self, name: &str) -> Result<Field, E>
    where
        E: Error,
    {
        self.visit_bytes(name.as_bytes())
    }

    // The names are bytes in Bencode. Up to 4.2.0, zvariant wrote them with a path.
    fn visit_bytes<E>(self, name: &[u8]) -> Result<Field, E> {
        Ok(match name {
            b"signature" | b"zvariant::Value::Signature" => Field::Signature,
            b"value" | b"zvariant::Value::Value" => Field::Value,
            _ => Field::Unknown,
        })
    }

    // Packed CBOR has the index of each field instead of its name.
    fn visit_u64<E>(self, index: u64) -> Result<Field, E> {
        Ok(match index {
            0 => Field::Signature,
            1 => Field::Value,
            _ => Field::Unknown,
        })
    }
}

/// Reads the signature of the value of a `Variant`, with only the types that `Signature` has on the
/// platform.
struct ValueSignatureSeed;

impl<'de> DeserializeSeed<'de> for ValueSignatureSeed {
    type Value = Signature;

    fn deserialize<D>(self, deserializer: D) -> Result<Signature, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for ValueSignatureSeed {
    type Value = Signature;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a Variant signature")
    }

    fn visit_str<E>(self, signature: &str) -> Result<Signature, E>
    where
        E: Error,
    {
        Signature::from_bytes(&platform_signature(signature.as_bytes())).map_err(Error::custom)
    }
}

pub(crate) struct SignatureSeed<'sig> {
    pub signature: SignatureRef<'sig>,
}

impl SignatureSeed<'_> {
    pub(crate) fn visit_array<'de, V>(self, mut visitor: V) -> Result<Array<'de>, V::Error>
    where
        V: SeqAccess<'de>,
    {
        let Some(element_signature) = self.signature.element() else {
            return Err(Error::invalid_type(
                Unexpected::Str(&self.signature.to_string()),
                &"an array signature",
            ));
        };
        if *element_signature == Signature::U8 {
            // Take the bytes as they are, which an array of bytes holds, rather than a `Variant` of
            // each.
            let mut bytes = Vec::new();
            while let Some(byte) = visitor.next_element_seed(ByteSeed)? {
                bytes.push(byte);
            }

            return Ok(Array::from_bytes(self.signature, bytes));
        }

        let mut array = Array::new_full_signature(self.signature);

        while let Some(elem) = visitor.next_element_seed(ValueSeed::<Variant<'_>> {
            signature: element_signature,
            phantom: PhantomData,
        })? {
            array.append(elem).map_err(Error::custom)?;
        }

        Ok(array)
    }

    pub(crate) fn visit_struct<'de, V>(self, mut visitor: V) -> Result<Structure<'de>, V::Error>
    where
        V: SeqAccess<'de>,
    {
        let Signature::Structure(fields) = &*self.signature else {
            return Err(Error::invalid_type(
                Unexpected::Str(&self.signature.to_string()),
                &"a structure signature",
            ));
        };

        let mut builder = StructureBuilder::with_capacity(fields.len());
        for (i, field_signature) in (0..).map_while(|i| self.signature.field(i)).enumerate() {
            let field = visitor
                .next_element_seed(ValueSeed::<Variant<'_>> {
                    signature: field_signature,
                    phantom: PhantomData,
                })?
                .ok_or_else(|| {
                    let expected = format!("a value of signature `{}`", *self.signature);
                    Error::invalid_length(i, &expected.as_str())
                })?;
            builder = builder.append_field(field);
        }
        Ok(builder.build_with_signature(self.signature))
    }
}

/// Reads a byte of an array of bytes.
///
/// `next_element::<u8>` would read it through `PhantomData<u8>`, as the deserialization of a
/// `Vec<u8>` reads its bytes: a second caller of the same code keeps the compiler from inlining it
/// into the loop of either, which made the deserialization of a `Vec<u8>` of 100 000 bytes take 17%
/// more instructions in a program that deserializes `Variant`s too.
struct ByteSeed;

impl<'de> DeserializeSeed<'de> for ByteSeed {
    type Value = u8;

    fn deserialize<D>(self, deserializer: D) -> Result<u8, D::Error>
    where
        D: Deserializer<'de>,
    {
        u8::deserialize(deserializer)
    }
}

impl<'sig, T> From<ValueSeed<'sig, T>> for SignatureSeed<'sig> {
    fn from(seed: ValueSeed<'sig, T>) -> Self {
        SignatureSeed {
            signature: seed.signature,
        }
    }
}

struct ValueSeed<'sig, T> {
    signature: SignatureRef<'sig>,
    phantom: PhantomData<T>,
}

impl<'de, T> ValueSeed<'_, T>
where
    T: Deserialize<'de>,
{
    #[inline]
    fn visit_array<V>(self, visitor: V) -> Result<Variant<'de>, V::Error>
    where
        V: SeqAccess<'de>,
    {
        SignatureSeed::from(self)
            .visit_array(visitor)
            .map(Variant::Array)
    }

    #[inline]
    fn visit_struct<V>(self, visitor: V) -> Result<Variant<'de>, V::Error>
    where
        V: SeqAccess<'de>,
    {
        SignatureSeed::from(self)
            .visit_struct(visitor)
            .map(Variant::Structure)
    }

    #[inline]
    fn visit_variant_as_seq<V>(self, visitor: V) -> Result<Variant<'de>, V::Error>
    where
        V: SeqAccess<'de>,
    {
        ValueVisitor
            .visit_seq(visitor)
            .map(|v| Variant::Variant(Box::new(v)))
    }

    #[inline]
    fn visit_variant_as_map<V>(self, visitor: V) -> Result<Variant<'de>, V::Error>
    where
        V: MapAccess<'de>,
    {
        ValueVisitor
            .visit_map(visitor)
            .map(|v| Variant::Variant(Box::new(v)))
    }

    /// Report a string where the signature requires another type.
    #[inline]
    fn unexpected_string<E>(&self, value: &str) -> E
    where
        E: Error,
    {
        E::invalid_type(Unexpected::Str(value), &ValueOf(&self.signature))
    }
}

impl<'de, T> Visitor<'de> for ValueSeed<'_, T>
where
    T: Deserialize<'de>,
{
    type Value = Variant<'de>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "a value of signature `{}`", *self.signature)
    }

    #[cfg(unix)]
    fn visit_i32<E>(self, value: i32) -> Result<Variant<'de>, E>
    where
        E: serde::de::Error,
    {
        // Numbers are deserialized as the types of their signatures, so only an FD comes here.
        if *self.signature != Signature::Fd {
            return Err(Error::invalid_type(Unexpected::Signed(value.into()), &self));
        }

        debug_assert!(value >= 0);
        // SAFETY: The `'de` lifetimes will ensure the borrow won't outlive the raw FD.
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(value) };

        Ok(Fd::Borrowed(fd).into())
    }

    #[inline]
    fn visit_str<E>(self, value: &str) -> Result<Variant<'de>, E>
    where
        E: serde::de::Error,
    {
        self.visit_string(String::from(value))
    }

    fn visit_string<E>(self, value: String) -> Result<Variant<'de>, E>
    where
        E: Error,
    {
        match *self.signature {
            Signature::Str => Ok(Variant::Str(Str::from(value))),
            Signature::Signature => Signature::try_from(value.as_str())
                .map(Variant::Signature)
                .map_err(Error::custom),
            Signature::ObjectPath => ObjectPath::try_from(value)
                .map(Variant::ObjectPath)
                .map_err(Error::custom),
            _ => Err(self.unexpected_string(&value)),
        }
    }

    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E>
    where
        E: Error,
    {
        match *self.signature {
            Signature::Str => Ok(Variant::Str(Str::from(v))),
            Signature::Signature => Signature::try_from(v)
                .map(Variant::Signature)
                .map_err(Error::custom),
            Signature::ObjectPath => ObjectPath::try_from(v)
                .map(Variant::ObjectPath)
                .map_err(Error::custom),
            _ => Err(self.unexpected_string(v)),
        }
    }

    fn visit_seq<V>(self, visitor: V) -> Result<Variant<'de>, V::Error>
    where
        V: SeqAccess<'de>,
    {
        match *self.signature {
            // For some reason rustc doesn't like us using ARRAY_SIGNATURE_CHAR const
            Signature::Array(_) => self.visit_array(visitor),
            Signature::Structure(_) => self.visit_struct(visitor),
            Signature::Variant => self.visit_variant_as_seq(visitor),
            _ => Err(Error::invalid_type(Unexpected::Seq, &self)),
        }
    }

    fn visit_map<V>(self, mut visitor: V) -> Result<Variant<'de>, V::Error>
    where
        V: MapAccess<'de>,
    {
        if *self.signature == Signature::Variant {
            return self.visit_variant_as_map(visitor);
        }
        let Some((key_signature, value_signature)) = self.signature.entry() else {
            return Err(Error::invalid_type(Unexpected::Map, &self));
        };

        let mut dict = Dict::new_full_signature(self.signature);

        while let Some((key, value)) = visitor.next_entry_seed(
            ValueSeed::<Variant<'_>> {
                signature: key_signature,
                phantom: PhantomData,
            },
            ValueSeed::<Variant<'_>> {
                signature: value_signature,
                phantom: PhantomData,
            },
        )? {
            dict.append(key, value).map_err(Error::custom)?;
        }

        Ok(Variant::Dict(dict))
    }
}

/// A visitor that takes no value, for the errors of the values that aren't of `self.0`.
struct ValueOf<'s>(&'s Signature);

impl<'de> Visitor<'de> for ValueOf<'_> {
    type Value = Variant<'de>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "a value of signature `{}`", self.0)
    }
}

impl<'de, T> DeserializeSeed<'de> for ValueSeed<'_, T>
where
    T: Deserialize<'de>,
{
    type Value = Variant<'de>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        // Request the signature's type explicitly: JSON object keys are strings, so numeric keys
        // need the corresponding typed deserializer. Serde's implementations of the numeric types
        // also convert a number that a format hands out as another type, such as JSON's `u64`s,
        // checking its range.
        match *self.signature {
            Signature::U8 => u8::deserialize(deserializer).map(Variant::U8),
            Signature::Bool => bool::deserialize(deserializer).map(Variant::Bool),
            Signature::I16 => i16::deserialize(deserializer).map(Variant::I16),
            Signature::U16 => u16::deserialize(deserializer).map(Variant::U16),
            Signature::I32 => i32::deserialize(deserializer).map(Variant::I32),
            Signature::U32 => u32::deserialize(deserializer).map(Variant::U32),
            Signature::I64 => i64::deserialize(deserializer).map(Variant::I64),
            Signature::U64 => u64::deserialize(deserializer).map(Variant::U64),
            Signature::F64 => f64::deserialize(deserializer).map(Variant::F64),
            #[cfg(unix)]
            Signature::Fd => deserializer.deserialize_i32(self),
            Signature::Str | Signature::Signature | Signature::ObjectPath => {
                deserializer.deserialize_str(self)
            }
            _ => deserializer.deserialize_any(self),
        }
    }
}

impl Type for Variant<'_> {
    const SIGNATURE: &'static Signature = &Signature::Variant;
}

impl<'a> TryFrom<&Variant<'a>> for Variant<'a> {
    type Error = crate::Error;

    fn try_from(value: &Variant<'a>) -> crate::Result<Variant<'a>> {
        value.try_clone()
    }
}

impl Clone for Variant<'_> {
    /// Clone the value.
    ///
    /// # Panics
    ///
    /// This method can only fail on Unix platforms for [`Variant::Fd`] variant containing an
    /// [`Fd::Owned`] variant. This happens when the current process exceeds the limit on maximum
    /// number of open file descriptors.
    fn clone(&self) -> Self {
        self.try_clone()
            .expect("Process exceeded limit on maximum number of open file descriptors")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde::de::value::{self, MapDeserializer};

    use super::*;
    use crate::wire::{LE, as_variant::deserialize_for_property, serialized::Context, to_bytes};

    #[test]
    fn the_containers_of_a_value_share_its_signature() {
        /// Checks that the signature of each container in `value` is its part of `signature`.
        fn check(value: &Variant<'_>, signature: &Signature) {
            match (value, signature) {
                (Variant::Array(array), Signature::Array(element_signature)) => {
                    for element in array.elements() {
                        check(element, element_signature);
                    }
                }
                (
                    Variant::Dict(dict),
                    Signature::Dict {
                        key: key_signature,
                        value: value_signature,
                    },
                ) => {
                    for (key, value) in dict.iter() {
                        check(key, key_signature);
                        check(value, value_signature);
                    }
                }
                (Variant::Structure(structure), Signature::Structure(signatures)) => {
                    for (field, signature) in structure.fields().iter().zip(signatures.iter()) {
                        check(field, signature);
                    }
                }
                _ => return,
            }
            assert!(std::ptr::eq(value.value_signature(), signature));
        }

        let value = Variant::from(vec![(
            HashMap::from([("key", vec![(1_u8, 2_u8), (3, 4)])]),
            (vec![Vec::<u32>::new()], Variant::from(vec!["a"])),
        )]);
        let encoded = to_bytes(Context::new(LE, 0), &value).unwrap();
        let (decoded, _) = encoded.deserialize::<Variant<'_>>().unwrap();
        let (owned, _) = encoded.deserialize::<OwnedVariant>().unwrap();
        let cloned = owned.try_clone().unwrap();
        let from_json =
            serde_json::from_str::<OwnedVariant>(&serde_json::to_string(&value).unwrap()).unwrap();

        for decoded in [decoded, owned.into(), cloned.into(), from_json.into()] {
            assert_eq!(decoded, value);
            check(&decoded, decoded.value_signature());
        }
    }

    #[test]
    fn a_deserialized_structure_takes_no_memory_for_more_fields_than_it_has() {
        let encoded = to_bytes(Context::new(LE, 0), &Variant::from((1_u8, "a"))).unwrap();
        let (decoded, _) = encoded.deserialize::<Variant<'_>>().unwrap();

        let fields = Structure::try_from(decoded).unwrap().into_fields();
        assert_eq!(fields.capacity(), 2);
    }

    #[test]
    fn strings_deserialize_where_they_cant_be_borrowed() {
        // JSON hands a string with an escape out as one it can't borrow.
        let value: Variant<'_> =
            serde_json::from_str(r#"{"signature":"s","value":"a\nb"}"#).unwrap();
        assert_eq!(value, Variant::from("a\nb"));
        let value: Variant<'_> =
            serde_json::from_str(r#"{"signature":"o","value":"\/a\/b"}"#).unwrap();
        assert_eq!(value, Variant::from(ObjectPath::try_from("/a/b").unwrap()));
        let value: Variant<'_> =
            serde_json::from_str(r#"{"signature":"g","value":"a\u0079"}"#).unwrap();
        assert_eq!(value, Variant::from(Signature::try_from("ay").unwrap()));
        serde_json::from_str::<Variant<'_>>(r#"{"signature":"o","value":"not\/a path"}"#)
            .unwrap_err();

        // The property deserializer hands a signature out as a string of its own.
        let signature = Variant::from(Signature::try_from("as").unwrap());
        let owned = deserialize_for_property::<OwnedVariant>(&signature).unwrap();
        assert_eq!(*owned, signature);
        let dict = Variant::from(HashMap::from([("key", signature.try_clone().unwrap())]));
        let map = deserialize_for_property::<HashMap<String, OwnedVariant>>(&dict).unwrap();
        assert_eq!(*map["key"], signature);
    }

    #[test]
    fn the_fields_are_told_apart_by_their_names() {
        for json in [
            r#"{"signature":"g","value":"s"}"#,
            r#"{"x":[1],"signature":"g","y":null,"value":"s","z":{"signature":"o"}}"#,
            r#"{"zvariant::Value::Signature":"g","zvariant::Value::Value":"s"}"#,
        ] {
            let value: Variant<'_> = serde_json::from_str(json).unwrap();
            assert_eq!(value, Variant::from(Signature::Str), "{json}");
        }

        // RON has them as identifiers in a structure, but as strings in a map.
        for ron in [
            r#"(signature:"g",value:"s")"#,
            r#"{"signature":"g","value":"s"}"#,
        ] {
            let value: Variant<'_> = ron::from_str(ron).unwrap();
            assert_eq!(value, Variant::from(Signature::Str), "{ron}");
        }

        // Packed CBOR has their indices.
        let packed = MapDeserializer::<_, value::Error>::new([(0_u8, "g"), (1, "s")].into_iter());
        assert_eq!(
            Variant::deserialize(packed).unwrap(),
            Variant::from(Signature::Str)
        );

        // The names are bytes in Bencode.
        let bytes = [(&b"signature"[..], "g"), (b"value", "s")].into_iter();
        let bencode = MapDeserializer::<_, value::Error>::new(bytes);
        assert_eq!(
            Variant::deserialize(bencode).unwrap(),
            Variant::from(Signature::Str)
        );

        for (json, error) in [
            (
                r#"{"value":"g","signature":"s"}"#,
                "the `signature` of a Variant has to come before its `value`",
            ),
            (r#"{"signature":"s"}"#, "missing field `value`"),
            (r#"{"x":"s"}"#, "missing field `signature`"),
            // A field that comes twice is refused before it's read again.
            (
                r#"{"signature":"s","signature":7,"value":"s"}"#,
                "duplicate field `signature`",
            ),
            (
                r#"{"signature":"s","value":"a","value":7}"#,
                "duplicate field `value`",
            ),
        ] {
            let actual = serde_json::from_str::<Variant<'_>>(json).unwrap_err();
            assert!(actual.to_string().starts_with(error), "{actual}");
        }
    }

    #[test]
    fn a_structure_with_too_few_fields_is_refused() {
        for (json, error) in [
            (r#"{"signature":"(ii)","value":[1]}"#, "invalid length 1"),
            (
                r#"{"signature":"a(ii)","value":[[1,2],[]]}"#,
                "invalid length 0",
            ),
        ] {
            let error = format!("{error}, expected a value of signature `(ii)`");
            let actual = serde_json::from_str::<Variant<'_>>(json).unwrap_err();
            assert!(actual.to_string().starts_with(&error), "{actual}");
        }
    }

    #[test]
    fn a_map_without_the_value_is_refused() {
        // Serde reads the fields of such an enum from a buffer, which panics if it's asked for a
        // value that isn't there.
        #[derive(Debug, PartialEq, serde::Deserialize)]
        #[serde(tag = "kind")]
        enum Tagged {
            Variant(OwnedVariant),
        }

        let json = r#"{"kind":"Variant","signature":"s","value":"a"}"#;
        let tagged: Tagged = serde_json::from_str(json).unwrap();
        assert_eq!(tagged, Tagged::Variant(OwnedVariant(Variant::from("a"))));

        let json = r#"{"kind":"Variant","signature":"s"}"#;
        let error = serde_json::from_str::<Tagged>(json).unwrap_err();
        assert_eq!(error.to_string(), "missing field `value`");
    }

    #[test]
    fn deserializes_from_json_that_lends_out_no_strings() {
        let values = [
            Variant::from("a"),
            Variant::from(ObjectPath::try_from("/a/b").unwrap()),
            Variant::from(Signature::try_from("ay").unwrap()),
            Variant::from(vec!["a", "b"]),
            Variant::from(("a", 1_u8)),
            Variant::from(HashMap::from([("key", Variant::from(7_u32))])),
            Variant::new(Variant::from("a")),
        ];
        for value in values {
            let json = serde_json::to_value(&value).unwrap();
            let decoded: OwnedVariant = serde_json::from_value(json).unwrap();
            assert_eq!(*decoded, value);

            let json = serde_json::to_string(&value).unwrap();
            let decoded: OwnedVariant = serde_json::from_reader(json.as_bytes()).unwrap();
            assert_eq!(*decoded, value);
        }
    }

    #[test]
    fn numbers_deserialize_as_the_types_of_their_signatures() {
        // JSON hands out each integer as a `u64` or an `i64`, and each key of an object as a
        // string.
        let values = [
            Variant::U8(1),
            Variant::Bool(true),
            Variant::I16(-2),
            Variant::U16(3),
            Variant::I32(-4),
            Variant::U32(5),
            Variant::I64(-6),
            Variant::U64(7),
            Variant::F64(1.5),
            Variant::from(vec![1_i32, -2]),
            Variant::from(vec![1_u16, 2]),
            Variant::from(vec![0.5_f64]),
            Variant::from((1_i32, 2_u32)),
            Variant::from(HashMap::from([(1_u32, 2_u16)])),
            Variant::from(HashMap::from([(-1_i64, true)])),
            Variant::from(HashMap::from([("key", Variant::from(7_u32))])),
            Variant::new(Variant::from(-8_i16)),
        ];
        for value in values {
            let json = serde_json::to_string(&value).unwrap();
            let decoded: Variant<'_> = serde_json::from_str(&json).unwrap();

            assert_eq!(decoded, value, "{json}");
        }

        // An integer for a `d`, as serde takes one for an `f64`.
        let value: Variant<'_> = serde_json::from_str(r#"{"signature":"d","value":2}"#).unwrap();
        assert_eq!(value, Variant::F64(2.));
        for json in [
            r#"{"signature":"y","value":256}"#,
            r#"{"signature":"u","value":-1}"#,
            r#"{"signature":"i","value":1.5}"#,
            r#"{"signature":"b","value":1}"#,
            r#"{"signature":"s","value":5}"#,
            r#"{"signature":"ai","value":[1,"x"]}"#,
        ] {
            serde_json::from_str::<Variant<'_>>(json).unwrap_err();
        }
    }

    #[test]
    fn an_optional_value_is_refused() {
        // RON tells that a value is optional. In JSON, a `null` is a unit instead.
        for ron in [
            r#"(signature: "ai", value: None)"#,
            r#"(signature: "ai", value: Some([1]))"#,
        ] {
            ron::from_str::<Variant<'_>>(ron).unwrap_err();
        }
    }

    #[test]
    fn errors_name_the_value_and_its_signature() {
        for (json, error) in [
            (
                r#"{"signature":"ai","value":"x"}"#,
                r#"invalid type: string "x", expected a value of signature `ai`"#,
            ),
            (
                r#"{"signature":"a{sv}","value":[1]}"#,
                "invalid type: sequence, expected a value of signature `a{sv}`",
            ),
            (
                r#"{"signature":"ai","value":{"x":1}}"#,
                "invalid type: map, expected a value of signature `ai`",
            ),
            (
                r#"{"signature":"ai","value":5}"#,
                "invalid type: integer `5`, expected a value of signature `ai`",
            ),
        ] {
            let actual = serde_json::from_str::<Variant<'_>>(json).unwrap_err();
            assert!(actual.to_string().starts_with(error), "{actual}");
        }
    }

    #[test]
    fn value_display() {
        assert_eq!(
            Variant::new((
                255_u8,
                true,
                -1_i16,
                65535_u16,
                -1,
                1_u32,
                -9223372036854775808_i64,
                18446744073709551615_u64,
                (-1., 1.0, 11000000000., 1.1e-10)
            ))
            .to_string(),
            "(byte 0xff, true, int16 -1, uint16 65535, -1, uint32 1, \
                int64 -9223372036854775808, uint64 18446744073709551615, \
                (-1., 1., 11000000000., 0.00000000011))"
        );

        assert_eq!(
            Variant::new(vec![
                "", " ", "a", r#"""#, "'", "a'b", "a'\"b", "\\", "\n'\"",
            ])
            .to_string(),
            r#"["", " ", "a", "\"", "'", "a'b", "a'\"b", "\\", "\n'\""]"#
        );
        assert_eq!(
            Variant::new(vec![
                "\x07\x08\x09\x0A\x0B\x0C\x0D",
                "\x7F",
                char::from_u32(0xD8000).unwrap().to_string().as_str()
            ])
            .to_string(),
            r#"["\u{7}\u{8}\t\n\u{b}\u{c}\r", "\u{7f}", "\u{d8000}"]"#
        );

        assert_eq!(
            Variant::new((
                vec![crate::signature!(""), crate::signature!("(ysa{sd})")],
                vec![
                    ObjectPath::from_static_str("/").unwrap(),
                    ObjectPath::from_static_str("/a/very/looooooooooooooooooooooooo0000o0ng/path")
                        .unwrap(),
                ],
                vec![
                    Variant::new(0_u8),
                    Variant::new((Variant::new(51), Variant::new(Variant::new(1_u32)))),
                ]
            ))
            .to_string(),
            "([signature \"\", \"(ysa{sd})\"], \
                [objectpath \"/\", \"/a/very/looooooooooooooooooooooooo0000o0ng/path\"], \
                [<byte 0x00>, <(<51>, <<uint32 1>>)>])"
        );

        assert_eq!(Variant::new(vec![] as Vec<Vec<i64>>).to_string(), "@aax []");
        assert_eq!(
            Variant::new(vec![
                vec![0_i16, 1_i16],
                vec![2_i16, 3_i16],
                vec![4_i16, 5_i16]
            ])
            .to_string(),
            "[[int16 0, 1], [2, 3], [4, 5]]"
        );
        assert_eq!(
            Variant::new(vec![
                b"Hello".to_vec(),
                b"Hell\0o".to_vec(),
                b"H\0ello\0".to_vec(),
                b"Hello\0".to_vec(),
                b"\0".to_vec(),
                b" \0".to_vec(),
                b"'\0".to_vec(),
                b"\n'\"\0".to_vec(),
                b"\\\0".to_vec(),
            ])
            .to_string(),
            "[[byte 0x48, 0x65, 0x6c, 0x6c, 0x6f], \
                [0x48, 0x65, 0x6c, 0x6c, 0x00, 0x6f], \
                [0x48, 0x00, 0x65, 0x6c, 0x6c, 0x6f, 0x00], \
                b\"Hello\", b\"\", b\" \", b\"'\", b\"\\n'\\\"\", b\"\\\\\"]"
        );
        // Bytes that aren't printable ASCII are escaped, rather than replaced with U+FFFD as
        // decoding them as UTF-8 would, so that the bytes can be told apart.
        assert_eq!(
            Variant::new(vec![
                b"\x80\xa0\xd0\xff\0".to_vec(),
                "\u{3042}\0".as_bytes().to_vec(),
                b"\x01\t\x7f\0".to_vec(),
            ])
            .to_string(),
            "[b\"\\x80\\xa0\\xd0\\xff\", b\"\\xe3\\x81\\x82\", b\"\\x01\\t\\x7f\"]"
        );

        assert_eq!(
            Variant::new(HashMap::<bool, bool>::new()).to_string(),
            "@a{bb} {}"
        );
        assert_eq!(
            Variant::new(vec![(true, 0_i64)].into_iter().collect::<HashMap<_, _>>()).to_string(),
            "{true: int64 0}",
        );
        // The order of the entries may vary
        let val = Variant::new(
            vec![(32_u16, 64_i64), (100_u16, 200_i64)]
                .into_iter()
                .collect::<HashMap<_, _>>(),
        )
        .to_string();
        assert!(val.starts_with('{'));
        assert!(val.ends_with('}'));
        assert_eq!(val.matches("uint16").count(), 1);
        assert_eq!(val.matches("int64").count(), 1);

        let items_str = val.split(", ").collect::<Vec<_>>();
        assert_eq!(items_str.len(), 2);
        assert!(
            items_str
                .iter()
                .any(|str| str.contains("32") && str.contains(": ") && str.contains("64"))
        );
        assert!(
            items_str
                .iter()
                .any(|str| str.contains("100") && str.contains(": ") && str.contains("200"))
        );

        assert_eq!(
            Variant::new(((true,), (true, false), (true, true, false))).to_string(),
            "((true,), (true, false), (true, true, false))"
        );

        #[cfg(feature = "option-as-array")]
        {
            #[cfg(unix)]
            use std::os::fd::BorrowedFd;

            let s = "(([int16 0], [[int16 0]], [[[int16 0]]]), \
                (@an [], [@an []], [[@an []]]), \
                (@aan [], [@aan []]))";
            assert_eq!(
                Variant::new((
                    (Some(0_i16), Some(Some(0_i16)), Some(Some(Some(0_i16))),),
                    (None::<i16>, Some(None::<i16>), Some(Some(None::<i16>)),),
                    (None::<Option<i16>>, Some(None::<Option<i16>>)),
                ))
                .to_string(),
                s,
            );

            #[cfg(unix)]
            assert_eq!(
                Variant::new(vec![
                    Fd::from(unsafe { BorrowedFd::borrow_raw(0) }),
                    Fd::from(unsafe { BorrowedFd::borrow_raw(-100) })
                ])
                .to_string(),
                "[handle 0, -100]"
            );

            let s = "(@ab [], @ab [], [{\"size\": <(800, 600)>}], \
                [<1>, <{\"dimension\": <([2.4, 1.], [[int16 200]], \
                <(byte 0x03, \"Hello!\")>)>}>], 7777, objectpath \"/\", 8888)";
            assert_eq!(
                Variant::new((
                    None::<bool>,
                    None::<bool>,
                    Some(
                        vec![("size", Variant::new((800, 600)))]
                            .into_iter()
                            .collect::<HashMap<_, _>>()
                    ),
                    vec![
                        Variant::new(1),
                        Variant::new(
                            vec![(
                                "dimension",
                                Variant::new((
                                    vec![2.4, 1.],
                                    Some(Some(200_i16)),
                                    Variant::new((3_u8, "Hello!"))
                                ))
                            )]
                            .into_iter()
                            .collect::<HashMap<_, _>>()
                        )
                    ],
                    7777,
                    ObjectPath::from_static_str("/").unwrap(),
                    8888
                ))
                .to_string(),
                s,
            );
        }
    }
}
