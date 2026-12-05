//! Installed ownership of channel preparation and its exact native recheck.

use super::{
    loader::NativeRegistration,
    material_quota::{MaterialQuotaOwner, MaterialWork},
    native_models::{factory_error, RuntimeChannelView},
    NGSouthwardManager,
};
use crate::native_operation::OperationScope;
use ng_gateway_domain::error::{NGError, NGResult};
use ng_gateway_native::{
    factory::FactoryError,
    operation::{NativeObject, NativeOperation, OperationOutcome},
    revocation::RevocationProvider,
    southward_material::{MaterialRequest, MaterialReservationProvider, MaterialServices},
};
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::{ffi::abi::NG_STATUS_OK, southward::preparation::Prepared};
use parking_lot::Mutex;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind},
    str,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time;
use tokio_util::sync::CancellationToken;

/// One complete prepared result remains attached to its issuing driver's model.
#[derive(Clone)]
pub(crate) enum PreparedChannelMaterial {
    Native(Shared<NativeObject>),
    Linked(Prepared),
}

impl NGSouthwardManager {
    pub(super) async fn prepare_native_material(
        &self,
        registration: &NativeRegistration,
        scope: &OperationScope,
        channel: &RuntimeChannelView,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> NGResult<Option<PreparedChannelMaterial>> {
        let channel = channel.raw()?;
        check(deadline, &cancel)?;
        let measured = registration
            .factory
            .southward_preparation_bytes(channel, None)
            .map_err(factory_error)?;
        if measured == 0 {
            return Ok(None);
        }
        let services = self.native_material_services(deadline, MaterialWork::Compile)?;
        let permit = Arc::new(Mutex::new(MaterialQuotaOwner::reserve_bytes(
            &self.runtime.material_quota,
            measured,
        )?));
        let original = &self.allocation_budget;
        let admission = MaterialReservationProvider::new(
            original,
            Arc::clone(&permit) as Arc<dyn Send + Sync>,
        )?;
        let operation = registration
            .factory
            .start_southward_material(
                scope.key()?,
                channel.clone(),
                MaterialRequest::Prepare {
                    admitted_bytes: measured,
                    reservation: admission,
                },
                services,
            )
            .map_err(factory_error)?;
        let reply = receive(operation, deadline, &cancel).await?;
        let material = reply.object.ok_or_else(|| {
            NGError::ConfigurationError(
                "native material preparation returned no immutable resource".into(),
            )
        })?;
        let retained = material.retained_material_bytes().map_err(factory_error)?;
        if retained == 0 || retained > measured {
            return Err(NGError::ConfigurationError(
                "native material exceeds its original reservation".into(),
            ));
        }
        {
            let mut permit = permit.lock();
            *permit = permit.split(retained).ok_or_else(|| {
                NGError::ConfigurationError("native material reservation cannot be retained".into())
            })?;
        }
        check(deadline, &cancel)?;
        Ok(Some(PreparedChannelMaterial::Native(material)))
    }

    pub(super) async fn verify_native_material(
        &self,
        registration: &NativeRegistration,
        scope: &OperationScope,
        channel: &RuntimeChannelView,
        prepared: Shared<NativeObject>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> NGResult<()> {
        check(deadline, &cancel)?;
        let operation = registration
            .factory
            .start_southward_material(
                scope.key()?,
                channel.raw()?.clone(),
                MaterialRequest::Verify { material: prepared },
                self.native_material_services(deadline, MaterialWork::Verify)?,
            )
            .map_err(factory_error)?;
        let reply = receive(operation, deadline, &cancel).await?;
        if reply.object.is_some() {
            return Err(NGError::ConfigurationError(
                "native material verification returned a foreign resource".into(),
            ));
        }
        check(deadline, &cancel)
    }

    fn native_material_services(
        &self,
        deadline: Instant,
        work: MaterialWork,
    ) -> NGResult<MaterialServices> {
        let work_owner = Arc::new(MaterialQuotaOwner::reserve_work(
            &self.runtime.material_quota,
            work,
        )?);
        let original = &self.allocation_budget;
        let revocations = RevocationProvider::new(
            original,
            self.host_runtime.clone(),
            Arc::clone(&self.runtime.revocations),
        )?;
        Ok(MaterialServices {
            revocations: Shared::try_new(original, || revocations)?,
            engineering: Arc::clone(&self.runtime.originals),
            host_runtime: self.host_runtime.clone(),
            deadline,
            work_owner,
        })
    }
}

fn check(deadline: Instant, cancel: &CancellationToken) -> NGResult<()> {
    if cancel.is_cancelled() {
        Err(NGError::ServiceUnavailable)
    } else if Instant::now() >= deadline {
        Err(NGError::Timeout(Duration::ZERO))
    } else {
        Ok(())
    }
}

async fn receive(
    operation: NativeOperation,
    deadline: Instant,
    cancel: &CancellationToken,
) -> NGResult<OperationOutcome> {
    let reply = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(NGError::ServiceUnavailable),
        _ = time::sleep_until(deadline.into()) => return Err(NGError::Timeout(Duration::ZERO)),
        reply = operation.outcome() => reply,
    };
    if reply.detail_admission_failed {
        return Err(IoError::from(StdErrorKind::OutOfMemory).into());
    }
    if reply.status == NG_STATUS_OK {
        return Ok(reply);
    }
    if let Some(reason) = reply
        .detail
        .as_deref()
        .and_then(|bytes| str::from_utf8(bytes).ok())
    {
        return Err(NGError::ConfigurationError(reason.into()));
    }
    Err(factory_error(FactoryError::Status(reply.status)))
}
