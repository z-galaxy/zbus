//! The parser of bus configuration files, on the tokens of [`lexer`].
//!
//! A method of [`Parser`] for each element of the configuration says which attributes it takes
//! and what content, and builds its part of the [`BusConfig`] directly. As dbus-broker does, it
//! fails where the XML is malformed alone, and ignores whatever else is wrong, logging a warning
//! about it: an element that it doesn't take where it stands, along with its content, an attribute
//! that it doesn't know or whose value it doesn't take, text in an element that takes none, and an
//! element that lacks what it needs. Like dbus-broker, it takes the text of an element as all that
//! its character data and CDATA sections hold, around any child elements, which it ignores, so an
//! element that takes text may hold none, and one that takes none may still hold whitespace.

use std::{borrow::Cow, fmt, mem};

use winnow::{
    LocatingSlice,
    stream::{Location, Stream},
};
use zbus::Str;

use super::{
    Access, AllowAnonymous, Apparmor, ApparmorMode, Associate, Auth, BusConfig, Element, Fork,
    Include, Includedir, KeepUmask, Limit, LimitName, Listen, MessageType, Pidfile, Policy,
    PolicyContext, ReceiveRule, Rule, RuleKind, Selinux, SendRule, Servicedir, Servicehelper,
    StandardSessionServicedirs, StandardSystemServicedirs, Syslog, Type, User,
};
use crate::{
    Error, Result, XmlError,
    lexer::{self, Input, Tag, Token},
};

/// Parse the configuration file `text`.
pub(super) fn parse(text: &str) -> Result<BusConfig<'_>> {
    let mut parser = Parser {
        text,
        input: LocatingSlice::new(text),
    };
    let elements = parser.document()?;

    Ok(BusConfig { elements })
}

/// A parse of a configuration file.
struct Parser<'i> {
    /// The file.
    text: &'i str,
    /// What remains of the file.
    input: Input<'i>,
}

