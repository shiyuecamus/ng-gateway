//! Review declarations, independent Playwright discovery and final journeys by the same full identity.
use super::{Selection, APP};
use crate::verify::{
    abi::digest,
    evidence::{decode, valid_hash},
    system::{BROWSER_CASES, BROWSER_FILES},
    terminal::{ExitPolicy, ProcessFacts, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

const FILE: &str = "ng-gateway-xtask/verification/browser-cases.json";
const ORIGINAL: &[u8] = include_bytes!("../../../verification/browser-cases.json");

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(in crate::verify) struct Case {
    file: String,
    line: usize,
    column: usize,
    title: String,
    project_id: String,
    project_name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    version: u32,
    playwright: String,
    manager: String,
    lock_sha256: String,
    config_sha256: String,
    files: BTreeMap<String, String>,
    journeys: BTreeMap<String, Case>,
}

impl Case {
    pub(in crate::verify) fn observed(spec: &Value, test: &Value) -> AnyhowResult<Self> {
        let case = Self {
            file: String::deserialize(&spec["file"])?,
            line: usize::deserialize(&spec["line"])?,
            column: usize::deserialize(&spec["column"])?,
            title: String::deserialize(&spec["title"])?,
            project_id: String::deserialize(&test["projectId"])?,
            project_name: String::deserialize(&test["projectName"])?,
        };
        ensure!(
            case.line > 0 && case.column > 0 && !case.title.is_empty() && !case.file.is_empty(),
            "Empty Playwright identity"
        );
        Ok(case)
    }
}

#[derive(Deserialize)]
struct ResultRow {
    #[serde(flatten)]
    case: Case,
    status: String,
    retry: u32,
}

impl Selection {
    fn includes(self, item: &Case) -> bool {
        self.file().is_none_or(|name| name == item.file)
            && (self != Self::BrokerTime || item.title.contains("native modbus"))
    }

    /// Selection is derived from the registered source on the checking machine.
    /// It never depends on the number, order or names supplied by the tested shell.
    pub(super) fn declarations(
        self,
        root: &Path,
        shell: &Value,
    ) -> AnyhowResult<BTreeMap<String, Case>> {
        let file = root.join(FILE);
        ensure!(
            file.canonicalize()? == file && fs::read(&file)? == ORIGINAL,
            "Changed browser declarations"
        );
        let source: Registration = decode(ORIGINAL)?;
        ensure!(
            source.version == 1
                && source.files.len() == BROWSER_FILES
                && source.journeys.len() == BROWSER_CASES as usize
                && source.playwright == shell["package"]
                && source.manager == shell["manager"]
                && source.lock_sha256 == shell["lock_sha256"]
                && source.config_sha256 == shell["config_sha256"]
                && digest(&root.join("ng-gateway-ui/pnpm-lock.yaml"))? == source.lock_sha256
                && digest(&root.join(APP).join("playwright.config.ts"))? == source.config_sha256,
            "Unbound Playwright version, source or selection policy"
        );
        let selected = source
            .journeys
            .into_iter()
            .filter(|(_, item)| self.includes(item))
            .collect::<BTreeMap<_, _>>();
        let files = selected
            .values()
            .map(|case| case.file.as_str())
            .collect::<BTreeSet<_>>();
        ensure!(
            selected.len() == self.expected() as usize
                && files.len() == if self == Self::Full { BROWSER_FILES } else { 1 },
            "Missing registered Playwright coordinates"
        );
        for name in files {
            let path = root.join(APP).join("tests/e2e").join(name);
            ensure!(
                name.ends_with(".spec.ts")
                    && !name.contains(['/', '\\'])
                    && path.canonicalize()? == path
                    && Some(&digest(&path)?) == source.files.get(name),
                "Changed Playwright source {name}"
            );
            let text = fs::read_to_string(&path)?;
            let lines = text.lines().collect::<Vec<_>>();
            for (id, case) in selected.iter().filter(|(_, v)| v.file == name) {
                ensure!(
                    case.line > 0
                        && case.column > 0
                        && !id.is_empty()
                        && !case.title.is_empty()
                        && lines
                            .get(case.line - 1)
                            .is_some_and(|line| case.column <= line.chars().count()),
                    "Playwright declaration outside the source file: {id}"
                );
            }
        }
        Ok(selected)
    }

    pub(super) fn confirm(self, root: &Path, report: &Value) -> AnyhowResult<()> {
        let expected = self.declarations(root, &report["shell"])?;
        let discovery = &report["discovery"];
        let listed = BTreeMap::<String, Case>::deserialize(&discovery["cases"])?;
        let actual = BTreeMap::<String, ResultRow>::deserialize(&report["journeys"])?;
        let mut argv = Vec::<String>::deserialize(&report["command"])?;
        let result = Path::new(argv.get(6).context("No browser output directory")?);
        let dir = result
            .parent()
            .context("Missing browser result parent")?
            .join("discovery/results");
        argv[6] = dir
            .to_str()
            .context("Invalid discovery directory")?
            .to_owned();
        argv.push("--list".into());
        let process = ProcessFacts::deserialize(&discovery["process"])?;
        ensure!(
            process.verdict(ExitPolicy::Command)? == TerminalState::Passed
                && discovery["argv"] == serde_json::json!(argv)
                && valid_hash(&discovery["stdout_sha256"])
                && valid_hash(&discovery["stderr_sha256"])
                && valid_hash(&report["inventory_sha256"])
                && report["inventory_sha256"] == discovery["report_sha256"]
                && report["inventory_sha256"] != report["report_sha256"]
                && listed == expected
                && actual.len() == expected.len(),
            "Missing or substituted Playwright discovery"
        );
        for (id, item) in expected {
            let observed = actual
                .get(&id)
                .context("Missing registered browser result")?;
            ensure!(
                observed.status == "passed" && observed.retry == 0 && observed.case == item,
                "Missing or substituted Playwright result {id}"
            );
        }
        Ok(())
    }
}
