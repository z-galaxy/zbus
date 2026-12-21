//! A parser for D-Bus introspection XML, and a matching attribute-value escaping helper.
//!
//! Introspection XML only uses elements and attributes, so rather than reaching for a
//! general-purpose XML library this is a small parser, on the tokens of [`lexer`], that recognises
//! exactly the D-Bus introspection grammar — `<node>`, `<interface>`, `<method>`, `<signal>`,
//! `<property>`, `<arg>` and `<annotation>` — and builds the [`Node`] tree directly, one function
//! per element deciding which attributes are required, which are optional, and which child
//! elements are expected. Everything else a real document may carry (the XML declaration, a
//! doctype, comments, processing instructions, CDATA and foreign elements such as Telepathy's
//! `<tp:docstring>`) is recognised only well enough to skip over it.

use std::borrow::Cow;

use winnow::{
    LocatingSlice,
    stream::{Location, Stateful},
};
use zbus::{
    Signature, Str,
    names::{InterfaceName, MemberName, PropertyName},
};

use crate::{
    Annotation, Arg, ArgDirection, Interface, Method, Node, Property, PropertyAccess, Signal,
    Warning,
    error::{Error, Result, XmlError},
    lexer::{self, Tag, Token},
    telepathy::{self, TypeDef},
};

/// The maximum element nesting depth accepted when parsing.
///
/// Far deeper than any real introspection tree (four levels, plus one per nested `<node>`, which
/// nest no deeper than the object paths they stand for). The parser iterates rather than recurses
/// over the two axes where a document can nest arbitrarily deep — nested `<node>`s and
/// skipped-over foreign elements — but dropping, comparing, cloning, formatting and writing a tree
/// recurse once per nested `<node>`, so this cap also bounds the stack that those take: about
/// 280 KiB at most, measured for `{:#?}` in a debug build on s390x.
const MAX_DEPTH: usize = 128;

/// Parse a D-Bus introspection document into its [`Node`] tree.
pub(crate) fn parse<'i>(document: &'i str) -> Result<Node<'i>> {
    parse_with_warnings(document).map(|(node, _)| node)
}

/// Parse a D-Bus introspection document, also returning the warnings collected on the way.
pub(crate) fn parse_with_warnings<'i>(document: &'i str) -> Result<(Node<'i>, Vec<Warning>)> {
    let mut input = Input {
        input: LocatingSlice::new(document),
        state: State {
            document,
            warnings: Vec::new(),
        },
    };
    let node = document_node(&mut input)?;

    Ok((node, input.state.warnings))
}

/// The document's root element, preceded by an optional prolog (declaration, doctype, comments).
///
/// The root element's name is not checked, for compatibility with servers that don't name it
/// `node` and with how previous (quick-xml-based) versions of this crate behaved.
fn document_node<'i>(input: &mut Input<'i>) -> Result<Node<'i>> {
    loop {
        let offset = input.current_token_start();
        match lexer::token(&mut input.input)? {
            Token::Text | Token::Cdata | Token::Ignored => (),
            Token::End => return Err(error("missing root element", input)),
            Token::EndTag(name) => {
                let message = format!("unexpected `</{name}>` before the root element");

                return Err(error_at(message, offset));
            }
            Token::StartTag(tag) => {
                let (tag, attrs, self_closing) = start_element(tag);

                return node(input, tag, attrs, self_closing);
            }
        }
    }
}

/// The input stream: a [`LocatingSlice`] (byte offsets for error reporting) wrapped in the
/// parser [`State`], so the whole document and the collected warnings are reachable anywhere.
type Input<'i> = Stateful<LocatingSlice<&'i str>, State<'i>>;

/// The ambient state threaded through the parser.
#[derive(Debug)]
struct State<'i> {
    /// The whole document, for slicing out the raw content of captured elements.
    document: &'i str,
    /// Warnings about ignored content, handed back by [`parse_with_warnings`].
    warnings: Vec<Warning>,
}

/// Record a warning about ignored document content.
fn warn(input: &mut Input<'_>, warning: Warning) {
    input.state.warnings.push(warning);
}