impl<'i> Parser<'i> {
    /// The elements of the root element of the document, which it reads through its end.
    fn document(&mut self) -> Result<Vec<Element<'i>>> {
        // A byte order mark may start the file, as it may any XML document.
        if self.input.starts_with('\u{feff}') {
            let _ = self.input.next_slice('\u{feff}'.len_utf8());
        }
        let root = loop {
            let piece = self.next()?;
            match piece.token {
                Token::StartTag(root) => break root,
                Token::EndTag(name) => {
                    let message = format!("unexpected `</{name}>` before the root element");

                    return Err(error_at(message, piece.offset));
                }
                Token::End => return Err(error_at("missing root element", piece.offset)),
                _ => outside_root(&piece, "before")?,
            }
        };
        let elements = if root.name == "busconfig" {
            self.busconfig(root)?
        } else {
            self.warn(
                &root,
                format_args!("unexpected root element `<{}>` ignored", root.name),
            );
            self.skip(root)?;

            Vec::new()
        };
        loop {
            let piece = self.next()?;
            match piece.token {
                Token::StartTag(tag) => {
                    let message =
                        format!("unexpected element `<{}>` after the root element", tag.name);

                    return Err(error_at(message, start(&tag)));
                }
                Token::EndTag(name) => {
                    let message = format!("unexpected `</{name}>` after the root element");

                    return Err(error_at(message, piece.offset));
                }
                Token::End => return Ok(elements),
                _ => outside_root(&piece, "after")?,
            }
        }
    }

    /// The elements of the `<busconfig>` whose start tag is `tag`, read through its end tag.
    fn busconfig(&mut self, tag: Tag<'i>) -> Result<Vec<Element<'i>>> {
        self.no_attributes(&tag);
        let mut elements = Vec::new();
        while let Some(content) = self.content(&tag)? {
            match content {
                Content::Text(text, piece) => self.no_text(&tag, &text, &piece),
                Content::Element(child) => elements.extend(self.element(&tag, child)?),
            }
        }

        Ok(elements)
    }

    /// The element of the `<busconfig>` of `busconfig` whose start tag is `tag`, read through its
    /// end tag, unless the parser ignores it.
    fn element(&mut self, busconfig: &Tag<'i>, tag: Tag<'i>) -> Result<Option<Element<'i>>> {
        let element = match tag.name {
            "user" => Element::User(User {
                name: self.text_element(&tag)?,
            }),
            "type" => Element::Type(Type {
                name: self.text_element(&tag)?,
            }),
            "fork" => self.empty_element(&tag, Element::Fork(Fork {}))?,
            "keep_umask" => self.empty_element(&tag, Element::KeepUmask(KeepUmask {}))?,
            "listen" => Element::Listen(Listen {
                address: self.text_element(&tag)?,
            }),
            "pidfile" => Element::Pidfile(Pidfile {
                path: self.text_element(&tag)?,
            }),
            "auth" => Element::Auth(Auth {
                mechanism: self.text_element(&tag)?,
            }),
            "includedir" => Element::Includedir(Includedir {
                path: self.text_element(&tag)?,
            }),
            "standard_session_servicedirs" => {
                let element = Element::StandardSessionServicedirs(StandardSessionServicedirs {});

                self.empty_element(&tag, element)?
            }
            "standard_system_servicedirs" => {
                let element = Element::StandardSystemServicedirs(StandardSystemServicedirs {});

                self.empty_element(&tag, element)?
            }
            "servicedir" => Element::Servicedir(Servicedir {
                path: self.text_element(&tag)?,
            }),
            "servicehelper" => Element::Servicehelper(Servicehelper {
                path: self.text_element(&tag)?,
            }),
            "include" => Element::Include(self.include(tag)?),
            "policy" => return Ok(self.policy(tag)?.map(Element::Policy)),
            "limit" => return Ok(self.limit(tag)?.map(Element::Limit)),
            "selinux" => Element::Selinux(self.selinux(tag)?),
            "apparmor" => Element::Apparmor(self.apparmor(tag)?),
            "syslog" => self.empty_element(&tag, Element::Syslog(Syslog {}))?,
            "allow_anonymous" => {
                self.empty_element(&tag, Element::AllowAnonymous(AllowAnonymous {}))?
            }
            _ => {
                self.ignore(busconfig, tag)?;

                return Ok(None);
            }
        };

        Ok(Some(element))
    }

    /// The `<include>` whose start tag is `tag`, read through its end tag.
    fn include(&mut self, mut tag: Tag<'i>) -> Result<Include<'i>> {
        let (mut ignore_missing, mut if_selinux_enabled, mut selinux_root_relative) =
            (false, false, false);
        for (name, value) in mem::take(&mut tag.attributes) {
            let option = match name {
                "ignore_missing" => &mut ignore_missing,
                "if_selinux_enabled" => &mut if_selinux_enabled,
                "selinux_root_relative" => &mut selinux_root_relative,
                _ => {
                    self.unknown_attribute(&tag, name);

                    continue;
                }
            };
            match &*value {
                "yes" => *option = true,
                "no" => *option = false,
                _ => self.invalid_value(&tag, name, &value, "`yes` or `no`"),
            }
        }
        let path = self.text(&tag)?;

        Ok(Include {
            path,
            ignore_missing,
            if_selinux_enabled,
            selinux_root_relative,
        })
    }

    /// The `<policy>` whose start tag is `tag`, read through its end tag, unless the parser
    /// ignores it.
    fn policy(&mut self, mut tag: Tag<'i>) -> Result<Option<Policy<'i>>> {
        let mut context: Option<(&str, PolicyContext<'i>)> = None;
        for (name, value) in mem::take(&mut tag.attributes) {
            let attribute_context = match name {
                "context" => match &*value {
                    "default" => PolicyContext::Default,
                    "mandatory" => PolicyContext::Mandatory,
                    _ => {
                        self.invalid_value(&tag, name, &value, "`default` or `mandatory`");

                        continue;
                    }
                },
                "user" => PolicyContext::User(Str::from(value)),
                "group" => PolicyContext::Group(Str::from(value)),
                "at_console" => match self.boolean(&tag, name, &value) {
                    Some(at_console) => PolicyContext::AtConsole(at_console),
                    None => continue,
                },
                _ => {
                    self.unknown_attribute(&tag, name);

                    continue;
                }
            };
            if let Some((other, _)) = context {
                self.warn(
                    &tag,
                    format_args!("attribute `{other}` on `<policy>` ignored: `{name}` replaces it"),
                );
            }
            context = Some((name, attribute_context));
        }
        let Some((_, context)) = context else {
            let reason = "missing attribute `context`, `user`, `group` or `at_console`";
            self.malformed(&tag, reason);
            self.skip(tag)?;

            return Ok(None);
        };
        let mut rules = Vec::new();
        while let Some(content) = self.content(&tag)? {
            match content {
                Content::Text(text, piece) => self.no_text(&tag, &text, &piece),
                Content::Element(child) => rules.extend(self.rule(&tag, child)?),
            }
        }

        Ok(Some(Policy { context, rules }))
    }

    /// The rule of the `<policy>` of `policy`, an `<allow>` or a `<deny>`, whose start tag is
    /// `tag`, read through its end tag, unless the parser ignores it.
    fn rule(&mut self, policy: &Tag<'i>, mut tag: Tag<'i>) -> Result<Option<Rule<'i>>> {
        let access = match tag.name {
            "allow" => Access::Allow,
            "deny" => Access::Deny,
            _ => {
                self.ignore(policy, tag)?;

                return Ok(None);
            }
        };
        let mut attributes = RuleAttributes::default();
        for (name, value) in mem::take(&mut tag.attributes) {
            attributes.set(self, &tag, name, value);
        }
        let kind = match attributes.kind() {
            Ok(kind) => kind,
            Err(reason) => {
                self.malformed(&tag, reason);
                self.skip(tag)?;

                return Ok(None);
            }
        };
        self.no_content(&tag)?;

        Ok(Some(Rule { access, kind }))
    }

    /// The `<limit>` whose start tag is `tag`, read through its end tag, unless the parser ignores
    /// it.
    fn limit(&mut self, mut tag: Tag<'i>) -> Result<Option<Limit>> {
        let mut name = None;
        for (attribute, value) in mem::take(&mut tag.attributes) {
            match attribute {
                "name" => name = Some(value),
                _ => self.unknown_attribute(&tag, attribute),
            }
        }
        let Some(name) = name else {
            self.malformed(&tag, "missing attribute `name`");
            self.skip(tag)?;

            return Ok(None);
        };
        let Some(known) = limit_name(&name) else {
            self.warn(
                &tag,
                format_args!("unknown limit `{}` ignored", name.escape_debug()),
            );
            self.skip(tag)?;

            return Ok(None);
        };
        let text = self.text(&tag)?;
        let Some(value) = number(&text) else {
            self.warn(
                &tag,
                format_args!(
                    "invalid value `{}` of `<limit name=\"{name}\">` ignored: expected a number \
                     from 0 to {}",
                    text.escape_debug(),
                    u64::MAX,
                ),
            );

            return Ok(None);
        };

        Ok(Some(Limit { name: known, value }))
    }

    /// The `<selinux>` whose start tag is `tag`, read through its end tag.
    fn selinux(&mut self, tag: Tag<'i>) -> Result<Selinux<'i>> {
        self.no_attributes(&tag);
        let mut associations = Vec::new();
        while let Some(content) = self.content(&tag)? {
            match content {
                Content::Text(text, piece) => self.no_text(&tag, &text, &piece),
                Content::Element(child) => associations.extend(self.associate(&tag, child)?),
            }
        }

        Ok(Selinux { associations })
    }

    /// The `<associate>` of the `<selinux>` of `selinux`, whose start tag is `tag`, read through
    /// its end tag, unless the parser ignores it.
    fn associate(&mut self, selinux: &Tag<'i>, mut tag: Tag<'i>) -> Result<Option<Associate<'i>>> {
        if tag.name != "associate" {
            self.ignore(selinux, tag)?;

            return Ok(None);
        }
        let (mut own, mut context) = (None, None);
        for (name, value) in mem::take(&mut tag.attributes) {
            match name {
                "own" => own = Some(value),
                "context" => context = Some(value),
                _ => self.unknown_attribute(&tag, name),
            }
        }
        let (Some(own), Some(context)) = (own, context) else {
            self.malformed(&tag, "missing attribute `own` or `context`");
            self.skip(tag)?;

            return Ok(None);
        };
        self.no_content(&tag)?;

        Ok(Some(Associate {
            own: Str::from(own),
            context: Str::from(context),
        }))
    }

    /// The `<apparmor>` whose start tag is `tag`, read through its end tag.
    fn apparmor(&mut self, mut tag: Tag<'i>) -> Result<Apparmor> {
        let mut mode = None;
        for (name, value) in mem::take(&mut tag.attributes) {
            if name != "mode" {
                self.unknown_attribute(&tag, name);

                continue;
            }
            match &*value {
                "required" => mode = Some(ApparmorMode::Required),
                "enabled" => mode = Some(ApparmorMode::Enabled),
                "disabled" => mode = Some(ApparmorMode::Disabled),
                _ => {
                    let expected = "`required`, `enabled` or `disabled`";
                    self.invalid_value(&tag, name, &value, expected);
                }
            }
        }
        self.no_content(&tag)?;

        Ok(Apparmor { mode })
    }

    /// The text of the element of `tag`, which takes no attributes, read through its end tag.
    fn text_element(&mut self, tag: &Tag<'i>) -> Result<Str<'i>> {
        self.no_attributes(tag);

        self.text(tag)
    }

    /// `element`, of `tag`, which takes no attributes and no content, read through its end tag.
    fn empty_element(&mut self, tag: &Tag<'i>, element: Element<'i>) -> Result<Element<'i>> {
        self.no_attributes(tag);
        self.no_content(tag)?;

        Ok(element)
    }

    /// Ignores the attributes of `tag`, whose element takes none.
    fn no_attributes(&mut self, tag: &Tag<'_>) {
        for (name, _) in &tag.attributes {
            self.unknown_attribute(tag, name);
        }
    }

    /// The text of the element of `tag`, read through its end tag: all that its character data
    /// and CDATA sections hold, around any child elements, which are ignored.
    fn text(&mut self, tag: &Tag<'i>) -> Result<Str<'i>> {
        let mut text = Cow::Borrowed("");
        while let Some(content) = self.content(tag)? {
            match content {
                Content::Text(more, _) if text.is_empty() => text = more,
                Content::Text(more, _) => text.to_mut().push_str(&more),
                Content::Element(child) => self.ignore(tag, child)?,
            }
        }

        Ok(Str::from(text))
    }

    /// Reads the content of the element of `tag`, which takes none, through its end tag, ignoring
    /// what isn't whitespace.
    fn no_content(&mut self, tag: &Tag<'i>) -> Result<()> {
        while let Some(content) = self.content(tag)? {
            match content {
                Content::Text(text, piece) => self.no_text(tag, &text, &piece),
                Content::Element(child) => self.ignore(tag, child)?,
            }
        }

        Ok(())
    }

    /// Ignores the element whose start tag is `child`, which the element of `parent` doesn't take,
    /// reading it through its end tag.
    fn ignore(&mut self, parent: &Tag<'_>, child: Tag<'i>) -> Result<()> {
        self.warn(
            &child,
            format_args!(
                "unexpected element `<{}>` in `<{}>` ignored",
                child.name, parent.name,
            ),
        );

        self.skip(child)
    }

    /// Reads the element of `tag` through its end tag, leaving out its content, which must still
    /// be well-formed, its text too, as anywhere in the file.
    ///
    /// It keeps the elements that are open on a vector, rather than calling itself for each, so
    /// that deep nesting can't exhaust the stack.
    fn skip(&mut self, tag: Tag<'i>) -> Result<()> {
        let mut open = vec![tag];
        while let Some(tag) = open.last() {
            match self.content(tag)? {
                Some(Content::Element(child)) => open.push(child),
                Some(Content::Text(..)) => (),
                None => {
                    let _ = open.pop();
                }
            }
        }

        Ok(())
    }

    /// The next piece of the content of the element of `tag`, or `None` once its end tag is read.
    /// Comments and processing instructions are skipped.
    fn content(&mut self, tag: &Tag<'i>) -> Result<Option<Content<'i>>> {
        if tag.self_closing {
            return Ok(None);
        }
        loop {
            let piece = self.next()?;
            let content = match piece.token {
                Token::Text => Content::Text(character_data(piece.raw, piece.offset)?, piece),
                Token::Cdata => Content::Text(cdata(piece.raw), piece),
                Token::Ignored => continue,
                Token::StartTag(child) => Content::Element(child),
                Token::EndTag(name) => {
                    if name != tag.name {
                        let message =
                            format!("unexpected `</{name}>` while parsing `<{}>`", tag.name);

                        return Err(error_at(message, piece.offset));
                    }

                    return Ok(None);
                }
                Token::End => {
                    let message = format!("missing `</{}>`", tag.name);

                    return Err(error_at(message, piece.offset));
                }
            };

            return Ok(Some(content));
        }
    }

    /// Ignores `text`, of the element of `tag`, which takes none, unless it is whitespace. `piece`
    /// of the document holds it.
    fn no_text(&self, tag: &Tag<'_>, text: &str, piece: &Piece<'_>) {
        if !is_blank(text) {
            self.warn_at(
                piece.past_whitespace(),
                format_args!("unexpected text in `<{}>` ignored", tag.name),
            );
        }
    }

    /// `value`, of the attribute `name` of `tag`, if it is `true` or `false`.
    fn boolean(&self, tag: &Tag<'_>, name: &str, value: &str) -> Option<bool> {
        match value {
            "true" => Some(true),
            "false" => Some(false),
            _ => {
                self.invalid_value(tag, name, value, "`true` or `false`");

                None
            }
        }
    }

    /// `value`, of the attribute `name` of `tag`, if it is the type of a message, or `*` for any.
    fn message_type(&self, tag: &Tag<'_>, name: &str, value: &str) -> Option<MessageType> {
        let message_type = match value {
            "*" => MessageType::Any,
            "method_call" => MessageType::MethodCall,
            "method_return" => MessageType::MethodReturn,
            "signal" => MessageType::Signal,
            "error" => MessageType::Error,
            _ => {
                let expected = "`method_call`, `method_return`, `signal`, `error` or `*`";
                self.invalid_value(tag, name, value, expected);

                return None;
            }
        };

        Some(message_type)
    }

    /// `value`, of the attribute `name` of `tag`, if it is a number of file descriptors, as
    /// [`number`] reads it.
    fn fds(&self, tag: &Tag<'_>, name: &str, value: &str) -> Option<u64> {
        let fds = number(value);
        if fds.is_none() {
            self.invalid_value(
                tag,
                name,
                value,
                format_args!("a number from 0 to {}", u64::MAX),
            );
        }

        fds
    }

    /// Ignores the attribute `name` of `tag`, which the element doesn't take.
    fn unknown_attribute(&self, tag: &Tag<'_>, name: &str) {
        self.warn(
            tag,
            format_args!("unexpected attribute `{name}` on `<{}>` ignored", tag.name),
        );
    }

    /// Ignores `value`, of the attribute `name` of `tag`, where the element takes `expected`.
    fn invalid_value(&self, tag: &Tag<'_>, name: &str, value: &str, expected: impl fmt::Display) {
        self.warn(
            tag,
            format_args!(
                "invalid value `{}` of `{name}` on `<{}>` ignored: expected {expected}",
                value.escape_debug(),
                tag.name,
            ),
        );
    }

    /// Ignores the element of `tag`, which lacks what it needs, as `reason` says.
    fn malformed(&self, tag: &Tag<'_>, reason: impl fmt::Display) {
        self.warn(
            tag,
            format_args!("malformed element `<{}>` ignored: {reason}", tag.name),
        );
    }

    /// Logs `message`, about what the parser ignores of the element of `tag`, at its `<`.
    fn warn(&self, tag: &Tag<'_>, message: impl fmt::Display) {
        self.warn_at(start(tag), message);
    }

    /// Logs `message`, about what the parser ignores at `offset` in the file, along with the line
    /// and the column of the offset, where the `tracing` feature is on.
    fn warn_at(&self, offset: usize, message: impl fmt::Display) {
        let location = LineAndColumn {
            text: self.text,
            offset,
        };
        #[cfg(feature = "tracing")]
        tracing::warn!("{message} at {location}");
        #[cfg(not(feature = "tracing"))]
        let _ = (message, location);
    }

    /// The next token of the document.
    fn next(&mut self) -> Result<Piece<'i>> {
        let offset = self.input.current_token_start();
        let rest = self.input.peek_finish();
        let token = lexer::token(&mut self.input)?;
        let raw = &rest[..rest.len() - self.input.len()];

        Ok(Piece { token, raw, offset })
    }
}

/// A piece of the content of an element.
enum Content<'i> {
    /// The text of character data or of a CDATA section, and the piece of the document that holds
    /// it.
    Text(Cow<'i, str>, Piece<'i>),
    /// A child element, by its start tag.
    Element(Tag<'i>),
}

/// The attributes of a rule, each `None` where the rule doesn't have it, or where the parser
/// ignored its value.
#[derive(Default)]
struct RuleAttributes<'i> {
    send_interface: Option<Cow<'i, str>>,
    send_member: Option<Cow<'i, str>>,
    send_error: Option<Cow<'i, str>>,
    send_destination: Option<Cow<'i, str>>,
    send_destination_prefix: Option<Cow<'i, str>>,
    send_path: Option<Cow<'i, str>>,
    send_type: Option<MessageType>,
    send_requested_reply: Option<bool>,
    send_broadcast: Option<bool>,
    receive_interface: Option<Cow<'i, str>>,
    receive_member: Option<Cow<'i, str>>,
    receive_error: Option<Cow<'i, str>>,
    receive_sender: Option<Cow<'i, str>>,
    receive_path: Option<Cow<'i, str>>,
    receive_type: Option<MessageType>,
    receive_requested_reply: Option<bool>,
    eavesdrop: Option<bool>,
    max_fds: Option<u64>,
    min_fds: Option<u64>,
    own: Option<Cow<'i, str>>,
    own_prefix: Option<Cow<'i, str>>,
    user: Option<Cow<'i, str>>,
    group: Option<Cow<'i, str>>,
    log: Option<bool>,
}

impl<'i> RuleAttributes<'i> {
    /// Takes `value`, of the attribute `name` of `tag`, unless `parser` ignores it.
    fn set(&mut self, parser: &Parser<'i>, tag: &Tag<'_>, name: &str, value: Cow<'i, str>) {
        match name {
            "send_interface" => self.send_interface = Some(value),
            "send_member" => self.send_member = Some(value),
            "send_error" => self.send_error = Some(value),
            "send_destination" => self.send_destination = Some(value),
            "send_destination_prefix" => self.send_destination_prefix = Some(value),
            "send_path" => self.send_path = Some(value),
            "send_type" => self.send_type = parser.message_type(tag, name, &value),
            "send_requested_reply" => {
                self.send_requested_reply = parser.boolean(tag, name, &value);
            }
            "send_broadcast" => self.send_broadcast = parser.boolean(tag, name, &value),
            "receive_interface" => self.receive_interface = Some(value),
            "receive_member" => self.receive_member = Some(value),
            "receive_error" => self.receive_error = Some(value),
            "receive_sender" => self.receive_sender = Some(value),
            "receive_path" => self.receive_path = Some(value),
            "receive_type" => self.receive_type = parser.message_type(tag, name, &value),
            "receive_requested_reply" => {
                self.receive_requested_reply = parser.boolean(tag, name, &value);
            }
            "eavesdrop" => self.eavesdrop = parser.boolean(tag, name, &value),
            "max_fds" => self.max_fds = parser.fds(tag, name, &value),
            "min_fds" => self.min_fds = parser.fds(tag, name, &value),
            "own" => self.own = Some(value),
            "own_prefix" => self.own_prefix = Some(value),
            "user" => self.user = Some(value),
            "group" => self.group = Some(value),
            "log" => self.log = parser.boolean(tag, name, &value),
            _ => parser.unknown_attribute(tag, name),
        }
    }

    /// What the rule of these attributes matches, or why the parser ignores it.
    ///
    /// As dbus-broker has it, `user` or `group` make a rule about connecting, or else `own` or
    /// `own_prefix` one about owning names, or else a `send_*` attribute one about sending
    /// messages, or else a `receive_*` attribute or `eavesdrop` one about receiving them. A rule
    /// takes the attributes of one of these kinds alone, and any of `eavesdrop`, `max_fds`,
    /// `min_fds` and `log`, which count where its kind takes them.
    fn kind(self) -> std::result::Result<RuleKind<'i>, &'static str> {
        let any_send = self.send_interface.is_some()
            || self.send_member.is_some()
            || self.send_error.is_some()
            || self.send_destination.is_some()
            || self.send_destination_prefix.is_some()
            || self.send_path.is_some()
            || self.send_type.is_some()
            || self.send_requested_reply.is_some()
            || self.send_broadcast.is_some();
        let any_receive = self.receive_interface.is_some()
            || self.receive_member.is_some()
            || self.receive_error.is_some()
            || self.receive_sender.is_some()
            || self.receive_path.is_some()
            || self.receive_type.is_some()
            || self.receive_requested_reply.is_some();
        let kinds = [
            self.user.is_some(),
            self.group.is_some(),
            self.own.is_some(),
            self.own_prefix.is_some(),
            any_send,
            any_receive,
        ];
        if kinds.into_iter().filter(|&kind| kind).count() > 1 {
            return Err(
                "conflicting attributes, of more than one of `user`, `group`, `own`, \
                        `own_prefix`, `send_*` and `receive_*`",
            );
        }

        if let Some(user) = self.user {
            return Ok(RuleKind::User(Str::from(user)));
        }
        if let Some(group) = self.group {
            return Ok(RuleKind::Group(Str::from(group)));
        }
        if let Some(name) = self.own {
            return Ok(RuleKind::Own(Str::from(name)));
        }
        if let Some(prefix) = self.own_prefix {
            return Ok(RuleKind::OwnPrefix(Str::from(prefix)));
        }
        if any_send {
            return Ok(RuleKind::Send(self.send()));
        }
        if any_receive || self.eavesdrop.is_some() {
            return Ok(RuleKind::Receive(self.receive()));
        }

        Err(
            "missing attribute `user`, `group`, `own`, `own_prefix`, `send_*`, `receive_*` or \
             `eavesdrop`",
        )
    }

    /// The rule about sending of these attributes.
    fn send(self) -> SendRule<'i> {
        SendRule {
            interface: self.send_interface.map(Str::from),
            member: self.send_member.map(Str::from),
            error: self.send_error.map(Str::from),
            destination: self.send_destination.map(Str::from),
            destination_prefix: self.send_destination_prefix.map(Str::from),
            path: self.send_path.map(Str::from),
            message_type: self.send_type,
            requested_reply: self.send_requested_reply,
            broadcast: self.send_broadcast,
            eavesdrop: self.eavesdrop,
            min_fds: self.min_fds,
            max_fds: self.max_fds,
            log: self.log == Some(true),
        }
    }

    /// The rule about receiving of these attributes.
    fn receive(self) -> ReceiveRule<'i> {
        ReceiveRule {
            interface: self.receive_interface.map(Str::from),
            member: self.receive_member.map(Str::from),
            error: self.receive_error.map(Str::from),
            sender: self.receive_sender.map(Str::from),
            path: self.receive_path.map(Str::from),
            message_type: self.receive_type,
            requested_reply: self.receive_requested_reply,
            eavesdrop: self.eavesdrop,
            min_fds: self.min_fds,
            max_fds: self.max_fds,
        }
    }
}

