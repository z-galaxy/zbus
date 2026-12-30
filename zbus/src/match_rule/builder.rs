use crate::{
    Error, MatchRule, ObjectPath, Result, Str,
    match_rule::PathSpec,
    message::Type,
    names::{BusName, InterfaceName, MemberName, UniqueName},
};

/// Builder for [`MatchRule`].
///
/// This is created by [`MatchRule::builder`]. Each setter takes the value it is given, whether
/// that's an already parsed name or a string that still needs parsing, and converts it right
/// away, but it never fails: the first error a setter hits is recorded — a later call doesn't
/// clear it — and reported by [`Builder::build`], so a chain of setters never needs a `?` in
/// between.
#[derive(Debug)]
#[must_use]
pub struct Builder<'m> {
    rule: MatchRule<'m>,
    error: Option<Error>,
}

impl<'m> Builder<'m> {
    /// Build the `MatchRule`.
    ///
    /// # Errors
    ///
    /// The first error recorded by a setter.
    pub fn build(self) -> Result<MatchRule<'m>> {
        match self.error {
            Some(error) => Err(error),
            None => Ok(self.rule),
        }
    }

    /// Set the sender.
    ///
    /// An invalid sender is reported by [`Builder::build`].
    pub fn sender<B>(mut self, sender: B) -> Self
    where
        B: TryInto<BusName<'m>>,
        B::Error: Into<Error>,
    {
        match sender.try_into() {
            Ok(sender) => self.rule.sender = Some(sender),
            Err(e) => self.record(e.into()),
        }

        self
    }

    /// Set the message type.
    pub fn msg_type(mut self, msg_type: Type) -> Self {
        self.rule.msg_type = Some(msg_type);

        self
    }

    /// Set the interface.
    ///
    /// An invalid interface name is reported by [`Builder::build`].
    pub fn interface<I>(mut self, interface: I) -> Self
    where
        I: TryInto<InterfaceName<'m>>,
        I::Error: Into<Error>,
    {
        match interface.try_into() {
            Ok(interface) => self.rule.interface = Some(interface),
            Err(e) => self.record(e.into()),
        }

        self
    }

    /// Set the member.
    ///
    /// An invalid member name is reported by [`Builder::build`].
    pub fn member<M>(mut self, member: M) -> Self
    where
        M: TryInto<MemberName<'m>>,
        M::Error: Into<Error>,
    {
        match member.try_into() {
            Ok(member) => self.rule.member = Some(member),
            Err(e) => self.record(e.into()),
        }

        self
    }

    /// Set the path.
    ///
    /// Note: Since both a path and a path namespace are not allowed to appear in a match rule at
    /// the same time, this overrides any path namespace previously set.
    ///
    /// An invalid path is reported by [`Builder::build`].
    pub fn path<P>(mut self, path: P) -> Self
    where
        P: TryInto<ObjectPath<'m>>,
        P::Error: Into<Error>,
    {
        match path.try_into() {
            Ok(path) => self.rule.path_spec = Some(PathSpec::Path(path)),
            Err(e) => self.record(e.into()),
        }

        self
    }

    /// Set the path namespace.
    ///
    /// Note: Since both a path and a path namespace are not allowed to appear in a match rule at
    /// the same time, this overrides any path previously set.
    ///
    /// An invalid path namespace is reported by [`Builder::build`].
    pub fn path_namespace<P>(mut self, path_namespace: P) -> Self
    where
        P: TryInto<ObjectPath<'m>>,
        P::Error: Into<Error>,
    {
        match path_namespace.try_into() {
            Ok(namespace) => self.rule.path_spec = Some(PathSpec::PathNamespace(namespace)),
            Err(e) => self.record(e.into()),
        }

        self
    }

    /// Set the destination.
    ///
    /// The rule also matches messages without a destination. Most of them are broadcast signals.
    /// Others are only for the client that receives them. For example, the IBus daemon sets no
    /// destination when it calls an input method engine.
    ///
    /// An invalid destination is reported by [`Builder::build`].
    pub fn destination<B>(mut self, destination: B) -> Self
    where
        B: TryInto<UniqueName<'m>>,
        B::Error: Into<Error>,
    {
        match destination.try_into() {
            Ok(destination) => self.rule.destination = Some(destination),
            Err(e) => self.record(e.into()),
        }

        self
    }

    /// Append an argument.
    ///
    /// Use this instead of [`Builder::arg`] if you want to sequentially add args. The argument
    /// comes after the one with the highest index so far. The first one has index 0.
    ///
    /// Path arguments make no difference here. They have a sequence of their own. For example,
    /// after a path argument at index 0, this adds an argument at index 0 too. To add it at index
    /// 1, use `.arg(1, "Changed")`.
    ///
    /// An attempt to append an argument after index 63 is reported by [`Builder::build`].
    pub fn add_arg<S>(self, arg: S) -> Self
    where
        S: Into<Str<'m>>,
    {
        let idx = next_index(&self.rule.args);

        self.arg(idx, arg)
    }

    /// Add an argument of a specified index.
    ///
    /// This replaces any argument previously added at `idx`.
    ///
    /// An `idx` of 64 or greater is reported by [`Builder::build`].
    pub fn arg<S>(mut self, idx: u8, arg: S) -> Self
    where
        S: Into<Str<'m>>,
    {
        if idx >= MAX_ARGS {
            self.record(Error::InvalidMatchRule);

            return self;
        }
        insert_indexed(&mut self.rule.args, idx, arg.into());

        self
    }

    /// Append a path argument.
    ///
    /// Use this instead of [`Builder::path_arg`] if you want to sequentially add path arguments.
    /// The argument comes after the path argument with the highest index so far. The first one has
    /// index 0.
    ///
    /// Other arguments make no difference here. They have a sequence of their own. For example,
    /// after an argument at index 0, this adds a path argument at index 0 too. To add it at index
    /// 1, use `.path_arg(1, "/org/zbus/")`.
    ///
    /// An attempt to append a path argument after index 63 is reported by [`Builder::build`].
    pub fn add_path_arg<S>(self, path: S) -> Self
    where
        S: Into<Str<'m>>,
    {
        let idx = next_index(&self.rule.path_args);

        self.path_arg(idx, path)
    }

    /// Add a path argument of a specified index.
    ///
    /// A message matches if its argument at `idx` is a string or an object path that is equal to
    /// `path`. It also matches if one of the two ends with a `/` and is a prefix of the other. For
    /// example, `/aa/bb/` matches `/aa/bb/cc` and `/aa/`, but not `/aa/bb`.
    ///
    /// `path` can be any string. It doesn't have to be a valid [`ObjectPath`].
    ///
    /// dbus-daemon and dbus-broker only accept one condition for each argument. They refuse a rule
    /// that also has an argument ([`Builder::arg`]) at `idx`. The same goes for a namespace
    /// ([`Builder::arg0ns`]) if `idx` is 0.
    ///
    /// This replaces any path argument previously added at `idx`.
    ///
    /// An `idx` of 64 or greater is reported by [`Builder::build`].
    pub fn path_arg<S>(mut self, idx: u8, path: S) -> Self
    where
        S: Into<Str<'m>>,
    {
        if idx >= MAX_ARGS {
            self.record(Error::InvalidMatchRule);

            return self;
        }
        let path = path.into();
        match ObjectPath::try_from(path.clone()) {
            Ok(path) => insert_indexed(&mut self.rule.arg_paths, idx, path),
            Err(_) => self.rule.arg_paths.retain(|(i, _)| *i != idx),
        }
        insert_indexed(&mut self.rule.path_args, idx, path);

        self
    }

    /// Append a path argument that is a valid object path.
    ///
    /// The argument gets the same index as with [`Builder::add_path_arg`].
    ///
    /// An invalid path, or an attempt to append a path argument after index 63, is reported by
    /// [`Builder::build`].
    #[deprecated(
        since = "6.11.0",
        note = "Use `Builder::add_path_arg`, which takes any string. This will be removed in \
                zbus 7."
    )]
    pub fn add_arg_path<P>(self, arg_path: P) -> Self
    where
        P: TryInto<ObjectPath<'m>>,
        P::Error: Into<Error>,
    {
        let idx = next_index(&self.rule.path_args);

        #[allow(deprecated)]
        self.arg_path(idx, arg_path)
    }

    /// Add a path argument of a specified index that is a valid object path.
    ///
    /// This replaces any path argument previously added at `idx`.
    ///
    /// An invalid path, or an `idx` of 64 or greater, is reported by [`Builder::build`].
    #[deprecated(
        since = "6.11.0",
        note = "Use `Builder::path_arg`, which takes any string. This will be removed in zbus 7."
    )]
    pub fn arg_path<P>(mut self, idx: u8, arg_path: P) -> Self
    where
        P: TryInto<ObjectPath<'m>>,
        P::Error: Into<Error>,
    {
        if idx >= MAX_ARGS {
            self.record(Error::InvalidMatchRule);

            return self;
        }
        match arg_path.try_into() {
            Ok(path) => {
                insert_indexed(&mut self.rule.path_args, idx, Str::from(&path));
                insert_indexed(&mut self.rule.arg_paths, idx, path);
            }
            Err(e) => self.record(e.into()),
        }

        self
    }

    /// Set 0th argument's namespace.
    ///
    /// The namespace must be a valid bus name or a valid element of a bus name. For more
    /// information, see [the spec](https://dbus.freedesktop.org/doc/dbus-specification.html#message-protocol-names-bus).
    ///
    /// An invalid namespace is reported by [`Builder::build`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use zbus::MatchRule;
    /// // Valid namespaces
    /// MatchRule::builder().arg0ns("org.mpris.MediaPlayer2").build().unwrap();
    /// MatchRule::builder().arg0ns("org").build().unwrap();
    /// MatchRule::builder().arg0ns(":org").build().unwrap();
    /// MatchRule::builder().arg0ns(":1org").build().unwrap();
    ///
    /// // Invalid namespaces
    /// MatchRule::builder().arg0ns("org.").build().unwrap_err();
    /// MatchRule::builder().arg0ns(".org").build().unwrap_err();
    /// MatchRule::builder().arg0ns("1org").build().unwrap_err();
    /// MatchRule::builder().arg0ns(".").build().unwrap_err();
    /// MatchRule::builder().arg0ns("org..freedesktop").build().unwrap_err();
    /// ````
    pub fn arg0ns<S>(mut self, namespace: S) -> Self
    where
        S: Into<Str<'m>>,
    {
        match validate_arg0ns(namespace.into()) {
            Ok(namespace) => self.rule.arg0ns = Some(namespace),
            Err(e) => self.record(e),
        }

        self
    }

    /// Set whether the rule has `eavesdrop='true'`, which it doesn't by default.
    ///
    /// See [`MatchRule::eavesdrop`] for what that means.
    pub fn eavesdrop(mut self, eavesdrop: bool) -> Self {
        self.rule.eavesdrop = eavesdrop;

        self
    }

    /// Create a builder for `MatchRule`.
    pub(crate) fn new() -> Self {
        Self {
            rule: MatchRule {
                msg_type: None,
                sender: None,
                interface: None,
                member: None,
                path_spec: None,
                destination: None,
                args: Vec::with_capacity(MAX_ARGS as usize),
                path_args: Vec::with_capacity(MAX_ARGS as usize),
                arg_paths: Vec::new(),
                arg0ns: None,
                eavesdrop: false,
            },
            error: None,
        }
    }

    /// Record `error`, unless an earlier setter already recorded one.
    fn record(&mut self, error: Error) {
        if self.error.is_none() {
            self.error = Some(error);
        }
    }
}

