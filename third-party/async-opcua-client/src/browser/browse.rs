//! Session-bound browse work retains original byte owners through pending, followup and cleanup.

use super::{
    continuation::Continuation,
    result::BrowserResult,
    storage::{self, Storage},
    BrowseResultItem, Browser, BrowserPolicy, RequestWithRetries,
};
use crate::{
    session::{process_service_result, process_unexpected_response},
    session_identity::SessionIdentity,
    RequestRetryPolicy, Session,
};
use futures::{Stream, StreamExt};
use hashbrown::{Equivalent, HashSet};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::admitted_requests::AdmittedRequests;
use opcua_core::ResponseMessage;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    BrowseDescription, BrowseDirection, BrowseNextResponse, BrowseRequest, BrowseResult,
    ByteString, Error, NodeId, StatusCode, ViewDescription,
};
use std::{
    collections::VecDeque,
    future::Future,
    hash::{Hash, Hasher},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

impl<'a, T: BrowserPolicy + 'a, R: RequestRetryPolicy + Clone + 'a> Browser<'a, T, R> {
    /// Run one browse operation under an absolute deadline and its original server identity.
    pub fn run(
        self,
        initial: Vec<BrowseDescription>,
        deadline: Instant,
    ) -> impl Stream<Item = Result<Decoded<Vec<BrowseResultItem>>, Error>> + 'a {
        let initial = BrowserExecution::new(self, initial, deadline);
        futures::stream::try_unfold(initial, |state| async move {
            let mut state = state?;
            match state.advance(run_browse).await {
                Ok(Some(output)) => Ok(Some((output, Ok(state)))),
                Ok(None) => {
                    state.cleanup().await;
                    Ok(None)
                }
                Err(error) => {
                    state.cleanup().await;
                    Err(error)
                }
            }
        })
    }

    /// Collect under the original scope and finish native cleanup before returning failure.
    /// Admission is synchronous, so input ownership transfers before the returned future is polled.
    pub fn run_into_result(
        self,
        initial: Vec<BrowseDescription>,
        deadline: Instant,
    ) -> impl Future<Output = Result<BrowserResult, Error>> + 'a {
        let initial = BrowserExecution::new(self, initial, deadline);
        async move {
            let mut state = initial?;
            let mut graph = BrowserResult::new(&state.budget);
            loop {
                match state.advance(run_browse).await {
                    Ok(Some(batch)) => {
                        if let Err(status) = graph.append_batch(batch) {
                            // Reclaim graph staging before original continuation cleanup needs admission.
                            drop(graph);
                            state.cleanup().await;
                            return Err(Error::new(status, "collected Browse graph was rejected"));
                        }
                    }
                    Err(error) => {
                        drop(graph);
                        state.cleanup().await;
                        return Err(error);
                    }
                    Ok(None) => {
                        // A cancelled/expired graph cannot be published or occupy cleanup headroom.
                        if state.browser.token.is_cancelled() {
                            drop(graph);
                            state.cleanup().await;
                            return Err(Error::new(
                                StatusCode::BadRequestCancelledByClient,
                                "collected Browse was cancelled",
                            ));
                        }
                        if Instant::now() >= state.deadline {
                            drop(graph);
                            state.cleanup().await;
                            return Err(Error::new(
                                StatusCode::BadTimeout,
                                "collected Browse deadline elapsed",
                            ));
                        }
                        state.cleanup().await;
                        if state.browser.token.is_cancelled() {
                            return Err(Error::new(
                                StatusCode::BadRequestCancelledByClient,
                                "collected Browse was cancelled",
                            ));
                        }
                        if Instant::now() >= state.deadline {
                            return Err(Error::new(
                                StatusCode::BadTimeout,
                                "collected Browse deadline elapsed",
                            ));
                        }
                        return Ok(graph);
                    }
                }
            }
        }
    }
}

/// Actual owned engine state; all container leases retire after their corresponding stores.
struct BrowserExecution<
    'a,
    T,
    R,
    TFut: Future<Output = Result<Decoded<Vec<InnerResultItem>>, Error>>,
