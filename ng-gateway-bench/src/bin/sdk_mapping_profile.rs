#![forbid(unsafe_code)]
//! Measure the northward mapping stages with a fixed telemetry workload.

use ng_gateway_models::{sample::PointSample, value::NGValue};
use ng_gateway_northward_codec::mapping::{
    build_mapping_input, control::MappingControl, CompiledMappedJson, MappedJsonSpec,
};
use ng_gateway_sdk::northward::{model::TelemetryData, NorthwardData};
use std::{
    collections::BTreeMap,
    error::Error,
    hint::black_box,
    io::{self, BufWriter, Write},
    num::TryFromIntError,
    sync::Arc,
    time::Instant,
};

const TRIALS: usize = 5;
const ITERATIONS: usize = 64;
const WARMUP: usize = 8;

fn main() -> Result<(), Box<dyn Error>> {
    let control = MappingControl::default();
    let spec = MappedJsonSpec::from(BTreeMap::from([
        ("device".to_owned(), ".device.id".to_owned()),
        (
            "observations".to_owned(),
            ".data.Telemetry.values | length".to_owned(),
        ),
    ]));
    let mut output = BufWriter::new(io::stdout().lock());
    writeln!(
        output,
        "points,trial,iteration,compile_ns,materialize_input_ns,apply_ns"
    )?;
    for points in [1, 100, 1_000] {
        let observations = (0..points)
            .map(|point| {
                Ok(PointSample::observed(
                    point + 1,
                    Arc::from(format!("point-{point}")),
                    NGValue::UInt64(u64::MAX - u64::try_from(point)?),
                    Default::default(),
                ))
            })
            .collect::<Result<Vec<_>, TryFromIntError>>()?;
        let data = NorthwardData::Telemetry(TelemetryData::new_with_ts(
            1,
            "mapping-peer",
            Default::default(),
            observations,
        ));
        for trial in 1..=TRIALS {
            let _ = (0..WARMUP)
                .map(|_| CompiledMappedJson::compile(&spec, &control).map(black_box))
                .collect::<Result<Vec<_>, _>>()?;
            for iteration in 1..=ITERATIONS {
                let start = Instant::now();
                let compiled = CompiledMappedJson::compile(black_box(&spec), &control)?;
                let compiled_at = Instant::now();
                let input = build_mapping_input(
                    "reference-fixture",
                    1,
                    "mapping-baseline",
                    black_box(&data),
                    &spec.limits,
                    &control,
                )?;
                let prepared_at = Instant::now();
                let mapped = compiled.apply(black_box(&input), &control)?;
                let finished = Instant::now();
                if mapped.get("device").and_then(|value| value.as_i64()) != Some(1)
                    || mapped.get("observations").and_then(|value| value.as_i64())
                        != Some(i64::from(points))
                {
                    return Err("mapping output did not preserve the fixture observations".into());
                }
                writeln!(
                    output,
                    "{points},{trial},{iteration},{},{},{}",
                    compiled_at.duration_since(start).as_nanos(),
                    prepared_at.duration_since(compiled_at).as_nanos(),
                    finished.duration_since(prepared_at).as_nanos()
                )?;
            }
        }
    }
    output.flush()?;
    Ok(())
}
