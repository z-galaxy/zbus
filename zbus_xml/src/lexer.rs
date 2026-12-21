//! The lexer of the XML documents that this crate parses: a document read as a series of tokens,
//! each a piece of markup or a run of character data.
//!
//! The lexer tells the pieces apart and reads the attributes of start tags, and no more. Names are
//! read up to the next delimiter, unchecked against the grammar of XML: the parsers only ever
//! compare them with the names that they know. What comments, processing instructions and the
//! doctype hold is skipped unchecked, and character data is left as it stands.
//!
//! `name`, `whitespace_len` and `unescape` look for the ASCII delimiters of a name, of a run of
//! whitespace and of the plain text in an attribute value byte by byte, sparing themselves the
//! decoding of the characters that they pass over: a byte of another character is never ASCII
//! in UTF-8, so each match is at the boundary of a character.

use std::{borrow::Cow, collections::HashSet};

use winnow::{
    LocatingSlice,
    stream::{Location, Stream},
};

use crate::XmlError;

/// A document, which knows the offset of each of its parts, for errors.
pub(crate) type Input<'i> = LocatingSlice<&'i str>;

/// A piece of a document.
pub(crate) enum Token<'i> {
    /// Character data.
    Text,
    /// A CDATA section.
    Cdata,
    /// A comment, a processing instruction or a doctype.
    Ignored,
    StartTag(Tag<'i>),
    /// An end tag, of the element of this name.
    EndTag(&'i str),
    /// The end of the document.
    End,
}

/// A start tag, such as `<arg name="foo" type="s">`, or `<arg … />` for an element without
/// content.
pub(crate) struct Tag<'i> {
    pub(crate) name: &'i str,
    /// The offset of the name in the document.
    pub(crate) offset: usize,
    /// The attributes, in document order: their names, and their values with their references
    /// resolved and their whitespace normalized.
    pub(crate) attributes: Vec<(&'i str, Cow<'i, str>)>,
    pub(crate) self_closing: bool,
}

/// The next token of `input`.
pub(crate) fn token<'i>(input: &mut Input<'i>) -> Result<Token<'i>, XmlError> {
    if input.is_empty() {
        Ok(Token::End)
    } else if !input.starts_with('<') {
        let len = input.find('<').unwrap_or(input.len());
        let _ = input.next_slice(len);

        Ok(Token::Text)
    } else if input.starts_with("<!--") {
        enclosed(input, "<!--", "-->", "comment").map(|()| Token::Ignored)
    } else if input.starts_with("<![CDATA[") {
        enclosed(input, "<![CDATA[", "]]>", "CDATA section").map(|()| Token::Cdata)
    } else if input.starts_with("<?") {
        enclosed(input, "<?", "?>", "processing instruction").map(|()| Token::Ignored)
    } else if input.starts_with("<!") {
        doctype(input).map(|()| Token::Ignored)
    } else if input.starts_with("</") {
        end_tag(input).map(Token::EndTag)
    } else {
        start_tag(input).map(Token::StartTag)
    }
}

/// Reads the document type declaration that `input` starts with, such as
/// `<!DOCTYPE node PUBLIC "…" "…">`, from its `<!` on. It ends at the first `>` that stands outside
/// of its quoted literals and of its internal subset (`[…]`), which holds declarations, comments
/// and processing instructions of its own.
///
/// The keyword is taken in any case, as in HTML's `<!doctype html>`, as earlier versions of this
/// crate took it.
fn doctype(input: &mut Input<'_>) -> Result<(), XmlError> {
    const DOCTYPE: &str = "<!DOCTYPE";

    let offset = input.current_token_start();
    let is_doctype = input
        .get(..DOCTYPE.len())
        .is_some_and(|keyword| keyword.eq_ignore_ascii_case(DOCTYPE));
    if !is_doctype {
        // The other markup declarations, such as `<!ELEMENT …>`, stand only in a doctype.
        return Err(XmlError::new("malformed markup", offset));
    }
    let unterminated = || XmlError::new("unterminated doctype", offset);
    let _ = input.next_slice(DOCTYPE.len());
    let mut bracket_depth = 0usize;
    loop {
        if bracket_depth > 0 && input.starts_with("<!--") {
            enclosed(input, "<!--", "-->", "comment")?;
        } else if bracket_depth > 0 && input.starts_with("<?") {
            enclosed(input, "<?", "?>", "processing instruction")?;
        } else {
            let Some(c) = input.next_token() else {
                return Err(unterminated());
            };
            match c {
                quote @ ('"' | '\'') => {
                    let Some(len) = input.find(quote) else {
                        return Err(unterminated());
                    };
                    let _ = input.next_slice(len + quote.len_utf8());
                }
                '[' => bracket_depth += 1,
                ']' => bracket_depth = bracket_depth.saturating_sub(1),
                '>' if bracket_depth == 0 => return Ok(()),
                _ => (),
            }
        }
    }
}

