use crate::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
    error::{DriverError, DriverResult},
    ingress::scalar::JsonScalar,
    southward::RuntimeParameter,
};
use serde::Serialize;
use serde_json::Value;

use ng_gateway_models::value::{data_type::DataType, NGValue};
use std::{
    alloc::Layout,
    any,
    collections::HashSet,
    fmt::{Arguments, Debug, Display, Formatter, Result as FmtResult},
    io::{Error as IoError, Result as StdResult, Write},
    mem,
    ops::Deref,
    sync::Arc,
};

/// The actual typed parameter vector and its original-domain payload responsibility.
/// Borrowed selection indexes remain count-bound; no private Arc/HashSet layout is charged here.
pub struct ResolvedActionInputs<Credit = ByteLease> {
    /// Actual values retire before their backing receipt on every exit path.
    parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
    /// One receipt follows the vector and all newly decoded variable payloads.
    backing: Credit,
}

impl<Credit> Debug for ResolvedActionInputs<Credit> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("ResolvedActionInputs")
            .field("parameters", &self.parameters.len())
            .finish()
    }
}

impl<Credit> Deref for ResolvedActionInputs<Credit> {
    type Target = [(Arc<dyn RuntimeParameter>, NGValue)];
    fn deref(&self) -> &Self::Target {
        &self.parameters
    }
}

impl<Credit> ResolvedActionInputs<Credit> {
    /// Reuse the paid logical vector after the original codec made its one wire conversion.
    /// New variable allocations cannot be smuggled into this receipt as equal-looking values.
    pub fn apply_wire(mut self, wire: &mut [NGValue]) -> DriverResult<Self> {
        if self.parameters.len() != wire.len()
            || self
                .parameters
                .iter()
                .zip(wire.iter())
                .any(|((_, logical), wire)| !logical.shares_backing(wire))
        {
            return Err(DriverError::DataAdmission);
        }
        for ((_, logical), wire) in self.parameters.iter_mut().zip(wire) {
            mem::swap(logical, wire);
        }
        Ok(self)
    }

    /// Move actual parameters into the native driver's existing receiving context without recharging.
    pub fn transfer(
        self,
        receiving: &impl ActionInputStorage<Credit = Credit>,
    ) -> DriverResult<Vec<(Arc<dyn RuntimeParameter>, NGValue)>> {
        let Self {
            parameters,
            mut backing,
        } = self;
        if receiving.merge(&mut backing).is_err() {
            drop(parameters);
            return Err(DriverError::DataAdmission);
        }
        Ok(parameters)
    }
}

/// Receiving storage that funds a resolved action and its diagnostics.
pub trait ActionInputStorage {
    /// A live staged charge from this receiving domain.
    type Credit;
    /// Text whose original charge remains live while measuring and formatting errors.
    type StagedText: Deref<Target = String>;

    /// Charge the fixed array before allocating it.
    fn reserve(&self, bytes: usize) -> Option<Self::Credit>;
    /// Decode one scalar and retain the exact backing in the staged charge.
    fn receive_scalar(
        &self,
        decoder: JsonScalar<'_>,
        output: &mut Self::Credit,
    ) -> StdResult<Option<NGValue>>;
    /// Admit a diagnostic directly in the final receiving receipt.
    fn format(&self, arguments: Arguments<'_>) -> StdResult<String>;
    /// Admit a temporary diagnostic through its last formatting consumer.
    fn format_staged(&self, arguments: Arguments<'_>) -> StdResult<Self::StagedText>;
    /// Transfer already-live credit into the receiving owner from this domain.
    fn merge(&self, credit: &mut Self::Credit) -> StdResult<()>;
}

impl ActionInputStorage for DataLease {
    type Credit = ByteLease;
    type StagedText = BackingOwner<String, ByteLease>;

    fn reserve(&self, bytes: usize) -> Option<Self::Credit> {
        self.budget().reserve(bytes)
    }

    fn receive_scalar(
        &self,
        decoder: JsonScalar<'_>,
        output: &mut Self::Credit,
    ) -> StdResult<Option<NGValue>> {
        decoder.receive_into(self.budget(), output)
    }

    fn format(&self, arguments: Arguments<'_>) -> StdResult<String> {
        DataLease::format(self, arguments)
    }

    fn format_staged(&self, arguments: Arguments<'_>) -> StdResult<Self::StagedText> {
        self.budget().format(arguments)
    }

    fn merge(&self, credit: &mut Self::Credit) -> StdResult<()> {
        DataLease::merge(self, credit)
    }
}

impl ActionInputStorage for Shared<DataLease> {
    type Credit = ByteLease;
    type StagedText = BackingOwner<String, ByteLease>;

    fn reserve(&self, bytes: usize) -> Option<Self::Credit> {
        (**self).reserve(bytes)
    }

    fn receive_scalar(
        &self,
        decoder: JsonScalar<'_>,
        output: &mut Self::Credit,
    ) -> StdResult<Option<NGValue>> {
        (**self).receive_scalar(decoder, output)
    }

    fn format(&self, arguments: Arguments<'_>) -> StdResult<String> {
        (**self).format(arguments)
    }

    fn format_staged(&self, arguments: Arguments<'_>) -> StdResult<Self::StagedText> {
        (**self).format_staged(arguments)
    }

    fn merge(&self, credit: &mut Self::Credit) -> StdResult<()> {
        (**self).merge(credit)
    }
}

/// Stream the original ordered join without constructing another temporary String.
struct RangeErrors<'a, Text>(&'a [Text]);
impl<Text: Deref<Target = String>> Display for RangeErrors<'_, Text> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        for (index, text) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str("; ")?;
            }
            f.write_str(text.as_str())?;
        }
        Ok(())
    }
}

