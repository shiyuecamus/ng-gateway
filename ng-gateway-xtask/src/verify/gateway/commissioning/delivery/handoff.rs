//! Reconcile one ledger per destination with the independent point/round grid.
//! Only an observed replacement chain ending at a subscriber can close a gap.
use super::{
    super::{
        oracle::{quantiles, Sample},
        Coordinate, WIDTH,
    },
    Role,
};
use crate::verify::{abi::digest, evidence::bounded_bytes};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{array, collections::HashMap, path::Path};

#[derive(Default, Clone, Copy)]
struct Marks {
    admitted: u64,
    selected: u64,
    acknowledged: bool,
    split_attempts: u32,
    replaces: Option<usize>,
}

impl Marks {
    fn admit(&mut self, at: u64, replaces: Option<usize>) -> AnyhowResult<()> {
        ensure!(
            self.admitted == 0 && at > 0,
            "Missing or repeated admission"
        );
        self.admitted = at;
        self.replaces = replaces;
        Ok(())
    }

    fn select(&mut self, at: u64, outcome: u8) -> AnyhowResult<()> {
        ensure!(
            self.admitted > 0 && self.admitted <= at && self.selected == 0,
            "Uncorrelated, duplicate or out-of-order ledger selection"
        );
        match outcome {
            1 => {
                self.split_attempts = self
                    .split_attempts
                    .checked_add(1)
                    .context("Excessive unsent selections")?
            }
            0 | 2 => {
                self.selected = at;
                self.acknowledged = outcome == 2;
            }
            _ => anyhow::bail!("Unknown delivery selection outcome"),
        }
        Ok(())
    }
}

#[derive(Default, Debug, Serialize, PartialEq, Eq)]
pub(super) struct Gaps {
    never_admitted_to_destination: usize,
    replaced_by_newer_admission_before_selection: usize,
    not_selected_without_newer_admission: usize,
    selected_but_not_seen_at_subscriber: usize,
    unproved_replacement: usize,
}

impl Gaps {
    fn total(&self) -> usize {
        self.never_admitted_to_destination
            + self.replaced_by_newer_admission_before_selection
            + self.not_selected_without_newer_admission
            + self.selected_but_not_seen_at_subscriber
            + self.unproved_replacement
    }
}

