//! Bounded two-pass engineering tables. Retain exact original bytes and compact
//! offsets only, never the entire document as a tree of typed point objects.

use super::{source::declaration, workbook, CommissioningService};
use chrono::Utc;
use ng_gateway_domain::{
    authentication::AuthenticatedPrincipal,
    domain::commissioning::{
        candidate::Declaration, invalid, Authority, Draft, DraftVersion, Edit, Source,
    },
    error::{engineering::EngineeringError, NGError, NGResult},
    json_bound::value_bound_from_slice,
    ports::engineering::Engineering,
};
use ng_gateway_models::commissioning::{Coverage, Entry, Protocol, SourceKind};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use ng_gateway_sdk::{
    ffi::wire,
    ui_schema::workbook::commissioning::{Row, Table},
};
use serde::{
    de::{Error as DeserializeError, SeqAccess, Visitor},
    Deserialize, Deserializer,
};
use serde_json::{value::RawValue, Deserializer as JsonDeserializer};
use sha2::{Digest, Sha256};
use std::{
    fmt::{Formatter, Result as FmtResult},
    mem::size_of,
    sync::Arc,
    time::Instant,
};
use tokio::{sync::OwnedSemaphorePermit, time};
use uuid::Uuid;

/// Borrow the point array in the original UTF-8 table. The protocol is
/// validated independently of the order of the two fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header<'a> {
    protocol: Protocol,
    #[serde(borrow)]
    points: &'a RawValue,
}

/// Compact positions within a single bounded original. Never a pointer or reference into a moved Vec.
enum Location {
    Bytes { begin: u32, end: u32 },
    Worksheet(u32),
}

struct Position {
    location: Location,
    retained: u32,
    encoded: u32,
}

/// Only unescaped UTF-8 project bytes or literal rows from the admitted workbook reader.
enum Contents {
    Text(Vec<u8>),
    Sheet(Vec<Row>),
}

pub(super) enum Original {
    Project(Box<RawValue>),
    Workbook(Table),
}

struct Project {
    contents: Contents,
    rows: Vec<Position>,
    protocol: Protocol,
    budget: ByteBudget,
    _permit: OwnedSemaphorePermit,
    _credit: ByteLease,
}

struct ProjectScan<'a> {
    original: &'a [u8],
    rows: &'a mut Vec<Position>,
    protocol: Protocol,
    budget: &'a ByteBudget,
    limit: usize,
    deadline: Option<Instant>,
    error: &'a mut Option<NGError>,
}

impl ProjectScan<'_> {
    /// Each row has its own parse peak and encoded bound. Retain its position
    /// only after validating the complete declaration, including driver settings.
    fn inspect(&mut self, raw: &RawValue) -> NGResult<()> {
        let text = raw.get();
        if text.len() > 131072 {
            return Err(EngineeringError::Limit {
                resource: "project_row_bytes",
                requested: text.len(),
                maximum: 131072,
            }
            .into());
        }
        let start = text
            .as_ptr()
            .addr()
            .checked_sub(self.original.as_ptr().addr())
            .ok_or(EngineeringError::Integrity("project row origin"))?;
        let end = start
            .checked_add(text.len())
            .filter(|&end| end <= self.original.len())
            .ok_or(EngineeringError::Integrity("project row bounds"))?;
        let bound = value_bound_from_slice(text.as_bytes(), 0)
            .map_err(|_| invalid("invalid project row"))?;
        let retained = bound
            .peak
            .checked_add(size_of::<Entry>() + size_of::<Declaration>() + text.len() * 2 + 512)
            .ok_or(EngineeringError::Capacity("project row work"))?;
        if retained > 8 * 1024 * 1024 {
            return Err(EngineeringError::Capacity("decoded project row").into());
        }
        let _row = self
            .budget
            .reserve(retained)
            .ok_or(EngineeringError::Capacity("decoded project row"))?;
        let item: Declaration =
            serde_json::from_str(text).map_err(|_| invalid("invalid point declaration"))?;
        let entry = declaration(self.protocol, item)?;
        let encoded = wire::encoded_len(131072, &entry)
            .map_err(|_| EngineeringError::Capacity("candidate row"))?;
        self.rows.push(Position {
            location: Location::Bytes {
                begin: u32::try_from(start)?,
                end: u32::try_from(end)?,
            },
            retained: u32::try_from(retained)?,
            encoded: u32::try_from(encoded)?,
        });
        Ok(())
    }
}

