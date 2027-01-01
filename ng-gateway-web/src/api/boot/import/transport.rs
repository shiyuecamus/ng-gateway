//! Original-arrival upload bounds and actual HTTP/native work retirement.

use super::{
    retained::{error_bytes, WorkbookResult},
    transport_quota::{Refusal, TransportQuota},
};
use crate::{
    ingress::{input_error, RequestArrival},
    response::{error::WebError, WebResult},
};
use actix_multipart::Multipart;
use chrono::Utc;
use futures_util::StreamExt;
use ng_gateway_domain::{
    domain::{
        driver::TemplateQuery,
        resource_quota::{
            web_template_transport::{WebTemplateQuotaSource, WebTemplateTransportQuotaSnapshot},
            web_template_workbook::{
                InstalledWorkbookLimit, WebTemplateWorkbookQuotaKey,
                WebTemplateWorkbookQuotaSnapshot,
            },
            GlobalQuotaKey, QuotaAmount,
        },
    },
    error::{NGError, NGResult},
    settings::TemplateImport,
    web::input::RequestInput,
};
use ng_gateway_models::commissioning::Protocol;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
use ng_gateway_sdk::{
    error::DriverError,
    ui_schema::{
        workbook::{commissioning::Table, TemplateReadLimits},
        DriverSchemas, FlattenEntity, ParsedDriverTemplate, TemplateMetadata,
    },
};
use rust_xlsxwriter::Workbook;
use serde_json::Value;
use std::{
    array,
    io::{
        Cursor, Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Seek, SeekFrom,
        Write,
    },
    mem,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time,
};
use tokio_util::sync::CancellationToken;

/// Only the actual host or an explicitly isolated real service constructs this binding.
pub(crate) struct Service {
    policy: TemplateImport,
    slots: Arc<Semaphore>,
    quota: Arc<TransportQuota>,
    capacity_floor: usize,
    capacity_ceiling: usize,
}

/// The file and its original receiving credit travel into the accepted job together.
pub(crate) struct Upload {
    bytes: BackingOwner<Vec<u8>, ByteLease>,
    slot: OwnedSemaphorePermit,
    deadline: Instant,
}

impl Service {
    /// Borrow the immutable policy used by the actual table import and export producers.
    pub(crate) fn policy(&self) -> &TemplateImport {
        &self.policy
    }

    /// Bind startup policy to the original process domain before opening a listener.
    pub(crate) fn new(policy: TemplateImport, original: &ByteBudget) -> NGResult<Self> {
        policy.validate_under_storage(original.limit())?;
        Ok(Self {
            slots: Arc::new(Semaphore::new(policy.max_jobs)),
            quota: Arc::new(TransportQuota::new()),
            capacity_floor: policy
                .limits
                .capacity_floor()
                .map_err(|error| NGError::ConfigurationError(error.to_string()))?,
            capacity_ceiling: original.limit() - policy.limits.max_file_bytes,
            policy,
        })
    }

    /// Stop observation of new admission with the original Web ingress.
    pub(crate) fn retire_admission(&self) {
        self.quota.accepting.store(false, Ordering::Release);
    }

    fn admit_job(&self) -> WebResult<OwnedSemaphorePermit> {
        let slot = Arc::clone(&self.slots).try_acquire_owned().map_err(|_| {
            self.quota.refuse(Refusal::Jobs);
            WebError::TooManyRequests
        })?;
        self.quota
            .observe_jobs(self.policy.max_jobs - self.slots.available_permits());
        Ok(slot)
    }

    fn deadline(&self, arrival: &RequestArrival) -> WebResult<Instant> {
        arrival
            .received_at
            .checked_add(Duration::from_millis(self.policy.timeout_ms))
            .ok_or_else(|| {
                self.quota.refuse(Refusal::Deadline);
                WebError::RequestTimeout
            })
    }

