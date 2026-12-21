//! Bus configuration files: the XML that configures a D-Bus bus.
//!
//! A bus, such as dbus-daemon, reads its configuration from XML files, such as `system.conf` and
//! `session.conf`, whose `<busconfig>` root element says what the bus listens on, how its clients
//! authenticate, where the files of the services that it starts are, its limits, and the policy
//! that it applies to its clients. [`BusConfig`] is such a file, parsed: the elements of its root,
//! in the order of the file, each with what it holds, typed where the bus reads a type. The
//! elements, and what they mean, are those of [dbus-daemon(1)].
//!
//! [`BusConfig`] parses one file. The bus expands its includes, the files that its `<include>` and
//! `<includedir>` elements name, and validates the configuration that results: dbus-daemon, for
//! one, wants a `<listen>` element in it, which a file of policies alone needn't have. The names of
//! users and groups stand as they are written, whether the system knows them or not.
//!
//! Within the file, the parser does as [dbus-broker] does, which reads the files of dbus-daemon
//! more leniently than dbus-daemon: XML that is malformed is an error, but whatever else is wrong
//! is ignored, and logged as a warning that says where it is, through [`tracing`] where the
//! `tracing` feature is on. That is an element that it doesn't know, or doesn't take where it
//! stands, along with its content; an attribute that it doesn't know, or whose value it doesn't
//! take; text in an element that takes none; and an element that lacks what it needs, such as a
//! `<policy>` that doesn't say whom it applies to, or a rule whose attributes don't go together. An
//! element of text may be empty.
//!
//! The syntax is dbus-daemon's, some of which dbus-broker lacks: `*` as the type of a message
//! (`send_type` and `receive_type`), which matches a message of any type,
//! `send_destination_prefix`, and `<allow_anonymous/>`. This parser takes them, as dbus-daemon
//! does, so `<allow send_type="*"/>` is a send rule here. dbus-broker ignores them, and drops a
//! rule that is left without an attribute that says what it applies to, such as that one, or
//! `<allow send_type="*" log="true"/>`.
//!
//! The XML is read as this crate reads introspection XML, which ignores the declarations of the
//! document type declaration (the DTD), where the buses apply them: a reference to an entity that
//! the DTD defines is an error, as the only references are those of the five entities that XML
//! predefines, such as `&amp;`, and character references, such as `&#65;`, and an attribute that
//! the DTD gives a default value has none where an element leaves it out. Otherwise, the XML is
//! read more leniently than the buses read it, which reject what XML does: the XML declaration,
//! the document type declaration, comments and processing instructions are skipped unchecked,
//! wherever they stand, characters that XML leaves out are taken as they stand, a `<` may stand in
//! the value of an attribute, and whitespace outside the root element may be written as references
//! and CDATA sections.
//!
//! ```
//! use zbus_xml::bus_config::{Access, BusConfig, Element, MessageType, RuleKind};
//!
//! let config = BusConfig::try_from(
//!     r#"<busconfig>
//!          <type>session</type>
//!          <listen>unix:tmpdir=/tmp</listen>
//!          <servicedirs>/usr/share/dbus-1/services</servicedirs>
//!          <policy context="default">
//!            <allow send_destination="*" eavesdrop="true"/>
//!            <deny send_type="method_call" send_interface="org.example.Secret"/>
//!          </policy>
//!        </busconfig>"#,
//! )?;
//! // `<servicedirs>`, which isn't an element of a configuration, is ignored, with a warning.
//! let [Element::Type(ty), Element::Listen(listen), Element::Policy(policy)] = config.elements()
//! else {
//!     panic!("three elements");
//! };
//! assert_eq!(ty.name(), "session");
//! assert_eq!(listen.address(), "unix:tmpdir=/tmp");
//! let [_, deny] = policy.rules() else {
//!     panic!("two rules");
//! };
//! assert_eq!(deny.access(), Access::Deny);
//! let RuleKind::Send(send) = deny.kind() else {
//!     panic!("a rule about sending");
//! };
//! assert_eq!(send.message_type(), Some(MessageType::MethodCall));
//! assert_eq!(send.interface(), Some("org.example.Secret"));
//! # Ok::<_, zbus_xml::Error>(())
//! ```
//!
//! [dbus-daemon(1)]: https://dbus.freedesktop.org/doc/dbus-daemon.1.html#configuration_file
//! [dbus-broker]: https://github.com/bus1/dbus-broker
//! [`tracing`]: https://docs.rs/tracing