/// Explicit count and canonical resolved-input byte admission. Defaults consume
/// the same limit as supplied values; no implicit process-wide limit is guessed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionInputLimits {
    max_parameters: usize,
    max_bytes: usize,
}

impl ActionInputLimits {
    /// Admit meaningful limits before retaining parameter/value ownership.
    pub fn new(max_parameters: usize, max_bytes: usize) -> DriverResult<Self> {
        if max_parameters == 0 || max_bytes < 2 {
            return Err(DriverError::ConfigurationError(
                "Action input count and byte limits must be positive and fit an empty object"
                    .into(),
            ));
        }
        Ok(Self {
            max_parameters,
            max_bytes,
        })
    }
}

/// One source selected exactly once from immutable runtime metadata and input.
struct SelectedInput<'a> {
    parameter: &'a Arc<dyn RuntimeParameter>,
    source: &'a Value,
    expected: DataType,
}

/// Borrowed, fully admitted action inputs. No default JSON or native value is
/// copied until all selected keys/values pass the original explicit capacities.
pub struct ActionInputs<'a> {
    selected: Vec<SelectedInput<'a>>,
}

impl<'a> ActionInputs<'a> {
    /// Validate shape/defaults and complete byte/count admission before conversion.
    pub fn new(
        inputs: &'a [Arc<dyn RuntimeParameter>],
        params: Option<&'a Value>,
        limits: ActionInputLimits,
    ) -> DriverResult<Self> {
        let total = inputs.len();
        if total > limits.max_parameters {
            return Err(DriverError::ResourceExhausted {
                resource: "action input parameter count".into(),
            });
        }
        let mut budget = InputBytes {
            used: 2,
            limit: limits.max_bytes,
            exceeded: false,
        };
        let mut keys = HashSet::with_capacity(total);
        for (index, input) in inputs.iter().enumerate() {
            let key = input.key();
            budget.count_text(key)?;
            if !keys.insert(key) {
                return Err(DriverError::ConfigurationError(
                    "Action input keys must be unique".into(),
                ));
            }
            budget.count_json(key)?;
            budget.add(1 + usize::from(index > 0))?;
        }
        let object = params.and_then(Value::as_object);
        let required_keys = inputs
            .iter()
            .filter(|input| input.required())
            .map(|input| input.key())
            .collect::<Vec<_>>();
        if !required_keys.is_empty() {
            if required_keys.len() == 1 {
                if params.is_none() {
                    return Err(DriverError::ValidationError(
                        "Parameters is required for required parameters".into(),
                    ));
                }
            } else if object.is_none() {
                return Err(DriverError::ValidationError(
                    "Parameters must be a JSON object for required parameters".into(),
                ));
            }
        }
        let missing = match object {
            Some(map) => required_keys
                .iter()
                .copied()
                .filter(|key| !map.contains_key(*key))
                .collect::<Vec<_>>(),
            None if total == 1 => inputs
                .first()
                .filter(|input| input.required() && params.is_none())
                .map(|input| vec![input.key()])
                .unwrap_or_default(),
            None => required_keys.clone(),
        };
        if !missing.is_empty() {
            return Err(DriverError::ValidationError(format!(
                "Missing required parameters: {}",
                missing.join(",")
            )));
        }
        let mut selected = Vec::with_capacity(total);
        for parameter in inputs {
            let key = parameter.key();
            let supplied = match object {
                Some(map) => map.get(key),
                None if total == 1 => params,
                None => None,
            };
            let (source, default) = if !parameter.required() {
                match supplied {
                    Some(value) => (value, false),
                    None => (
                        parameter.default_value().ok_or_else(|| {
                            DriverError::ConfigurationError(format!(
                                "Optional parameter '{key}' missing default value"
                            ))
                        })?,
                        true,
                    ),
                }
            } else {
                let source = if total == 1 || required_keys.len() == 1 {
                    object
                        .and_then(|map| map.get(key))
                        .or(params)
                        .ok_or_else(|| {
                            DriverError::ConfigurationError(
                                "Missing parameters for required input".into(),
                            )
                        })?
                } else {
                    object.and_then(|map| map.get(key)).ok_or_else(|| {
                        DriverError::ConfigurationError(format!(
                            "Missing value for required parameter '{key}'"
                        ))
                    })?
                };
                (source, false)
            };
            if source.is_null() {
                return Err(DriverError::ValidationError(format!(
                    "Parameter '{key}'{} is null",
                    if default { " default value" } else { "" }
                )));
            }
            if source.is_array() || source.is_object() {
                return Err(DriverError::ValidationError(format!(
                    "Parameter '{key}'{} must be a JSON scalar",
                    if default { " default value" } else { "" }
                )));
            }
            if let Value::String(text) = source {
                budget.count_text(text)?;
            }
            budget.count_json(source)?;
            selected.push(SelectedInput {
                parameter,
                source,
                expected: parameter.logical_data_type(),
            });
        }
        Ok(Self { selected })
    }

