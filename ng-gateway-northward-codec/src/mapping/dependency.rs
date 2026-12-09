//! Static JMESPath AST dependency extraction for minimal input projection (P06.13).
//!
//! Analyzes compiled [`jmespath::Expression`] ASTs once at activation time to determine:
//! 1. Which top-level roots (`boot_contract`, `event_kind`, `ts_ms`, `app`, `device`, `data`)
//!    are actually referenced by the rule set.
//! 2. Which sample list fields (`values`, `client_attributes`, `shared_attributes`,
//!    `server_attributes`) are referenced, and whether every reference is statically filtered
//!    by `pointKey == <literal>` or `pointId == <literal>`.
//!
//! Any dynamic, wildcard, or whole-root construct (`@`, `ObjectValues`, `Flatten`, `keys()`,
//! `values()`, unguarded index/slice/projection) conservatively falls back to full input
//! materialization so **100% of valid JMESPath semantics are preserved**.

use jmespath::{
    ast::{Ast, Comparator},
    Expression, Variable,
};
use std::collections::BTreeSet;

/// Top-level fields of the canonical `MappingInput` document.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RootFlags(u8);

impl RootFlags {
    /// `boot_contract` field.
    pub const BOOT_CONTRACT: u8 = 1 << 0;
    /// `event_kind` field.
    pub const EVENT_KIND: u8 = 1 << 1;
    /// `ts_ms` field.
    pub const TS_MS: u8 = 1 << 2;
    /// `app` object.
    pub const APP: u8 = 1 << 3;
    /// `device` object.
    pub const DEVICE: u8 = 1 << 4;
    /// `data` tagged payload object.
    pub const DATA: u8 = 1 << 5;
    /// All top-level fields.
    pub const ALL: u8 = Self::BOOT_CONTRACT
        | Self::EVENT_KIND
        | Self::TS_MS
        | Self::APP
        | Self::DEVICE
        | Self::DATA;

    /// Returns `true` when `bit` is required.
    pub const fn contains(self, bit: u8) -> bool {
        self.0 & bit != 0
    }

    fn insert(&mut self, bit: u8) {
        self.0 |= bit;
    }

    fn set_all(&mut self) {
        self.0 = Self::ALL;
    }
}

/// Filter determining which samples of a sample array must be materialized into `jmespath::Variable`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SampleFilter {
    /// This sample list is not referenced by any rule; skip materializing it completely.
    #[default]
    None,
    /// Every reference is statically guarded by equality on `pointKey` or `pointId`.
    Selected {
        /// Exact `pointKey` literals required.
        keys: BTreeSet<String>,
        /// Exact `pointId` literals required.
        ids: BTreeSet<i32>,
    },
    /// At least one rule requires the full sample array (e.g., wildcard, index, `length()`, `@`).
    All,
}

impl SampleFilter {
    /// Returns `true` when sample `(point_id, point_key)` must be included in the input tree.
    pub fn matches(&self, point_id: i32, point_key: &str) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Selected { keys, ids } => ids.contains(&point_id) || keys.contains(point_key),
        }
    }

    /// Returns `true` when at least one sample might be materialized.
    pub fn is_needed(&self) -> bool {
        !matches!(self, Self::None)
    }

    fn union_with(&mut self, other: Self) {
        match (&mut *self, other) {
            (Self::All, _) | (_, Self::None) => {}
            (_, Self::All) => *self = Self::All,
            (Self::None, other) => *self = other,
            (
                Self::Selected { keys, ids },
                Self::Selected {
                    keys: other_keys,
                    ids: other_ids,
                },
            ) => {
                keys.extend(other_keys);
                ids.extend(other_ids);
            }
        }
    }
}

