use crate::link::reader::LinkModes;
use crate::link::{LinkErrorMode, LinkReadMode};
use crate::master::task::MasterTask;
use crate::master::{MasterChannel, MasterChannelConfig, MasterChannelType};
use crate::udp::layer::UdpFactory;
use crate::util::session::{Enabled, Session};

use crate::app::parse::options::ParseOptions;
use std::net::SocketAddr;
use tracing::Instrument;

/// Spawn one owned UDP master binding without rebinding the socket internally.
/// Explicitly await `OwnedMaster::shutdown` before constructing a replacement.
///
/// **Note**: This function may only be called from within the runtime itself, and panics otherwise.
/// Use Runtime::enter() if required.
pub fn spawn_master_udp(
    local_endpoint: SocketAddr,
    read_mode: LinkReadMode,
    config: MasterChannelConfig,
) -> crate::master::control::OwnedMaster {
    let (tx, rx) = crate::util::channel::request_channel();
    let link_modes = LinkModes {
        error_mode: LinkErrorMode::Discard,
        read_mode,
    };

    let mut session = Session::master(MasterTask::new(
        Enabled::No,
        link_modes,
        ParseOptions::get_static(),
        config,
        rx,
    ));
    let future = async move {
        if session.wait_for_enabled().await.is_ok() {
            if let Ok(mut physical) = UdpFactory::bound(local_endpoint).open().await {
                let _ = session
                    .run(&mut physical)
                    .instrument(
                        tracing::info_span!("dnp3-master-udp", "endpoint" = ?local_endpoint),
                    )
                    .await;
            }
        }
    };

    crate::master::control::OwnedMaster::spawn(
        MasterChannel::new(tx, MasterChannelType::Udp),
        future,
    )
}