    /// Acquire count before the first body byte; charge replacement backing before growing it.
    pub(crate) async fn upload(
        &self,
        arrival: &RequestArrival,
        multipart: &mut Multipart,
    ) -> WebResult<RequestInput<Upload>> {
        let slot = self.admit_job()?;
        let deadline = self.deadline(arrival)?;
        let read = async {
            arrival
                .origin
                .bind_business_deadline(deadline)
                .map_err(input_error)?;
            let context = arrival.fixed(())?;
            let original = context.origin().allocation_budget().clone();
            context.check().map_err(input_error)?;
            let mut field = multipart
                .next()
                .await
                .ok_or_else(|| WebError::BadRequest("No file uploaded".into()))??;
            if field.name() != Some("file") {
                return Err(WebError::BadRequest(
                    "workbook field must be named file".into(),
                ));
            }
            let mut backing = ByteLease::new(original.clone());
            let mut bytes = Vec::<u8>::new();
            while let Some(chunk) = field.next().await {
                context.check().map_err(input_error)?;
                let chunk = chunk?;
                let needed = bytes.len().checked_add(chunk.len()).ok_or_else(|| {
                    self.quota.refuse(Refusal::UploadBytes);
                    WebError::PayloadTooLarge
                })?;
                if needed > self.policy.limits.max_file_bytes {
                    self.quota.refuse(Refusal::UploadBytes);
                    return Err(WebError::PayloadTooLarge);
                }
                if needed > bytes.capacity() {
                    let capacity = needed
                        .checked_next_power_of_two()
                        .unwrap_or(needed)
                        .min(self.policy.limits.max_file_bytes);
                    let replacement_credit = original.reserve(capacity).ok_or_else(|| {
                        self.quota.refuse(Refusal::Reservation);
                        WebError::TooManyRequests
                    })?;
                    let mut replacement = Vec::new();
                    replacement
                        .try_reserve_exact(capacity)
                        .map_err(|_| WebError::TooManyRequests)?;
                    if replacement.capacity() != capacity {
                        return Err(WebError::TooManyRequests);
                    }
                    replacement.extend_from_slice(&bytes);
                    drop(mem::replace(&mut bytes, replacement));
                    backing = replacement_credit;
                }
                bytes.extend_from_slice(&chunk);
            }
            // Multipart cannot advance its parent while this Field owns the reader.
            drop(field);
            // A template request contains one file, with no ignored suffix form parts.
            if multipart.next().await.transpose()?.is_some() {
                return Err(WebError::BadRequest(
                    "Expected exactly one template file".into(),
                ));
            }
            if bytes.is_empty() {
                return Err(WebError::BadRequest("Empty template file".into()));
            }
            let file_bytes = bytes.len();
            context.check().map_err(input_error)?;
            let admitted = context.map(|()| Upload {
                bytes: BackingOwner::new(bytes, backing),
                slot,
                deadline,
            });
            self.quota.observe_upload(file_bytes);
            Ok(admitted)
        };
        match time::timeout_at(deadline.into(), read).await {
            Ok(Err(WebError::RequestTimeout)) | Err(_) => {
                self.quota.refuse(Refusal::Deadline);
                Err(WebError::RequestTimeout)
            }
            Ok(result) => result,
        }
    }

    /// Accepted work remains in the existing registry through the actual blocking join.
    /// Cancelling only the HTTP waiter signals the callback and never drops its native slot.
    pub(in crate::api::boot) async fn prepare<T, F>(
        &self,
        arrival: &RequestArrival,
        input: RequestInput<Upload>,
        schema: Value,
        driver_type: String,
        entity: FlattenEntity,
        make: F,
    ) -> RequestInput<WebResult<T>>
    where
        T: WorkbookResult + Send + 'static,
        F: FnOnce(
                ParsedDriverTemplate,
                &TemplateReadLimits,
                &mut dyn FnMut() -> Result<(), DriverError>,
            ) -> WebResult<T>
            + Send
            + 'static,
    {
        let deadline = input.deadline;
        let parts = input.into_parts();
        let Upload { bytes, slot, .. } = parts.value;
        let input = parts.retention.wrap(bytes);
        let limits = self.policy.limits;
        let capacity = self.policy.capacity_bytes;
        let quota = Arc::clone(&self.quota);
        self.work(arrival, input, slot, deadline, move |bytes, check| {
            check_schema(&schema, &limits, capacity, check)?;
            let schemas: DriverSchemas = serde_json::from_value(schema).map_err(|error| {
                WebError::InternalError(format!("Invalid driver schemas: {error}"))
            })?;
            let parsed = schemas
                .parse_template(
                    Cursor::new(bytes),
                    &driver_type,
                    entity,
                    &limits,
                    &mut *check,
                )
                .map_err(|error| {
                    if matches!(&error, DriverError::ResourceExhausted { .. }) {
                        quota.refuse(Refusal::WorkbookResources);
                    }
                    parse_error(error)
                })?;
            check().map_err(parse_error)?;
            quota.observe_workbook(parsed.rows.last().map(|row| row.row_index));
            drop(schemas);
            make(parsed, &limits, check)
        })
        .await
    }