    /// Convert only sources already admitted as a complete stable ordered set.
    pub fn resolve<Storage: ActionInputStorage>(
        self,
        receiving: &Storage,
    ) -> DriverResult<ResolvedActionInputs<Storage::Credit>> {
        let bytes = Layout::array::<(Arc<dyn RuntimeParameter>, NGValue)>(self.selected.len())
            .map_err(|_| DriverError::DataAdmission)?
            .size();
        let mut backing = receiving.reserve(bytes).ok_or(DriverError::DataAdmission)?;
        let mut out = Vec::new();
        out.try_reserve_exact(self.selected.len())
            .map_err(|_| DriverError::DataAdmission)?;
        if out.capacity() != self.selected.len() {
            return Err(DriverError::DataAdmission);
        }
        let mut range_errors = Vec::new();
        for selected in self.selected {
            let param = selected.parameter;
            let key = param.key();
            let expected = selected.expected;
            let ng = receiving
                .receive_scalar(JsonScalar::new(expected, selected.source), &mut backing)
                .map_err(|_| DriverError::DataAdmission)?
                .ok_or_else(|| {
                    let message = receiving.format(format_args!(
                        "Parameter '{key}' type conversion failed (expected {expected:?})"
                    ));
                    match message {
                        Ok(message) => DriverError::ValidationError(message),
                        Err(_) => DriverError::DataAdmission,
                    }
                })?;
            // Numeric range checks (only when declared on the parameter).
            let need_range = param.min_value().is_some() || param.max_value().is_some();
            if need_range {
                if matches!(
                    ng,
                    NGValue::Int64(_) | NGValue::UInt64(_) | NGValue::Int128(_)
                ) {
                    return Err(match receiving.format(format_args!(
                        "Parameter '{key}' cannot use floating-point range bounds with a wide integer"
                    )) { Ok(message) => DriverError::ConfigurationError(message), Err(_) => DriverError::DataAdmission });
                }
                let numeric_value: Option<f64> = match &ng {
                    NGValue::Int8(v) => Some(*v as f64),
                    NGValue::UInt8(v) => Some(*v as f64),
                    NGValue::Int16(v) => Some(*v as f64),
                    NGValue::UInt16(v) => Some(*v as f64),
                    NGValue::Int32(v) => Some(*v as f64),
                    NGValue::UInt32(v) => Some(*v as f64),
                    NGValue::Float32(v) => Some(*v as f64),
                    NGValue::Float64(v) => Some(*v),
                    NGValue::Timestamp(ms) => Some(*ms as f64),
                    _ => None,
                };

                if let Some(v) = numeric_value {
                    if let Some(min) = param.min_value() {
                        if v < min {
                            range_errors.push(
                                receiving
                                    .format_staged(format_args!("{key} < min_value ({min})"))
                                    .map_err(|_| DriverError::DataAdmission)?,
                            );
                        }
                    }
                    if let Some(max) = param.max_value() {
                        if v > max {
                            range_errors.push(
                                receiving
                                    .format_staged(format_args!("{key} > max_value ({max})"))
                                    .map_err(|_| DriverError::DataAdmission)?,
                            );
                        }
                    }
                }
            }

            out.push((Arc::clone(param), ng));
        }
        if range_errors.is_empty() {
            Ok(ResolvedActionInputs {
                parameters: out,
                backing,
            })
        } else {
            Err(
                match receiving.format(format_args!(
                    "Parameter validation failed: {}",
                    RangeErrors(&range_errors)
                )) {
                    Ok(message) => DriverError::ValidationError(message),
                    Err(_) => DriverError::DataAdmission,
                },
            )
        }
    }
}