#[derive(Debug, Serialize)]
pub(super) struct Accounting {
    pub(super) first_unobserved_boundary: Gaps,
    pub(super) observed_at_subscriber_including_drain: usize,
    pub(super) missing: usize,
    pub(super) missing_final_ioa: Vec<usize>,
    pub(super) unsent_split_samples: usize,
    warmup_unsent_split_samples: usize,
    unconfirmed_at_producer: usize,
    commit_to_ledger_ns: Value,
    ledger_to_selection_ns: Value,
    selection_to_mqtt_relay_ns: Value,
    replacement_to_next_admission_ns: Value,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Defect {
    MissingAdmission,
    MissingSelection,
    UnobservedSelection,
    MissingProducerCompletion,
    UnprovedReplacement,
    NormalReplacement,
    MissingFinalValue,
    PointStarvation,
    NoSteadyAcknowledgement,
    NormalDrainExceeded,
    UnretiredDestination,
}

impl Accounting {
    pub(super) fn defects(&self, role: Role) -> Vec<Defect> {
        let gaps = &self.first_unobserved_boundary;
        let mut reasons = Vec::new();
        if gaps.never_admitted_to_destination != 0 {
            reasons.push(Defect::MissingAdmission);
        }
        if gaps.not_selected_without_newer_admission != 0 {
            reasons.push(Defect::MissingSelection);
        }
        if gaps.selected_but_not_seen_at_subscriber != 0 {
            reasons.push(Defect::UnobservedSelection);
        }
        if self.unconfirmed_at_producer > 0 {
            reasons.push(Defect::MissingProducerCompletion);
        }
        if gaps.unproved_replacement != 0 {
            reasons.push(Defect::UnprovedReplacement);
        }
        if role == Role::Normal && gaps.replaced_by_newer_admission_before_selection != 0 {
            reasons.push(Defect::NormalReplacement);
        }
        if !self.missing_final_ioa.is_empty() {
            reasons.push(Defect::MissingFinalValue);
        }
        reasons
    }
}

#[derive(Default)]
struct Counts {
    gaps: Gaps,
    missing_final: Vec<usize>,
    unsent: usize,
    warmup_unsent: usize,
    unconfirmed: usize,
    received: usize,
    to_ledger: Vec<u64>,
    to_selection: Vec<u64>,
    to_relay: Vec<u64>,
    replaced_after: Vec<u64>,
}

#[derive(Clone, Copy)]
struct Successor {
    /// The very next round of this point, never an arbitrary later admission.
    mark: Marks,
    delivered: bool,
}

impl Counts {
    /// Walk backwards so an unselected sample can rely only on an already
    /// reconciled successor. A selected sample has its own irrevocable delivery.
    fn classify(
        &mut self,
        index: usize,
        mark: Marks,
        committed: u64,
        relayed: u64,
        next: Option<Successor>,
    ) -> AnyhowResult<Successor> {
        ensure!(committed > 0, "Absent source observation");
        if mark.admitted != 0 {
            self.to_ledger.push(
                mark.admitted
                    .checked_sub(committed)
                    .context("Admission before source publication")?,
            );
        }
        self.unsent += mark.split_attempts as usize;
        if mark.selected != 0 {
            ensure!(mark.admitted > 0, "Selection without admission");
            self.to_selection.push(
                mark.selected
                    .checked_sub(mark.admitted)
                    .context("Selection before admission")?,
            );
        }
        if let Some(newer) = next.filter(|s| s.mark.admitted != 0) {
            ensure!(
                newer.mark.admitted >= mark.admitted && newer.mark.admitted >= mark.selected,
                "A later turn preceded its predecessor at the ledger"
            );
        } else if next.is_none() && relayed == 0 {
            self.missing_final.push(index % WIDTH + 1);
        }
        let gaps = &mut self.gaps;
        let mut delivered = false;
        if relayed != 0 {
            ensure!(mark.selected > 0, "Unselected sample at subscriber");
            self.to_relay.push(
                relayed
                    .checked_sub(mark.selected)
                    .context("MQTT message before selection")?,
            );
            self.received += 1;
            delivered = mark.acknowledged;
            if !delivered {
                self.unconfirmed += 1;
            }
        } else if mark.admitted == 0 {
            gaps.never_admitted_to_destination += 1;
        } else if mark.selected != 0 {
            gaps.selected_but_not_seen_at_subscriber += 1;
        } else if let Some(newer) = next.filter(|s| s.mark.admitted != 0) {
            if newer.delivered && newer.mark.replaces == Some(index) {
                gaps.replaced_by_newer_admission_before_selection += 1;
                self.replaced_after
                    .push(newer.mark.admitted - mark.admitted);
                delivered = true;
            } else {
                gaps.unproved_replacement += 1;
            }
        } else {
            gaps.not_selected_without_newer_admission += 1;
        }
        Ok(Successor { mark, delivered })
    }

