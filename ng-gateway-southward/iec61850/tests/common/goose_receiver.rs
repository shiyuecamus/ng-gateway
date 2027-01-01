//! Recording fixtures shared by independent native capture tests.
use anyhow::Result as AnyhowResult;
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    sample::{Freshness, PointSample},
    value::{data_type::DataType, range::NumericBound},
};
use ng_gateway_sdk::{
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    northward::NorthwardData,
    southward::{
        types::{AccessMode, DataPointType, Status},
        RuntimeDevice, RuntimePoint,
    },
    transform::Transform,
};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::Instant,
};

#[derive(Debug)]
pub(super) struct Device;
impl RuntimeDevice for Device {
    fn id(&self) -> i32 {
        10
    }
    fn channel_id(&self) -> i32 {
        1
    }
    fn device_name(&self) -> &str {
        "live-device"
    }
    fn device_type(&self) -> &str {
        "GOOSE fixture"
    }
    fn status(&self) -> Status {
        Status::Enabled
    }
}

#[derive(Debug)]
pub(super) struct Point {
    pub(super) id: i32,
    pub(super) key: String,
    pub(super) transform: Transform,
}
impl RuntimePoint for Point {
    fn id(&self) -> i32 {
        self.id
    }
    fn device_id(&self) -> i32 {
        10
    }
    fn name(&self) -> &str {
        &self.key
    }
    fn key(&self) -> &str {
        &self.key
    }
    fn r#type(&self) -> DataPointType {
        DataPointType::Telemetry
    }
    fn data_type(&self) -> DataType {
        DataType::Boolean
    }
    fn access_mode(&self) -> AccessMode {
        AccessMode::Read
    }
    fn unit(&self) -> Option<&str> {
        None
    }
    fn min_value(&self) -> Option<NumericBound> {
        None
    }
    fn max_value(&self) -> Option<NumericBound> {
        None
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
}

#[derive(Debug, Default)]
pub(super) struct Host {
    samples: Mutex<BTreeMap<i32, PointSample>>,
    retired: AtomicBool,
    /// Native shutdown fault injection; refusal never produces a false retirement receipt.
    pub(super) retirement_refused: AtomicBool,
}
impl Host {
    pub(super) fn samples(&self) -> AnyhowResult<Vec<PointSample>> {
        let data = self
            .samples
            .lock()
            .map_err(|_| anyhow::anyhow!("test host poisoned"))?;
        Ok(data.values().cloned().collect())
    }
}
impl SampleIngress for Host {
    fn retire_generation(&self, generation: IngressGeneration) -> Result<(), IngressError> {
        if self.retirement_refused.load(Ordering::Acquire) {
            return Err(IngressError::RetirementUnconfirmed);
        }
        if generation
            != (IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            })
        {
            return Err(IngressError::ObsoleteGeneration);
        }
        let mut samples = self.samples.lock().map_err(|_| IngressError::Unavailable)?;
        self.retired.store(true, Ordering::Release);
        for sample in samples.values_mut() {
            if matches!(sample.freshness, Freshness::Current | Freshness::Recovering) {
                sample.freshness = Freshness::Stale;
            }
        }
        Ok(())
    }
    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        if self.retired.load(Ordering::Acquire) {
            return Err(IngressError::Inactive);
        }
        Ok(IngressGeneration {
            config_epoch: ConfigEpoch::initial(),
            session_epoch: SessionEpoch::initial(),
        })
    }
    fn accept(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        if generation != self.generation()? {
            return Err(IngressError::ObsoleteGeneration);
        }
        let accepted_samples = data
            .iter()
            .map(|data| match data {
                NorthwardData::Telemetry(data) => data.values.len(),
                _ => 0,
            })
            .sum();
        let mut stored = self.samples.lock().map_err(|_| IngressError::Inactive)?;
        if self.retired.load(Ordering::Acquire) {
            return Err(IngressError::Inactive);
        }
        for envelope in data {
            if let NorthwardData::Telemetry(data) = envelope {
                for sample in &data.values {
                    stored.insert(sample.point_id, sample.clone());
                }
            }
        }
        Ok(IngressReceipt {
            accepted_samples,
            changed_samples: accepted_samples,
        })
    }
    fn accept_before(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let admitted_at = Instant::now();
        if admitted_at >= deadline {
            return Err(IngressError::AdmissionExpired);
        }
        Ok(TimedIngressReceipt {
            receipt: self.accept(generation, data)?,
            admitted_no_later_than: admitted_at,
        })
    }
    fn accept_with_work(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
        _work: &mut IngressWork,
    ) -> Result<TimedIngressReceipt, IngressError> {
        // This observation double has no authoritative Core preparation workspace.
        match deadline {
            Some(deadline) => self.accept_before(generation, data, deadline),
            None => self
                .accept(generation, data)
                .map(|receipt| TimedIngressReceipt {
                    receipt,
                    admitted_no_later_than: Instant::now(),
                }),
        }
    }

    fn accept_patches(
        &self,
        _: IngressGeneration,
        _: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        Err(IngressError::Inactive)
    }
}