use std::io::Read;

use zbus::Str;

use crate::Result;

mod parser;

/// A bus configuration file: the elements of its `<busconfig>` root element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusConfig<'a> {
    elements: Vec<Element<'a>>,
}

impl<'a> BusConfig<'a> {
    /// Parse the configuration file that `reader` reads.
    ///
    /// The whole reader is buffered into memory before parsing, so the returned configuration
    /// owns its data and is not tied to the reader's lifetime. For a zero-copy parse that borrows
    /// from a file already in memory, parse it with `BusConfig::try_from(&str)` instead.
    ///
    /// Note that `reader` is consumed until end-of-stream before parsing, so this must not be
    /// used with a reader that stays open past the end of the file (e.g. a socket).
    pub fn from_reader<R: Read>(mut reader: R) -> Result<BusConfig<'static>> {
        let mut text = String::new();
        reader.read_to_string(&mut text)?;

        Ok(parser::parse(&text)?.into_owned())
    }

    /// The elements of the root element, in the order of the file.
    ///
    /// A root element other than `<busconfig>` is ignored, as dbus-broker ignores it, so that the
    /// file has no elements.
    pub fn elements(&self) -> &[Element<'a>] {
        &self.elements
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> BusConfig<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned configuration, copying the strings it borrows.
    pub fn into_owned(self) -> BusConfig<'static> {
        BusConfig {
            elements: self.elements.into_iter().map(Element::into_owned).collect(),
        }
    }
}

impl<'a> TryFrom<&'a str> for BusConfig<'a> {
    type Error = crate::Error;

    /// Parse the configuration file `text`, borrowing from it where possible.
    ///
    /// The returned configuration borrows the text of elements and the values of attributes from
    /// `text`, so it cannot outlive it. Call [`BusConfig::into_owned`] to detach it from `text`
    /// and keep it around for longer.
    fn try_from(text: &'a str) -> Result<BusConfig<'a>> {
        parser::parse(text)
    }
}