/// The limit named `name`.
fn limit_name(name: &str) -> Option<LimitName> {
    let limit = match name {
        "max_incoming_bytes" => LimitName::MaxIncomingBytes,
        "max_incoming_unix_fds" => LimitName::MaxIncomingUnixFds,
        "max_outgoing_bytes" => LimitName::MaxOutgoingBytes,
        "max_outgoing_unix_fds" => LimitName::MaxOutgoingUnixFds,
        "max_message_size" => LimitName::MaxMessageSize,
        "max_message_unix_fds" => LimitName::MaxMessageUnixFds,
        "service_start_timeout" => LimitName::ServiceStartTimeout,
        "auth_timeout" => LimitName::AuthTimeout,
        "pending_fd_timeout" => LimitName::PendingFdTimeout,
        "reply_timeout" => LimitName::ReplyTimeout,
        "max_completed_connections" => LimitName::MaxCompletedConnections,
        "max_incomplete_connections" => LimitName::MaxIncompleteConnections,
        "max_connections_per_user" => LimitName::MaxConnectionsPerUser,
        "max_pending_service_starts" => LimitName::MaxPendingServiceStarts,
        "max_names_per_connection" => LimitName::MaxNamesPerConnection,
        "max_match_rules_per_connection" => LimitName::MaxMatchRulesPerConnection,
        "max_replies_per_connection" => LimitName::MaxRepliesPerConnection,
        "max_containers" => LimitName::MaxContainers,
        "max_containers_per_user" => LimitName::MaxContainersPerUser,
        "max_container_metadata_bytes" => LimitName::MaxContainerMetadataBytes,
        "max_connections_per_container" => LimitName::MaxConnectionsPerContainer,
        _ => return None,
    };

    Some(limit)
}

