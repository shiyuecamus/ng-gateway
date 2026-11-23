//! Behavioral regressions for actual browser owners, directions and cancellation.

use super::*;
use crate::{browser::NoneBrowserPolicy, ClientBuilder};
use futures::FutureExt;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::admission::shared::SharedDecoded;
use opcua_types::{admission::DecodeScope, EndpointDescription};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// Native batch completion used by the ready and pending ownership fixtures.
type TestResponse = Result<Decoded<Vec<InnerResultItem>>, Error>;

/// No retry is needed when testing the actual synchronous browser transfer boundary.
#[derive(Clone)]
struct NoRetry;
impl RequestRetryPolicy for NoRetry {
    fn get_next_delay(&mut self, _status: StatusCode) -> Option<Duration> {
        None
    }
}

/// Build a real native session/context without polling its network event loop.
fn session(budget: &ByteBudget, path: &std::path::Path) -> anyhow::Result<SharedDecoded<Session>> {
    let client = ClientBuilder::new(path, budget.clone())
        .application_name("browser ownership fixture")
        .application_uri("urn:ng:browse-owner")
        .product_uri("urn:ng:browse-owner")
        .create_sample_keypair(false)
        .client()
        .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
    let endpoint =
        DecodeScope::new(budget).finish(EndpointDescription::from("opc.tcp://127.0.0.1:1/"));
    let (session, event_loop) = client
        .session_builder()
        .connect_to_endpoint_directly(endpoint)?
        .build(Arc::clone(client.certificate_store()))?;
    drop(event_loop);
    session.channel().update_from_created_session(
        session.channel().begin_session_creation()?,
        &NodeId::new(1, 11u32),
        &ByteString::from([0x5a; 32].as_slice()),
        &ByteString::null(),
        &opcua_types::session::SessionAuthenticationToken::from(11u32),
    )?;
    Ok(session)
}

/// Carry a natively admitted opaque continuation value into the actual response-processing path.
fn result(budget: &ByteBudget) -> opcua_types::EncodingResult<Decoded<Vec<InnerResultItem>>> {
    let scope = DecodeScope::new(budget);
    scope.reserve_array::<InnerResultItem>(1)?;
    scope.reserve_array::<u8>(20000)?;
    Ok(scope.finish(vec![InnerResultItem {
        it: BrowseResultItem {
            request: RequestWithRetries {
                request: BrowseDescription {
                    node_id: NodeId::from(85u32),
                    browse_direction: BrowseDirection::Forward,
                    ..Default::default()
                },
                ..Default::default()
            },
            references: Vec::new(),
            status: StatusCode::Good,
            from_continuation: false,
        },
        cp: Some(ByteString::from(vec![0xa5; 20000])),
        continuation: None,
    }]))
}