/// A `<node>` and its subtree.
///
/// Nested `<node>`s — the one axis on which an introspection tree itself can nest arbitrarily
/// deep — are walked iteratively on an explicit stack, so that a deeply nested document grows
/// this `Vec` rather than the call stack. Interfaces (and their fixed, shallow subtrees) recurse
/// normally.
fn node<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: Attrs<'i>,
    self_closing: bool,
) -> Result<Node<'i>> {
    let root = empty_node(&attrs);
    if self_closing {
        return Ok(root);
    }

    let mut open: Vec<(&'i str, Node<'i>)> = vec![(tag, root)];
    loop {
        let tag = open.last().expect("the root is popped only by returning").0;
        let (child, child_attrs, child_self_closing) = match lexer::token(&mut input.input)? {
            Token::Text | Token::Cdata | Token::Ignored => continue,
            Token::End => return Err(error(format!("missing `</{tag}>`"), input)),
            Token::EndTag(close) => {
                if close != tag {
                    return Err(error(
                        format!("unexpected `</{close}>` while parsing `<{tag}>`"),
                        input,
                    ));
                }
                let (_, finished) = open.pop().expect("a close tag was just matched");
                match open.last_mut() {
                    Some((_, parent)) => parent.nodes.push(finished),
                    None => return Ok(finished),
                }
                continue;
            }
            Token::StartTag(child) => start_element(child),
        };
        match child {
            "interface" => {
                let interface = interface(input, child, child_attrs, child_self_closing)?;
                open.last_mut()
                    .expect("non-empty")
                    .1
                    .interfaces
                    .push(interface);
            }
            "node" if child_self_closing => {
                open.last_mut()
                    .expect("non-empty")
                    .1
                    .nodes
                    .push(empty_node(&child_attrs));
            }
            "node" => {
                if open.len() >= MAX_DEPTH {
                    return Err(error("maximum element nesting depth exceeded", input));
                }
                open.push((child, empty_node(&child_attrs)));
            }
            other if is_docstring(other) => {
                let docstring = capture_docstring(input, other, child_self_closing)?;
                let node = &mut open.last_mut().expect("non-empty").1;
                node.docstring = docstring.or(node.docstring.take());
            }
            other => {
                if let Some(def) =
                    telepathy_type_def(input, other, &child_attrs, child_self_closing)?
                {
                    open.last_mut()
                        .expect("non-empty")
                        .1
                        .telepathy_types
                        .push(def);
                }
            }
        }
    }
}

/// A `<node>` with only its `name`, ready to be filled in.
fn empty_node<'i>(attrs: &Attrs<'i>) -> Node<'i> {
    Node {
        name: attrs.optional_str("name"),
        interfaces: Vec::new(),
        nodes: Vec::new(),
        docstring: None,
        telepathy_types: Vec::new(),
    }
}

/// An `<interface>` and its members.
fn interface<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: Attrs<'i>,
    self_closing: bool,
) -> Result<Interface<'i>> {
    let name = attrs.name(|n| InterfaceName::try_from(n).map_err(Error::Zbus))?;
    let mut children = Vec::<crate::Child<'i>>::new();
    let mut docstring = None;
    let mut telepathy_types = Vec::new();
    self::children(
        input,
        tag,
        self_closing,
        |input, child, attrs, sc| match child {
            "method" => {
                children.push(method(input, child, attrs, sc)?.into());
                Ok(true)
            }
            "property" => {
                children.push(property(input, child, attrs, sc)?.into());
                Ok(true)
            }
            "signal" => {
                children.push(signal(input, child, attrs, sc)?.into());
                Ok(true)
            }
            "annotation" => {
                children.push(annotation(input, child, attrs, sc)?.into());
                Ok(true)
            }
            other if is_docstring(other) => {
                docstring = capture_docstring(input, other, sc)?.or(docstring.take());
                Ok(true)
            }
            other => {
                if let Some(def) = telepathy_type_def(input, other, &attrs, sc)? {
                    telepathy_types.push(def);
                }
                Ok(true)
            }
        },
    )?;

    Ok(Interface {
        name,
        children,
        docstring,
        telepathy_types,
    })
}