/// Checks that what stands before or after the root element, as `place` says, at the `piece` that
/// isn't an element, is whitespace, a comment, a processing instruction or a doctype.
fn outside_root(piece: &Piece<'_>, place: &str) -> Result<()> {
    let text = match piece.token {
        Token::Text => character_data(piece.raw, piece.offset)?,
        Token::Cdata => cdata(piece.raw),
        _ => return Ok(()),
    };
    if !is_blank(&text) {
        let message = format!("unexpected text {place} the root element");

        return Err(error_at(message, piece.past_whitespace()));
    }

    Ok(())
}

/// A token of the document, with the text that it spans and its offset in the document.
struct Piece<'i> {
    token: Token<'i>,
    raw: &'i str,
    offset: usize,
}

impl Piece<'_> {
    /// The offset in the document of the first character of the piece, character data or a
    /// CDATA section, that isn't whitespace, whether it stands as itself or as a reference: where
    /// an error points at text that should have been whitespace.
    fn past_whitespace(&self) -> usize {
        // The text of a CDATA section starts after its `<![CDATA[`, and holds no references.
        let (mut at, references) = match self.token {
            Token::Cdata => ("<![CDATA[".len(), false),
            _ => (0, true),
        };
        loop {
            at += lexer::whitespace_len(&self.raw[at..]);
            let reference = self.raw[at..]
                .strip_prefix('&')
                .filter(|_| references)
                .and_then(|rest| lexer::reference(rest).ok());
            match reference {
                Some((c, len)) if u8::try_from(c).is_ok_and(lexer::is_whitespace) => {
                    at += "&".len() + len;
                }
                _ => return self.offset + at,
            }
        }
    }
}

