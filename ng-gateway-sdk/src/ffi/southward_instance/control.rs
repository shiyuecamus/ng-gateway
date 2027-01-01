//! Resolve exact physical control models and execute only under their original host authority.

use super::{view, DriverInstance};
use crate::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Buffer, Shared},
    control::{
        ControlBindingRequest, ControlContext, ControlIdentity, ControlOutcome, ControlTarget,
    },
    error::{DriverError, DriverResult},
    ffi::{
        abi::{
            NgByteSlice, NgControlBindingReceiver, NgControlBindingRequest, NgControlBindingView,
            NgControlOrigin, NgNativeObject, NgOperationHandle, NgOperationRequest,
            NgSouthwardControlRequest, NgSouthwardControlTarget,
            NG_CONTROL_BINDING_DIAGNOSTIC_BYTES, NG_SOUTHWARD_EXECUTE_CONTROL, NG_STATUS_CANCELLED,
            NG_STATUS_CONFIGURATION, NG_STATUS_CONTROL_AUTHORITY_REVOKED, NG_STATUS_CONTROL_STATE,
            NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
            NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED, NG_STATUS_SAMPLE_UNAVAILABLE,
        },
        budget::HostBudget,
        control_progress::NativeControlProgress,
        object::{self, DriverModel},
        operation::{self, AcknowledgementMode, Reply},
        wire,
    },
    southward::{Driver, RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint},
};
use tokio::time;

