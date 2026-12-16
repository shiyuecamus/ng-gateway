//! Actual loopback I/O reaches the original channel counters through the C visitor.

use super::ChannelBoundTransportMeter;
use ng_gateway_common::metrics::NGMetricsHub;
use ng_gateway_native::transport_meter::TransportMeterProvider;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    ffi::{abi::NG_STATUS_INVALID_BUFFER, transport_meter::NativeTransportMeter},
    southward::transport::{stream::MeteredStream, SouthwardTransportMeter},
};
use std::{error::Error as StdError, io::Error as IoError, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    runtime::Builder,
    time::timeout,
};

#[test]
fn native_transport_reports_actual_bytes_to_its_original_channel() -> Result<(), Box<dyn StdError>>
{
    // Keep the current-thread test runtime explicit so every unsafe token in
    // these assertions maps to the reviewed source on every supported host.
    Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let metrics = NGMetricsHub::new()?;
            let original = ByteBudget::try_new(64 * 1024)?;
            let start = original.used_bytes();
            let channel =
                metrics.register_southward_channel_metrics(811, Arc::from("meter-fixture"))?;
            let other =
                metrics.register_southward_channel_metrics(812, Arc::from("meter-fixture"))?;
            let provider = TransportMeterProvider::new(
                &original,
                Arc::new(ChannelBoundTransportMeter::new(Arc::clone(&channel))),
            )?;
            let raw = provider.callbacks();
            // SAFETY: The test keeps this exact scoped callback live through the retain.
            let meter = unsafe { NativeTransportMeter::from_abi(raw) }
                .map_err(|status| format!("transport meter retain status {status}"))?;
            let add = raw.add.ok_or("missing meter callback")?;
            // SAFETY: Both the provider and the retained meter keep this exact original context live.
            assert_eq!(
                // SAFETY: The live meter owns the callback context and the invalid integer is rejected before accounting.
                unsafe { add(raw.owner.context, u32::MAX, 99) },
                NG_STATUS_INVALID_BUFFER
            );
            drop(provider);
            let baseline = channel.snapshot_metrics();
            assert_eq!(baseline.bytes_received, 0);
            assert_eq!(baseline.bytes_sent, 0);
            let exact = (1_u64 << 53) + 19;
            meter.add_bytes_in(exact);
            let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
            let stream = TcpStream::connect(listener.local_addr()?).await?;
            let (mut peer, _) = listener.accept().await?;
            let mut native = MeteredStream::new(stream, Arc::new(meter));
            timeout(Duration::from_secs(2), async {
                native.write_all(b"write").await?;
                let mut observed = [0_u8; 5];
                peer.read_exact(&mut observed).await?;
                assert_eq!(&observed, b"write");
                peer.write_all(b"ack").await?;
                let mut confirmation = [0_u8; 3];
                native.read_exact(&mut confirmation).await?;
                assert_eq!(&confirmation, b"ack");
                Ok::<(), IoError>(())
            })
            .await??;
            let measured = channel.snapshot_metrics();
            assert_eq!(measured.bytes_received, exact + 3);
            assert_eq!(measured.bytes_sent, 5);
            assert_eq!(other.snapshot_metrics().bytes_received, 0);
            assert_eq!(other.snapshot_metrics().bytes_sent, 0);
            assert!(original.used_bytes() > start);
            drop(native);
            assert_eq!(original.used_bytes(), start);
            Ok(())
        })
}
