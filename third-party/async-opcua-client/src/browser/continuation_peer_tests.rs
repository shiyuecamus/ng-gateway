//! Original-server continuation cleanup after actual collected-graph admission failure.

use super::*;
use crate::{
    services::{write::Write, Read},
    ClientBuilder, IdentityToken, RequestRetryPolicy, UARequest,
};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_crypto::SecurityPolicy;
use opcua_types::{
    EndpointDescription, MessageSecurityMode, NodeClassMask, ObjectId, UserTokenPolicy, Variant,
    WriteValue,
};
use std::{
    process::Stdio,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpListener,
    time::timeout,
};

/// Resource rejection must remain visible rather than hiding a leaked token behind retries.
#[derive(Clone)]
struct NoRetry;
impl RequestRetryPolicy for NoRetry {
    fn get_next_delay(&mut self, _: opcua_types::StatusCode) -> Option<Duration> {
        None
    }
}

/// Keep the original real session alive through every failed graph and subsequent Read/Write.
#[tokio::test]
#[ignore = "requires pinned independent open62541 browse-failure fixture"]
async fn independent_browse_graph_failure_releases_original_continuations_and_recovers(
) -> anyhow::Result<()> {
    let executable = std::env::var("NG_OPCUA_BROWSE_FAILURE_C_SERVER")?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let mut peer = tokio::process::Command::new(executable)
        .arg(port.to_string())
        .arg("normal")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let result = async {
        let stdout = peer
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("Missing C stdout"))?;
        let mut lines = BufReader::new(stdout).lines();
        timeout(Duration::from_secs(10), async {
            let mut bytes = 0usize;
            while let Some(line) = lines.next_line().await? {
                bytes = bytes
                    .checked_add(line.len())
                    .ok_or_else(|| anyhow::anyhow!("C startup output overflow"))?;
                anyhow::ensure!(bytes <= 1_048_576, "C startup output exceeded bound");
                if line.contains("\"event\":\"ready\"") {
                    return Ok::<_, anyhow::Error>(());
                }
            }
            Err(anyhow::anyhow!("C exited before readiness"))
        })
        .await??;
        let directory = tempfile::tempdir()?;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let mut client = ClientBuilder::new(directory.path(), budget.clone())
            .application_name("Original continuation ownership")
            .application_uri("urn:ng:browse-failure-client")
            .product_uri("urn:ng:browse-failure-client")
            .create_sample_keypair(false)
            .trust_server_certs(true)
            .verify_server_certs(true)
            .session_retry_limit(0)
            .client()
            .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
        let url = format!("opc.tcp://127.0.0.1:{port}/");
        let endpoint: EndpointDescription = (
            url.as_str(),
            SecurityPolicy::None.to_str(),
            MessageSecurityMode::None,
            UserTokenPolicy::anonymous(),
        )
            .into();
        let (session, event_loop) = timeout(
            Duration::from_secs(10),
            client.connect_to_matching_endpoint(endpoint, IdentityToken::Anonymous),
        )
        .await??;
        let poll = tokio::spawn(event_loop.run());
        let checks = verify(&session, &budget).await;
        session.disable_reconnects();
        let disconnected = session.disconnect().await;
        let joined = timeout(Duration::from_secs(3), poll).await;
        checks?;
        disconnected?;
        joined??;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if peer.try_wait()?.is_none() {
        peer.start_kill()?;
    }
    timeout(Duration::from_secs(3), peer.wait()).await??;
    result
}

