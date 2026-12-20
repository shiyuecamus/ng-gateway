//! Check authored native tokens through expression and test attribute expansion.
use super::{
    cases, conversion::crate_root, one, rows, text, token, Expected, Fixture, Functions, Query,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::collections::BTreeSet;

const LIB: &str = "src/lib.rs";
const POSITIONS: [(&str, &str); 8] = [
    ("eq", "::core::assert_eq"),
    ("nested", "::core::assert"),
    ("format", "::std::format"),
    ("literal", "::std::format"),
    ("shadow", "assert"),
    ("generated", "read_local"),
    ("test", "::core::assert_eq"),
    ("feature", "::core::assert"),
];

struct Site<'a> {
    label: &'a str,
    query: Value,
    begin: u64,
    end: u64,
    keyword: Option<u64>,
}

fn source_site<'a>(source: &str, label: &'a str, callee: &str) -> AnyhowResult<Site<'a>> {
    let anchor = format!("rs007:{label}\n");
    ensure!(
        source.matches(&anchor).count() == 1,
        "Ambiguous native fixture label {label}"
    );
    let line = source.find(&anchor).context("Missing macro anchor")? + anchor.len();
    let code = source[line..]
        .split_once('\n')
        .context("Truncated fixture")?
        .0;
    let begin = line
        + code
            .find(&format!("{callee}!"))
            .context("Missing macro invocation")?;
    let end = line + code.len();
    let keyword = source[begin..end]
        .find("unsafe {")
        .map(|at| (begin + at) as u64);
    Ok(Site {
        label,
        begin: begin as u64,
        end: end as u64,
        keyword,
        query: json!({"kind":"expand_macro","native_blocks":true,"span":{"start":begin,"end":begin+callee.len()}}),
    })
}

fn origins(f: &Fixture<'_>, source: &str, row: &Value) -> AnyhowResult<(BTreeSet<u64>, bool)> {
    let mut found = BTreeSet::new();
    let mut lowered = false;
    for branch in rows(row, "expansions")? {
        for block in rows(branch, "native_unsafe_blocks")? {
            let origin = &block["exact_token_origin"];
            if block["lowered"] != true {
                continue;
            }
            lowered = true;
            if origin["path"] == json!(f.workspace.join(LIB)) {
                ensure!(
                    text(source, &origin["span"])? == "unsafe",
                    "Wrong native keyword origin"
                );
                found.insert(
                    origin["span"]["start"]
                        .as_u64()
                        .context("Missing token offset")?,
                );
            }
        }
    }
    Ok((found, lowered))
}

pub(super) fn verify(f: &Fixture<'_>) -> AnyhowResult<()> {
    let source = f.source(LIB)?;
    let probes = POSITIONS
        .iter()
        .map(|&(label, callee)| source_site(&source, label, callee))
        .collect::<AnyhowResult<Vec<_>>>()?;
    for (test, alternate) in [(false, false), (true, false), (true, true)] {
        let mut args = vec!["--lib"];
        if alternate {
            args.extend(["--features", "alternate"]);
        }
        f.compile(if test { "test" } else { "check" }, &args)?;
        let features = if alternate {
            json!(["alternate"])
        } else {
            json!([])
        };
        let (active, inactive): (Vec<_>, Vec<_>) =
            probes.iter().partition(|item| match item.label {
                "test" => test,
                "feature" => alternate,
                _ => true,
            });
        let selections = active.iter().map(|site| &site.query).collect::<Vec<_>>();
        let result=f.query(json!({"test_cfg":test,"features":features,"files":[{"file":LIB,"queries":selections}]}),None)?;
        for (item, observation) in active.iter().zip(rows(one(&result, "files")?, "results")?) {
            let (offsets, lowered) = origins(f, &source, observation)?;
            let top = &observation["expansions"][0];
            let root = json!(f.workspace.join(LIB));
            if matches!(item.label, "literal" | "shadow") {
                ensure!(
                    offsets.range(item.begin..item.end).next().is_none(),
                    "String or discarded token reported"
                );
            }
            match item.label {
                "shadow" => ensure!(
                    !lowered && top["definition_source"]["path"] == root,
                    "Wrong shadowed macro"
                ),
                "generated" => ensure!(lowered && item.keyword.is_none(), "Generated block lost"),
                "literal" => {}
                _ => ensure!(
                    item.keyword.is_some_and(|site| offsets.contains(&site))
                        && top["crate_root"] != root,
                    "Missing exact native argument: {}",
                    item.label
                ),
            }
        }
        for item in inactive {
            let response=f.query(json!({"test_cfg":test,"features":features,"files":[{"file":LIB,"queries":[item.query]}]}),Expected::InactiveMacro)?;
            if !response.is_null() {
                let selected = one(one(&response, "files")?, "results")?;
                ensure!(
                    origins(f, &source, selected)?.0.is_empty(),
                    "Inactive native macro was lowered"
                );
            }
        }
    }
    attributed(f)
}

