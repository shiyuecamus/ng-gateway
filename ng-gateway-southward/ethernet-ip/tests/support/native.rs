//! Exercise both native control phases without a gateway dispatch fixture.
use rust_ethernet_ip::{
    control::{ControlFailure, PreparedWrite},
    error::EtherNetIpError,
    request::{ControlCompletion, ReadCompletion, RequestOptions},
    scalar::{
        read::{
            types::{ReadTarget, ReadTypes},
            ReadPlan,
        },
        ScalarAddress,
    },
    EipClient, PlcValue,
};

pub async fn execute_native_control(
    client: EipClient,
    tag: &str,
    value: PlcValue,
    options: RequestOptions,
) -> Result<ControlCompletion, ControlFailure> {
    let address = tag.parse().map_err(|error| ControlFailure {
        observed_write_reply: None,
        error,
        stage: rust_ethernet_ip::control::FailureStage::BeforeWriter,
        client: None,
    })?;
    PreparedWrite::new(client, &address, value, options)
        .await?
        .send()
        .await
}

/// Admit and encode one physical fixture batch before entering the native transport.
pub async fn read_physical(
    client: EipClient,
    names: &[&str],
    storage: ReadTypes,
    options: RequestOptions,
) -> rust_ethernet_ip::Result<ReadCompletion> {
    let addresses = names
        .iter()
        .map(|name| name.parse())
        .collect::<rust_ethernet_ip::Result<Vec<ScalarAddress>>>()?;
    let references = addresses
        .iter()
        .map(|address| ReadTarget::new(address, storage))
        .collect::<rust_ethernet_ip::Result<Vec<_>>>()?;
    let mut plan = ReadPlan::new(&references, u16::MAX)?.into_iter();
    let batch = plan
        .next()
        .ok_or_else(|| EtherNetIpError::Protocol("empty native fixture plan".into()))?;
    if plan.next().is_some() {
        return Err(EtherNetIpError::Protocol(
            "fixture requires exactly one admitted batch".into(),
        ));
    }
    client.read_scalar_batch(&batch, options).await
}

/// Explicit synthetic test identity; never a production configuration default.
pub fn controller_contract(
    profile: rust_ethernet_ip::controller::ControllerProfile,
) -> rust_ethernet_ip::Result<rust_ethernet_ip::controller::ControllerContract> {
    rust_ethernet_ip::controller::ControllerContract::new(
        profile,
        rust_ethernet_ip::controller::ControllerIdentity {
            vendor_id: 1,
            device_type: 14,
            product_code: 0x1234,
            revision_major: 32,
            revision_minor: 2,
            serial_number: 0x76543210,
        },
    )
}
