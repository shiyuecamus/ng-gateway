use opcua_nodes::events::event::Event;
use std::{collections::BTreeMap, time::Instant};

use opcua_nodes::events::validation::ParsedEventFilter;
use opcua_nodes::TypeTree;
use std::time::Duration;

use super::MonitoredItemHandle;
use crate::{info::ServerInfo, node_manager::ParsedReadValueId};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{
        buffer::AdmittedRing, cloning::AdmittedClone, shared::SharedDecoded, DecodeScope, Decoded,
    },
    extension_object::{body::ExtensionBody, ExtensionObject},
    ContextOwned, EncodingResult, Error,
};
use opcua_types::{
    DataChangeFilter, DataValue, DateTime, EventFieldList, EventFilter, EventFilterResult,
    MonitoredItemCreateRequest, MonitoredItemModifyRequest, MonitoredItemNotification,
    MonitoringMode, ParsedDataChangeFilter, StatusCode, TimestampsToReturn,
};

#[derive(Debug)]
pub(crate) enum Notification {
    MonitoredItemNotification(DataSnapshot),
    Event(Decoded<EventFieldList>),
}

impl Notification {
    /// Prepare independent publication ownership without removing the source queue entry.
    pub(crate) fn prepare(&self) -> EncodingResult<Self> {
        match self {
            Self::MonitoredItemNotification(value) => {
                Ok(Self::MonitoredItemNotification(value.clone()))
            }
            Self::Event(value) => Ok(Self::Event(Decoded::cloned(
                value.as_ref(),
                DecodeScope::new(value.allocation_budget()),
            )?)),
        }
    }
}

/// A selected sample is immutable; the source range will not be applied a second time.
#[derive(Debug, Clone)]
pub(crate) struct DataSnapshot {
    pub value: SharedDecoded<DataValue>,
    client_handle: u32,
    timestamps: TimestampsToReturn,
    overflow: bool,
}

impl DataSnapshot {
    /// Materialize the actual protocol value under its original domain for response construction.
    pub(crate) fn materialize(self) -> EncodingResult<Decoded<MonitoredItemNotification>> {
        let value = Decoded::cloned(
            self.value.as_ref(),
            DecodeScope::new(self.value.allocation_budget()),
        )?;
        Ok(value.map(|mut value| {
            if !matches!(
                self.timestamps,
                TimestampsToReturn::Source | TimestampsToReturn::Both
            ) {
                value.source_timestamp = None;
                value.source_picoseconds = None;
            }
            if !matches!(
                self.timestamps,
                TimestampsToReturn::Server | TimestampsToReturn::Both
            ) {
                value.server_timestamp = None;
                value.server_picoseconds = None;
            }
            if self.overflow {
                value.status = Some(value.status().set_overflow(true));
            }
            MonitoredItemNotification {
                client_handle: self.client_handle,
                value,
            }
        }))
    }
}

impl TryFrom<f64> for SamplingInterval {
    type Error = Error;
    fn try_from(interval: f64) -> EncodingResult<Self> {
        if !interval.is_finite() {
            return Err(Error::new(
                StatusCode::BadOutOfRange,
                "Sampling interval must be finite",
            ));
        }
        if interval < 0.0 {
            return Err(Error::new(
                StatusCode::BadOutOfRange,
                "Sampling default must resolve before monotonic scheduling",
            ));
        }
        if interval == 0.0 {
            return Ok(SamplingInterval::Zero);
        }
        let duration = Duration::try_from_secs_f64(interval / 1000.0).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfRange,
                "Sampling interval exceeds the monotonic duration domain",
            )
        })?;
        if duration.is_zero() || Instant::now().checked_add(duration).is_none() {
            return Err(Error::new(
                StatusCode::BadOutOfRange,
                "Sampling interval cannot be scheduled at native precision",
            ));
        }
        Ok(SamplingInterval::NonZero(duration))
    }
}

#[derive(Debug, Clone)]
/// Parsed filter type for a monitored item.
pub enum FilterType {
    None,
    DataChangeFilter(ParsedDataChangeFilter),
    EventFilter(ParsedEventFilter),
}

/// Logical filter diagnostics and parsed state have distinct allocation owners.
struct ParsedMonitoredFilter {
    report: Option<Decoded<EventFilterResult>>,
    filter: Result<FilterType, StatusCode>,
}

impl FilterType {
    /// Parse actual typed observers; logical diagnostics and admission failures stay distinct.
    fn parse(
        filter: ExtensionObject,
        eu_range: Option<(f64, f64)>,
        tree: &dyn TypeTree,
    ) -> EncodingResult<ParsedMonitoredFilter> {
        if filter.is_null() {
            return Ok(ParsedMonitoredFilter {
                report: None,
                filter: Ok(Self::None),
            });
        }
        let filter = match ExtensionBody::<DataChangeFilter>::try_from(filter) {
            Ok(body) => {
                let raw = DataChangeFilter {
                    trigger: body.trigger,
                    deadband_type: body.deadband_type,
                    deadband_value: body.deadband_value,
                };
                return Ok(ParsedMonitoredFilter {
                    report: None,
                    filter: ParsedDataChangeFilter::parse(raw, eu_range)
                        .map(Self::DataChangeFilter),
                });
            }
            Err(filter) => filter,
        };
        match ExtensionBody::<EventFilter>::try_from(filter) {
            Ok(body) => {
                let (report, parsed) = ParsedEventFilter::new(body, tree)?;
                Ok(ParsedMonitoredFilter {
                    report: Some(report),
                    filter: parsed.map(Self::EventFilter),
                })
            }
            Err(_) => Ok(ParsedMonitoredFilter {
                report: None,
                filter: Err(StatusCode::BadFilterNotAllowed),
            }),
        }
    }
}

