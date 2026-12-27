//! Page a finite native directory without passing continuations across the host boundary.

use super::{Context, Limits, Page};
use crate::{
    admission::ByteLease,
    error::{DriverError, DriverResult},
    ffi::wire,
};
use ng_gateway_models::commissioning::{Coverage, Entry};
use std::collections::VecDeque;

struct Row {
    entry: Entry,
    encoded: usize,
    credit: ByteLease,
}

/// The driver retains each backing through serialization and refuses unpageable rows.
/// Native cursors must be released before offering the first local page.
pub struct Directory {
    limits: Limits,
    stage: String,
    coverage: Coverage,
    rows: VecDeque<Row>,
    retained: Vec<ByteLease>,
    count: u32,
    capacity: usize,
}

impl Directory {
    /// Bind a bounded response page to this exact acquisition.
    pub fn new(
        context: &Context,
        limits: Limits,
        stage: &str,
        generation: String,
    ) -> DriverResult<Self> {
        limits.validate()?;
        let coverage = Coverage {
            complete: true,
            generation: Some(generation),
            ..Coverage::default()
        };
        let reserve = Page {
            stage: stage.to_owned(),
            coverage: Coverage {
                complete: false,
                first: Some(u32::MAX.to_string()),
                last: Some(u32::MAX.to_string()),
                ..coverage.clone()
            },
            ..Page::default()
        };
        let envelope = wire::encoded_len(context.response_bytes, &reserve)
            .map_err(|_| DriverError::DataAdmission)?;
        let capacity = context
            .response_bytes
            .checked_sub(envelope)
            .ok_or(DriverError::DataAdmission)?;
        Ok(Self {
            limits,
            stage: stage.to_owned(),
            coverage,
            rows: VecDeque::new(),
            retained: Vec::new(),
            count: 0,
            capacity,
        })
    }

    /// Charge encoded bytes plus the driver's separately measured retained heap.
    pub fn push(&mut self, entry: Entry, heap: usize, context: &Context) -> DriverResult<()> {
        context.remaining()?;
        let count = self
            .count
            .checked_add(1)
            .filter(|&n| n <= self.limits.items)
            .ok_or(DriverError::DataAdmission)?;
        let encoded = wire::encoded_len(self.capacity.min(131072), &entry)
            .map_err(|_| DriverError::DataAdmission)?;
        let bytes = heap
            .saturating_add(encoded)
            .saturating_add(3 * size_of::<Row>());
        let credit = context
            .budget
            .reserve(bytes)
            .ok_or(DriverError::DataAdmission)?;
        self.rows
            .try_reserve(1)
            .map_err(|_| DriverError::DataAdmission)?;
        self.rows.push_back(Row {
            entry,
            encoded,
            credit,
        });
        self.count = count;
        Ok(())
    }

    /// Do not dequeue the first non-fitting row. Empty directories have no fake sequence.
    pub fn page(&mut self, context: &Context) -> DriverResult<Page> {
        context.remaining()?;
        self.retained.clear();
        let mut entries = Vec::new();
        let mut room = self.capacity;
        while entries.len() < self.limits.page as usize {
            let Some(next) = self.rows.front() else { break };
            let size = next
                .encoded
                .saturating_add(usize::from(!entries.is_empty()));
            if size > room {
                break;
            }
            room -= size;
            let row = self
                .rows
                .pop_front()
                .ok_or(DriverError::ServiceUnavailable)?;
            self.retained.push(row.credit);
            entries.push(row.entry);
        }
        let more = !self.rows.is_empty();
        let last = self.count.saturating_sub(
            u32::try_from(self.rows.len()).map_err(|_| DriverError::DataAdmission)?,
        );
        let mut coverage = self.coverage.clone();
        coverage.complete &= !more;
        coverage.first = (last > 0).then(|| "1".into());
        coverage.last = (last > 0).then(|| last.to_string());
        let result = Page {
            mms: None,
            entries,
            more,
            stage: self.stage.clone(),
            coverage,
        };
        wire::encoded_len(context.response_bytes, &result)
            .map_err(|_| DriverError::DataAdmission)?;
        Ok(result)
    }
}
