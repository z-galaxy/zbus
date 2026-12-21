//! The lexer of the XML documents that this crate parses: a document read as a series of tokens,
//! each a piece of markup or a run of character data.
//!
//! The lexer tells the pieces apart and reads the attributes of start tags, and no more. Names are
//! read up to the next delimiter, unchecked against the grammar of XML: the parsers only ever
//! compare them with the names that they know. What comments, processing instructions and the
//! doctype hold is skipped unchecked, and character data is left as it stands.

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
        enclosed(input, "<!--", "-->").map(|()| Token::Ignored)
    } else if input.starts_with("<![CDATA[") {
        enclosed(input, "<![CDATA[", "]]>").map(|()| Token::Cdata)
    } else if input.starts_with("<?") {
        enclosed(input, "<?", "?>").map(|()| Token::Ignored)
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

    let is_doctype = input
        .get(..DOCTYPE.len())
        .is_some_and(|keyword| keyword.eq_ignore_ascii_case(DOCTYPE));
    if !is_doctype {
        // The other markup declarations, such as `<!ELEMENT …>`, stand only in a doctype.
        return Err(malformed(input.current_token_start()));
    }
    let _ = input.next_slice(DOCTYPE.len());
    let mut bracket_depth = 0usize;
    loop {
        if bracket_depth > 0 && input.starts_with("<!--") {
            enclosed(input, "<!--", "-->")?;
        } else if bracket_depth > 0 && input.starts_with("<?") {
            enclosed(input, "<?", "?>")?;
        } else {
            let Some(c) = input.next_token() else {
                return Err(malformed(input.current_token_start()));
            };
            match c {
                quote @ ('"' | '\'') => {
                    let Some(len) = input.find(quote) else {
                        return Err(malformed(input.current_token_start()));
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

/// Reads the comment, the CDATA section or the processing instruction that `input` starts with,
/// from its `open` through the first `close`.
fn enclosed(input: &mut Input<'_>, open: &str, close: &str) -> Result<(), XmlError> {
    // `str::find` skips ahead to `close`, where a parser that compares `close` with what stands at
    // every offset makes long comments slow to read.
    let Some(len) = input[open.len()..].find(close) else {
        return Err(malformed(input.current_token_start() + open.len()));
    };
    let _ = input.next_slice(open.len() + len + close.len());

    Ok(())
}

/// An end tag, such as `</node>`, from its `<` on: the name of its element.
fn end_tag<'i>(input: &mut Input<'i>) -> Result<&'i str, XmlError> {
    let offset = input.current_token_start();
    let _ = input.next_slice("</".len());
    let name = name(input);
    let _ = whitespace(input);
    if name.is_empty() || !input.starts_with('>') {
        // Malformed where a start tag is malformed that has no name: after its `<`.
        return Err(malformed(offset + "<".len()));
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
        return Err(malformed(offset));
    }
    let attributes = attributes(input)?;
    let _ = whitespace(input);
    let self_closing = if input.starts_with("/>") {
        let _ = input.next_slice("/>".len());

        true
    } else if input.starts_with('>') {
        let _ = input.next_slice(">".len());

        false
    } else {
        return Err(malformed(input.current_token_start()));
    };

    Ok(Tag {
        name,
        offset,
        attributes,
        self_closing,
    })
}

/// The attributes of a start tag, after its name, unescaped and with duplicates rejected.
///
/// They are read up to the first one that is malformed, if any, which is left for the end of the
/// tag to fail on.
fn attributes<'i>(input: &mut Input<'i>) -> Result<Vec<(&'i str, Cow<'i, str>)>, XmlError> {
    let mut raw = Vec::new();
    while let Some(attribute) = attribute(input) {
        raw.push(attribute);
    }
    let mut pairs: Vec<(&'i str, Cow<'i, str>)> = Vec::with_capacity(raw.len());
    // Real elements carry only a few attributes, for which a linear duplicate scan is cheapest;
    // but that scan is O(n²), so once a (only ever hostile) tag grows past a threshold, track the
    // names in a set to keep the work linear.
    let mut seen: Option<HashSet<&'i str>> = None;
    for attr in raw {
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
/// XML requires before it, or `None`, with `input` left as it was, where none does.
///
/// The leading whitespace is what rejects run-together attributes like `name="a"type="s"`.
fn attribute<'i>(input: &mut Input<'i>) -> Option<Attribute<'i>> {
    let start = input.checkpoint();
    let attribute = attribute_unchecked(input);
    if attribute.is_none() {
        input.reset(&start);
    }

    attribute
}

/// Like [`attribute`], but leaves `input` where the attribute turns out malformed, if it does.
fn attribute_unchecked<'i>(input: &mut Input<'i>) -> Option<Attribute<'i>> {
    if whitespace(input).is_empty() {
        return None;
    }
    let name_offset = input.current_token_start();
    let name = name(input);
    if name.is_empty() {
        return None;
    }
    let _ = whitespace(input);
    if !input.starts_with('=') {
        return None;
    }
    let _ = input.next_slice("=".len());
    let _ = whitespace(input);
    let quote = input.peek_token().filter(|c| matches!(c, '"' | '\''))?;
    let _ = input.next_slice(quote.len_utf8());
    let value_offset = input.current_token_start();
    let len = input.find(quote)?;
    let value = input.next_slice(len);
    let _ = input.next_slice(quote.len_utf8());

    Some(Attribute {
        name,
        name_offset,
        value,
        value_offset,
    })
}

/// An element or attribute name: everything up to a delimiter, which may be nothing.
///
/// Names are only tokenized here, not validated against the XML grammar: the parsers only ever
/// compare them against the names that they know.
fn name<'i>(input: &mut Input<'i>) -> &'i str {
    let len = input
        .find(|c| is_whitespace(c) || matches!(c, '=' | '/' | '>' | '<'))
        .unwrap_or(input.len());

    input.next_slice(len)
}

