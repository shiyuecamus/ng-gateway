//! Confirm one exact DataValue and SampleMetadata property over a separate client
//! connection to this app's advertised local endpoint, without any device access.

use crate::config::OpcuaServerPluginConfig;
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_sdk::{
    capability::Context,
    delivery::readback::{unavailable, Locator, Observation, Request},
    error::NorthwardResult,
};
use opcua_client::{services::Read, ClientBuilder, IdentityToken, Session, UARequest};
use opcua_crypto::SecurityPolicy;
use opcua_types::{
    AttributeId, Identifier, MessageSecurityMode, NodeId, ReadValueId, StatusCode,
    TimestampsToReturn, Variant,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::PathBuf, time::Instant};
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    sync::Semaphore,
    task,
};
use url::Url;

static READERS: Semaphore = Semaphore::const_new(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    pki_dir: PathBuf,
    application_uri: String,
    certificate: PathBuf,
    private_key: PathBuf,
}

pub(super) async fn read(
    config: &OpcuaServerPluginConfig,
    query: Request,
    context: &Context,
) -> NorthwardResult<Observation> {
    context.check()?;
    let _slot = READERS.try_acquire().map_err(|_| unavailable())?;
    let Locator::Opcua { namespace, node } = query.locator else {
        return Err(unavailable());
    };
    let profile = query.reader;
    let maximum = profile.max_bytes as usize;
    let endpoint = Url::parse(&profile.endpoint).map_err(|_| unavailable())?;
    if config.namespace_uri != namespace
        || !config.advertised_endpoints.contains(&profile.endpoint)
        || endpoint.scheme() != "opc.tcp"
        || node.is_empty()
        || node.len() > 4096
        || Handle::current().runtime_flavor() != RuntimeFlavor::MultiThread
    {
        return Err(unavailable());
    }
    let secure = profile.credential_file.is_some();
    if !secure && (!config.allow_no_security_endpoint || endpoint.host_str() != Some("127.0.0.1")) {
        return Err(unavailable());
    }
    let original = native_budget(context.allocation_budget()).map_err(|_| unavailable())?;
    let budget = original
        .category(maximum * 6 + 2 * 1024 * 1024)
        .map_err(|_| unavailable())?;
    let _scratch = budget.reserve(maximum + 131072).ok_or_else(unavailable)?;
    let (_pki, mut client) = task::block_in_place(|| {
        let pki = tempfile::Builder::new()
            .prefix("gateway-readback-")
            .tempdir()
            .map_err(|_| unavailable())?;
        let base = ClientBuilder::new(pki.path(), budget)
            .create_sample_keypair(false)
            .trust_server_certs(false)
            .verify_server_certs(true)
            .session_retry_limit(0)
            .application_name(&profile.identity)
            .max_message_size(maximum)
            .max_byte_string_length(maximum)
            .max_string_length(maximum)
            .max_array_length(4096)
            .request_timeout(context.deadline().saturating_duration_since(Instant::now()));
        let builder = if let Some(raw) = profile.credential()? {
            let identity: Identity = serde_json::from_slice(&raw).map_err(|_| unavailable())?;
            if !identity.pki_dir.is_absolute()
                || identity.certificate.is_absolute()
                || identity.private_key.is_absolute()
            {
                return Err(unavailable());
            }
            base.pki_dir(identity.pki_dir)
                .application_uri(identity.application_uri)
                .certificate_path(identity.certificate)
                .private_key_path(identity.private_key)
        } else {
            base.application_uri(format!("urn:ng:independent:{}", profile.identity))
        };
        Ok::<_, ng_gateway_sdk::error::NorthwardError>((
            pki,
            builder.client().map_err(|_| unavailable())?,
        ))
    })?;
    context.check()?;
    let endpoints = client
        .get_server_endpoints_from_url(profile.endpoint.as_str())
        .await
        .map_err(|e| {
            tracing::warn!(status=?e.status(),"Output readback could not acquire endpoints");
            unavailable()
        })?;
    let mut matching = endpoints.iter().filter(|candidate| {
        let policy = SecurityPolicy::from_uri(candidate.security_policy_uri.as_ref());
        candidate.endpoint_url.as_ref() == profile.endpoint
            && candidate.server.application_uri.as_ref() == config.application_uri
            && if secure {
                candidate.security_mode == MessageSecurityMode::SignAndEncrypt
                    && policy == SecurityPolicy::Basic256Sha256
            } else {
                candidate.security_mode == MessageSecurityMode::None
                    && policy == SecurityPolicy::None
            }
    });
    let target = matching.next().ok_or_else(|| {
        tracing::warn!(
            endpoints = endpoints.len(),
            "Output readback endpoint identity mismatch"
        );
        unavailable()
    })?;
    if matching.next().is_some() {
        return Ok(Observation::Ambiguous);
    }
    let (session, events) = client
        .connect_to_endpoint_directly(target.clone(), IdentityToken::Anonymous)
        .map_err(|_| unavailable())?;
    let exchange = async {
        if !session.wait_for_connection().await {
            return Err(unavailable());
        }
        session.disable_reconnects();
        values(&session, &namespace, &node, context, maximum).await
    };
    // Keep both futures in one admission. No detached session task can survive a cancelled read.
    let mut io = std::pin::pin!(events.run());
    let result = tokio::select! {
        biased;
        result=exchange=>result,
        status=&mut io=>{
            session.retire_server_session();
            tracing::warn!(?status,"Output readback association ended before the requested values");
            return Err(unavailable());
        },
    };
    // The loop owns the CloseSession confirmation. Its successful return can precede
    // waking the disconnect waiter. Both halves must finish before releasing this client.
    let (closed, _terminal) = tokio::join!(session.disconnect(), &mut io);
    session.retire_server_session();
    closed.map_err(|_| unavailable())?;
    result
}

