//! Read-mode benchmarks consume returned samples; they do not impersonate host storage.

use ng_gateway_sdk::{
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    northward::NorthwardData,
};

/// Push/subscription acceptance requires a real gateway and is rejected by this read-only harness.
#[derive(Debug)]
pub struct ReadBenchmarkIngress;

impl SampleIngress for ReadBenchmarkIngress {
    fn retire_generation(&self, _: IngressGeneration) -> Result<(), IngressError> {
        // This observation-only fixture has no authoritative withdrawal owner.
        Err(IngressError::RetirementUnconfirmed)
    }

    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        // No generation can authorize storage here: accept always fails explicitly.
        Ok(IngressGeneration {
            config_epoch: 1,
            session_epoch: 1,
        })
    }

    fn accept(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        Err(IngressError::Unavailable)
    }
    fn accept_before(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
        _: std::time::Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        Err(IngressError::Unavailable)
    }
    fn accept_with_work(
        &self,
        generation: ng_gateway_sdk::ingress::IngressGeneration,
        data: &[ng_gateway_sdk::northward::NorthwardData],
        deadline: Option<std::time::Instant>,
        _work: &mut ng_gateway_sdk::ingress::IngressWork,
    ) -> Result<ng_gateway_sdk::ingress::TimedIngressReceipt, ng_gateway_sdk::ingress::IngressError>
    {
        // This observation double has no authoritative Core preparation workspace.
        match deadline {
            Some(deadline) => self.accept_before(generation, data, deadline),
            None => self.accept(generation, data).map(|receipt| {
                ng_gateway_sdk::ingress::TimedIngressReceipt {
                    receipt,
                    admitted_at: std::time::Instant::now(),
                }
            }),
        }
    }

    fn accept_patches(
        &self,
        _: IngressGeneration,
        _: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        Err(IngressError::Unavailable)
    }
}
