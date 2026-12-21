//! Bus configuration files, as `zbus_xml::bus_config` reads them.
//!
//! Most tests are tables of documents and what they parse into, with the number of the parts of
//! each that the parser ignores, logging a warning for each, or of documents that fail to parse.
//! What the parser takes, ignores and rejects is what dbus-broker does, but for the syntax of
//! dbus-daemon's that dbus-broker lacks, which the parser takes (`*` as the type of a message,
//! `send_destination_prefix` and `<allow_anonymous/>`), and where a comment says otherwise. The
//! parser logs with the `tracing` feature alone: the tests count its warnings, and check what
//! they say, with that feature, and check that there are none without it.
#![cfg(feature = "bus-config")]

use zbus::Str;
use zbus_xml::{
    Error, XmlError,
    bus_config::{
        Access, ApparmorMode, BusConfig, Element, Include, LimitName, MessageType, Policy,
        PolicyContext, ReceiveRule, Rule, RuleKind, SendRule,
    },
};

/// The configuration files of a typical system parse into their elements, in order, without a
/// warning.
#[test]
fn typical_files() {
    for (file, expected) in TYPICAL {
        let config = parse(file.text);
        assert_eq!(summaries(&config), *expected, "{}", file.path);
    }
}

/// Every prefix of a typical configuration file fails to parse, but for the whole file, or the
/// whole file without its trailing whitespace, and none panics. The files over 8 KiB, which would
/// take seconds, have nothing that the others lack.
#[test]
fn typical_file_prefixes() {
    for (file, _) in TYPICAL {
        let text = file.text;
        if text.len() > 8192 {
            continue;
        }
        let root_end = text.trim_end().len();
        for end in (0..text.len()).filter(|end| text.is_char_boundary(*end)) {
            let (parsed, _) = logged(|| BusConfig::try_from(&text[..end]));
            assert_eq!(parsed.is_ok(), end >= root_end, "{} up to {end}", file.path);
        }
    }
}

/// The configuration files that dbus-daemon installs parse without a warning, where the system
/// has them.
#[test]
fn installed_files() {
    for path in [
        "/usr/share/dbus-1/session.conf",
        "/usr/share/dbus-1/system.conf",
    ] {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let _ = parse(&text);
    }
}

/// A configuration read from a reader, and one detached from its text, are the same as one that
/// borrows its text.
#[test]
fn owned_configurations() {
    for (file, _) in TYPICAL {
        let config = parse(file.text);
        let (read, _) = logged(|| BusConfig::from_reader(file.text.as_bytes()));
        assert_eq!(read.unwrap(), config);
        assert_eq!(config.to_owned(), config);
        assert_eq!(config.clone().into_owned(), config);
    }
}

/// What surrounds the root element is skipped: an XML declaration, whatever version it names, a
/// document type declaration, comments, processing instructions, whitespace, and a byte order
/// mark that starts the file.
#[test]
fn the_root_element_is_read_whatever_surrounds_it() {
    for document in [
        r#"<?xml version="1.0" encoding="UTF-8"?><busconfig><fork/></busconfig>"#,
        r#"<?xml version="2.0"?><busconfig><fork/></busconfig>"#,
        "\u{feff}<busconfig><fork/></busconfig>",
        " \n<busconfig><fork/></busconfig>\n",
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
         "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
         <busconfig><fork/></busconfig>"#,
        "<!DOCTYPE busconfig [ <!ELEMENT busconfig ANY> ]><busconfig><fork/></busconfig>",
        // A `]>` inside a quoted value, a comment or a processing instruction doesn't end the
        // document type declaration.
        r#"<!DOCTYPE busconfig [
             <!-- don't ]> --> <?pi ]>'?> <!ENTITY x "a]>b"> <!ATTLIST other x CDATA '>'>
           ]><busconfig><fork/></busconfig>"#,
        "<busconfig><fork/></busconfig >",
        "<busconfig><fork/></busconfig>\n<!-- c --><?pi x?>\n",
        // dbus-daemon and dbus-broker, as XML requires, take an XML declaration at the start of
        // the file alone, a document type declaration in upper case and before the root element
        // alone, and whitespace outside the root element as it stands, rather than as references
        // or CDATA sections.
        " \n<?xml version=\"1.0\"?>\n<busconfig><fork/></busconfig>\n",
        r#"<!-- c --><?xml version="1.0"?><busconfig><fork/></busconfig>"#,
        "<!doctype busconfig><busconfig><fork/></busconfig>",
        "<busconfig><fork/></busconfig><!DOCTYPE busconfig>",
        "&#32;<![CDATA[ ]]><busconfig><fork/></busconfig>&#10;<![CDATA[\n]]>",
    ] {
        assert_eq!(summary(&element(document)), "fork", "{document:?}");
    }
    assert!(parse("<busconfig/>").elements().is_empty());
}