/// Counting serializer stops before owning normalized values. Raw UTF8 length
/// is a constant-time lower bound that prevents scanning an oversized default.
struct InputBytes {
    used: usize,
    limit: usize,
    exceeded: bool,
}
impl InputBytes {
    fn add(&mut self, bytes: usize) -> DriverResult<()> {
        self.used = self
            .used
            .checked_add(bytes)
            .filter(|next| *next <= self.limit)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "action resolved input bytes".into(),
            })?;
        Ok(())
    }
    fn count_text(&self, text: &str) -> DriverResult<()> {
        if text.len() > self.limit - self.used {
            return Err(DriverError::ResourceExhausted {
                resource: "action resolved input bytes".into(),
            });
        }
        Ok(())
    }
    fn count_json(&mut self, value: &(impl Serialize + ?Sized)) -> DriverResult<()> {
        match serde_json::to_writer(&mut *self, value) {
            Ok(()) => Ok(()),
            Err(_) if self.exceeded => Err(DriverError::ResourceExhausted {
                resource: "action resolved input bytes".into(),
            }),
            Err(error) => Err(DriverError::ValidationError(format!(
                "Cannot encode action input: {error}"
            ))),
        }
    }
}
impl Write for InputBytes {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let Some(next) = self
            .used
            .checked_add(bytes.len())
            .filter(|next| *next <= self.limit)
        else {
            self.exceeded = true;
            return Err(IoError::other("action resolved input byte limit"));
        };
        self.used = next;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

/// Downcast resolved parameters to a concrete protocol parameter type.
pub fn downcast_parameters<P: RuntimeParameter + 'static>(
    params: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
) -> DriverResult<Vec<(Arc<P>, NGValue)>> {
    let mut out: Vec<(Arc<P>, NGValue)> = Vec::with_capacity(params.len());
    for (p, v) in params.into_iter() {
        let key = p.key().to_string();
        let p = p.downcast_arc::<P>().map_err(|_| {
            DriverError::ConfigurationError(format!(
                "Parameter type mismatch for key '{}' (expected {})",
                key,
                any::type_name::<P>()
            ))
        })?;
        out.push((p, v));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        admission::ByteBudget, allocation::Shared, southward::codec::ValueCodec,
        transform::Transform,
    };
    use std::ptr;

    use ng_gateway_models::value::data_type::DataType;
    use serde_json::{json, Value};

    /// One genuine original domain belongs to this pure codec fixture.
    struct InputsFixture {
        receiving: Shared<DataLease>,
    }
    impl InputsFixture {
        fn new() -> DriverResult<Self> {
            let original =
                ByteBudget::try_new(64 * 1024 * 1024).map_err(|_| DriverError::DataAdmission)?;
            let receiving = Shared::try_new(&original, || {
                DataLease::from(ByteLease::new(original.clone()))
            })
            .map_err(|_| DriverError::DataAdmission)?;
            Ok(Self { receiving })
        }
    }

    #[derive(Debug)]
    struct Parameter {
        key: &'static str,
        required: bool,
        default_value: Option<Value>,
        data_type: DataType,
        minimum: Option<f64>,
        maximum: Option<f64>,
        transform: Transform,
    }

    impl Parameter {
        fn new(data_type: DataType, minimum: Option<f64>, maximum: Option<f64>) -> Self {
            Self {
                key: "setpoint",
                required: true,
                default_value: None,
                data_type,
                minimum,
                maximum,
                transform: Transform::default(),
            }
        }
    }

    impl RuntimeParameter for Parameter {
        fn name(&self) -> &str {
            "physical setpoint"
        }
        fn key(&self) -> &str {
            self.key
        }
        fn data_type(&self) -> DataType {
            self.data_type
        }
        fn required(&self) -> bool {
            self.required
        }
        fn default_value(&self) -> Option<&Value> {
            self.default_value.as_ref()
        }
        fn min_value(&self) -> Option<f64> {
            self.minimum
        }
        fn max_value(&self) -> Option<f64> {
            self.maximum
        }
        fn transform(&self) -> &Transform {
            &self.transform
        }
    }

    #[test]
    fn wide_integer_controls_cannot_bypass_bounds_through_f64_rounding() {
        let fixture = InputsFixture::new().expect("original action-input receiving fixture");
        let receiving = &fixture.receiving;
        let boundary = 9_007_199_254_740_992.0;
        for (data_type, value, minimum, maximum) in [
            (
                DataType::UInt64,
                json!((9_007_199_254_740_993_u64).to_string()),
                None,
                Some(boundary),
            ),
            (
                DataType::Int64,
                json!((9_007_199_254_740_993_i64).to_string()),
                None,
                Some(boundary),
            ),
            (
                DataType::Int64,
                json!((-9_007_199_254_740_993_i64).to_string()),
                Some(-boundary),
                None,
            ),
            (
                DataType::UInt64,
                json!((u64::MAX).to_string()),
                None,
                Some(u64::MAX as f64),
            ),
            (
                DataType::Int64,
                json!((i64::MIN).to_string()),
                Some(i64::MIN as f64),
                None,
            ),
            (
                DataType::Int128,
                json!(i128::MAX.to_string()),
                Some(0.0),
                None,
            ),
            // A small current value does not make an imprecise configuration safe.
            (
                DataType::UInt64,
                json!((1_u64).to_string()),
                Some(0.0),
                Some(10.0),
            ),
        ] {
            let parameter: Arc<dyn RuntimeParameter> =
                Arc::new(Parameter::new(data_type, minimum, maximum));
            for params in [value.clone(), json!({"setpoint":value})] {
                let result = ActionInputs::new(
                    &[Arc::clone(&parameter)],
                    Some(&params),
                    ActionInputLimits::new(64, 65536).expect("valid test limits"),
                )
                .and_then(|inputs| inputs.resolve(receiving));
                assert!(
                    matches!(result, Err(DriverError::ConfigurationError(_))),
                    "wide bound accepted for {data_type:?}"
                );
            }
        }
    }

    #[test]
    fn unbounded_wide_values_retain_their_exact_native_integer_value() -> DriverResult<()> {
        let fixture = InputsFixture::new().expect("original action-input receiving fixture");
        let receiving = &fixture.receiving;
        for (data_type, json, expected) in [
            (
                DataType::UInt64,
                json!((u64::MAX).to_string()),
                NGValue::UInt64(u64::MAX),
            ),
            (
                DataType::Int64,
                json!((i64::MIN).to_string()),
                NGValue::Int64(i64::MIN),
            ),
            (
                DataType::Int128,
                json!(i128::MAX.to_string()),
                NGValue::Int128(i128::MAX),
            ),
        ] {
            let parameter: Arc<dyn RuntimeParameter> =
                Arc::new(Parameter::new(data_type, None, None));
            let resolved = ActionInputs::new(
                &[parameter],
                Some(&json),
                ActionInputLimits::new(64, 65536)?,
            )?
            .resolve(receiving)?;
            assert_eq!(resolved.len(), 1);
            assert_eq!(resolved[0].1, expected);
        }
        Ok(())
    }

    #[test]
    fn exactly_representable_bounds_continue_to_enforce_both_endpoints() -> DriverResult<()> {
        let fixture = InputsFixture::new().expect("original action-input receiving fixture");
        let receiving = &fixture.receiving;
        let parameter: Arc<dyn RuntimeParameter> =
            Arc::new(Parameter::new(DataType::Int32, Some(10.0), Some(20.0)));
        for value in [10_i32, 20] {
            let resolved = ActionInputs::new(
                &[Arc::clone(&parameter)],
                Some(&json!({"setpoint":value})),
                ActionInputLimits::new(64, 65536)?,
            )?
            .resolve(receiving)?;
            assert_eq!(resolved[0].1, NGValue::Int32(value));
        }
        for value in [9, 21] {
            assert!(matches!(
                ActionInputs::new(
                    &[Arc::clone(&parameter)],
                    Some(&json!({"setpoint":value})),
                    ActionInputLimits::new(64, 65536)?
                )
                .and_then(|inputs| inputs.resolve(receiving)),
                Err(DriverError::ValidationError(_))
            ));
        }
        Ok(())
    }
    #[test]
    fn resolved_defaults_cannot_materialize_past_the_existing_control_request_admission(
    ) -> DriverResult<()> {
        let mut first = Parameter::new(DataType::String, None, None);
        first.key = "first";
        first.required = false;
        first.default_value = Some(json!("a".repeat(48 * 1024)));
        let mut second = Parameter::new(DataType::String, None, None);
        second.key = "second";
        second.required = false;
        second.default_value = Some(json!("b".repeat(48 * 1024)));
        let inputs: Vec<Arc<dyn RuntimeParameter>> = vec![Arc::new(first), Arc::new(second)];
        let result = ActionInputs::new(&inputs, None, ActionInputLimits::new(2, 65536)?);
        assert!(
            matches!(result, Err(DriverError::ResourceExhausted { .. })),
            "default expansion bypassed original admission"
        );
        Ok(())
    }
    #[test]
    fn default_sources_are_borrowed_once_and_escaped_bytes_are_admitted_exactly() -> DriverResult<()>
    {
        let fixture = InputsFixture::new().expect("original action-input receiving fixture");
        let receiving = &fixture.receiving;
        let mut configured = Parameter::new(DataType::String, None, None);
        configured.required = false;
        configured.default_value = Some(json!("\0"));
        let inputs: Vec<Arc<dyn RuntimeParameter>> = vec![Arc::new(configured)];
        let admitted = ActionInputs::new(&inputs, None, ActionInputLimits::new(1, 21)?)?;
        assert!(ptr::eq(
            admitted.selected[0].source,
            inputs[0].default_value().expect("configured default")
        ));
        assert!(matches!(
            ActionInputs::new(&inputs, None, ActionInputLimits::new(1, 20)?),
            Err(DriverError::ResourceExhausted { .. })
        ));
        let output = admitted.resolve(receiving)?;
        assert_eq!(output[0].1, NGValue::String(Arc::from("\0")));
        Ok(())
    }

    #[test]
    fn unused_large_defaults_are_not_copied_or_charged_and_duplicate_definitions_are_denied(
    ) -> DriverResult<()> {
        let fixture = InputsFixture::new().expect("original action-input receiving fixture");
        let receiving = &fixture.receiving;
        let mut configured = Parameter::new(DataType::String, None, None);
        configured.required = false;
        configured.default_value = Some(json!("x".repeat(1024 * 1024)));
        let input: Arc<dyn RuntimeParameter> = Arc::new(configured);
        let inputs = [Arc::clone(&input)];
        let supplied = json!("ok");
        let output = ActionInputs::new(&inputs, Some(&supplied), ActionInputLimits::new(1, 32)?)?
            .resolve(receiving)?;
        assert_eq!(output[0].1, NGValue::String(Arc::from("ok")));
        assert!(matches!(
            ActionInputs::new(
                &[Arc::clone(&input), input],
                None,
                ActionInputLimits::new(2, 2 * 1024 * 1024)?
            ),
            Err(DriverError::ConfigurationError(_))
        ));
        Ok(())
    }

    #[test]
    fn count_admission_precedes_default_resolution_and_required_errors_remain_specific(
    ) -> DriverResult<()> {
        let inputs: Vec<Arc<dyn RuntimeParameter>> = vec![
            Arc::new(Parameter::new(DataType::Int32, None, None)),
            Arc::new(Parameter::new(DataType::Int32, None, None)),
        ];
        assert!(matches!(
            ActionInputs::new(&inputs, None, ActionInputLimits::new(1, 64)?),
            Err(DriverError::ResourceExhausted { .. })
        ));
        let single = [Arc::clone(&inputs[0])];
        assert!(matches!(
            ActionInputs::new(&single, None, ActionInputLimits::new(1, 64)?),
            Err(DriverError::ValidationError(_))
        ));
        Ok(())
    }
    #[test]
    fn metadata_key_byte_admission_precedes_duplicate_definition_work() -> DriverResult<()> {
        let inputs: Vec<Arc<dyn RuntimeParameter>> = vec![
            Arc::new(Parameter::new(DataType::Int32, None, None)),
            Arc::new(Parameter::new(DataType::Int32, None, None)),
        ];
        assert!(matches!(
            ActionInputs::new(&inputs, None, ActionInputLimits::new(2, 20)?),
            Err(DriverError::ResourceExhausted { .. })
        ));
        Ok(())
    }
    #[test]
    fn received_inputs_refuse_recover_reuse_the_vector_and_reject_unfunded_equal_payloads(
    ) -> DriverResult<()> {
        let fixture = InputsFixture::new()?;
        let receiving = &fixture.receiving;
        let original = receiving.budget();
        let source = json!("z".repeat(4096));
        let parameter: Arc<dyn RuntimeParameter> =
            Arc::new(Parameter::new(DataType::String, None, None));
        let inputs = [parameter];
        let stable = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or(DriverError::DataAdmission)?;
        let prepared =
            ActionInputs::new(&inputs, Some(&source), ActionInputLimits::new(1, 65536)?)?;
        assert!(matches!(
            prepared.resolve(receiving),
            Err(DriverError::DataAdmission)
        ));
        drop(pressure);
        let logical = ActionInputs::new(&inputs, Some(&source), ActionInputLimits::new(1, 65536)?)?
            .resolve(receiving)?;
        let pointer = logical.as_ptr();
        let mut wire = vec![logical[0].1.clone()];
        let ready = logical.apply_wire(&mut wire)?;
        assert_eq!(ready.as_ptr(), pointer);
        drop(wire);
        assert!(original.used_bytes() > stable);
        drop(ready);
        assert_eq!(original.used_bytes(), stable);
        let logical = ActionInputs::new(&inputs, Some(&source), ActionInputLimits::new(1, 65536)?)?
            .resolve(receiving)?;
        let mut foreign = vec![NGValue::String(Arc::from(
            source.as_str().ok_or(DriverError::DataAdmission)?,
        ))];
        assert!(matches!(
            logical.apply_wire(&mut foreign),
            Err(DriverError::DataAdmission)
        ));
        assert_eq!(original.used_bytes(), stable);
        Ok(())
    }

    #[test]
    fn received_inputs_preserve_one_inverse_and_transfer_only_to_the_original_domain(
    ) -> DriverResult<()> {
        let fixture = InputsFixture::new()?;
        let receiving = &fixture.receiving;
        let parameter: Arc<dyn RuntimeParameter> =
            Arc::new(Parameter::new(DataType::Float64, None, None));
        let inputs = [parameter];
        let source = json!(100.0);
        let logical = ActionInputs::new(&inputs, Some(&source), ActionInputLimits::new(1, 65536)?)?
            .resolve(receiving)?;
        let transform = Transform {
            transform_scale: Some(2.0),
            transform_offset: Some(3.0),
            ..Default::default()
        };
        let wire = ValueCodec::logical_to_wire_value(
            &logical[0].1,
            DataType::Float64,
            DataType::Float64,
            &transform,
        )?;
        let mut wire = vec![wire];
        let ready = logical.apply_wire(&mut wire)?;
        assert_eq!(ready[0].1, NGValue::Float64(48.5));
        drop(wire);
        let foreign = InputsFixture::new()?;
        assert!(matches!(
            ready.transfer(&foreign.receiving),
            Err(DriverError::DataAdmission)
        ));
        let ready = ActionInputs::new(&inputs, Some(&source), ActionInputLimits::new(1, 65536)?)?
            .resolve(receiving)?;
        let before = receiving.budget().used_bytes();
        let actual = ready.transfer(receiving)?;
        assert_eq!(receiving.budget().used_bytes(), before);
        assert_eq!(actual[0].1, NGValue::Float64(100.0));
        Ok(())
    }
}
