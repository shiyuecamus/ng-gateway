use tracing::Instrument;

use crate::app::parse::options::ParseOptions;
use crate::app::Listener;
use crate::link::reader::LinkModes;
use crate::master::task::MasterTask;
use crate::master::*;
use crate::serial::{PortState, SerialSettings};
use crate::util::{
    phys::PhysLayer,
    session::{Enabled, Session},
};

/// Spawn one owned serial master session without reopening the port internally.
/// Explicitly await `OwnedMaster::shutdown` before constructing a replacement.
///
/// **Note**: This function may only be called from within the runtime itself, and panics otherwise.
/// Use Runtime::enter() if required.
pub fn spawn_master_serial(
    config: MasterChannelConfig,
    path: &str,
    serial_settings: SerialSettings,
    listener: Box<dyn Listener<PortState>>,
) -> crate::master::control::OwnedMaster {
    let log_path = path.to_owned();
    let (tx, rx) = crate::util::channel::request_channel();
    let task = MasterTask::new(
        Enabled::No,
        LinkModes::serial(),
        ParseOptions::get_static(),
        config,
        rx,
    );
    let mut session = Session::master(task);
    let mut listener = listener;
    let future = async move {
        if session.wait_for_enabled().await.is_ok() {
            if let Ok(serial) = super::open(&log_path, serial_settings) {
                let mut physical = PhysLayer::Serial(serial.into());
                listener.update(PortState::Open).get().await;
                let _ = session
                    .run(&mut physical)
                    .instrument(tracing::info_span!("dnp3-master-serial", "port" = ?log_path))
                    .await;
            }
        }
        listener.update(PortState::Shutdown).get().await;
    };
    crate::master::control::OwnedMaster::spawn(
        MasterChannel::new(tx, MasterChannelType::Stream),
        future,
    )
}