/// A root element other than `<busconfig>` is ignored, along with its content, and so are the
/// attributes of `<busconfig>`, which takes none.
#[test]
fn the_root_element_is_busconfig() {
    for document in [
        "<foo><fork/></foo>",
        "<Busconfig><fork/></Busconfig>",
        "<bus'config><fork/></bus'config>",
        "<x:busconfig><fork/></x:busconfig>",
        "<foo><busconfig><fork/></busconfig></foo>",
    ] {
        let config = parse_ignoring(document, 1);
        assert!(config.elements().is_empty(), "{document:?}");
    }
    let config = parse_ignoring(r#"<busconfig foo="bar"><fork/></busconfig>"#, 1);
    assert_eq!(summaries(&config), ["fork"]);
}

/// No element and no text follows the root element, as XML requires.
#[test]
fn nothing_follows_the_root_element() {
    for document in [
        "<busconfig><fork/></busconfig><busconfig><syslog/></busconfig>",
        "<busconfig><fork/></busconfig><fork/>",
        "<busconfig><fork/></busconfig>junk",
        "<busconfig><fork/></busconfig><![CDATA[x]]>",
        "<busconfig><fork/></busconfig>&#65;",
        "<busconfig><fork/></busconfig></busconfig>",
        "<foo/><busconfig><fork/></busconfig>",
    ] {
        assert_fails(document);
    }
}

#[test]
fn a_document_without_a_well_formed_root_element_is_rejected() {
    for document in [
        "",
        " \n",
        r#"<!DOCTYPE busconfig PUBLIC "x" "y">"#,
        "junk<busconfig><fork/></busconfig>",
        "</busconfig>",
        "<busconfig><fork/>",
        "<busconfig><fork></syslog></busconfig>",
        "<busconfig><fork></Fork></busconfig>",
        "<busconfig><!-- c </busconfig>",
        "< busconfig/>",
        "<busconfig foo=bar/>",
    ] {
        assert_fails(document);
    }
}

/// An element that `<busconfig>` doesn't take is ignored, along with its content, which must still
/// be well-formed, and so is text.
#[test]
fn unknown_elements_and_text_in_busconfig_are_ignored() {
    for content in [
        "<foo/>",
        "<Fork/>",
        "<keep-umask/>",
        "<x:fork/>",
        r#"<foo bar="baz"><fork/>text<foo/></foo>"#,
        // Elements that stand elsewhere, which dbus-broker, unlike this, ignores without a
        // warning.
        "<busconfig/>",
        r#"<allow own="x"/>"#,
        r#"<associate own="x" context="c"/>"#,
        "hello",
        "<![CDATA[hello]]>",
        "&#65;",
    ] {
        let document = busconfig(&format!("{content}<syslog/>"));
        let config = parse_ignoring(&document, 1);
        assert_eq!(summaries(&config), ["syslog"], "{content:?}");
    }
    for content in [
        " \n\t\r\n",
        "&#32;&#10;&#x9;&#13;",
        "<![CDATA[ ]]>",
        "<!-- c -->",
        "<?pi x?>",
    ] {
        assert!(
            parse(&busconfig(content)).elements().is_empty(),
            "{content:?}"
        );
    }
    for content in [
        // Malformed markup, rather than a comment, a CDATA section or a declaration.
        "<!- c -->",
        "<![CDATA [x]]>",
        "<!ELEMENT fork ANY>",
        // An element that is ignored, but not well-formed.
        "<foo><a></b></foo>",
        "<foo>a & b</foo>",
        "<foo>&bar;</foo>",
        r#"<foo a="1" a="2"/>"#,
        "<foo><!-- c </foo>",
        "<foo>",
    ] {
        assert_fails(&busconfig(content));
    }
}

/// An element that is ignored is read through its end without recursion, however deep its content
/// nests.
#[test]
fn deeply_nested_content_is_ignored() {
    let depth = 100_000;
    let nested = format!("{}{}", "<foo>".repeat(depth), "</foo>".repeat(depth));
    let document = busconfig(&format!("{nested}<fork/>"));
    let config = parse_ignoring(&document, 1);
    assert_eq!(summaries(&config), ["fork"]);
    let element = element_ignoring(&busconfig(&format!("<user>a{nested}b</user>")), 1);
    assert_eq!(text(&element), ("user", "ab"));
}

/// The elements that hold nothing take no attributes, and no content but whitespace, comments and
/// processing instructions: whatever else they have is ignored.
#[test]
fn elements_that_hold_nothing() {
    for (content, expected) in [
        ("<fork/>", "fork"),
        ("<keep_umask/>", "keep_umask"),
        ("<syslog/>", "syslog"),
        ("<allow_anonymous/>", "allow_anonymous"),
        (
            "<standard_session_servicedirs/>",
            "standard_session_servicedirs",
        ),
        (
            "<standard_system_servicedirs/>",
            "standard_system_servicedirs",
        ),
        ("<fork></fork>", "fork"),
        ("<fork> \n\t\r\n</fork>", "fork"),
        ("<fork>&#32;&#10;&#x9;&#13;</fork>", "fork"),
        ("<fork><![CDATA[ ]]></fork>", "fork"),
        ("<fork><!-- c --><?pi x?></fork>", "fork"),
    ] {
        assert_eq!(
            summary(&element(&busconfig(content))),
            expected,
            "{content:?}"
        );
    }
    for (content, expected, num_warnings) in [
        ("<fork>yes</fork>", "fork", 1),
        (
            "<allow_anonymous>yes</allow_anonymous>",
            "allow_anonymous",
            1,
        ),
        ("<fork>&#65;</fork>", "fork", 1),
        ("<fork><![CDATA[x]]></fork>", "fork", 1),
        // Whitespace is ASCII's, and a form feed is none.
        ("<fork>\u{a0}</fork>", "fork", 1),
        ("<fork>&#xA0;</fork>", "fork", 1),
        ("<fork>\u{c}</fork>", "fork", 1),
        ("<syslog><keep_umask/></syslog>", "syslog", 1),
        ("<fork><fork/></fork>", "fork", 1),
        (r#"<keep_umask foo="bar"/>"#, "keep_umask", 1),
        (r#"<fork a="1" b="2">x<y/></fork>"#, "fork", 4),
    ] {
        let element = element_ignoring(&busconfig(content), num_warnings);
        assert_eq!(summary(&element), expected, "{content:?}");
    }
    for content in [
        "<fork>a & b</fork>",
        "<fork><a></b></fork>",
        "<fork><a>",
        "<fork><!-- c </fork>",
    ] {
        assert_fails(&busconfig(content));
    }
}

/// Each element of text gives its text, which may be blank or empty. It takes no attributes, and
/// its text is all that its character data and CDATA sections hold, around any elements in it,
/// which are ignored.
#[test]
fn elements_of_text_take_their_text() {
    for (content, expected) in [
        ("<user>messagebus</user>", ("user", "messagebus")),
        ("<type>system</type>", ("type", "system")),
        // The buses take any type of bus, and leave checking it to whatever asks.
        ("<type> System </type>", ("type", " System ")),
        ("<type>sys&#116;em</type>", ("type", "system")),
        ("<type>sys<!-- c -->tem</type>", ("type", "system")),
        ("<type><![CDATA[session]]></type>", ("type", "session")),
        (
            "<listen>unix:path=/tmp/a&amp;b</listen>",
            ("listen", "unix:path=/tmp/a&b"),
        ),
        (
            "<listen>unix:<![CDATA[path=/tmp/x]]></listen>",
            ("listen", "unix:path=/tmp/x"),
        ),
        (
            "<listen>  unix:path=/tmp/x  </listen>",
            ("listen", "  unix:path=/tmp/x  "),
        ),
        (
            "<pidfile> /run/busd.pid </pidfile>",
            ("pidfile", " /run/busd.pid "),
        ),
        ("<auth>EXTERNAL</auth>", ("auth", "EXTERNAL")),
        (
            "<includedir> /nonexistent </includedir>",
            ("includedir", " /nonexistent "),
        ),
        (
            "<servicedir>/usr/share/dbus-1/services</servicedir>",
            ("servicedir", "/usr/share/dbus-1/services"),
        ),
        (
            "<servicehelper>/usr/libexec/helper</servicehelper>",
            ("servicehelper", "/usr/libexec/helper"),
        ),
        ("<user> </user>", ("user", " ")),
        ("<user>&#32;</user>", ("user", " ")),
        ("<user><![CDATA[ ]]></user>", ("user", " ")),
    ] {
        assert_eq!(text(&element(&busconfig(content))), expected, "{content:?}");
    }
    for name in [
        "user",
        "type",
        "listen",
        "pidfile",
        "auth",
        "includedir",
        "servicedir",
        "servicehelper",
        "include",
    ] {
        for (content, expected, num_warnings) in [
            (format!("<{name}/>"), "", 0),
            (format!("<{name}></{name}>"), "", 0),
            (
                format!("<{name}><!-- c --><?pi x?><![CDATA[]]></{name}>"),
                "",
                0,
            ),
            (format!("<{name}>a<b/>c</{name}>"), "ac", 1),
            (format!("<{name}><b>x</b></{name}>"), "", 1),
            (format!("<{name}><b/>a<c/></{name}>"), "a", 2),
            (format!(r#"<{name} foo="bar">a</{name}>"#), "a", 1),
        ] {
            let element = element_ignoring(&busconfig(&content), num_warnings);
            assert_eq!(text(&element), (name, expected), "{content:?}");
        }
    }
}

/// The text of an element is its value as it stands, untrimmed, but for references, CDATA
/// sections, comments and processing instructions, and line ends, which XML folds to `\n`.
#[test]
fn element_text_is_taken_as_it_stands() {
    for (text, expected) in [
        ("alice", "alice"),
        (" alice ", " alice "),
        ("   ", "   "),
        ("\n", "\n"),
        ("a\tb", "a\tb"),
        ("a\r\nb", "a\nb"),
        ("a\rb", "a\nb"),
        ("ünïcödé", "ünïcödé"),
        // A character that XML leaves out is taken as it stands, unless a reference stands for it.
        // dbus-daemon and dbus-broker reject it either way.
        ("a\u{1}b", "a\u{1}b"),
        ("a>b", "a>b"),
        ("a&amp;b", "a&b"),
        ("&lt;&gt;&quot;&apos;", "<>\"'"),
        ("&#65;", "A"),
        ("&#x41;", "A"),
        ("a<!-- c -->b", "ab"),
        ("a<?pi x?>b", "ab"),
        ("a<![CDATA[<b>&amp;]]>c", "a<b>&amp;c"),
        ("<![CDATA[a\r\nb\rc]]>", "a\nb\nc"),
        ("a&#13;&#10;b", "a\r\nb"),
    ] {
        assert_eq!(user(text), expected, "{text:?}");
    }
}

#[test]
fn malformed_element_text_is_rejected() {
    for text in [
        "a & b",
        "a&amp b",
        "&foo;",
        "&#0;",
        "&#1;",
        "&#xD800;",
        "&#x110000;",
        "&#+65;",
        "&#X41;",
    ] {
        assert_fails(&busconfig(&format!("<user>{text}</user>")));
    }
}

/// A document is read as XML 1.0, whatever version its declaration names, as dbus-daemon reads it:
/// NEL and U+2028, which XML 1.1 takes for line ends, are characters like any other, and the
/// control characters that XML 1.1 lets references stand for, such as `&#1;`, are errors.
#[test]
fn documents_are_read_as_xml_1_0_whatever_version_they_name() {
    let xml_1_1 =
        |content: &str| format!(r#"<?xml version="1.1"?><busconfig>{content}</busconfig>"#);
    assert_eq!(
        text(&element(&xml_1_1(
            "<user>a\u{85}b\u{2028}c\r\u{85}d</user>"
        ))),
        ("user", "a\u{85}b\u{2028}c\n\u{85}d"),
    );
    assert_eq!(
        rule(&xml_1_1(
            "<policy context=\"default\"><allow own=\"a\u{2028}b\"/></policy>"
        ))
        .kind(),
        &RuleKind::Own(str("a\u{2028}b")),
    );
    // Nor are they whitespace, so they are text, which `<busconfig>` takes none of.
    for content in ["\u{2028}<fork/>", "<fork/>\u{85}"] {
        let document = xml_1_1(content);
        let config = parse_ignoring(&document, 1);
        assert_eq!(summaries(&config), ["fork"], "{content:?}");
    }
    assert_fails(&xml_1_1("<user>&#1;</user>"));
}

/// Attribute values may be quoted either way, take references, and have their whitespace
/// characters turned into spaces, as XML requires: only a reference keeps one as it is.
#[test]
fn attribute_values_are_unescaped_and_normalized() {
    for (attribute, expected) in [
        ("own='x'", "x"),
        ("own = \"x\"", "x"),
        (r#"own='a"b'"#, "a\"b"),
        ("own=\"a'b\"", "a'b"),
        (r#"own="a>b""#, "a>b"),
        // dbus-daemon and dbus-broker, as XML requires, take no `<` in a value.
        (r#"own="a<b""#, "a<b"),
        (r#"own="a&amp;b&#65;&lt;&#x42;""#, "a&bA<B"),
        ("own=\"a\nb\tc\"", "a b c"),
        ("own=\"a\r\nb\"", "a b"),
        ("own=\"a\rb\"", "a b"),
        ("own=\"a&#10;b\"", "a\nb"),
        (r#"own="""#, ""),
    ] {
        let document = policy(&format!("<allow {attribute}/>"));
        assert_eq!(
            rule(&document).kind(),
            &RuleKind::Own(str(expected)),
            "{attribute:?}"
        );
    }
}

/// An element takes the attributes that dbus-daemon(1) gives it: the others are ignored. Each is
/// given once, with a name and a quoted value whose references are valid. A reference to an entity
/// that the document type declaration declares is an error, though dbus-daemon resolves it.
#[test]
fn elements_take_the_attributes_that_they_know() {
    for attributes in [
        r#"own="x" foo="y""#,
        r#"OWN="y" own="x""#,
        r#"own="x" x:own="y""#,
        r#"xmlns:x="urn:x" own="x""#,
    ] {
        let document = policy(&format!("<allow {attributes}/>"));
        assert_eq!(
            rule_ignoring(&document, 1).kind(),
            &RuleKind::Own(str("x")),
            "{attributes:?}"
        );
    }
    // Without the attribute that it doesn't take, the rule has none that makes it one, so it is
    // ignored too.
    let policy = policy_ignoring(&policy(r#"<allow OWN="x"/>"#), 2);
    assert!(policy.rules().is_empty());
    for (content, expected) in [
        (
            r#"<policy context="default" foo="bar"><allow own="x"/></policy>"#,
            "policy default: 1",
        ),
        (r#"<fork xmlns:x="urn:x"/>"#, "fork"),
        (
            r#"<limit name="auth_timeout" foo="bar">1</limit>"#,
            "limit AuthTimeout 1",
        ),
        (r#"<include foo="bar">x.conf</include>"#, "include x.conf"),
        (r#"<selinux foo="bar"/>"#, "selinux: 0"),
        (r#"<apparmor foo="bar"/>"#, "apparmor None"),
    ] {
        let element = element_ignoring(&busconfig(content), 1);
        assert_eq!(summary(&element), expected, "{content:?}");
    }

    for attributes in [
        r#"own="x" own="y""#,
        r#"own="a&foo;b""#,
        r#"own="a & b""#,
        r#"own="&#0;""#,
        "own=x",
        "own",
        r#"own "x""#,
        r#"="x" own="y""#,
        r#"own="x"log="true""#,
    ] {
        assert_fails(&busconfig(&format!(
            r#"<policy context="default"><allow {attributes}/></policy>"#
        )));
    }
    for content in [
        r#"<fork foo="a" foo="b"/>"#,
        r#"<syslog foo="&bar;"/>"#,
        r#"<auth foo="a & b">EXTERNAL</auth>"#,
        r#"<keep_umask foo"bar"/>"#,
        r#"<user foo="&#0;">alice</user>"#,
        r#"<limit name="auth_timeout" name="reply_timeout">1</limit>"#,
    ] {
        assert_fails(&busconfig(content));
    }
    assert_fails(
        r#"<!DOCTYPE busconfig [<!ENTITY flag "true">]><busconfig><policy context="default">
             <allow own="x" log="&flag;"/>
           </policy></busconfig>"#,
    );
}

/// An `<include>` gives the path of its file, as it stands, and its options, `yes` or `no`, each
/// `no` where it is missing, or where its value is neither.
#[test]
fn includes() {
    let include = |content: &str, num_warnings| {
        let Element::Include(include) = element_ignoring(&busconfig(content), num_warnings) else {
            panic!("{content:?} should be an include");
        };

        include
    };
    let options = |include: &Include<'_>| {
        [
            include.ignore_missing(),
            include.if_selinux_enabled(),
            include.selinux_root_relative(),
        ]
    };
    let plain = include("<include>local.conf</include>", 0);
    assert_eq!(plain.path(), "local.conf");
    assert_eq!(options(&plain), [false; 3]);
    let all = include(
        r#"<include ignore_missing="yes" if_selinux_enabled="yes"
                    selinux_root_relative="yes"> contexts/dbus_contexts </include>"#,
        0,
    );
    assert_eq!(all.path(), " contexts/dbus_contexts ");
    assert_eq!(options(&all), [true; 3]);
    let none = include(
        r#"<include ignore_missing="no" if_selinux_enabled="no"
                    selinux_root_relative="no">x.conf</include>"#,
        0,
    );
    assert_eq!(options(&none), [false; 3]);
    assert_eq!(
        options(&include(
            r#"<include if_selinux_enabled="yes">x.conf</include>"#,
            0,
        )),
        [false, true, false],
    );
    for value in ["", " yes ", "Yes", "true", "1", "maybe"] {
        let content = format!(r#"<include ignore_missing="{value}">x.conf</include>"#);
        let include = include(&content, 1);
        assert_eq!(
            (include.path(), options(&include)),
            ("x.conf", [false; 3]),
            "{value:?}"
        );
    }
}

/// A policy applies to the clients that an attribute says, and holds `<allow>` and `<deny>` rules
/// alone: whatever else it holds is ignored.
#[test]
fn policies() {
    for (attribute, expected) in [
        (r#"context="default""#, PolicyContext::Default),
        (r#"context="mandatory""#, PolicyContext::Mandatory),
        (r#"user="root""#, PolicyContext::User(str("root"))),
        (r#"user="0""#, PolicyContext::User(str("0"))),
        (r#"group="adm""#, PolicyContext::Group(str("adm"))),
        // The bus looks the user and the group up, and ignores a policy of one it doesn't know.
        (r#"user="""#, PolicyContext::User(str(""))),
        (r#"at_console="true""#, PolicyContext::AtConsole(true)),
        (r#"at_console="false""#, PolicyContext::AtConsole(false)),
    ] {
        let document = busconfig(&format!(r#"<policy {attribute}><allow own="x"/></policy>"#));
        let policy = policy_of(&document);
        assert_eq!(policy.context(), &expected, "{attribute:?}");
        assert_eq!(policy.rules().len(), 1, "{attribute:?}");
    }
    // Of several such attributes, the last one counts, and the others are ignored, as in
    // dbus-broker. An attribute whose value isn't one that it takes is ignored.
    for (attributes, expected, num_warnings) in [
        (
            r#"context="default" user="root""#,
            PolicyContext::User(str("root")),
            1,
        ),
        (
            r#"user="root" context="default""#,
            PolicyContext::Default,
            1,
        ),
        (
            r#"user="root" group="adm""#,
            PolicyContext::Group(str("adm")),
            1,
        ),
        (
            r#"at_console="true" context="mandatory""#,
            PolicyContext::Mandatory,
            1,
        ),
        (
            r#"context="mandatory" at_console="yes""#,
            PolicyContext::Mandatory,
            1,
        ),
        (
            r#"foo="bar" context="default" bar="baz""#,
            PolicyContext::Default,
            2,
        ),
    ] {
        let document = busconfig(&format!(
            r#"<policy {attributes}><allow own="x"/></policy>"#
        ));
        let policy = policy_ignoring(&document, num_warnings);
        assert_eq!(policy.context(), &expected, "{attributes:?}");
        assert_eq!(policy.rules().len(), 1, "{attributes:?}");
    }
    // A policy that doesn't say whom it applies to is ignored, along with its rules.
    for (attributes, num_warnings) in [
        ("", 1),
        (r#"foo="bar""#, 2),
        (r#"context=" default ""#, 2),
        (r#"context="Default""#, 2),
        (r#"context="console""#, 2),
        (r#"at_console="yes""#, 2),
    ] {
        let document = busconfig(&format!(
            r#"<policy {attributes}><allow own="x"/><foo/>text</policy>"#
        ));
        let config = parse_ignoring(&document, num_warnings);
        assert!(config.elements().is_empty(), "{attributes:?}");
    }
    assert_fails(&busconfig(
        r#"<policy context="default" context="mandatory"/>"#,
    ));

    for (rules, expected, num_warnings) in [
        ("", vec![], 0),
        (" \n<!-- c --><![CDATA[ ]]><?pi?>&#32;", vec![], 0),
        (
            r#"<!-- c --><allow own="x"/><!-- c -->"#,
            vec![(Access::Allow, RuleKind::Own(str("x")))],
            0,
        ),
        (
            r#"<allow own="x"   /><deny own="y"></deny><deny own="z"> </deny>"#,
            vec![
                (Access::Allow, RuleKind::Own(str("x"))),
                (Access::Deny, RuleKind::Own(str("y"))),
                (Access::Deny, RuleKind::Own(str("z"))),
            ],
            0,
        ),
        ("hello", vec![], 1),
        ("&#65;", vec![], 1),
        ("<![CDATA[x]]>", vec![], 1),
        ("<foo/>", vec![], 1),
        (r#"<policy user="x"/>"#, vec![], 1),
        (r#"<Allow own="x"/>"#, vec![], 1),
        (
            r#"<allow own="x">text</allow>"#,
            vec![(Access::Allow, RuleKind::Own(str("x")))],
            1,
        ),
        (
            r#"<allow own="x"><deny own="y"/></allow>"#,
            vec![(Access::Allow, RuleKind::Own(str("x")))],
            1,
        ),
        (
            r#"<allow own="x"/>junk<deny own="y"/>"#,
            vec![
                (Access::Allow, RuleKind::Own(str("x"))),
                (Access::Deny, RuleKind::Own(str("y"))),
            ],
            1,
        ),
    ] {
        let policy = policy_ignoring(&policy(rules), num_warnings);
        let got: Vec<_> = policy
            .rules()
            .iter()
            .map(|rule| (rule.access(), rule.kind().clone()))
            .collect();
        assert_eq!(got, expected, "{rules:?}");
    }
    assert!(
        policy_of(&busconfig(r#"<policy context="default"/>"#))
            .rules()
            .is_empty()
    );
}

/// A rule is about sending messages, receiving them, owning names, or connecting, as its attributes
/// say. Names, `*` among them, stand as they are written.
#[test]
fn rules() {
    for (attributes, expected) in [
        (r#"own="org.example""#, RuleKind::Own(str("org.example"))),
        (r#"own="*""#, RuleKind::Own(str("*"))),
        (
            r#"own_prefix="org.example""#,
            RuleKind::OwnPrefix(str("org.example")),
        ),
        (r#"own_prefix="*""#, RuleKind::OwnPrefix(str("*"))),
        (r#"user="alice""#, RuleKind::User(str("alice"))),
        (r#"user="*""#, RuleKind::User(str("*"))),
        (r#"group="wheel""#, RuleKind::Group(str("wheel"))),
        // `log` goes with any rule, but only a rule about sending takes it.
        (r#"own="x" log="true""#, RuleKind::Own(str("x"))),
    ] {
        let document = policy(&format!("<deny {attributes}/>"));
        let rule = rule(&document);
        assert_eq!(rule.access(), Access::Deny, "{attributes:?}");
        assert_eq!(rule.kind(), &expected, "{attributes:?}");
    }

    let rule_of = |attributes: &str| rule(&policy(&format!("<allow {attributes}/>")));
    let send = send_rule(&rule_of(
        r#"send_interface="org.example.I" send_member="M" send_destination="org.example"
           send_path="/org/example" send_type="method_call" send_requested_reply="false"
           send_broadcast="false" eavesdrop="true" min_fds="1" max_fds="2" log="true""#,
    ));
    assert_eq!(send.interface(), Some("org.example.I"));
    assert_eq!(send.member(), Some("M"));
    assert_eq!(send.error(), None);
    assert_eq!(send.destination(), Some("org.example"));
    assert_eq!(send.destination_prefix(), None);
    assert_eq!(send.path(), Some("/org/example"));
    assert_eq!(send.message_type(), Some(MessageType::MethodCall));
    assert_eq!(send.requested_reply(), Some(false));
    assert_eq!(send.broadcast(), Some(false));
    assert_eq!(send.eavesdrop(), Some(true));
    assert_eq!(send.min_fds(), Some(1));
    assert_eq!(send.max_fds(), Some(2));
    assert!(send.log());
    let send = send_rule(&rule_of(
        r#"send_error="org.example.Error" send_destination_prefix="org.example""#,
    ));
    assert_eq!(send.interface(), None);
    assert_eq!(send.member(), None);
    assert_eq!(send.error(), Some("org.example.Error"));
    assert_eq!(send.destination(), None);
    assert_eq!(send.destination_prefix(), Some("org.example"));
    assert_eq!(send.path(), None);
    assert_eq!(send.message_type(), None);
    assert_eq!(send.requested_reply(), None);
    assert_eq!(send.broadcast(), None);
    assert_eq!(send.eavesdrop(), None);
    assert_eq!(send.min_fds(), None);
    assert_eq!(send.max_fds(), None);
    assert!(!send.log());
    let send = send_rule(&rule_of(r#"send_member="M" send_path="*""#));
    assert_eq!(send.path(), Some("*"));
    let send = send_rule(&rule_of(
        r#"send_broadcast="true" send_destination="*" send_type="*""#,
    ));
    assert_eq!(send.broadcast(), Some(true));
    assert_eq!(send.destination(), Some("*"));
    assert_eq!(send.message_type(), Some(MessageType::Any));
    // `eavesdrop` goes with the rule that the other attributes make, about receiving without them.
    assert_eq!(
        send_rule(&rule_of(r#"send_type="signal" eavesdrop="false""#)).eavesdrop(),
        Some(false),
    );
    for (attribute, log, num_warnings) in [
        (r#"log="true""#, true, 0),
        (r#"log="false""#, false, 0),
        (r#"log="yes""#, false, 1),
        (r#"log="""#, false, 1),
    ] {
        let document = policy(&format!(r#"<allow send_type="signal" {attribute}/>"#));
        let send = send_rule(&rule_ignoring(&document, num_warnings));
        assert_eq!(send.log(), log, "{attribute:?}");
    }

    let receive = receive_rule(&rule_of(
        r#"receive_interface="org.example.I" receive_member="M" receive_sender="org.example"
           receive_path="/org/example" receive_type="signal" receive_requested_reply="true"
           eavesdrop="false" min_fds="0" max_fds="33554432" log="true""#,
    ));
    assert_eq!(receive.interface(), Some("org.example.I"));
    assert_eq!(receive.member(), Some("M"));
    assert_eq!(receive.error(), None);
    assert_eq!(receive.sender(), Some("org.example"));
    assert_eq!(receive.path(), Some("/org/example"));
    assert_eq!(receive.message_type(), Some(MessageType::Signal));
    assert_eq!(receive.requested_reply(), Some(true));
    assert_eq!(receive.eavesdrop(), Some(false));
    assert_eq!(receive.min_fds(), Some(0));
    assert_eq!(receive.max_fds(), Some(1 << 25));
    let receive = receive_rule(&rule_of(r#"receive_error="*""#));
    assert_eq!(receive.error(), Some("*"));
    assert_eq!(receive.interface(), None);
    assert_eq!(receive.member(), None);
    assert_eq!(receive.sender(), None);
    assert_eq!(receive.path(), None);
    assert_eq!(receive.message_type(), None);
    assert_eq!(receive.requested_reply(), None);
    assert_eq!(receive.eavesdrop(), None);
    assert_eq!(receive.min_fds(), None);
    assert_eq!(receive.max_fds(), None);
    assert_eq!(
        receive_rule(&rule_of(r#"eavesdrop="true""#)).eavesdrop(),
        Some(true),
    );
}

/// A rule is about one thing, as dbus-broker has it: `user` or `group` make a rule about
/// connecting, or else `own` or `own_prefix` one about owning names, or else a `send_*` attribute
/// one about sending messages, or else a `receive_*` attribute or `eavesdrop` one about receiving
/// them. A rule of the attributes of several of these, or of none, is ignored. Unlike dbus-daemon,
/// the parser takes any attributes of one kind together.
#[test]
fn rules_are_about_one_thing() {
    for attributes in [
        // About nothing.
        "",
        r#"log="true""#,
        r#"max_fds="1""#,
        r#"min_fds="1" max_fds="2""#,
        // About several things.
        r#"own="a" own_prefix="b""#,
        r#"own="a" user="b""#,
        r#"user="a" group="b""#,
        r#"user="a" send_type="signal""#,
        r#"group="a" receive_type="signal""#,
        r#"own="a" send_type="signal""#,
        r#"own_prefix="a" receive_type="signal""#,
        r#"send_type="signal" receive_type="signal""#,
        r#"send_destination="*" receive_sender="*""#,
    ] {
        let policy = policy_ignoring(&policy(&format!("<allow {attributes}/>")), 1);
        assert!(policy.rules().is_empty(), "{attributes:?}");
    }
    // `eavesdrop`, `min_fds`, `max_fds` and `log` go with a rule of any kind.
    for (attributes, expected) in [
        (r#"own="a" eavesdrop="true""#, RuleKind::Own(str("a"))),
        (r#"user="a" max_fds="1""#, RuleKind::User(str("a"))),
        (
            r#"group="a" min_fds="1" log="true""#,
            RuleKind::Group(str("a")),
        ),
    ] {
        let rule = rule(&policy(&format!("<allow {attributes}/>")));
        assert_eq!(rule.kind(), &expected, "{attributes:?}");
    }
    for attributes in [
        // A member without an interface or a path, which dbus-daemon rejects.
        r#"send_member="M""#,
        r#"send_member="M" send_destination="org.example""#,
        r#"receive_member="M""#,
        r#"receive_member="*" receive_sender="*""#,
        // Attributes that match no message together, which dbus-daemon rejects.
        r#"send_error="E" send_interface="I""#,
        r#"send_error="E" send_member="M" send_path="/""#,
        r#"send_error="*" send_interface="*""#,
        r#"send_destination="a" send_destination_prefix="b""#,
        r#"send_destination="*" send_destination_prefix="*""#,
        r#"receive_error="E" receive_interface="I""#,
        r#"receive_error="E" receive_member="M" receive_path="/""#,
        r#"send_broadcast="true" send_destination="org.example""#,
        // Attributes that dbus-daemon takes together too.
        r#"send_broadcast="false" send_destination="org.example""#,
        r#"send_broadcast="true" send_destination_prefix="org.example""#,
        r#"send_error="E" send_path="/" send_destination="org.example""#,
        r#"receive_error="E" receive_sender="org.example""#,
        r#"send_type="signal" eavesdrop="true" max_fds="1" min_fds="0" log="true""#,
    ] {
        let _ = rule(&policy(&format!("<allow {attributes}/>")));
    }
}

/// Values are taken exactly: booleans are `true` or `false`, and the types of messages are those
/// of D-Bus, or `*` for any. Any other value is ignored.
#[test]
fn typed_attribute_values() {
    for (attributes, expected) in [
        (r#"send_type="method_call""#, MessageType::MethodCall),
        (r#"send_type="method_return""#, MessageType::MethodReturn),
        (r#"send_type="signal""#, MessageType::Signal),
        (r#"send_type="error""#, MessageType::Error),
        (r#"send_type="*""#, MessageType::Any),
    ] {
        let document = policy(&format!("<allow {attributes}/>"));
        assert_eq!(
            send_rule(&rule(&document)).message_type(),
            Some(expected),
            "{attributes:?}"
        );
    }
    for (attribute, other) in [
        ("send_type", "send_path"),
        ("send_broadcast", "send_path"),
        ("send_requested_reply", "send_path"),
        ("receive_type", "receive_path"),
        ("receive_requested_reply", "receive_path"),
        ("eavesdrop", "receive_path"),
    ] {
        let expected = rule(&policy(&format!(r#"<allow {other}="/"/>"#)));
        for value in [
            "",
            " true ",
            " signal ",
            "1",
            "0",
            "yes",
            "TRUE",
            "False",
            "Signal",
            "method-call",
            "invalid",
        ] {
            let document = policy(&format!(r#"<allow {other}="/" {attribute}="{value}"/>"#));
            assert_eq!(
                rule_ignoring(&document, 1),
                expected,
                "{attribute}={value:?}"
            );
        }
        // Without the other attribute, the rule has nothing that makes it one, so it is ignored
        // too.
        let document = policy(&format!(r#"<allow {attribute}="invalid"/>"#));
        assert!(
            policy_ignoring(&document, 2).rules().is_empty(),
            "{attribute}"
        );
    }
}

/// Numbers are decimal, which whitespace may surround, and a `+` stand before. Unlike dbus-daemon,
/// which reads them as C's `strtol` does, in base 0, the parser takes no other base, and nothing
/// after the digits but whitespace, which dbus-broker doesn't take there.
#[test]
fn numbers() {
    for (value, expected) in [
        ("12", 12),
        (" \t\n12", 12),
        ("12 ", 12),
        ("+12", 12),
        ("012", 12),
        ("0000000000000000000000000017", 17),
        ("33554432", 1 << 25),
        ("18446744073709551615", u64::MAX),
    ] {
        let document = policy(&format!(
            r#"<allow receive_type="signal" max_fds="{value}"/>"#
        ));
        let receive = receive_rule(&rule(&document));
        assert_eq!(receive.max_fds(), Some(expected), "{value:?}");
    }
    for value in [
        "",
        " ",
        "x",
        "-1",
        "-0",
        "- 1",
        "+-1",
        "--1",
        "12abc",
        "1.5",
        "0x1F",
        "0x",
        "18446744073709551616",
        "99999999999999999999",
        "\u{a0}1",
        "１",
    ] {
        for attribute in ["max_fds", "min_fds"] {
            let document = policy(&format!(
                r#"<allow send_type="signal" {attribute}="{value}"/>"#
            ));
            let send = send_rule(&rule_ignoring(&document, 1));
            assert_eq!(
                (send.min_fds(), send.max_fds()),
                (None, None),
                "{attribute}={value:?}"
            );
        }
    }
}

/// A limit has a name that dbus-daemon knows, and a number: one that lacks either is ignored.
#[test]
fn limits() {
    for (name, expected) in [
        ("max_incoming_bytes", LimitName::MaxIncomingBytes),
        ("max_incoming_unix_fds", LimitName::MaxIncomingUnixFds),
        ("max_outgoing_bytes", LimitName::MaxOutgoingBytes),
        ("max_outgoing_unix_fds", LimitName::MaxOutgoingUnixFds),
        ("max_message_size", LimitName::MaxMessageSize),
        ("max_message_unix_fds", LimitName::MaxMessageUnixFds),
        ("service_start_timeout", LimitName::ServiceStartTimeout),
        ("auth_timeout", LimitName::AuthTimeout),
        ("pending_fd_timeout", LimitName::PendingFdTimeout),
        ("reply_timeout", LimitName::ReplyTimeout),
        (
            "max_completed_connections",
            LimitName::MaxCompletedConnections,
        ),
        (
            "max_incomplete_connections",
            LimitName::MaxIncompleteConnections,
        ),
        ("max_connections_per_user", LimitName::MaxConnectionsPerUser),
        (
            "max_pending_service_starts",
            LimitName::MaxPendingServiceStarts,
        ),
        ("max_names_per_connection", LimitName::MaxNamesPerConnection),
        (
            "max_match_rules_per_connection",
            LimitName::MaxMatchRulesPerConnection,
        ),
        (
            "max_replies_per_connection",
            LimitName::MaxRepliesPerConnection,
        ),
        ("max_containers", LimitName::MaxContainers),
        ("max_containers_per_user", LimitName::MaxContainersPerUser),
        (
            "max_container_metadata_bytes",
            LimitName::MaxContainerMetadataBytes,
        ),
        (
            "max_connections_per_container",
            LimitName::MaxConnectionsPerContainer,
        ),
    ] {
        let limit = limit(name, "16");
        assert_eq!((limit.name(), limit.value()), (expected, 16), "{name}");
    }
    for (value, expected) in [
        ("0", 0),
        (" 5\n", 5),
        ("<![CDATA[7]]>", 7),
        ("18446744073709551615", u64::MAX),
    ] {
        assert_eq!(limit("auth_timeout", value).value(), expected, "{value:?}");
    }
    // The text around the elements of a limit, which are ignored, is its value.
    let element = element_ignoring(
        &busconfig(r#"<limit name="auth_timeout">1<x/>2</limit>"#),
        1,
    );
    assert_eq!(summary(&element), "limit AuthTimeout 12");

    for (content, num_warnings) in [
        ("<limit>1</limit>", 1),
        (r#"<limit foo="auth_timeout">1</limit>"#, 2),
        (r#"<limit name="">1</limit>"#, 1),
        (r#"<limit name="max_fds">1</limit>"#, 1),
        (r#"<limit name="Auth_timeout">1</limit>"#, 1),
        (r#"<limit name="auth_timeout"/>"#, 1),
        (r#"<limit name="auth_timeout"><!-- c --></limit>"#, 1),
        (r#"<limit name="auth_timeout"> </limit>"#, 1),
        (r#"<limit name="auth_timeout">-1</limit>"#, 1),
        (r#"<limit name="auth_timeout">x</limit>"#, 1),
        (r#"<limit name="auth_timeout">0x10</limit>"#, 1),
        (r#"<limit name="auth_timeout"> 5 seconds</limit>"#, 1),
        (
            r#"<limit name="auth_timeout">18446744073709551616</limit>"#,
            1,
        ),
    ] {
        let document = busconfig(content);
        let config = parse_ignoring(&document, num_warnings);
        assert!(config.elements().is_empty(), "{content:?}");
    }
}

/// `<selinux>` holds the contexts of names, and `<apparmor>` says whether the bus applies
/// AppArmor's policy.
#[test]
fn security_modules() {
    let associations = |content: &str, num_warnings| {
        let Element::Selinux(selinux) = element_ignoring(&busconfig(content), num_warnings) else {
            panic!("{content:?} should be a `<selinux>`");
        };
        let associations: Vec<_> = selinux
            .associations()
            .iter()
            .map(|associate| (associate.own().to_owned(), associate.context().to_owned()))
            .collect();

        associations
    };
    assert_eq!(
        associations(
            r#"<selinux>
                 <associate own="org.example.A" context="a_t"/>
                 <!-- c -->
                 <associate own="*" context="b_t"></associate>
               </selinux>"#,
            0,
        ),
        [
            ("org.example.A".to_owned(), "a_t".to_owned()),
            ("*".to_owned(), "b_t".to_owned()),
        ],
    );
    assert!(associations("<selinux> </selinux>", 0).is_empty());
    for (content, num_associations, num_warnings) in [
        ("<selinux>text</selinux>", 0, 1),
        ("<selinux><foo/></selinux>", 0, 1),
        (r#"<selinux><associate own="a"/></selinux>"#, 0, 1),
        (r#"<selinux><associate context="c"/></selinux>"#, 0, 1),
        (
            r#"<selinux><associate own="a" context="c" foo="b"/></selinux>"#,
            1,
            1,
        ),
        (
            r#"<selinux><associate own="a" context="c">x</associate></selinux>"#,
            1,
            1,
        ),
        (
            r#"<selinux><associate own="a" context="c"><x/></associate></selinux>"#,
            1,
            1,
        ),
        (r#"<selinux><selinux/></selinux>"#, 0, 1),
    ] {
        assert_eq!(
            associations(content, num_warnings).len(),
            num_associations,
            "{content:?}"
        );
    }

    for (content, expected, num_warnings) in [
        ("<apparmor/>", None, 0),
        (
            r#"<apparmor mode="required"/>"#,
            Some(ApparmorMode::Required),
            0,
        ),
        (
            r#"<apparmor mode="enabled"/>"#,
            Some(ApparmorMode::Enabled),
            0,
        ),
        (
            r#"<apparmor mode="disabled"> </apparmor>"#,
            Some(ApparmorMode::Disabled),
            0,
        ),
        (r#"<apparmor mode=""/>"#, None, 1),
        (r#"<apparmor mode="Enabled"/>"#, None, 1),
        (r#"<apparmor mode="enforce"/>"#, None, 1),
        (
            r#"<apparmor mode="enabled">enabled</apparmor>"#,
            Some(ApparmorMode::Enabled),
            1,
        ),
        (
            r#"<apparmor mode="disabled"><x/></apparmor>"#,
            Some(ApparmorMode::Disabled),
            1,
        ),
    ] {
        let Element::Apparmor(apparmor) = element_ignoring(&busconfig(content), num_warnings)
        else {
            panic!("{content:?} should be an `<apparmor>`");
        };
        assert_eq!(apparmor.mode(), expected, "{content:?}");
    }
}

/// Errors say what is wrong, and where: at the `<` of a tag that is wrong, and at the first
/// character of text that isn't whitespace.
#[test]
fn errors_say_what_and_where() {
    // Where the content of the root element starts.
    const CONTENT: usize = "<busconfig>".len();
    for (document, message, position) in [
        ("".to_owned(), "missing root element", 0),
        ("<!-- c -->\n".to_owned(), "missing root element", 11),
        (
            "\n\t stray<busconfig/>".to_owned(),
            "unexpected text before the root element",
            3,
        ),
        (
            "&#x20;stray<busconfig/>".to_owned(),
            "unexpected text before the root element",
            6,
        ),
        (
            "</busconfig>".to_owned(),
            "unexpected `</busconfig>` before the root element",
            0,
        ),
        (
            "<busconfig/> stray".to_owned(),
            "unexpected text after the root element",
            13,
        ),
        (
            "<busconfig/>&#9;<![CDATA[\n x]]>".to_owned(),
            "unexpected text after the root element",
            27,
        ),
        (
            "<busconfig/>\n<fork/>".to_owned(),
            "unexpected element `<fork>` after the root element",
            13,
        ),
        (
            "<foo/>\n<busconfig/>".to_owned(),
            "unexpected element `<busconfig>` after the root element",
            7,
        ),
        (
            "<busconfig/></busconfig>".to_owned(),
            "unexpected `</busconfig>` after the root element",
            12,
        ),
        ("<busconfig>".to_owned(), "missing `</busconfig>`", CONTENT),
        (
            busconfig("\n  <fork>\n"),
            "unexpected `</busconfig>` while parsing `<fork>`",
            CONTENT + 10,
        ),
        (
            busconfig("<foo><bar></foo>"),
            "unexpected `</foo>` while parsing `<bar>`",
            CONTENT + 10,
        ),
        (
            busconfig("\n<user>ünï &foo;</user>"),
            "unknown entity `&foo;`",
            CONTENT + 13,
        ),
    ] {
        let error = error(&document);
        assert_eq!(error.message(), message, "{document:?}");
        assert_eq!(error.position(), position, "{document:?}");
    }
}

/// Each part of a file that the parser ignores is logged as a warning, which says what the part is,
/// why it is ignored, and where it is: at the `<` of the element that it is or that has it, or at
/// the first character of text that isn't whitespace, on a line and in a column counted from 1.
#[cfg(feature = "tracing")]
#[test]
fn warnings_say_what_and_where() {
    for (document, expected) in [
        (
            "<foo><fork/></foo>".to_owned(),
            vec!["unexpected root element `<foo>` ignored at line 1, column 1"],
        ),
        (
            "\n <Busconfig/>".to_owned(),
            vec!["unexpected root element `<Busconfig>` ignored at line 2, column 2"],
        ),
        (
            r#"<busconfig foo="bar"/>"#.to_owned(),
            vec!["unexpected attribute `foo` on `<busconfig>` ignored at line 1, column 1"],
        ),
        (
            busconfig(" <foo><fork/>x</foo>"),
            vec!["unexpected element `<foo>` in `<busconfig>` ignored at line 1, column 13"],
        ),
        (
            busconfig(r#"<allow own="x"/>"#),
            vec!["unexpected element `<allow>` in `<busconfig>` ignored at line 1, column 12"],
        ),
        (
            busconfig("\n  stray"),
            vec!["unexpected text in `<busconfig>` ignored at line 2, column 3"],
        ),
        (
            busconfig("\n  <![CDATA[ stray]]>"),
            vec!["unexpected text in `<busconfig>` ignored at line 2, column 13"],
        ),
        (
            busconfig("&#32;stray"),
            vec!["unexpected text in `<busconfig>` ignored at line 1, column 17"],
        ),
        (
            busconfig("\n&amp;"),
            vec!["unexpected text in `<busconfig>` ignored at line 2, column 1"],
        ),
        (
            busconfig(r#"<fork a="1" b="2">x<y/></fork>"#),
            vec![
                "unexpected attribute `a` on `<fork>` ignored at line 1, column 12",
                "unexpected attribute `b` on `<fork>` ignored at line 1, column 12",
                "unexpected text in `<fork>` ignored at line 1, column 30",
                "unexpected element `<y>` in `<fork>` ignored at line 1, column 31",
            ],
        ),
        (
            busconfig("<user>a<b/></user>"),
            vec!["unexpected element `<b>` in `<user>` ignored at line 1, column 19"],
        ),
        (
            busconfig(r#"<include ignore_missing="maybe">x</include>"#),
            vec![
                "invalid value `maybe` of `ignore_missing` on `<include>` ignored: expected \
                 `yes` or `no` at line 1, column 12",
            ],
        ),
        (
            busconfig("<policy/>"),
            vec![
                "malformed element `<policy>` ignored: missing attribute `context`, `user`, \
                 `group` or `at_console` at line 1, column 12",
            ],
        ),
        (
            busconfig(r#"<policy user="a" group="b"/>"#),
            vec![
                "attribute `user` on `<policy>` ignored: `group` replaces it at line 1, column 12",
            ],
        ),
        (
            policy(" <foo/>"),
            vec!["unexpected element `<foo>` in `<policy>` ignored at line 1, column 39"],
        ),
        (
            policy(r#"<allow own="a" foo="b"/>"#),
            vec!["unexpected attribute `foo` on `<allow>` ignored at line 1, column 38"],
        ),
        (
            policy("<allow/>"),
            vec![
                "malformed element `<allow>` ignored: missing attribute `user`, `group`, `own`, \
                 `own_prefix`, `send_*`, `receive_*` or `eavesdrop` at line 1, column 38",
            ],
        ),
        (
            policy(r#"<deny own="a" user="b"/>"#),
            vec![
                "malformed element `<deny>` ignored: conflicting attributes, of more than one of \
                 `user`, `group`, `own`, `own_prefix`, `send_*` and `receive_*` at line 1, \
                 column 38",
            ],
        ),
        (
            policy(r#"<allow send_path="/" send_type="call"/>"#),
            vec![
                "invalid value `call` of `send_type` on `<allow>` ignored: expected \
                 `method_call`, `method_return`, `signal`, `error` or `*` at line 1, column 38",
            ],
        ),
        (
            policy(r#"<allow send_type="signal" max_fds="-1"/>"#),
            vec![
                "invalid value `-1` of `max_fds` on `<allow>` ignored: expected a number from 0 \
                 to 18446744073709551615 at line 1, column 38",
            ],
        ),
        (
            policy(r#"<allow own="a" eavesdrop="&#9;"/>"#),
            vec![
                "invalid value `\\t` of `eavesdrop` on `<allow>` ignored: expected `true` or \
                 `false` at line 1, column 38",
            ],
        ),
        (
            busconfig("<limit>1</limit>"),
            vec![
                "malformed element `<limit>` ignored: missing attribute `name` at line 1, \
                 column 12",
            ],
        ),
        (
            busconfig(r#"<limit name="x">1</limit>"#),
            vec!["unknown limit `x` ignored at line 1, column 12"],
        ),
        (
            busconfig("<limit name=\"auth_timeout\">\n  x\n</limit>"),
            vec![
                "invalid value `\\n  x\\n` of `<limit name=\"auth_timeout\">` ignored: expected \
                 a number from 0 to 18446744073709551615 at line 1, column 12",
            ],
        ),
        (
            busconfig(r#"<selinux><associate own="a"/></selinux>"#),
            vec![
                "malformed element `<associate>` ignored: missing attribute `own` or `context` \
                 at line 1, column 21",
            ],
        ),
        (
            busconfig(r#"<apparmor mode="x"/>"#),
            vec![
                "invalid value `x` of `mode` on `<apparmor>` ignored: expected `required`, \
                 `enabled` or `disabled` at line 1, column 12",
            ],
        ),
        // `\r\n` ends a line, as `\r` and `\n` do alone, and each character is a column.
        (
            busconfig("\r\n<foo/>\r<bar/>\n\r\n ünï <baz/>"),
            vec![
                "unexpected element `<foo>` in `<busconfig>` ignored at line 2, column 1",
                "unexpected element `<bar>` in `<busconfig>` ignored at line 3, column 1",
                "unexpected text in `<busconfig>` ignored at line 5, column 2",
                "unexpected element `<baz>` in `<busconfig>` ignored at line 5, column 6",
            ],
        ),
    ] {
        assert_eq!(warnings(&document), expected, "{document:?}");
    }
}

/// A typical configuration file, by its path under `tests/data/bus_config/typical`.
struct TypicalFile {
    path: &'static str,
    text: &'static str,
}

macro_rules! typical {
    ($path:literal) => {
        TypicalFile {
            path: $path,
            text: include_str!(concat!("data/bus_config/typical/", $path)),
        }
    };
}

/// The typical configuration files, each with the summaries of its elements.
const TYPICAL: &[(TypicalFile, &[&str])] = &[
    (
        typical!("session.conf"),
        &[
            "type session",
            "keep_umask",
            "listen unix:tmpdir=/tmp",
            "auth EXTERNAL",
            "standard_session_servicedirs",
            "policy default: 3",
            "includedir session.d",
            "includedir /etc/dbus-1/session.d",
            "include ignore_missing /etc/dbus-1/session-local.conf",
            "include if_selinux_enabled selinux_root_relative contexts/dbus_contexts",
            "limit MaxIncomingBytes 1000000000",
            "limit MaxIncomingUnixFds 250000000",
            "limit MaxOutgoingBytes 1000000000",
            "limit MaxOutgoingUnixFds 250000000",
            "limit MaxMessageSize 1000000000",
            "limit ServiceStartTimeout 120000",
            "limit AuthTimeout 240000",
            "limit PendingFdTimeout 150000",
            "limit MaxCompletedConnections 100000",
            "limit MaxIncompleteConnections 10000",
            "limit MaxConnectionsPerUser 100000",
            "limit MaxPendingServiceStarts 10000",
            "limit MaxNamesPerConnection 50000",
            "limit MaxMatchRulesPerConnection 50000",
            "limit MaxRepliesPerConnection 50000",
        ],
    ),
    (
        typical!("system.conf"),
        &[
            "type system",
            "user messagebus",
            "fork",
            "pidfile /run/messagebus.pid",
            "syslog",
            "auth EXTERNAL",
            "listen unix:path=/run/dbus/system_bus_socket",
            "standard_system_servicedirs",
            "servicehelper /usr/libexec/dbus-daemon-launch-helper",
            "policy default: 16",
            "policy user root: 1",
            "policy user root: 1",
            "policy group adm: 1",
            "policy user root: 1",
            "limit MaxIncompleteConnections 64",
            "limit MaxPendingServiceStarts 512",
            "limit PendingFdTimeout 150000",
            "includedir system.d",
            "includedir /etc/dbus-1/system.d",
            "include ignore_missing /etc/dbus-1/system-local.conf",
            "include if_selinux_enabled selinux_root_relative contexts/dbus_contexts",
        ],
    ),
    (
        typical!("system-local.conf"),
        &["policy mandatory: 2", "limit ServiceStartTimeout 60000"],
    ),
    (
        typical!("system.d/org.example.Authority1.conf"),
        &[
            "policy user example-authority: 2",
            "policy at_console true: 1",
            "policy default: 2",
            "policy user example-authority: 1",
        ],
    ),
    (
        typical!("system.d/org.example.Clock1.conf"),
        &["policy user root: 3", "policy default: 2"],
    ),
    (
        typical!("system.d/org.example.Network1.conf"),
        &[
            "policy user example-network: 3",
            "policy group netdev: 1",
            "policy default: 4",
        ],
    ),
    (
        typical!("system.d/org.example.Packages.conf"),
        &[
            "policy default: 5",
            "policy user root: 1",
            "policy group sudo: 1",
        ],
    ),
    (
        typical!("system.d/org.example.Tasks1.conf"),
        &["policy user root: 3", "policy default: 102"],
    ),
];

/// The summaries of the elements of `config`.
fn summaries(config: &BusConfig<'_>) -> Vec<String> {
    config.elements().iter().map(summary).collect()
}

/// A summary of `element`: its name, and what it holds, but for the rules of a policy and the
/// associations of a `<selinux>`, which it counts.
fn summary(element: &Element<'_>) -> String {
    match element {
        Element::Fork(_) => "fork".to_owned(),
        Element::KeepUmask(_) => "keep_umask".to_owned(),
        Element::StandardSessionServicedirs(_) => "standard_session_servicedirs".to_owned(),
        Element::StandardSystemServicedirs(_) => "standard_system_servicedirs".to_owned(),
        Element::Syslog(_) => "syslog".to_owned(),
        Element::AllowAnonymous(_) => "allow_anonymous".to_owned(),
        Element::Include(include) => {
            let mut summary = "include".to_owned();
            for (option, set) in [
                ("ignore_missing", include.ignore_missing()),
                ("if_selinux_enabled", include.if_selinux_enabled()),
                ("selinux_root_relative", include.selinux_root_relative()),
            ] {
                if set {
                    summary.push(' ');
                    summary.push_str(option);
                }
            }

            format!("{summary} {}", include.path())
        }
        Element::Policy(policy) => {
            let context = match policy.context() {
                PolicyContext::Default => "default".to_owned(),
                PolicyContext::Mandatory => "mandatory".to_owned(),
                PolicyContext::User(user) => format!("user {user}"),
                PolicyContext::Group(group) => format!("group {group}"),
                PolicyContext::AtConsole(at_console) => format!("at_console {at_console}"),
                context => panic!("unexpected context {context:?}"),
            };

            format!("policy {context}: {}", policy.rules().len())
        }
        Element::Limit(limit) => format!("limit {:?} {}", limit.name(), limit.value()),
        Element::Selinux(selinux) => format!("selinux: {}", selinux.associations().len()),
        Element::Apparmor(apparmor) => format!("apparmor {:?}", apparmor.mode()),
        element => {
            let (name, text) = text(element);

            format!("{name} {text}")
        }
    }
}

/// The name of `element`, an element of text, and its text.
fn text<'e>(element: &'e Element<'_>) -> (&'static str, &'e str) {
    match element {
        Element::User(user) => ("user", user.name()),
        Element::Type(ty) => ("type", ty.name()),
        Element::Listen(listen) => ("listen", listen.address()),
        Element::Pidfile(pidfile) => ("pidfile", pidfile.path()),
        Element::Auth(auth) => ("auth", auth.mechanism()),
        Element::Includedir(includedir) => ("includedir", includedir.path()),
        Element::Servicedir(servicedir) => ("servicedir", servicedir.path()),
        Element::Servicehelper(servicehelper) => ("servicehelper", servicehelper.path()),
        Element::Include(include) => ("include", include.path()),
        element => panic!("{element:?} should be an element of text"),
    }
}

/// Asserts that parsing `document` fails with an XML error.
fn assert_fails(document: &str) {
    let _ = error(document);
}

/// The error that parsing `document` fails with.
fn error(document: &str) -> XmlError {
    match logged(|| BusConfig::try_from(document)).0 {
        Err(Error::Xml(error)) => error,
        Err(e) => panic!("{document:?} should fail with an XML error, not {e}"),
        Ok(config) => panic!("{document:?} should fail to parse, not give {config:?}"),
    }
}

/// The text of a `<user>` of `text`.
fn user(text: &str) -> String {
    let document = busconfig(&format!("<user>{text}</user>"));
    let Element::User(user) = element(&document) else {
        panic!("{document:?} should be a `<user>`");
    };

    user.name().to_owned()
}

/// The limit named `name` of `value`.
fn limit(name: &str, value: &str) -> zbus_xml::bus_config::Limit {
    let document = busconfig(&format!(r#"<limit name="{name}">{value}</limit>"#));
    let Element::Limit(limit) = element(&document) else {
        panic!("{document:?} should be a `<limit>`");
    };

    limit
}

/// The one rule of the one policy of `document`, which the parser takes without a warning.
fn rule(document: &str) -> Rule<'static> {
    rule_ignoring(document, 0)
}

/// The one rule of the one policy of `document`, which the parser takes with `num_warnings`
/// warnings.
fn rule_ignoring(document: &str, num_warnings: usize) -> Rule<'static> {
    let policy = policy_ignoring(document, num_warnings);
    let [rule] = policy.rules() else {
        panic!("{document:?} should have one rule, not {policy:?}");
    };

    rule.clone()
}

/// What `rule`, a rule about sending, matches.
fn send_rule(rule: &Rule<'static>) -> SendRule<'static> {
    let RuleKind::Send(send) = rule.kind() else {
        panic!("{rule:?} should be about sending");
    };

    send.clone()
}

/// What `rule`, a rule about receiving, matches.
fn receive_rule(rule: &Rule<'static>) -> ReceiveRule<'static> {
    let RuleKind::Receive(receive) = rule.kind() else {
        panic!("{rule:?} should be about receiving");
    };

    receive.clone()
}

/// The one policy of `document`, which the parser takes without a warning.
fn policy_of(document: &str) -> Policy<'static> {
    policy_ignoring(document, 0)
}

/// The one policy of `document`, which the parser takes with `num_warnings` warnings.
fn policy_ignoring(document: &str, num_warnings: usize) -> Policy<'static> {
    let Element::Policy(policy) = element_ignoring(document, num_warnings) else {
        panic!("{document:?} should be a `<policy>`");
    };

    policy
}

/// The one element of `document`, which the parser takes without a warning.
fn element(document: &str) -> Element<'static> {
    element_ignoring(document, 0)
}

/// The one element of `document`, which the parser takes with `num_warnings` warnings.
fn element_ignoring(document: &str, num_warnings: usize) -> Element<'static> {
    let config = parse_ignoring(document, num_warnings);
    let [element] = config.elements() else {
        panic!("{document:?} should have one element, not {config:?}");
    };

    element.to_owned()
}

/// The configuration that `document` parses into, which the parser takes without a warning.
fn parse(document: &str) -> BusConfig<'_> {
    parse_ignoring(document, 0)
}

/// The configuration that `document` parses into, which the parser takes with `num_warnings`
/// warnings, one for each part that it ignores, or with none without the `tracing` feature,
/// without which it logs nothing.
fn parse_ignoring(document: &str, num_warnings: usize) -> BusConfig<'_> {
    let (config, warnings) = logged(|| BusConfig::try_from(document));
    let config = config.unwrap_or_else(|e| panic!("{document:?} should parse: {e}"));
    let num_warnings = if cfg!(feature = "tracing") {
        num_warnings
    } else {
        0
    };
    assert_eq!(warnings.len(), num_warnings, "{document:?}: {warnings:?}");

    config
}

/// The warnings that the parser logs as it parses `document`, which it takes.
#[cfg(feature = "tracing")]
fn warnings(document: &str) -> Vec<String> {
    let (config, warnings) = logged(|| BusConfig::try_from(document));
    if let Err(e) = config {
        panic!("{document:?} should parse: {e}");
    }

    warnings
}

/// What `f` returns, and the messages of the warnings that the parser logs while it runs.
///
/// Every parse of the tests runs through this: `tracing` remembers whether a place that logs is of
/// interest to a subscriber from the first time that it logs, so a parse on a thread with no
/// subscriber could have a test on another thread miss its warnings.
fn logged<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    let warnings = std::sync::Arc::default();
    let subscriber = log::Warnings(std::sync::Arc::clone(&warnings));
    let value = tracing::subscriber::with_default(subscriber, f);
    let warnings = std::mem::take(&mut *warnings.lock().unwrap());

    (value, warnings)
}

/// A document of `rules` in a default-context policy, in a `<busconfig>` root element.
fn policy(rules: &str) -> String {
    busconfig(&format!(r#"<policy context="default">{rules}</policy>"#))
}

/// A document of `content` in a `<busconfig>` root element.
fn busconfig(content: &str) -> String {
    format!("<busconfig>{content}</busconfig>")
}

/// `text` as a string of the configuration.
fn str(text: &'static str) -> Str<'static> {
    Str::from(text)
}

/// What the tests need of `tracing`: a subscriber that keeps the messages of the warnings.
mod log {
    use std::{
        fmt,
        sync::{Arc, Mutex},
    };

    use tracing::{
        Event, Level, Metadata, Subscriber,
        field::{Field, Visit},
        span,
    };

    /// A subscriber that keeps the message of each event, all of which must be warnings.
    pub(super) struct Warnings(pub(super) Arc<Mutex<Vec<String>>>);

    impl Subscriber for Warnings {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }

        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

        fn event(&self, event: &Event<'_>) {
            assert_eq!(*event.metadata().level(), Level::WARN, "{event:?}");
            let mut message = Message(String::new());
            event.record(&mut message);
            self.0.lock().unwrap().push(message.0);
        }

        fn enter(&self, _: &span::Id) {}

        fn exit(&self, _: &span::Id) {}
    }

    /// The message of an event.
    struct Message(String);

    impl Visit for Message {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }
}