/// An element of `<busconfig>`.
///
/// The text of an element is taken as it stands, untrimmed, with its references resolved and its
/// line ends folded to `\n`, and may be empty.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Element<'a> {
    /// `<user>`: the user that the bus runs as.
    User(User<'a>),
    /// `<type>`: the well-known type of the bus.
    Type(Type<'a>),
    /// `<fork/>`: the bus runs in the background.
    Fork(Fork),
    /// `<keep_umask/>`: the bus keeps its umask when it forks.
    KeepUmask(KeepUmask),
    /// `<listen>`: an address that the bus listens on.
    Listen(Listen<'a>),
    /// `<pidfile>`: the file that the bus writes its process ID to.
    Pidfile(Pidfile<'a>),
    /// `<auth>`: an authentication mechanism that the bus allows.
    Auth(Auth<'a>),
    /// `<includedir>`: a directory whose `.conf` files the configuration includes.
    Includedir(Includedir<'a>),
    /// `<standard_session_servicedirs/>`: the directories of the services of a session bus.
    StandardSessionServicedirs(StandardSessionServicedirs),
    /// `<standard_system_servicedirs/>`: the directories of the services of a system bus.
    StandardSystemServicedirs(StandardSystemServicedirs),
    /// `<servicedir>`: a directory of the files of the services that the bus starts.
    Servicedir(Servicedir<'a>),
    /// `<servicehelper>`: the program that starts the services of a system bus.
    Servicehelper(Servicehelper<'a>),
    /// `<include>`: a configuration file that the configuration includes.
    Include(Include<'a>),
    /// `<policy>`: rules that say what clients may do.
    Policy(Policy<'a>),
    /// `<limit>`: a limit on the resources that the bus or its clients use.
    Limit(Limit),
    /// `<selinux>`: the SELinux contexts of names.
    Selinux(Selinux<'a>),
    /// `<apparmor>`: whether the bus applies AppArmor's policy.
    Apparmor(Apparmor),
    /// `<syslog/>`: the bus logs to the system log.
    Syslog(Syslog),
    /// `<allow_anonymous/>`: clients that authenticate with the `ANONYMOUS` mechanism may connect.
    AllowAnonymous(AllowAnonymous),
}

impl Element<'_> {
    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> Element<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned element, copying the strings it borrows.
    pub fn into_owned(self) -> Element<'static> {
        match self {
            Element::User(user) => Element::User(user.into_owned()),
            Element::Type(ty) => Element::Type(ty.into_owned()),
            Element::Fork(fork) => Element::Fork(fork),
            Element::KeepUmask(keep_umask) => Element::KeepUmask(keep_umask),
            Element::Listen(listen) => Element::Listen(listen.into_owned()),
            Element::Pidfile(pidfile) => Element::Pidfile(pidfile.into_owned()),
            Element::Auth(auth) => Element::Auth(auth.into_owned()),
            Element::Includedir(includedir) => Element::Includedir(includedir.into_owned()),
            Element::StandardSessionServicedirs(dirs) => Element::StandardSessionServicedirs(dirs),
            Element::StandardSystemServicedirs(dirs) => Element::StandardSystemServicedirs(dirs),
            Element::Servicedir(servicedir) => Element::Servicedir(servicedir.into_owned()),
            Element::Servicehelper(helper) => Element::Servicehelper(helper.into_owned()),
            Element::Include(include) => Element::Include(include.into_owned()),
            Element::Policy(policy) => Element::Policy(policy.into_owned()),
            Element::Limit(limit) => Element::Limit(limit),
            Element::Selinux(selinux) => Element::Selinux(selinux.into_owned()),
            Element::Apparmor(apparmor) => Element::Apparmor(apparmor),
            Element::Syslog(syslog) => Element::Syslog(syslog),
            Element::AllowAnonymous(allow) => Element::AllowAnonymous(allow),
        }
    }
}

/// A `<user>`: the user that the bus runs as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User<'a> {
    name: Str<'a>,
}

impl User<'_> {
    /// The user, by name or ID, such as `messagebus`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> User<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned element, copying the string it borrows.
    pub fn into_owned(self) -> User<'static> {
        User {
            name: self.name.into_owned(),
        }
    }
}

/// A `<type>`: the well-known type of the bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Type<'a> {
    name: Str<'a>,
}

impl Type<'_> {
    /// The name of the type, such as `session` or `system`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> Type<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned element, copying the string it borrows.
    pub fn into_owned(self) -> Type<'static> {
        Type {
            name: self.name.into_owned(),
        }
    }
}

/// A `<fork/>`: the bus runs in the background.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Fork {}

/// A `<keep_umask/>`: the bus keeps its umask when it forks.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeepUmask {}

/// A `<listen>`: an address that the bus listens on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listen<'a> {
    address: Str<'a>,
}

impl Listen<'_> {
    /// The address, such as `unix:path=/run/dbus/system_bus_socket`.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> Listen<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned element, copying the string it borrows.
    pub fn into_owned(self) -> Listen<'static> {
        Listen {
            address: self.address.into_owned(),
        }
    }
}

/// A `<pidfile>`: the file that the bus writes its process ID to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pidfile<'a> {
    path: Str<'a>,
}

impl Pidfile<'_> {
    /// The path of the file.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> Pidfile<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned element, copying the string it borrows.
    pub fn into_owned(self) -> Pidfile<'static> {
        Pidfile {
            path: self.path.into_owned(),
        }
    }
}

/// An `<auth>`: an authentication mechanism that the bus allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Auth<'a> {
    mechanism: Str<'a>,
}

impl Auth<'_> {
    /// The name of the mechanism, such as `EXTERNAL`.
    pub fn mechanism(&self) -> &str {
        &self.mechanism
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> Auth<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned element, copying the string it borrows.
    pub fn into_owned(self) -> Auth<'static> {
        Auth {
            mechanism: self.mechanism.into_owned(),
        }
    }
}

/// An `<includedir>`: a directory whose `.conf` files the configuration includes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Includedir<'a> {
    path: Str<'a>,
}

impl Includedir<'_> {
    /// The path of the directory, which is relative to the directory of the including file,
    /// unless it is absolute.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> Includedir<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned element, copying the string it borrows.
    pub fn into_owned(self) -> Includedir<'static> {
        Includedir {
            path: self.path.into_owned(),
        }
    }
}

/// A `<standard_session_servicedirs/>`: the directories of the services of a session bus.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StandardSessionServicedirs {}

/// A `<standard_system_servicedirs/>`: the directories of the services of a system bus.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StandardSystemServicedirs {}