impl Project {
    /// Retain only literal cells and per-row admission bounds. The compressed original
    /// moves directly to the immutable asset store after the complete last-row check.
    fn spreadsheet(
        protocol: Protocol,
        table: Table,
        mut credit: ByteLease,
        permit: OwnedSemaphorePermit,
        maximum: usize,
        input_limit: usize,
        deadline: Option<Instant>,
    ) -> NGResult<(Self, Vec<u8>)> {
        if table.protocol() != protocol {
            return Err(invalid("workbook protocol mismatch"));
        }
        let count = table.row_count();
        if count > maximum {
            return Err(EngineeringError::Limit {
                resource: "draft_candidates",
                requested: count,
                maximum,
            }
            .into());
        }
        let budget = credit.budget().clone();
        if !credit.grow(count.saturating_mul(size_of::<Position>())) {
            return Err(EngineeringError::Capacity("workbook row index").into());
        }
        let (original, cells) = table.into_parts();
        if original.len() > input_limit {
            return Err(EngineeringError::Limit {
                resource: "workbook_bytes",
                requested: original.len(),
                maximum: input_limit,
            }
            .into());
        }
        let mut rows = Vec::new();
        rows.try_reserve_exact(count)
            .map_err(|_| EngineeringError::Capacity("workbook index"))?;
        for (index, row) in cells.iter().enumerate() {
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(EngineeringError::Deadline.into());
            }
            let item = || -> NGResult<Position> {
                let retained = workbook::cost(row)?;
                let _row = budget
                    .reserve(retained)
                    .ok_or(EngineeringError::Capacity("decoded workbook row"))?;
                let entry = workbook::candidate(protocol, row)?;
                let encoded = wire::encoded_len(131072, &entry)
                    .map_err(|_| EngineeringError::Capacity("workbook candidate bytes"))?;
                Ok(Position {
                    location: Location::Worksheet(u32::try_from(index)?),
                    retained: u32::try_from(retained)?,
                    encoded: u32::try_from(encoded)?,
                })
            };
            rows.push(item().map_err(|e| match e {
                NGError::Engineering(EngineeringError::InvalidInput(reason)) => {
                    invalid(&format!("worksheet row {}: {reason}", index + 2))
                }
                other => other,
            })?);
        }
        let project = Self {
            contents: Contents::Sheet(cells),
            rows,
            protocol,
            budget,
            _permit: permit,
            _credit: credit,
        };
        Ok((project, original))
    }

    /// Admission covers the quoted request, Serde string scratch, unescaped
    /// original and the compact index. String scratch is released before staging.
    fn parse(
        protocol: Protocol,
        original: Box<RawValue>,
        budget: ByteBudget,
        permit: OwnedSemaphorePermit,
        limit: usize,
        input_limit: usize,
        deadline: Option<Instant>,
    ) -> NGResult<Self> {
        let raw_bytes = original.get().len();
        let scratch = budget
            .reserve(raw_bytes.saturating_mul(3).saturating_add(4096))
            .ok_or(EngineeringError::Capacity("project text decoding"))?;
        let bytes = serde_json::from_str::<String>(original.get())
            .map_err(|_| invalid("expected the original UTF-8 project text"))?
            .into_bytes();
        drop(original);
        if bytes.is_empty() {
            return Err(invalid("project file is empty"));
        }
        if bytes.len() > input_limit {
            return Err(EngineeringError::Limit {
                resource: "project_bytes",
                requested: bytes.len(),
                maximum: input_limit,
            }
            .into());
        }
        let max_items = limit.min(bytes.len() / 2 + 1);
        let index_bytes = max_items
            .checked_mul(size_of::<Position>())
            .ok_or(EngineeringError::Capacity("project index"))?;
        let credit = budget
            .reserve(
                bytes
                    .capacity()
                    .saturating_mul(2)
                    .saturating_add(index_bytes),
            )
            .ok_or(EngineeringError::Capacity("project input and index"))?;
        drop(scratch);
        let mut rows = Vec::new();
        rows.try_reserve_exact(max_items)
            .map_err(|_| EngineeringError::Capacity("project index"))?;
        let mut table = Self {
            contents: Contents::Text(bytes),
            rows,
            protocol,
            budget,
            _permit: permit,
            _credit: credit,
        };
        table.validate(max_items, deadline)?;
        Ok(table)
    }

    /// Pass one admits only typed declarations, including the final row. No
    /// original or candidate is persisted if any field is malformed.
    fn validate(&mut self, limit: usize, deadline: Option<Instant>) -> NGResult<()> {
        let Contents::Text(text) = &self.contents else {
            return Err(EngineeringError::Integrity("not a text project").into());
        };
        let header: Header<'_> = serde_json::from_slice(text)
            .map_err(|_| invalid("expected a protocol and points array"))?;
        if header.protocol != self.protocol {
            return Err(invalid("the file is for a different protocol"));
        }
        let mut parser = JsonDeserializer::from_str(header.points.get());
        let mut error = None;
        let mut scan = ProjectScan {
            original: text,
            rows: &mut self.rows,
            protocol: self.protocol,
            budget: &self.budget,
            limit,
            deadline,
            error: &mut error,
        };
        let result = parser
            .deserialize_seq(&mut scan)
            .and_then(|()| parser.end());
        if let Some(cause) = error {
            return Err(cause);
        }
        result.map_err(|_| invalid("malformed project point list"))?;
        if self.rows.is_empty() {
            return Err(invalid("an engineering table must contain points"));
        }
        Ok(())
    }

    /// Decode a bounded set of already validated rows from the immutable file.
    fn page(&self, first: usize) -> NGResult<(Vec<Entry>, ByteLease)> {
        let mut end = first;
        let mut cost = 0usize;
        let mut bytes = 2usize;
        for position in self.rows[first..].iter().take(512) {
            let next_bytes = bytes + position.encoded as usize + 1;
            let next_cost = cost + position.retained as usize;
            if next_bytes > 512 * 1024 || next_cost > 8 * 1024 * 1024 {
                break;
            }
            cost = next_cost;
            bytes = next_bytes;
            end += 1;
        }
        if end == first {
            return Err(
                EngineeringError::Capacity("one project point exceeds page admission").into(),
            );
        }
        let credit = self
            .budget
            .reserve(cost + bytes * 2)
            .ok_or(EngineeringError::Capacity("project staging"))?;
        let mut rows = Vec::with_capacity(end - first);
        for position in &self.rows[first..end] {
            rows.push(match (&self.contents, &position.location) {
                (Contents::Text(bytes), Location::Bytes { begin, end }) => declaration(
                    self.protocol,
                    serde_json::from_slice(&bytes[*begin as usize..*end as usize])?,
                )?,
                (Contents::Sheet(cells), Location::Worksheet(index)) => {
                    workbook::candidate(self.protocol, &cells[*index as usize])?
                }
                _ => {
                    return Err(EngineeringError::Integrity(
                        "candidate index belongs to another input format",
                    )
                    .into())
                }
            });
        }
        Ok((rows, credit))
    }
}

