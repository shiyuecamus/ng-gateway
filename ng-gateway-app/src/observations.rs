//! Flush the registered observation buffers after the owned Gateway runtime has joined.

use std::io;

/// Persist the actual outputs of all enabled Phase-01 observations.
pub fn write() -> io::Result<()> {
    ng_gateway_core::performance_observer::write_samples()?;
    ng_gateway_core::collector::write_observations()?;
    ng_gateway_core::northward::actor::fanout_trace::write()?;
    ng_gateway_core::southward::snapshot_observation::write()?;
    ng_gateway_web::snapshot_observation::write()?;
    ng_gateway_web::observation::write()
}
