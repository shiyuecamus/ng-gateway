//! Independent black-box evidence for the installed host's private worker mode.
//! These inputs and verdicts are authored against IEC rules, independent of
//! the worker's profile list, encoder, exit types and loader.
use std::{
    env,
    error::Error,
    fs,
    io::Write,
    iter,
    path::Path,
    process::{Command, Output, Stdio},
    result::Result as RustResult,
    str, thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

type Result<T> = RustResult<T, Box<dyn Error>>;
const SCL: &str =
    include_str!("../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd");
const NS: &str = r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="Facets" version=" 02007 "><Enumerations><Enumeration name="State" titleID="Title">"#;

fn invoke(args: &[&str], input: &[u8]) -> Result<Output> {
    let dir = tempdir()?;
    let binary = env::var_os("CARGO_BIN_EXE_ng-gateway-bin").ok_or("missing selected host")?;
    let mut child = Command::new(binary)
        .env_clear()
        .env("NG_CONFIG", "absent.toml")
        .current_dir(dir.path())
        .arg("--iec-xsd-v1")
        .args(args)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let write = child.stdin.take().ok_or("stdin")?.write_all(input);
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Err("worker exceeded the test deadline".into());
        }
        thread::sleep(Duration::from_millis(2));
    }
    let result = child.wait_with_output()?;
    if matches!(result.status.code(), Some(0 | 3)) {
        write?;
    }
    assert!(
        fs::read_dir(dir.path())?.next().is_none(),
        "worker created runtime state"
    );
    Ok(result)
}

fn check(profile: &str, input: &[u8], accepted: bool, rule: &str) -> Result<()> {
    let output = invoke(
        &[
            profile,
            &input.len().to_string(),
            "16777216",
            "134217728",
            "16384",
        ],
        input,
    )?;
    let message = str::from_utf8(&output.stderr)?;
    assert_eq!(
        output.status.code(),
        Some(if accepted { 0 } else { 3 }),
        "{profile}: {message}"
    );
    assert_eq!(&output.stdout, if accepted { b"V" } else { b"R" });
    assert!(
        if accepted {
            message.is_empty()
        } else {
            !message.is_empty() && message.starts_with(rule)
        },
        "{profile}: expected {rule}, got {message}"
    );
    assert!(!message.contains("ExampleNamespace"));
    Ok(())
}

#[test]
fn invalid_frames_cannot_launch_services_or_claim_an_instance_verdict() -> Result<()> {
    let input = b"<SCL/>";
    for args in [
        vec!["--init-empty"],
        vec!["--config", "config.toml"],
        vec!["../SCL.xsd", "6", "6", "134217728", "16384"],
        vec!["2007B4", "6", "5", "134217728", "16384"],
        vec!["2007B4", "6", "67108865", "134217728", "16384"],
        vec!["2007B4", "6", "6", "2147483649", "16384"],
        vec!["2007B4", "6", "6", "134217728", "1048577"],
        vec!["2007B4", "6", "6", "134217728", "16384", "other-build"],
        vec!["2007B4", "5", "6", "134217728", "16384"],
        vec!["2007B4", "7", "7", "134217728", "16384"],
    ] {
        let result = invoke(&args, input)?;
        assert_eq!(result.status.code(), Some(83), "{args:?}");
        assert!(result.stdout.is_empty());
    }
    Ok(())
}

#[test]
fn worker_quota_refusal_precedes_any_schema_verdict() -> Result<()> {
    let xml=b"<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B' release='4'><Header/></SCL>";
    for (heap, diagnostics, code) in [("8192", "16384", 80), ("134217728", "1", 82)] {
        let output = invoke(
            &[
                "2007B4",
                &xml.len().to_string(),
                "16777216",
                heap,
                diagnostics,
            ],
            xml,
        )?;
        assert_eq!(output.status.code(), Some(code));
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
    }
    check("2007B4", SCL.as_bytes(), true, "")
}

#[test]
fn header_id_and_uuid_are_distinct_required_attributes() -> Result<()> {
    for (present, missing) in [
        ("uuid='9839f03b-c34f-4c97-82b3-b5f2345fdd39'", "id"),
        ("id='fixture'", "uuid"),
    ] {
        let xml = format!("<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='C' release='5'><Header {present}/></SCL>");
        exact_rejection(
            "2007C5",
            &xml,
            &format!("cvc-complex-type.4 Header/1/1 @{missing}"),
        )?;
    }
    Ok(())
}

#[test]
fn namespace_year_facets_and_unsigned_range_are_distinct() -> Result<()> {
    for (year, reason) in [
        ("2001", "cvc-minInclusive-valid @version/1"),
        ("2100", "cvc-maxInclusive-valid @version/1"),
        ("65536", "cvc-datatype-valid @version/1"),
    ] {
        let xml = format!("<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' id='Epoch' version=' {year} '/>");
        exact_rejection("2017B6", &xml, reason)?;
    }
    Ok(())
}

