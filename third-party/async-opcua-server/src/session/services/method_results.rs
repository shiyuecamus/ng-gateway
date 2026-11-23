//! A finite method response owns result vectors and every transferred field until encoding finishes.

use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    CallMethodResult, CallResponse, DiagnosticBits, DiagnosticInfo, EncodingResult, Error,
    ResponseHeader, StatusCode,
};

use crate::node_manager::utils::result::filter_diagnostic_info;

/// Mutable response assembly cannot exceed its pre-admitted original operation count.
pub(crate) struct MethodResults {
    fields: Decoded<Fields>,
    limit: usize,
    diagnostic_bits: DiagnosticBits,
}

/// Both actual Vec capacities retire before their common original allocation credit.
struct Fields {
    results: Vec<CallMethodResult>,
    diagnostics: Option<Vec<DiagnosticInfo>>,
}

impl MethodResults {
    /// Admit complete output vector capacity before invoking any application method callback.
    pub(crate) fn new(
        budget: &ByteBudget,
        count: usize,
        diagnostic_bits: DiagnosticBits,
    ) -> EncodingResult<Self> {
        let scope = DecodeScope::new(budget);
        let results = scope.vector::<CallMethodResult>(count)?;
        let diagnostics = if diagnostic_bits.is_empty() {
            None
        } else {
            Some(scope.vector::<DiagnosticInfo>(count)?)
        };
        Ok(Self {
            fields: scope.finish(Fields {
                results,
                diagnostics,
            }),
            limit: count,
            diagnostic_bits,
        })
    }

    /// Transfer one original-domain operation without copying any result or diagnostic backing.
    pub(crate) fn push(
        &mut self,
        value: Decoded<(CallMethodResult, Option<DiagnosticInfo>)>,
    ) -> EncodingResult<()> {
        if self.fields.results.len() >= self.limit {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Method response exceeds its original operation count",
            ));
        }
        let bits = self.diagnostic_bits;
        self.fields
            .append(value, |fields, (result, diagnostic)| {
                fields.results.push(result);
                if let Some(diagnostics) = &mut fields.diagnostics {
                    let mut diagnostic = diagnostic.unwrap_or_default();
                    filter_diagnostic_info(bits, &mut diagnostic);
                    diagnostics.push(diagnostic);
                }
            })
            .map_err(|status| {
                Error::new(status, "Cannot transfer method result allocation ownership")
            })
    }

    /// Publish only a complete response; absent diagnostic arrays preserve the request's mask.
    pub(crate) fn finish(self, request_handle: u32) -> EncodingResult<Decoded<CallResponse>> {
        if self.fields.results.len() != self.limit {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Method response did not complete every admitted operation",
            ));
        }
        Ok(self.fields.map(|fields| CallResponse {
            response_header: ResponseHeader::new_good(request_handle),
            results: Some(fields.results),
            diagnostic_infos: fields.diagnostics,
        }))
    }
}

#[cfg(test)]
mod response_owner_contract_tests {
    use super::*;
    use crate::node_manager::MethodCall;
    use opcua_types::{CallMethodRequest, MethodId, ObjectId, UAString, Variant};

    /// Diagnostics and output backing remain admitted through the complete final producer.
    #[test]
    fn method_results_transfer_actual_fields_diagnostics_and_credit_until_final_drop(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(16_384).expect("test quota total"))
                .expect("test budget admission")
        };
        let request_scope = DecodeScope::new(&budget);
        let mut arguments = request_scope.vector::<Variant>(1)?;
        arguments.push(Variant::UInt32(8));
        let request = request_scope.finish(CallMethodRequest {
            object_id: ObjectId::Server.into(),
            method_id: MethodId::ServerGetMonitoredItems.into(),
            input_arguments: Some(arguments),
        });
        let input_credit = budget.used_bytes();
        let bits = DiagnosticBits::OPERATIONAL_LEVEL_ADDITIONAL_INFO;
        let mut call = MethodCall::new(&request, bits, &budget);
        let scope = DecodeScope::new(&budget);
        let mut outputs = scope.vector::<Variant>(1)?;
        outputs.push(Variant::String(UAString::copy_from(
            "guarded output",
            &scope,
        )?));
        call.set_outputs(scope.finish(outputs))?;
        let scope = DecodeScope::new(&budget);
        let mut statuses = scope.vector::<StatusCode>(1)?;
        statuses.push(StatusCode::BadTypeMismatch);
        call.set_argument_error(scope.finish(statuses))?;
        let scope = DecodeScope::new(&budget);
        let diagnostic = DiagnosticInfo {
            additional_info: Some(UAString::copy_from("guarded diagnostic", &scope)?),
            symbolic_id: Some(99),
            ..Default::default()
        };
        call.set_diagnostic_info(scope.finish(diagnostic))?;
        let mut results = MethodResults::new(&budget, 1, bits)?;
        let before = budget.used_bytes();
        results.push(call.into_result()?)?;
        let response = results.finish(17)?;
        assert_eq!(budget.used_bytes(), before);
        assert_eq!(response.response_header.request_handle, 17);
        let values = response.results.as_deref().ok_or_else(|| {
            Error::new(StatusCode::BadInternalError, "Test method results missing")
        })?;
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].status_code, StatusCode::BadInvalidArgument);
        assert_eq!(
            values[0].input_argument_results.as_deref(),
            Some([StatusCode::BadTypeMismatch].as_slice())
        );
        assert_eq!(
            values[0].output_arguments.as_deref(),
            Some([Variant::String(UAString::from("guarded output"))].as_slice())
        );
        let diagnostics = response.diagnostic_infos.as_deref().ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Test method diagnostics missing",
            )
        })?;
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0]
                .additional_info
                .as_ref()
                .map(UAString::as_ref),
            Some("guarded diagnostic")
        );
        assert!(diagnostics[0].symbolic_id.is_none());
        drop(response);
        assert_eq!(budget.used_bytes(), input_credit);
        drop(request);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Complete response capacity is refused before the original domain can retain another owner.
    #[test]
    fn method_result_capacity_refusal_and_incomplete_finish_retire_actual_storage(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let blocker = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadInternalError,
                    "Cannot fill test result budget",
                )
            })?;
        assert!(
            matches!(MethodResults::new(&budget,1,DiagnosticBits::empty()),
            Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(blocker);
        let result = MethodResults::new(&budget, 2, DiagnosticBits::empty())?;
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        assert!(
            matches!(result.finish(1),Err(error) if error.status()==StatusCode::BadInternalError)
        );
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