/// A `<method>` with its arguments and annotations.
fn method<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: Attrs<'i>,
    self_closing: bool,
) -> Result<Method<'i>> {
    let name = attrs.name(|n| MemberName::try_from(n).map_err(Error::Zbus))?;
    let mut args = Vec::new();
    let mut annotations = Vec::new();
    let mut docstring = None;
    children(
        input,
        tag,
        self_closing,
        |input, child, attrs, sc| match child {
            "arg" => {
                args.push(arg(input, child, attrs, sc)?);
                Ok(true)
            }
            "annotation" => {
                annotations.push(annotation(input, child, attrs, sc)?);
                Ok(true)
            }
            other => docstring_or_skip(input, other, &attrs, sc, &mut docstring),
        },
    )?;

    Ok(Method {
        name,
        args,
        annotations,
        docstring,
    })
}

/// A `<signal>` with its arguments and annotations.
fn signal<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: Attrs<'i>,
    self_closing: bool,
) -> Result<Signal<'i>> {
    let name = attrs.name(|n| MemberName::try_from(n).map_err(Error::Zbus))?;
    let mut args = Vec::new();
    let mut annotations = Vec::new();
    let mut docstring = None;
    children(
        input,
        tag,
        self_closing,
        |input, child, attrs, sc| match child {
            "arg" => {
                args.push(arg(input, child, attrs, sc)?);
                Ok(true)
            }
            "annotation" => {
                annotations.push(annotation(input, child, attrs, sc)?);
                Ok(true)
            }
            other => docstring_or_skip(input, other, &attrs, sc, &mut docstring),
        },
    )?;

    Ok(Signal {
        name,
        args,
        annotations,
        docstring,
    })
}

/// A `<property>`: a `name`, a `type` signature, an `access` mode and any annotations.
fn property<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: Attrs<'i>,
    self_closing: bool,
) -> Result<Property<'i>> {
    let name = attrs.name(|n| PropertyName::try_from(n).map_err(Error::Zbus))?;
    let ty = attrs.signature()?;
    let access = match attrs.required("access")? {
        "read" => PropertyAccess::Read,
        "write" => PropertyAccess::Write,
        "readwrite" => PropertyAccess::ReadWrite,
        other => return Err(error(format!("invalid property access `{other}`"), input)),
    };
    let tp_type = attrs.tp_type();
    let mut annotations = Vec::new();
    let mut docstring = None;
    children(
        input,
        tag,
        self_closing,
        |input, child, attrs, sc| match child {
            "annotation" => {
                annotations.push(annotation(input, child, attrs, sc)?);
                Ok(true)
            }
            other => docstring_or_skip(input, other, &attrs, sc, &mut docstring),
        },
    )?;

    Ok(Property {
        name,
        ty,
        access,
        annotations,
        docstring,
        tp_type,
    })
}

/// An `<arg>`: an optional `name`, a `type` signature, an optional `direction` and annotations.
fn arg<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: Attrs<'i>,
    self_closing: bool,
) -> Result<Arg<'i>> {
    let name = attrs.optional_str("name");
    let ty = attrs.signature()?;
    let direction = match attrs.optional("direction") {
        Some("in") => Some(ArgDirection::In),
        Some("out") => Some(ArgDirection::Out),
        Some(other) => {
            return Err(error(
                format!("invalid argument direction `{other}`"),
                input,
            ));
        }
        None => None,
    };
    let tp_type = attrs.tp_type();
    let mut annotations = Vec::new();
    let mut docstring = None;
    children(
        input,
        tag,
        self_closing,
        |input, child, attrs, sc| match child {
            "annotation" => {
                annotations.push(annotation(input, child, attrs, sc)?);
                Ok(true)
            }
            other => docstring_or_skip(input, other, &attrs, sc, &mut docstring),
        },
    )?;

    Ok(Arg {
        name,
        ty,
        direction,
        annotations,
        docstring,
        tp_type,
    })
}

/// An `<annotation>`: a `name`/`value` pair. Its content, if any, is ignored.
fn annotation<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: Attrs<'i>,
    self_closing: bool,
) -> Result<Annotation<'i>> {
    let name = attrs.required_str("name")?;
    let value = attrs.required_str("value")?;
    children(input, tag, self_closing, |input, child, attrs, sc| {
        skip_unsupported(input, child, &attrs, sc)?;
        Ok(true)
    })?;

    Ok(Annotation { name, value })
}

