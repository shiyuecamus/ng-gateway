//! An approved Method is a single object-qualified Call, independent of Write.
//! No directory request occurs during configuration or replay.

use super::OpcUaHandle;
use crate::{
    model::{
        codec::{self, bound, Parsed},
        schema::Schema,
        validation, Model,
    },
    node_ref::OpcUaNodeRef,
    types::{OpcUaAction, OpcUaDevice},
};
use ng_gateway_models::control::{
    binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    method::{ActionTarget, Effect, MethodBinding, MethodInput},
    phase::ControlSendPhase,
};
use ng_gateway_sdk::{
    control::{control_diagnostic, ControlContext, ControlOutcome, DIAGNOSTIC_BYTES},
    error::{DriverError, DriverResult},
    ffi::wire,
    southward::{RuntimeAction, RuntimeDevice},
};
use opcua_client::{
    services::method::{CallFailure, PreparedCall},
    Session,
};
use opcua_types::{admission::shared::SharedDecoded, CallMethodRequest, CallMethodResult};
use serde_json::{json, Value};
use std::{collections::HashSet, str::FromStr, sync::atomic::Ordering};
use url::Url;

fn invalid(message: &'static str) -> DriverError {
    DriverError::ValidationError(message.into())
}

fn reference(text: &str) -> DriverResult<OpcUaNodeRef> {
    let node = OpcUaNodeRef::from_str(text)?;
    if text.len() > 4096 || node.to_string() != text {
        return Err(invalid("Method requires a canonical local NodeId"));
    }
    Ok(node)
}

/// Pure admission, shared by preview and runtime conversion.
pub(crate) fn validate(binding: &MethodBinding) -> DriverResult<()> {
    let signature = &binding.signature;
    if signature.server_uri.len() > 2048
        || Url::parse(&signature.server_uri).is_err()
        || !bound::OUTPUT_BYTES.contains(&binding.output_limit)
        || signature.inputs.len() > 256
        || signature.outputs.len() > 256
    {
        return Err(invalid("invalid OPC UA Method server or result limit"));
    }
    for target in [
        &signature.object_id,
        &signature.declaration,
        &signature.method_id,
    ] {
        reference(target)?;
    }
    if signature.object_id == signature.method_id || signature.declaration == signature.method_id {
        return Err(invalid("method and object must be distinct"));
    }
    if let Effect::Nodes { nodes } = &binding.effect {
        let mut distinct = HashSet::new();
        if nodes.is_empty() || nodes.len() > 128 {
            return Err(invalid("declare the affected OPC UA values"));
        }
        for id in nodes {
            if !distinct.insert(reference(id)?) {
                return Err(invalid("duplicate physical effect"));
            }
        }
    }
    validation::check(signature)
}

fn method(action: &dyn RuntimeAction) -> DriverResult<&MethodBinding> {
    let native = action
        .downcast_ref::<OpcUaAction>()
        .ok_or_else(|| invalid("foreign OPC UA method"))?;
    match &native.target {
        ActionTarget::OpcuaMethod(binding) if native.input_parameters.is_empty() => Ok(binding),
        _ => Err(invalid(
            "an OPC UA Write target cannot be called as a Method",
        )),
    }
}

fn arguments<'a>(
    binding: &'a MethodBinding,
    supplied: &[MethodInput],
) -> DriverResult<Vec<Parsed<'a>>> {
    let inputs = &binding.signature.inputs;
    if supplied.len() > inputs.len() || inputs[supplied.len()..].iter().any(|v| !v.optional) {
        return Err(invalid("mismatched Method argument count"));
    }
    let mut args = Vec::with_capacity(supplied.len());
    for (pos, (arg, item)) in inputs.iter().zip(supplied).enumerate() {
        if arg.name != item.key {
            return Err(invalid("method input order changed"));
        }
        let json: Value =
            serde_json::from_str(item.value.get()).map_err(|_| invalid("invalid Method input"))?;
        args.push(
            codec::parse(&binding.signature.types, arg, &json).map_err(|_| {
                DriverError::ValidationError(format!(
                    "invalid OPC UA Method input {} ({})",
                    pos + 1,
                    arg.name
                ))
            })?,
        );
    }
    Ok(args)
}

