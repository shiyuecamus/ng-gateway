//! Independent signed/encrypted original-session credential lifecycle qualification.

use super::*;
use crate::{
    services::{write::Write, Read},
    ClientBuilder,
};
use opcua_types::{EndpointDescription, NodeId, UserTokenPolicy, Variant, WriteValue};
use std::{
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpListener,
    time::timeout,
};

#[derive(Clone, Copy)]
enum Case {
    SamplingAndWrite,
    Reactivate,
    RenewThenReactivate,
}

/// A fresh owned OpenSSL peer and native client isolate each actual security mode.
async fn exercise(mode: MessageSecurityMode, case: Case) -> anyhow::Result<()> {
    let _certificate_cpu = crate::CERTIFICATE_PEER_TEST_CPU.lock().await;
    let executable = std::env::var("NG_OPCUA_SECURE_C_SERVER")?;
    let certificate = std::env::var("NG_OPCUA_SECURE_C_CERTIFICATE")?;
    let key = std::env::var("NG_OPCUA_SECURE_C_PRIVATE_KEY")?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let mut peer = tokio::process::Command::new(executable)
        .arg(port.to_string())
        .arg("normal")
        .arg(certificate)
        .arg(key)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let result = async {
        let stdout = peer
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("Secure C stdout missing"))?;
        let mut lines = BufReader::new(stdout).lines();
        timeout(Duration::from_secs(10), async {
            let mut bytes = 0usize;
            while let Some(line) = lines.next_line().await? {
                bytes = bytes
                    .checked_add(line.len())
                    .ok_or_else(|| anyhow::anyhow!("Secure peer startup overflow"))?;
                anyhow::ensure!(
                    bytes <= 1_048_576,
                    "Secure peer startup output exceeded bound"
                );
                if line.contains("\"event\":\"ready\"") {
                    return Ok::<_, anyhow::Error>(());
                }
            }
            Err(anyhow::anyhow!("Secure peer exited before readiness"))
        })
        .await??;
        let directory = tempfile::tempdir()?;
        let mut client = ClientBuilder::new(directory.path(), {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })
        .application_name("Independent session credential lifecycle")
        .application_uri("urn:ng:credential-client")
        .product_uri("urn:ng:credential-client")
        .create_sample_keypair(true)
        .trust_server_certs(true)
        .verify_server_certs(true)
        .session_retry_limit(0)
        .channel_lifetime(2000)
        .client()
        .map_err(|errors| anyhow::anyhow!(errors.join("; ")))?;
        let url = format!("opc.tcp://127.0.0.1:{port}/");
        let endpoint: EndpointDescription = (
            url.as_str(),
            SecurityPolicy::Basic256Sha256.to_str(),
            mode,
            UserTokenPolicy::anonymous(),
        )
            .into();
        let (session, event_loop) = timeout(
            Duration::from_secs(15),
            client.connect_to_matching_endpoint(endpoint, IdentityToken::Anonymous),
        )
        .await??;
        let poll = tokio::spawn(event_loop.run());
        let checks = verify(&session, case).await;
        session.disable_reconnects();
        let disconnected = session.disconnect().await;
        let joined = timeout(Duration::from_secs(4), poll).await;
        checks?;
        disconnected?;
        joined??;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if peer.try_wait()?.is_none() {
        peer.start_kill()?;
    }
    timeout(Duration::from_secs(4), peer.wait()).await??;
    result
}