    /// Decode one literal engineering table on the existing upload, deadline and blocking owner.
    pub(in crate::api::boot) async fn commissioning(
        &self,
        arrival: &RequestArrival,
        input: RequestInput<Upload>,
        protocol: Protocol,
    ) -> RequestInput<WebResult<Table>> {
        let parts = input.into_parts();
        let Upload {
            bytes,
            slot,
            deadline,
        } = parts.value;
        let input = parts.retention.wrap(bytes);
        let receiving = input.storage_credit().clone();
        let limits = self.policy.limits;
        let quota = Arc::clone(&self.quota);
        self.work(arrival, input, slot, deadline, move |bytes, check| {
            let raw = bytes.transfer(&receiving).map_err(input_error)?;
            let table = Table::read(raw, protocol, &limits, check).map_err(|cause| {
                if matches!(&cause, DriverError::ResourceExhausted { .. }) {
                    quota.refuse(Refusal::WorkbookResources);
                }
                parse_error(cause)
            })?;
            quota.observe_workbook(Some(table.row_count() + 1));
            Ok(table)
        })
        .await
    }

    /// Generate the original template on the same accepted work/join owner and bounded writer.
    pub(crate) async fn export_template(
        &self,
        arrival: &RequestArrival,
        input: RequestInput<TemplateQuery>,
        schema: Value,
        mut metadata: TemplateMetadata,
        entity: FlattenEntity,
    ) -> RequestInput<WebResult<Vec<u8>>> {
        let slot = match self.admit_job() {
            Ok(slot) => slot,
            Err(error) => return input.map(|_| Err(error)),
        };
        let deadline = match self.deadline(arrival) {
            Ok(deadline) => deadline,
            Err(error) => return input.map(|_| Err(error)),
        };
        let maximum = self.policy.max_export_bytes;
        let limits = self.policy.limits;
        let capacity = self.policy.capacity_bytes;
        let quota = Arc::clone(&self.quota);
        self.work(arrival, input, slot, deadline, move |query, check| {
            check_schema(&schema, &limits, capacity, check)?;
            let schemas: DriverSchemas = serde_json::from_value(schema).map_err(|error| {
                WebError::InternalError(format!("Invalid driver schemas: {error}"))
            })?;
            metadata.locale = query.locale.unwrap_or_else(|| "zh-CN".into());
            schemas.check_template(entity).map_err(parse_error)?;
            let template = schemas.build_template(entity, &metadata.locale);
            if template.columns.len() > limits.max_columns as usize {
                return Err(WebError::UnprocessableEntity(
                    "Template limit exceeded: columns".into(),
                ));
            }
            let mut items = 0_usize;
            for column in &template.columns {
                check().map_err(parse_error)?;
                if let Some(values) = &column.enum_items_localized {
                    items = items
                        .checked_add(values.len())
                        .ok_or(WebError::TooManyRequests)?;
                    if items > limits.max_shared_strings {
                        return Err(WebError::UnprocessableEntity(
                            "Template limit exceeded: enum items".into(),
                        ));
                    }
                }
            }
            check().map_err(parse_error)?;
            let mut output = TemplateOutput {
                cursor: Cursor::new(Vec::new()),
                maximum,
                refused: None,
            };
            let result = template.write_with_meta_to_writer(&metadata, &mut output);
            if let Some(rejection) = output.refused {
                if matches!(rejection, OutputRejection::Limit) {
                    quota.refuse(Refusal::ExportBytes);
                }
                return Err(WebError::UnprocessableEntity(
                    "Template limit exceeded: encoded output bytes".into(),
                ));
            }
            result.map_err(|error| WebError::InternalError(error.to_string()))?;
            let bytes = output.cursor.into_inner();
            quota.observe_export(bytes.len());
            Ok(bytes)
        })
        .await
    }