/// Where `offset` is in `text`, a document, shown as its line and its column, each counted from 1,
/// as an editor counts them: `\r\n` ends a line, as `\r` and `\n` do alone, and each character
/// is a column.
struct LineAndColumn<'i> {
    text: &'i str,
    offset: usize,
}

impl fmt::Display for LineAndColumn<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let before = &self.text[..self.offset];
        let line = before.matches(['\r', '\n']).count() - before.matches("\r\n").count() + 1;
        let column = before.rsplit(['\r', '\n']).next().unwrap_or_default();

        write!(f, "line {line}, column {}", column.chars().count() + 1)
    }
}

/// `raw`, character data at `offset` in the document, with its references resolved and its line
/// ends, `\r\n` or `\r`, folded to `\n`, as XML has it.
fn character_data(raw: &str, offset: usize) -> Result<Cow<'_, str>> {
    let special = |b: &u8| matches!(b, b'&' | b'\r');
    if !raw.as_bytes().iter().any(special) {
        return Ok(Cow::Borrowed(raw));
    }

    let mut text = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(i) = rest.as_bytes().iter().position(special) {
        text.push_str(&rest[..i]);
        if rest.as_bytes()[i] == b'\r' {
            text.push('\n');
            let after = &rest[i + 1..];
            rest = after.strip_prefix('\n').unwrap_or(after);
            continue;
        }
        let at = offset + raw.len() - rest.len() + i;
        let (c, len) = lexer::reference(&rest[i + 1..]).map_err(|e| error_at(e, at))?;
        text.push(c);
        rest = &rest[i + 1 + len..];
    }
    text.push_str(rest);

    Ok(Cow::Owned(text))
}