/// How many arguments of a message a match rule can ask for, from the first one on. The D-Bus
/// specification sets this limit.
pub(crate) const MAX_ARGS: u8 = 64;

/// The index after the last one of `entries`, which are in the order of their indices.
fn next_index<T>(entries: &[(u8, T)]) -> u8 {
    entries.last().map_or(0, |(last, _)| last + 1)
}

/// Add `value` at `idx`, replacing the value already recorded at that index, if any.
fn insert_indexed<T>(entries: &mut Vec<(u8, T)>, idx: u8, value: T) {
    match entries.binary_search_by(|(i, _)| i.cmp(&idx)) {
        Ok(i) => entries[i] = (idx, value),
        Err(i) => entries.insert(i, (idx, value)),
    }
}

/// Check that `namespace` is a valid bus name or a valid element of a bus name.
pub(crate) fn validate_arg0ns(namespace: Str<'_>) -> Result<Str<'_>> {
    // Rules: https://dbus.freedesktop.org/doc/dbus-specification.html#message-protocol-names-bus
    // minus the requirement to have more than one element.

    if namespace.is_empty() || namespace.len() > 255 {
        return Err(Error::InvalidMatchRule);
    }

    let (is_unique, namespace_str) = match namespace.strip_prefix(':') {
        Some(s) => (true, s),
        None => (false, namespace.as_str()),
    };

    let valid_first_char = |s: &str| match s.chars().next() {
        None | Some('.') => false,
        Some('0'..='9') if !is_unique => false,
        _ => true,
    };

    if !valid_first_char(namespace_str)
        || !namespace_str.split('.').all(valid_first_char)
        || !namespace_str
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(Error::InvalidMatchRule);
    }

    Ok(namespace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OwnedObjectPath, names::OwnedBusName};
    use test_log::test;

    #[test]
    fn strings_are_converted() {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender("org.freedesktop.DBus")
            .interface("org.freedesktop.DBus.Properties")
            .member("PropertiesChanged")
            .path("/org/zbus")
            .destination(":1.11")
            .add_arg("org.zbus")
            .add_path_arg("/org/zbus/Arg")
            .arg0ns("org.zbus")
            .build()
            .unwrap();

        assert_eq!(
            rule.to_string(),
            "type='signal',\
             sender='org.freedesktop.DBus',\
             interface='org.freedesktop.DBus.Properties',\
             member='PropertiesChanged',\
             destination=':1.11',\
             path='/org/zbus',\
             arg0='org.zbus',\
             arg0path='/org/zbus/Arg',\
             arg0namespace='org.zbus'",
        );
    }

    #[test]
    fn invalid_string_is_reported_by_build() {
        let err = MatchRule::builder()
            .sender("not a bus name")
            .member("Whatever")
            .build()
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            BusName::try_from("not a bus name").unwrap_err().to_string(),
        );
    }

    #[test]
    fn typed_values_need_no_error_handling() {
        let sender = BusName::try_from("org.zbus.Sender").unwrap();
        let path = ObjectPath::try_from("/org/zbus").unwrap();
        let rule = MatchRule::builder()
            .sender(&sender)
            .path(path.clone())
            .build()
            .unwrap();

        assert_eq!(rule.sender(), Some(&sender));
        assert_eq!(rule.path_spec(), Some(&PathSpec::Path(path)));

        let rule = MatchRule::builder()
            .sender(OwnedBusName::from(sender.clone()))
            .build()
            .unwrap();

        assert_eq!(rule.sender(), Some(&sender));
    }

    #[test]
    fn path_arguments_are_any_strings_or_object_paths() {
        let path = ObjectPath::try_from("/org/zbus").unwrap();
        let owned = OwnedObjectPath::from(path.clone());
        let rule = MatchRule::builder()
            .add_path_arg("/org/zbus/")
            .add_path_arg(String::from("not a path"))
            .add_path_arg(&path)
            .add_path_arg(path)
            .add_path_arg(&owned)
            .add_path_arg(owned.clone())
            .build()
            .unwrap();
        let paths: Vec<_> = rule.path_args().iter().map(|(_, path)| &**path).collect();

        assert_eq!(paths[..2], ["/org/zbus/", "not a path"]);
        assert_eq!(paths[2..], ["/org/zbus"; 4]);
    }

    #[test]
    #[allow(deprecated)]
    fn arg_path_only_deals_with_valid_object_paths() {
        let rule = MatchRule::builder()
            .add_arg_path("/a")
            .add_path_arg("/b/")
            .add_arg_path("/c")
            .arg_path(4, "/d")
            .add_path_arg("/e/")
            .add_arg_path("/f")
            .build()
            .unwrap();
        let paths = |rule: &MatchRule<'_>| -> Vec<_> {
            let paths = rule.arg_paths().iter();
            paths.map(|(i, path)| (*i, path.to_string())).collect()
        };
        let expected = [(0, "/a"), (2, "/c"), (4, "/d"), (6, "/f")];
        let expected = expected.map(|(i, path)| (i, path.to_string()));

        assert_eq!(
            rule.to_string(),
            "arg0path='/a',arg1path='/b/',arg2path='/c',arg4path='/d',arg5path='/e/',arg6path='/f'",
        );
        assert_eq!(paths(&rule), expected);
        assert_eq!(paths(&rule.to_owned()), expected);
        assert_eq!(paths(&rule.clone().into_owned()), expected);

        // A later call for the same argument replaces the path, valid or not.
        let rule = MatchRule::builder()
            .arg_path(0, "/a")
            .path_arg(0, "/a/")
            .build()
            .unwrap();
        assert_eq!(rule, MatchRule::try_from("arg0path='/a/'").unwrap());
        assert_eq!(paths(&rule), []);
        let rule = MatchRule::builder()
            .path_arg(0, "/a/")
            .arg_path(0, "/a")
            .build()
            .unwrap();
        assert_eq!(rule, MatchRule::try_from("arg0path='/a'").unwrap());
        assert_eq!(paths(&rule), [(0, "/a".to_string())]);

        let err = MatchRule::builder().arg_path(0, "/a/").build().unwrap_err();
        assert_eq!(err, Error::InvalidObjectPath);
        // The index is checked first, and 63 is the last one.
        for builder in [
            MatchRule::builder().arg_path(64, "/a"),
            MatchRule::builder().arg_path(64, "/a/"),
            MatchRule::builder().path_arg(63, "/a/").add_arg_path("/b"),
        ] {
            assert_eq!(builder.build().unwrap_err(), Error::InvalidMatchRule);
        }
    }

    #[test]
    fn an_appended_argument_comes_after_the_last_one() {
        let rule = MatchRule::builder()
            .arg(1, "a")
            .add_arg("b")
            .path_arg(4, "/a/")
            .add_path_arg("/b/")
            .build()
            .unwrap();

        assert_eq!(
            rule.to_string(),
            "arg1='a',arg2='b',arg4path='/a/',arg5path='/b/'",
        );

        // No index comes after 63.
        for builder in [
            MatchRule::builder().arg(63, "a").add_arg("b"),
            MatchRule::builder().path_arg(63, "/a/").add_path_arg("/b/"),
        ] {
            assert_eq!(builder.build().unwrap_err(), Error::InvalidMatchRule);
        }
    }

    #[test]
    fn a_later_valid_call_keeps_the_first_error() {
        // Setting the field again, even to a valid value, doesn't clear the error it recorded.
        let err = MatchRule::builder()
            .path("bad")
            .path("/good")
            .build()
            .unwrap_err();

        assert_eq!(err, ObjectPath::try_from("bad").unwrap_err());

        let mut builder = MatchRule::builder();
        for i in 0..MAX_ARGS {
            builder = builder.add_arg(i.to_string());
        }

        // The 65th argument doesn't fit and the later valid argument doesn't undo that.
        let err = builder
            .add_arg("one too many")
            .arg(0, "replaced")
            .build()
            .unwrap_err();

        assert_eq!(err, Error::InvalidMatchRule);
    }
}
