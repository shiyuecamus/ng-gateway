use super::{compile, MappingError, MappingLimits};
use jaq_core::{data::JustLut, load, unwrap_valr, Ctx, Vars};
use jaq_json::{read, Num, Val};
use std::error::Error;

#[test]
fn rejects_user_control_flow_even_in_interpolation() {
    for code in [
        "def f: f; f",
        "(def f: f; f)",
        r#""\(def f: f; f)""#,
        "..",
        r#""\(..)""#,
        r#""\("\(def f: f; f)")""#,
        r#""\(while(true; .))""#,
        "# a comment\nwhile(true; . + 1)",
        "until(false; .)",
        "repeat(.)",
        "recurse(.)",
        "recurse_by(.)",
        "recurse_down",
        "walk(.)",
        "paths",
        "combinations",
        "flatten",
        "transpose",
        "sort_by(.)",
        "group_by(.)",
        "unique_by(.)",
        "range(0; 1000000)",
        "range(4)",
        "[range(1; 4; 1)]",
        "reduce .[] as $x (0; . + $x)",
        "foreach .[] as $x (0; . + $x)",
        "label $out | .",
        "{k: ..}",
        "{(..): 2}",
        ".[..]",
        ".[0:..]",
        "select(..)",
        "[.[][]]",
        "[.[] | .[]]",
        "[.[] | [.[]]]",
        "{a:.a[], b:.b[]}",
        ".a[] + .b[]",
        "sort",
        "keys_unsorted",
        "gateway_rule",
        "add(.)",
        "join(.separator)",
        r#"join("\(.x)")"#,
        "halt",
        "inputs",
    ] {
        assert!(
            load::parse(code, |p| p.term()).is_some(),
            "invalid fixture: {code}"
        );
        assert!(
            matches!(
                compile(code, &MappingLimits::default()),
                Err(MappingError::Compile { .. })
            ),
            "{code}"
        );
    }
}

#[test]
fn limits_are_applied_before_filter_execution() {
    let limits = MappingLimits {
        max_depth: 8,
        max_value_nodes: 16,
        max_value_bytes: 32,
        ..MappingLimits::default()
    };
    for (code, reason) in [
        (
            "(".repeat(1024) + "." + &")".repeat(1024),
            "jq lexical depth",
        ),
        ("-".repeat(2048) + "1", "jq parser depth"),
        ("[1,2,3,4,5,6,7,8,9,10]".to_owned(), "jq parser depth"),
        ("{a: (1,2,3,4,5,6,7,8,9,10)}".to_owned(), "jq parser depth"),
        (
            "{a: if .x then 1,2,3,4,5,6,7,8,9,10 end}".to_owned(),
            "jq parser depth",
        ),
        (
            "{a: 1, b: .x+1+2+3+4+5+6+7+8+9}".to_owned(),
            "jq parser depth",
        ),
        (".a.b.c.d.e.f.g.h.i".to_owned(), "jq path depth"),
        (
            "{a: 1,b: 2,c: 3,d: 4,e: 5,f: 6,g: 7,h: 8}".to_owned(),
            "jq AST nodes",
        ),
        (
            r#".tags | join("abc")"#.to_owned(),
            "jq join separator bytes",
        ),
    ] {
        let error = compile(&code, &limits).err();
        assert!(
            matches!(error, Some(MappingError::Limit(actual)) if actual == reason),
            "{code} expected {reason}, got {error:?}"
        );
    }
}

