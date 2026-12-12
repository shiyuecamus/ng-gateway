//! Report measurement errors independently of the observed Gateway's lifecycle.

use ng_gateway_core::{
    collector::{self, preparation_observer},
    northward::{actor::fanout_trace, mapped_delivery_observation},
    performance_observer,
    southward::snapshot_observation,
};
use ng_gateway_web::{observation, snapshot_observation as web_snapshot_observation};
use std::{
    env,
    fs::File,
    io::{self, Result as StdResult, Write},
    path::PathBuf,
    sync::mpsc,
    thread::Builder,
    time::Instant,
};

/// Own the measurement result from setup through the Gateway's terminal return.
pub struct ObservationRun {
    destination: Option<PathBuf>,
    setup: StdResult<()>,
}

impl ObservationRun {
    /// Configure optional preparation recording before any collection owner starts.
    pub fn start() -> Option<Self> {
        let enabled = [
            "NG_GATEWAY_OBSERVATION_STATUS",
            "NG_GATEWAY_P01_INGRESS_SAMPLES",
            "NG_GATEWAY_P01_COLLECTION_PREPARE_TSV",
            "NG_PHASE01_NATIVE_ABI_TRACE",
            "NG_PHASE01_FANOUT_ACTOR_TRACE",
            "NG_PHASE01_DIRTY_TRACE",
            "NG_GATEWAY_MAPPING_DELIVERY_TRACE",
            "NG_PHASE01_SNAPSHOT_PUBLICATIONS",
            "NG_PHASE01_SNAPSHOT_READERS",
            "NG_PHASE01_MONITOR_TRACE",
        ]
        .into_iter()
        .any(|name| env::var_os(name).is_some());
        if !enabled {
            return None;
        }
        Some(Self {
            destination: env::var_os("NG_GATEWAY_OBSERVATION_STATUS").map(PathBuf::from),
            setup: preparation_observer::initialize(),
        })
    }

    /// Let optional writes consume only time remaining after product retirement.
    /// A missing terminal sample invalidates the measurement even if a filesystem stalls.
    pub fn finish_before(self, succeeded: bool, deadline: Instant) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        let (finished, result) = mpsc::sync_channel(1);
        let worker = Builder::new()
            .name("measurement-output".into())
            .spawn(move || {
                self.finish(succeeded);
                let _ = finished.send(());
            });
        if let Ok(worker) = worker {
            if result
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_ok()
                && worker.is_finished()
            {
                let _ = worker.join();
            }
        }
    }

    /// Flush completed work and report to the measuring process, preserving the product result.
    pub fn finish(self, gateway_succeeded: bool) {
        let mut complete = report("preparation setup", self.setup);
        if gateway_succeeded {
            for (stage, result) in [
                ("ingress", performance_observer::write_samples()),
                ("collection", collector::write_observations()),
                ("mapped delivery", mapped_delivery_observation::write()),
                ("fan-out", fanout_trace::write()),
                ("snapshot", snapshot_observation::write()),
                ("snapshot readers", web_snapshot_observation::write()),
                ("monitor", observation::write()),
            ] {
                complete &= report(stage, result);
            }
        }
        if let Some(destination) = self.destination {
            let status = match (gateway_succeeded, complete) {
                (_, false) => "measurement_failed",
                (false, true) => "not_flushed",
                (true, true) => "complete",
            };
            report(
                "terminal receipt",
                File::create_new(destination).and_then(|mut output| writeln!(output, "{status}")),
            );
        }
    }
}

fn report(stage: &str, result: StdResult<()>) -> bool {
    if let Err(error) = result {
        // A failed diagnostic transport must preserve the actual Gateway exit as well.
        let _ = writeln!(
            io::stderr().lock(),
            "Gateway observation failed ({stage}): {error}"
        );
        return false;
    }
    true
}

#[cfg(test)]
#[path = "../../tests/unit/observations.rs"]
mod tests;