#[derive(Debug)]
/// Container for a request to create a single monitored item.
pub struct CreateMonitoredItem {
    id: u32,
    subscription_id: u32,
    item_to_monitor: SharedDecoded<ParsedReadValueId>,
    monitoring_mode: MonitoringMode,
    client_handle: u32,
    discard_oldest: bool,
    queue_size: usize,
    /// Validated period or its original typed parameter rejection.
    sampling_interval: Result<SamplingInterval, StatusCode>,
    /// Actual backend floor retained through subsequent item modification.
    minimum_sampling_interval: f64,
    initial_value: Option<SharedDecoded<DataValue>>,
    status_code: StatusCode,
    filter: FilterType,
    filter_res: Option<Decoded<EventFilterResult>>,
    timestamps_to_return: TimestampsToReturn,
    eu_range: Option<(f64, f64)>,
    budget: ByteBudget,
    encoding: SharedDecoded<ContextOwned>,
    max_queue_size: usize,
}

/// Takes the requested sampling interval value supplied by client and ensures it is within
/// the range supported by the server
/// Resolve a requested default once, retaining the server's configured lower bound.
fn resolve_sampling_interval(
    info: &ServerInfo,
    requested: f64,
    publishing_interval: Duration,
) -> f64 {
    let requested = if requested.is_finite() && requested < 0.0 {
        publishing_interval.as_secs_f64() * 1000.0
    } else {
        requested
    };
    if requested.is_finite()
        && requested >= 0.0
        && (requested == 0.0
            || requested < info.config.limits.subscriptions.min_sampling_interval_ms)
    {
        info.config.limits.subscriptions.min_sampling_interval_ms
    } else {
        requested
    }
}

/// Takes the requested queue size and ensures it is within the range supported by the server
fn sanitize_queue_size(info: &ServerInfo, requested_queue_size: usize) -> usize {
    if requested_queue_size == 0 || requested_queue_size == 1 {
        // For data monitored items 0 -> 1
        // Future - for event monitored items, queue size should be the default queue size for event notifications
        1
    // Future - for event monitored items, the minimum queue size the server requires for event notifications
    } else if requested_queue_size
        > info
            .config
            .limits
            .subscriptions
            .max_monitored_item_queue_size
    {
        info.config
            .limits
            .subscriptions
            .max_monitored_item_queue_size
    // Future - for event monitored items MaxUInt32 returns the maximum queue size the server support
    // for event notifications
    } else {
        requested_queue_size
    }
}