#[test]
fn object_field_separators_do_not_consume_parser_depth() -> Result<(), Box<dyn Error>> {
    let limits = MappingLimits {
        max_depth: 8,
        ..MappingLimits::default()
    };
    let filter = compile(
        "{f1: .x, f2: .x, f3: .x, f4: .x, f5: .x, f6: .x, f7: .x, f8: .x, f9: .x, f10: .x}",
        &limits,
    )?;
    let input = read::parse_single(br#"{"x":7}"#).map_err(|_| "invalid input")?;
    let expected = read::parse_single(
        br#"{"f1":7,"f2":7,"f3":7,"f4":7,"f5":7,"f6":7,"f7":7,"f8":7,"f9":7,"f10":7}"#,
    )
    .map_err(|_| "invalid expected object")?;
    let ctx = Ctx::<JustLut<Val>>::new(&filter.lut, Vars::new([]));
    let mut out = filter.id.run((ctx, input)).map(unwrap_valr);
    assert_eq!(out.next(), Some(Ok(expected)));
    assert!(out.next().is_none());

    // Each sibling has its own operator chain, even when the key is a keyword.
    let expression =
        "{if: .x+1, b: .x+1, c: .x+1, d: .x+1, e: .x+1, f: .x+1, g: .x+1, h: .x+1, i: .x+1}";
    let filter = compile(expression, &limits)?;
    let input = read::parse_single(br#"{"x":7}"#).map_err(|_| "invalid input")?;
    let ctx = Ctx::<JustLut<Val>>::new(&filter.lut, Vars::new([]));
    let mut out = filter.id.run((ctx, input)).map(unwrap_valr);
    let Some(Ok(Val::Obj(fields))) = out.next() else {
        return Err("expected a flat object".into());
    };
    assert_eq!(fields.len(), 9);
    assert!(fields.values().all(|v| v == &Val::from(8isize)));
    assert!(out.next().is_none());
    Ok(())
}

#[test]
fn rounding_preserves_exact_integers_and_crosses_signed_bounds() -> Result<(), Box<dyn Error>> {
    for (index, operation) in ["round", "floor", "ceil"].into_iter().enumerate() {
        let filter = compile(operation, &MappingLimits::default())?;
        for (token, expected) in [
            ("9223372036854775808.0", ["9223372036854775808"; 3]),
            ("9223372036854775808", ["9223372036854775808"; 3]),
            ("-9223372036854775808.0", ["-9223372036854775808"; 3]),
            ("-9223372036854775808", ["-9223372036854775808"; 3]),
            ("-9223372036854777856.0", ["-9223372036854777856"; 3]),
            ("9223372036854775807", ["9223372036854775807"; 3]),
            ("9007199254740992.0", ["9007199254740992"; 3]),
            ("9007199254740993", ["9007199254740993"; 3]),
            ("18446744073709551615", ["18446744073709551615"; 3]),
            ("2.5", ["3", "2", "3"]),
            ("-2.5", ["-3", "-3", "-2"]),
            ("2.25", ["2", "2", "3"]),
            ("-2.25", ["-2", "-3", "-2"]),
            ("-0.0", ["0"; 3]),
        ] {
            let input = read::parse_single_num(token.as_bytes()).ok_or("invalid number fixture")?;
            let float = if token.contains('.') {
                Some(Num::Float(token.parse()?))
            } else {
                None
            };
            for input in std::iter::once(input).chain(float) {
                let ctx = Ctx::<JustLut<Val>>::new(&filter.lut, Vars::new([]));
                let mut out = filter.id.run((ctx, Val::Num(input))).map(unwrap_valr);
                let Some(Ok(Val::Num(number))) = out.next() else {
                    return Err(format!("{operation} did not return a number for {token}").into());
                };
                // jaq compares mixed integers and floats through f64.
                assert!(
                    matches!(number, Num::Int(_) | Num::BigInt(_)),
                    "{operation} {token}"
                );
                assert_eq!(number.to_string(), expected[index], "{operation} {token}");
                assert!(out.next().is_none());
            }
        }
        for input in [
            Val::from("2.5".to_string()),
            Val::Num(Num::Float(f64::NAN)),
            Val::Num(Num::Float(f64::INFINITY)),
            Val::Num(Num::Dec("1e400".to_owned().into())),
        ] {
            let ctx = Ctx::<JustLut<Val>>::new(&filter.lut, Vars::new([]));
            let mut out = filter.id.run((ctx, input)).map(unwrap_valr);
            assert!(matches!(out.next(), Some(Err(_))), "{operation}");
            assert!(out.next().is_none());
        }
    }
    Ok(())
}

#[test]
fn business_filters_keep_their_library_dependencies() -> Result<(), Box<dyn Error>> {
    let input = read::parse_single(
        br#"{
        "data":{"Telemetry":{"values":[{"pointKey":"temp","value":37}]}},
        "points":[{"quality":"Good","key":"A","value":42},{"quality":"Bad","key":"B","value":7}],
        "numbers":[1,2,4], "a":"dev", "b":"3", "tags":["a","b"],
        "x":5, "y":2, "map":{"y":0,"a":1}, "flags":[true,false]
    }"#,
    )
    .map_err(|_| "invalid fixture")?;
    for (code, expected) in [
        (
            r#"[.data.Telemetry.values[] | select(.pointKey == "temp") | .value][0]"#,
            "37",
        ),
        (
            r#"[.points[] | select(.quality == "Good") | {k: .key, v: .value}]"#,
            r#"[{"k":"A","v":42}]"#,
        ),
        ("([.numbers[] | select(. > 1.5)] | add)", "6"),
        (".x + .y", "7"),
        (".x - .y", "3"),
        (".x * .y", "10"),
        (".x / .y", "2.5"),
        ("(.x * 1.8) + 32", "41"),
        ("(.x / .y) | round", "3"),
        ("(.x / .y) | floor", "2"),
        ("(.x / .y) | ceil", "3"),
        (r#"if .x > 0 then "FAULT" else "OK" end"#, r#""FAULT""#),
        (".missing // 0", "0"),
        (r#""\(.a)-\(.b)""#, r#""dev-3""#),
        (".points | length", "2"),
        (".map | keys", r#"["a","y"]"#),
        (".numbers | min", "1"),
        (".numbers | max", "4"),
        (".x | tostring", r#""5""#),
        (".b | tonumber", "3"),
        (r#".tags | join("-")"#, r#""a-b""#),
        (".numbers | first", "1"),
        (".numbers | last", "4"),
        (".flags | any", "true"),
        (".flags | all", "false"),
        (".numbers[0:2]", "[1,2]"),
        (r#""while""#, r#""while""#),
        (r#""def""#, r#""def""#),
        (".x # while def\n + 1", "6"),
        (".x # continued\\\r\n( \"ignored\"\n + 1", "6"),
        (r#""\("\(.a)")""#, r#""dev""#),
    ] {
        let filter = compile(code, &MappingLimits::default())?;
        let ctx = Ctx::<JustLut<Val>>::new(&filter.lut, Vars::new([]));
        let mut out = filter.id.run((ctx, input.clone())).map(unwrap_valr);
        let expected =
            read::parse_single(expected.as_bytes()).map_err(|_| "invalid expected value")?;
        assert_eq!(out.next(), Some(Ok(expected)), "{code}");
        assert!(out.next().is_none(), "{code}");
    }
    let filter = compile(".a * .x", &MappingLimits::default())?;
    let ctx = Ctx::<JustLut<Val>>::new(&filter.lut, Vars::new([]));
    assert!(matches!(filter.id.run((ctx, input)).next(), Some(Err(_))));
    Ok(())
}
