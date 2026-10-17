//! Owned native client and runtime configuration shared by private unit tests.
use crate::{
    handle::EthernetIpHandle,
    pool::EipSessionPool,
    test_support::wire::handshake,
    types::{EthernetIpChannel, EthernetIpDevice, EthernetIpPoint},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ingress::PendingIngressBudget,
    southward::{
        model::ConnectionPolicy,
        preparation::{Prepared, Resources},
        types::{AccessMode, CollectionType, DataPointType, DataType, ReportType, Status},
    },
    transform::Transform,
};
use rust_ethernet_ip::EipClient;
use std::{io, sync::Arc};
use tokio::net::{TcpListener, TcpStream};

/// Test host performs the same byte admission before publishing native resources.
pub(crate) fn prepared(channel: &EthernetIpChannel) -> DriverResult<Prepared> {
    let bytes = channel.config.catalog_capacity_bytes()?;
    let count = u32::try_from(bytes)
        .map_err(|_| DriverError::ConfigurationError("fixture quota overflow".into()))?;
    let permit = Arc::new(tokio::sync::Semaphore::new(bytes))
        .try_acquire_many_owned(count)
        .map_err(|_| DriverError::ResourceExhausted {
            resource: "fixture catalog quota".into(),
        })?;
    let resources: Arc<dyn Resources> = Arc::new(crate::material::CatalogCapacity::new(channel)?);
    Ok(Prepared::new(resources, Arc::new(permit)))
}

pub(crate) fn pool(
    clients: Vec<EipClient>,
    cancellation: tokio_util::sync::CancellationToken,
    channel: &EthernetIpChannel,
) -> DriverResult<EipSessionPool> {
    let prepared = prepared(channel)?;
    let permit = crate::material::CatalogCapacity::claim(&prepared, channel)?;
    EipSessionPool::new(clients, cancellation, permit)
}
pub(crate) async fn connected(
    mode: rust_ethernet_ip::request::MessagingMode,
) -> anyhow::Result<(EipClient, TcpStream)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let address = address.to_string();
    let connect = async {
        EipClient::connect(&address)
            .await?
            .qualify_controller(
                crate::test_support::native::controller_contract(
                    rust_ethernet_ip::controller::ControllerProfile::Logix5000,
                )?,
                rust_ethernet_ip::request::RequestOptions::new(
                    std::time::Instant::now() + std::time::Duration::from_secs(3),
                    tokio_util::sync::CancellationToken::new(),
                    tokio_util::sync::CancellationToken::new(),
                    mode,
                    65535,
                    rust_ethernet_ip::scalar::text::ScalarProfile::default(),
                    rust_ethernet_ip::logix::MetadataLimits::default(),
                )?,
            )
            .await
    };
    let accept = async {
        let (mut stream, _) = listener.accept().await?;
        handshake(&mut stream).await?;
        Ok::<_, io::Error>(stream)
    };
    let (client, stream) =
        tokio::try_join!(async { Ok::<_, anyhow::Error>(connect.await?) }, async {
            Ok::<_, anyhow::Error>(accept.await?)
        })?;
    Ok((client, stream))
}

/// One isolated runtime fixture with a single owned native connection.
pub(crate) struct ManagedFixture {
    pub(crate) handle: EthernetIpHandle,
    pub(crate) pool: Arc<EipSessionPool>,
    pub(crate) device: Arc<EthernetIpDevice>,
    pub(crate) point: Arc<EthernetIpPoint>,
}

impl ManagedFixture {
    pub(crate) fn new(client: EipClient) -> anyhow::Result<Self> {
        let handle = EthernetIpHandle::new(
            Arc::new(EthernetIpChannel {
                id: 1,
                name: "drop fixture".into(),
                driver_id: 1,
                collection_type: CollectionType::Collection,
                report_type: ReportType::Always,
                period: Some(1000),
                status: Status::Enabled,
                connection_policy: ConnectionPolicy::default(),
                config: serde_json::from_value(
                    serde_json::json!({"host":"127.0.0.1","controllerProfile":"logix5000","controllerIdentity":{"vendorId":1,"deviceType":14,"productCode":4660,"revisionMajor":32,"revisionMinor":2,"serialNumber":1985229328}}),
                )?,
            }),
            Arc::new(PendingIngressBudget::new(8 * 1024 * 1024)),
        );
        let pool = Arc::new(pool(
            vec![client],
            tokio_util::sync::CancellationToken::new(),
            handle.inner.as_ref(),
        )?);
        handle.attach_pool(Arc::clone(&pool));
        Ok(Self {
            handle,
            pool,
            device: Arc::new(EthernetIpDevice {
                id: 1,
                channel_id: 1,
                device_name: "drop fixture".into(),
                device_type: "fixture".into(),
                status: Status::Enabled,
            }),
            point: Arc::new(EthernetIpPoint {
                id: 1,
                device_id: 1,
                name: "Counter".into(),
                key: "counter".into(),
                r#type: DataPointType::Telemetry,
                data_type: DataType::Int32,
                access_mode: AccessMode::ReadWrite,
                unit: None,
                min_value: None,
                max_value: None,
                transform: Transform::default(),
                target: crate::types::ScalarTarget::try_from((
                    serde_json::json!({"tagName":"Counter","addressKind":crate::types::TagAddressKind::Scalar}),
                    DataType::Int32,
                ))?,
            }),
        })
    }
}
