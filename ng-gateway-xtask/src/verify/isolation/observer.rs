//! The isolated observer suite uses top-level, statically named Node tests.
use anyhow::{ensure, Context, Result as AnyhowResult};
use std::{collections::BTreeSet, fs, path::Path};

pub(super) const SCRIPTS: [&str; 3] = [
    "ng-gateway-xtask/tests/modbus-peer-relay.mjs",
    "ng-gateway-xtask/tests/modbus-scan-fence.mjs",
    "ng-gateway-xtask/tests/monitor-identity.mjs",
];

/// Dynamic or duplicated registrations require an explicit change to this fixture contract.
pub(super) fn declarations(root: &Path) -> AnyhowResult<Vec<String>> {
    let mut selected = Vec::new();
    let mut distinct = BTreeSet::new();
    for script in SCRIPTS {
        let source = fs::read_to_string(root.join(script))?;
        let before = selected.len();
        for line in source
            .lines()
            .map(str::trim)
            .filter(|s| s.starts_with("test("))
        {
            let (title, _) = line
                .strip_prefix("test('")
                .and_then(|body| body.split_once("',"))
                .with_context(|| format!("Missing literal observer title in {script}"))?;
            ensure!(
                !title.trim().is_empty()
                    && !title.contains(['\\', '\''])
                    && distinct.insert(title.to_owned()),
                "Repeated or ambiguous Node test in {script}"
            );
            selected.push(title.to_owned());
        }
        ensure!(selected.len() > before, "No registered tests in {script}");
    }
    Ok(selected)
}

fn duration(line: Option<&str>, prefix: &str) -> AnyhowResult<()> {
    let value = line
        .and_then(|s| s.strip_prefix(prefix))
        .context("Missing TAP duration")?
        .parse::<f64>()?;
    ensure!(value.is_finite() && value >= 0.0, "Invalid TAP duration");
    Ok(())
}

/// Parse the complete flat TAP stream emitted by the pinned Node reporter. A plan
/// or a zero-failure footer by itself cannot account for a missing observation.
pub(super) fn capture(root: &Path, stdout: &str) -> AnyhowResult<Vec<String>> {
    let mut lines = stdout.lines();
    ensure!(
        lines.next() == Some("TAP version 13") && stdout.ends_with('\n'),
        "Incomplete Node TAP stream"
    );
    let expected = declarations(root)?;
    let mut actual = Vec::with_capacity(expected.len());
    for (index, title) in expected.iter().enumerate() {
        let observed = lines
            .next()
            .and_then(|s| s.strip_prefix("# Subtest: "))
            .context("Missing Node test identity")?;
        let marker = format!("ok {} - {title}", index + 1);
        ensure!(
            observed == title
                && lines.next() == Some(marker.as_str())
                && lines.next() == Some("  ---"),
            "Wrong, skipped or failed observer {title}"
        );
        duration(lines.next(), "  duration_ms: ")?;
        ensure!(
            lines.next() == Some("  type: 'test'") && lines.next() == Some("  ..."),
            "Incomplete observer terminal"
        );
        actual.push(observed.to_owned());
    }
    let n = actual.len();
    for line in [
        format!("1..{n}"),
        format!("# tests {n}"),
        "# suites 0".into(),
        format!("# pass {n}"),
        "# fail 0".into(),
        "# cancelled 0".into(),
        "# skipped 0".into(),
        "# todo 0".into(),
    ] {
        ensure!(
            lines.next() == Some(line.as_str()),
            "Wrong observer terminal, expected {line}"
        );
    }
    duration(lines.next(), "# duration_ms ")?;
    ensure!(
        lines.next().is_none(),
        "Unexpected data after Node terminal"
    );
    Ok(actual)
}