    /// Encode a real business workbook while its input and native publication remain owned.
    pub(crate) async fn export_workbook<I, F>(
        &self,
        arrival: &RequestArrival,
        input: RequestInput<I>,
        make: F,
    ) -> RequestInput<WebResult<Vec<u8>>>
    where
        I: Send + 'static,
        F: FnOnce(
                &I,
                &TemplateImport,
                &mut dyn FnMut() -> Result<(), DriverError>,
            ) -> WebResult<Workbook>
            + Send
            + 'static,
    {
        let slot = match self.admit_job() {
            Ok(slot) => slot,
            Err(error) => return input.map(|_| Err(error)),
        };
        let deadline = match self.deadline(arrival) {
            Ok(deadline) => deadline,
            Err(error) => return input.map(|_| Err(error)),
        };
        let policy = self.policy;
        let quota = Arc::clone(&self.quota);
        self.work(arrival, input, slot, deadline, move |input, check| {
            let mut workbook = make(&input, &policy, check)?;
            check().map_err(parse_error)?;
            let mut output = TemplateOutput {
                cursor: Cursor::new(Vec::new()),
                maximum: policy.max_export_bytes,
                refused: None,
            };
            let result = workbook.save_to_writer(&mut output);
            if let Some(rejection) = output.refused {
                if matches!(rejection, OutputRejection::Limit) {
                    quota.refuse(Refusal::ExportBytes);
                }
                return Err(WebError::UnprocessableEntity(
                    "Workbook limit exceeded: encoded output bytes".into(),
                ));
            }
            result.map_err(|error| WebError::InternalError(error.to_string()))?;
            // Keep the real source/publication alive through encoding and its final fence.
            check().map_err(parse_error)?;
            drop(workbook);
            drop(input);
            let bytes = output.cursor.into_inner();
            quota.observe_export(bytes.len());
            Ok(bytes)
        })
        .await
    }