/// Static dependency summary computed across all rules in a [`crate::mapping::CompiledMappedJson`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MappingDependency {
    /// When `true`, materialize the entire input tree conservatively.
    pub needs_all_roots: bool,
    /// Top-level roots referenced when `!needs_all_roots`.
    pub roots: RootFlags,
    /// When `true`, materialize the entire `data` object without field/sample pruning.
    pub needs_all_data: bool,
    /// Filter for `data.Telemetry.values`.
    pub telemetry_values: SampleFilter,
    /// Filter for `data.Attributes.client_attributes`.
    pub client_attributes: SampleFilter,
    /// Filter for `data.Attributes.shared_attributes`.
    pub shared_attributes: SampleFilter,
    /// Filter for `data.Attributes.server_attributes`.
    pub server_attributes: SampleFilter,
    /// Whether `data.Telemetry.metadata` is referenced.
    pub needs_telemetry_metadata: bool,
}

impl MappingDependency {
    /// Analyze every rule AST in a compiled rule set once at activation time.
    pub fn analyze<'a>(expressions: impl Iterator<Item = &'a Expression<'static>>) -> Self {
        let mut dep = Self::default();
        for expr in expressions {
            dep.analyze_root_ast(expr.as_ast());
            if dep.needs_all_roots && dep.needs_all_data {
                break;
            }
        }
        dep
    }

    /// Conservative all-inclusive dependency (matches legacy full materialization).
    pub fn all() -> Self {
        Self {
            needs_all_roots: true,
            roots: RootFlags(RootFlags::ALL),
            needs_all_data: true,
            telemetry_values: SampleFilter::All,
            client_attributes: SampleFilter::All,
            shared_attributes: SampleFilter::All,
            server_attributes: SampleFilter::All,
            needs_telemetry_metadata: true,
        }
    }

    fn mark_all_roots(&mut self) {
        self.needs_all_roots = true;
        self.roots.set_all();
        self.mark_all_data();
    }

    fn mark_all_data(&mut self) {
        self.roots.insert(RootFlags::DATA);
        self.needs_all_data = true;
        self.telemetry_values = SampleFilter::All;
        self.client_attributes = SampleFilter::All;
        self.shared_attributes = SampleFilter::All;
        self.server_attributes = SampleFilter::All;
        self.needs_telemetry_metadata = true;
    }

    fn apply_sample_filter(&mut self, list_name: &str, filter: SampleFilter) {
        match list_name {
            "values" => self.telemetry_values.union_with(filter),
            "client_attributes" => self.client_attributes.union_with(filter),
            "shared_attributes" => self.shared_attributes.union_with(filter),
            "server_attributes" => self.server_attributes.union_with(filter),
            _ => {}
        }
    }

    /// Analyze an AST evaluated directly against the root `MappingInput` object.
    fn analyze_root_ast(&mut self, ast: &Ast) {
        match ast {
            Ast::Literal { .. } => {}
            Ast::Field { name, .. } => {
                self.record_root_field(name, true);
            }
            Ast::Subexpr { lhs, rhs, .. } => {
                // Flatten left/right field chains starting from root to detect `data.Telemetry.values[?...]`.
                let mut chain = Vec::new();
                if let Some(tail) = extract_leading_field_chain(ast, &mut chain) {
                    self.record_root_path(&chain, tail);
                } else {
                    // Check for pipe / subexpr where `lhs` is evaluated against root.
                    self.analyze_root_ast(lhs);
                    // Only if `lhs` yields a sub-object/value, `rhs` evaluates against `lhs`'s output,
                    // EXCEPT `Subexpr` on a `Field` is handled by `extract_leading_field_chain` above.
                    // Conservatively check if `lhs` could return root (e.g. Identity or pipe from Identity).
                    if ast_may_return_root(lhs) {
                        self.analyze_root_ast(rhs);
                    }
                }
            }
            Ast::Projection { lhs, rhs, .. } => {
                let mut chain = Vec::new();
                if extract_pure_field_chain(lhs, &mut chain) && !chain.is_empty() {
                    self.record_root_path(&chain, Some(ast));
                } else {
                    self.analyze_root_ast(lhs);
                    if ast_may_return_root(lhs) {
                        self.analyze_root_ast(rhs);
                    }
                }
            }
            Ast::Comparison { lhs, rhs, .. }
            | Ast::And { lhs, rhs, .. }
            | Ast::Or { lhs, rhs, .. } => {
                self.analyze_root_ast(lhs);
                self.analyze_root_ast(rhs);
            }
            Ast::Condition {
                predicate, then, ..
            } => {
                self.analyze_root_ast(predicate);
                self.analyze_root_ast(then);
            }
            Ast::Not { node, .. } | Ast::Expref { ast: node, .. } => {
                self.analyze_root_ast(node);
            }
            Ast::MultiList { elements, .. } => {
                for elem in elements {
                    self.analyze_root_ast(elem);
                }
            }
            Ast::MultiHash { elements, .. } => {
                for pair in elements {
                    self.analyze_root_ast(&pair.value);
                }
            }
            Ast::Function { name, args, .. } => {
                if matches!(name.as_str(), "keys" | "values" | "length" | "to_string")
                    && args.iter().any(|arg| matches!(arg, Ast::Identity { .. }))
                {
                    self.mark_all_roots();
                } else {
                    for arg in args {
                        self.analyze_root_ast(arg);
                    }
                }
            }
            Ast::Identity { .. }
            | Ast::ObjectValues { .. }
            | Ast::Flatten { .. }
            | Ast::Index { .. }
            | Ast::Slice { .. } => {
                self.mark_all_roots();
            }
        }
    }

    fn record_root_field(&mut self, name: &str, whole_field_consumed: bool) {
        match name {
            "boot_contract" => self.roots.insert(RootFlags::BOOT_CONTRACT),
            "event_kind" => self.roots.insert(RootFlags::EVENT_KIND),
            "ts_ms" => self.roots.insert(RootFlags::TS_MS),
            "app" => self.roots.insert(RootFlags::APP),
            "device" => self.roots.insert(RootFlags::DEVICE),
            "data" => {
                self.roots.insert(RootFlags::DATA);
                if whole_field_consumed {
                    self.mark_all_data();
                }
            }
            _ => {}
        }
    }

    fn record_root_path(&mut self, chain: &[&str], tail: Option<&Ast>) {
        let Some(&first) = chain.first() else {
            self.mark_all_roots();
            return;
        };
        if first != "data" {
            self.record_root_field(first, true);
            return;
        }
        self.roots.insert(RootFlags::DATA);
        let Some(&variant) = chain.get(1) else {
            // `data` alone or `data.*` / `data[...]`
            self.mark_all_data();
            return;
        };
        match variant {
            "Telemetry" => {
                let Some(&field) = chain.get(2) else {
                    self.mark_all_data();
                    return;
                };
                match field {
                    "values" => {
                        let filter = extract_projection_filter(tail);
                        self.apply_sample_filter("values", filter);
                    }
                    "metadata" => {
                        self.needs_telemetry_metadata = true;
                    }
                    "device_id" | "device_name" | "timestamp" => {}
                    _ => {
                        // Unknown field under Telemetry: harmless (evaluates to null).
                    }
                }
            }
            "Attributes" => {
                let Some(&field) = chain.get(2) else {
                    self.mark_all_data();
                    return;
                };
                match field {
                    "client_attributes" | "shared_attributes" | "server_attributes" => {
                        let filter = extract_projection_filter(tail);
                        self.apply_sample_filter(field, filter);
                    }
                    "device_id" | "device_name" | "timestamp" => {}
                    _ => {}
                }
            }
            "DeviceConnected" | "DeviceDisconnected" => {
                // Tiny 3-field struct; always cheap to materialize when `DATA` is set.
            }
            "Alarm" | "RpcResponse" | "WritePointResponse" => {
                self.mark_all_data();
            }
            _ => {
                // Unknown variant name evaluates to null; no extra fields needed.
            }
        }
    }
}

