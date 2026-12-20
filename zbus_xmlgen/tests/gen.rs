use pretty_assertions::assert_eq;
use std::{env, error::Error, io::Write, path::Path};

use zbus_xml::Node;
use zbus_xmlgen::CodeGenerator;

macro_rules! gen_diff {
    ($infile:literal, $outfile:literal) => {{
        let input = include_str!(concat!("data/", $infile));
        let expected = include_str!(concat!("data/", $outfile));
        #[cfg(windows)]
        let expected = expected.replace("\r\n", "\n");
        let node = Node::from_reader(input.as_bytes())?;
        let r#gen = CodeGenerator::new()
            .with_node_types(node.telepathy_types())
            .with_format(true)
            .interface_code(&node.interfaces()[0])?;

        if env::var("TEST_OVERWRITE").is_ok() {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join("data")
                .join($outfile);
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(path)?;
            f.write_all(r#gen.as_bytes())?;
            f.flush()?;
            return Ok(());
        }

        assert_eq!(r#gen, expected);
        Ok(())
    }};
}

#[test]
fn sample_object0() -> Result<(), Box<dyn Error>> {
    gen_diff!("sample_object0.xml", "sample_object0.rs")
}

#[test]
fn struct_return() -> Result<(), Box<dyn Error>> {
    gen_diff!("struct_return.xml", "struct_return.rs")
}

#[test]
fn property_setters() -> Result<(), Box<dyn Error>> {
    gen_diff!("property_setters.xml", "property_setters.rs")
}

#[test]
fn telepathy_docstrings() -> Result<(), Box<dyn Error>> {
    gen_diff!("telepathy_docstrings.xml", "telepathy_docstrings.rs")
}

#[test]
fn telepathy_edge_cases() -> Result<(), Box<dyn Error>> {
    gen_diff!("telepathy_edge_cases.xml", "telepathy_edge_cases.rs")
}

#[test]
fn shared_node_types_in_one_file() -> Result<(), Box<dyn Error>> {
    // Two interfaces referencing the same node-level definition in a single file: the Rust
    // definition must be generated only once.
    let input = r#"
        <node xmlns:tp="http://telepathy.freedesktop.org/wiki/DbusSpec#extensions-v0">
            <tp:struct name="Shared_Info">
                <tp:member type="s" name="Info"/>
            </tp:struct>
            <interface name="org.test.iface1">
                <method name="GetInfo">
                    <arg direction="out" name="info" type="(s)" tp:type="Shared_Info"/>
                </method>
            </interface>
            <interface name="org.test.iface2">
                <method name="SetInfo">
                    <arg direction="in" name="info" type="(s)" tp:type="Shared_Info"/>
                </method>
            </interface>
        </node>
    "#;

    let node = Node::from_reader(input.as_bytes())?;
    let code = CodeGenerator::new()
        .with_node_types(node.telepathy_types())
        .file_code(node.interfaces(), &[], "test", "test", "test")?;

    assert_eq!(code.matches("pub struct SharedInfo").count(), 1);
    // Both interfaces still use the shared type.
    assert!(code.contains("zbus::Result<(SharedInfo,)>"));
    assert!(code.contains("info: &SharedInfo"));

    Ok(())
}

#[test]
fn uppercase_args() -> Result<(), Box<dyn Error>> {
    gen_diff!("uppercase_args.xml", "uppercase_args.rs")
}

#[test]
fn duplicate_interface_names() -> Result<(), Box<dyn Error>> {
    let node = Node::from_reader(DUPLICATE_NAMES.as_bytes())?;
    let code = CodeGenerator::new().file_code(node.interfaces(), &[], "test", "test", "test")?;
    check_combined_proxies(&code);
    let path = zbus::ObjectPath::try_from("/custom")?;
    let explicit = CodeGenerator::new().with_path(Some(&path)).file_code(
        node.interfaces(),
        &[],
        "test",
        "test",
        "test",
    )?;
    assert_eq!(explicit.matches(r#"default_path = "/custom""#).count(), 3);

    Ok(())
}

#[test]
fn same_interface_renamed_proxy_collision() -> Result<(), Box<dyn Error>> {
    // A Telepathy struct on an interface whose own proxy gets renamed in a combined file
    // collides with that renamed proxy (`Application2Proxy`), so neither the definition nor
    // the header's dependency note should be emitted and `tp:type` references fall back to
    // the structural type.
    let input = r#"
        <node xmlns:tp="http://telepathy.freedesktop.org/wiki/DbusSpec#extensions-v0">
            <interface name="org.gtk.Actions"/>
            <interface name="org.gtk.Application"/>
            <interface name="org.freedesktop.Application">
                <tp:struct name="Application2_Proxy">
                    <tp:member type="s" name="Info"/>
                </tp:struct>
                <method name="GetInfo">
                    <arg direction="out" name="info" type="(s)" tp:type="Application2_Proxy"/>
                </method>
            </interface>
        </node>
    "#;
    let node = Node::from_reader(input.as_bytes())?;
    let code = CodeGenerator::new().file_code(node.interfaces(), &[], "test", "test", "test")?;
    check_combined_proxies(&code);
    assert!(code.contains("zbus::Result<((String,),)>"));

    Ok(())
}

#[test]
fn reserved_interface_names() -> Result<(), Box<dyn Error>> {
    let input = r#"
        <node>
            <interface name="org.one.Application"/>
            <interface name="org.two.Application"/>
            <interface name="org.three.Application2"/>
            <interface name="org.four.Application"/>
        </node>
    "#;
    let node = Node::from_reader(input.as_bytes())?;
    let code = CodeGenerator::new().file_code(node.interfaces(), &[], "test", "test", "test")?;
    check_proxies(
        &code,
        &[
            ("org.one.Application", "Application"),
            ("org.two.Application", "Application3"),
            ("org.three.Application2", "Application2"),
            ("org.four.Application", "Application4"),
        ],
    );

    Ok(())
}

#[cfg(feature = "cli")]
#[test]
fn duplicate_output_names() -> Result<(), Box<dyn Error>> {
    use std::{
        fs,
        process::{Command, Stdio},
    };

    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let run = |input: &str, args: &[&str]| -> Result<String, Box<dyn Error>> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_zbus-xmlgen"))
            .current_dir(dir)
            .args(["file", "-"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(input.as_bytes())?;
        let output = child.wait_with_output()?;
        assert!(output.status.success());
        Ok(String::from_utf8(output.stdout)?)
    };

    let status = run(DUPLICATE_NAMES, &[])?;
    for (filename, interface, name) in [
        ("actions.rs", "org.gtk.Actions", "Actions"),
        ("application.rs", "org.gtk.Application", "Application"),
        (
            "application2.rs",
            "org.freedesktop.Application",
            "Application",
        ),
    ] {
        assert!(status.contains(&format!("Generated code for `{interface}` in {filename}")));
        let code = fs::read_to_string(dir.join(filename))?;
        check_proxies(&code, &[(interface, name)]);
    }

    let separate = fs::read_to_string(dir.join("application2.rs"))?;
    assert!(!separate.contains("default_path"));
    assert!(separate.contains("assume_defaults = true"));
    let combined = run(DUPLICATE_NAMES, &["-o", "-"])?;
    assert!(combined.contains(r#"default_path = "/org/freedesktop/Application""#));
    check_combined_proxies(&combined);
    run(DUPLICATE_NAMES, &["-o", "combined.rs"])?;
    check_combined_proxies(&fs::read_to_string(dir.join("combined.rs"))?);

    // Different trait names can still have the same snake_case filename.
    let input = r#"
        <node>
            <interface name="org.one.FooBar"/>
            <interface name="org.two.foo_bar"/>
        </node>
    "#;
    run(input, &[])?;
    check_proxies(
        &fs::read_to_string(dir.join("foo_bar.rs"))?,
        &[("org.one.FooBar", "FooBar")],
    );
    check_proxies(
        &fs::read_to_string(dir.join("foo_bar2.rs"))?,
        &[("org.two.foo_bar", "foo_bar")],
    );

    Ok(())
}

fn check_combined_proxies(code: &str) {
    check_proxies(
        code,
        &[
            ("org.gtk.Actions", "Actions"),
            ("org.gtk.Application", "Application"),
            ("org.freedesktop.Application", "Application2"),
        ],
    );
    assert!(!code.contains("pub struct Application2Proxy"));
    assert!(!code.contains("serde"));
}

fn check_proxies(code: &str, expected: &[(&str, &str)]) {
    let proxies: Vec<_> = code
        .split("#[proxy(")
        .skip(1)
        .map(|proxy| {
            let proxy = proxy.trim_start().strip_prefix("interface = \"").unwrap();
            let (interface, rest) = proxy.split_once('"').unwrap();
            let (_, declaration) = rest.split_once("pub trait ").unwrap();
            (interface, declaration.split_whitespace().next().unwrap())
        })
        .collect();
    assert_eq!(proxies, expected);
}

// The Telepathy struct on `org.gtk.Application` collides with the proxy of another interface in
// the file (`Application2Proxy`), so neither the definition nor the header's dependency note
// should be emitted.
const DUPLICATE_NAMES: &str = r#"
    <node xmlns:tp="http://telepathy.freedesktop.org/wiki/DbusSpec#extensions-v0">
        <interface name="org.gtk.Actions"/>
        <interface name="org.gtk.Application">
            <tp:struct name="Application2_Proxy">
                <tp:member type="s" name="Info"/>
            </tp:struct>
        </interface>
        <interface name="org.freedesktop.Application"/>
    </node>
"#;