/// The run of whitespace that `input` starts with, which may be empty.
fn whitespace<'i>(input: &mut Input<'i>) -> &'i str {
    let len = input.len() - input.trim_start_matches(is_whitespace).len();

    input.next_slice(len)
}

/// Whether `c` is whitespace, as XML has it: a space, a tab or a line end, but no form feed.
fn is_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// The error of markup that is malformed at `offset`.
fn malformed(offset: usize) -> XmlError {
    XmlError::new("malformed markup", offset)
}

/// Resolve entity and character references in an attribute value and normalize whitespace.
///
/// Per the XML attribute-value normalization rules, literal whitespace characters are replaced
/// with spaces, while whitespace escaped through character references (e.g. `&#10;`) is kept. A
/// literal `\r\n` collapses to a single space, as line-ending normalization (which folds it to a
/// lone `\n`) precedes attribute-value normalization. On failure, the error carries the byte
/// offset of the offending reference within `value`.
fn unescape(value: &str) -> Result<Cow<'_, str>, (String, usize)> {
    if !value.contains(['&', '\t', '\n', '\r']) {
        return Ok(Cow::Borrowed(value));
    }

    let mut unescaped = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(i) = rest.find(['&', '\t', '\n', '\r']) {
        unescaped.push_str(&rest[..i]);
        let reference = value.len() - rest.len() + i;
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
        rest = &rest[i + 1..];
        let end = rest
            .find(';')
            .ok_or(("unterminated entity reference".to_string(), reference))?;
        let entity = &rest[..end];
        match entity {
            "amp" => unescaped.push('&'),
            "lt" => unescaped.push('<'),
            "gt" => unescaped.push('>'),
            "quot" => unescaped.push('"'),
            "apos" => unescaped.push('\''),
            _ => unescaped.push(char_reference(entity).map_err(|e| (e, reference))?),
        }
        rest = &rest[end + 1..];
    }
    unescaped.push_str(rest);

    Ok(Cow::Owned(unescaped))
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