/// Dispatch each child element of the just-opened `<tag>` to `handle`, skipping over content it
/// does not claim, until the matching `</tag>`.
///
/// `handle` returns whether it consumed the element's body; elements it declines (returns
/// `Ok(false)` for) are skipped along with their subtree.
fn children<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    self_closing: bool,
    mut handle: impl FnMut(&mut Input<'i>, &'i str, Attrs<'i>, bool) -> Result<bool>,
) -> Result<()> {
    if self_closing {
        return Ok(());
    }
    loop {
        match lexer::token(&mut input.input)? {
            Token::Text | Token::Cdata | Token::Ignored => (),
            Token::End => return Err(error(format!("missing `</{tag}>`"), input)),
            Token::EndTag(close) => {
                if close != tag {
                    return Err(error(
                        format!("unexpected `</{close}>` while parsing `<{tag}>`"),
                        input,
                    ));
                }
                return Ok(());
            }
            Token::StartTag(child) => {
                let (child, attrs, self_closing) = start_element(child);
                if !handle(input, child, attrs, self_closing)? {
                    skip_element(input, child, self_closing)?;
                }
            }
        }
    }
}

/// Skip an element whose start tag has been read, along with its whole subtree.
fn skip_element<'i>(input: &mut Input<'i>, tag: &'i str, self_closing: bool) -> Result<()> {
    if self_closing {
        return Ok(());
    }

    skip_to_close(input, tag).map(|_| ())
}

/// Skip an element that has no place in the introspection format, recording a warning.
fn skip_unsupported<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: &Attrs<'i>,
    self_closing: bool,
) -> Result<()> {
    warn(input, Warning::unsupported(tag, attrs.offset - 1));
    skip_element(input, tag, self_closing)
}

/// The fallback child handler for an element with no type definitions of its own: capture a
/// Telepathy docstring into `slot` (last non-empty wins), or skip an unknown element with a
/// warning. Always reports the child consumed.
fn docstring_or_skip<'i>(
    input: &mut Input<'i>,
    child: &'i str,
    attrs: &Attrs<'i>,
    self_closing: bool,
    slot: &mut Option<Str<'i>>,
) -> Result<bool> {
    if is_docstring(child) {
        *slot = capture_docstring(input, child, self_closing)?.or(slot.take());
    } else {
        skip_unsupported(input, child, attrs, self_closing)?;
    }
    Ok(true)
}

/// Consume a Telepathy docstring element, returning its content.
///
/// The content is returned verbatim — typically it is HTML — with the surrounding whitespace
/// trimmed; `None` if it is empty.
fn capture_docstring<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    self_closing: bool,
) -> Result<Option<Str<'i>>> {
    if self_closing {
        return Ok(None);
    }
    let start = input.current_token_start();
    let end = skip_to_close(input, tag)?;
    let content = input.state.document[start..end].trim();

    Ok((!content.is_empty()).then(|| Str::from(content)))
}

/// Consume an element's subtree, returning the byte offset of the `<` of its matching closing
/// tag. The `tag`'s (non-self-closing) start tag has already been read.
///
/// Iterative (tracking the open elements on a `Vec`) so that deeply nested content cannot
/// exhaust the call stack.
fn skip_to_close<'i>(input: &mut Input<'i>, tag: &'i str) -> Result<usize> {
    let mut open = vec![tag];
    loop {
        let here = input.current_token_start();
        let expected = *open.last().expect("non-empty until returning");
        match lexer::token(&mut input.input)? {
            Token::Text | Token::Cdata | Token::Ignored => (),
            Token::End => return Err(error(format!("missing `</{expected}>`"), input)),
            Token::EndTag(close) => {
                if close != expected {
                    return Err(error(
                        format!("unexpected `</{close}>` while parsing `<{expected}>`"),
                        input,
                    ));
                }
                open.pop();
                if open.is_empty() {
                    return Ok(here);
                }
            }
            Token::StartTag(child) => {
                if !child.self_closing {
                    if open.len() >= MAX_DEPTH {
                        return Err(error("maximum element nesting depth exceeded", input));
                    }
                    open.push(child.name);
                }
            }
        }
    }
}

/// The part of an element or attribute name after the namespace prefix, if any.
fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// Whether `name` is a Telepathy `tp:docstring` element, under any namespace prefix.
fn is_docstring(name: &str) -> bool {
    local_name(name) == "docstring"
}

