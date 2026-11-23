//! Independent typedescription acquisition and subsequent native data/action journeys.

use super::*;
use crate::{
    services::{write::Write, Read},
    ClientBuilder, IdentityToken, UARequest,
};
use opcua_crypto::SecurityPolicy;
use opcua_types::{admission::DecodeScope, extension_object::ExtensionObject};
use opcua_types::{
    custom::DynamicStructure, EndpointDescription, MessageSecurityMode, UserTokenPolicy, WriteValue,
};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpListener,
    time::timeout,
};

/// Each case runs against a fresh real independent C process and native client session.
#[derive(Clone, Copy)]
enum Case {
    Normal,
    MissingDefinition,
    DuplicateEncoding,
    MismatchedEncoding,
    MissingEncoding,
    Lifecycle,
    ExpiredInstallation,
    CancelledInstallation,
}

/// Observe the protocol result and the still-live sampling/action path under a bounded fixture lifetime.
async fn exercise(case: Case) -> anyhow::Result<()> {
    let executable = std::env::var("NG_OPCUA_TYPE_C_SERVER")?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let mode = match case {
        Case::DuplicateEncoding => "duplicate",
        Case::MismatchedEncoding => "mismatched",
        Case::MissingEncoding => "missing",
        _ => "normal",
    };
    let mut peer = tokio::process::Command::new(executable)
        .arg(port.to_string())
        .arg(mode)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let result = async {
        let stdout = peer
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("C peer stdout missing"))?;
        let mut lines = BufReader::new(stdout).lines();
        timeout(Duration::from_secs(10), async {
            let mut bytes = 0usize;
            while let Some(line) = lines.next_line().await? {
                bytes = bytes
                    .checked_add(line.len())
                    .ok_or_else(|| anyhow::anyhow!("Startup length overflow"))?;
                anyhow::ensure!(bytes <= 1_048_576, "C peer startup output exceeded limit");
                if line.contains("\"event\":\"ready\"") {
                    return Ok::<_, anyhow::Error>(());
                }
            }
            Err(anyhow::anyhow!("C peer exited before readiness"))
        })
        .await??;
        let pki = tempfile::tempdir()?;
        let mut client = ClientBuilder::new(pki.path(), {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })
        .application_name("Independent type acquisition")
        .application_uri("urn:ng:type-acquisition-client")
        .product_uri("urn:ng:type-acquisition-client")
        .create_sample_keypair(true)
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
        let checks = verify_session(&session, case).await;
        session.disable_reconnects();
        let disconnected = session.disconnect().await;
        let stopped = timeout(Duration::from_secs(3), poll).await;
        checks?;
        disconnected?;
        stopped??;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if peer.try_wait()?.is_none() {
        peer.start_kill()?;
    }
    timeout(Duration::from_secs(3), peer.wait()).await??;
    result
}