    fn finish(self, accepted: u64, offered: usize) -> AnyhowResult<Accounting> {
        let missing = self.gaps.total();
        ensure!(
            self.received as u64 == accepted && self.received + missing == offered,
            "Undisposed subscriber coordinates"
        );
        Ok(Accounting {
            first_unobserved_boundary: self.gaps,
            observed_at_subscriber_including_drain: self.received,
            missing,
            missing_final_ioa: self.missing_final,
            unsent_split_samples: self.unsent,
            warmup_unsent_split_samples: self.warmup_unsent,
            unconfirmed_at_producer: self.unconfirmed,
            commit_to_ledger_ns: quantiles(self.to_ledger),
            ledger_to_selection_ns: quantiles(self.to_selection),
            selection_to_mqtt_relay_ns: quantiles(self.to_relay),
            replacement_to_next_admission_ns: quantiles(self.replaced_after),
        })
    }
}

#[derive(Deserialize)]
pub(super) struct Subscription {
    pub(super) app: i32,
    pub(super) device: i32,
    pub(super) port: u16,
    pub(super) client: String,
}

pub(super) struct Trace {
    lanes: [Vec<Marks>; 2],
    pub(super) sha256: String,
}

fn position(value: i16, offset: usize) -> AnyhowResult<usize> {
    let delta = usize::try_from(value)?
        .checked_sub(offset)
        .context("Invalid ledger value")?;
    ensure!(delta.is_multiple_of(127), "Wrong ledger trajectory");
    Ok(delta / 127 * WIDTH + offset)
}

impl Trace {
    pub(super) fn read(
        dir: &Path,
        samples: &[Sample],
        targets: &[Subscription; 2],
    ) -> AnyhowResult<Self> {
        let file = dir.join("handoff.bin");
        let sha256 = digest(&file)?;
        let trace = bounded_bytes(&file, 26_000_008)?;
        let source = trace
            .strip_prefix(b"NGOUT003")
            .context("Missing versioned output trace")?;
        let (records, extra) = source.as_chunks::<26>();
        ensure!(
            extra.is_empty() && !records.is_empty() && records.len() <= samples.len() * 4,
            "Invalid ledger trace extent"
        );
        let lookup = samples
            .iter()
            .take(WIDTH)
            .enumerate()
            .map(|(n, s)| (s.point, n))
            .collect::<HashMap<_, _>>();
        ensure!(
            lookup.len() == WIDTH && targets[0].app != targets[1].app,
            "Missing subscriber source coordinates or roles"
        );
        let mut lanes = array::from_fn::<_, 2, _>(|_| vec![Marks::default(); samples.len()]);
        let mut head = [[None; WIDTH]; 2];
        let mut previous = 0;
        for line in records {
            let at = u64::from_le_bytes(line[..8].try_into()?);
            let app = i32::from_le_bytes(line[8..12].try_into()?);
            let device = i32::from_le_bytes(line[12..16].try_into()?);
            let point = i32::from_le_bytes(line[16..20].try_into()?);
            let value = i16::from_le_bytes(line[20..22].try_into()?);
            let prior = i16::from_le_bytes(line[24..26].try_into()?);
            ensure!(
                app > 0 && at >= previous && (line[22] == 2 || line[23] == 0),
                "Invalid application, clock or reserved trace byte"
            );
            previous = at;
            let offset = *lookup.get(&point).context("Foreign point in ledger")?;
            let pos = position(value, offset)?;
            let sample = samples.get(pos).context("Unscheduled ledger turn")?;
            let index = targets
                .iter()
                .position(|row| row.app == app && row.device == device)
                .context("Unknown ledger owner")?;
            ensure!(
                sample.device == device
                    && sample.point == point
                    && sample.committed > 0
                    && at >= sample.committed,
                "Premature or misbound ledger observation for point {point} turn {}",
                pos / WIDTH
            );
            let active = &mut head[index][offset];
            let mark = &mut lanes[index][pos];
            match line[22] {
                1 if prior == 0 && active.is_none() => mark.admit(at, None)?,
                2 if prior == 0 && *active == Some(pos) => mark.select(at, line[23])?,
                3 => {
                    let predecessor = position(prior, offset)?;
                    ensure!(
                        *active == Some(predecessor) && predecessor < pos,
                        "Replaced observation did not own this ledger point"
                    );
                    mark.admit(at, Some(predecessor))?;
                }
                _ => anyhow::bail!("Missing, obsolete or ambiguous ledger predecessor"),
            }
            *active = Some(pos);
        }
        ensure!(sha256 == digest(&file)?, "Replaced delivery ledger trace");
        Ok(Self { lanes, sha256 })
    }