fn exact_rejection(profile: &str, xml: &str, expected: &str) -> Result<()> {
    let result = invoke(
        &[
            profile,
            &xml.len().to_string(),
            "16777216",
            "134217728",
            "16384",
        ],
        xml.as_bytes(),
    )?;
    assert_eq!(result.status.code(), Some(3));
    assert_eq!(result.stdout, b"R");
    assert_eq!(str::from_utf8(&result.stderr)?, expected);
    Ok(())
}

#[test]
fn original_encoding_and_embedded_only_resolution() -> Result<()> {
    let text = SCL.replace("UTF-8", "UTF-16");
    for be in [false, true] {
        let bytes: Vec<_> = iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(|unit| {
                if be {
                    unit.to_be_bytes()
                } else {
                    unit.to_le_bytes()
                }
            })
            .collect();
        check("2007B4", &bytes, true, "")?;
        check(
            "2007B4",
            &bytes[..bytes.len() - 1],
            false,
            "invalid SCL encoding",
        )?;
    }
    let hints=SCL.replace("<SCL ",r#"<SCL xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://www.iec.ch/61850/2003/SCL file:///absent/schema.xsd" "#);
    check("2007B4", hints.as_bytes(), true, "")?;
    let missing = hints.replace("id=\"ng-engineering-laboratory\"", "");
    check("2007B4", missing.as_bytes(), false, "cvc-complex-type.4")?;
    let doctype = SCL.replace("<SCL ", "<!DOCTYPE SCL><SCL ");
    check(
        "2007B4",
        doctype.as_bytes(),
        false,
        "forbidden XML document type",
    )
}

#[test]
fn original_namespace_and_scl_reference_rules() -> Result<()> {
    let ns = r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" id="ExampleNamespace" version="2007" revision="B" release="3">
<Copyright><Notice>Synthetic host regression source</Notice><License uri="https://example.invalid/nsd-license" kind="Private"/></Copyright>
<Enumerations><Enumeration name="ExampleState" titleID="ExampleStateTitle"><Literal name="off" literalVal="0"/><Literal name="on" literalVal="1"/></Enumeration></Enumerations></NS>"#;
    check("2016", ns.as_bytes(), true, "")?;
    check(
        "2016",
        ns.replace("<NS ", "<NS bogus='true' ").as_bytes(),
        false,
        "cvc-complex-type",
    )?;
    for (old, new, rule) in [
        (
            "iedName=\"IED1\"",
            "iedName=\"IED2\"",
            "cvc-identity-constraint",
        ),
        (
            "lnType=\"GioType\"",
            "lnType=\"Missing\"",
            "cvc-identity-constraint",
        ),
        (
            "lnType=\"GioType\"",
            "lnType=\"ZeroType\"",
            "cvc-identity-constraint",
        ),
        ("release=\"4\"", "release=\"7\"", "cvc-attribute"),
        (
            "name=\"Monitor\"",
            "name=\"Main\"",
            "cvc-identity-constraint",
        ),
        ("http://www.iec.ch/61850/2003/SCL", "urn:other", "cvc-"),
    ] {
        assert_eq!(SCL.matches(old).count(), 1);
        check("2007B4", SCL.replace(old, new).as_bytes(), false, rule)?;
    }
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../ng-gateway-protocols/iec61850/tests/fixtures/goose-engineering");
    for (file, profile) in [
        ("acsi.nsd", "2017B6"),
        ("logical-nodes.nsd", "2017B6"),
        ("data-classes.nsd", "2017B6"),
        ("data-classes-absent-ex.nsd", "2017B6"),
        ("source.scd", "2007B4"),
        ("source-absent-ex.scd", "2007B4"),
    ] {
        check(profile, &fs::read(fixtures.join(file))?, true, "")?;
    }
    Ok(())
}

#[test]
fn nsd_value_space_identity_and_lexical_boundaries() -> Result<()> {
    let literal = |name: &str, value: &str, extra: &str| {
        format!("<Literal name='{name}' literalVal='{value}'{extra}/>")
    };
    let first = literal("a", "1", "");
    for (body, accepted, rule) in [
        (first.clone() + &literal("b", "2", ""), true, ""),
        (
            first.clone() + &literal("b", "+001", ""),
            false,
            "cvc-identity-constraint",
        ),
        (
            first.clone() + &literal("a", "2", " deprecated='false'"),
            false,
            "cvc-identity-constraint",
        ),
        (first + &literal("a", "2", " deprecated='true'"), true, ""),
        (
            literal("a", "1", " deprecated='1'") + &literal("a", "2", " deprecated='true'"),
            false,
            "cvc-identity-constraint",
        ),
        (literal("Azü", "22", ""), true, ""),
        (literal("中文", "22", ""), false, "cvc-"),
        (literal(&"a".repeat(127), "22", ""), true, ""),
        (literal(&"a".repeat(128), "22", ""), false, "cvc-"),
        (literal("a", "2147483647", ""), true, ""),
        (literal("a", "2147483648", ""), false, "cvc-"),
        (literal("a", "-2147483648", ""), true, ""),
    ] {
        let xml = format!("{NS}{body}</Enumeration></Enumerations></NS>");
        check("2017B6", xml.as_bytes(), accepted, rule)?;
    }
    Ok(())
}
