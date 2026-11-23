//! Method inputs borrow the original guarded request; every newly owned result retains its domain.

use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    CallMethodRequest, CallMethodResult, DiagnosticBits, DiagnosticInfo, EncodingResult, Error,
    NodeId, StatusCode, Variant,
};

/// A method operation borrows input until the original service consumes all results.
/// New output, argument-result and diagnostic allocations have intrinsic original-domain owners.
#[derive(Debug)]
pub struct MethodCall<'request> {
    request: &'request CallMethodRequest,
    diagnostic_bits: DiagnosticBits,
    status: StatusCode,
    argument_results: Option<Decoded<Vec<StatusCode>>>,
    outputs: Decoded<Vec<Variant>>,
    diagnostic_info: Option<Decoded<DiagnosticInfo>>,
}

impl<'request> MethodCall<'request> {
    /// Initialize fixed-size metadata without copying or detaching any original input backing.
    pub(crate) fn new(
        request: &'request CallMethodRequest,
        diagnostic_bits: DiagnosticBits,
        budget: &ByteBudget,
    ) -> Self {
        Self {
            request,
            diagnostic_bits,
            status: StatusCode::BadMethodInvalid,
            argument_results: None,
            outputs: DecodeScope::new(budget).finish(Vec::new()),
            diagnostic_info: None,
        }
    }

    /// Original result domain, also required by user callback output factories.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.outputs.allocation_budget()
    }

    /// Publish exactly one admitted status per supplied argument, preserving old state on refusal.
    pub fn set_argument_error(
        &mut self,
        argument_results: Decoded<Vec<StatusCode>>,
    ) -> EncodingResult<()> {
        if argument_results.len() != self.arguments().len() {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Method argument result count differs from the supplied argument count",
            ));
        }
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            argument_results.allocation_budget(),
            self.allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Method argument results belong to another allocation domain",
            ));
        }
        self.argument_results = Some(argument_results);
        self.status = StatusCode::BadInvalidArgument;
        Ok(())
    }

    /// Set the operation's wire status without changing the separately owned result fields.
    pub fn set_status(&mut self, status: StatusCode) {
        self.status = status;
    }

    /// Move the actual admitted result into this operation without copying variable data.
    pub fn set_outputs(&mut self, outputs: Decoded<Vec<Variant>>) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            outputs.allocation_budget(),
            self.allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Method outputs belong to another allocation domain",
            ));
        }
        self.outputs = outputs;
        Ok(())
    }

    /// Borrow input arguments while their original guarded service request remains live.
    pub fn arguments(&self) -> &[Variant] {
        self.request.input_arguments.as_deref().unwrap_or(&[])
    }

    /// Borrow the method's original logical identity without another variable-key allocation.
    pub fn method_id(&self) -> &NodeId {
        &self.request.method_id
    }

    /// Borrow the owning object's original logical identity.
    pub fn object_id(&self) -> &NodeId {
        &self.request.object_id
    }

    /// The current operation status for native dispatch and response production.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// Requested operation diagnostic projection, unchanged by result ownership.
    pub fn diagnostic_bits(&self) -> DiagnosticBits {
        self.diagnostic_bits
    }

    /// Retain diagnostic backing in the original domain until the actual response consumes it.
    pub fn set_diagnostic_info(
        &mut self,
        diagnostic_info: Decoded<DiagnosticInfo>,
    ) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            diagnostic_info.allocation_budget(),
            self.allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Method diagnostics belong to another allocation domain",
            ));
        }
        self.diagnostic_info = Some(diagnostic_info);
        Ok(())
    }

    /// Transfer every actual result field and its original credit into the final producer owner.
    pub(crate) fn into_result(
        self,
    ) -> EncodingResult<Decoded<(CallMethodResult, Option<DiagnosticInfo>)>> {
        let Self {
            request: _,
            diagnostic_bits: _,
            status,
            argument_results,
            outputs,
            diagnostic_info,
        } = self;
        let mut result = outputs.map(|outputs| CallMethodResult {
            status_code: status,
            input_argument_diagnostic_infos: None,
            input_argument_results: None,
            output_arguments: Some(outputs),
        });
        if let Some(arguments) = argument_results {
            result
                .append(arguments, |result, arguments| {
                    result.input_argument_results = (!arguments.is_empty()).then_some(arguments);
                })
                .map_err(|status| {
                    Error::new(status, "Cannot transfer admitted method argument results")
                })?;
        }
        match diagnostic_info {
            Some(diagnostic) => result
                .merge(diagnostic, |result, diagnostic| (result, Some(diagnostic)))
                .map_err(|status| {
                    Error::new(status, "Cannot transfer admitted method diagnostics")
                }),
            None => Ok(result.map(|result| (result, None))),
        }
    }
}