/// Retain the per-input status array and verify each output against its original position.
fn classify(
    schema: Option<&Schema>,
    binding: &MethodBinding,
    count: usize,
    handle: u32,
    result: &CallMethodResult,
) -> DriverResult<ControlOutcome> {
    let signature = &binding.signature;
    let input_status = result.input_argument_results.as_deref().unwrap_or_default();
    let diagnostics = result
        .input_argument_diagnostic_infos
        .as_deref()
        .unwrap_or_default();
    if (!input_status.is_empty() && input_status.len() != count)
        || (!diagnostics.is_empty() && diagnostics.len() != count)
        || (result.status_code.is_good() && input_status.iter().any(|status| !status.is_good()))
    {
        return Err(invalid("invalid Method per-argument status evidence"));
    }
    let evidence = json!({"service":"Call","requestHandle":handle,"statusCode":result.status_code.bits(),
        "objectId":signature.object_id,"methodId":signature.method_id,
        "inputResults":input_status.iter().map(|status|status.bits()).collect::<Vec<_>>()});
    if result.status_code.is_bad() {
        return Ok(ControlOutcome::ProtocolRejected { evidence });
    }
    let outputs = result.output_arguments.as_deref().unwrap_or_default();
    if !result.status_code.is_good() || outputs.len() != signature.outputs.len() {
        return Err(invalid("inconsistent or uncertain Method result"));
    }
    let limit = binding.output_limit as usize;
    let mut remaining = limit;
    let mut values = Vec::with_capacity(outputs.len());
    for (arg, output) in signature.outputs.iter().zip(outputs) {
        let item = json!({"name":arg.name,"type_id":arg.type_id,"value":codec::output(&signature.types,schema,arg,output,remaining)?});
        let bytes = wire::encoded_len(remaining, &item).map_err(|_| DriverError::DataAdmission)?;
        remaining -= bytes;
        values.push(item);
    }
    let response = json!({"outputs":values});
    wire::encoded_len(limit, &response).map_err(|_| DriverError::DataAdmission)?;
    Ok(ControlOutcome::ProtocolSucceeded {
        evidence,
        response: Some(response),
    })
}

fn completion_bound(binding: &MethodBinding, input_count: usize) -> DriverResult<Value> {
    let sig = &binding.signature;
    let mut bound = json!({"driverCompletion":{"kind":"protocolSucceeded",
        "evidence":{"service":"Call","requestHandle":u32::MAX,"statusCode":u32::MAX,
            "objectId":sig.object_id,"methodId":sig.method_id,"inputResults":vec![u32::MAX;input_count]},
        "reason":"x".repeat(DIAGNOSTIC_BYTES)}});
    bound["driverCompletion"]["response"] = bound::response(binding)?;
    Ok(bound)
}

impl OpcUaHandle {
    /// Resolve exclusion before the host acquires its durable operation slot. Scope comes
    /// from explicit engineering evidence. Unknown footprints cannot default to a device.
    pub(super) fn method_binding(
        &self,
        session: &Session,
        authority_id: PhysicalAuthorityId,
        device: &dyn RuntimeDevice,
        action: &dyn RuntimeAction,
        inputs: &[MethodInput],
    ) -> DriverResult<ControlBinding> {
        let (binding, scope) = self.method_scope(session, authority_id, device, action)?;
        let _scratch = self
            .staging
            .reserve(input_bound(inputs)?)
            .ok_or(DriverError::DataAdmission)?;
        // A separate, pre-registration call must validate the actual arguments
        // before it can grant a binding. Execution validates its own ABI input.
        let _validated = arguments(binding, inputs)?;
        Ok(scope)
    }

