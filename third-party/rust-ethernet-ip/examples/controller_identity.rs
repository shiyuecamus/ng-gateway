//! Read only standard controller identity before engineering an explicit pin.
use rust_ethernet_ip::{
    logix::MetadataLimits,
    request::{MessagingMode, RequestOptions},
    scalar::text::ScalarProfile,
    EipClient, RoutePath,
};
use std::{
    env,
    error::Error,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let address = args
        .next()
        .ok_or("Usage: controller_identity IP:PORT directCip|unconnectedSend [backplane-slot]")?;
    let mode = match args.next().as_deref() {
        Some("directCip") => MessagingMode::DirectCip,
        Some("unconnectedSend") => MessagingMode::UnconnectedSend,
        _ => return Err("An explicit messaging mode is required".into()),
    };
    let slot = args.next().map(|value| value.parse::<u8>()).transpose()?;
    if args.next().is_some() || (slot.is_some() && mode == MessagingMode::DirectCip) {
        return Err("Direct CIP cannot carry a route; no extra arguments are accepted".into());
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let options = RequestOptions::new(
        deadline,
        CancellationToken::new(),
        CancellationToken::new(),
        mode,
        65535,
        ScalarProfile::default(),
        MetadataLimits::default(),
    )?;
    let operation = async {
        let mut client = EipClient::connect(&address).await?;
        if let Some(slot) = slot {
            client.set_route_path(RoutePath::new().add_slot(slot));
        }
        client.probe_controller(options).await
    };
    let observed = tokio::time::timeout_at(deadline.into(), operation).await??;
    let identity = observed.identity;
    println!("{{\"vendorId\":{},\"deviceType\":{},\"productCode\":{},\"revisionMajor\":{},\"revisionMinor\":{},\"serialNumber\":{}}}",identity.vendor_id,identity.device_type,identity.product_code,identity.revision_major,identity.revision_minor,identity.serial_number);
    Ok(())
}