impl<'de> Visitor<'de> for &mut ProjectScan<'_> {
    type Value = ();

    fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
        output.write_str("a bounded point table")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<(), A::Error> {
        while let Some(raw) = sequence.next_element::<&'de RawValue>()? {
            if self.rows.len() >= self.limit {
                *self.error = Some(
                    EngineeringError::Limit {
                        resource: "draft_candidates",
                        requested: self.rows.len() + 1,
                        maximum: self.limit,
                    }
                    .into(),
                );
                return Err(A::Error::custom("project row limit"));
            }
            if self.deadline.is_some_and(|end| Instant::now() >= end) {
                *self.error = Some(EngineeringError::Deadline.into());
                return Err(A::Error::custom("project deadline"));
            }
            if let Err(problem) = self.inspect(raw) {
                *self.error = Some(match problem {
                    NGError::Engineering(EngineeringError::InvalidInput(reason)) => {
                        invalid(&format!("points[{}]: {reason}", self.rows.len()))
                    }
                    other => other,
                });
                return Err(A::Error::custom("project row"));
            }
        }
        Ok(())
    }
}

impl CommissioningService {
    /// Validate the whole original before retaining a source. Release the writer
    /// after every page and expose rows only after the final version check.
    pub(super) async fn import_project(
        &self,
        access: Authority,
        principal: AuthenticatedPrincipal,
        draft: &Draft,
        label: String,
        original: Original,
        permit: OwnedSemaphorePermit,
    ) -> NGResult<DraftVersion> {
        let protocol = draft.protocol;
        let limit = self.limits.max_candidates;
        let input = self.input_bytes;
        let budget = self.budget.clone();
        let raw_credit = budget
            .reserve(match &original {
                Original::Project(raw) => raw.get().len(),
                Original::Workbook(table) => {
                    table.archive_bytes().saturating_add(table.row_bytes())
                }
            })
            .ok_or(EngineeringError::Capacity("commissioning table backing"))?;
        let (table, mut source, bytes) = self
            .cpu
            .submit(|| {
                move || {
                    let parsed = match original {
                        Original::Project(raw) => {
                            let _raw = raw_credit;
                            Project::parse(
                                protocol,
                                raw,
                                budget,
                                permit,
                                limit,
                                input,
                                access.deadline,
                            )
                            .and_then(|table| {
                                let Contents::Text(ref bytes) = table.contents else {
                                    return Err(EngineeringError::Integrity(
                                        "expected text project",
                                    )
                                    .into());
                                };
                                let original = bytes.clone();
                                Ok((table, original, SourceKind::Engineering))
                            })
                        }
                        Original::Workbook(table) => Project::spreadsheet(
                            protocol,
                            table,
                            raw_credit,
                            permit,
                            limit,
                            input,
                            access.deadline,
                        )
                        .map(|(table, original)| (table, original, SourceKind::Workbook)),
                    };
                    Ok(parsed.map(|(table, bytes, kind)| {
                        let source = Source {
                            retired: 0,
                            id: Uuid::new_v4(),
                            kind,
                            label,
                            digest: Sha256::digest(&bytes).into(),
                            asset: None,
                            coverage: Coverage {
                                complete: true,
                                ..Coverage::default()
                            },
                            entries: table.rows.len(),
                            created_ms: Utc::now().timestamp_millis(),
                        };
                        (Arc::new(table), source, bytes)
                    }))
                }
            })?
            .await??;
        let deadline = access.deadline.ok_or(EngineeringError::Deadline)?;
        let asset = time::timeout_at(
            deadline.into(),
            self.engineering.import_document(bytes, principal),
        )
        .await
        .map_err(|_| EngineeringError::Deadline)??;
        if <[u8; 32]>::from(asset.digest) != source.digest {
            return Err(EngineeringError::Integrity(
                "project bytes changed during catalog registration",
            )
            .into());
        }
        source.asset = Some(asset.digest);
        let id = source.id;
        let version = draft.version;
        self.store
            .edit(access, version, Edit::BeginSource(source))
            .await?;
        let result = self.stage_indexed(access, version, id, table).await;
        if result.is_err() {
            if let Err(error) = self.store.edit(access, version, Edit::Abandon(id)).await {
                tracing::warn!(%id,%error,"Incomplete point table awaits cleanup");
            }
        }
        result
    }

    /// At most one materialized transfer page and one disk operation per task.
    async fn stage_indexed(
        &self,
        access: Authority,
        v: DraftVersion,
        id: Uuid,
        table: Arc<Project>,
    ) -> NGResult<DraftVersion> {
        let mut first = 0;
        while first < table.rows.len() {
            let source = Arc::clone(&table);
            let (rows, _credit) = self
                .cpu
                .submit(|| move || Ok(source.page(first)))?
                .await??;
            let after = u32::try_from(first)?;
            first += rows.len();
            self.store
                .edit(
                    access,
                    v,
                    Edit::Append {
                        source_id: id,
                        after,
                        rows,
                    },
                )
                .await?;
        }
        self.store.edit(access, v, Edit::Seal(id)).await
    }
}
