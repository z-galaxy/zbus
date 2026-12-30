use super::*;
use crate::{Message, Variant};
use test_log::test;

#[test]
fn owned_rule_is_parsed_from_a_string() {
    let rule = "type='signal',member='Foo'"
        .parse::<OwnedMatchRule>()
        .unwrap();
    assert_eq!(rule.msg_type(), Some(Type::Signal));
    assert_eq!(rule.member().unwrap(), "Foo");

    assert_eq!(
        "type='bogus'".parse::<OwnedMatchRule>(),
        Err(Error::InvalidMatchRule)
    );
}

#[test]
fn rule_string_rejects_an_invalid_namespace_even_if_repeated() {
    // The parser validates each component itself, so a later valid `arg0namespace` must not
    // hide an earlier invalid one.
    let err = MatchRule::try_from("arg0namespace='org.',arg0namespace='org'").unwrap_err();

    assert_eq!(err, Error::InvalidMatchRule);
    MatchRule::try_from("arg0namespace='org'").unwrap();
}

#[test]
fn rule_string_follows_the_quoting_of_the_specification() {
    // The two examples of the specification, which have the same arguments.
    for rule in [
        r"arg0=''\''',arg1='\',arg2=',',arg3='\\'",
        r"arg0=\',arg1=\,arg2=',',arg3=\\",
    ] {
        let parsed = MatchRule::try_from(rule).unwrap();

        assert_eq!(
            args(&parsed),
            [(0, "'"), (1, "\\"), (2, ","), (3, "\\\\")],
            "{rule}"
        );
    }
}

#[test]
fn rule_string_values_need_no_quotes() {
    assert_eq!(
        MatchRule::try_from("type=signal").unwrap(),
        MatchRule::try_from("type='signal'").unwrap(),
    );

    let unquoted =
        MatchRule::try_from("type=signal,sender=org.zbus,member=Foo,arg0=bar,arg1=").unwrap();
    let quoted =
        MatchRule::try_from("type='signal',sender='org.zbus',member='Foo',arg0='bar',arg1=''")
            .unwrap();

    assert_eq!(unquoted, quoted);
    assert_eq!(unquoted.msg_type(), Some(Type::Signal));
    assert_eq!(args(&unquoted), [(0, "bar"), (1, "")]);
}

#[test]
fn rule_string_keeps_a_quoted_comma_in_the_value() {
    let rule =
        MatchRule::try_from("type='signal',arg0='a,b',arg1=c,arg2=',',arg3='a=b,c'").unwrap();

    assert_eq!(rule.msg_type(), Some(Type::Signal));
    assert_eq!(args(&rule), [(0, "a,b"), (1, "c"), (2, ","), (3, "a=b,c")]);
}

#[test]
fn rule_string_concatenates_quoted_and_unquoted_text() {
    // The quotes can start and end anywhere in a value, and a value can have several of them.
    let rule = MatchRule::try_from("arg0=a'b,c'd,arg1='a'b'c',arg2=''x'',arg3=a''b").unwrap();

    assert_eq!(args(&rule), [(0, "ab,cd"), (1, "abc"), (2, "x"), (3, "ab")]);
}

#[test]
fn rule_string_escapes_an_apostrophe_outside_quotes() {
    let rule = MatchRule::try_from(r"arg0=\',arg1=a\'b,arg2=\'\',arg3='a'\''b'").unwrap();

    assert_eq!(args(&rule), [(0, "'"), (1, "a'b"), (2, "''"), (3, "a'b")]);
}