/// Reads `what`, the comment, the CDATA section or the processing instruction that `input` starts
/// with, from its `open` through the first `close`.
fn enclosed(input: &mut Input<'_>, open: &str, close: &str, what: &str) -> Result<(), XmlError> {
    // `str::find` skips ahead to `close`, where a parser that compares `close` with what stands at
    // every offset makes long comments slow to read.
    let Some(len) = input[open.len()..].find(close) else {
        return Err(error(format!("unterminated {what}"), input));
    };
    let _ = input.next_slice(open.len() + len + close.len());

    Ok(())
}

/// An end tag, such as `</node>`, from its `<` on: the name of its element.
fn end_tag<'i>(input: &mut Input<'i>) -> Result<&'i str, XmlError> {
    let _ = input.next_slice("</".len());
    let name = name(input);
    if name.is_empty() {
        return Err(error("malformed end tag", input));
    }
    let _ = whitespace(input);
    if !input.starts_with('>') {
        return Err(error(format!("malformed end tag of `<{name}>`"), input));
    }
    let _ = input.next_slice(">".len());

    Ok(name)
}

/// A start tag, from its `<` on.
fn start_tag<'i>(input: &mut Input<'i>) -> Result<Tag<'i>, XmlError> {
    let _ = input.next_slice("<".len());
    let offset = input.current_token_start();
    let name = name(input);
    if name.is_empty() {
        return Err(XmlError::new("malformed start tag", offset));
    }
    let attributes = attributes(input)?;
    let self_closing = if input.starts_with("/>") {
        let _ = input.next_slice("/>".len());

        true
    } else if input.starts_with('>') {
        let _ = input.next_slice(">".len());

        false
    } else {
        return Err(error(format!("malformed start tag of `<{name}>`"), input));
    };

    Ok(Tag {
        name,
        offset,
        attributes,
        self_closing,
    })
}

/// The attributes of a start tag, after its name, unescaped and with duplicates rejected.
fn attributes<'i>(input: &mut Input<'i>) -> Result<Vec<(&'i str, Cow<'i, str>)>, XmlError> {
    let mut pairs: Vec<(&'i str, Cow<'i, str>)> = Vec::new();
    // Real elements carry only a few attributes, for which a linear duplicate scan is cheapest;
    // but that scan is O(n²), so once a (only ever hostile) tag grows past a threshold, track the
    // names in a set to keep the work linear.
    let mut seen: Option<HashSet<&'i str>> = None;
    while let Some(attr) = attribute(input)? {
        let duplicate = match seen {
            Some(ref mut seen) => !seen.insert(attr.name),
            None => {
                let duplicate = pairs.iter().any(|(name, _)| *name == attr.name);
                if !duplicate && pairs.len() >= 32 {
                    let mut set: HashSet<&'i str> = pairs.iter().map(|(name, _)| *name).collect();
                    set.insert(attr.name);
                    seen = Some(set);
                }
                duplicate
            }
        };
        if duplicate {
            return Err(XmlError::new(
                format!("duplicate attribute `{}`", attr.name),
                attr.name_offset,
            ));
        }
        let value = unescape(attr.value)
            .map_err(|(message, at)| XmlError::new(message, attr.value_offset + at))?;
        pairs.push((attr.name, value));
    }

    Ok(pairs)
}

/// A single attribute with the byte offsets needed to anchor errors precisely.
struct Attribute<'i> {
    name: &'i str,
    name_offset: usize,
    /// The raw (still escaped) value.
    value: &'i str,
    value_offset: usize,
}

/// The attribute that `input` starts with, such as `name="foo"`, along with the whitespace that
/// XML requires before it. Where `input` starts with no whitespace, or with whitespace that no
/// name follows, it is `None`, and only that whitespace is read. An attribute whose name is
/// followed by no `=` and quoted value is malformed.
///
/// The leading whitespace is what rejects run-together attributes like `name="a"type="s"`.
fn attribute<'i>(input: &mut Input<'i>) -> Result<Option<Attribute<'i>>, XmlError> {
    if whitespace(input).is_empty() {
        return Ok(None);
    }
    let name_offset = input.current_token_start();
    let name = name(input);
    if name.is_empty() {
        return Ok(None);
    }
    let malformed = || XmlError::new(format!("malformed attribute `{name}`"), name_offset);
    let _ = whitespace(input);
    if !input.starts_with('=') {
        return Err(malformed());
    }
    let _ = input.next_slice("=".len());
    let _ = whitespace(input);
    let quote = input
        .peek_token()
        .filter(|c| matches!(c, '"' | '\''))
        .ok_or_else(malformed)?;
    let _ = input.next_slice(quote.len_utf8());
    let value_offset = input.current_token_start();
    let len = input.find(quote).ok_or_else(malformed)?;
    let value = input.next_slice(len);
    let _ = input.next_slice(quote.len_utf8());

    Ok(Some(Attribute {
        name,
        name_offset,
        value,
        value_offset,
    }))
}