use ng_gateway_models::{
    control::{
        binding::{ControlFootprint, PhysicalAuthorityId},
        method::{ActionTarget, MethodInput},
    },
    value::NGValue,
};
use std::{
    alloc::Layout,
    io::ErrorKind as StdErrorKind,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, str,
    sync::Arc,
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct ControlInputs {
    device: Arc<dyn RuntimeDevice>,
    invocation: Invocation,
    value_credit: ByteLease,
}

enum Invocation {
    Method {
        action: Arc<dyn RuntimeAction>,
        values: Buffer<MethodInput>,
    },
    Point {
        point: Arc<dyn RuntimePoint>,
        value: NGValue,
    },
    Action {
        action: Arc<dyn RuntimeAction>,
        values: Buffer<(Arc<dyn RuntimeParameter>, NGValue)>,
    },
}

impl ControlInputs {
    /// # Safety
    /// The host lends complete same-image model handles and wire arguments.
    unsafe fn read(
        target: NgSouthwardControlTarget,
        channel_id: i32,
        receiving: &ByteBudget,
    ) -> Result<Self, u32> {
        // SAFETY: The installing host retains the exact original device through the borrow.
        let Some(DriverModel::Device(device)) = (unsafe { object::driver_model(target.device) })
        else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        if device.channel_id() != channel_id {
            return Err(NG_STATUS_CONFIGURATION);
        }
        // SAFETY: The host lends the exact original array and matching target model.
        let (arguments, model) = unsafe {
            (
                view(target.arguments, target.argument_count, receiving.limit())?,
                object::driver_model(target.model).ok_or(NG_STATUS_INVALID_BUFFER)?,
            )
        };
        let mut value_credit = ByteLease::new(receiving.clone());
        let invocation = match model {
            DriverModel::Point(point) if point.device_id() == device.id() => {
                let [argument] = arguments else {
                    return Err(NG_STATUS_INVALID_BUFFER);
                };
                if !argument.key.is_absent() || !argument.typed_value.is_absent() {
                    return Err(NG_STATUS_INVALID_BUFFER);
                }
                // SAFETY: The original caller lends the exact complete value through this read.
                let value = unsafe { argument.value.receive_into(&mut value_credit) }?;
                if !value.validate_datatype(point.wire_data_type()) {
                    return Err(NG_STATUS_CONFIGURATION);
                }
                Invocation::Point {
                    point: Arc::clone(point),
                    value,
                }
            }
            DriverModel::Action(action) if action.device_id() == device.id() => {
                if let ActionTarget::OpcuaMethod(binding) = action.target() {
                    let signature = &binding.signature;
                    if !action.input_parameters().is_empty()
                        || arguments.len() > signature.inputs.len()
                        || signature.inputs[arguments.len()..]
                            .iter()
                            .any(|arg| !arg.optional)
                    {
                        return Err(NG_STATUS_CONFIGURATION);
                    }
                    let mut values = Buffer::try_with_capacity(receiving, arguments.len())
                        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
                    for (input, expected) in arguments.iter().zip(&signature.inputs) {
                        if !input.value.is_absent()
                            || input.key.is_absent()
                            || input.typed_value.is_absent()
                        {
                            return Err(NG_STATUS_INVALID_BUFFER);
                        }
                        // SAFETY: Both exact byte views are borrowed only for this synchronous validation.
                        let (key, data) = unsafe {
                            (
                                view(input.key.data, input.key.len, receiving.limit())?,
                                view(
                                    input.typed_value.data,
                                    input.typed_value.len,
                                    receiving.limit(),
                                )?,
                            )
                        };
                        if key != expected.name.as_bytes() {
                            return Err(NG_STATUS_CONFIGURATION);
                        }
                        if !value_credit.grow(
                            data.len()
                                .saturating_add(key.len())
                                .saturating_add(2 * size_of::<usize>()),
                        ) {
                            return Err(NG_STATUS_RESOURCE_LIMIT);
                        }
                        // Deserializing an Arc<RawValue> temporarily owns the original Box.
                        let _scratch = receiving
                            .reserve(data.len())
                            .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
                        let value =
                            serde_json::from_slice(data).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
                        values
                            .try_push_with(|| MethodInput {
                                key: expected.name.clone(),
                                value,
                            })
                            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
                    }
                    return Ok(Self {
                        device: Arc::clone(device),
                        invocation: Invocation::Method {
                            action: Arc::clone(action),
                            values,
                        },
                        value_credit,
                    });
                }
                if arguments
                    .iter()
                    .any(|argument| !argument.typed_value.is_absent())
                {
                    return Err(NG_STATUS_INVALID_BUFFER);
                }
                let mut inputs = arguments.iter().peekable();
                let mut values = Buffer::try_with_capacity(receiving, arguments.len())
                    .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
                for parameter in action.input_parameters() {
                    let Some(argument) = inputs
                        .peek()
                        .copied()
                        .filter(|argument| !argument.key.is_absent())
                    else {
                        if parameter.required() || parameter.default_value().is_some() {
                            return Err(NG_STATUS_CONFIGURATION);
                        }
                        continue;
                    };
                    // SAFETY: The original key is immutable during the surrounding validation.
                    let key =
                        unsafe { view(argument.key.data, argument.key.len, receiving.limit()) }?;
                    if key != parameter.key().as_bytes() {
                        if parameter.required() || parameter.default_value().is_some() {
                            return Err(NG_STATUS_CONFIGURATION);
                        }
                        continue;
                    }
                    // SAFETY: The complete exact argument value remains borrowed by the caller.
                    let value = unsafe { argument.value.receive_into(&mut value_credit) }?;
                    if !value.validate_datatype(parameter.wire_data_type()) {
                        return Err(NG_STATUS_CONFIGURATION);
                    }
                    let _ = inputs.next();
                    values
                        .try_push_with(|| (Arc::clone(parameter), value))
                        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
                }
                if inputs.next().is_some() {
                    return Err(NG_STATUS_CONFIGURATION);
                }
                Invocation::Action {
                    action: Arc::clone(action),
                    values,
                }
            }
            _ => return Err(NG_STATUS_CONFIGURATION),
        };
        Ok(Self {
            device: Arc::clone(device),
            invocation,
            value_credit,
        })
    }

    fn binding_request(&self) -> ControlBindingRequest<'_> {
        let device = self.device.as_ref();
        match &self.invocation {
            Invocation::Method { action, values } => ControlBindingRequest::Method {
                device,
                action: action.as_ref(),
                arguments: values,
            },
            Invocation::Point { point, value } => ControlBindingRequest::Point {
                device,
                point: point.as_ref(),
                value,
            },
            Invocation::Action { action, values } => ControlBindingRequest::Action {
                device,
                action: action.as_ref(),
                parameters: values,
            },
        }
    }

    async fn execute(
        self,
        driver: &dyn Driver,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let receiving = context.receiving().clone();
        let Self {
            device,
            invocation,
            mut value_credit,
        } = self;
        receiving
            .merge(&mut value_credit)
            .map_err(|_| DriverError::DataAdmission)?;
        match invocation {
            Invocation::Method { action, values } => {
                let arguments = values
                    .transfer(&receiving)
                    .map_err(|_| DriverError::DataAdmission)?;
                driver
                    .invoke_method(device, action, arguments, context)
                    .await
            }
            Invocation::Point { point, value } => {
                driver.write_point(device, point, &value, context).await
            }
            Invocation::Action { action, values } => {
                let values = values
                    .transfer(&receiving)
                    .map_err(|_| DriverError::DataAdmission)?;
                driver.execute_action(device, action, values, context).await
            }
        }
    }
}