/// Extract a pure leading `Field` chain (`a.b.c`) from an AST, returning any trailing
/// non-field continuation (`Projection`, `Index`, `ObjectValues`, etc.) applied to the last field.
fn extract_leading_field_chain<'a>(
    ast: &'a Ast,
    out: &mut Vec<&'a str>,
) -> Option<Option<&'a Ast>> {
    match ast {
        Ast::Field { name, .. } => {
            out.push(name.as_str());
            Some(None)
        }
        Ast::Subexpr { lhs, rhs, .. } => {
            let lhs_tail = extract_leading_field_chain(lhs, out)?;
            if lhs_tail.is_some() {
                // A projection/index already happened on LHS (e.g., `data.Telemetry.values[?...] | [0]`).
                return Some(lhs_tail);
            }
            extract_leading_field_chain(rhs, out).or(Some(Some(rhs.as_ref())))
        }
        Ast::Projection { lhs, .. } => {
            let lhs_tail = extract_leading_field_chain(lhs, out)?;
            if lhs_tail.is_some() {
                return Some(lhs_tail);
            }
            Some(Some(ast))
        }
        _ => None,
    }
}

fn extract_pure_field_chain<'a>(ast: &'a Ast, out: &mut Vec<&'a str>) -> bool {
    match ast {
        Ast::Field { name, .. } => {
            out.push(name.as_str());
            true
        }
        Ast::Subexpr { lhs, rhs, .. } => {
            extract_pure_field_chain(lhs, out) && extract_pure_field_chain(rhs, out)
        }
        _ => false,
    }
}