/// Whether `name` is a Telepathy `tp:type` attribute.
///
/// The prefix is required: without one, `type` is the signature attribute.
fn is_tp_type(name: &str) -> bool {
    name.split_once(':')
        .is_some_and(|(prefix, local)| !prefix.is_empty() && local == "type")
}

/// A `type` attribute holding a D-Bus signature, in a Telepathy type definition.
enum SignatureAttr {
    Missing,
    Invalid,
    Value(Signature),
}

impl SignatureAttr {
    fn parse(value: Option<&str>) -> Self {
        match value {
            None => SignatureAttr::Missing,
            Some(value) => match Signature::try_from(value.as_bytes()) {
                // The empty signature parses as `Unit`, which is only valid as a top-level
                // signature — inside a composed signature (`Struct`/`Mapping::signature`) it
                // produces invalid signatures.
                Ok(Signature::Unit) | Err(_) => SignatureAttr::Invalid,
                Ok(signature) => SignatureAttr::Value(signature),
            },
        }
    }
}

/// Parse a Telepathy type-definition element, if `tag` is one.
///
/// The element is consumed in all cases; `Ok(None)` — with a warning recorded — is returned
/// when `tag` is not a type definition, or is one that cannot be parsed.
fn telepathy_type_def<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: &Attrs<'i>,
    self_closing: bool,
) -> Result<Option<TypeDef<'i>>> {
    match local_name(tag) {
        "simple-type" => simple_type(input, tag, attrs, self_closing),
        "enum" => enum_def(input, tag, attrs, self_closing),
        "struct" => struct_def(input, tag, attrs, self_closing),
        "mapping" => mapping_def(input, tag, attrs, self_closing),
        _ => {
            skip_unsupported(input, tag, attrs, self_closing)?;
            Ok(None)
        }
    }
}

/// Record a "malformed element" warning and return `Ok(None)`.
fn malformed<T>(
    input: &mut Input<'_>,
    tag: &str,
    position: usize,
    reason: impl std::fmt::Display,
) -> Result<Option<T>> {
    warn(input, Warning::malformed(tag, position, reason));
    Ok(None)
}

/// Parse a `<tp:simple-type>`: a `name` given to a plain D-Bus `type`.
fn simple_type<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: &Attrs<'i>,
    self_closing: bool,
) -> Result<Option<TypeDef<'i>>> {
    let position = attrs.offset - 1;
    let name = attrs.optional_str("name");
    let ty = SignatureAttr::parse(attrs.optional("type"));
    let mut docstring = None;
    children(input, tag, self_closing, |input, child, attrs, sc| {
        docstring_or_skip(input, child, &attrs, sc, &mut docstring)
    })?;

    let Some(name) = name else {
        return malformed(input, tag, position, "missing attribute `name`");
    };
    let ty = match ty {
        SignatureAttr::Value(ty) => ty,
        SignatureAttr::Missing => {
            return malformed(input, tag, position, "missing attribute `type`");
        }
        SignatureAttr::Invalid => {
            return malformed(input, tag, position, "invalid signature in `type`");
        }
    };

    Ok(Some(TypeDef::SimpleType(telepathy::SimpleType {
        name,
        ty,
        docstring,
    })))
}

/// Parse a `<tp:enum>`: a `name`, an underlying `type` and its `<tp:enumvalue>`s.
fn enum_def<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: &Attrs<'i>,
    self_closing: bool,
) -> Result<Option<TypeDef<'i>>> {
    let position = attrs.offset - 1;
    let name = attrs.optional_str("name");
    let ty = SignatureAttr::parse(attrs.optional("type"));
    let mut values = Vec::new();
    let mut incomplete_value = false;
    let mut docstring = None;
    children(input, tag, self_closing, |input, child, attrs, sc| {
        if local_name(child) == "enumvalue" {
            match enum_value(input, child, &attrs, sc)? {
                Some(value) => values.push(value),
                None => incomplete_value = true,
            }
            Ok(true)
        } else {
            docstring_or_skip(input, child, &attrs, sc, &mut docstring)
        }
    })?;

    let Some(name) = name else {
        return malformed(input, tag, position, "missing attribute `name`");
    };
    let ty = match ty {
        SignatureAttr::Value(ty) => ty,
        SignatureAttr::Missing => {
            return malformed(input, tag, position, "missing attribute `type`");
        }
        SignatureAttr::Invalid => {
            return malformed(input, tag, position, "invalid signature in `type`");
        }
    };
    if incomplete_value {
        let reason = "an enumvalue is missing its `suffix` or `value` attribute";
        return malformed(input, tag, position, reason);
    }

    Ok(Some(TypeDef::Enum(telepathy::Enum {
        name,
        ty,
        values,
        docstring,
    })))
}