#[test]
fn rule_string_backslash_escapes_only_an_apostrophe_outside_quotes() {
    // Outside quotes, a backslash stands for itself unless an apostrophe follows it. So it
    // doesn't escape a comma, nor another backslash, and it can end the string.
    let rule = MatchRule::try_from(r"arg0=a\b,arg1=\,arg2=\\',arg3=c\").unwrap();

    assert_eq!(
        args(&rule),
        [(0, "a\\b"), (1, "\\"), (2, "\\'"), (3, "c\\")]
    );

    // Within quotes, it always does.
    let rule = MatchRule::try_from(r"arg0='\',arg1='a\b\\'").unwrap();

    assert_eq!(args(&rule), [(0, "\\"), (1, "a\\b\\\\")]);
}

#[test]
fn rule_string_rejects_an_unterminated_quote() {
    for rule in [
        "arg0='foo",
        "arg0='",
        "arg0='foo,arg1=bar",
        "arg0=foo'",
        "arg0='a'b'",
        r"arg0='\''",
    ] {
        assert_invalid(rule);
    }
}

#[test]
fn rule_string_skips_whitespace_around_keys_but_not_in_values() {
    let rule = MatchRule::try_from(" type =signal,\targ0\n=a b ,  arg1 =' c', ").unwrap();

    assert_eq!(rule.msg_type(), Some(Type::Signal));
    assert_eq!(args(&rule), [(0, "a b "), (1, " c")]);

    for rule in [
        "type= signal",
        "type=signal ",
        "type='signal' ",
        "type=signal ,member=Foo",
    ] {
        assert_invalid(rule);
    }
}

#[test]
fn rule_string_accepts_an_empty_value() {
    for rule in ["arg0=''", "arg0=", "arg0=,", "arg0='',", "arg0=''''"] {
        let rule = MatchRule::try_from(rule).unwrap();

        assert_eq!(args(&rule), [(0, "")]);
    }

    let rule = MatchRule::try_from("arg0=,arg1=b").unwrap();

    assert_eq!(args(&rule), [(0, ""), (1, "b")]);

    // A name is never empty, though.
    MatchRule::try_from("member=").unwrap_err();
    MatchRule::try_from("member=''").unwrap_err();
}

#[test]
fn rule_string_accepts_a_trailing_comma_only() {
    let expected = MatchRule::try_from("type=signal").unwrap();

    assert_eq!(MatchRule::try_from("type=signal,").unwrap(), expected);
    assert_eq!(MatchRule::try_from("type=signal, ").unwrap(), expected);

    for rule in [
        ",",
        ",type=signal",
        "type=signal,,member=Foo",
        "type=signal,,",
    ] {
        assert_invalid(rule);
    }
}

#[test]
fn rule_string_can_be_empty() {
    let rule = MatchRule::builder().build().unwrap();

    assert_eq!(rule.to_string(), "");
    assert_eq!(MatchRule::try_from("").unwrap(), rule);
    assert_eq!(MatchRule::try_from(" \t\r\n").unwrap(), rule);
}

#[test]
fn rule_string_rejects_a_pair_without_a_key_or_a_value() {
    for rule in [
        "type",
        "type,member=Foo",
        "type=signal,member",
        "type=signal,member,",
        "=signal",
        "='signal'",
        "unknown=signal",
        // A comma before the `=` ends a pair without a value, even when the key would take the
        // next pair in.
        "arg0path,path='/foo'",
        "arg0path,,path='/foo'",
    ] {
        assert_invalid(rule);
    }
}

#[test]
fn rule_string_rejects_an_invalid_argument_key() {
    for key in [
        "arg",
        "argpath",
        "argument",
        "arg0foo",
        "arg0pathfoo",
        "arg0path0",
        "arg0pathpath",
        "arg1namespace",
        "arg+1",
        "arg+1path",
        "arg-1",
        "arg64",
        "arg64path",
        "arg256",
    ] {
        assert_invalid(&format!("{key}='/a'"));
    }

    let rule = MatchRule::try_from("arg0=a,arg63=b,arg0path=c,arg63path=d").unwrap();
    assert_eq!(args(&rule), [(0, "a"), (63, "b")]);
    assert_eq!(rule.path_args(), [(0, "c".into()), (63, "d".into())]);
}

#[test]
fn rule_string_rejects_a_path_along_with_a_path_namespace() {
    for rule in [
        "path='/org/zbus',path_namespace='/org/zbus'",
        "path_namespace='/org/zbus',path='/org/zbus/a'",
        "path='/a',path_namespace='/a',path='/a'",
    ] {
        assert_invalid(rule);
    }
}

#[test]
fn rule_string_reports_the_component_at_fault() {
    // The error is the same, whether the value is borrowed from the rule string or a copy.
    let expected = MemberName::try_from("not a member")
        .unwrap_err()
        .to_string();
    for rule in [
        "member=not a member",
        "member='not a member'",
        "member='not'' a member'",
    ] {
        let err = MatchRule::try_from(rule).unwrap_err();

        assert_eq!(err.to_string(), expected, "{rule}");
    }

    assert_invalid("type=bogus");
}

#[test]
fn rule_string_values_are_borrowed_unless_they_need_unquoting() {
    let text = "sender=org.zbus,path='/org/zbus',arg0=foo,arg1='bar',arg2=''baz'',\
                arg3=a'b'c,arg4=d\\'e";
    let in_text = |s: &str| text.as_bytes().as_ptr_range().contains(&s.as_ptr());
    let rule = MatchRule::try_from(text).unwrap();

    assert!(in_text(rule.sender().unwrap().as_str()));
    let Some(PathSpec::Path(path)) = rule.path_spec() else {
        panic!("expected a path, got {:?}", rule.path_spec());
    };
    assert!(in_text(path.as_str()));
    let values = args(&rule);
    assert_eq!(values.len(), 5);
    // Neither quotes around the whole value nor empty quoted text next to it need a copy.
    assert!(in_text(values[0].1) && in_text(values[1].1) && in_text(values[2].1));
    // Concatenating text, or escaping an apostrophe in it, does.
    assert_eq!(values[3], (3, "abc"));
    assert_eq!(values[4], (4, "d'e"));
    assert!(!in_text(values[3].1) && !in_text(values[4].1));
}

#[test]
fn display_escapes_apostrophes() {
    let rule = MatchRule::builder()
        .add_arg("it's")
        .add_arg("'")
        .add_arg("''")
        .add_arg("no apostrophe")
        .build()
        .unwrap();

    assert_eq!(
        rule.to_string(),
        r"arg0='it'\''s',arg1=''\''',arg2=''\'''\''',arg3='no apostrophe'",
    );
}

#[test]
fn display_round_trips() {
    let values = [
        "",
        "'",
        "''",
        "'a'",
        "it's",
        "a,b",
        ",",
        "\\",
        "\\\\",
        "\\'",
        "'\\",
        "a\\'b",
        "\\,'",
        " a ",
        "a=b,c=d",
        "\"quoted\"",
        "é'日本",
        "x'y,z\\w'",
    ];

    // Each value on its own, next to other components.
    for value in values {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender("org.zbus.Sender")
            .add_arg(value)
            .path_arg(1, value)
            .build()
            .unwrap();
        let text = rule.to_string();
        let parsed = MatchRule::try_from(text.as_str()).unwrap();

        assert_eq!(parsed, rule, "{value:?}");
    }

    // All of them in one rule, along with every other kind of component.
    let mut builder = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender("org.freedesktop.DBus")
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .path_namespace("/org/zbus")
        .destination(":1.11")
        .path_arg(2, "/org/zbus/Arg")
        .arg0ns("org.zbus");
    for value in values {
        builder = builder.add_arg(value);
    }
    let rule = builder.build().unwrap();
    let text = rule.to_string();
    let parsed = MatchRule::try_from(text.as_str()).unwrap();

    assert_eq!(parsed, rule);
}

#[test]
fn eavesdrop_is_part_of_the_rule() {
    let without = MatchRule::builder().msg_type(Type::Signal).build().unwrap();
    let with = MatchRule::builder()
        .msg_type(Type::Signal)
        .eavesdrop(true)
        .build()
        .unwrap();

    assert!(!without.eavesdrop());
    assert!(with.eavesdrop());
    assert_ne!(with, without);
    assert!(with.to_owned().eavesdrop());
    assert!(with.clone().into_owned().eavesdrop());
    assert!(OwnedMatchRule::from(with).eavesdrop());
}

#[test]
fn rule_string_parses_eavesdrop() {
    for (rule, eavesdrop) in [
        ("eavesdrop=true", true),
        ("eavesdrop='true'", true),
        ("eavesdrop=false", false),
        ("type=signal", false),
        // A repeated key keeps its last value, so a user can override the one a tool added.
        ("eavesdrop=true,type=signal,eavesdrop=false", false),
    ] {
        let parsed = MatchRule::try_from(rule).unwrap();

        assert_eq!(parsed.eavesdrop(), eavesdrop, "{rule}");
    }

    for rule in [
        "eavesdrop=maybe",
        "eavesdrop=",
        "eavesdrop=TRUE",
        "eavesdrop=true ",
    ] {
        assert_invalid(rule);
    }
}

#[test]
fn display_writes_eavesdrop_only_if_set() {
    let rule = |eavesdrop| {
        MatchRule::builder()
            .msg_type(Type::Signal)
            .add_arg("a")
            .eavesdrop(eavesdrop)
            .build()
            .unwrap()
    };

    assert_eq!(
        rule(true).to_string(),
        "type='signal',arg0='a',eavesdrop='true'"
    );
    assert_eq!(rule(false).to_string(), "type='signal',arg0='a'");
    for eavesdrop in [true, false] {
        let text = rule(eavesdrop).to_string();

        assert_eq!(MatchRule::try_from(text.as_str()).unwrap(), rule(eavesdrop));
    }
}

#[test]
fn matches_ignores_eavesdrop() {
    let rule = |eavesdrop| {
        MatchRule::builder()
            .msg_type(Type::Signal)
            .member("Event")
            .eavesdrop(eavesdrop)
            .build()
            .unwrap()
    };
    let signal = |member| Message::signal("/org/zbus", "org.zbus.Interface", member);
    let broadcast = signal("Event").sender(":1.42").build(&()).unwrap();
    // Whether a connection gets a message for another one is for the bus to decide.
    let unicast = signal("Event")
        .sender(":1.42")
        .destination(":1.43")
        .build(&())
        .unwrap();
    let other = signal("Other").sender(":1.42").build(&()).unwrap();

    for (msg, matched) in [(&broadcast, true), (&unicast, true), (&other, false)] {
        for eavesdrop in [true, false] {
            assert_eq!(rule(eavesdrop).matches(msg).unwrap(), matched, "{msg}");
        }
    }
}

#[test]
fn matches_the_names_in_the_header() {
    let signal = || Message::signal("/org/zbus", "org.zbus.Interface", "Event");
    let msg = signal()
        .sender(":1.42")
        .destination(":1.43")
        .build(&())
        .unwrap();
    assert_matches(
        &msg,
        [
            "sender=':1.42'",
            "interface='org.zbus.Interface'",
            "member='Event'",
            "destination=':1.43'",
        ],
    );
    assert_no_match(
        &msg,
        [
            "sender=':1.4'",
            "interface='org.zbus.Interface2'",
            "member='Other'",
            "destination=':1.42'",
        ],
    );

    // Only the bus knows who owns a well-known name.
    assert_matches(&msg, ["sender='org.zbus.Owned'"]);
    let msg = signal().destination("org.zbus.Owned").build(&()).unwrap();
    assert_matches(&msg, ["destination=':1.43'"]);
    // A message without a destination can be for any client.
    assert_matches(&signal().build(&()).unwrap(), ["destination=':1.43'"]);

    // A message without the field that a rule asks for.
    let call = Message::method_call("/", "Call").build(&()).unwrap();
    assert_no_match(&call, ["sender=':1.42'", "interface='org.zbus.Interface'"]);
    let reply = Message::method_return(&call.header()).build(&()).unwrap();
    assert_no_match(&reply, ["member='Call'"]);
}

#[test]
fn matches_a_path_or_a_path_namespace() {
    let signal = |path| {
        Message::signal(path, "org.zbus.Interface", "Event")
            .build(&())
            .unwrap()
    };
    let namespace = ["path_namespace='/org/zbus'"];

    for path in ["/org/zbus", "/org/zbus/a", "/org/zbus/a/b"] {
        assert_matches(&signal(path), namespace);
    }
    // The last two start with the namespace, but have another second element.
    for path in ["/", "/org", "/org/zbu", "/org/zbus2", "/org/zbus_/a"] {
        assert_no_match(&signal(path), namespace);
    }
    for path in ["/", "/org", "/org/zbus"] {
        assert_matches(&signal(path), ["path_namespace='/'"]);
    }

    assert_matches(&signal("/org/zbus"), ["path='/org/zbus'"]);
    assert_no_match(&signal("/org/zbus/a"), ["path='/org/zbus'", "path='/'"]);

    // A reply has no path.
    let call = Message::method_call("/", "Call").build(&()).unwrap();
    let reply = Message::method_return(&call.header()).build(&()).unwrap();
    assert_no_match(&reply, ["path='/'", "path_namespace='/'"]);
}

#[test]
fn matches_arguments() {
    let signal = || Message::signal("/org/zbus", "org.zbus.Interface", "Event");
    let path = ObjectPath::try_from("/a").unwrap();

    let msg = signal()
        .build(&(vec![("x", 1u8)], Variant::from("y"), "a", &path, vec!["a"]))
        .unwrap();
    assert_matches(
        &msg,
        ["arg2='a'", "arg3path='/a'", "arg2='a',arg3path='/a'"],
    );
    assert_no_match(
        &msg,
        [
            // Another value.
            "arg2='b'",
            "arg2path='/a'",
            "arg3path='/b'",
            "arg2='a',arg3path='/b'",
            // Another type.
            "arg0='x'",
            "arg1='y'",
            "arg3='/a'",
            "arg4='a'",
            // No such argument.
            "arg5='a'",
        ],
    );

    let single = signal().build(&"a").unwrap();
    assert_matches(&single, ["arg0='a'"]);
    assert_no_match(&single, ["arg1='a'"]);
    // What a container holds isn't an argument.
    let array = signal().build(&["a"].as_slice()).unwrap();
    assert_no_match(&array, ["arg0='a'"]);
    let structure = signal().build(&(("a", "b"),)).unwrap();
    assert_no_match(&structure, ["arg0='a'", "arg1='b'"]);
    let empty = signal().build(&()).unwrap();
    assert_no_match(&empty, ["arg0='a'", "arg1='a'"]);
}

#[test]
fn matches_path_arguments() {
    let signal = || Message::signal("/org/zbus", "org.zbus.Interface", "Event");

    for (rule, arg, matched) in [
        ("arg0path='/aa/bb'", "/aa/bb", true),
        // The argument ends with a `/` and is a prefix of the value of the key.
        ("arg0path='/aa/bb'", "/", true),
        ("arg0path='/aa/bb'", "/aa/", true),
        ("arg0path='/aa/bb'", "/aa", false),
        ("arg0path='/aa/bb'", "/aa/b", false),
        ("arg0path='/aa/bb'", "/aa/bb/", false),
        ("arg0path='/aa/bb'", "/aa/bb/cc", false),
        ("arg0path='/aa/bb'", "", false),
        // The value of the key ends with a `/` and is a prefix of the argument.
        ("arg0path='/'", "/", true),
        ("arg0path='/'", "/aa", true),
        ("arg0path='/'", "/aa/bb/", true),
        ("arg0path='/'", "aa", false),
        // The example of the specification.
        ("arg0path='/aa/bb/'", "/", true),
        ("arg0path='/aa/bb/'", "/aa/", true),
        ("arg0path='/aa/bb/'", "/aa/bb/", true),
        ("arg0path='/aa/bb/'", "/aa/bb/cc/", true),
        ("arg0path='/aa/bb/'", "/aa/bb/cc", true),
        ("arg0path='/aa/bb/'", "/aa/b", false),
        ("arg0path='/aa/bb/'", "/aa", false),
        ("arg0path='/aa/bb/'", "/aa/bb", false),
        // Neither has to be a path.
        ("arg0path='aa'", "aa", true),
        ("arg0path='aa'", "aa/", false),
        ("arg0path='aa/'", "aa/b-b", true),
        ("arg0path=''", "", true),
        ("arg0path=''", "/", false),
        ("arg0path='/'", "", false),
        // `MatchRule` takes both keys for the same argument. dbus-daemon and dbus-broker refuse
        // such a rule.
        ("arg0='/aa/',arg0path='/aa/bb'", "/aa/", true),
        ("arg0='/',arg0path='/aa/bb'", "/aa/", false),
    ] {
        let rule = MatchRule::try_from(rule).unwrap();
        let string = signal().build(&arg).unwrap();
        assert_eq!(
            rule.matches(&string).unwrap(),
            matched,
            "{rule}: {string:?}"
        );

        // The type of the argument makes no difference, if it can be an object path at all.
        let Ok(arg) = ObjectPath::try_from(arg) else {
            continue;
        };
        let path = signal().build(&arg).unwrap();
        assert_eq!(rule.matches(&path).unwrap(), matched, "{rule}: {path:?}");
    }
}

#[test]
fn matches_an_arg0_namespace() {
    let signal = || Message::signal("/org/zbus", "org.zbus.Interface", "Event");
    let string = |arg: &str| signal().build(&arg).unwrap();
    let namespace = ["arg0namespace='org.zbus'"];

    for arg in ["org.zbus", "org.zbus.a", "org.zbus.a.b"] {
        assert_matches(&string(arg), namespace);
    }
    // The last one is in the namespace, but it's no name.
    for arg in [
        "",
        "org",
        "org.zbu",
        "org.zbus2",
        "org.zbus2.a",
        "org.zbus.a b",
    ] {
        assert_no_match(&string(arg), namespace);
    }
    assert_matches(&string("org.zbus"), ["arg0namespace='org'"]);
    // A unique name can be in a namespace too.
    assert_matches(&string(":1.42"), ["arg0namespace=':1'"]);

    assert_matches(&signal().build(&("org.zbus.a", 1u8)).unwrap(), namespace);
    // Only a string can match, and only as the first argument.
    for msg in [
        signal().build(&()),
        signal().build(&(1u8, "org.zbus.a")),
        signal().build(&b"org.zbus.a".as_slice()),
        signal().build(&["org.zbus.a"].as_slice()),
        signal().build(&(("org.zbus.a", 1u8),)),
        signal().build(&Variant::from("org.zbus.a")),
    ] {
        assert_no_match(&msg.unwrap(), namespace);
    }
}

#[test]
fn matches_arguments_around_an_invalid_boolean() {
    let msg = Message::signal("/org/zbus", "org.zbus.Interface", "Event")
        .build(&("a", true, "b"))
        .unwrap();
    assert_matches(&msg, ["arg0='a'", "arg2='b'"]);

    // A boolean whose value is neither 0 nor 1. It takes 4 bytes before the last string.
    let mut bytes = msg.data().to_vec();
    let end = bytes.len() - 6;
    bytes[end - 4..end].fill(2);
    assert_matches(&message(bytes), ["arg0='a'", "arg2='b'"]);
}

#[test]
fn matches_a_body_that_ends_in_an_argument() {
    let msg = Message::signal("/org/zbus", "org.zbus.Interface", "Event")
        .build(&("abc", ""))
        .unwrap();
    assert_matches(&msg, ["arg0='abc',arg1=''"]);

    // The body ends before the 0 that ends its first string.
    let len = 7u32;
    let mut bytes = msg.data().to_vec();
    bytes[4..8].copy_from_slice(&len.to_ne_bytes());
    bytes.truncate(bytes.len() - msg.body().len() + len as usize);
    assert_no_match(&message(bytes), ["arg1=''"]);
}

#[test]
fn matches_several_arguments() {
    let path = ObjectPath::try_from("/a").unwrap();
    // The numbers are for the padding before the arguments that follow them.
    let msg = Message::signal("/org/zbus", "org.zbus.Interface", "Event")
        .build(&("a", 1u8, &path, 2u64, "b", &path))
        .unwrap();
    assert_matches(
        &msg,
        [
            "arg0='a',arg2path='/a',arg4='b',arg5path='/a'",
            "arg0='a',arg4='b'",
            "arg2path='/a',arg4='b'",
            "arg2path='/a',arg5path='/a'",
        ],
    );
    assert_no_match(
        &msg,
        [
            // One of them has another value.
            "arg0='b',arg2path='/a',arg4='b',arg5path='/a'",
            "arg0='a',arg2path='/b',arg4='b',arg5path='/a'",
            "arg0='a',arg2path='/a',arg4='a',arg5path='/a'",
            "arg0='a',arg2path='/a',arg4='b',arg5path='/b'",
            // Only one of the two keys for the same argument matches it.
            "arg0='a',arg0path='/a'",
            "arg2='/a',arg2path='/a'",
        ],
    );
}

#[test]
fn rule_deserializes_from_a_rule_string() {
    use crate::wire::{LE, serialized::Context, to_bytes};
    use serde::{
        Deserialize,
        de::value::{self, BorrowedBytesDeserializer},
    };
    use serde_json::Value;

    let rule = r"type='signal',member='Changed',arg0='it'\''s'";
    let expected = MatchRule::try_from(rule).unwrap();

    // Borrowed from the message.
    let ctxt = Context::new(LE, 0);
    let encoded = to_bytes(ctxt, &rule).unwrap();
    let parsed: MatchRule<'_> = encoded.deserialize().unwrap().0;
    assert_eq!(parsed, expected);
    let member = parsed.member().unwrap();
    assert!(encoded.bytes().as_ptr_range().contains(&member.as_ptr()));

    // Lent as bytes.
    let de = BorrowedBytesDeserializer::<value::Error>::new(rule.as_bytes());
    assert_eq!(MatchRule::deserialize(de).unwrap(), expected);
    // Handed over owned.
    assert_eq!(MatchRule::deserialize(Value::from(rule)).unwrap(), expected);
    // Only shown, as a reader can't lend it.
    let json = serde_json::to_string(rule).unwrap();
    let mut de = serde_json::Deserializer::from_reader(json.as_bytes());
    assert_eq!(MatchRule::deserialize(&mut de).unwrap(), expected);

    let encoded = to_bytes(ctxt, &"type='bogus'").unwrap();
    encoded.deserialize::<MatchRule<'_>>().unwrap_err();
    MatchRule::deserialize(Value::from("type='bogus'")).unwrap_err();

    // RON tells the plain string that `MatchRule` serializes as from a newtype struct, and
    // escapes the apostrophes in it, so it's not lent.
    let ron = ron::to_string(&expected).unwrap();
    assert_eq!(ron::from_str::<MatchRule<'_>>(&ron).unwrap(), expected);

    let owned = OwnedMatchRule::from(expected);
    assert_eq!(ron::to_string(&owned).unwrap(), ron);
    assert_eq!(ron::from_str::<OwnedMatchRule>(&ron).unwrap(), owned);
}

#[test]
fn owned_rule_deserializes_from_a_rule_string() {
    use crate::wire::{LE, serialized::Context, to_bytes};

    let ctxt = Context::new(LE, 0);
    let rule = r"type='signal',arg0='it'\''s'";
    let encoded = to_bytes(ctxt, &rule).unwrap();
    let owned: OwnedMatchRule = encoded.deserialize().unwrap().0;

    assert_eq!(owned, MatchRule::try_from(rule).unwrap());

    let encoded = to_bytes(ctxt, &"type='bogus'").unwrap();
    encoded.deserialize::<OwnedMatchRule>().unwrap_err();
}

/// Assert that `rule` is not a valid rule string, whatever the reason.
fn assert_invalid(rule: &str) {
    assert_eq!(
        MatchRule::try_from(rule).unwrap_err(),
        Error::InvalidMatchRule,
        "{rule}",
    );
}

/// Assert that `msg` matches each of `rules`.
fn assert_matches<const N: usize>(msg: &Message, rules: [&str; N]) {
    for rule in rules {
        let rule = MatchRule::try_from(rule).unwrap();
        assert!(rule.matches(msg).unwrap(), "{rule}: {msg:?}");
    }
}

/// Assert that `msg` matches none of `rules`.
fn assert_no_match<const N: usize>(msg: &Message, rules: [&str; N]) {
    for rule in rules {
        let rule = MatchRule::try_from(rule).unwrap();
        assert!(!rule.matches(msg).unwrap(), "{rule}: {msg:?}");
    }
}

/// The message whose bytes are `bytes`, without file descriptors.
fn message(bytes: Vec<u8>) -> Message {
    Message::from_parts(
        bytes,
        #[cfg(unix)]
        &mut vec![],
    )
    .unwrap()
}

/// The arguments of `rule`, along with their indices.
fn args<'a>(rule: &'a MatchRule<'_>) -> Vec<(u8, &'a str)> {
    rule.args()
        .iter()
        .map(|(idx, arg)| (*idx, arg.as_str()))
        .collect()
}
