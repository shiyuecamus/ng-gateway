//! Strict, bounded exchange with the independent runtime drivers.
use super::{
    benchmarks, bindings, cargo, cases, checkout, command, config, contracts, discovery, gateway,
    native_build, performance, profiles, qualification, release, system, terminal,
};
use crate::{
    sdk::contract,
    verify::gateway::{admission, coverage, delivery, dirty, mapping, pairs, preparation, windows},
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{
    de::{DeserializeOwned, Error as SerdeError, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer,
};
use serde_json::{Map, Value};
use std::{
    fmt::{Formatter, Result as FmtResult},
    fs::File,
    io::{self, BufRead, BufReader, Read},
    path::Path,
    str::from_utf8,
};

/// Preserve field uniqueness even for diagnostic and dynamically keyed reports.
struct Unique(Value);

struct UniqueVisitor;

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        input.deserialize_any(UniqueVisitor)
    }
}
impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Unique;
    fn expecting(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("JSON with unique object members")
    }
    fn visit_bool<E>(self, value: bool) -> Result<Unique, E> {
        Ok(Unique(Value::Bool(value)))
    }
    fn visit_i64<E>(self, value: i64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_u64<E>(self, value: u64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_f64<E>(self, value: f64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_str<E>(self, value: &str) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_unit<E>(self) -> Result<Unique, E> {
        Ok(Unique(Value::Null))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<Unique, A::Error> {
        let mut array = Vec::new();
        while let Some(Unique(item)) = values.next_element()? {
            array.push(item);
        }
        Ok(Unique(Value::Array(array)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut values: A) -> Result<Unique, A::Error> {
        let mut map = Map::new();
        while let Some((key, Unique(item))) = values.next_entry::<String, Unique>()? {
            if map.contains_key(&key) {
                return Err(A::Error::custom(format!("Duplicate input field: {key}")));
            }
            map.insert(key, item);
        }
        Ok(Unique(Value::Object(map)))
    }
}

pub(crate) fn valid_hash(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        text.len() == 64
            && text
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    })
}

pub(crate) fn decode<T: DeserializeOwned>(stream: impl Read) -> AnyhowResult<T> {
    let Unique(value) = serde_json::from_reader(stream)?;
    Ok(serde_json::from_value(value)?)
}

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ROW: u64 = 1024 * 1024;

pub(super) fn read_json<T: DeserializeOwned>(path: &Path) -> AnyhowResult<T> {
    let stream = File::open(path)?;
    ensure!(
        stream.metadata()?.len() <= MAX_BYTES,
        "Oversized JSON input: {}",
        path.display()
    );
    decode(BufReader::new(stream.take(MAX_BYTES + 1)))
        .with_context(|| format!("Decode {}", path.display()))
}

/// Never allocate a whole trace. Enforce a bound on a growing file and each individual record.
pub(super) fn records(
    path: &Path,
    visit: impl FnMut(usize, &str) -> AnyhowResult<()>,
) -> AnyhowResult<()> {
    bounded_records(path, MAX_BYTES, MAX_ROW, visit)
}

pub(super) fn bounded_records(
    path: &Path,
    byte_limit: u64,
    row_limit: u64,
    mut visit: impl FnMut(usize, &str) -> AnyhowResult<()>,
) -> AnyhowResult<()> {
    let file = File::open(path).with_context(|| format!("Read {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= byte_limit,
        "Oversized trace: {}",
        path.display()
    );
    let mut stream = BufReader::new(file);
    let mut row = Vec::new();
    let (mut line, mut bytes) = (0, 0u64);
    loop {
        row.clear();
        let n = (&mut stream)
            .take(row_limit + 1)
            .read_until(b'\n', &mut row)?;
        if n == 0 {
            break;
        }
        line += 1;
        bytes += n as u64;
        ensure!(
            bytes <= byte_limit && n as u64 <= row_limit && row.pop() == Some(b'\n'),
            "Incomplete or oversized observation {}:{line}",
            path.display()
        );
        visit(line, from_utf8(&row)?).with_context(|| format!("{}:{line}", path.display()))?;
    }
    ensure!(
        bytes == metadata.len(),
        "Trace changed while being consumed: {}",
        path.display()
    );
    Ok(())
}

pub(super) fn evaluate() -> AnyhowResult<()> {
    let mut payload = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut payload)?;
    ensure!(
        payload.len() as u64 <= MAX_BYTES,
        "Oversized evidence request"
    );
    let mut request: Value = decode(&payload[..])?;
    let facts = &request["payload"];
    let suite = || facts["suite"].as_str().context("Missing suite");
    let result = match request["operation"]
        .as_str()
        .context("Missing verifier operation")?
    {
        "terminal" => terminal::outcome(facts),
        "case" => Ok(Value::Bool(cases::passed(
            &terminal::log(Path::new(
                facts["path"].as_str().context("Missing case log")?,
            ))?,
            facts["name"].as_str().context("Missing name")?,
        ))),
        "checkout" => checkout::current(&workspace_root()?.canonicalize()?),
        "ui_sources" => checkout::materialized(
            &workspace_root()?.canonicalize()?.join("ng-gateway-ui"),
            true,
        ),
        "host_entries" => Ok(serde_json::to_value(checkout::inputs(
            &workspace_root()?.canonicalize()?,
            false,
        )?)?),
        "public_command" => command::inspect(&workspace_root()?.canonicalize()?, facts),
        "public_cases" => command::cases(&workspace_root()?.canonicalize()?, facts),
        "release_inputs" => release::inspect(&workspace_root()?.canonicalize()?, facts),
        "native_build" => native_build::selection(&workspace_root()?.canonicalize()?, facts),
        "profiler_units" => performance::profilers(&workspace_root()?, facts),
        "component_trials" => {
            performance::summarize(serde_json::from_value(request["payload"].take())?)
        }
        "mapping_product" => cargo::mapping_executable(&workspace_root()?, facts),
        "cargo_events" => Ok(Value::Array(cargo::events(Path::new(
            facts["path"].as_str().context("Missing Cargo stream")?,
        ))?)),
        "cargo_targets" => cargo::selected(&workspace_root()?, facts),
        "cargo_binaries" => Ok(serde_json::to_value(cargo::programs(
            facts["events"].as_array().context("Missing events")?,
            Path::new(facts["outputs"].as_str().context("Missing binary path")?),
        )?)?),
        "cargo_libraries" => cargo::libraries(
            &workspace_root()?,
            facts["events"].as_array().context("Missing events")?,
            Path::new(facts["outputs"].as_str().context("Missing cdylib path")?),
            &facts["recorded"],
        ),
        "selectors" => discovery::discover(request["payload"]["scopes"].take()),
        "config_templates" => Ok(config::templates()),
        "config_verify" => config::verify(facts),
        "config_artifacts" => config::executables(facts),
        "config_parser" => config::parser(facts),
        "config_cases" => config::cases(Path::new(
            facts["log"].as_str().context("Missing config test log")?,
        )),
        "wire_roots" => contracts::rules(),
        "wire_obligations" => contracts::obligations(&facts["observed"]),
        "wire_outputs" => contracts::outputs(facts),
        "compiler_case" => contracts::compiler(facts),
        "candidate_only" => pairs::limited(facts),
        "preparation_pairs" => pairs::preparation(request["payload"].take()),
        "lifecycle_rate" => pairs::lifecycle(facts),
        "comparison" => pairs::compare(&workspace_root()?, request["payload"].take()),
        "zero_rules" => pairs::zero(facts),
        "zero_policy" => pairs::validate_policy(&facts["policy"], true).map(|()| Value::Null),
        "external" => system::external(suite()?, &facts["external"]),
        "cohort" => system::cohort(&facts["files"]),
        "browser" => system::browser(facts),
        "installation" => system::installation(&facts["recorded"]),
        "service" => system::service(&facts["recorded"]),
        "suite" => system::evaluate(suite()?, &facts["report"]),
        "clippy_commands" => Ok(serde_json::to_value(profiles::commands())?),
        "clippy_profiles" => profiles::inspect(
            &workspace_root()?,
            Path::new(
                facts["directory"]
                    .as_str()
                    .context("Missing profile directory")?,
            ),
            true,
        ),
        "gateway_coverage" => coverage::verify(
            &workspace_root()?,
            suite()?,
            &facts["results"],
            facts["qualification"] == true,
        ),
        "sdk_consumers" => contract::consumers(
            &facts["rows"],
            &facts["index"],
            &facts["children"],
            Some(&facts["inputs"]),
        ),
        "dirty" => dirty::measure(facts),
        "delivery" => delivery::measure(facts),
        "preparation" => preparation::measure(facts),
        "mapping" => mapping::inspect(facts),
        "measurement_end" => terminal::measurement_end(facts),
        "collector" => admission::observe(facts),
        "retry" => admission::retry(facts),
        "release_totals" => terminal::totals(Path::new(
            facts["directory"]
                .as_str()
                .context("Missing Release work directory")?,
        )),
        "quality_observation" => terminal::ui(facts),
        "window_proof" => windows::capture(facts),
        "cargo_prefix" => Ok(serde_json::to_value(cargo::build_prefix(
            Path::new(
                facts["stdout"]
                    .as_str()
                    .context("Missing Cargo test stream")?,
            ),
            Path::new(
                facts["events"]
                    .as_str()
                    .context("Missing Cargo events path")?,
            ),
        )?)?),
        "benchmark_commands" => Ok(serde_json::to_value(benchmarks::commands())?),
        "benchmark_profiles" => benchmarks::inspect(
            &workspace_root()?,
            Path::new(
                facts["directory"]
                    .as_str()
                    .context("Missing benchmark directory")?,
            ),
        ),
        "inventory" => {
            let mut result = bindings::inventory();
            result["sdk"] = contract::identity(&workspace_root()?)?;
            Ok(result)
        }
        "bindings" => bindings::verify(&workspace_root()?.canonicalize()?),
        "source_observations" => bindings::observations(&workspace_root()?.canonicalize()?, facts),
        "claims" => qualification::claims(
            facts["command"].as_str().context("Missing command")?,
            &facts["report"],
        ),
        "structure" => qualification::structure(&facts["result"], &facts["current"], suite()?)
            .map(|()| Value::Null),
        "quality" => qualification::quality(&facts["result"]).map(|()| Value::Null),
        "completion" => qualification::finish(&workspace_root()?, &facts["result"], suite()?)
            .map(|()| Value::Null),
        "architecture" => qualification::architecture(
            &facts["report"],
            facts["strict"]
                .as_bool()
                .context("Unknown architecture mode")?,
        )
        .map(|()| Value::Null),
        "gateway" => gateway::observe(serde_json::from_value(request["payload"].take())?),
        other => anyhow::bail!("Unknown verifier operation {other}"),
    }?;
    serde_json::to_writer(io::stdout().lock(), &result)?;
    Ok(())
}