/// Verify original-session metadata, rejection recovery and the actual typed value path.
async fn verify_session(session: &Session, case: Case) -> anyhow::Result<()> {
    anyhow::ensure!(
        timeout(Duration::from_secs(10), session.wait_for_connection()).await?,
        "Native session did not activate"
    );
    let namespaces = session
        .read_namespace_array(Instant::now() + Duration::from_secs(10))
        .await?;
    let ns = namespaces
        .get_index("urn:ng:type-acquisition-reference")
        .ok_or_else(|| anyhow::anyhow!("Independent namespace missing"))?;
    drop(namespaces);
    let selected = NodeId::new(
        ns,
        if matches!(case, Case::MissingDefinition) {
            6008u32
        } else {
            6001u32
        },
    );
    if matches!(case, Case::Lifecycle) {
        let budget = session
            .encoding_context()
            .read()
            .allocation_budget()
            .clone();
        let config = BrowserConfig::new()
            .max_nodes_per_request(16)
            .max_references_per_node(3)
            .max_concurrent_requests(2);
        // Establish the real receive-buffer owner before comparing temporary discovery credit.
        let warm = DataTypeTreeBuilder::new(|id: &NodeId| id == &selected)
            .values_per_read(3)
            .config(config.clone())
            .build(session, Instant::now() + Duration::from_secs(3))
            .await?;
        drop(warm);
        let baseline = budget.used_bytes();
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let rejected = DataTypeTreeBuilder::new(|id: &NodeId| id == &selected)
            .token(cancelled)
            .build(session, Instant::now() + Duration::from_secs(3))
            .await;
        anyhow::ensure!(
            matches!(rejected,Err(error) if error.status()==StatusCode::BadRequestCancelledByClient),
            "Pre-cancelled discovery was accepted"
        );
        anyhow::ensure!(
            budget.used_bytes() == baseline,
            "Pre-cancelled discovery retained new storage"
        );
        let rejected = DataTypeTreeBuilder::new(|id: &NodeId| id == &selected)
            .build(session, Instant::now())
            .await;
        anyhow::ensure!(
            matches!(rejected,Err(error) if error.status()==StatusCode::BadTimeout),
            "Expired discovery was accepted"
        );
        anyhow::ensure!(
            budget.used_bytes() == baseline,
            "Expired discovery retained new storage"
        );
        let full = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or_else(|| anyhow::anyhow!("Could not fill fixture quota"))?;
        let rejected = DataTypeTreeBuilder::new(|id: &NodeId| id == &selected)
            .build(session, Instant::now() + Duration::from_secs(3))
            .await;
        anyhow::ensure!(
            matches!(rejected,Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded),
            "Full native domain accepted discovery"
        );
        anyhow::ensure!(
            budget.used_bytes() == budget.limit(),
            "Failed discovery prematurely returned an external owner's quota"
        );
        drop(full);
        anyhow::ensure!(
            budget.used_bytes() == baseline,
            "Full-quota rejection leaked storage"
        );
        let cancelled = CancellationToken::new();
        let mut selected_calls = 0;
        let rejected = DataTypeTreeBuilder::new(|id: &NodeId| {
            if id == &selected {
                selected_calls += 1;
                cancelled.cancel();
                true
            } else {
                false
            }
        })
        .token(cancelled.clone())
        .values_per_read(3)
        .config(config.clone())
        .build(session, Instant::now() + Duration::from_secs(3))
        .await;
        anyhow::ensure!(
            selected_calls == 1,
            "Cancellation fixture never reached selected metadata"
        );
        anyhow::ensure!(
            matches!(rejected,Err(error) if error.status()==StatusCode::BadRequestCancelledByClient),
            "Cancellation during type selection published a model"
        );
        timeout(Duration::from_secs(2), async {
            while budget.used_bytes() != baseline {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "Cancelled selection budget: baseline={baseline}, actual={}",
                budget.used_bytes()
            )
        })?;
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut selected_calls = 0;
        let rejected = DataTypeTreeBuilder::new(|id: &NodeId| {
            if id == &selected {
                selected_calls += 1;
                std::thread::sleep(
                    deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(2),
                );
                true
            } else {
                false
            }
        })
        .values_per_read(3)
        .config(config)
        .build(session, deadline)
        .await;
        anyhow::ensure!(
            selected_calls == 1,
            "Deadline fixture never reached selected metadata"
        );
        anyhow::ensure!(
            matches!(rejected,Err(error) if error.status()==StatusCode::BadTimeout),
            "Selection work reset the operation's original deadline"
        );
        timeout(Duration::from_secs(2), async {
            while budget.used_bytes() != baseline {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "Expired selection budget: baseline={baseline}, actual={}",
                budget.used_bytes()
            )
        })?;
    }
    let acquisition_token = CancellationToken::new();
    let acquisition_deadline = Instant::now() + Duration::from_secs(3);
    let tree = DataTypeTreeBuilder::new(|id: &NodeId| id == &selected)
        .token(acquisition_token.clone())
        .values_per_read(if matches!(case, Case::Lifecycle) {
            3
        } else {
            1
        })
        .config(
            BrowserConfig::new()
                .max_nodes_per_request(16)
                .max_references_per_node(3)
                .max_concurrent_requests(2),
        )
        .build(session, acquisition_deadline)
        .await;
    match case {
        Case::ExpiredInstallation | Case::CancelledInstallation => {
            let model = tree?;
            let expected = if matches!(case, Case::ExpiredInstallation) {
                tokio::time::sleep_until(acquisition_deadline.into()).await;
                StatusCode::BadTimeout
            } else {
                acquisition_token.cancel();
                StatusCode::BadRequestCancelledByClient
            };
            let installed = model.install(session);
            anyhow::ensure!(
                matches!(installed, Err(error) if error.status() == expected),
                "Installation bypassed the original acquisition deadline or cancellation"
            );
        }
        Case::MissingDefinition => {
            anyhow::ensure!(
                matches!(tree,Err(error) if error.status()==StatusCode::BadAttributeIdInvalid),
                "Required DataTypeDefinition failure became a successful partial cache"
            );
        }
        Case::DuplicateEncoding => {
            anyhow::ensure!(
                matches!(tree,Err(error) if error.status()==StatusCode::BadDecodingError),
                "Duplicate Default Binary names were silently resolved by last-wins"
            );
        }
        Case::MismatchedEncoding | Case::MissingEncoding => {
            anyhow::ensure!(
                matches!(tree,Err(error) if error.status()==StatusCode::BadDecodingError),
                "Declared DefaultEncodingId did not resolve to its actual Default Binary reference"
            );
        }
        Case::Normal | Case::Lifecycle => {
            let model = tree?;
            let tree = model.schema();
            let info = tree
                .get_struct_type(&selected)
                .ok_or_else(|| anyhow::anyhow!("Custom schema missing"))?
                .clone();
            anyhow::ensure!(
                info.name == "SchemaPair",
                "Type name did not come from canonical BrowseName: {:?}",
                info.name
            );
            anyhow::ensure!(
                info.fields.len() == 2
                    && info.fields[0].name == "Value"
                    && info.fields[1].name == "Tail",
                "Independent native field layout changed"
            );
            let budget = info.allocation_budget().clone();
            let dynamic = ExtensionObject::build(DecodeScope::new(&budget), |scope| {
                let mut values = scope.vector::<Variant>(2)?;
                values.extend([Variant::Int32(43), Variant::Int32(8)]);
                DynamicStructure::new_struct(info, tree.clone(), values)
            })?;
            model.install(session)?;
            let node = NodeId::new(ns, "schema-pair");
            let first = Read::new(session)
                .node(node.clone().into())
                .deadline(Instant::now() + Duration::from_secs(3))
                .send(session.channel())
                .await?;
            let data = first
                .results
                .as_ref()
                .and_then(|items| items.first())
                .and_then(|value| value.value.as_ref())
                .ok_or_else(|| anyhow::anyhow!("Typed Read omitted value"))?;
            let Variant::ExtensionObject(object) = data else {
                return Err(anyhow::anyhow!("Typed value was not ExtensionObject"));
            };
            let value = object
                .inner_as::<DynamicStructure>()
                .ok_or_else(|| anyhow::anyhow!("Independent body was not dynamically decoded"))?;
            anyhow::ensure!(
                value.values() == [Variant::Int32(42), Variant::Int32(7)],
                "Independent initial fields changed"
            );
            drop(first);
            let written = Write::new(session)
                .node(WriteValue::value_attr(
                    node.clone(),
                    Variant::ExtensionObject(dynamic),
                ))
                .deadline(Instant::now() + Duration::from_secs(3))
                .send(session.channel())
                .await?;
            anyhow::ensure!(
                written
                    .results
                    .as_ref()
                    .is_some_and(|status| status.len() == 1 && status[0].is_good()),
                "Typed write was not service accepted"
            );
            let readback = Read::new(session)
                .node(node.into())
                .deadline(Instant::now() + Duration::from_secs(3))
                .send(session.channel())
                .await?;
            let value = readback
                .results
                .as_ref()
                .and_then(|items| items.first())
                .and_then(|value| value.value.as_ref())
                .and_then(|value| {
                    if let Variant::ExtensionObject(object) = value {
                        object.inner_as::<DynamicStructure>()
                    } else {
                        None
                    }
                })
                .ok_or_else(|| anyhow::anyhow!("Typed write readback not decoded"))?;
            anyhow::ensure!(
                value.values() == [Variant::Int32(43), Variant::Int32(8)],
                "Typed action readback differs"
            );
        }
    }
    Ok::<_, anyhow::Error>(())
}