> {
    /// User policy and actual native session.
    browser: Browser<'a, T, R>,
    /// Independent native request futures, driven by this stream only.
    running_browses: AdmittedRequests<TFut>,
    /// Every pending descriptor retains its original field admission.
    pending: VecDeque<Decoded<RequestWithRetries>>,
    /// Returned batches carry their own decoded allocations.
    pending_out: VecDeque<Decoded<Vec<BrowseResultItem>>>,
    /// Visited identity backing and its node fields remain admitted.
    browsed_nodes: HashSet<BrowsedNode>,
    /// Latest opaque tokens share original backing with followup requests.
    pending_continuation_points: HashSet<Continuation>,
    /// Captured server identity; never substitute a replacement session.
    identity: SessionIdentity,
    /// One absolute deadline bounds all requests and retries.
    deadline: Instant,
    /// Closing the execution stops fresh native work while sent requests are drained.
    stop: CancellationToken,
    /// Original aggregate domain, not a private browser pool.
    budget: ByteBudget,
    /// Last field destroys container backing before returning its credit.
    storage: Storage,
}

#[derive(PartialEq, Eq, Hash)]
enum Direction {
    Forward,
    Inverse,
    Both,
}

/// A visited identity owns its copied variable NodeId fields independently of outputs.
struct BrowsedNode {
    id: Decoded<NodeId>,
    direction: Direction,
}
impl BrowsedNode {
    /// Admit the actual key backing before retaining it in the visited index.
    fn new(value: &BrowseDescription, budget: &ByteBudget) -> Result<Self, Error> {
        let direction = match value.browse_direction {
            BrowseDirection::Forward => Direction::Forward,
            BrowseDirection::Inverse => Direction::Inverse,
            BrowseDirection::Both => Direction::Both,
            BrowseDirection::Invalid => {
                return Err(Error::new(
                    StatusCode::BadBrowseDirectionInvalid,
                    "invalid browser direction",
                ))
            }
        };
        let scope = DecodeScope::new(budget);
        let id = value.node_id.try_clone(&scope)?;
        Ok(Self {
            id: scope.finish(id),
            direction,
        })
    }
}
impl PartialEq for BrowsedNode {
    fn eq(&self, other: &Self) -> bool {
        self.id.as_ref() == other.id.as_ref() && self.direction == other.direction
    }
}
impl Eq for BrowsedNode {}
impl Hash for BrowsedNode {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.as_ref().hash(state);
        self.direction.hash(state);
    }
}
#[derive(PartialEq, Eq, Hash)]
struct BrowsedNodeRef<'a> {
    id: &'a NodeId,
    direction: Direction,
}
impl Equivalent<BrowsedNode> for BrowsedNodeRef<'_> {
    fn equivalent(&self, key: &BrowsedNode) -> bool {
        self.id == key.id.as_ref() && self.direction == key.direction
    }
}

/// Wire-decoded response fields retain their aggregate guard until each handoff.
pub(super) struct InnerResultItem {
    /// Visible result, without retaining an obsolete continuation token.
    pub(super) it: BrowseResultItem,
    /// Latest returned wire token, transferred before its enclosing response retires.
    pub(super) cp: Option<ByteString>,
    /// The request cursor on arrival and the retained response cursor after registration.
    pub(super) continuation: Option<Continuation>,
}
/// Next-request work keeps both descriptor copies and the opaque token owner.
struct BrowseNextItem {
    original: RequestWithRetries,
    cp: Continuation,
}
/// Every actual request batch retains its slot and variable-field admission.
enum BrowseBatch {
    Browse(Decoded<Vec<RequestWithRetries>>),
    Next(Decoded<Vec<BrowseNextItem>>),
}

/// Clone the exact request DTO while its temporary fields remain scoped through native preparation.
fn clone_description(
    value: &BrowseDescription,
    scope: &DecodeScope,
) -> Result<BrowseDescription, Error> {
    Ok(BrowseDescription {
        node_id: value.node_id.try_clone(scope)?,
        reference_type_id: value.reference_type_id.try_clone(scope)?,
        browse_direction: value.browse_direction,
        include_subtypes: value.include_subtypes,
        node_class_mask: value.node_class_mask,
        result_mask: value.result_mask,
    })
}