/// A `<servicedir>`: a directory of the files of the services that the bus starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Servicedir<'a> {
    path: Str<'a>,
}

impl Servicedir<'_> {
    /// The path of the directory.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> Servicedir<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned element, copying the string it borrows.
    pub fn into_owned(self) -> Servicedir<'static> {
        Servicedir {
            path: self.path.into_owned(),
        }
    }
}

/// A `<servicehelper>`: the program that starts the services of a system bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Servicehelper<'a> {
    path: Str<'a>,
}

impl Servicehelper<'_> {
    /// The path of the program.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> Servicehelper<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned element, copying the string it borrows.
    pub fn into_owned(self) -> Servicehelper<'static> {
        Servicehelper {
            path: self.path.into_owned(),
        }
    }
}

/// An `<include>`: a configuration file that the configuration includes, in place of the element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Include<'a> {
    path: Str<'a>,
    ignore_missing: bool,
    if_selinux_enabled: bool,
    selinux_root_relative: bool,
}

impl Include<'_> {
    /// The path of the file, as written. A relative path is relative to the directory of the
    /// including file, or, where [`Self::selinux_root_relative`] is `true`, to that of SELinux's
    /// policy.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Whether a missing file is left out, rather than an error (`ignore_missing="yes"`).
    pub fn ignore_missing(&self) -> bool {
        self.ignore_missing
    }

    /// Whether the file is included only where SELinux is enabled (`if_selinux_enabled="yes"`).
    pub fn if_selinux_enabled(&self) -> bool {
        self.if_selinux_enabled
    }

    /// Whether the path is relative to the directory of SELinux's policy, rather than to that of
    /// the including file (`selinux_root_relative="yes"`).
    pub fn selinux_root_relative(&self) -> bool {
        self.selinux_root_relative
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> Include<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned element, copying the strings it borrows.
    pub fn into_owned(self) -> Include<'static> {
        Include {
            path: self.path.into_owned(),
            ignore_missing: self.ignore_missing,
            if_selinux_enabled: self.if_selinux_enabled,
            selinux_root_relative: self.selinux_root_relative,
        }
    }
}

/// A `<policy>`: rules that say what clients may do, and the clients that they apply to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy<'a> {
    context: PolicyContext<'a>,
    rules: Vec<Rule<'a>>,
}

impl<'a> Policy<'a> {
    /// The clients that the rules apply to.
    pub fn context(&self) -> &PolicyContext<'a> {
        &self.context
    }

    /// The rules, in the order of the file.
    pub fn rules(&self) -> &[Rule<'a>] {
        &self.rules
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> Policy<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned policy, copying the strings it borrows.
    pub fn into_owned(self) -> Policy<'static> {
        Policy {
            context: self.context.into_owned(),
            rules: self.rules.into_iter().map(Rule::into_owned).collect(),
        }
    }
}

/// The clients that a [`Policy`] applies to, as its attribute says.
///
/// Where a policy has several of these attributes, the last one counts, as in dbus-broker, and
/// the others are ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PolicyContext<'a> {
    /// Every client, unless a policy of its user, its group or the console says otherwise
    /// (`context="default"`).
    Default,
    /// Every client, whatever the other policies say (`context="mandatory"`).
    Mandatory,
    /// The clients of a user, by name or ID (`user`).
    User(Str<'a>),
    /// The clients of a group, by name or ID (`group`).
    Group(Str<'a>),
    /// The clients at the console, or those elsewhere (`at_console="true"` or `"false"`).
    AtConsole(bool),
}

impl PolicyContext<'_> {
    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> PolicyContext<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned context, copying the strings it borrows.
    pub fn into_owned(self) -> PolicyContext<'static> {
        match self {
            PolicyContext::Default => PolicyContext::Default,
            PolicyContext::Mandatory => PolicyContext::Mandatory,
            PolicyContext::User(user) => PolicyContext::User(user.into_owned()),
            PolicyContext::Group(group) => PolicyContext::Group(group.into_owned()),
            PolicyContext::AtConsole(at_console) => PolicyContext::AtConsole(at_console),
        }
    }
}

/// A rule of a [`Policy`]: an `<allow>` or a `<deny>`.
///
/// Names stand as they are written. A name of `*` matches any name, but in a prefix
/// (`own_prefix` and `send_destination_prefix`), where it is a name like any other.
///
/// A `user` or a `group` rule in the policy of a user or of a group is left to the bus, which
/// may ignore it, as dbus-broker does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule<'a> {
    access: Access,
    kind: RuleKind<'a>,
}