impl CreateMonitoredItem {
    pub(crate) fn new(
        req: MonitoredItemCreateRequest,
        handle: MonitoredItemHandle,
        info: &ServerInfo,
        timing: crate::subscriptions::MonitoredItemTiming,
        type_tree: &dyn TypeTree,
        eu_range: Option<(f64, f64)>,
        encoding: SharedDecoded<ContextOwned>,
    ) -> EncodingResult<Self> {
        let crate::subscriptions::MonitoredItemTiming {
            timestamps_to_return,
            publishing_interval,
        } = timing;
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            encoding.allocation_budget(),
            &info.allocation_budget,
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Monitored context belongs to another byte domain",
            ));
        }
        let ParsedMonitoredFilter {
            report: filter_res,
            filter,
        } = FilterType::parse(req.requested_parameters.filter, eu_range, type_tree)?;
        let requested_interval = resolve_sampling_interval(
            info,
            req.requested_parameters.sampling_interval,
            publishing_interval,
        );
        let minimum_sampling_interval = info.config.limits.subscriptions.min_sampling_interval_ms;
        let queue_size = sanitize_queue_size(info, req.requested_parameters.queue_size as usize);
        let (filter, mut status) = match filter {
            Ok(filter) => (filter, StatusCode::BadNodeIdUnknown),
            Err(status) => (FilterType::None, status),
        };
        let sampling_interval = SamplingInterval::try_from(requested_interval)
            .and_then(|period| {
                SamplingInterval::try_from(minimum_sampling_interval)?;
                Ok(period)
            })
            .map_err(|error| error.status());
        if let Err(error) = sampling_interval {
            if status == StatusCode::BadNodeIdUnknown {
                status = error;
            }
        }
        let scope = DecodeScope::new(&info.allocation_budget);
        let item_to_monitor = match ParsedReadValueId::parse(&req.item_to_monitor, &scope) {
            Ok(parsed) => SharedDecoded::from(scope.finish(parsed)),
            Err(error)
                if matches!(
                    error,
                    StatusCode::BadEncodingLimitsExceeded
                        | StatusCode::BadOutOfMemory
                        | StatusCode::BadInternalError
                ) =>
            {
                return Err(Error::new(
                    error,
                    "Cannot retain admitted monitored parameters",
                ))
            }
            Err(error) => {
                status = error;
                drop(scope);
                SharedDecoded::build(DecodeScope::new(&info.allocation_budget), |_| {
                    Ok(ParsedReadValueId::default())
                })?
            }
        };
        Ok(Self {
            id: handle.monitored_item_id,
            subscription_id: handle.subscription_id,
            item_to_monitor,
            monitoring_mode: req.monitoring_mode,
            client_handle: req.requested_parameters.client_handle,
            discard_oldest: req.requested_parameters.discard_oldest,
            queue_size,
            sampling_interval,
            minimum_sampling_interval,
            initial_value: None,
            status_code: status,
            filter,
            timestamps_to_return,
            filter_res,
            eu_range,
            budget: info.allocation_budget.clone(),
            encoding,
            max_queue_size: info
                .config
                .limits
                .subscriptions
                .max_monitored_item_queue_size,
        })
    }

    /// Get the monitored item handle of this create request.
    pub fn handle(&self) -> MonitoredItemHandle {
        MonitoredItemHandle {
            monitored_item_id: self.id,
            subscription_id: self.subscription_id,
        }
    }

    /// Construct the unrestricted source read needed before this item's own range projection.
    pub fn source_read(&self) -> EncodingResult<Decoded<ParsedReadValueId>> {
        let scope = DecodeScope::new(&self.budget);
        let source = ParsedReadValueId {
            node_id: self.item_to_monitor.node_id.try_clone(&scope)?,
            attribute_id: self.item_to_monitor.attribute_id,
            index_range: Default::default(),
            data_encoding: self.item_to_monitor.data_encoding.try_clone(&scope)?,
        };
        Ok(scope.finish(source))
    }

    /// Retain the complete source sample in this runtime's original aggregate domain.
    pub fn set_initial_source_value(&mut self, value: Decoded<DataValue>) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            value.allocation_budget(),
            &self.budget,
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Initial sample belongs to another byte domain",
            ));
        }
        self.initial_value = Some(SharedDecoded::from(value));
        Ok(())
    }

    /// Set the status of the monitored item create request.
    /// If this is an error after all node managers have been evulated, the
    /// monitored item will not be created on the server.
    ///
    /// Note: Only consider a monitored item to be created if this is set to a
    /// `Good` status code.
    pub fn set_status(&mut self, status: StatusCode) {
        self.status_code = status;
    }

    /// Attribute to monitor.
    pub fn item_to_monitor(&self) -> &ParsedReadValueId {
        &self.item_to_monitor
    }

    /// Requested monitoring mode.
    pub fn monitoring_mode(&self) -> MonitoringMode {
        self.monitoring_mode
    }

    /// Actual sampling interval; failure results have no revised parameter on the wire.
    pub fn sampling_interval(&self) -> f64 {
        match self.sampling_interval {
            Ok(period) => f64::from(period),
            Err(_) => 0.0,
        }
    }

    /// Borrow the actual validated cadence without parsing its wire representation again.
    pub(crate) fn sampling_period(&self) -> EncodingResult<Duration> {
        self.sampling_interval
            .map(Duration::from)
            .map_err(|status| Error::new(status, "Invalid monitored sampling period"))
    }

    /// Requested queue size.
    pub fn queue_size(&self) -> usize {
        self.queue_size
    }

    /// Requested filter type.
    pub fn filter(&self) -> &FilterType {
        &self.filter
    }

    /// Revise the queue size, setting it equal to the given `queue_size` if it is smaller
    /// or if the requested queue size is 0.
    pub fn revise_queue_size(&mut self, queue_size: usize) {
        if queue_size < self.queue_size && queue_size > 0 || self.queue_size == 0 {
            self.queue_size = queue_size;
        }
    }

    /// Raise the actual supported floor and return a validated monotonic period to the client.
    pub fn revise_sampling_interval(&mut self, sampling_interval: f64) -> EncodingResult<()> {
        let current = self.sampling_interval.map_err(|status| {
            Error::new(
                status,
                "Cannot revise an invalid monitored sampling request",
            )
        })?;
        let revised = SamplingInterval::try_from(sampling_interval)?;
        let wire = f64::from(revised);
        self.minimum_sampling_interval = self.minimum_sampling_interval.max(wire);
        self.sampling_interval = Ok(if wire > f64::from(current) {
            revised
        } else {
            current
        });
        Ok(())
    }

    /// Requested timestamps to return.
    pub fn timestamps_to_return(&self) -> TimestampsToReturn {
        self.timestamps_to_return
    }

    /// Get the current result status code.
    pub fn status_code(&self) -> StatusCode {
        self.status_code
    }

    pub(crate) fn filter_res(&self) -> Option<&EventFilterResult> {
        self.filter_res.as_deref()
    }
}