/// The content of `raw`, a CDATA section, with its line ends folded to `\n`, as XML has it.
fn cdata(raw: &str) -> Cow<'_, str> {
    let content = &raw["<![CDATA[".len()..raw.len() - "]]>".len()];
    if !content.contains('\r') {
        return Cow::Borrowed(content);
    }

    Cow::Owned(content.replace("\r\n", "\n").replace('\r', "\n"))
}

/// Whether `text` is whitespace alone, as dbus-daemon takes it: spaces, tabs and line ends.
fn is_blank(text: &str) -> bool {
    lexer::whitespace_len(text) == text.len()
}

/// The number that `text` is in decimal, which whitespace may surround, and a `+` stand before.
/// `None` if `text` is no such number, or one that a `u64` doesn't hold.
///
/// dbus-broker reads numbers with C's `strtoull`, which, unlike this, takes no whitespace after
/// the number, and takes a `-`, which wraps the number around.
fn number(text: &str) -> Option<u64> {
    // What C's `isspace` takes for whitespace, as dbus-broker's `strtoull` does.
    text.trim_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r'])
        .parse()
        .ok()
}

/// The offset of the `<` of `tag`.
fn start(tag: &Tag<'_>) -> usize {
    tag.offset - "<".len()
}

/// An XML error at `offset`.
fn error_at(message: impl Into<String>, offset: usize) -> Error {
    Error::Xml(XmlError::new(message, offset))
}