impl<'a> Rule<'a> {
    /// Whether the rule allows what it matches, or denies it.
    pub fn access(&self) -> Access {
        self.access
    }

    /// What the rule matches.
    pub fn kind(&self) -> &RuleKind<'a> {
        &self.kind
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> Rule<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned rule, copying the strings it borrows.
    pub fn into_owned(self) -> Rule<'static> {
        Rule {
            access: self.access,
            kind: self.kind.into_owned(),
        }
    }
}

/// Whether a [`Rule`] allows what it matches (`<allow>`), or denies it (`<deny>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// `<allow>`.
    Allow,
    /// `<deny>`.
    Deny,
}

/// What a [`Rule`] matches, as its attributes say.
///
/// As in dbus-broker, `user` or `group` make a rule about connecting, or else `own` or
/// `own_prefix` one about owning names, or else a `send_*` attribute one about sending messages,
/// or else a `receive_*` attribute or `eavesdrop` one about receiving them. A rule that has
/// attributes of another of these kinds too, such as `own` and `send_destination`, or both `user`
/// and `group`, is ignored, as is one without any. `eavesdrop`, `min_fds` and `max_fds` go with any
/// rule, but count for a rule about messages alone, and `log` for one about sending them alone.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RuleKind<'a> {
    /// Messages that clients send (the `send_*` attributes).
    Send(SendRule<'a>),
    /// Messages that clients receive (the `receive_*` attributes, or `eavesdrop` without any
    /// `send_*` one).
    Receive(ReceiveRule<'a>),
    /// Owning a name (`own`).
    Own(Str<'a>),
    /// Owning a name that is the prefix, or that starts with it and a `.` (`own_prefix`).
    OwnPrefix(Str<'a>),
    /// Connecting as a user, by name or ID (`user`).
    User(Str<'a>),
    /// Connecting as a member of a group, by name or ID (`group`).
    Group(Str<'a>),
}

impl RuleKind<'_> {
    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> RuleKind<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned kind of rule, copying the strings it borrows.
    pub fn into_owned(self) -> RuleKind<'static> {
        match self {
            RuleKind::Send(send) => RuleKind::Send(send.into_owned()),
            RuleKind::Receive(receive) => RuleKind::Receive(receive.into_owned()),
            RuleKind::Own(name) => RuleKind::Own(name.into_owned()),
            RuleKind::OwnPrefix(prefix) => RuleKind::OwnPrefix(prefix.into_owned()),
            RuleKind::User(user) => RuleKind::User(user.into_owned()),
            RuleKind::Group(group) => RuleKind::Group(group.into_owned()),
        }
    }
}

/// A [`Rule`] about the messages that clients send: its attributes, each `None` where the rule
/// leaves it out, but for `log`, which is `false` then.
///
/// A message matches the rule where it matches each of its attributes, as [dbus-daemon(1)] has
/// them: most of them are compared with a field of the message, where `*` matches any message.
///
/// [dbus-daemon(1)]: https://dbus.freedesktop.org/doc/dbus-daemon.1.html#configuration_file
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendRule<'a> {
    interface: Option<Str<'a>>,
    member: Option<Str<'a>>,
    error: Option<Str<'a>>,
    destination: Option<Str<'a>>,
    destination_prefix: Option<Str<'a>>,
    path: Option<Str<'a>>,
    message_type: Option<MessageType>,
    requested_reply: Option<bool>,
    broadcast: Option<bool>,
    eavesdrop: Option<bool>,
    min_fds: Option<u64>,
    max_fds: Option<u64>,
    log: bool,
}

impl SendRule<'_> {
    /// The interface of the message (`send_interface`).
    pub fn interface(&self) -> Option<&str> {
        self.interface.as_deref()
    }

    /// The member of the message (`send_member`).
    pub fn member(&self) -> Option<&str> {
        self.member.as_deref()
    }

    /// The name of the error that the message is (`send_error`).
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// A name that the receiver of the message owns (`send_destination`).
    pub fn destination(&self) -> Option<&str> {
        self.destination.as_deref()
    }

    /// A prefix of a name that the receiver of the message owns, which is the name or followed by
    /// a `.` in it (`send_destination_prefix`).
    pub fn destination_prefix(&self) -> Option<&str> {
        self.destination_prefix.as_deref()
    }

    /// The path of the object of the message (`send_path`).
    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    /// The type of the message (`send_type`).
    pub fn message_type(&self) -> Option<MessageType> {
        self.message_type
    }

    /// The value of `send_requested_reply`, if the rule has the attribute.
    ///
    /// Its meaning, and its default, depend on whether the rule allows or denies, as
    /// [dbus-daemon(1)] describes, and it applies to replies alone (method returns and errors).
    /// An `<allow>` matches requested replies alone, unless the attribute is `false`, or the rule
    /// has `eavesdrop="true"`, when it matches any reply. A `<deny>` matches unrequested replies
    /// alone, unless the attribute is `true`, when it matches any reply.
    ///
    /// [dbus-daemon(1)]: https://dbus.freedesktop.org/doc/dbus-daemon.1.html#configuration_file
    pub fn requested_reply(&self) -> Option<bool> {
        self.requested_reply
    }

    /// The value of `send_broadcast`, if the rule has the attribute.
    ///
    /// `true` matches the signals that have no destination, which any number of clients may
    /// receive, and `false` the messages that have one, as [dbus-daemon(1)] describes. Neither is
    /// what `send_destination="*"` matches: any message, with a destination or without.
    ///
    /// [dbus-daemon(1)]: https://dbus.freedesktop.org/doc/dbus-daemon.1.html#configuration_file
    pub fn broadcast(&self) -> Option<bool> {
        self.broadcast
    }

    /// The value of `eavesdrop`, if the rule has the attribute.
    ///
    /// dbus-daemon reads it in a send rule for replies alone: an `<allow>` with
    /// `eavesdrop="true"` matches a reply that wasn't requested too, whatever
    /// `send_requested_reply` says. Otherwise, a send rule applies alike to a message on its way
    /// to its recipient and to one on its way to an eavesdropper: the receive rules tell them
    /// apart ([`ReceiveRule::eavesdrop`]).
    pub fn eavesdrop(&self) -> Option<bool> {
        self.eavesdrop
    }

    /// The fewest file descriptors that the message carries (`min_fds`, a decimal number).
    pub fn min_fds(&self) -> Option<u64> {
        self.min_fds
    }

    /// The most file descriptors that the message carries (`max_fds`, a decimal number).
    pub fn max_fds(&self) -> Option<u64> {
        self.max_fds
    }

    /// Whether the rule has `log="true"`, rather than `log="false"` or none.
    ///
    /// Where the last send rule that a message matches allows it and has `log="true"`,
    /// dbus-daemon logs the message as one that it would reject, and goes on checking it,
    /// against the receive rules of its recipient and the limits of its queue. The attribute has
    /// no say in whether a message that the bus denies is logged.
    pub fn log(&self) -> bool {
        self.log
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> SendRule<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned rule, copying the strings it borrows.
    pub fn into_owned(self) -> SendRule<'static> {
        SendRule {
            interface: self.interface.map(Str::into_owned),
            member: self.member.map(Str::into_owned),
            error: self.error.map(Str::into_owned),
            destination: self.destination.map(Str::into_owned),
            destination_prefix: self.destination_prefix.map(Str::into_owned),
            path: self.path.map(Str::into_owned),
            message_type: self.message_type,
            requested_reply: self.requested_reply,
            broadcast: self.broadcast,
            eavesdrop: self.eavesdrop,
            min_fds: self.min_fds,
            max_fds: self.max_fds,
            log: self.log,
        }
    }
}

/// A [`Rule`] about the messages that clients receive: its attributes, each `None` where the
/// rule leaves it out.
///
/// A message matches the rule where it matches each of its attributes, as [dbus-daemon(1)] has
/// them: most of them are compared with a field of the message, where `*` matches any message.
///
/// [dbus-daemon(1)]: https://dbus.freedesktop.org/doc/dbus-daemon.1.html#configuration_file
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiveRule<'a> {
    interface: Option<Str<'a>>,
    member: Option<Str<'a>>,
    error: Option<Str<'a>>,
    sender: Option<Str<'a>>,
    path: Option<Str<'a>>,
    message_type: Option<MessageType>,
    requested_reply: Option<bool>,
    eavesdrop: Option<bool>,
    min_fds: Option<u64>,
    max_fds: Option<u64>,
}