/// The active native session survives reactivation and token renewal without a hidden replacement.
async fn verify(session: &Session, case: Case) -> anyhow::Result<()> {
    anyhow::ensure!(
        timeout(Duration::from_secs(15), session.wait_for_connection()).await?,
        "Encrypted native session did not activate"
    );
    let original = session
        .server_session()
        .ok_or_else(|| anyhow::anyhow!("Original session absent"))?;
    let namespaces = session
        .read_namespace_array(Instant::now() + Duration::from_secs(5))
        .await?;
    let ns = namespaces
        .get_index("urn:ng:type-acquisition-reference")
        .ok_or_else(|| anyhow::anyhow!("Encrypted peer namespace absent"))?;
    let node = NodeId::new(ns, "status");
    let first = Read::new(session)
        .node(node.clone().into())
        .deadline(Instant::now() + Duration::from_secs(5))
        .send(session.channel())
        .await?;
    anyhow::ensure!(
        first
            .results
            .as_ref()
            .and_then(|r| r.first())
            .and_then(|v| v.value.as_ref())
            == Some(&Variant::Int32(7)),
        "Encrypted baseline sampling differs"
    );
    drop(first);
    if matches!(case, Case::RenewThenReactivate) {
        let before = session.channel().secure_channel.read().token_id();
        tokio::time::sleep(Duration::from_millis(1600)).await;
        let renewed = Read::new(session)
            .node(node.clone().into())
            .deadline(Instant::now() + Duration::from_secs(5))
            .send(session.channel())
            .await?;
        anyhow::ensure!(
            renewed
                .results
                .as_ref()
                .and_then(|r| r.first())
                .and_then(|v| v.value.as_ref())
                == Some(&Variant::Int32(7)),
            "Encrypted token renewal lost sampling"
        );
        anyhow::ensure!(
            session.channel().secure_channel.read().token_id() != before,
            "Fixture did not exercise actual token renewal"
        );
    }
    if !matches!(case, Case::SamplingAndWrite) {
        // This is the same internal builder used by managed native session recovery.
        ActivateSession::new(session)?
            .send(session.channel())
            .await?;
        ActivateSession::new(session)?
            .send(session.channel())
            .await?;
    }
    let written = Write::new(session)
        .node(WriteValue::value_attr(node.clone(), Variant::Int32(8)))
        .deadline(Instant::now() + Duration::from_secs(5))
        .send(session.channel())
        .await?;
    anyhow::ensure!(
        written
            .results
            .as_ref()
            .is_some_and(|r| r.len() == 1 && r[0].is_good()),
        "Encrypted action was not service accepted"
    );
    drop(written);
    let readback = Read::new(session)
        .node(node.into())
        .deadline(Instant::now() + Duration::from_secs(5))
        .send(session.channel())
        .await?;
    anyhow::ensure!(
        readback
            .results
            .as_ref()
            .and_then(|r| r.first())
            .and_then(|v| v.value.as_ref())
            == Some(&Variant::Int32(8)),
        "Encrypted action readback differs"
    );
    anyhow::ensure!(
        session
            .server_session()
            .is_some_and(|current| current.session_id() == original.session_id()),
        "A replacement session bypassed the original credential lifecycle"
    );
    Ok(())
}

/// Establish real independent crypto interoperability before interpreting lifecycle counterexamples.
#[tokio::test]
#[ignore = "requires fixed owned open62541/OpenSSL encrypted fixture"]
async fn independent_secure_session_baseline_sampling_and_write() -> anyhow::Result<()> {
    for mode in [
        MessageSecurityMode::Sign,
        MessageSecurityMode::SignAndEncrypt,
    ] {
        exercise(mode, Case::SamplingAndWrite).await?;
    }
    Ok(())
}

/// Repeated activation must sign with the latest original-session nonce, not the create nonce.
#[tokio::test]
#[ignore = "requires fixed owned open62541/OpenSSL encrypted fixture"]
async fn independent_secure_session_reactivation_uses_latest_nonce() -> anyhow::Result<()> {
    for mode in [
        MessageSecurityMode::Sign,
        MessageSecurityMode::SignAndEncrypt,
    ] {
        exercise(mode, Case::Reactivate).await?;
    }
    Ok(())
}

/// Channel key renewal cannot overwrite the distinct nonce used by session authentication.
#[tokio::test]
#[ignore = "requires fixed owned open62541/OpenSSL encrypted fixture"]
async fn independent_secure_session_renewal_preserves_session_credentials() -> anyhow::Result<()> {
    for mode in [
        MessageSecurityMode::Sign,
        MessageSecurityMode::SignAndEncrypt,
    ] {
        exercise(mode, Case::RenewThenReactivate).await?;
    }
    Ok(())
}
