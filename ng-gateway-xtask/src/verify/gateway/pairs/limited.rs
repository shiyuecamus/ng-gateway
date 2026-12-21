//! Current candidate-only windows and the independently approved historical subset.
use super::{temperature, Rate};
use crate::verify::gateway::{
    attempts::PAIRS, observation::ChangeWindow, reference::Limit, Role, SECOND,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{de::IgnoredAny, Deserialize, Serialize};
use serde_json::{Number, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Trial {
    #[serde(rename = "results")]
    _results: IgnoredAny,
    round: usize,
    order: [Role; 1],
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Medians {
    committed_points_per_second: Number,
    mqtt_confirmed_points_per_second: Number,
    subsequent_value_replacements: Number,
    ending_rss_bytes: Number,
    ending_threads: Number,
    ending_file_descriptors: Number,
}

impl Medians {
    fn calculate(samples: &[ChangeWindow<'_>]) -> AnyhowResult<Self> {
        let center =
            |select: fn(&ChangeWindow<'_>) -> u64, throughput: bool| -> AnyhowResult<Number> {
                let rates = samples
                    .iter()
                    .map(|sample| {
                        let span = if throughput { sample.window_ns } else { 1 };
                        Rate::new(select(sample), span)
                    })
                    .collect::<AnyhowResult<Vec<_>>>()?;
                let value = Rate::median(rates)?;
                if !throughput && value.amount.is_multiple_of(value.duration) {
                    return Ok(Number::from(u64::try_from(value.amount / value.duration)?));
                }
                let scaled = if throughput {
                    value.times(SECOND)?
                } else {
                    value
                };
                Number::from_f64(scaled.value()).context("Invalid median")
            };
        Ok(Self {
            committed_points_per_second: center(|s| s.accepted_points, true)?,
            mqtt_confirmed_points_per_second: center(|s| s.confirmed_dirty_points, true)?,
            subsequent_value_replacements: center(|s| s.replacement_count, false)?,
            ending_rss_bytes: center(|s| s.resources.end.rss_bytes, false)?,
            ending_threads: center(|s| s.resources.end.threads, false)?,
            ending_file_descriptors: center(|s| s.resources.end.open_file_descriptors, false)?,
        })
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Subset {
    valid_pairs: usize,
    #[serde(deserialize_with = "Option::deserialize")]
    throughput_ratio: Option<Number>,
    #[serde(deserialize_with = "Option::deserialize")]
    confirmed_throughput_ratio: Option<Number>,
}

/// This projection never supplies a scored comparison. Both current ratios are mandatory nulls.
#[derive(Serialize, Deserialize, PartialEq)]
pub(in crate::verify::gateway) struct Limited<'a> {
    baseline_status: &'a str,
    original_valid_pairs: usize,
    thermally_matched_pairs: usize,
    original_failure: &'a str,
    original_pair_subset: Subset,
    throughput_ratio: (),
    confirmed_throughput_ratio: (),
    successful_candidate_rounds: usize,
    #[serde(deserialize_with = "Option::deserialize")]
    candidate_medians: Option<Medians>,
    complete: bool,
}

impl Limit {
    /// Only measurements for this registered shape contribute to its exact medians.
    pub(in crate::verify::gateway) fn measure(
        &self,
        rounds: &[Value],
    ) -> AnyhowResult<Limited<'_>> {
        ensure!(
            rounds.len() == PAIRS,
            "Incomplete candidate-only measurement"
        );
        let mut valid = Vec::with_capacity(PAIRS);
        for (i, raw) in rounds.iter().enumerate() {
            let trial = Trial::deserialize(raw)?;
            let results = raw["results"]
                .as_object()
                .context("Missing candidate-only results")?;
            ensure!(
                trial.round == i + 1
                    && trial.order == [Role::Candidate]
                    && results.len() == 1
                    && results.contains_key(Role::Candidate.name()),
                "Unexpected candidate-only ordering or role at round {}",
                i + 1
            );
            let row = &results[Role::Candidate.name()];
            if temperature(row, false).is_none() {
                continue;
            }
            valid.push(
                ChangeWindow::read(row, self.points, self.changed)
                    .with_context(|| format!("Candidate-only round {}", i + 1))?,
            );
        }
        let approved = &self.original_pair_subset;
        Ok(Limited {
            baseline_status: "limited",
            original_valid_pairs: self.original_valid_pairs,
            thermally_matched_pairs: self.original_valid_pairs,
            original_failure: &self.original_failure,
            original_pair_subset: Subset {
                valid_pairs: self.original_valid_pairs,
                throughput_ratio: approved.throughput_ratio.clone(),
                confirmed_throughput_ratio: approved.confirmed_throughput_ratio.clone(),
            },
            throughput_ratio: (),
            confirmed_throughput_ratio: (),
            successful_candidate_rounds: valid.len(),
            candidate_medians: (!valid.is_empty())
                .then(|| Medians::calculate(&valid))
                .transpose()?,
            complete: valid.len() == PAIRS,
        })
    }

    /// Compare the independent approval and recomputed windows, including field presence.
    pub(in crate::verify::gateway) fn review(&self, row: &Value) -> AnyhowResult<()> {
        let rounds = row["candidate_rounds"]
            .as_array()
            .context("Missing limited observations")?;
        let proof = self.measure(rounds)?;
        ensure!(
            row["original_pair_subset"].is_object()
                && row["candidate_medians"].is_object()
                && [
                    "error",
                    "pairs",
                    "baseline_variant",
                    "original_failed_rounds"
                ]
                .iter()
                .all(|key| row.get(*key).is_none()),
            "Mixed current and historical comparison fields"
        );
        let submitted = Limited::deserialize(row).context("Incomplete candidate-only verdict")?;
        ensure!(
            proof.complete && proof == submitted,
            "Invalid historical limitation or candidate medians for {}/{}",
            self.points,
            self.changed
        );
        Ok(())
    }
}