impl ReceiveRule<'_> {
    /// The interface of the message (`receive_interface`).
    pub fn interface(&self) -> Option<&str> {
        self.interface.as_deref()
    }

    /// The member of the message (`receive_member`).
    pub fn member(&self) -> Option<&str> {
        self.member.as_deref()
    }

    /// The name of the error that the message is (`receive_error`).
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// A name that the sender of the message owns (`receive_sender`).
    pub fn sender(&self) -> Option<&str> {
        self.sender.as_deref()
    }

    /// The path of the object of the message (`receive_path`).
    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    /// The type of the message (`receive_type`).
    pub fn message_type(&self) -> Option<MessageType> {
        self.message_type
    }

    /// The value of `receive_requested_reply`, if the rule has the attribute.
    ///
    /// Its meaning, and its default, depend on whether the rule allows or denies, as
    /// [dbus-daemon(1)] describes, and it applies to replies alone (method returns and errors).
    /// An `<allow>` matches requested replies alone, unless the attribute is `false`, or the rule
    /// has `eavesdrop="true"`, when it matches any reply. A `<deny>` matches unrequested replies
    /// alone, unless the attribute is `true`, when it matches any reply.
    ///
    /// [dbus-daemon(1)]: https://dbus.freedesktop.org/doc/dbus-daemon.1.html#configuration_file
    pub fn requested_reply(&self) -> Option<bool> {
        self.requested_reply
    }

    /// The value of `eavesdrop`, if the rule has the attribute.
    ///
    /// Its meaning, and its default, depend on whether the rule allows or denies, as
    /// [dbus-daemon(1)] describes. An `<allow>` matches a message on its way to its recipient
    /// alone, unless the attribute is `true`, when it matches one on its way to an eavesdropper
    /// too, and a reply that wasn't requested, whatever `receive_requested_reply` says. A
    /// `<deny>` matches both, unless the attribute is `true`, when it matches one on its way to
    /// an eavesdropper alone.
    ///
    /// [dbus-daemon(1)]: https://dbus.freedesktop.org/doc/dbus-daemon.1.html#configuration_file
    pub fn eavesdrop(&self) -> Option<bool> {
        self.eavesdrop
    }

    /// The fewest file descriptors that the message carries (`min_fds`, a decimal number).
    pub fn min_fds(&self) -> Option<u64> {
        self.min_fds
    }

    /// The most file descriptors that the message carries (`max_fds`, a decimal number).
    pub fn max_fds(&self) -> Option<u64> {
        self.max_fds
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> ReceiveRule<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned rule, copying the strings it borrows.
    pub fn into_owned(self) -> ReceiveRule<'static> {
        ReceiveRule {
            interface: self.interface.map(Str::into_owned),
            member: self.member.map(Str::into_owned),
            error: self.error.map(Str::into_owned),
            sender: self.sender.map(Str::into_owned),
            path: self.path.map(Str::into_owned),
            message_type: self.message_type,
            requested_reply: self.requested_reply,
            eavesdrop: self.eavesdrop,
            min_fds: self.min_fds,
            max_fds: self.max_fds,
        }
    }
}