/// A retry remains within the same absolute deadline and never changes the captured identity.
async fn retry_delay<R: RequestRetryPolicy>(
    policy: &mut R,
    status: StatusCode,
    deadline: Instant,
    stop: &CancellationToken,
) -> Result<(), Error> {
    if stop.is_cancelled() {
        return Err(cancelled_browse());
    }
    let delay = policy
        .get_next_delay(status)
        .ok_or_else(|| Error::new(status, "browser request failed without another retry"))?;
    let until = Instant::now()
        .checked_add(delay)
        .filter(|until| *until < deadline)
        .ok_or_else(|| {
            Error::new(
                StatusCode::BadTimeout,
                "browser retry exceeds operation deadline",
            )
        })?;
    tokio::select! {
        biased;
        _ = stop.cancelled() => Err(cancelled_browse()),
        _ = tokio::time::sleep_until(until.into()) => Ok(()),
    }
}

fn cancelled_browse() -> Error {
    Error::new(
        StatusCode::BadRequestCancelledByClient,
        "Browse was cancelled",
    )
}

/// Reserve the normal response projection before the request can create remote cursors.
fn reply_projection(
    budget: &ByteBudget,
    count: usize,
) -> Result<Decoded<Vec<InnerResultItem>>, Error> {
    let scope = DecodeScope::new(budget);
    scope.reserve_array::<InnerResultItem>(count)?;
    let mut values = Vec::new();
    values.try_reserve_exact(count).map_err(|_| {
        Error::new(
            StatusCode::BadOutOfMemory,
            "Browse reply projection allocation failed",
        )
    })?;
    if values.capacity() != count {
        return Err(StatusCode::BadInternalError.into());
    }
    Ok(scope.finish(values))
}

fn project_reply<T>(
    response: Decoded<Vec<BrowseResult>>,
    items: Decoded<Vec<T>>,
    projection: Decoded<Vec<InnerResultItem>>,
    project: impl FnMut((BrowseResult, T)) -> InnerResultItem,
) -> Result<Decoded<Vec<InnerResultItem>>, Error> {
    let work = projection.merge(items, |output, items| (output, items))?;
    response
        .merge(work, |results, (mut output, items)| {
            output.extend(results.into_iter().zip(items).map(project));
            output
        })
        .map_err(Error::from)
}

/// A result that cannot be matched still carries server-assigned cursors that can be released.
async fn release_unmatched_reply(
    session: &Session,
    identity: &SessionIdentity,
    results: &[BrowseResult],
    deadline: Instant,
) {
    for result in results
        .iter()
        .filter(|result| !result.continuation_point.is_null_or_empty())
    {
        if Instant::now() >= deadline {
            break;
        }
        if let Err(error) = session
            .send_browse_next(
                identity,
                std::iter::once(&result.continuation_point),
                true,
                deadline,
            )
            .await
        {
            tracing::warn!(status = ?error.status(), "release for unmatched Browse reply was not confirmed");
        }
    }
}