#[derive(Debug)]
/// State of an active monitored item on the server.
pub struct MonitoredItem {
    id: u32,
    item_to_monitor: SharedDecoded<ParsedReadValueId>,
    monitoring_mode: MonitoringMode,
    // Triggered items are other monitored items in the same subscription which are reported if this
    // monitored item changes.
    triggered_items: BTreeMap<u32, bool>,
    client_handle: u32,
    sampling_interval: SamplingInterval,
    /// Minimum accepted by the source backend when this association was registered.
    minimum_sampling_interval: f64,
    filter: FilterType,
    discard_oldest: bool,
    queue_size: usize,
    notification_queue: AdmittedRing<Notification>,
    timestamps_to_return: TimestampsToReturn,
    last_data_value: Option<SharedDecoded<DataValue>>,
    /// Value skipped due to sampling interval, we keep these
    /// so that we can generate a new notification later.
    sample_skipped_data_value: Option<PendingSample>,
    next_sample_at: Option<Instant>,
    budget: ByteBudget,
    encoding: SharedDecoded<ContextOwned>,
    event_fault_pending: Option<DateTime>,
    triggered_count: usize,
    eu_range: Option<(f64, f64)>,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum SamplingInterval {
    Zero,
    NonZero(Duration),
}

impl From<SamplingInterval> for Duration {
    fn from(interval: SamplingInterval) -> Self {
        match interval {
            SamplingInterval::Zero => Duration::ZERO,
            SamplingInterval::NonZero(period) => period,
        }
    }
}

impl From<SamplingInterval> for f64 {
    fn from(interval: SamplingInterval) -> Self {
        match interval {
            SamplingInterval::Zero => 0.0,
            SamplingInterval::NonZero(period) => period.as_secs_f64() * 1000.0,
        }
    }
}

#[derive(Debug)]
struct PendingSample {
    value: SharedDecoded<DataValue>,
    eligible_at: Option<Instant>,
}

impl MonitoredItem {
    pub(super) fn new(request: &CreateMonitoredItem) -> EncodingResult<Self> {
        let sampling_interval = request.sampling_interval.map_err(|status| {
            Error::new(
                status,
                "Cannot register invalid monitored sampling parameters",
            )
        })?;
        let queue = AdmittedRing::new(
            &DecodeScope::new(&request.budget),
            request.queue_size,
            request.max_queue_size,
        )?;
        let mut item = Self {
            id: request.id,
            item_to_monitor: request.item_to_monitor.clone(),
            monitoring_mode: request.monitoring_mode,
            triggered_items: BTreeMap::new(),
            client_handle: request.client_handle,
            sampling_interval,
            minimum_sampling_interval: request.minimum_sampling_interval,
            filter: request.filter.clone(),
            discard_oldest: request.discard_oldest,
            timestamps_to_return: request.timestamps_to_return,
            last_data_value: None,
            sample_skipped_data_value: None,
            next_sample_at: None,
            queue_size: request.queue_size,
            notification_queue: queue,
            triggered_count: 0,
            eu_range: request.eu_range,
            budget: request.budget.clone(),
            encoding: request.encoding.clone(),
            event_fault_pending: None,
        };
        if !matches!(item.filter, FilterType::EventFilter(_)) {
            let initial = match &request.initial_value {
                Some(value) => value.clone(),
                None => SharedDecoded::build(DecodeScope::new(&request.budget), |_| {
                    Ok(DataValue {
                        status: Some(StatusCode::BadWaitingForInitialData),
                        server_timestamp: Some(DateTime::now()),
                        ..Default::default()
                    })
                })?,
            };
            item.notify_data_value(initial, Instant::now())?;
        }
        Ok(item)
    }

    /// Modifies the existing item with the values of the modify request. On success, the result
    /// holds the filter result.
    pub(super) fn modify(
        &mut self,
        info: &ServerInfo,
        timestamps_to_return: TimestampsToReturn,
        request: &MonitoredItemModifyRequest,
        tree: &dyn TypeTree,
        publishing_interval: Duration,
    ) -> EncodingResult<(Option<Decoded<EventFilterResult>>, StatusCode)> {
        let ParsedMonitoredFilter { report, filter } = FilterType::parse(
            request.requested_parameters.filter.clone(),
            self.eu_range,
            tree,
        )?;
        let filter = match filter {
            Ok(filter) => filter,
            Err(status) => return Ok((report, status)),
        };
        let requested = resolve_sampling_interval(
            info,
            request.requested_parameters.sampling_interval,
            publishing_interval,
        );
        let interval = if requested.is_finite() && requested >= 0.0 {
            requested.max(self.minimum_sampling_interval)
        } else {
            requested
        };
        let parsed_interval = SamplingInterval::try_from(interval)?;
        let queue_size =
            sanitize_queue_size(info, request.requested_parameters.queue_size as usize);
        let discarded = self
            .notification_queue
            .resize(queue_size, request.requested_parameters.discard_oldest)?;
        self.triggered_count = if request.requested_parameters.discard_oldest {
            self.triggered_count.saturating_sub(discarded)
        } else {
            self.triggered_count.min(self.notification_queue.len())
        };
        self.filter = filter;
        self.sampling_interval = parsed_interval;
        self.timestamps_to_return = timestamps_to_return;
        self.queue_size = queue_size;
        self.client_handle = request.requested_parameters.client_handle;
        self.discard_oldest = request.requested_parameters.discard_oldest;
        if discarded > 0 && queue_size > 1 {
            let edge = if self.discard_oldest {
                self.notification_queue.front_mut()
            } else {
                self.notification_queue.back_mut()
            };
            if let Some(Notification::MonitoredItemNotification(snapshot)) = edge {
                snapshot.overflow = true;
            }
        }
        Ok((report, StatusCode::Good))
    }

    /// Sample an already-selected value only when its original monotonic interval is due.
    pub(super) fn sample_pending(&mut self, now: Instant) -> EncodingResult<bool> {
        let Some(pending) = self.sample_skipped_data_value.as_ref() else {
            return Ok(false);
        };
        if !self.is_sampling() || pending.eligible_at.is_some_and(|eligible| eligible > now) {
            return Ok(false);
        }
        let value = pending.value.clone();
        let result = self.accept_selected(value, now)?;
        self.sample_skipped_data_value = None;
        Ok(result)
    }