    pub(super) fn reconcile(
        &self,
        role: Role,
        config: Coordinate,
        source: &[Sample],
        sent: &[u64],
        received: u64,
    ) -> AnyhowResult<Accounting> {
        let marks = &self.lanes[role.index()];
        let first = usize::try_from(5000 / config.period_ms)?;
        let turns = usize::try_from(25000 / config.period_ms)?;
        ensure!(
            marks.len() == source.len()
                && marks.len() == sent.len()
                && marks.len() == turns * WIDTH,
            "Partial source or output window"
        );
        // Point selections, not unique points. A second pre-transport
        // overflow of the same revision must stay visible in its own phase.
        let mut counts = Counts {
            warmup_unsent: marks[..first * WIDTH]
                .iter()
                .map(|mark| mark.split_attempts as usize)
                .sum(),
            ..Counts::default()
        };
        for point in 0..WIDTH {
            let mut next = None;
            for turn in (first..turns).rev() {
                let index = turn * WIDTH + point;
                next = Some(counts.classify(
                    index,
                    marks[index],
                    source[index].committed,
                    sent[index],
                    next,
                )?);
            }
        }
        counts.finish(received, (turns - first) * WIDTH)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_unsent_split_allows_another_selection() -> AnyhowResult<()> {
        let mut mark = Marks::default();
        mark.admit(5, None)?;
        assert!(mark.select(8, 7).is_err());
        mark.select(8, 1)?;
        assert!(Counts::default().classify(0, mark, 4, 9, None).is_err());
        mark.select(10, 2)?;
        assert!(mark.select(11, 1).is_err());
        let mut counts = Counts::default();
        counts.classify(0, mark, 4, 12, None)?;
        let completed = counts.finish(1, 1)?;
        assert_eq!(completed.unsent_split_samples, 1);
        assert!(completed.defects(Role::Normal).is_empty());

        let mut pending = Marks::default();
        pending.admit(6, None)?;
        pending.select(11, 0)?;
        assert!(pending.select(14, 2).is_err());
        let mut unconfirmed = Counts::default();
        unconfirmed.classify(0, pending, 5, 13, None)?;
        assert_eq!(
            unconfirmed.finish(1, 1)?.defects(Role::Normal),
            [Defect::MissingProducerCompletion]
        );
        Ok(())
    }

    #[test]
    fn count_only_evidence_cannot_label_a_missing_point_as_merged() -> AnyhowResult<()> {
        let mut counts = Counts::default();
        let mut row = Marks::default();
        assert!(row.select(12, 2).is_err());
        let gap = counts.classify(4 * WIDTH, row, 5, 0, None)?;
        row.admit(12, None)?;
        assert!(row.admit(12, None).is_err());
        assert!(row.select(11, 2).is_err());
        assert!(Counts::default().classify(0, row, 5, 14, None).is_err());
        let held = counts.classify(3 * WIDTH, row, 5, 0, Some(gap))?;
        counts.classify(2 * WIDTH, row, 5, 0, Some(held))?;
        row.select(16, 2)?;
        assert!(row.select(17, 2).is_err());
        assert!(Counts::default().classify(0, row, 5, 10, None).is_err());
        counts.classify(WIDTH, row, 5, 0, None)?;
        counts.classify(0, row, 5, 20, None)?;
        let result = counts.finish(1, 5)?;
        assert_eq!(result.missing, 4);
        assert_eq!(result.first_unobserved_boundary.unproved_replacement, 1);
        assert_eq!(
            result
                .first_unobserved_boundary
                .replaced_by_newer_admission_before_selection,
            0
        );
        assert_eq!(result.selection_to_mqtt_relay_ns["p99"], 4);
        assert!(!result.defects(Role::Slow).is_empty());
        assert!(Counts::default().finish(0, 1).is_err());
        Ok(())
    }

    #[test]
    fn only_a_later_admission_for_this_point_leading_to_a_delivery_can_replace_a_turn(
    ) -> AnyhowResult<()> {
        let mut counts = Counts::default();
        let mut final_value = Marks::default();
        final_value.admit(40, Some(WIDTH))?;
        final_value.select(45, 2)?;
        let last = counts.classify(2 * WIDTH, final_value, 38, 50, None)?;
        let mut earlier = Marks::default();
        earlier.admit(25, Some(0))?;
        let middle = counts.classify(WIDTH, earlier, 20, 0, Some(last))?;
        let mut first = Marks::default();
        first.admit(10, None)?;
        counts.classify(0, first, 9, 0, Some(middle))?;
        let result = counts.finish(1, 3)?;
        assert!(result.defects(Role::Slow).is_empty());
        assert_eq!(result.defects(Role::Normal), [Defect::NormalReplacement]);
        assert_eq!(
            result
                .first_unobserved_boundary
                .replaced_by_newer_admission_before_selection,
            2
        );
        let mut changed = Counts::default();
        changed.classify(1, first, 9, 0, Some(middle))?;
        assert_eq!(
            changed.finish(0, 1)?.defects(Role::Slow),
            [Defect::UnprovedReplacement]
        );
        first.admitted = 30;
        assert!(Counts::default()
            .classify(0, first, 20, 0, Some(middle))
            .is_err());
        Ok(())
    }
}