/// Send request copies under explicit temporary admission; no generic raw DTO clone runs on retry.
async fn run_browse<R: RequestRetryPolicy>(
    session: &Session,
    identity: SessionIdentity,
    batch: BrowseBatch,
    mut policy: R,
    max_references: u32,
    deadline: Instant,
    stop: CancellationToken,
) -> Result<Decoded<Vec<InnerResultItem>>, Error> {
    if stop.is_cancelled() {
        return Err(cancelled_browse());
    }
    let budget = session
        .encoding_context()
        .read()
        .allocation_budget()
        .clone();
    match batch {
        BrowseBatch::Browse(items) => {
            let projection = reply_projection(&budget, items.len())?;
            let response = loop {
                if stop.is_cancelled() {
                    return Err(cancelled_browse());
                }
                let header = session
                    .channel()
                    .make_session_header_until(&identity, deadline)
                    .map_err(|status| Error::new(status, "browser identity/deadline retired"))?;
                let scope = DecodeScope::new(&budget);
                scope.reserve_array::<BrowseDescription>(items.len())?;
                let mut nodes = Vec::new();
                nodes.try_reserve_exact(items.len()).map_err(|_| {
                    Error::new(
                        StatusCode::BadOutOfMemory,
                        "browser temporary request allocation failed",
                    )
                })?;
                if nodes.capacity() != items.len() {
                    return Err(Error::new(
                        StatusCode::BadInternalError,
                        "browser request slots differ from admission",
                    ));
                }
                for item in items.iter() {
                    nodes.push(clone_description(&item.request, &scope)?);
                }
                let result = session
                    .channel()
                    .send_until(
                        BrowseRequest {
                            request_header: header,
                            view: ViewDescription::default(),
                            requested_max_references_per_node: max_references,
                            nodes_to_browse: Some(nodes),
                        },
                        deadline,
                    )
                    .await;
                drop(scope);
                let result = result.and_then(|response| {
                    response
                        .try_map(|response| match response {
                            ResponseMessage::Browse(response) => {
                                process_service_result(&response.response_header)?;
                                Ok(*response)
                            }
                            response => Err(process_unexpected_response(&response)),
                        })
                        .map_err(Error::from)
                });
                match result {
                    Ok(response) => break response,
                    Err(error) => retry_delay(&mut policy, error.status(), deadline, &stop).await?,
                }
            }
            .map(|response| response.results.unwrap_or_default());
            if response.len() != items.len() {
                drop(projection);
                drop(items);
                release_unmatched_reply(session, &identity, &response, deadline).await;
                return Err(Error::new(
                    StatusCode::BadUnexpectedError,
                    "incorrect number of Browse results",
                ));
            }
            project_reply(response, items, projection, |(result, request)| {
                InnerResultItem {
                    it: BrowseResultItem {
                        status: result.status_code,
                        request,
                        references: result.references.unwrap_or_default(),
                        from_continuation: false,
                    },
                    cp: if result.continuation_point.is_null_or_empty() {
                        None
                    } else {
                        Some(result.continuation_point)
                    },
                    continuation: None,
                }
            })
        }
        BrowseBatch::Next(items) => {
            let projection = reply_projection(&budget, items.len())?;
            let response = loop {
                if stop.is_cancelled() {
                    return Err(cancelled_browse());
                }
                match send_next(
                    session,
                    &identity,
                    items.iter().map(|item| &item.cp),
                    false,
                    deadline,
                )
                .await
                {
                    Ok(response) => break response,
                    Err(error) => retry_delay(&mut policy, error.status(), deadline, &stop).await?,
                }
            }
            .map(|response| response.results.unwrap_or_default());
            if response.len() != items.len() {
                drop(projection);
                drop(items);
                release_unmatched_reply(session, &identity, &response, deadline).await;
                return Err(Error::new(
                    StatusCode::BadUnexpectedError,
                    "incorrect number of BrowseNext results",
                ));
            }
            project_reply(response, items, projection, |(result, item)| {
                InnerResultItem {
                    it: BrowseResultItem {
                        status: result.status_code,
                        request: item.original,
                        references: result.references.unwrap_or_default(),
                        from_continuation: true,
                    },
                    cp: if result.continuation_point.is_null_or_empty() {
                        None
                    } else {
                        Some(result.continuation_point)
                    },
                    continuation: Some(item.cp),
                }
            })
        }
    }
}

/// Send only under the original identity; temporary token copies cannot escape the awaited request.
async fn send_next<'a>(
    session: &Session,
    identity: &SessionIdentity,
    tokens: impl ExactSizeIterator<Item = &'a Continuation> + Clone,
    release: bool,
    deadline: Instant,
) -> Result<Decoded<BrowseNextResponse>, Error> {
    let budget = session
        .encoding_context()
        .read()
        .allocation_budget()
        .clone();
    // Reject foreign retained owners before making request copies.
    if tokens.clone().any(|token| !token.is_admitted_by(&budget)) {
        return Err(Error::new(
            StatusCode::BadInvalidArgument,
            "foreign continuation domain",
        ));
    }
    session
        .send_browse_next(identity, tokens.map(Continuation::value), release, deadline)
        .await
}