/// Parse a `<tp:enumvalue>`: a `suffix`/`value` pair. `None` if either is missing.
fn enum_value<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: &Attrs<'i>,
    self_closing: bool,
) -> Result<Option<telepathy::EnumValue<'i>>> {
    let suffix = attrs.optional_str("suffix");
    let value = attrs.optional_str("value");
    let mut docstring = None;
    children(input, tag, self_closing, |input, child, attrs, sc| {
        docstring_or_skip(input, child, &attrs, sc, &mut docstring)
    })?;

    Ok(suffix
        .zip(value)
        .map(|(suffix, value)| telepathy::EnumValue {
            suffix,
            value,
            docstring,
        }))
}

/// Parse a `<tp:struct>`: a `name` and its `<tp:member>`s.
fn struct_def<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: &Attrs<'i>,
    self_closing: bool,
) -> Result<Option<TypeDef<'i>>> {
    let position = attrs.offset - 1;
    let name = attrs.optional_str("name");
    let (members, incomplete_member, docstring) = members(input, tag, self_closing)?;

    let Some(name) = name else {
        return malformed(input, tag, position, "missing attribute `name`");
    };
    if incomplete_member {
        return malformed(input, tag, position, INCOMPLETE_MEMBER);
    }
    if members.is_empty() {
        return malformed(input, tag, position, "no members");
    }

    Ok(Some(TypeDef::Struct(telepathy::Struct {
        name,
        members,
        docstring,
    })))
}

/// Parse a `<tp:mapping>`: a `name` and exactly two `<tp:member>`s (a basic key and a value).
fn mapping_def<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: &Attrs<'i>,
    self_closing: bool,
) -> Result<Option<TypeDef<'i>>> {
    let position = attrs.offset - 1;
    let name = attrs.optional_str("name");
    let (members, incomplete_member, docstring) = members(input, tag, self_closing)?;

    let Some(name) = name else {
        return malformed(input, tag, position, "missing attribute `name`");
    };
    if incomplete_member {
        return malformed(input, tag, position, INCOMPLETE_MEMBER);
    }
    let mut members = members.into_iter();
    let (key, value) = match (members.next(), members.next(), members.next()) {
        (Some(key), Some(value), None) => (key, value),
        _ => return malformed(input, tag, position, "expected exactly 2 members"),
    };
    if !telepathy::is_basic(key.ty()) {
        return malformed(input, tag, position, "the key is not a basic type");
    }

    Ok(Some(TypeDef::Mapping(telepathy::Mapping {
        name,
        key,
        value,
        docstring,
    })))
}

const INCOMPLETE_MEMBER: &str =
    "a member is missing its `name` or `type` attribute, or has an invalid signature";

/// Parse the `<tp:member>` children (and docstring) of a `<tp:struct>` or `<tp:mapping>`,
/// returning the members, whether any was incomplete, and the docstring.
#[allow(clippy::type_complexity)]
fn members<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    self_closing: bool,
) -> Result<(Vec<telepathy::Member<'i>>, bool, Option<Str<'i>>)> {
    let mut members = Vec::new();
    let mut incomplete_member = false;
    let mut docstring = None;
    children(input, tag, self_closing, |input, child, attrs, sc| {
        if local_name(child) == "member" {
            match member(input, child, &attrs, sc)? {
                Some(member) => members.push(member),
                None => incomplete_member = true,
            }
            Ok(true)
        } else {
            docstring_or_skip(input, child, &attrs, sc, &mut docstring)
        }
    })?;

    Ok((members, incomplete_member, docstring))
}