fn ast_may_return_root(ast: &Ast) -> bool {
    matches!(ast, Ast::Identity { .. })
        || matches!(ast, Ast::Subexpr { lhs, rhs, .. } if ast_may_return_root(lhs) && ast_may_return_root(rhs))
}

/// If `tail` is a filter projection (`[?<predicate>]...`), extract a static key/id filter.
/// Otherwise conservatively return [`SampleFilter::All`].
fn extract_projection_filter(tail: Option<&Ast>) -> SampleFilter {
    let Some(Ast::Projection { rhs, .. }) = tail else {
        return SampleFilter::All;
    };
    let Ast::Condition { predicate, .. } = rhs.as_ref() else {
        return SampleFilter::All;
    };
    extract_predicate_filter(predicate).unwrap_or(SampleFilter::All)
}

/// Extract a sound upper-bound filter from a JMESPath filter predicate.
///
/// - `pointKey == 'k'` -> `Selected { keys: {"k"} }`
/// - `pointId == 42` -> `Selected { ids: {42} }`
/// - `A && B` -> if either `A` or `B` yields a `Selected` filter, that filter is a sound superset!
/// - `A || B` -> ONLY if BOTH `A` and `B` yield `Selected` filters, return their union!
/// - Anything else -> `None` (caller falls back to `SampleFilter::All`).
fn extract_predicate_filter(predicate: &Ast) -> Option<SampleFilter> {
    match predicate {
        Ast::Comparison {
            comparator: Comparator::Equal,
            lhs,
            rhs,
            ..
        } => match_key_or_id_eq(lhs, rhs).or_else(|| match_key_or_id_eq(rhs, lhs)),
        Ast::And { lhs, rhs, .. } => {
            // For `A && B`, any matching element MUST satisfy A and MUST satisfy B, so either
            // side's selective filter is a strictly sound superset of matching elements!
            extract_predicate_filter(lhs).or_else(|| extract_predicate_filter(rhs))
        }
        Ast::Or { lhs, rhs, .. } => {
            let mut left = extract_predicate_filter(lhs)?;
            let right = extract_predicate_filter(rhs)?;
            left.union_with(right);
            Some(left)
        }
        _ => None,
    }
}

fn match_key_or_id_eq(field_ast: &Ast, literal_ast: &Ast) -> Option<SampleFilter> {
    let Ast::Field { name, .. } = field_ast else {
        return None;
    };
    let Ast::Literal { value, .. } = literal_ast else {
        return None;
    };
    match (name.as_str(), value.as_ref()) {
        ("pointKey", Variable::String(key)) => {
            let mut keys = BTreeSet::new();
            keys.insert(key.clone());
            Some(SampleFilter::Selected {
                keys,
                ids: BTreeSet::new(),
            })
        }
        ("pointId", Variable::Number(num)) => {
            let id = num.as_i64().and_then(|v| i32::try_from(v).ok())?;
            let mut ids = BTreeSet::new();
            ids.insert(id);
            Some(SampleFilter::Selected {
                keys: BTreeSet::new(),
                ids,
            })
        }
        _ => None,
    }
}
