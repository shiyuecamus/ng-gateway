//! Native fixture operations use the same public admission/read/write boundaries as production.
use futures::future::BoxFuture;
use rust_ethernet_ip::{
    client::{
        controller::{ControllerPolicy, SymbolicModel},
        operation::{IoAuthority, Operation},
        schema::SchemaLimits,
        selection::{AddressKind, TagSelection},
        write::{WriteCompletion, WriteFailure, WriteLimits, WritePlan},
        ConnectionPolicy, MessagingMode, ReadObservation, ReadTarget,
    },
    EipClient, EtherNetIpStream, PlcValue, Result as RustEthernetIpResult, RoutePath, TagPath,
};
use rust_ethernet_ip_protocol::{
    cip::ControllerIdentity,
    values::{TextEncoding, ValueCodec},
};
use std::{
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
struct Authority {
    request: CancellationToken,
    session: CancellationToken,
}
impl IoAuthority for Authority {
    fn check(&self) -> StdResult<()> {
        if self.request.is_cancelled() || self.session.is_cancelled() {
            Err(StdErrorKind::Interrupted.into())
        } else {
            Ok(())
        }
    }
    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            tokio::select! { biased; _=self.request.cancelled()=>{}, _=self.session.cancelled()=>{} }
        })
    }
}
pub fn operation(
    deadline: Instant,
    request: CancellationToken,
    session: CancellationToken,
    response_bytes: usize,
) -> RustEthernetIpResult<Operation> {
    Operation::new(
        deadline,
        response_bytes,
        Arc::new(Authority { request, session }),
    )
}
pub fn controller_policy(model: SymbolicModel) -> ControllerPolicy {
    ControllerPolicy {
        model,
        identity: ControllerIdentity {
            vendor_id: 1,
            device_type: 14,
            product_code: 0x1234,
            revision_major: 32,
            revision_minor: 2,
            serial_number: 0x76543210,
        },
    }
}
pub async fn connected_stream<S: EtherNetIpStream + 'static>(
    stream: S,
    route: Option<RoutePath>,
    mode: MessagingMode,
    model: SymbolicModel,
    operation: Operation,
) -> RustEthernetIpResult<EipClient> {
    let mut client = EipClient::connect_with_stream_policy(
        stream,
        ConnectionPolicy {
            route,
            messaging_mode: mode,
            value_codec: ValueCodec::new(TextEncoding::Latin1, 65535)?,
            schema_limits: SchemaLimits::default(),
        },
        operation,
    )
    .await?;
    client.admit_controller(controller_policy(model)).await?;
    Ok(client)
}
pub async fn execute_native_control(
    client: EipClient,
    tag: &str,
    value: PlcValue,
    operation: Operation,
) -> Result<WriteCompletion, Box<WriteFailure>> {
    let logical = TagPath::parse(tag).map_err(|error| {
        Box::new(WriteFailure {
            error: error.into(),
            writer_entered: false,
            native_status: None,
            observed_write_reply: None,
            client: None,
        })
    })?;
    let target = TagSelection::try_from((&logical, AddressKind::Atomic)).map_err(|error| {
        Box::new(WriteFailure {
            error,
            writer_entered: false,
            native_status: None,
            observed_write_reply: None,
            client: None,
        })
    })?;
    WritePlan::prepare(
        client,
        &target,
        value,
        operation,
        WriteLimits {
            value_bytes: 65535,
            working_bytes: 1024 * 1024,
        },
    )
    .await?
    .dispatch()
    .await
}
pub async fn read_physical(
    mut client: EipClient,
    names: &[&str],
    storage: &[u16],
    operation: Operation,
) -> RustEthernetIpResult<(EipClient, Vec<ReadObservation>)> {
    client.set_operation(operation)?;
    let targets: Vec<_> = names
        .iter()
        .map(|name| ReadTarget {
            tag_name: name,
            accepted_types: storage,
            value_bytes: 65535,
            text: storage
                .iter()
                .any(|kind| matches!(kind, 0xD0 | 0xDA | 0xCE)),
            binary: false,
        })
        .collect();
    let values = client.read_typed_batch(&targets).await?;
    Ok((client, values))
}
/// A new original operation for fixture connection setup only.
pub fn setup_operation() -> RustEthernetIpResult<Operation> {
    operation(
        Instant::now() + Duration::from_secs(3),
        CancellationToken::new(),
        CancellationToken::new(),
        65535,
    )
}