/// Parse a `<tp:member>`: a `name`, a `type` and an optional `tp:type`. `None` if the `name`
/// or a valid `type` is missing.
fn member<'i>(
    input: &mut Input<'i>,
    tag: &'i str,
    attrs: &Attrs<'i>,
    self_closing: bool,
) -> Result<Option<telepathy::Member<'i>>> {
    let name = attrs.optional_str("name");
    let ty = SignatureAttr::parse(attrs.optional("type"));
    let tp_type = attrs.tp_type();
    let mut docstring = None;
    children(input, tag, self_closing, |input, child, attrs, sc| {
        docstring_or_skip(input, child, &attrs, sc, &mut docstring)
    })?;

    let (Some(name), SignatureAttr::Value(ty)) = (name, ty) else {
        return Ok(None);
    };

    Ok(Some(telepathy::Member {
        name,
        ty,
        tp_type,
        docstring,
    }))
}

/// The name, the attributes and whether it is self-closing of the element that `tag` starts.
fn start_element(tag: Tag<'_>) -> (&str, Attrs<'_>, bool) {
    let Tag {
        name,
        offset,
        attributes,
        self_closing,
    } = tag;
    let attrs = Attrs {
        element: name,
        offset,
        pairs: attributes,
    };

    (name, attrs, self_closing)
}

/// The attributes of an element: names paired with their unescaped values, in document order.
struct Attrs<'i> {
    /// The element name, for error messages.
    element: &'i str,
    /// The byte offset of the element name, for missing-attribute errors.
    offset: usize,
    pairs: Vec<(&'i str, Cow<'i, str>)>,
}

impl<'i> Attrs<'i> {
    /// The value of `key`, if present.
    fn optional(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.as_ref())
    }

    /// The value of `key`, or a "missing attribute" error anchored at the element.
    fn required(&self, key: &str) -> Result<&str> {
        self.optional(key).ok_or_else(|| {
            error_at(
                format!("missing attribute `{key}` on `<{}>`", self.element),
                self.offset,
            )
        })
    }

    /// The value of `key` as a string that borrows from the document where possible.
    fn optional_str(&self, key: &str) -> Option<Str<'i>> {
        self.pairs
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| Str::from(value.clone()))
    }

    /// Like [`Self::required`], but as a string that borrows from the document where possible.
    fn required_str(&self, key: &str) -> Result<Str<'i>> {
        self.optional_str(key).ok_or_else(|| {
            error_at(
                format!("missing attribute `{key}` on `<{}>`", self.element),
                self.offset,
            )
        })
    }

    /// The required `name` attribute, validated by `parse` (e. g. into an [`InterfaceName`]).
    fn name<T>(&self, parse: impl FnOnce(Str<'i>) -> Result<T>) -> Result<T> {
        parse(self.required_str("name")?)
    }

    /// The required `type` attribute, parsed as a signature.
    fn signature(&self) -> Result<Signature> {
        Signature::try_from(self.required("type")?.as_bytes())
            .map_err(|e| zbus::Error::from(e).into())
    }

    /// The value of the Telepathy `tp:type` attribute, if present.
    fn tp_type(&self) -> Option<Str<'i>> {
        self.pairs
            .iter()
            .find(|(name, _)| is_tp_type(name))
            .map(|(_, value)| Str::from(value.clone()))
    }
}

/// An XML error at the input's current position.
fn error(message: impl Into<String>, input: &Input<'_>) -> Error {
    error_at(message, input.current_token_start())
}

/// An XML error at `offset`.
fn error_at(message: impl Into<String>, offset: usize) -> Error {
    Error::Xml(XmlError::new(message, offset))
}

/// Escape a string for use as an attribute value.
///
/// Whitespace other than the space character is escaped as character references so that it
/// survives the attribute-value normalization done by parsers.
pub(crate) fn escape(value: &str) -> Cow<'_, str> {
    if !value.contains(['&', '<', '>', '"', '\'', '\t', '\n', '\r']) {
        return Cow::Borrowed(value);
    }

    let mut escaped = String::with_capacity(value.len() + 8);
    for c in value.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\t' => escaped.push_str("&#9;"),
            '\n' => escaped.push_str("&#10;"),
            '\r' => escaped.push_str("&#13;"),
            c => escaped.push(c),
        }
    }

    Cow::Owned(escaped)
}
