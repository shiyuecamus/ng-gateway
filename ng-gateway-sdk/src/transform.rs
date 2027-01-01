use ng_gateway_models::{control::write::WriteValueError, value::data_type::DataType};
use serde::{Deserialize, Serialize};

/// Logical-layer value transformation rules.
///
/// This type decouples **wire semantics** (how a protocol encodes values on the bus)
/// from **logical semantics** (how the gateway outputs `NGValue` and how API/UI validates).
///
/// # Design goals
/// - **Hot-path friendly**: small POD-like struct, `Copy`, no allocations.
/// - **Explicit**: all fields are optional except `negate`.
/// - **Composable**: drivers decide whether and when to apply it (uplink/downlink).
///
/// # Mathematical definition
/// Given a scalar numeric input \(x\), the forward transform produces \(y\):
/// \[
/// y = x \cdot s + o
/// \]
/// If `negate = true`, then \(y = -y\) after the affine transform.
///
/// The inverse transform for downlink is:
/// \[
/// x = (y - o) / s
/// \]
/// with the same `negate` applied first on \(y\).
#[derive(Debug, Copy, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Transform {
    /// Optional logical data type. When `None`, logical type follows wire type.
    pub transform_data_type: Option<DataType>,
    /// Optional scale factor \(s\). When `None`, defaults to \(1.0\).
    pub transform_scale: Option<f64>,
    /// Optional offset \(o\). When `None`, defaults to \(0.0\).
    pub transform_offset: Option<f64>,
    /// Whether to negate after affine transform.
    #[serde(default)]
    pub transform_negate: bool,
}

/// Exact affine map for integer domains. The coefficients share a positive
/// denominator; evaluation and inversion require a zero remainder.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IntegerTransform {
    slope: i128,
    offset: i128,
    denominator: i128,
}

impl TryFrom<&Transform> for IntegerTransform {
    type Error = WriteValueError;

    fn try_from(transform: &Transform) -> Result<Self, Self::Error> {
        let scale = transform.transform_scale.unwrap_or(1.0);
        let offset = transform.transform_offset.unwrap_or(0.0);
        if !scale.is_finite() || scale == 0.0 || !offset.is_finite() {
            return Err(WriteValueError::InvalidMapping(
                "Integer mapping needs a finite, nonzero scale and finite offset",
            ));
        }
        // Recover the shortest common decimal scale that round-trips each
        // stored coefficient. Never round an input value to fit a target.
        let mut denominator = 1i128;
        for _ in 0..=18 {
            let d = denominator as f64;
            let a = (scale * d).round();
            let b = (offset * d).round();
            if a.abs() >= (1_u64 << 53) as f64 || b.abs() >= (1_u64 << 53) as f64 {
                break;
            }
            if a / d == scale && b / d == offset {
                let sign = if transform.transform_negate { -1 } else { 1 };
                let mut gcd = denominator;
                for coefficient in [a as i128, b as i128] {
                    let mut next = coefficient.abs();
                    while next != 0 {
                        (gcd, next) = (next, gcd % next);
                    }
                }
                return Ok(Self {
                    slope: sign * (a as i128 / gcd),
                    offset: sign * (b as i128 / gcd),
                    denominator: denominator / gcd,
                });
            }
            denominator *= 10;
        }
        Err(WriteValueError::InvalidMapping(
            "Integer mapping exceeds the supported exact decimal coefficient range",
        ))
    }
}

impl IntegerTransform {
    /// Project only exact logical integers.
    pub(crate) fn apply(self, raw: i128) -> Option<i128> {
        let scaled = raw.checked_mul(self.slope)?.checked_add(self.offset)?;
        (scaled % self.denominator == 0).then(|| scaled / self.denominator)
    }

    /// Solve for a unique representable raw integer.
    pub(crate) fn inverse(self, logical: i128) -> Option<i128> {
        let scaled = logical
            .checked_mul(self.denominator)?
            .checked_sub(self.offset)?;
        if scaled.checked_rem(self.slope)? != 0 {
            return None;
        }
        scaled.checked_div(self.slope)
    }
}

impl Transform {
    /// Returns true if this transform is an identity mapping for numeric values.
    ///
    /// Note: `datatype` does not affect numeric mapping itself; it affects boxing
    /// into `NGValue` and validation. Therefore `datatype` is ignored here.
    pub fn is_identity_numeric(&self) -> bool {
        !self.transform_negate && self.transform_scale.is_none() && self.transform_offset.is_none()
    }

    /// Resolve the logical data type given a wire data type.
    pub fn resolve_logical_datatype(&self, wire_dt: DataType) -> DataType {
        self.transform_data_type.unwrap_or(wire_dt)
    }

    /// Apply the forward numeric transform \(y = x*s + o\), then optional negate.
    pub fn apply_f64(&self, x: f64) -> f64 {
        let mut y = x;
        if let Some(s) = self.transform_scale {
            y *= s;
        }
        if let Some(o) = self.transform_offset {
            y += o;
        }
        if self.transform_negate {
            y = -y;
        }
        y
    }

    /// Apply the inverse numeric transform for downlink.
    pub fn inverse_f64(&self, y: f64) -> f64 {
        let mut x = y;
        if self.transform_negate {
            x = -x;
        }
        if let Some(o) = self.transform_offset {
            x -= o;
        }
        let s = self.transform_scale.unwrap_or(1.0);
        x / s
    }
}