impl<
        'a,
        T: BrowserPolicy,
        R: RequestRetryPolicy + Clone + 'a,
        TFut: Future<Output = Result<Decoded<Vec<InnerResultItem>>, Error>> + 'a,
    > BrowserExecution<'a, T, R, TFut>
{
    /// Advance one original execution; each consumer retains responsibility for terminal cleanup.
    async fn advance<G>(
        &mut self,
        mut dispatch: G,
    ) -> Result<Option<Decoded<Vec<BrowseResultItem>>>, Error>
    where
        G: FnMut(
            &'a Session,
            SessionIdentity,
            BrowseBatch,
            R,
            u32,
            Instant,
            CancellationToken,
        ) -> TFut,
    {
        loop {
            if self.stop.is_cancelled() {
                return Err(cancelled_browse());
            }
            if Instant::now() >= self.deadline {
                return Err(Error::new(
                    StatusCode::BadTimeout,
                    "browser deadline elapsed",
                ));
            }
            if let Some(output) = self.pending_out.pop_front() {
                return Ok(Some(output));
            }
            while self.running_browses.len() < self.browser.config.max_concurrent_requests {
                let count = self
                    .pending
                    .len()
                    .min(self.browser.config.max_nodes_per_request);
                if count == 0 {
                    break;
                }
                let scope = DecodeScope::new(&self.budget);
                scope.reserve_array::<RequestWithRetries>(count)?;
                let mut values = Vec::new();
                values.try_reserve_exact(count).map_err(|_| {
                    Error::new(
                        StatusCode::BadOutOfMemory,
                        "browser request batch allocation failed",
                    )
                })?;
                if values.capacity() != count {
                    return Err(Error::new(
                        StatusCode::BadInternalError,
                        "browser request batch differs from admitted plan",
                    ));
                }
                let mut batch = scope.finish(values);
                for _ in 0..count {
                    let request = self.pending.pop_front().ok_or_else(|| {
                        Error::new(
                            StatusCode::BadInternalError,
                            "browser pending count changed",
                        )
                    })?;
                    batch = batch
                        .merge(request, |mut batch, request| {
                            batch.push(request);
                            batch
                        })
                        .map_err(|status| {
                            Error::new(status, "browser pending request changed domain")
                        })?;
                }
                self.running_browses.try_enqueue(|| {
                    dispatch(
                        self.browser.session,
                        self.identity.clone(),
                        BrowseBatch::Browse(batch),
                        self.browser.retry_policy.clone(),
                        self.browser.config.max_references_per_node,
                        self.deadline,
                        self.stop.clone(),
                    )
                })?;
            }
            let Some(next) = self.next_response().await? else {
                return Ok(None);
            };
            let followup = next.and_then(|batch| self.process_result(batch))?;
            if !followup.is_empty() {
                self.running_browses.try_enqueue(|| {
                    dispatch(
                        self.browser.session,
                        self.identity.clone(),
                        BrowseBatch::Next(followup),
                        self.browser.retry_policy.clone(),
                        self.browser.config.max_references_per_node,
                        self.deadline,
                        self.stop.clone(),
                    )
                })?;
            }
        }
    }

    /// Admit retained initial work before it can enter the browser state or any native queue.
    fn new(
        browser: Browser<'a, T, R>,
        initial: Vec<BrowseDescription>,
        deadline: Instant,
    ) -> Result<Self, Error> {
        if browser.token.is_cancelled() {
            return Err(cancelled_browse());
        }
        if browser.config.max_nodes_per_request == 0 || browser.config.max_concurrent_requests == 0
        {
            return Err(Error::new(
                StatusCode::BadOutOfRange,
                "browser batch and concurrency must be nonzero",
            ));
        }
        if Instant::now() >= deadline {
            return Err(Error::new(
                StatusCode::BadTimeout,
                "browser initialization deadline elapsed",
            ));
        }
        let identity = browser
            .expected_identity
            .clone()
            .or_else(|| browser.session.server_session())
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadSessionIdInvalid,
                    "browser requires a live server session",
                )
            })?;
        browser
            .session
            .channel()
            .ensure_model_until(&identity, None, deadline)
            .map_err(|status| Error::new(status, "Browser model identity retired"))?;
        let budget = browser
            .session
            .encoding_context()
            .read()
            .allocation_budget()
            .clone();
        let initial_scope = DecodeScope::new(&budget);
        initial_scope.reserve_array::<BrowseDescription>(initial.capacity())?;
        for description in &initial {
            let bytes = description
                .node_id
                .heap_bytes()
                .checked_add(description.reference_type_id.heap_bytes())
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "initial browser identifier size overflow",
                    )
                })?;
            initial_scope.reserve_array::<u8>(bytes)?;
        }
        let mut initial = initial_scope.finish(initial).map(|mut values| {
            values.reverse();
            values
        });
        let running_browses =
            AdmittedRequests::new(&budget, browser.config.max_concurrent_requests)?;
        // Each live request can return one cursor per operation. Its cleanup slot
        // must already be available before the server can assign that cursor.
        let continuation_capacity = browser
            .config
            .max_nodes_per_request
            .checked_mul(browser.config.max_concurrent_requests)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let mut continuations = HashSet::new();
        let mut storage = Storage::new(&budget);
        storage::reserve_set(
            &mut continuations,
            &mut storage.continuations,
            continuation_capacity,
        )?;
        let stop = browser.token.child_token();
        let mut state = Self {
            browser,
            running_browses,
            pending: VecDeque::new(),
            pending_out: VecDeque::new(),
            browsed_nodes: HashSet::new(),
            pending_continuation_points: continuations,
            identity,
            deadline,
            stop,
            storage,
            budget,
        };
        while let Some(value) = initial.last() {
            let bytes = value
                .node_id
                .heap_bytes()
                .checked_add(value.reference_type_id.heap_bytes())
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "initial browser identifier size overflow",
                    )
                })?;
            let (value, remaining) = initial
                .partition(bytes, |mut values| {
                    let value = values.pop();
                    (value, values)
                })
                .map_err(|status| {
                    Error::new(status, "initial browser ownership transfer failed")
                })?;
            initial = remaining;
            let description = value
                .try_map(|value| value.ok_or(StatusCode::BadInternalError))
                .map_err(|status| Error::new(status, "initial browser description vanished"))?;
            state
                .enqueue_description(description, None)
                .map_err(|status| Error::new(status, "initial browser work admission failed"))?;
        }
        Ok(state)
    }

    /// Wait for the next native response while retaining the actual in-flight owners.
    async fn next_response(
        &mut self,
    ) -> Result<Option<Result<Decoded<Vec<InnerResultItem>>, Error>>, Error> {
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err(cancelled_browse()),
            next = tokio::time::timeout_at(self.deadline.into(), self.running_browses.next()) => {
                next.map_err(|_| Error::new(StatusCode::BadTimeout, "browser requests exceeded operation deadline"))
            },
        }
    }

    /// Admit and index roots and recursive work using one once-per-direction invariant.
    /// A missing parent depth denotes a root; continuation retries retain their original depth.
    fn enqueue_description(
        &mut self,
        mut description: Decoded<BrowseDescription>,
        parent_depth: Option<usize>,
    ) -> Result<(), StatusCode> {
        let direction = match description.browse_direction {
            BrowseDirection::Forward => {
                if self.visited(Direction::Forward, &description.node_id)
                    || self.visited(Direction::Both, &description.node_id)
                {
                    return Ok(());
                }
                BrowseDirection::Forward
            }
            BrowseDirection::Inverse => {
                if self.visited(Direction::Inverse, &description.node_id)
                    || self.visited(Direction::Both, &description.node_id)
                {
                    return Ok(());
                }
                BrowseDirection::Inverse
            }
            BrowseDirection::Both => {
                if self.visited(Direction::Both, &description.node_id) {
                    return Ok(());
                }
                let forward = self.visited(Direction::Forward, &description.node_id);
                let inverse = self.visited(Direction::Inverse, &description.node_id);
                if forward && inverse {
                    return Ok(());
                }
                if forward {
                    BrowseDirection::Inverse
                } else if inverse {
                    BrowseDirection::Forward
                } else {
                    BrowseDirection::Both
                }
            }
            BrowseDirection::Invalid => return Err(StatusCode::BadBrowseDirectionInvalid),
        };
        description = description.map(|mut description| {
            description.browse_direction = direction;
            description
        });
        let visited =
            BrowsedNode::new(&description, &self.budget).map_err(|error| error.status())?;
        storage::reserve_set(&mut self.browsed_nodes, &mut self.storage.visited, 1)
            .map_err(|error| error.status())?;
        storage::reserve_queue(&mut self.pending, &mut self.storage.pending, 1)
            .map_err(|error| error.status())?;
        self.browsed_nodes.insert(visited);
        let depth = match parent_depth {
            None => 0,
            Some(depth) => depth
                .checked_add(1)
                .ok_or(StatusCode::BadEncodingLimitsExceeded)?,
        };
        self.pending
            .push_back(description.map(|request| RequestWithRetries {
                request,
                depth,
                num_outer_retries: 0,
            }));
        Ok(())
    }

    fn visited(&self, direction: Direction, id: &NodeId) -> bool {
        self.browsed_nodes
            .contains(&BrowsedNodeRef { id, direction })
    }

    /// Register every returned cursor before admitting recursive work or public output.
    fn retain_continuations(
        &mut self,
        mut response: Decoded<Vec<InnerResultItem>>,
    ) -> Result<Decoded<Vec<InnerResultItem>>, Error> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            response.allocation_budget(),
            &self.budget,
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "foreign cleanup response domain",
            ));
        }
        for index in 0..response.len() {
            if let Some(previous) = response[index].continuation.as_ref() {
                self.pending_continuation_points.remove(previous);
            }
            let continuation = if response[index]
                .cp
                .as_ref()
                .is_some_and(|token| !token.is_null_or_empty())
            {
                storage::reserve_set(
                    &mut self.pending_continuation_points,
                    &mut self.storage.continuations,
                    1,
                )?;
                let (token, remaining) = Continuation::take(response, index)?;
                response = remaining;
                self.pending_continuation_points.insert(token.clone());
                Some(token)
            } else {
                None
            };
            response = response.map(|mut items| {
                items[index].continuation = continuation;
                items
            });
        }
        Ok(response)
    }

    /// Bounded cleanup preserves the original identity and never starts unbounded helper tasks.
    async fn cleanup(&mut self) {
        self.stop.cancel();
        // Retire cancelled recursion/output/index backing before attempting token cleanup.
        drop(std::mem::take(&mut self.pending));
        drop(std::mem::take(&mut self.pending_out));
        drop(std::mem::take(&mut self.browsed_nodes));
        let _ = self.storage.pending.shrink_to(0);
        let _ = self.storage.outputs.shrink_to(0);
        let _ = self.storage.visited.shrink_to(0);
        let Some(deadline) = Instant::now().checked_add(self.browser.session.request_timeout)
        else {
            return;
        };
        let drained = tokio::time::timeout_at(deadline.into(), async {
            while let Some(response) = self.running_browses.next().await {
                if let Ok(response) = response {
                    if let Err(error) = self.retain_continuations(response) {
                        tracing::warn!(status = ?error.status(), "browser cleanup could not retain a returned continuation");
                    }
                }
            }
        }).await;
        if drained.is_err() {
            tracing::warn!("browser cleanup deadline elapsed while draining original requests");
            return;
        }
        self.pending.clear();
        self.pending_out.clear();
        while !self.pending_continuation_points.is_empty() {
            let scope = DecodeScope::new(&self.budget);
            let count = self
                .pending_continuation_points
                .len()
                .min(self.browser.config.max_nodes_per_request);
            if let Err(error) = scope.reserve_array::<Continuation>(count) {
                tracing::warn!(status = ?error.status(), "browser cleanup could not admit token batch");
                return;
            }
            let mut tokens = Vec::new();
            if tokens.try_reserve_exact(count).is_err() {
                tracing::warn!("browser cleanup token batch allocation failed");
                return;
            }
            for _ in 0..count {
                let token = self.pending_continuation_points.iter().next().cloned();
                if let Some(token) = token {
                    self.pending_continuation_points.remove(&token);
                    tokens.push(token);
                }
            }
            let result = tokio::time::timeout_at(
                deadline.into(),
                send_next(
                    self.browser.session,
                    &self.identity,
                    tokens.iter(),
                    true,
                    deadline,
                ),
            )
            .await;
            match result {
                Ok(Ok(_)) => (),
                Ok(Err(error)) => {
                    tracing::warn!(status = ?error.status(), "browser continuation release was not confirmed")
                }
                Err(_) => {
                    tracing::warn!("browser continuation release deadline elapsed");
                    return;
                }
            }
            drop(tokens);
            drop(scope);
        }
    }

    /// Transfer every returned token before exposing output or retaining independent followup work.
    pub(crate) fn process_result(
        &mut self,
        next: Decoded<Vec<InnerResultItem>>,
    ) -> Result<Decoded<Vec<BrowseNextItem>>, Error> {
        let mut next = self.retain_continuations(next)?;
        let count = next.len();
        next.reserve_array::<BrowseResultItem>(count)
            .map_err(|status| Error::new(status, "Browse output exceeds byte admission"))?;
        let mut output = Vec::new();
        output.try_reserve_exact(count).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Browse output allocation failed",
            )
        })?;
        if output.capacity() != count {
            return Err(StatusCode::BadInternalError.into());
        }
        let scope = DecodeScope::new(&self.budget);
        let continuation_count = next
            .iter()
            .filter(|item| item.continuation.is_some())
            .count();
        scope.reserve_array::<BrowseNextItem>(continuation_count)?;
        let mut followup = Vec::new();
        followup
            .try_reserve_exact(continuation_count)
            .map_err(|_| {
                Error::new(
                    StatusCode::BadOutOfMemory,
                    "Browse followup slots allocation failed",
                )
            })?;
        if followup.capacity() != continuation_count {
            return Err(StatusCode::BadInternalError.into());
        }
        for item in next.iter() {
            if let Some(token) = item.continuation.as_ref() {
                followup.push(BrowseNextItem {
                    original: item.it.request.try_clone(&scope)?,
                    cp: token.clone(),
                });
            }
        }
        let output = next
            .try_map(|items| {
                for result in items {
                    let mut proposed = self
                        .browser
                        .handler
                        .get_next(&result.it, &self.budget)
                        .map_err(|error| error.status())?
                        .map(|mut values| {
                            values.reverse();
                            values
                        });
                    while let Some(description) = proposed.last() {
                        let bytes = description
                            .node_id
                            .heap_bytes()
                            .checked_add(description.reference_type_id.heap_bytes())
                            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
                        let (description, remaining) =
                            proposed.partition(bytes, |mut values| {
                                let description = values.pop();
                                (description, values)
                            })?;
                        proposed = remaining;
                        let description = description.try_map(|description| {
                            description.ok_or(StatusCode::BadInternalError)
                        })?;
                        self.enqueue_description(description, Some(result.it.request.depth))?;
                    }
                    if result.it.status == StatusCode::BadContinuationPointInvalid
                        && self.browser.config.max_continuation_point_retries
                            > result.it.request.num_outer_retries
                    {
                        let request_scope = DecodeScope::new(&self.budget);
                        let mut request = result
                            .it
                            .request
                            .try_clone(&request_scope)
                            .map_err(|error| error.status())?;
                        request.num_outer_retries += 1;
                        storage::reserve_queue(&mut self.pending, &mut self.storage.pending, 1)
                            .map_err(|error| error.status())?;
                        self.pending.push_back(request_scope.finish(request));
                    }
                    output.push(result.it);
                }
                Ok(output)
            })
            .map_err(|status| Error::new(status, "browser result processing failed"))?;
        storage::reserve_queue(&mut self.pending_out, &mut self.storage.outputs, 1)?;
        self.pending_out.push_back(output);
        Ok(scope.finish(followup))
    }
}

#[cfg(test)]
mod ownership_tests;
