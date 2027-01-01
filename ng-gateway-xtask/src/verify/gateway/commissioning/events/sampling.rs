//! Reference-side evidence for a comparable OPC UA publishing cycle.
//! A server clock reading is independent of the gateway's reported interval.

use super::source::{one, records, values, Issue, WAVES};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Serialize;

const PERIOD: u64 = 100_000_000;
const HALF_SLOT: u64 = 5_000_000;
// An independent list, not the publisher's calculation.
const REGISTRATION_MS: [u64; 10] = [55, 65, 75, 85, 95, 5, 15, 25, 35, 45];

#[derive(Debug, Serialize)]
pub(super) struct Schedule {
    target_ns: u64,
    admitted_ns: u64,
    cycles: Vec<Cycle>,
}

#[derive(Debug, Serialize)]
struct Cycle {
    event: char,
    previous_ns: u64,
    sampled_ns: u64,
    value: u64,
    status: u64,
}

impl Schedule {
    pub(super) fn read(
        text: &str,
        lane: usize,
        registration: u64,
        waves: Option<&[Issue; 6]>,
    ) -> AnyhowResult<Self> {
        let [target_ns, admitted_ns] = values(one(text, "SLOT ")?)?;
        let offset = REGISTRATION_MS.get(lane).context("Unknown station slot")? * 1_000_000;
        ensure!(
            target_ns % PERIOD == offset && admitted_ns.checked_sub(target_ns).is_some_and(|lag| lag< HALF_SLOT) && admitted_ns < registration,
            "Wrong subscription slot or epoch for station {lane}, target={target_ns} admitted={admitted_ns}"
        );
        let mut result = Self {
            target_ns,
            admitted_ns,
            cycles: Vec::with_capacity(6),
        };
        let mut samples = records(text, "SAMPLED ");
        if let Some(waves) = waves {
            let change = waves[2].begin;
            ensure!(
                change % PERIOD < HALF_SLOT && change / PERIOD == waves[2].requested / PERIOD,
                "Full change missed the common issue phase at {change} ns, lane {lane}"
            );
            for (index, issue) in waves.iter().enumerate() {
                if lane != 0 && index != 2 {
                    continue;
                }
                let event = WAVES[index];
                let line = samples.next().context("Missing server sampling witness")?;
                let numbers = line
                    .strip_prefix(event)
                    .and_then(|s| s.strip_prefix(' '))
                    .context("Unexpected server sample sequence")?;
                let [previous_ns, sampled_ns, value, status] = values(numbers)?;
                let expected = lane as u64 * 1_000_000 + [2, 3, 4, 4, 4, 5][index];
                let expected_status = if event == 'q' { 0x4095_0000 } else { 0 };
                ensure!(
                    value == expected && status == expected_status,
                    "Wrong value or quality at server sample {event} for lane {lane}"
                );
                ensure!(
                    previous_ns >= admitted_ns
                        && previous_ns <= issue.begin
                        && issue.applied <= sampled_ns
                        && sampled_ns > previous_ns
                        && waves
                            .get(index + 1)
                            .is_none_or(|next| sampled_ns < next.begin),
                    "Sampling outside source wave {event} for lane {lane}"
                );
                result.cycles.push(Cycle {
                    event,
                    previous_ns,
                    sampled_ns,
                    value,
                    status,
                });
            }
        }
        ensure!(
            samples.next().is_none(),
            "Unsolicited OPC UA reference sample"
        );
        Ok(result)
    }

    pub(super) fn full_change_sample(&self) -> Option<u64> {
        self.cycles
            .iter()
            .find(|c| c.event == 'a')
            .map(|c| c.sampled_ns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::array;

    // Station 1 has one actual update. It uses the second slot, 65 ms.
    const SOURCE: &str = "SLOT 165000000 165812000\nSAMPLED a 365112000 465123000 1000004 0\n";

    #[test]
    fn registration_and_sampling_must_belong_to_the_same_wave() -> AnyhowResult<()> {
        let waves = array::from_fn(|i| Issue {
            requested: 200_000_000 + 100_000_000 * i as u64,
            begin: 200_000_000 + 100_000_000 * i as u64,
            applied: 201_000_000 + 100_000_000 * i as u64,
        });
        let inspect = |s: &str| Schedule::read(s, 1, 190_000_000, Some(&waves));
        assert_eq!(inspect(SOURCE)?.full_change_sample(), Some(465_123_000));
        for bad in [
            SOURCE.replace("165000000", "155000000"),
            SOURCE.replace("165812000", "165000"),
            SOURCE.replace("165812000", "170000000"),
            SOURCE.replace("365112000", "401112000"),
            SOURCE.replace("465123000", "400123000"),
            SOURCE.replace("465123000", "500000000"),
            SOURCE.replace("1000004 0", "4 0"),
            SOURCE.replace("1000004 0", "1000004 1083506688"),
            SOURCE.replace("SAMPLED a", "SAMPLED q"),
            SOURCE.repeat(2),
            format!("{SOURCE}SAMPLED a 365112000 465123000 1000004 0\n"),
        ] {
            assert!(inspect(&bad).is_err(), "accepted {bad}");
        }
        assert!(Schedule::read(SOURCE, 1, 190_000_000, None).is_err());
        let mut late = waves;
        late[2].requested -= PERIOD;
        assert!(Schedule::read(SOURCE, 1, 190_000_000, Some(&late)).is_err());
        late[2] = Issue {
            requested: 400_000_000,
            begin: 405_000_000,
            applied: 405_000_001,
        };
        assert!(Schedule::read(SOURCE, 1, 190_000_000, Some(&late)).is_err());
        Ok(())
    }
}