    async fn work<I, T, F>(
        &self,
        arrival: &RequestArrival,
        input: RequestInput<I>,
        slot: OwnedSemaphorePermit,
        deadline: Instant,
        make: F,
    ) -> RequestInput<WebResult<T>>
    where
        I: Send + 'static,
        T: WorkbookResult + Send + 'static,
        F: FnOnce(I, &mut dyn FnMut() -> Result<(), DriverError>) -> WebResult<T> + Send + 'static,
    {
        let context = input.context();
        if let Err(error) = context.check() {
            let error = input_error(error);
            if matches!(error, WebError::RequestTimeout) {
                self.quota.refuse(Refusal::Deadline);
            }
            return input.map(|_| Err(error));
        }
        let Some(mut workspace) = context
            .origin()
            .allocation_budget()
            .reserve(self.policy.capacity_bytes)
        else {
            self.quota.refuse(Refusal::Reservation);
            return input.map(|_| Err(WebError::TooManyRequests));
        };
        let work_limit = self.policy.limits.max_validation_work;
        let quota = Arc::clone(&self.quota);
        let duration = Duration::from_millis(self.policy.timeout_ms);
        let cancel = CancellationToken::new();
        let _observer = cancel.clone().drop_guard();
        let worker_arrival = arrival.clone();
        let result = arrival.run_input(input, move |value, original| async move {
            let _slot = slot;
            let check_context = original.context();
            worker_arrival
                .blocking(original, value, move |value| {
                    let mut check = || {
                        if Instant::now() >= deadline {
                            return Err(DriverError::Timeout(duration));
                        }
                        if cancel.is_cancelled() {
                            return Err(DriverError::ServiceUnavailable);
                        }
                        check_context.check().map_err(|error| match error.kind() {
                            StdErrorKind::TimedOut => DriverError::Timeout(duration),
                            _ => DriverError::ServiceUnavailable,
                        })
                    };
                    check().map_err(parse_error)?;
                    let outcome = make(value, &mut check);
                    check().map_err(parse_error)?;
                    // Conversion has retired every temporary owner. Keep only the
                    // returned graph charged through the join and the recipient.
                    let retained = match &outcome {
                        Ok(value) => value.retained_bytes(work_limit),
                        Err(error) => Some(error_bytes(error, workspace.bytes())),
                    };
                    if retained.is_none_or(|bytes| !workspace.shrink_to(bytes)) {
                        quota.refuse(Refusal::WorkbookResources);
                        return Err(WebError::PayloadTooLarge);
                    }
                    Ok(BackingOwner::new(outcome, workspace))
                })
                .await
        });
        let response = match time::timeout_at(deadline.into(), result).await {
            Ok(result) => {
                if Instant::now() >= deadline {
                    result.map(|_| Err(WebError::RequestTimeout))
                } else {
                    result
                }
            }
            Err(_) => context.map(|()| Err(WebError::RequestTimeout)),
        };
        let receiving = response.storage_credit().clone();
        response.map(|outcome| {
            let published =
                outcome.and_then(|output| output.transfer(&receiving).map_err(input_error)?);
            if matches!(published, Err(WebError::RequestTimeout)) {
                self.quota.refuse(Refusal::Deadline);
            }
            published
        })
    }
}

impl WebTemplateQuotaSource for Service {
    fn sample_template_transport(&self) -> WebTemplateTransportQuotaSnapshot {
        WebTemplateTransportQuotaSnapshot {
            owner_id: self.quota.id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting: self.quota.accepting.load(Ordering::Acquire),
            jobs: self
                .quota
                .jobs(self.policy.max_jobs, self.slots.available_permits()),
            timeout_ms: QuotaAmount(self.policy.timeout_ms),
            capacity_bytes: self.policy.capacity_bytes.into(),
            capacity_floor: self.capacity_floor.into(),
            capacity_ceiling: self.capacity_ceiling.into(),
            max_export_bytes: self.policy.max_export_bytes.into(),
            peak_export_bytes: self.quota.peak_export(),
            max_upload_bytes: self.policy.limits.max_file_bytes.into(),
            peak_upload_bytes: self.quota.peak_upload(),
            refused_upload_bytes: self.quota.refused(Refusal::UploadBytes),
            refused_jobs: self.quota.refused(Refusal::Jobs),
            refused_reservations: self.quota.refused(Refusal::Reservation),
            refused_deadline: self.quota.refused(Refusal::Deadline),
            refused_export_bytes: self.quota.refused(Refusal::ExportBytes),
        }
    }

    fn sample_template_workbook(&self) -> WebTemplateWorkbookQuotaSnapshot {
        let parsed_workbooks = self.quota.parsed_workbooks();
        WebTemplateWorkbookQuotaSnapshot {
            owner_id: self.quota.id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting: self.quota.accepting.load(Ordering::Acquire),
            limits: array::from_fn(|index| {
                let key = WebTemplateWorkbookQuotaKey::ALL[index];
                InstalledWorkbookLimit {
                    key,
                    limit: key.installed(&self.policy.limits),
                }
            }),
            peak_uploaded_bytes: self.quota.peak_upload(),
            peak_parsed_data_row: self.quota.peak_parsed_row(),
            parsed_workbooks,
            refused_upload_bytes: self.quota.refused(Refusal::UploadBytes),
            refused_workbook_resources: self.quota.refused(Refusal::WorkbookResources),
        }
    }
}

enum OutputRejection {
    Limit,
    InvalidSeek,
}