/// An element or attribute name: everything up to a delimiter, which may be nothing.
///
/// Names are only tokenized here, not validated against the XML grammar: the parsers only ever
/// compare them against the names that they know.
fn name<'i>(input: &mut Input<'i>) -> &'i str {
    let len = input
        .bytes()
        .position(|b| is_whitespace(b) || matches!(b, b'=' | b'/' | b'>' | b'<'))
        .unwrap_or(input.len());

    input.next_slice(len)
}

/// The run of whitespace that `input` starts with, which may be empty.
fn whitespace<'i>(input: &mut Input<'i>) -> &'i str {
    let len = whitespace_len(input);

    input.next_slice(len)
}

/// The length of the run of whitespace that `text` starts with, which may be empty.
pub(crate) fn whitespace_len(text: &str) -> usize {
    text.bytes()
        .position(|b| !is_whitespace(b))
        .unwrap_or(text.len())
}

/// Whether `b` is whitespace, as XML has it: a space, a tab or a line end, but no form feed.
pub(crate) fn is_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

/// An XML error at the current input position.
fn error(message: impl Into<String>, input: &Input<'_>) -> XmlError {
    XmlError::new(message, input.current_token_start())
}

/// Resolve entity and character references in an attribute value and normalize whitespace.
///
/// Per the XML attribute-value normalization rules, literal whitespace characters are replaced
/// with spaces, while whitespace escaped through character references (e.g. `&#10;`) is kept. A
/// literal `\r\n` collapses to a single space, as line-ending normalization (which folds it to a
/// lone `\n`) precedes attribute-value normalization. On failure, the error carries the byte
/// offset of the offending reference within `value`.
fn unescape(value: &str) -> Result<Cow<'_, str>, (String, usize)> {
    let special = |b: &u8| matches!(b, b'&' | b'\t' | b'\n' | b'\r');
    if !value.as_bytes().iter().any(special) {
        return Ok(Cow::Borrowed(value));
    }

    let mut unescaped = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(i) = rest.as_bytes().iter().position(special) {
        unescaped.push_str(&rest[..i]);
        let at = value.len() - rest.len() + i;
        if rest.as_bytes()[i] != b'&' {
            unescaped.push(' ');
            // A `\r\n` pair is a single line ending, so it normalizes to one space, not two.
            let width = if rest.as_bytes()[i] == b'\r' && rest.as_bytes().get(i + 1) == Some(&b'\n')
            {
                2
            } else {
                1
            };
            rest = &rest[i + width..];
            continue;
        }
        let (c, len) = reference(&rest[i + 1..]).map_err(|e| (e, at))?;
        unescaped.push(c);
        rest = &rest[i + 1 + len..];
    }
    unescaped.push_str(rest);

    Ok(Cow::Owned(unescaped))
}

/// Resolve the entity or character reference that `rest` starts with, after its `&`: the
/// character that it stands for, and its length through its `;`.
pub(crate) fn reference(rest: &str) -> Result<(char, usize), String> {
    let end = rest.find(';').ok_or("unterminated entity reference")?;
    let entity = &rest[..end];
    let c = match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ => char_reference(entity)?,
    };

    Ok((c, end + 1))
}

/// Resolve a numeric character reference (the part of `&#...;` between `&` and `;`).
fn char_reference(entity: &str) -> Result<char, String> {
    let invalid = || format!("invalid character reference `&{entity};`");

    // XML writes the `x` of a hexadecimal reference in lowercase alone: `&#X41;` is no reference.
    let code = if let Some(hex) = entity.strip_prefix("#x") {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        u32::from_str_radix(hex, 16).ok()
    } else if let Some(dec) = entity.strip_prefix('#') {
        if dec.is_empty() || !dec.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        dec.parse().ok()
    } else {
        return Err(format!("unknown entity `&{entity};`"));
    };

    code.and_then(char::from_u32)
        .filter(|c| is_xml_char(*c))
        .ok_or_else(invalid)
}

/// Whether `c` is a valid XML 1.0 character (the `Char` production).
fn is_xml_char(c: char) -> bool {
    matches!(
        c,
        '\u{9}' | '\u{A}' | '\u{D}' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}'
    )
}
