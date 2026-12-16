//! Same-stack regression for certificate-free OPC UA operation against a controlled live endpoint.
//! The browser's independent control writer uses FreeOpcUa and never runs this write in parallel.

use ng_gateway_runtime::admission::ByteBudget;
use opcua_client::{ClientBuilder, IdentityToken};

use opcua_types::{
    ContextOwned, EndpointDescription, MessageSecurityMode, NodeId, ReadValueId, StatusCode,
    TimestampsToReturn, UserTokenPolicy, Variant, WriteValue,
};
use std::{
    env,
    error::Error,
    io::Error as IoError,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::time::timeout;

#[tokio::test]
#[ignore = "requires a running boot gateway with a scoped OPC UA Server and fixed IEC peer"]
async fn anonymous_none_client_writes_control_only_iec_point() -> Result<(), Box<dyn Error>> {
    let endpoint = env::var("NG_UA_TEST_ENDPOINT")?;
    let namespace_uri = env::var("NG_UA_TEST_NAMESPACE_URI")?;
    let node_path = env::var("NG_UA_TEST_NODE_PATH")?;
    let mode = env::var("NG_UA_TEST_MODE")?;
    let pki = TempDir::new()?;
    let mut client = ClientBuilder::new(pki.path(), {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(ContextOwned::DEFAULT_ALLOCATION_BYTES)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    })
    .application_name("Same-stack anonymous control probe")
    .application_uri("urn:ng:regression:anonymous-control-probe")
    .product_uri("urn:ng:regression:probe")
    .create_sample_keypair(false)
    .trust_server_certs(false)
    .verify_server_certs(true)
    .session_retry_limit(0)
    .client()
    .map_err(|errors| IoError::other(format!("OPC UA client config: {errors:?}")))?;
    let description: EndpointDescription = (
        endpoint.as_str(),
        "None",
        MessageSecurityMode::None,
        UserTokenPolicy::anonymous(),
    )
        .into();
    let (session, event_loop) = timeout(
        Duration::from_secs(10),
        client.connect_to_matching_endpoint(description, IdentityToken::Anonymous),
    )
    .await??;
    let owner = tokio::spawn(event_loop.run());
    let result = async {
        if !timeout(Duration::from_secs(10), session.wait_for_connection()).await? {
            return Err(IoError::other("anonymous OPC UA session did not activate").into());
        }
        timeout(
            Duration::from_secs(10),
            session.read_namespace_array(Instant::now() + Duration::from_secs(10)),
        )
        .await??;
        let namespace_index = session
            .get_namespace_index_from_cache(&namespace_uri)
            .ok_or_else(|| IoError::other("gateway point namespace is absent"))?;
        let node = NodeId::new(namespace_index, node_path);
        match mode.as_str() {
            "write" => {
                let results = timeout(
                    Duration::from_secs(10),
                    session.write(&[WriteValue::value_attr(node, Variant::Boolean(true))]),
                )
                .await?
                .map_err(|status| IoError::other(format!("OPC UA Write service: {status}")))?;
                if results.as_slice() != [StatusCode::Good] {
                    return Err(IoError::other(format!(
                        "IEC enhanced control did not confirm protocol success: {results:?}"
                    ))
                    .into());
                }
                println!("OPC_UA_ANONYMOUS_WRITE=Good");
            }
            "absent" | "present" => {
                let values = timeout(
                    Duration::from_secs(10),
                    session.read(&[ReadValueId::from(node)], TimestampsToReturn::Neither, 0.0),
                )
                .await?
                .map_err(|status| IoError::other(format!("OPC UA Read service: {status}")))?;
                let actual = values.first().and_then(|value| value.status);
                if mode == "absent" && actual != Some(StatusCode::BadNodeIdUnknown) {
                    return Err(IoError::other(format!(
                        "revoked control node remains in the address space: {actual:?}"
                    ))
                    .into());
                }
                if mode == "present" && actual == Some(StatusCode::BadNodeIdUnknown) {
                    return Err(IoError::other("resubscribed control node is absent").into());
                }
                println!("OPC_UA_SCOPE_{}={actual:?}", mode.to_uppercase());
            }
            "read_value" => {
                let values = timeout(
                    Duration::from_secs(10),
                    session.read(&[ReadValueId::from(node)], TimestampsToReturn::Both, 0.0),
                )
                .await?
                .map_err(|status| IoError::other(format!("OPC UA Read service: {status}")))?;
                let data_value = values
                    .first()
                    .ok_or_else(|| IoError::other("OPC UA Read returned empty result"))?;
                if data_value.status != Some(StatusCode::Good) {
                    return Err(IoError::other(format!(
                        "OPC UA Read status was not Good: {:?}",
                        data_value.status
                    ))
                    .into());
                }
                if let Ok(expected_raw) = env::var("NG_UA_TEST_EXPECTED_I64") {
                    let expected: i64 = expected_raw.parse()?;
                    match data_value.value {
                        Some(Variant::Int64(actual)) if actual == expected => {}
                        ref other => {
                            return Err(IoError::other(format!(
                                "OPC UA Read value mismatch: expected Int64({expected}), got {other:?}"
                            ))
                            .into());
                        }
                    }
                }
                println!(
                    "OPC_UA_READ_VALUE={:?}\tstatus={:?}\tsource_ts={:?}\tserver_ts={:?}",
                    data_value.value,
                    data_value.status,
                    data_value.source_timestamp,
                    data_value.server_timestamp
                );
            }
            _ => return Err(IoError::other("unknown OPC UA peer probe mode").into()),
        }
        Ok::<(), Box<dyn Error>>(())
    }
    .await;
    let disconnect = timeout(Duration::from_secs(5), session.disconnect()).await;
    let stopped = timeout(Duration::from_secs(5), owner).await;
    result?;
    disconnect?.map_err(|status| IoError::other(format!("OPC UA disconnect: {status}")))?;
    let status = stopped??;
    if status != StatusCode::Good {
        return Err(IoError::other(format!("OPC UA event owner: {status}")).into());
    }
    Ok(())
}
