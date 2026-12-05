use rust_ethernet_ip::{
    client::{
        selection::{AddressKind, TagSelection},
        ReadTarget,
    },
    Result as RustEthernetIpResult, TagPath,
};
use std::{error::Error, hint::black_box, time::Instant};
fn execute(addresses: &[TagSelection]) -> RustEthernetIpResult<usize> {
    let mut covered = 0;
    while covered < addresses.len() {
        let count = ReadTarget::packet_prefix(
            addresses[covered..]
                .iter()
                .map(|address| Ok((address.path().len() + 4, 6..=6))),
            16,
            504,
            65535,
            16,
        )?;
        covered += count;
    }
    Ok(black_box(covered))
}
fn compile(name: &str) -> RustEthernetIpResult<TagSelection> {
    TagSelection::try_from((&TagPath::parse(name)?, AddressKind::Atomic))
}

fn main() -> Result<(), Box<dyn Error>> {
    let names: Vec<_> = (0..4096)
        .map(|index| format!("Group{}.Cell[{}]", index / 32, index % 32))
        .collect();
    let compiled = names
        .iter()
        .map(|name| compile(name))
        .collect::<RustEthernetIpResult<Vec<TagSelection>>>()?;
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
            .map(|name| compile(name))
            .collect::<RustEthernetIpResult<Vec<TagSelection>>>()?;
        assert_eq!(execute(&rebuilt)?, 4096);
        black_box(&rebuilt);
        drop(rebuilt);
        reparsed.push(start.elapsed().as_nanos());
    }
    cached.sort_unstable();
    reparsed.sort_unstable();
    println!("{{\"targets\":4096,\"samples\":30,\"batch_service_limit\":16,\"compiled_plan_median_ns\":{},\"compiled_plan_p95_ns\":{},\"recompile_and_plan_median_ns\":{},\"recompile_and_plan_p95_ns\":{},\"scope\":\"native production two-way MSP packet-prefix with declared DINT reply widths and actual selection parsing APIs; response-layout I/O excluded; historical planner scope changed and is not a performance equivalence PASS\"}}",cached[15],cached[28],reparsed[15],reparsed[28]);
    Ok(())
}