/// Calibrate against real admitted graph backing, then exceed the original server's five CP slots.
async fn verify(session: &crate::Session, budget: &ByteBudget) -> anyhow::Result<()> {
    anyhow::ensure!(
        timeout(Duration::from_secs(10), session.wait_for_connection()).await?,
        "Session did not connect"
    );
    let original = session
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("Missing original session"))?;
    let namespaces = session
        .read_namespace_array(Instant::now() + Duration::from_secs(5))
        .await?;
    let ns = namespaces
        .get_index("urn:ng:type-acquisition-reference")
        .ok_or_else(|| anyhow::anyhow!("C namespace missing"))?;
    drop(namespaces);
    let policy = BrowseFilter::new_hierarchical()
        .node_class_mask(NodeClassMask::DATA_TYPE)
        .result_mask(
            BrowseResultMaskFlags::ReferenceTypeId
                | BrowseResultMaskFlags::IsForward
                | BrowseResultMaskFlags::BrowseName
                | BrowseResultMaskFlags::NodeClass,
        );
    let config = BrowserConfig::new()
        .max_nodes_per_request(8)
        .max_references_per_node(3)
        .max_concurrent_requests(1);
    let initial = policy.new_description_from_node(ObjectId::DataTypesFolder.into());
    let graph = session
        .browser()
        .handler(policy.clone())
        .retry_policy(NoRetry)
        .config(config.clone())
        .run_into_result(
            vec![initial.clone()],
            Instant::now() + Duration::from_secs(8),
        )
        .await?;
    let references = graph.reference_count();
    anyhow::ensure!(
        references > 100,
        "Reference fixture did not provide a paginated type hierarchy"
    );
    let retained = budget.used_bytes();
    drop(graph);
    tokio::task::yield_now().await;
    let baseline = budget.used_bytes();
    let graph_bytes = retained
        .checked_sub(baseline)
        .ok_or_else(|| anyhow::anyhow!("Graph backing measurement underflow"))?;
    anyhow::ensure!(graph_bytes > 8192, "No material graph owner observed");
    let mut chosen = None;
    for headroom in [
        graph_bytes / 4,
        graph_bytes / 3,
        graph_bytes / 2,
        graph_bytes * 2 / 3,
        graph_bytes * 3 / 4,
        graph_bytes,
    ] {
        let headroom = headroom.max(8192);
        let available = budget
            .limit()
            .checked_sub(budget.used_bytes())
            .ok_or_else(|| anyhow::anyhow!("Invalid current quota"))?;
        let fill = budget
            .reserve(
                available
                    .checked_sub(headroom)
                    .ok_or_else(|| anyhow::anyhow!("Headroom exceeds native limit"))?,
            )
            .ok_or_else(|| anyhow::anyhow!("Could not fill native domain"))?;
        let observed = session
            .browser()
            .handler(policy.clone())
            .retry_policy(NoRetry)
            .config(config.clone())
            .run_into_result(
                vec![initial.clone()],
                Instant::now() + Duration::from_secs(8),
            )
            .await;
        let message = observed
            .as_ref()
            .err()
            .map(ToString::to_string)
            .unwrap_or_default();
        let status = observed.as_ref().err().map(opcua_types::Error::status);
        drop(observed);
        drop(fill);
        eprintln!("graph-calibration headroom={headroom} graph_bytes={graph_bytes} status={status:?} reason={message}");
        if status == Some(opcua_types::StatusCode::BadEncodingLimitsExceeded)
            && message.contains("collected Browse graph was rejected")
        {
            chosen = Some(headroom);
            break;
        }
    }
    let headroom = chosen
        .ok_or_else(|| anyhow::anyhow!("Failed to reach actual collected graph admission"))?;
    // The upstream v1.4.14 Session implementation has five live Browse continuation slots.
    for attempt in 0..6 {
        let available = budget
            .limit()
            .checked_sub(budget.used_bytes())
            .ok_or_else(|| anyhow::anyhow!("Invalid current quota"))?;
        let fill = budget
            .reserve(
                available
                    .checked_sub(headroom)
                    .ok_or_else(|| anyhow::anyhow!("Headroom exceeds native limit"))?,
            )
            .ok_or_else(|| anyhow::anyhow!("Could not fill native domain"))?;
        let observed = session
            .browser()
            .handler(policy.clone())
            .retry_policy(NoRetry)
            .config(config.clone())
            .run_into_result(
                vec![initial.clone()],
                Instant::now() + Duration::from_secs(8),
            )
            .await;
        let message = observed
            .as_ref()
            .err()
            .map(ToString::to_string)
            .unwrap_or_default();
        let status = observed.as_ref().err().map(opcua_types::Error::status);
        drop(observed);
        drop(fill);
        anyhow::ensure!(
            status == Some(opcua_types::StatusCode::BadEncodingLimitsExceeded)
                && message.contains("collected Browse graph was rejected"),
            "Graph attempt {attempt} exhausted original continuation slots: {status:?}: {message}"
        );
    }
    let graph = session
        .browser()
        .handler(policy.clone())
        .retry_policy(NoRetry)
        .config(config.clone())
        .run_into_result(
            vec![initial.clone()],
            Instant::now() + Duration::from_secs(8),
        )
        .await?;
    anyhow::ensure!(
        graph.reference_count() == references,
        "Recovered original hierarchy changed"
    );
    drop(graph);
    for attempt in 0..6 {
        let token = tokio_util::sync::CancellationToken::new();
        let seen = AtomicUsize::new(0);
        let cancelled_policy = |result: &BrowseResultItem, budget: &ByteBudget| {
            let next = policy.get_next(result, budget)?;
            if seen.fetch_add(1, Ordering::Relaxed) + 1 == 3 {
                token.cancel();
            }
            Ok(next)
        };
        let graph = session
            .browser()
            .handler(cancelled_policy)
            .token(token.clone())
            .retry_policy(NoRetry)
            .config(config.clone())
            .run_into_result(
                vec![initial.clone()],
                Instant::now() + Duration::from_secs(8),
            )
            .await;
        anyhow::ensure!(
            seen.load(Ordering::Relaxed) >= 3,
            "Cancellation attempt {attempt} never reached a partial original graph"
        );
        anyhow::ensure!(
            matches!(graph, Err(error) if error.status() == opcua_types::StatusCode::BadRequestCancelledByClient),
            "Cancellation attempt {attempt} published a partial graph or lost original resources"
        );
    }
    let graph = session
        .browser()
        .handler(policy)
        .retry_policy(NoRetry)
        .config(config)
        .run_into_result(vec![initial], Instant::now() + Duration::from_secs(8))
        .await?;
    anyhow::ensure!(
        graph.reference_count() == references,
        "Cancelled graph cleanup did not restore the original hierarchy"
    );
    drop(graph);
    let node = opcua_types::NodeId::new(ns, "status");
    let first = Read::new(session)
        .node(node.clone().into())
        .deadline(Instant::now() + Duration::from_secs(3))
        .send(session.channel())
        .await?;
    anyhow::ensure!(
        first
            .results
            .as_ref()
            .and_then(|r| r.first())
            .and_then(|v| v.value.as_ref())
            == Some(&Variant::Int32(7)),
        "Original scalar collection did not recover"
    );
    drop(first);
    let written = Write::new(session)
        .node(WriteValue::value_attr(node.clone(), Variant::Int32(8)))
        .deadline(Instant::now() + Duration::from_secs(3))
        .send(session.channel())
        .await?;
    anyhow::ensure!(
        written
            .results
            .as_ref()
            .is_some_and(|r| r.len() == 1 && r[0].is_good()),
        "Recovered native action was not service accepted"
    );
    drop(written);
    let readback = Read::new(session)
        .node(node.into())
        .deadline(Instant::now() + Duration::from_secs(3))
        .send(session.channel())
        .await?;
    anyhow::ensure!(
        readback
            .results
            .as_ref()
            .and_then(|r| r.first())
            .and_then(|v| v.value.as_ref())
            == Some(&Variant::Int32(8)),
        "Recovered action readback differs"
    );
    anyhow::ensure!(
        session
            .server_session()
            .is_some_and(|current| current.session_id() == original.session_id()),
        "Hidden replacement bypassed original-session recovery"
    );
    Ok(())
}