/// Convenient macro for performing an _implicit_ cast of
/// each argument to the expected method argument type, and returning
/// the arguments as a tuple.
///
/// This macro will produce `Result<(Arg1, Arg2, ...), StatusCode>`.
///
/// The types in the argument list must be enum variants of the `Variant` type.
///
/// # Example
///
/// ```ignore
/// let (arg1, arg2) = load_method_args!(method_call, Int32, String)?;
/// ```
#[macro_export]
macro_rules! load_method_args {
    ($call:expr, $($type:ident),+) => {
        {
            let mut arguments = $call.arguments().iter();
            (move || {
                Ok($(
                    match arguments.next().map(|v| v.convert(VariantTypeId::Scalar(VariantScalarTypeId::$type))) {
                        Some(Variant::$type(val)) => val,
                        _ => return Err(StatusCode::BadInvalidArgument),
                    }
                ),*)
            })()
        }

    };
}

#[cfg(test)]
mod original_owner_contract_tests {
    use super::*;
    use opcua_types::{MethodId, ObjectId, UAString};

    /// Construct an intrinsically guarded input instead of fabricating an empty lease for backing.
    fn input(budget: &ByteBudget) -> EncodingResult<Decoded<CallMethodRequest>> {
        let scope = DecodeScope::new(budget);
        let mut arguments = scope.vector::<Variant>(1)?;
        arguments.push(Variant::UInt32(7));
        Ok(scope.finish(CallMethodRequest {
            object_id: ObjectId::Server.into(),
            method_id: MethodId::ServerGetMonitoredItems.into(),
            input_arguments: Some(arguments),
        }))
    }

    /// The actual string and vector capacity retain original admission through result transfer.
    fn outputs(budget: &ByteBudget, text: &str) -> EncodingResult<Decoded<Vec<Variant>>> {
        let scope = DecodeScope::new(budget);
        let mut values = scope.vector::<Variant>(1)?;
        values.push(Variant::String(UAString::copy_from(text, &scope)?));
        Ok(scope.finish(values))
    }

    /// Rejecting foreign fields leaves every old field and status unchanged and retires rejected backing.
    #[test]
    fn foreign_method_fields_preserve_original_outputs_status_and_allocation_owner(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(16_384).expect("test quota total"))
                .expect("test budget admission")
        };
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(16_384).expect("test quota total"))
                .expect("test budget admission")
        };
        let request = input(&budget)?;
        let input_credit = budget.used_bytes();
        let mut call = MethodCall::new(&request, DiagnosticBits::empty(), &budget);
        call.set_outputs(outputs(&budget, "original method payload")?)?;
        call.set_status(StatusCode::Good);
        let old_credit = budget.used_bytes();
        assert!(
            matches!(call.set_outputs(outputs(&foreign,"foreign payload")?),
            Err(error) if error.status()==StatusCode::BadInvalidArgument)
        );
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let scope = DecodeScope::new(&foreign);
        let mut argument_results = scope.vector::<StatusCode>(1)?;
        argument_results.push(StatusCode::BadTypeMismatch);
        assert!(
            matches!(call.set_argument_error(scope.finish(argument_results)),
            Err(error) if error.status()==StatusCode::BadInvalidArgument)
        );
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let scope = DecodeScope::new(&foreign);
        let diagnostic = DiagnosticInfo {
            additional_info: Some(UAString::copy_from("foreign diagnostic", &scope)?),
            ..Default::default()
        };
        assert!(matches!(call.set_diagnostic_info(scope.finish(diagnostic)),
            Err(error) if error.status()==StatusCode::BadInvalidArgument));
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(budget.used_bytes(), old_credit);
        assert_eq!(call.status(), StatusCode::Good);
        let result = call.into_result()?;
        assert_eq!(
            result.0.output_arguments.as_deref(),
            Some([Variant::String(UAString::from("original method payload"))].as_slice())
        );
        assert!(result.0.input_argument_results.is_none());
        assert!(result.1.is_none());
        assert_eq!(budget.used_bytes(), old_credit);
        drop(result);
        assert_eq!(budget.used_bytes(), input_credit);
        drop(request);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A partial argument error vector cannot change status or replace a previously admitted value.
    #[test]
    fn method_argument_result_shape_refusal_preserves_previous_operation() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(8192).expect("test quota total"))
                .expect("test budget admission")
        };
        let request = input(&budget)?;
        let mut call = MethodCall::new(&request, DiagnosticBits::empty(), &budget);
        call.set_status(StatusCode::Good);
        let before = budget.used_bytes();
        let bad = DecodeScope::new(&budget).finish(Vec::<StatusCode>::new());
        assert!(matches!(call.set_argument_error(bad),
            Err(error) if error.status()==StatusCode::BadInvalidArgument));
        assert_eq!(call.status(), StatusCode::Good);
        assert_eq!(budget.used_bytes(), before);
        drop(call);
        drop(request);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
