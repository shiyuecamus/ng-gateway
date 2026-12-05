//! DNP3 supervised session implementation.
//!
//! This session owns the polling loop (integrity + event scans) and publishes the
//! live `AssociationHandle` into `Dnp3Handle` for downlink operations.
//!
//! DNP3 is primarily report-driven via SOE callbacks; polling here ensures periodic
//! integrity and event class scans for robustness.

use super::handle::Dnp3Handle;
use dnp3::{
    app::Variation,
    master::{
        control::OwnedMaster, AssociationHandle, Classes, ReadHeader, ReadOptions, ReadRequest,
    },
};
use ng_gateway_sdk::{
    error::DriverError,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time;

/// DNP3 attempt session.
pub struct Dnp3Session {
    handle: Arc<Dnp3Handle>,
    association: AssociationHandle,
    master: OwnedMaster,
}

impl Dnp3Session {
    pub fn new(
        handle: Arc<Dnp3Handle>,
        association: AssociationHandle,
        master: OwnedMaster,
    ) -> Self {
        Self {
            handle,
            association,
            master,
        }
    }
    fn read_options(&self, ctx: &SessionContext) -> Result<ReadOptions, DriverError> {
        let duration = Duration::from_millis(self.handle.inner.config.response_timeout_ms);
        let deadline = Instant::now().checked_add(duration).ok_or_else(|| {
            DriverError::ConfigurationError("DNP3 native READ deadline overflow".into())
        })?;
        ReadOptions::new(
            deadline,
            ctx.cancel.clone(),
            self.handle.inner.config.max_read_fragments,
            self.handle.inner.config.max_read_bytes,
        )
        .map_err(|error| DriverError::SessionError(error.to_string()))
    }
}

#[async_trait::async_trait]
impl Session for Dnp3Session {
    type Handle = Dnp3Handle;
    type Error = DriverError;

    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, ctx: &SessionContext) -> Result<(), Self::Error> {
        // A small "handshake" step: perform an initial class scan to ensure the association is usable.
        // If this fails, we error out so the supervisor will reconnect.
        let req = ReadRequest::class_scan(Classes::all());
        let options = self.read_options(ctx)?;
        self.association.read(req, options).await.map_err(|error| {
            DriverError::SessionError(format!("DNP3 initial read failed: {error}"))
        })?;

        self.handle.attach_association(self.association.clone());
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error> {
        // Periodic scans.
        let mut interval_integrity = time::interval(Duration::from_millis(
            self.handle.inner.config.integrity_scan_interval_ms,
        ));
        let mut interval_event = time::interval(Duration::from_millis(
            self.handle.inner.config.event_scan_interval_ms,
        ));

        // The init scan established the baseline; start periodic work after
        // one full interval instead of duplicating the initial request.
        interval_integrity.reset();
        interval_event.reset();

        loop {
            tokio::select! {
                biased;
                native = self.master.wait_closed() => {
                    self.handle.detach_association();
                    native.map_err(|error| DriverError::ShutdownIncomplete { reason: format!("DNP3 native owner termination failed: {error}") })?;
                    return Ok(RunOutcome::ReconnectRequested(Arc::from("DNP3 native transport owner ended")));
                }
                _ = ctx.cancel.cancelled() => {
                    self.handle.detach_association();
                    return Ok(RunOutcome::Disconnected);
                }
                _ = interval_integrity.tick() => {
                    let headers = vec![
                        ReadHeader::all_objects(Variation::Group60Var1),
                        ReadHeader::all_objects(Variation::Group60Var2),
                        ReadHeader::all_objects(Variation::Group60Var3),
                        ReadHeader::all_objects(Variation::Group60Var4),
                        ReadHeader::all_objects(Variation::Group110(0)),
                    ];
                    let req = ReadRequest::multiple_headers(&headers);
                    if let Err(e) = self.association.read(req, self.read_options(&ctx)?).await {
                        tracing::warn!(%e, "DNP3 integrity scan failed; retiring the original association");
                        self.handle.detach_association();
                        return Ok(RunOutcome::ReconnectRequested(Arc::from("DNP3 integrity scan failed")));
                    }
                }
                _ = interval_event.tick() => {
                    // Event scan failures mean the association is unhealthy.
                    if let Err(error) = self.association.read(ReadRequest::class_scan(Classes::class123()), self.read_options(&ctx)?).await {
                        tracing::warn!(%error, "DNP3 event scan failed; reconnecting");
                        self.handle.detach_association();
                        return Ok(RunOutcome::ReconnectRequested(Arc::<str>::from("dnp3 event scan failed")));
                    }
                }
            }
        }
    }
    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.handle.detach_association();
        self.master
            .shutdown()
            .await
            .map_err(|error| DriverError::ShutdownIncomplete {
                reason: format!("DNP3 native master did not complete: {error}"),
            })
    }
}