fn attributed(f: &Fixture<'_>) -> AnyhowResult<()> {
    let case = "attributed_tests::forwarded_macro_preserves_source";
    let test = f.compile("test", &["--lib", case, "--", "--exact"])?;
    ensure!(cases::passed(&test, case), "Missing attributed native test");
    let file = "src/attributed.rs";
    let source = f.source(file)?;
    let macro_root = crate_root(&f.metadata()?, "tokio-macros", None, "proc-macro")?;
    let span = &Functions::read(&source)?.query(
        "forwarded_macro_preserves_source",
        false,
        Query::InspectFunctionBody,
    )?["span"];
    ensure!(
        text(&source, span)?.starts_with("#[tokio::test]"),
        "Wrong attribute item span"
    );
    let mut expressions = vec![
        json!({"kind":"module_contexts"}),
        json!({"kind":"expand_attribute","span":span,"native_blocks":true}),
    ];
    for callee in ["::core::assert_eq", "omit_native_input"] {
        let mut call = token(&source, callee, Query::ExpandMacro)?;
        call["native_blocks"] = json!(true);
        expressions.push(call);
    }
    let mut request =
        json!({"test_cfg":true,"all_targets":true,"files":[{"file":file,"queries":expressions}]});
    let report = f.query(request.clone(), None)?;
    ensure!(
        report["test_cfg"] == true
            && report["all_targets"] == true
            && report["features"] == json!([])
            && report["no_default_features"] == false,
        "Wrong active native test configuration"
    );
    let [contexts, outer, forwarded, discarded] = rows(one(&report, "files")?, "results")? else {
        anyhow::bail!("Native attribute query count")
    };
    let context = one(contexts, "contexts")?;
    let owner = json!(f.workspace.join(LIB));
    ensure!(
        context["crate_root"] == owner
            && context["segments"] == json!(["attributed_tests"])
            && rows(context, "cfg_flags")?.contains(&json!("test"))
            && outer["span"] == *span
            && outer["expansions"][0]["crate_root"] == macro_root
            && rows(outer, "expansions")?
                .iter()
                .all(|entry| entry.get("native_unsafe_blocks").is_some())
            && forwarded["attribute_item"] == *span
            && discarded["attribute_item"] == *span
            && discarded["expansions"][0]["crate_root"] == owner
            && forwarded["expansions"][0]["crate_root"] != owner,
        "Attribute or expression context changed"
    );
    let start = source.find("unsafe").context("Missing original keyword")?;
    let expected =
        json!({"path":f.workspace.join(file),"span":{"start":start,"end":start+"unsafe".len()}});
    let mut found = false;
    for branch in rows(forwarded, "expansions")? {
        found |= rows(branch, "native_unsafe_blocks")?
            .iter()
            .any(|site| site["lowered"] == true && site["exact_token_origin"] == expected);
    }
    ensure!(found, "No original native keyword through the attribute");
    for branch in rows(discarded, "expansions")? {
        ensure!(
            rows(branch, "native_unsafe_blocks")?
                .iter()
                .all(|site| site["lowered"] == false),
            "Discarded block was executed"
        );
    }
    request["test_cfg"] = json!(false);
    f.query(request, Expected::AbsentModule)?;
    Ok(())
}
