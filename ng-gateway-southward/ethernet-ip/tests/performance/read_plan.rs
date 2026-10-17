use rust_ethernet_ip::scalar::{
    read::{types::ReadTarget, ReadPlan},
    ScalarAddress, ScalarType,
};
use std::{error::Error, hint::black_box, time::Instant};

fn execute(addresses: &[ScalarAddress]) -> rust_ethernet_ip::Result<usize> {
    let references = addresses
        .iter()
        .map(|address| ReadTarget::new(address, ScalarType::Dint.into()))
        .collect::<rust_ethernet_ip::Result<Vec<_>>>()?;
    let plan = ReadPlan::new(&references, 16)?;
    let covered = plan
        .into_iter()
        .map(|batch| batch.input_range().len())
        .sum();
    Ok(black_box(covered))
}

fn main() -> Result<(), Box<dyn Error>> {
    let names: Vec<_> = (0..4096)
        .map(|index| format!("Group{}.Cell[{}]", index / 32, index % 32))
        .collect();
    let compiled = names
        .iter()
        .map(|name| name.parse())
        .collect::<rust_ethernet_ip::Result<Vec<ScalarAddress>>>()?;
    for _ in 0..3 {
        assert_eq!(execute(&compiled)?, 4096);
    }
    let mut cached = Vec::new();
    let mut reparsed = Vec::new();
    for _ in 0..30 {
        let start = Instant::now();
        assert_eq!(execute(&compiled)?, 4096);
        cached.push(start.elapsed().as_nanos());
        let start = Instant::now();
        let rebuilt = names
            .iter()
            .map(|name| name.parse())
            .collect::<rust_ethernet_ip::Result<Vec<ScalarAddress>>>()?;
        assert_eq!(execute(&rebuilt)?, 4096);
        black_box(&rebuilt);
        drop(rebuilt);
        reparsed.push(start.elapsed().as_nanos());
    }
    cached.sort_unstable();
    reparsed.sort_unstable();
    println!("{{\"targets\":4096,\"samples\":30,\"batch_service_limit\":16,\"compiled_plan_median_ns\":{},\"compiled_plan_p95_ns\":{},\"recompile_and_plan_median_ns\":{},\"recompile_and_plan_p95_ns\":{},\"scope\":\"local declared-work planner and actual parsing APIs; response-layout I/O and physical encoding excluded; no gateway throughput or target hardware claim\"}}",cached[15],cached[28],reparsed[15],reparsed[28]);
    Ok(())
}