/// The type of a message that a [`SendRule`] or a [`ReceiveRule`] matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MessageType {
    /// Any type (`*`).
    Any,
    /// A method call (`method_call`).
    MethodCall,
    /// The reply to a method call (`method_return`).
    MethodReturn,
    /// A signal (`signal`).
    Signal,
    /// An error (`error`).
    Error,
}

/// A `<limit>`: a limit on the resources that the bus or its clients use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    name: LimitName,
    value: u64,
}

impl Limit {
    /// What the limit is on (`name`).
    pub fn name(&self) -> LimitName {
        self.name
    }

    /// The value, in the unit of the limit, such as bytes or milliseconds.
    ///
    /// The text of the element is a decimal number, which whitespace may surround, where
    /// dbus-broker takes it before the number alone. Where the text is no such number, or one that
    /// a `u64` doesn't hold, the limit is ignored.
    pub fn value(&self) -> u64 {
        self.value
    }
}

/// What a [`Limit`] is on, by its name: one of those that dbus-daemon and dbus-broker take, which
/// are those that dbus-daemon(1) lists, and four limits of containers, which it doesn't.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LimitName {
    /// `max_incoming_bytes`: the bytes of the messages that a client may have queued for the bus.
    MaxIncomingBytes,
    /// `max_incoming_unix_fds`: the file descriptors that a client may have queued for the bus.
    MaxIncomingUnixFds,
    /// `max_outgoing_bytes`: the bytes of the messages that the bus may have queued for a client.
    MaxOutgoingBytes,
    /// `max_outgoing_unix_fds`: the file descriptors that the bus may have queued for a client.
    MaxOutgoingUnixFds,
    /// `max_message_size`: the bytes of a message.
    MaxMessageSize,
    /// `max_message_unix_fds`: the file descriptors of a message.
    MaxMessageUnixFds,
    /// `service_start_timeout`: the milliseconds that a service may take to start.
    ServiceStartTimeout,
    /// `auth_timeout`: the milliseconds that a client may take to authenticate.
    AuthTimeout,
    /// `pending_fd_timeout`: the milliseconds that the file descriptors that a client has sent
    /// may wait at the bus for the rest of their message, before the bus disconnects the client.
    PendingFdTimeout,
    /// `reply_timeout`: the milliseconds that a call may wait for its reply.
    ReplyTimeout,
    /// `max_completed_connections`: the clients that have authenticated.
    MaxCompletedConnections,
    /// `max_incomplete_connections`: the clients that are authenticating.
    MaxIncompleteConnections,
    /// `max_connections_per_user`: the clients of a user.
    MaxConnectionsPerUser,
    /// `max_pending_service_starts`: the services that are starting.
    MaxPendingServiceStarts,
    /// `max_names_per_connection`: the names that a client owns.
    MaxNamesPerConnection,
    /// `max_match_rules_per_connection`: the match rules of a client.
    MaxMatchRulesPerConnection,
    /// `max_replies_per_connection`: the replies that a client waits for.
    MaxRepliesPerConnection,
    /// `max_containers`: the containers of the bus.
    MaxContainers,
    /// `max_containers_per_user`: the containers of a user.
    MaxContainersPerUser,
    /// `max_container_metadata_bytes`: the bytes of the metadata of a container.
    MaxContainerMetadataBytes,
    /// `max_connections_per_container`: the clients of a container.
    MaxConnectionsPerContainer,
}