    pub(super) fn notify_data_value(
        &mut self,
        source: SharedDecoded<DataValue>,
        now: Instant,
    ) -> EncodingResult<bool> {
        if self.monitoring_mode == MonitoringMode::Disabled {
            return Ok(false);
        }
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            source.allocation_budget(),
            &self.budget,
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Monitored source sample belongs to another byte domain",
            ));
        }
        let selected = if self.item_to_monitor.index_range.is_none() {
            source
        } else {
            let value = match source.as_ref().select(
                &self.item_to_monitor.index_range,
                TimestampsToReturn::Both,
                &self.budget,
            ) {
                Ok(value) => value,
                Err(
                    status @ (StatusCode::BadIndexRangeNoData
                    | StatusCode::BadIndexRangeInvalid
                    | StatusCode::BadIndexRangeDataMismatch),
                ) => DecodeScope::new(&self.budget).finish(DataValue {
                    status: Some(status),
                    server_timestamp: Some(DateTime::now()),
                    ..Default::default()
                }),
                Err(status) => {
                    return Err(Error::new(
                        status,
                        "Cannot select the monitored source range",
                    ))
                }
            };
            SharedDecoded::from(value)
        };
        let deferred = self.last_data_value.is_some()
            && match self.sampling_interval {
                SamplingInterval::NonZero(_) => {
                    self.next_sample_at.is_some_and(|eligible| eligible > now)
                }
                SamplingInterval::Zero => false,
            };
        if deferred {
            self.sample_skipped_data_value = Some(PendingSample {
                value: selected,
                eligible_at: self.next_sample_at,
            });
            return Ok(true);
        }
        let result = self.accept_selected(selected, now)?;
        self.sample_skipped_data_value = None;
        Ok(result)
    }

    fn accept_selected(
        &mut self,
        value: SharedDecoded<DataValue>,
        now: Instant,
    ) -> EncodingResult<bool> {
        let changed = match (&self.last_data_value, &self.filter) {
            (Some(last), FilterType::DataChangeFilter(filter)) => filter.is_changed(&value, last),
            (Some(last), FilterType::None) => {
                value.status() != last.status() || value.value != last.value
            }
            (None, FilterType::None | FilterType::DataChangeFilter(_)) => true,
            _ => false,
        };
        let next_sample_at = match self.sampling_interval {
            SamplingInterval::NonZero(period) => {
                Some(now.checked_add(period).ok_or_else(|| {
                    Error::new(StatusCode::BadOutOfRange, "Next sampling deadline overflow")
                })?)
            }
            _ => None,
        };
        if !changed {
            self.next_sample_at = next_sample_at;
            return Ok(false);
        }
        self.enqueue_notification(Notification::MonitoredItemNotification(DataSnapshot {
            value: value.clone(),
            client_handle: self.client_handle,
            timestamps: self.timestamps_to_return,
            overflow: false,
        }))?;
        self.last_data_value = Some(value);
        self.next_sample_at = next_sample_at;
        Ok(true)
    }

    pub(super) fn notify_event(
        &mut self,
        event: &dyn Event,
        tree: &dyn TypeTree,
    ) -> EncodingResult<bool> {
        if self.monitoring_mode == MonitoringMode::Disabled {
            return Ok(false);
        }
        let FilterType::EventFilter(filter) = &self.filter else {
            return Ok(false);
        };
        let evaluated = filter.evaluate(event, self.client_handle, tree, &self.encoding.context());
        let notification = match evaluated {
            Ok(Some(value)) => value,
            Ok(None) => return Ok(false),
            Err(error) => {
                self.event_fault_pending.get_or_insert_with(DateTime::now);
                return Err(error);
            }
        };
        self.enqueue_notification(Notification::Event(notification))?;
        Ok(true)
    }

    fn enqueue_notification(&mut self, mut notification: Notification) -> EncodingResult<()> {
        let overflow = self.notification_queue.len() == self.queue_size;
        if overflow {
            if self.discard_oldest {
                self.notification_queue.pop_front();
                self.triggered_count = self.triggered_count.saturating_sub(1);
            } else {
                if self.triggered_count == self.notification_queue.len() {
                    self.triggered_count = self.triggered_count.saturating_sub(1);
                }
                self.notification_queue.pop_back();
            }
            if self.queue_size > 1 {
                if self.discard_oldest {
                    if let Some(Notification::MonitoredItemNotification(next)) =
                        self.notification_queue.front_mut()
                    {
                        next.overflow = true;
                    }
                } else if let Notification::MonitoredItemNotification(next) = &mut notification {
                    next.overflow = true;
                }
            }
        }
        self.notification_queue
            .push_back(notification)
            .map_err(|_| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "Monitored notification queue has no admitted slot",
                )
            })?;
        for pending in self.triggered_items.values_mut() {
            *pending = true;
        }
        Ok(())
    }

    /// A deferred sample or a retained event failure keeps this item eligible for future work.
    pub(super) fn has_pending_work(&self) -> bool {
        self.sample_skipped_data_value.is_some() || self.event_fault_pending.is_some()
    }

    /// Return `true` if this item has a stored last value.
    pub fn has_last_value(&self) -> bool {
        self.last_data_value.is_some()
    }

    /// Only a released prefix of a sampling-only queue can be reported without a new trigger.
    pub(super) fn reportable_count(&self) -> usize {
        match self.monitoring_mode {
            MonitoringMode::Reporting => self.notification_queue.len(),
            MonitoringMode::Sampling => self.triggered_count.min(self.notification_queue.len()),
            MonitoringMode::Disabled => 0,
        }
    }

    pub(super) fn notification_count(&self) -> usize {
        self.notification_queue.len()
    }

    pub(super) fn prepare_notification(&self, index: usize) -> EncodingResult<Notification> {
        self.notification_queue
            .get(index)
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadInternalError,
                    "Prepared monitored queue position is unavailable",
                )
            })?
            .prepare()
    }

    pub(super) fn prepare_current_value(&self) -> Option<Notification> {
        let value = self.last_data_value.as_ref()?;
        if let Some(Notification::MonitoredItemNotification(last)) = self.notification_queue.back()
        {
            if SharedDecoded::ptr_eq(&last.value, value) {
                return None;
            }
        }
        Some(Notification::MonitoredItemNotification(DataSnapshot {
            value: value.clone(),
            client_handle: self.client_handle,
            timestamps: self.timestamps_to_return,
            overflow: false,
        }))
    }

    /// Retire prepared entries and retain an undrained triggered prefix after truncation.
    pub(super) fn commit_publication(&mut self, count: usize, released: Option<usize>) {
        if let Some(released) = released {
            self.triggered_count = self
                .triggered_count
                .max(released.min(self.notification_queue.len()));
        }
        for _ in 0..count {
            self.notification_queue.pop_front();
        }
        self.triggered_count = self.triggered_count.saturating_sub(count);
    }

    /// Consume trigger observations only after their target cohort has been prepared.
    pub(super) fn commit_triggers(&mut self) {
        for pending in self.triggered_items.values_mut() {
            *pending = false;
        }
    }

    /// Adds or removes other monitored items which will be triggered when this monitored item changes
    pub(super) fn set_triggering(&mut self, items_to_add: &[u32], items_to_remove: &[u32]) {
        // Spec says to process remove items before adding new ones.
        items_to_remove.iter().for_each(|i| {
            self.triggered_items.remove(i);
        });
        items_to_add.iter().for_each(|i| {
            self.triggered_items.entry(*i).or_insert(false);
        });
    }

    /// Whether this monitored item is currently reporting new values.
    pub fn is_reporting(&self) -> bool {
        matches!(self.monitoring_mode, MonitoringMode::Reporting)
    }

    /// Whether this monitored item is currently storing new values.
    pub fn is_sampling(&self) -> bool {
        matches!(
            self.monitoring_mode,
            MonitoringMode::Reporting | MonitoringMode::Sampling
        )
    }

    /// Links with a notification queued after the link was created or last consumed.
    pub(super) fn pending_trigger_targets(&self) -> impl Iterator<Item = u32> + '_ {
        self.triggered_items
            .iter()
            .filter_map(|(id, pending)| pending.then_some(*id))
    }

    /// Whether this monitored item has enqueued notifications.
    pub fn has_notifications(&self) -> bool {
        !self.notification_queue.is_empty()
    }

    /// Monitored item ID.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Actual representable sampling interval in milliseconds.
    pub fn sampling_interval(&self) -> f64 {
        f64::from(self.sampling_interval)
    }

    /// Actual stored monotonic cadence for source scheduler updates.
    pub(super) fn sampling_period(&self) -> Duration {
        Duration::from(self.sampling_interval)
    }

    /// Current maximum queue size.
    pub fn queue_size(&self) -> usize {
        self.queue_size
    }

    /// Item being monitored.
    pub fn item_to_monitor(&self) -> &ParsedReadValueId {
        &self.item_to_monitor
    }

    pub(super) fn set_monitoring_mode(&mut self, monitoring_mode: MonitoringMode) {
        self.monitoring_mode = monitoring_mode;
        if monitoring_mode == MonitoringMode::Disabled {
            while self.notification_queue.pop_front().is_some() {}
            self.sample_skipped_data_value = None;
            self.last_data_value = None;
            self.next_sample_at = None;
            self.triggered_count = 0;
            self.event_fault_pending = None;
            self.commit_triggers();
        }
    }

    /// Current monitoring mode.
    pub fn monitoring_mode(&self) -> MonitoringMode {
        self.monitoring_mode
    }

    /// Whether oldest or newest values are discarded when the queue
    /// overflows.
    pub fn discard_oldest(&self) -> bool {
        self.discard_oldest
    }

    /// Get the client defined handle for this monitored item.
    pub fn client_handle(&self) -> u32 {
        self.client_handle
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::{
        collections::BTreeMap,
        time::{Duration, Instant},
    };

    use super::{FilterType, MonitoredItem, Notification, SamplingInterval};
    use crate::node_manager::ParsedReadValueId;
    use ng_gateway_runtime::admission::ByteBudget;
    use opcua_types::{
        admission::{buffer::AdmittedRing, shared::SharedDecoded, DecodeScope, Decoded},
        namespaces::NamespaceMap,
        AttributeId, ContextOwned, DataChangeFilter, DataChangeTrigger, DataValue, DateTime,
        Deadband, DeadbandType, EncodingResult, Error, MonitoringMode, NodeId,
        ParsedDataChangeFilter, ReadValueId, StatusCode, TimestampsToReturn, Variant,
    };

    /// Fixtures use the same aggregate domain as their subscription and samples.
    pub(crate) struct MonitoredItemFixture {
        pub(crate) id: u32,
        pub(crate) item_to_monitor: ReadValueId,
        pub(crate) monitoring_mode: MonitoringMode,
        pub(crate) filter: FilterType,
        pub(crate) sampling_interval: SamplingInterval,
        pub(crate) discard_oldest: bool,
        pub(crate) initial_value: Option<DataValue>,
    }

    impl MonitoredItemFixture {
        pub(crate) fn build(
            self,
            budget: &ByteBudget,
            now: Instant,
        ) -> EncodingResult<MonitoredItem> {
            let scope = DecodeScope::new(budget);
            let parsed =
                ParsedReadValueId::parse(&self.item_to_monitor, &scope).map_err(|status| {
                    Error::new(status, "Invalid monitored-item fixture parameters")
                })?;
            let encoding =
                ContextOwned::new_default(NamespaceMap::new(budget.clone()), Default::default())
                    .snapshot()?;
            let mut item = MonitoredItem {
                id: self.id,
                item_to_monitor: SharedDecoded::from(scope.finish(parsed)),
                monitoring_mode: self.monitoring_mode,
                triggered_items: BTreeMap::new(),
                client_handle: 0,
                sampling_interval: self.sampling_interval,
                minimum_sampling_interval: 0.0,
                filter: self.filter,
                discard_oldest: self.discard_oldest,
                queue_size: 10,
                notification_queue: AdmittedRing::new(&DecodeScope::new(budget), 10, 10)?,
                timestamps_to_return: TimestampsToReturn::Both,
                last_data_value: None,
                sample_skipped_data_value: None,
                next_sample_at: None,
                budget: budget.clone(),
                encoding,
                event_fault_pending: None,
                triggered_count: 0,
                eu_range: None,
            };
            let value = self.initial_value.unwrap_or(DataValue {
                status: Some(StatusCode::BadWaitingForInitialData),
                server_timestamp: Some(DateTime::now()),
                ..Default::default()
            });
            item.notify_data_value(
                SharedDecoded::from(Decoded::cloned(&value, DecodeScope::new(budget))?),
                now,
            )?;
            Ok(item)
        }
    }

    #[test]
    fn data_change_filter() {
        let filter = DataChangeFilter {
            trigger: DataChangeTrigger::Status,
            deadband_type: DeadbandType::None as u32,
            deadband_value: 0f64,
        };
        let mut filter =
            ParsedDataChangeFilter::parse(filter, None).expect("valid data-change filter fixture");

        let mut v1 = DataValue {
            value: None,
            status: None,
            source_timestamp: None,
            source_picoseconds: None,
            server_timestamp: None,
            server_picoseconds: None,
        };

        let mut v2 = DataValue {
            value: None,
            status: None,
            source_timestamp: None,
            source_picoseconds: None,
            server_timestamp: None,
            server_picoseconds: None,
        };

        assert!(!filter.is_changed(&v1, &v2));

        // Change v1 status
        v1.status = Some(StatusCode::Good);
        assert!(filter.is_changed(&v1, &v2));

        // Change v2 status
        v2.status = Some(StatusCode::Good);
        assert!(!filter.is_changed(&v1, &v2));

        // Change value - but since trigger is status, this should not matter
        v1.value = Some(Variant::Boolean(true));
        assert!(!filter.is_changed(&v1, &v2));

        // Change trigger to status-value and change should matter
        filter.trigger = DataChangeTrigger::StatusValue;
        assert!(filter.is_changed(&v1, &v2));

        // Now values are the same
        v2.value = Some(Variant::Boolean(true));
        assert!(!filter.is_changed(&v1, &v2));

        // And for status-value-timestamp
        filter.trigger = DataChangeTrigger::StatusValueTimestamp;
        assert!(!filter.is_changed(&v1, &v2));

        // Change timestamps to differ
        let now = DateTime::now();
        v1.source_timestamp = Some(now);
        assert!(filter.is_changed(&v1, &v2));
    }

    #[test]
    fn data_change_deadband_abs() {
        let filter = DataChangeFilter {
            trigger: DataChangeTrigger::StatusValue,
            // Abs compare
            deadband_type: DeadbandType::Absolute as u32,
            deadband_value: 1f64,
        };
        let filter =
            ParsedDataChangeFilter::parse(filter, None).expect("valid data-change filter fixture");

        let v1 = DataValue {
            value: Some(Variant::Double(10f64)),
            status: None,
            source_timestamp: None,
            source_picoseconds: None,
            server_timestamp: None,
            server_picoseconds: None,
        };

        let mut v2 = DataValue {
            value: Some(Variant::Double(10f64)),
            status: None,
            source_timestamp: None,
            source_picoseconds: None,
            server_timestamp: None,
            server_picoseconds: None,
        };

        // Values are the same so deadband should not matter
        assert!(!filter.is_changed(&v1, &v2));

        // Adjust by less than deadband
        v2.value = Some(Variant::Double(10.9f64));
        assert!(!filter.is_changed(&v1, &v2));

        // Adjust by equal deadband
        v2.value = Some(Variant::Double(11f64));
        assert!(!filter.is_changed(&v1, &v2));

        // Adjust by equal deadband plus a little bit
        v2.value = Some(Variant::Double(11.00001f64));
        assert!(filter.is_changed(&v1, &v2));
    }

    #[test]
    fn monitored_item_filter() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1 << 20).expect("test quota total"))
                .expect("test budget admission")
        };
        let start = Instant::now();
        let source = DateTime::now();
        let mut item = MonitoredItemFixture {
            id: 1,
            item_to_monitor: ReadValueId {
                node_id: NodeId::null(),
                attribute_id: AttributeId::Value as u32,
                ..Default::default()
            },
            monitoring_mode: MonitoringMode::Reporting,
            filter: FilterType::DataChangeFilter(ParsedDataChangeFilter {
                trigger: DataChangeTrigger::StatusValue,
                deadband: Deadband::Absolute(0.9),
            }),
            sampling_interval: SamplingInterval::NonZero(Duration::from_millis(100)),
            discard_oldest: true,
            initial_value: Some(DataValue::new_at(1.0, source)),
        }
        .build(&budget, start)?;
        let sample = |value: f64| {
            SharedDecoded::build(DecodeScope::new(&budget), |_| {
                Ok(DataValue::new_at(value, source))
            })
        };
        assert!(item.notify_data_value(sample(2.0)?, start + Duration::from_millis(50))?);
        assert_eq!(item.notification_count(), 1);
        assert!(item.sample_skipped_data_value.is_some());
        assert!(!item.notify_data_value(sample(1.5)?, start + Duration::from_millis(100))?);
        item.set_monitoring_mode(MonitoringMode::Disabled);
        assert!(!item.notify_data_value(sample(3.0)?, start + Duration::from_millis(250))?);
        item.set_monitoring_mode(MonitoringMode::Reporting);
        assert!(item.notify_data_value(sample(2.0)?, start + Duration::from_millis(250))?);
        assert!(!item.notify_data_value(sample(2.5)?, start + Duration::from_millis(350))?);
        assert!(item.notify_data_value(sample(3.0)?, start + Duration::from_millis(450))?);
        assert_eq!(item.notification_count(), 2);
        for index in 0..2 {
            let Notification::MonitoredItemNotification(snapshot) =
                item.prepare_notification(index)?
            else {
                panic!("Expected a data-change snapshot");
            };
            assert_eq!(snapshot.value.source_timestamp, Some(source));
        }
        Ok(())
    }

    #[test]
    fn monitored_item_overflow() -> EncodingResult<()> {
        for (capacity, discard_oldest, expected, overflow_at) in [
            (5, true, vec![1, 2, 3, 4, 5], Some(0)),
            (5, false, vec![0, 1, 2, 3, 5], Some(4)),
            (1, true, vec![5], None),
            (1, false, vec![5], None),
        ] {
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(1 << 20).expect("test quota total"))
                    .expect("test budget admission")
            };
            let start = Instant::now();
            let source = DateTime::now();
            let mut item = MonitoredItemFixture {
                id: 1,
                item_to_monitor: ReadValueId {
                    attribute_id: AttributeId::Value as u32,
                    ..Default::default()
                },
                monitoring_mode: MonitoringMode::Reporting,
                filter: FilterType::None,
                sampling_interval: SamplingInterval::Zero,
                discard_oldest,
                initial_value: Some(DataValue::new_at(0, source)),
            }
            .build(&budget, start)?;
            item.notification_queue.resize(capacity, discard_oldest)?;
            item.queue_size = capacity;
            for value in 1..=5 {
                let sample = SharedDecoded::build(DecodeScope::new(&budget), |_| {
                    Ok(DataValue::new_at(value, source))
                })?;
                assert!(item.notify_data_value(sample, start)?);
            }
            assert_eq!(item.notification_count(), expected.len());
            for (index, expected) in expected.iter().enumerate() {
                let Notification::MonitoredItemNotification(snapshot) =
                    item.prepare_notification(index)?
                else {
                    panic!("Expected a data-change snapshot");
                };
                let result = snapshot.materialize()?;
                assert_eq!(result.value.value, Some(Variant::Int32(*expected)));
                assert_eq!(
                    result.value.status(),
                    StatusCode::Good.set_overflow(overflow_at == Some(index))
                );
                assert_eq!(result.value.source_timestamp, Some(source));
            }
            item.commit_publication(expected.len(), None);
            assert_eq!(item.notification_count(), 0);
            drop(item);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
        Ok(())
    }

    #[test]
    fn monitored_item_delayed_sample() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1 << 20).expect("test quota total"))
                .expect("test budget admission")
        };
        let start = Instant::now();
        let source = DateTime::now();
        let mut item = MonitoredItemFixture {
            id: 1,
            item_to_monitor: ReadValueId {
                attribute_id: AttributeId::Value as u32,
                ..Default::default()
            },
            monitoring_mode: MonitoringMode::Reporting,
            filter: FilterType::None,
            sampling_interval: SamplingInterval::NonZero(Duration::from_millis(100)),
            discard_oldest: true,
            initial_value: Some(DataValue::new_at(0, source)),
        }
        .build(&budget, start)?;
        let sample = |value| {
            SharedDecoded::build(DecodeScope::new(&budget), |_| {
                Ok(DataValue::new_at(value, source))
            })
        };
        assert!(item.notify_data_value(sample(1)?, start + Duration::from_millis(50))?);
        assert!(item.sample_skipped_data_value.is_some());
        item.sample_pending(start + Duration::from_millis(99))?;
        assert_eq!(item.notification_count(), 1);
        assert!(item.sample_skipped_data_value.is_some());
        assert!(item.notify_data_value(sample(2)?, start + Duration::from_millis(100))?);
        assert!(item.sample_skipped_data_value.is_none());
        assert_eq!(item.notification_count(), 2);
        item.commit_publication(2, None);
        assert!(item.notify_data_value(sample(3)?, start + Duration::from_millis(150))?);
        assert!(item.notify_data_value(sample(4)?, start + Duration::from_millis(300))?);
        // The most recent sample replaces a deferred sample; source time never drives scheduling.
        assert!(item.sample_skipped_data_value.is_none());
        assert_eq!(item.notification_count(), 1);
        item.commit_publication(1, None);
        assert!(item.notify_data_value(sample(5)?, start + Duration::from_millis(350))?);
        assert_eq!(item.notification_count(), 0);
        assert!(item.sample_pending(start + Duration::from_millis(400))?);
        assert!(item.sample_skipped_data_value.is_none());
        let Notification::MonitoredItemNotification(snapshot) = item.prepare_notification(0)?
        else {
            panic!("Expected a data-change snapshot");
        };
        assert_eq!(snapshot.value.value, Some(Variant::Int32(5)));
        assert_eq!(snapshot.value.source_timestamp, Some(source));
        Ok(())
    }
}