/// A seek-capable XLSX writer cannot allocate beyond the configured response bound.
struct TemplateOutput {
    cursor: Cursor<Vec<u8>>,
    maximum: usize,
    refused: Option<OutputRejection>,
}

impl Write for TemplateOutput {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let end = self
            .cursor
            .position()
            .checked_add(bytes.len() as u64)
            .and_then(|n| usize::try_from(n).ok());
        let Some(end) = end.filter(|end| *end <= self.maximum) else {
            self.refused = Some(OutputRejection::Limit);
            return Err(IoError::new(
                StdErrorKind::FileTooLarge,
                "template output bytes",
            ));
        };
        let length = self.cursor.get_ref().len();
        self.cursor
            .get_mut()
            .try_reserve_exact(end.saturating_sub(length))
            .map_err(IoError::other)?;
        self.cursor.write(bytes)
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

impl Seek for TemplateOutput {
    fn seek(&mut self, position: SeekFrom) -> StdResult<u64> {
        let desired = match position {
            SeekFrom::Start(value) => i128::from(value),
            SeekFrom::Current(delta) => i128::from(self.cursor.position()) + i128::from(delta),
            SeekFrom::End(delta) => self.cursor.get_ref().len() as i128 + i128::from(delta),
        };
        if desired < 0 || desired > self.maximum as i128 {
            self.refused = Some(if desired < 0 {
                OutputRejection::InvalidSeek
            } else {
                OutputRejection::Limit
            });
            return Err(IoError::new(
                StdErrorKind::InvalidInput,
                "template output seek",
            ));
        }
        self.cursor.seek(SeekFrom::Start(desired as u64))
    }
}

pub(crate) fn parse_error(error: DriverError) -> WebError {
    match error {
        DriverError::CapabilityNotSupported { .. } => {
            WebError::UnprocessableEntity(error.to_string())
        }
        DriverError::Timeout(_) => WebError::RequestTimeout,
        DriverError::ServiceUnavailable => WebError::ServiceUnavailable,
        DriverError::ResourceExhausted { resource } => {
            WebError::UnprocessableEntity(format!("Template limit exceeded: {resource}"))
        }
        error => WebError::BadRequest(error.to_string()),
    }
}

fn check_schema(
    schema: &Value,
    limits: &TemplateReadLimits,
    capacity: usize,
    check: &mut dyn FnMut() -> Result<(), DriverError>,
) -> WebResult<()> {
    let bytes = schema_data_bytes(schema, check)?;
    let base = limits.capacity_floor().map_err(parse_error)?;
    // Covers source, selector/case, synthetic enum and localized metadata copies.
    if bytes
        .checked_mul(8)
        .and_then(|bytes| base.checked_add(bytes))
        .is_none_or(|required| required > capacity)
    {
        return Err(WebError::TooManyRequests);
    }
    Ok(())
}

fn schema_data_bytes(
    value: &Value,
    check: &mut dyn FnMut() -> Result<(), DriverError>,
) -> WebResult<usize> {
    check().map_err(parse_error)?;
    let mut bytes = mem::size_of::<Value>();
    match value {
        Value::String(value) => {
            bytes = bytes
                .checked_add(value.capacity())
                .ok_or(WebError::TooManyRequests)?
        }
        Value::Number(value) => {
            bytes = bytes
                .checked_add(value.to_string().len())
                .ok_or(WebError::TooManyRequests)?
        }
        Value::Array(values) => {
            for value in values {
                bytes = bytes
                    .checked_add(schema_data_bytes(value, check)?)
                    .ok_or(WebError::TooManyRequests)?;
            }
        }
        Value::Object(values) => {
            for (key, value) in values {
                bytes = bytes
                    .checked_add(key.capacity())
                    .and_then(|n| n.checked_add(mem::size_of::<String>()))
                    .ok_or(WebError::TooManyRequests)?;
                bytes = bytes
                    .checked_add(schema_data_bytes(value, check)?)
                    .ok_or(WebError::TooManyRequests)?;
            }
        }
        _ => {}
    }
    Ok(bytes)
}