/// Compute the original driver's exclusion claims and lend the validated result.
///
/// # Safety
/// The retained driver, same-image models, arguments, original budget and visitor stay live.
pub unsafe extern "C" fn resolve(
    raw: NgNativeObject,
    request: NgControlBindingRequest,
    receiver: NgControlBindingReceiver,
) -> u32 {
    let Some(receive) = receiver.receive else {
        return NG_STATUS_INVALID_BUFFER;
    };
    // SAFETY: The installing host retains its exact instance from the issuing table.
    let Some(instance) = (unsafe { DriverInstance::borrow(raw) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if request.generation != instance.generation || !instance.lifecycle.active() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let resolved = catch_unwind(AssertUnwindSafe(|| {
        let authority = PhysicalAuthorityId::try_from(Uuid::from_bytes(request.authority_id))
            .map_err(|_| NG_STATUS_CONFIGURATION)?;
        let max_footprints =
            usize::try_from(request.max_footprints).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        let max_binding_bytes =
            usize::try_from(request.max_binding_bytes).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        if max_footprints == 0 || max_binding_bytes == 0 {
            return Err(NG_STATUS_CONFIGURATION);
        }
        // SAFETY: The installing host lends the original control receiving domain.
        let receiving = unsafe { HostBudget::from_abi(request.receiving) }
            .map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        let receiving = ByteBudget::from_host(receiving).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        // SAFETY: The host owns all incoming model handles and argument backing through this call.
        let inputs =
            unsafe { ControlInputs::read(request.target, instance.channel_id, &receiving) }?;
        let binding = instance
            .driver
            .resolve_control_binding(authority, inputs.binding_request())
            .map_err(|error| match error {
                DriverError::ConfigurationError(message)
                | DriverError::ValidationError(message) => {
                    if let Some(diagnostic) = receiver.diagnostic.filter(|_| {
                        !message.is_empty() && message.len() <= NG_CONTROL_BINDING_DIAGNOSTIC_BYTES
                    }) {
                        // SAFETY: The host's synchronous receiver borrows only this live message.
                        unsafe {
                            diagnostic(
                                receiver.context,
                                NgByteSlice {
                                    data: message.as_ptr(),
                                    len: message.len() as u64,
                                },
                            )
                        };
                    }
                    NG_STATUS_CONFIGURATION
                }
                DriverError::ResourceExhausted { .. } | DriverError::DataAdmission => {
                    NG_STATUS_RESOURCE_LIMIT
                }
                DriverError::ServiceUnavailable => NG_STATUS_SAMPLE_UNAVAILABLE,
                _ => NG_STATUS_PLUGIN_FAILURE,
            })?;
        if binding.authority_id != authority
            || binding.validate(max_footprints, max_binding_bytes).is_err()
        {
            return Err(NG_STATUS_CONFIGURATION);
        }
        let output_bytes = Layout::array::<ControlFootprint>(binding.footprints.capacity())
            .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?
            .size();
        let output_bytes = binding
            .footprints
            .iter()
            .try_fold(output_bytes, |bytes, claim| match claim {
                ControlFootprint::Object { space, key } => bytes
                    .checked_add(space.capacity())
                    .and_then(|bytes| bytes.checked_add(key.capacity())),
                ControlFootprint::Range { space, .. } => bytes.checked_add(space.capacity()),
                ControlFootprint::WholeAuthority => Some(bytes),
            })
            .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
        let output = receiving
            .reserve(output_bytes)
            .ok_or(NG_STATUS_RESOURCE_LIMIT)?;
        let binding = BackingOwner::new(binding, output);
        let view = NgControlBindingView::borrow(&binding);
        // SAFETY: The visitor may only borrow the exact validated projection during this call.
        Ok(unsafe { receive(receiver.context, view) })
    }));
    match resolved {
        Ok(Ok(code) | Err(code)) => code,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

impl NgControlOrigin {
    /// Lend the exact registered identity for synchronous receiving by the native driver.
    pub fn borrow<Receiving>(context: &ControlContext<Receiving>) -> Self {
        let identity = context.identity();
        let target = context.target();
        let text = |value: &str| NgByteSlice {
            data: value.as_ptr(),
            len: value.len() as u64,
        };
        Self {
            operation_id: *Uuid::from(identity.operation_id).as_bytes(),
            principal: text(&identity.principal),
            scope: text(&identity.scope),
            idempotency_key: text(identity.idempotency_key.as_ref()),
            generation: target.generation.into(),
            channel_id: target.channel_id.into(),
            device_id: target.device_id.into(),
            configuration_revision: target.configuration_revision.into(),
            authority_binding_revision: target.authority_binding_revision.into(),
        }
    }
}

/// Execute one original control and let its protocol return the exact terminal evidence.
///
/// # Safety
/// The original driver, all incoming models, retained host services and output are leased through admission.
pub unsafe extern "C" fn start(
    raw: NgNativeObject,
    request: NgSouthwardControlRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The original caller lends the operation slot exclusively here.
    unsafe { output.write(ptr::null_mut()) };
    let operation = &request.operation;
    if operation.operation != NG_SOUTHWARD_EXECUTE_CONTROL
        || operation.reserved != 0
        || operation.key.id == 0
        || operation.key.generation == 0
        || !operation.input.bytes.is_absent()
        || operation
            .input
            .objects
            .iter()
            .any(|object| !object.is_absent())
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The exact issuing image retains the installed driver through dispatch.
    let Some(instance) = (unsafe { DriverInstance::borrow(raw) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if instance.generation != operation.key.generation || !instance.lifecycle.active() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    if request.origin.channel_id != instance.channel_id
        || request.origin.generation.session_epoch == 0
        || request.progress.generation != request.origin.generation.session_epoch
    {
        return NG_STATUS_CONTROL_STATE;
    }
    let accepted = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The caller retains the exact synchronous input context and all service tables.
        let (operation, inputs, context, maximum) = match unsafe { receive_control(request) } {
            Ok(received) => received,
            Err(code) => return code,
        };
        let installed = instance.clone();
        // SAFETY: The same original host holds both operation contexts through retention.
        unsafe {
            operation::start(
                instance.binding.handle(),
                instance.binding.budget(),
                operation,
                output,
                AcknowledgementMode::Direct,
                move |input, cancel| async move {
                    drop(input);
                    let deadline = context.deadline();
                    let _running = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Reply::status(NG_STATUS_CANCELLED),
                        _ = time::sleep_until(deadline.into()) => return Reply::status(NG_STATUS_EXPIRED),
                        gate = installed.lifecycle.running() => match gate {
                            Some(gate) => gate,
                            None => return Reply::status(NG_STATUS_RESOURCE_RETIRED),
                        },
                    };
                    let token = context.cancellation().clone();
                    let receiving = context.receiving().clone();
                    let work = inputs.execute(&*installed.driver, context);
                    tokio::pin!(work);
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            token.cancel();
                            work.await
                        }
                        result = &mut work => result,
                    };
                    match result {
                        Ok(outcome) => {
                            match wire::bounded_json(receiving.budget(), maximum, &outcome) {
                                Ok(data) => Reply::bytes(NG_STATUS_OK, data),
                                Err(error) if error.kind() == StdErrorKind::OutOfMemory => {
                                    Reply::status(NG_STATUS_RESOURCE_LIMIT)
                                }
                                Err(_) => Reply::status(NG_STATUS_CONTROL_STATE),
                            }
                        }
                        Err(error) => control_failure(error, receiving.budget()),
                    }
                },
            )
        }
    }));
    accepted.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

/// # Safety
/// Every source, original service and model handle remains live through this synchronous receiving.
unsafe fn receive_control(
    request: NgSouthwardControlRequest,
) -> Result<(NgOperationRequest, ControlInputs, ControlContext, usize), u32> {
    // SAFETY: The host lends the original deadline for this one admission.
    let deadline = unsafe { request.deadline.read() }?.ok_or(NG_STATUS_INVALID_BUFFER)?;
    if Instant::now() >= deadline {
        return Err(NG_STATUS_EXPIRED);
    }
    let origin = request.origin;
    let operation_id = Uuid::from_bytes(origin.operation_id)
        .try_into()
        .map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    let maximum =
        usize::try_from(request.max_terminal_bytes).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    let max_footprints =
        usize::try_from(request.max_footprints).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    let max_binding_bytes =
        usize::try_from(request.max_binding_bytes).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    if maximum == 0 {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    // SAFETY: The host publishes its original receiving owner through the initial retain.
    let budget =
        unsafe { HostBudget::from_abi(request.receiving) }.map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    let budget = ByteBudget::from_host(budget).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    let receiving = Shared::try_new(&budget, || DataLease::from(ByteLease::new(budget.clone())))
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    // SAFETY: All borrowed models and decoded authority originated with the exact installing host.
    let (inputs, binding) = unsafe {
        (
            ControlInputs::read(request.target, origin.channel_id, &budget)?,
            request
                .binding
                .receive(max_footprints, max_binding_bytes, &budget)?,
        )
    };
    if inputs.device.id() != origin.device_id {
        return Err(NG_STATUS_CONTROL_STATE);
    }
    // SAFETY: The original host holds each identity string through this complete snapshot.
    let identity = unsafe {
        ControlIdentity {
            operation_id,
            principal: receive_text(origin.principal, &receiving)?,
            scope: receive_text(origin.scope, &receiving)?,
            idempotency_key: receive_text(origin.idempotency_key, &receiving)?
                .try_into()
                .map_err(|_| NG_STATUS_INVALID_BUFFER)?,
        }
    };
    super::reserve_arc::<NativeControlProgress>(&receiving)?;
    // SAFETY: The registered original context remains published while this bridge retains it.
    let progress = unsafe { NativeControlProgress::from_abi(request.progress, &budget) }?;
    let binding = binding
        .transfer(&receiving)
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    let target = ControlTarget {
        channel_id: origin
            .channel_id
            .try_into()
            .map_err(|_| NG_STATUS_INVALID_BUFFER)?,
        device_id: origin
            .device_id
            .try_into()
            .map_err(|_| NG_STATUS_INVALID_BUFFER)?,
        binding,
        authority_binding_revision: origin
            .authority_binding_revision
            .try_into()
            .map_err(|_| NG_STATUS_INVALID_BUFFER)?,
        configuration_revision: origin
            .configuration_revision
            .try_into()
            .map_err(|_| NG_STATUS_INVALID_BUFFER)?,
        generation: origin
            .generation
            .try_into()
            .map_err(|_| NG_STATUS_INVALID_BUFFER)?,
    };
    let context = ControlContext::new(
        identity,
        target,
        deadline,
        CancellationToken::new(),
        Arc::new(progress),
        receiving,
    );
    Ok((
        request.operation,
        inputs,
        context,
        maximum.min(budget.limit()),
    ))
}

/// # Safety
/// The host retains the exact original identity text during this receiving call.
unsafe fn receive_text(raw: NgByteSlice, receiving: &DataLease) -> Result<Arc<str>, u32> {
    // SAFETY: The source view remains live until this synchronous conversion returns.
    let bytes = unsafe { view(raw.data, raw.len, receiving.budget().limit()) }?;
    let text = str::from_utf8(bytes).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    let bytes = Layout::array::<u8>(text.len())
        .and_then(|text| Layout::new::<[usize; 2]>().extend(text))
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?
        .0
        .pad_to_align()
        .size();
    receiving
        .grow(bytes)
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    Ok(Arc::from(text))
}

fn control_failure(error: DriverError, budget: &ByteBudget) -> Reply {
    let code = match &error {
        DriverError::ControlAuthorityRevoked => NG_STATUS_CONTROL_AUTHORITY_REVOKED,
        DriverError::Timeout(_) => NG_STATUS_EXPIRED,
        DriverError::DataAdmission | DriverError::ResourceExhausted { .. } => {
            return Reply::status(NG_STATUS_RESOURCE_LIMIT)
        }
        DriverError::ValidationError(_) | DriverError::ConfigurationError(_) => {
            NG_STATUS_CONFIGURATION
        }
        DriverError::InvalidStateError(_) => NG_STATUS_CONTROL_STATE,
        DriverError::ServiceUnavailable => NG_STATUS_RESOURCE_RETIRED,
        _ => NG_STATUS_PLUGIN_FAILURE,
    };
    Reply::diagnostic(code, budget, format_args!("{error}"))
}