    fn method_scope<'a>(
        &self,
        session: &Session,
        authority_id: PhysicalAuthorityId,
        device: &dyn RuntimeDevice,
        action: &'a dyn RuntimeAction,
    ) -> DriverResult<(&'a MethodBinding, ControlBinding)> {
        let device = device
            .downcast_ref::<OpcUaDevice>()
            .ok_or_else(|| invalid("foreign OPC UA device"))?;
        let binding = method(action)?;
        if self.inner.id != device.channel_id
            || action.device_id() != device.id
            || self.inner.config.server_uri.as_deref() != Some(&binding.signature.server_uri)
            || session
                .channel()
                .endpoint_info()
                .endpoint
                .server
                .application_uri
                .as_ref()
                != binding.signature.server_uri
        {
            return Err(invalid(
                "Method does not belong to the active device or server",
            ));
        }
        let namespaces = session.encoding_context().read();
        let mut footprints = match &binding.effect {
            Effect::Authority => vec![ControlFootprint::WholeAuthority],
            Effect::Nodes { nodes } => {
                let mut result = Vec::with_capacity(nodes.len() + 1);
                for node in nodes {
                    let value = reference(node)?;
                    value.resolve(namespaces.namespaces())?;
                    result.push(value.footprint()?);
                }
                let sig = &binding.signature;
                result.push(ControlFootprint::Object {
                    space: "opcua.method".into(),
                    key: serde_json::to_string(&(&sig.server_uri, &sig.object_id, &sig.method_id))
                        .map_err(|_| DriverError::DataAdmission)?,
                });
                result
            }
        };
        footprints.sort_unstable();
        Ok((
            binding,
            ControlBinding {
                authority_id,
                footprints,
                requires_termination: false,
                requires_release: false,
            },
        ))
    }

    pub(super) async fn dispatch_method(
        &self,
        session: SharedDecoded<Session>,
        device: &dyn RuntimeDevice,
        action: &dyn RuntimeAction,
        inputs: &[MethodInput],
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        context.remaining()?;
        let (binding, scope) = self.method_scope(
            &session,
            context.target().binding.authority_id,
            device,
            action,
        )?;
        self.validate_write_session(&session, &scope, &[], &context)?;
        let max = binding.output_limit as usize;
        let _work = context
            .receiving()
            .budget()
            .reserve(
                input_bound(inputs)?
                    .saturating_add(max * 48)
                    .saturating_add(65536),
            )
            .ok_or(DriverError::DataAdmission)?;
        let values = arguments(binding, inputs)?;
        let sig = &binding.signature;
        // Preflight the maximum durable envelope before the first formal service.
        context
            .validate_completion_evidence(completion_bound(binding, inputs.len())?)
            .await?;
        let mut model = Model::new(
            &session,
            context.deadline(),
            context.cancellation().child_token(),
            4096,
            usize::try_from(self.read_chunk_size.load(Ordering::Acquire))
                .unwrap_or(1)
                .clamp(1, 64),
            64,
        )?;
        let (object_id, method_id) = model.verify(sig).await?;
        self.validate_write_session(&session, &scope, &[], &context)?;
        let values = values
            .into_iter()
            .map(|value| value.materialize(model.schema.as_ref()))
            .collect::<DriverResult<Vec<_>>>()?;
        let request = CallMethodRequest {
            object_id,
            method_id,
            input_arguments: (!values.is_empty()).then_some(values),
        };
        let prepared = tokio::select! {
            biased;
            _=context.cancellation().cancelled()=>return Err(DriverError::ServiceUnavailable),
            result=PreparedCall::prepare(&session,model.identity(),vec![request],context.deadline())=>
                result.map_err(|error|DriverError::ValidationError(format!("Method preparation failed before dispatch: {}",error.status())))?,
        };
        let handle = prepared.request_handle();
        let unsent = |reason: String| ControlOutcome::NotSent {
            reason: control_diagnostic(reason),
            evidence: json!({"service":"Call","requestHandle":handle,"nativeSubmission":"preparedNotEnqueued"}),
        };
        let permission = async {
            self.validate_write_session(&session, &scope, &[], &context)?;
            context.before_send(ControlSendPhase::Action).await?;
            self.validate_write_session(&session, &scope, &[], &context)?;
            context.remaining().map(|_| ())
        }
        .await;
        if let Err(error) = permission {
            return Ok(unsent(error.to_string()));
        }
        // After handoff, keep waiting for the correlated outcome even when the HTTP observer leaves.
        let result = prepared.send().await;
        let uncertain = |reason: String| ControlOutcome::Indeterminate {
            reason: control_diagnostic(reason),
            evidence: Some(json!({"service":"Call","requestHandle":handle})),
        };
        Ok(match result {
            Err(CallFailure::NotSubmitted(error)) => unsent(error.status().to_string()),
            Err(CallFailure::Rejected(error)) => ControlOutcome::ProtocolRejected {
                evidence: json!({"service":"Call","requestHandle":handle,"serviceResult":error.status().bits()}),
            },
            Err(CallFailure::Uncertain(error)) => uncertain(format!(
                "OPC UA Call response unavailable: {}",
                error.status()
            )),
            Ok(response) => match response.results.as_deref() {
                Some([item]) => {
                    classify(model.schema.as_ref(), binding, inputs.len(), handle, item)
                        .unwrap_or_else(|error| uncertain(error.to_string()))
                }
                _ => uncertain("incomplete Method result".into()),
            },
        })
    }
}

fn input_bound(inputs: &[MethodInput]) -> DriverResult<usize> {
    inputs.iter().try_fold(4096usize, |sum, argument| {
        sum.checked_add(
            argument
                .value
                .get()
                .len()
                .saturating_mul(48)
                .saturating_add(1024),
        )
        .ok_or(DriverError::DataAdmission)
    })
}

#[cfg(test)]
#[path = "../../../tests/unit/handle/method.rs"]
mod tests;