/// Cancellation of an original native scope cannot publish a successful incomplete graph.
#[tokio::test]
async fn native_browse_graph_cancelled_scope_does_not_publish_partial_success() -> anyhow::Result<()>
{
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let directory = tempfile::tempdir()?;
    let session = session(&budget, directory.path())?;
    let baseline = budget.used_bytes();
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    let graph = Browser::new(&session, NoneBrowserPolicy, NoRetry)
        .token(token)
        .run_into_result(
            vec![BrowseDescription {
                node_id: NodeId::from(85u32),
                browse_direction: BrowseDirection::Forward,
                ..Default::default()
            }],
            Instant::now() + Duration::from_secs(5),
        )
        .await;
    assert!(
        matches!(graph, Err(error) if error.status() == StatusCode::BadRequestCancelledByClient),
        "Cancelled Browse published an incomplete graph as success"
    );
    assert_eq!(budget.used_bytes(), baseline);
    drop(session);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Stream consumers see the typed cancellation after the browser retires its admitted owners.
#[tokio::test]
async fn native_browse_stream_reports_cancellation() -> anyhow::Result<()> {
    let budget = ByteBudget::try_new(1024 * 1024)?;
    let directory = tempfile::tempdir()?;
    let session = session(&budget, directory.path())?;
    let baseline = budget.used_bytes();
    let token = CancellationToken::new();
    {
        let stream = Browser::new(&session, NoneBrowserPolicy, NoRetry)
            .token(token.clone())
            .run(
                vec![BrowseDescription {
                    node_id: NodeId::from(85u32),
                    browse_direction: BrowseDirection::Forward,
                    ..Default::default()
                }],
                Instant::now() + Duration::from_secs(5),
            );
        futures::pin_mut!(stream);
        token.cancel();
        assert!(matches!(
            stream.next().await,
            Some(Err(error)) if error.status() == StatusCode::BadRequestCancelledByClient
        ));
    }
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

/// A full domain must refuse new browser metadata before retaining independent work copies.
#[test]
fn native_browse_owner_full_domain_refuses_new_continuation_work() -> anyhow::Result<()> {
    let root86 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root86.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let path = tempfile::tempdir()?;
    let session = session(&budget, path.path())?;
    let browser = Browser::new(&session, NoneBrowserPolicy, NoRetry);
    let mut state: BrowserExecution<'_, _, _, std::future::Ready<TestResponse>> =
        BrowserExecution::new(
            browser,
            Vec::new(),
            Instant::now() + Duration::from_secs(10),
        )?;
    let input = result(&budget)?;
    // Leave exactly the already-supported output projection, with no independent work space.
    let output_slots = std::alloc::Layout::array::<BrowseResultItem>(1)?.size();
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes() - output_slots)
        .ok_or_else(|| anyhow::anyhow!("quota fill failed"))?;
    let output = state.process_result(input);
    assert!(
        matches!(output, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded),
        "browser work metadata cannot bypass a full original domain"
    );
    assert_eq!(
        state.pending_continuation_points.len(),
        1,
        "an admitted page handed an opaque continuation to the original browser before projection failed"
    );
    assert!(state
        .pending_continuation_points
        .iter()
        .all(|point| point.value().as_ref() == [0xa5; 20000]));
    drop(occupied);
    drop(state);
    drop(session);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Pending BrowseNext work keeps its original continuation bytes after output/state retirement.
#[test]
fn native_browse_owner_followup_keeps_credit_after_response_and_state_retire() -> anyhow::Result<()>
{
    let root87 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root87.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let path = tempfile::tempdir()?;
    let session = session(&budget, path.path())?;
    let baseline = budget.used_bytes();
    let browser = Browser::new(&session, NoneBrowserPolicy, NoRetry);
    let mut state: BrowserExecution<'_, _, _, std::future::Ready<TestResponse>> =
        BrowserExecution::new(
            browser,
            Vec::new(),
            Instant::now() + Duration::from_secs(10),
        )?;
    let followup = state.process_result(result(&budget)?)?;
    assert_eq!(followup.len(), 1);
    drop(state);
    assert!(
        budget.used_bytes() >= baseline + 20000,
        "retained BrowseNext token escaped its original response credit"
    );
    drop(followup);
    drop(session);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Cleanup retention keeps original token credit even after its response and next request retire.
#[test]
fn native_browse_owner_cleanup_tokens_keep_credit_after_response_and_followup_retire(
) -> anyhow::Result<()> {
    let root88 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root88.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let path = tempfile::tempdir()?;
    let session = session(&budget, path.path())?;
    let baseline = budget.used_bytes();
    let browser = Browser::new(&session, NoneBrowserPolicy, NoRetry);
    let mut state: BrowserExecution<'_, _, _, std::future::Ready<TestResponse>> =
        BrowserExecution::new(
            browser,
            Vec::new(),
            Instant::now() + Duration::from_secs(10),
        )?;
    let followup = state.process_result(result(&budget)?)?;
    state.pending_out.clear();
    drop(followup);
    assert_eq!(state.pending_continuation_points.len(), 1);
    assert!(
        budget.used_bytes() >= baseline + 20000,
        "cleanup token escaped its actual original credit"
    );
    drop(state);
    drop(session);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Cancellation consumes returned tokens without generating more recursive application work.
#[test]
fn native_browse_owner_cleanup_does_not_invoke_recursion_or_enqueue_output() -> anyhow::Result<()> {
    let root89 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root89.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let path = tempfile::tempdir()?;
    let session = session(&budget, path.path())?;
    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = Arc::clone(&called);
    let policy = move |_result: &BrowseResultItem, budget: &ByteBudget| {
        observed.store(true, std::sync::atomic::Ordering::Release);
        Ok(DecodeScope::new(budget).finish(Vec::new()))
    };
    let browser = Browser::new(&session, policy, NoRetry);
    let mut state: BrowserExecution<'_, _, _, std::future::Ready<TestResponse>> =
        BrowserExecution::new(
            browser,
            Vec::new(),
            Instant::now() + Duration::from_secs(10),
        )?;
    drop(state.retain_continuations(result(&budget)?)?);
    assert!(!called.load(std::sync::atomic::Ordering::Acquire));
    assert!(state.pending.is_empty());
    assert!(state.pending_out.is_empty());
    assert_eq!(state.pending_continuation_points.len(), 1);
    drop(state);
    drop(session);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Header construction refuses old-session credentials and expired absolute operation deadlines.
#[test]
fn native_browse_owner_session_header_rejects_replaced_identity_and_deadline() -> anyhow::Result<()>
{
    let root90 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root90.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let path = tempfile::tempdir()?;
    let session = session(&budget, path.path())?;
    let old = session
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("missing fixture identity"))?;
    session.channel().update_from_created_session(
        session.channel().begin_session_creation()?,
        &NodeId::new(1, 22u32),
        &ByteString::from([0x5a; 32].as_slice()),
        &ByteString::null(),
        &opcua_types::session::SessionAuthenticationToken::from(22u32),
    )?;
    assert!(matches!(
        session
            .channel()
            .make_session_header_until(&old, Instant::now() + Duration::from_secs(2)),
        Err(StatusCode::BadSessionIdInvalid)
    ));
    let current = session
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("missing replacement identity"))?;
    assert!(matches!(
        session
            .channel()
            .make_session_header_until(&current, Instant::now()),
        Err(StatusCode::BadTimeout)
    ));
    let header = session
        .channel()
        .make_session_header_until(&current, Instant::now() + Duration::from_secs(2))?;
    assert_eq!(header.authentication_token.as_ref(), &NodeId::from(22u32));
    drop(header);
    drop(old);
    drop(current);
    drop(session);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Zero batch/concurrency configuration refuses before any browser request can be scheduled.
#[test]
fn native_browse_owner_zero_runtime_limits_refuse_before_scheduler_allocation() -> anyhow::Result<()>
{
    let root91 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root91.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let path = tempfile::tempdir()?;
    let session = session(&budget, path.path())?;
    let before = budget.used_bytes();
    let browser = Browser::new(&session, NoneBrowserPolicy, NoRetry).max_nodes_per_request(0);
    let result: Result<BrowserExecution<'_, _, _, std::future::Ready<TestResponse>>, Error> =
        BrowserExecution::new(browser, Vec::new(), Instant::now() + Duration::from_secs(2));
    assert!(matches!(result, Err(error) if error.status()==StatusCode::BadOutOfRange));
    assert_eq!(budget.used_bytes(), before);
    let browser = Browser::new(&session, NoneBrowserPolicy, NoRetry).max_concurrent_requests(0);
    let result: Result<BrowserExecution<'_, _, _, std::future::Ready<TestResponse>>, Error> =
        BrowserExecution::new(browser, Vec::new(), Instant::now() + Duration::from_secs(2));
    assert!(matches!(result, Err(error) if error.status()==StatusCode::BadOutOfRange));
    assert_eq!(budget.used_bytes(), before);
    drop(session);
    assert_eq!(budget.used_bytes(), root91);
    Ok(())
}

/// Initial work must obey the same once-per-direction invariant as recursively proposed work.
#[test]
fn native_browse_owner_initial_duplicates_are_not_scheduled_twice() -> anyhow::Result<()> {
    let root92 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root92.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let path = tempfile::tempdir()?;
    let session = session(&budget, path.path())?;
    let description = BrowseDescription {
        node_id: NodeId::from(85u32),
        browse_direction: BrowseDirection::Forward,
        ..Default::default()
    };
    let browser = Browser::new(&session, NoneBrowserPolicy, NoRetry);
    let state: BrowserExecution<'_, _, _, std::future::Pending<TestResponse>> =
        BrowserExecution::new(
            browser,
            vec![description.clone(), description],
            Instant::now() + Duration::from_secs(2),
        )?;
    assert_eq!(
        state.pending.len(),
        1,
        "initial duplicates bypassed the visited identity index"
    );
    assert!(state.visited(Direction::Forward, &NodeId::from(85u32)));
    drop(state);
    drop(session);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Initial Both after Forward schedules only the still-unvisited inverse direction.
#[test]
fn native_browse_owner_initial_directions_do_not_overlap() -> anyhow::Result<()> {
    let root93 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root93.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let path = tempfile::tempdir()?;
    let session = session(&budget, path.path())?;
    let forward = BrowseDescription {
        node_id: NodeId::from(85u32),
        browse_direction: BrowseDirection::Forward,
        ..Default::default()
    };
    let both = BrowseDescription {
        browse_direction: BrowseDirection::Both,
        ..forward.clone()
    };
    let browser = Browser::new(&session, NoneBrowserPolicy, NoRetry);
    let state: BrowserExecution<'_, _, _, std::future::Pending<TestResponse>> =
        BrowserExecution::new(
            browser,
            vec![forward, both],
            Instant::now() + Duration::from_secs(2),
        )?;
    let directions: Vec<_> = state
        .pending
        .iter()
        .map(|it| it.request.browse_direction)
        .collect();
    assert_eq!(
        directions,
        [BrowseDirection::Forward, BrowseDirection::Inverse]
    );
    drop(state);
    drop(session);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Cancellation wakes the real waiting path without discarding its pending native owner.
#[tokio::test]
async fn native_browse_owner_cancelled_wait_retires_only_through_cleanup() -> anyhow::Result<()> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let path = tempfile::tempdir()?;
    let session = session(&budget, path.path())?;
    let token = tokio_util::sync::CancellationToken::new();
    let browser = Browser::new(&session, NoneBrowserPolicy, NoRetry).token(token.clone());
    let mut state: BrowserExecution<'_, _, _, std::future::Pending<TestResponse>> =
        BrowserExecution::new(browser, vec![], Instant::now() + Duration::from_secs(10))?;
    state.running_browses.try_enqueue(std::future::pending)?;
    assert!(state.next_response().now_or_never().is_none());
    let retained = budget.used_bytes();
    token.cancel();
    let next = tokio::time::timeout(Duration::from_millis(100), state.next_response())
        .await
        .map_err(|_| anyhow::anyhow!("cancellation did not wake the pending browser wait"))?;
    assert!(
        matches!(next, Err(error) if error.status() == StatusCode::BadRequestCancelledByClient)
    );
    assert_eq!(
        state.running_browses.len(),
        1,
        "cancellation discarded the actual pending request owner"
    );
    assert_eq!(budget.used_bytes(), retained);
    drop(state);
    drop(session);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