/// Names and field layouts come from the actual model, followed by a real C-server write/readback.
#[tokio::test]
#[ignore = "requires fixed independent open62541 custom typedescription fixture"]
async fn independent_type_acquisition_preserves_names_and_actual_read_write() -> anyhow::Result<()>
{
    exercise(Case::Normal).await
}

/// A required attribute error is retained instead of publishing a successful empty cache.
#[tokio::test]
#[ignore = "requires fixed independent open62541 custom typedescription fixture"]
async fn independent_type_acquisition_rejects_missing_required_definition() -> anyhow::Result<()> {
    exercise(Case::MissingDefinition).await
}

/// Ambiguous encoding identities cannot select an arbitrary definition for a later control.
#[tokio::test]
#[ignore = "requires fixed independent open62541 custom typedescription fixture"]
async fn independent_type_acquisition_rejects_duplicate_encoding_names() -> anyhow::Result<()> {
    exercise(Case::DuplicateEncoding).await
}

/// Rejected metadata work returns its own credit and the same native session still samples and writes.
#[tokio::test]
#[ignore = "requires fixed independent open62541 custom typedescription fixture"]
async fn independent_type_acquisition_cancellation_deadline_and_quota_recover() -> anyhow::Result<()>
{
    exercise(Case::Lifecycle).await
}

/// A declared wire encoding must identify the same object returned by HasEncoding discovery.
#[tokio::test]
#[ignore = "requires fixed independent open62541 custom typedescription fixture"]
async fn independent_type_acquisition_rejects_mismatched_declared_encoding() -> anyhow::Result<()> {
    exercise(Case::MismatchedEncoding).await
}

/// A non-null declared DefaultEncodingId cannot silently become an unresolvable acquired model.
#[tokio::test]
#[ignore = "requires fixed independent open62541 custom typedescription fixture"]
async fn independent_type_acquisition_rejects_missing_declared_encoding() -> anyhow::Result<()> {
    exercise(Case::MissingEncoding).await
}

/// Installation cannot extend the total deadline after the original discovery has expired.
#[tokio::test]
#[ignore = "requires fixed independent open62541 custom typedescription fixture"]
async fn independent_type_acquisition_install_expired_model_is_rejected() -> anyhow::Result<()> {
    exercise(Case::ExpiredInstallation).await
}

/// A caller cancelling after discovery still revokes the model's uncommitted installation.
#[tokio::test]
#[ignore = "requires fixed independent open62541 custom typedescription fixture"]
async fn independent_type_acquisition_install_cancelled_model_is_rejected() -> anyhow::Result<()> {
    exercise(Case::CancelledInstallation).await
}