/// A `<selinux>`: the SELinux contexts of names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selinux<'a> {
    associations: Vec<Associate<'a>>,
}

impl<'a> Selinux<'a> {
    /// The contexts of names, in the order of the file.
    pub fn associations(&self) -> &[Associate<'a>] {
        &self.associations
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> Selinux<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned element, copying the strings it borrows.
    pub fn into_owned(self) -> Selinux<'static> {
        Selinux {
            associations: self
                .associations
                .into_iter()
                .map(Associate::into_owned)
                .collect(),
        }
    }
}

/// An `<associate>` of a [`Selinux`]: the SELinux context of a name, which a client must be
/// allowed to acquire to own it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Associate<'a> {
    own: Str<'a>,
    context: Str<'a>,
}

impl Associate<'_> {
    /// The name (`own`).
    pub fn own(&self) -> &str {
        &self.own
    }

    /// The context (`context`).
    pub fn context(&self) -> &str {
        &self.context
    }

    /// Creates an owned clone of `self`.
    pub fn to_owned(&self) -> Associate<'static> {
        self.clone().into_owned()
    }

    /// Converts `self` into an owned element, copying the strings it borrows.
    pub fn into_owned(self) -> Associate<'static> {
        Associate {
            own: self.own.into_owned(),
            context: self.context.into_owned(),
        }
    }
}

/// An `<apparmor>`: whether the bus applies AppArmor's policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Apparmor {
    mode: Option<ApparmorMode>,
}

impl Apparmor {
    /// Whether the bus applies AppArmor's policy (`mode`).
    pub fn mode(&self) -> Option<ApparmorMode> {
        self.mode
    }
}

/// Whether the bus applies AppArmor's policy, as an [`Apparmor`] says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApparmorMode {
    /// The bus applies it, and fails to start where the system doesn't support AppArmor
    /// (`required`). dbus-daemon rejects this mode where it was built without AppArmor.
    Required,
    /// The bus applies it where the system supports AppArmor (`enabled`).
    Enabled,
    /// The bus doesn't apply it (`disabled`).
    Disabled,
}

/// A `<syslog/>`: the bus logs to the system log.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Syslog {}

/// An `<allow_anonymous/>`: clients that authenticate with the `ANONYMOUS` mechanism may connect.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AllowAnonymous {}