async fn values(
    session: &Session,
    namespace: &str,
    node: &str,
    context: &Context,
    maximum: usize,
) -> NorthwardResult<Observation> {
    let namespaces = session
        .read_namespace_array(context.deadline())
        .await
        .map_err(|e| {
            tracing::warn!(status=?e.status(),"Output readback could not bind namespaces");
            unavailable()
        })?;
    let index = namespaces.get_index(namespace).ok_or_else(unavailable)?;
    context.check()?;
    let response = Read::new(session)
        .nodes_to_read(vec![
            ReadValueId::new(NodeId::new(index, node), AttributeId::NodeId),
            ReadValueId::new_value(NodeId::new(index, node)),
            ReadValueId::new_value(NodeId::new(index, format!("{node}/SampleMetadata"))),
        ])
        .max_age(0.0)
        .timestamps_to_return(TimestampsToReturn::Both)
        .deadline(context.deadline())
        .send(session.channel())
        .await
        .map_err(|e| {
            tracing::warn!(status=?e.status(),"Output readback value request failed");
            unavailable()
        })?;
    let Some([identity, value, meta]) = response.results.as_deref() else {
        return Err(unavailable());
    };
    if !identity.status.unwrap_or(StatusCode::Good).is_good() {
        return Ok(Observation::Absent);
    }
    let Some(Variant::NodeId(observed)) = &identity.value else {
        return Err(unavailable());
    };
    let Identifier::String(actual) = &observed.identifier else {
        return Ok(Observation::Ambiguous);
    };
    if observed.namespace != index || actual.as_ref().len() > 4096 {
        return Ok(Observation::Ambiguous);
    }
    if !meta.status.unwrap_or(StatusCode::Good).is_good() {
        return Ok(Observation::Absent);
    }
    let Some(Variant::String(text)) = &meta.value else {
        return Ok(Observation::Absent);
    };
    if text.as_ref().len() > maximum.min(32768) {
        return Err(unavailable());
    }
    let metadata = serde_json::from_str(text.as_ref()).map_err(|_| unavailable())?;
    let status = value.status.unwrap_or(StatusCode::Good).bits();
    let source = value
        .source_timestamp
        .as_ref()
        .filter(|v| !v.is_null())
        .map(|v| v.as_chrono().timestamp_millis());
    let server = value
        .server_timestamp
        .as_ref()
        .filter(|v| !v.is_null())
        .map(|v| v.as_chrono().timestamp_millis());
    let value = match value.value.as_ref() {
        Some(Variant::Boolean(v)) => json!(v),
        Some(Variant::SByte(v)) => json!(v),
        Some(Variant::Byte(v)) => json!(v),
        Some(Variant::Int16(v)) => json!(v),
        Some(Variant::UInt16(v)) => json!(v),
        Some(Variant::Int32(v)) => json!(v),
        Some(Variant::UInt32(v)) => json!(v),
        Some(Variant::Int64(v)) => Value::String(v.to_string()),
        Some(Variant::UInt64(v)) => Value::String(v.to_string()),
        Some(Variant::String(v)) if v.as_ref().len() <= maximum => {
            Value::String(v.as_ref().to_owned())
        }
        Some(Variant::ByteString(v)) if v.as_ref().len() <= maximum => {
            Value::String(hex::encode(v.as_ref()))
        }
        Some(Variant::DateTime(v)) => Value::String(v.as_chrono().timestamp_millis().to_string()),
        Some(Variant::Float(v)) if v.is_finite() => json!(v),
        Some(Variant::Double(v)) if v.is_finite() => json!(v),
        _ => return Ok(Observation::Absent),
    };
    Ok(Observation::Node {
        namespace: namespace.to_owned(),
        node: actual.as_ref().to_owned(),
        value,
        status,
        metadata,
        source,
        server,
    })
}
