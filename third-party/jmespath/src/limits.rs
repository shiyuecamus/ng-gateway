//! Explicit bounded builtin-query profile. This is not an allocator or private-byte meter.
use crate::{Context, ErrorReason, JmespathError, Rcvar, RuntimeError, Variable, ast::Ast};
use std::io;

/// Business input/expansion and execution bounds supplied by the query owner.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Total expression source bytes admitted before lexing.
    pub max_expression_bytes: usize,
    /// Interpreter, AST and value nesting ceiling (at most the JSON safety depth128).
    pub max_depth: usize,
    /// Logical nodes in each value/collection and AST.
    pub max_nodes: usize,
    /// UTF-8 content/key bytes in each intermediate value and produced String.
    pub max_bytes: usize,
    /// Shared traversal, copy and evaluation work across the owning rule set.
    pub max_work_units: usize,
}

/// Original operation control, borrowed only while the synchronous query is executing.
#[derive(Clone, Copy, Default)]
pub struct Control<'a> {
    /// Caller-owned monotonic deadline, never renewed by a rule or native stage.
    pub deadline: Option<std::time::Instant>,
    /// CPU-only observer of the original cancellation authority; no replacement signal.
    pub cancelled: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
}
impl Control<'_> {
    /// Observe terminal cancellation before deadline without allocating.
    pub fn check(&self, expression: &str, offset: usize) -> Result<(), JmespathError> {
        let reason = if self.cancelled.is_some_and(|cancelled| cancelled()) {
            Some(RuntimeError::Cancelled)
        } else if self
            .deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            Some(RuntimeError::DeadlineElapsed)
        } else {
            None
        };
        match reason {
            Some(reason) => Err(JmespathError::new(
                expression,
                offset,
                ErrorReason::Runtime(reason),
            )),
            None => Ok(()),
        }
    }
}

/// Logical footprint, including the root. Aliased children count at every output position.
#[derive(Clone, Copy, Default)]
pub(crate) struct Size {
    pub nodes: usize,
    pub bytes: usize,
    pub depth: usize,
}

/// One owner retains the root and the same work counter across rule evaluations.
pub(crate) struct Budget {
    pub limits: Limits,
    pub remaining: usize,
    pub depth: usize,
    pub root: Option<Rcvar>,
}

/// Preserve a named quota refusal, separate from controlled allocation failure.
pub(crate) fn refusal(expression: &str, offset: usize, resource: &'static str) -> JmespathError {
    JmespathError::new(
        expression,
        offset,
        ErrorReason::Runtime(RuntimeError::ResourceLimit(resource)),
    )
}

impl Limits {
    /// Reject non-bounds before compilation, allocation or recursion.
    pub fn validate(&self, expression: &str) -> Result<(), JmespathError> {
        if self.max_expression_bytes == 0
            || self.max_depth == 0
            || self.max_depth > 128
            || self.max_nodes == 0
            || self.max_bytes == 0
            || self.max_work_units == 0
        {
            return Err(refusal(expression, 0, "invalid query limits"));
        }
        Ok(())
    }
}

impl Context<'_> {
    /// A bounded context retains its original counters; normal upstream contexts stay unchanged.
    pub fn with_limits<'a>(
        expression: &'a str,
        runtime: &'a crate::Runtime,
        limits: Limits,
        control: Control<'a>,
    ) -> Result<Context<'a>, JmespathError> {
        control.check(expression, 0)?;
        limits.validate(expression)?;
        Ok(Context {
            expression,
            runtime,
            offset: 0,
            control,
            budget: Some(Budget {
                limits,
                remaining: limits.max_work_units,
                depth: 0,
                root: None,
            }),
        })
    }

    /// Consume actual traversal/copy work before the corresponding operation.
    pub fn work(&mut self, units: usize) -> Result<(), JmespathError> {
        self.control.check(self.expression, self.offset)?;
        if let Some(budget) = &mut self.budget {
            budget.remaining = budget
                .remaining
                .checked_sub(units)
                .ok_or_else(|| refusal(self.expression, self.offset, "query work units"))?;
        }
        Ok(())
    }

    /// Current profile, or no additional policy for the upstream API.
    pub(crate) fn limits(&self) -> Option<Limits> {
        self.budget.as_ref().map(|budget| budget.limits)
    }

    /// Validate one root before interpreting; retained root identity prevents address reuse.
    pub(crate) fn prepare(&mut self, data: &Rcvar, ast: &Ast) -> Result<(), JmespathError> {
        if self.budget.as_ref().is_some_and(|budget| budget.depth == 0) {
            if self.budget.as_ref().is_some_and(|budget| {
                budget
                    .root
                    .as_ref()
                    .is_none_or(|root| !Rcvar::ptr_eq(root, data))
            }) {
                self.value(data)?;
                if let Some(budget) = &mut self.budget {
                    budget.root = Some(data.clone());
                }
            }
            self.check_ast(ast)?;
        }
        Ok(())
    }

    /// Admit the next actual interpreter stack entry.
    pub(crate) fn enter(&mut self) -> Result<(), JmespathError> {
        self.work(1)?;
        if let Some(budget) = &mut self.budget {
            if budget.depth >= budget.limits.max_depth {
                return Err(refusal(self.expression, self.offset, "evaluation depth"));
            }
            budget.depth += 1;
        }
        Ok(())
    }

    /// End a returned entry on both success and typed failure.
    pub(crate) fn leave(&mut self) {
        if let Some(budget) = &mut self.budget {
            budget.depth -= 1;
        }
    }

    /// Refuse oversized strings before their backing is allocated or copied.
    pub(crate) fn text(&mut self, bytes: usize) -> Result<(), JmespathError> {
        if self.limits().is_some_and(|limits| bytes > limits.max_bytes) {
            return Err(refusal(
                self.expression,
                self.offset,
                "intermediate text bytes",
            ));
        }
        self.work(bytes.saturating_add(1))
    }

    /// Check aggregate children before inserting/expanding a real collection.
    pub(crate) fn child(
        &mut self,
        size: &mut Size,
        value: &Rcvar,
        key_bytes: usize,
    ) -> Result<(), JmespathError> {
        if self.budget.is_none() {
            return Ok(());
        }
        let child = self.value(value)?;
        size.nodes = size
            .nodes
            .checked_add(child.nodes)
            .ok_or_else(|| refusal(self.expression, self.offset, "value nodes"))?;
        size.bytes = size
            .bytes
            .checked_add(child.bytes)
            .and_then(|bytes| bytes.checked_add(key_bytes))
            .ok_or_else(|| refusal(self.expression, self.offset, "value bytes"))?;
        size.depth = size.depth.max(child.depth.saturating_add(1));
        self.size(*size)?;
        self.work(key_bytes.saturating_add(1))
    }

    /// Arguments share node/byte limits without adding a fictitious JSON depth level.
    pub(crate) fn argument(&mut self, size: &mut Size, value: &Rcvar) -> Result<(), JmespathError> {
        if self.budget.is_none() {
            return Ok(());
        }
        let child = self.value(value)?;
        size.nodes = size.nodes.saturating_add(child.nodes);
        size.bytes = size.bytes.saturating_add(child.bytes);
        size.depth = size.depth.max(child.depth);
        self.size(*size)
    }

    /// Measure logical shape with bounded recursion, without allocating a walk stack.
    pub(crate) fn value(&mut self, value: &Rcvar) -> Result<Size, JmespathError> {
        if self.budget.is_none() {
            return Ok(Size::default());
        }
        self.walk_value(value, 1)
    }
    fn walk_value(&mut self, value: &Rcvar, depth: usize) -> Result<Size, JmespathError> {
        let limits = self
            .limits()
            .ok_or_else(|| refusal(self.expression, self.offset, "missing limits"))?;
        if depth > limits.max_depth {
            return Err(refusal(self.expression, self.offset, "value depth"));
        }
        self.work(1)?;
        let mut size = Size {
            nodes: 1,
            bytes: 0,
            depth,
        };
        match value.as_ref() {
            Variable::String(value) => {
                size.bytes = value.len();
                self.work(value.len())?;
            }
            Variable::Number(value) => {
                let mut count = Length {
                    used: 0,
                    limit: limits.max_bytes,
                };
                serde_json::to_writer(&mut count, value)
                    .map_err(|_| refusal(self.expression, self.offset, "number bytes"))?;
                size.bytes = count.used;
                self.work(size.bytes)?;
            }
            Variable::Array(values) => {
                for value in values {
                    let child = self.walk_value(value, depth + 1)?;
                    size.nodes = size.nodes.saturating_add(child.nodes);
                    size.bytes = size.bytes.saturating_add(child.bytes);
                    size.depth = size.depth.max(child.depth);
                    self.size(size)?;
                }
            }
            Variable::Object(values) => {
                for (key, value) in values {
                    self.work(key.len())?;
                    let child = self.walk_value(value, depth + 1)?;
                    size.nodes = size.nodes.saturating_add(child.nodes);
                    size.bytes = size
                        .bytes
                        .saturating_add(key.len())
                        .saturating_add(child.bytes);
                    size.depth = size.depth.max(child.depth);
                    self.size(size)?;
                }
            }
            Variable::Expref(ast) => self.check_ast(ast)?,
            Variable::Null | Variable::Bool(_) => {}
        }
        self.size(size)?;
        Ok(size)
    }
    fn size(&self, size: Size) -> Result<(), JmespathError> {
        if let Some(limits) = self.limits() {
            if size.depth > limits.max_depth {
                return Err(refusal(
                    self.expression,
                    self.offset,
                    "intermediate value depth",
                ));
            }
            if size.nodes > limits.max_nodes {
                return Err(refusal(
                    self.expression,
                    self.offset,
                    "intermediate value nodes",
                ));
            }
            if size.bytes > limits.max_bytes {
                return Err(refusal(
                    self.expression,
                    self.offset,
                    "intermediate value bytes",
                ));
            }
        }
        Ok(())
    }

    /// Bounded standard function arguments, before signature walks and builtin allocation.
    pub(crate) fn function_arguments(&mut self, args: &[Rcvar]) -> Result<(), JmespathError> {
        let mut size = Size {
            nodes: 1,
            bytes: 0,
            depth: 1,
        };
        for arg in args {
            self.argument(&mut size, arg)?;
        }
        Ok(())
    }

    /// Validate syntax shape and literals while sharing the same work counter.
    pub(crate) fn check_ast(&mut self, ast: &Ast) -> Result<(), JmespathError> {
        if self.budget.is_none() {
            return Ok(());
        }
        let mut nodes = 0;
        self.walk_ast(ast, 1, &mut nodes)
    }
    fn walk_ast(
        &mut self,
        ast: &Ast,
        depth: usize,
        nodes: &mut usize,
    ) -> Result<(), JmespathError> {
        let limits = self
            .limits()
            .ok_or_else(|| refusal(self.expression, self.offset, "missing limits"))?;
        if depth > limits.max_depth {
            return Err(refusal(self.expression, self.offset, "AST depth"));
        }
        *nodes = nodes.saturating_add(1);
        if *nodes > limits.max_nodes {
            return Err(refusal(self.expression, self.offset, "AST nodes"));
        }
        self.work(1)?;
        match ast {
            Ast::Subexpr { lhs, rhs, .. }
            | Ast::Or { lhs, rhs, .. }
            | Ast::And { lhs, rhs, .. }
            | Ast::Comparison { lhs, rhs, .. }
            | Ast::Projection { lhs, rhs, .. } => {
                self.walk_ast(lhs, depth + 1, nodes)?;
                self.walk_ast(rhs, depth + 1, nodes)?;
            }
            Ast::Condition {
                predicate, then, ..
            } => {
                self.walk_ast(predicate, depth + 1, nodes)?;
                self.walk_ast(then, depth + 1, nodes)?;
            }
            Ast::Not { node, .. } | Ast::Flatten { node, .. } | Ast::ObjectValues { node, .. } => {
                self.walk_ast(node, depth + 1, nodes)?
            }
            Ast::Expref { ast, .. } => self.walk_ast(ast, depth + 1, nodes)?,
            Ast::MultiList { elements, .. } | Ast::Function { args: elements, .. } => {
                for ast in elements {
                    self.walk_ast(ast, depth + 1, nodes)?;
                }
            }
            Ast::MultiHash { elements, .. } => {
                for pair in elements {
                    self.text(pair.key.len())?;
                    self.walk_ast(&pair.value, depth + 1, nodes)?;
                }
            }
            Ast::Literal { value, .. } => {
                self.value(value)?;
            }
            Ast::Field { name, .. } => self.work(name.len())?,
            Ast::Identity { .. } | Ast::Index { .. } | Ast::Slice { .. } => {}
        }
        Ok(())
    }

    /// Bound JSON escaping expansion before to_string allocates its result.
    pub(crate) fn json_text(&mut self, value: &Rcvar) -> Result<String, JmespathError> {
        let Some(limits) = self.limits() else {
            return Ok(value.to_string());
        };
        self.value(value)?;
        let mut count = Length {
            used: 0,
            limit: limits.max_bytes,
        };
        serde_json::to_writer(&mut count, value.as_ref())
            .map_err(|_| refusal(self.expression, self.offset, "serialized text bytes"))?;
        self.text(count.used)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(count.used)
            .map_err(|_| self.allocation())?;
        serde_json::to_writer(&mut bytes, value.as_ref())
            .map_err(|_| refusal(self.expression, self.offset, "result serialization"))?;
        self.work(0)?;
        String::from_utf8(bytes).map_err(|_| refusal(self.expression, self.offset, "result UTF-8"))
    }

    /// Preserve controlled allocation refusal as a separate native error.
    pub(crate) fn allocation(&self) -> JmespathError {
        JmespathError::new(
            self.expression,
            self.offset,
            ErrorReason::Runtime(RuntimeError::Allocation),
        )
    }
}

/// Count JSON bytes with no result buffer or unbounded formatting allocation.
struct Length {
    used: usize,
    limit: usize,
}
impl io::Write for Length {
    fn write(&mut self, value: &[u8]) -> io::Result<usize> {
        self.used = self
            .used
            .checked_add(value.len())
            .filter(|size| *size <= self.limit)
            .ok_or(io::ErrorKind::InvalidData)?;
        Ok(value.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// One explicit test profile, never a fresh application memory budget.
    fn profile(bytes: usize, nodes: usize) -> Limits {
        Limits {
            max_expression_bytes: 4096,
            max_depth: 16,
            max_nodes: nodes,
            max_bytes: bytes,
            max_work_units: 1048576,
        }
    }
    /// Compile and execute through the same bounded public native entry points.
    fn query(expression: &str, input: &str, limits: Limits) -> Result<Rcvar, JmespathError> {
        let expression =
            crate::DEFAULT_RUNTIME.compile_bounded(expression, limits, Control::default())?;
        let input = Rcvar::new(
            Variable::from_json(input)
                .map_err(|error| JmespathError::new("", 0, ErrorReason::Parse(error)))?,
        );
        let mut context = Context::with_limits(
            expression.as_str(),
            &crate::DEFAULT_RUNTIME,
            limits,
            Control::default(),
        )?;
        crate::interpret(&input, expression.as_ast(), &mut context)
    }
    /// Exact joined output succeeds; one byte less refuses before allocating the join result.
    #[test]
    fn join_refuses_escaping_expansion_and_recovers_at_exact_limit() -> Result<(), JmespathError> {
        let expression = "join('-', ['ab','cd','ef'])";
        assert_eq!(
            query(expression, "{}", profile(8, 128))?
                .as_string()
                .map(String::as_str),
            Some("ab-cd-ef")
        );
        assert!(matches!(
            query(expression, "{}", profile(7, 128)),
            Err(JmespathError {
                reason: ErrorReason::Runtime(RuntimeError::ResourceLimit(_)),
                ..
            })
        ));
        Ok(())
    }
    /// Aliased input subtrees count at every output location before container insertion.
    #[test]
    fn multilist_alias_fanout_and_flatten_have_a_real_node_ceiling() {
        assert!(matches!(
            query("[@,@]", "[1,2,3,4,5,6,7,8]", profile(1024, 16)),
            Err(JmespathError {
                reason: ErrorReason::Runtime(RuntimeError::ResourceLimit(_)),
                ..
            })
        ));
    }
    /// JSON escaping is measured before to_string output backing allocation.
    #[test]
    fn json_text_refuses_escaping_expansion() {
        assert!(matches!(
            query("to_string(@)", r#"["\n"]"#, profile(4, 128)),
            Err(JmespathError {
                reason: ErrorReason::Runtime(RuntimeError::ResourceLimit(_)),
                ..
            })
        ));
    }
    /// Deep grammar is refused by the original bounded Pratt parser before stack growth.
    #[test]
    fn parse_depth_work_and_long_left_chains_are_bounded() {
        let mut limits = profile(1024, 4096);
        limits.max_depth = 4;
        for source in ["((((((@))))))".to_string(), ["a"; 64].join(".")] {
            assert!(
                crate::DEFAULT_RUNTIME
                    .compile_bounded(&source, limits, Control::default())
                    .is_err()
            );
        }
        limits.max_work_units = 1;
        assert!(
            crate::DEFAULT_RUNTIME
                .compile_bounded("a.b", limits, Control::default())
                .is_err()
        );
    }
    /// Preserve invalid-type errors when an ordinary bounded call does not exhaust resources.
    #[test]
    fn original_function_errors_remain_typed() {
        assert!(matches!(
            query("join(`0`, ['a'])", "{}", profile(1024, 128)),
            Err(JmespathError {
                reason: ErrorReason::Runtime(RuntimeError::InvalidType { .. }),
                ..
            })
        ));
    }
    /// to_number accepts numbers, not JSON container strings, as required by its contract.
    #[test]
    fn numeric_conversion_does_not_parse_container_data() -> Result<(), JmespathError> {
        for expression in [
            "to_number('[1]')",
            "to_number('{\"x\":1}')",
            "to_number('true')",
        ] {
            assert!(query(expression, "{}", profile(1024, 128))?.is_null());
        }
        assert_eq!(
            query(
                "to_number('18446744073709551615')",
                "{}",
                profile(1024, 128)
            )?
            .to_string(),
            "18446744073709551615"
        );
        Ok(())
    }
}

#[cfg(test)]
mod control_tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, Instant},
    };
    /// Original cancellation can interrupt parsing without publishing an expression.
    #[test]
    fn lexical_parse_observes_the_original_callback_before_completion() {
        let calls = AtomicUsize::new(0);
        let cancelled = || calls.fetch_add(1, Ordering::SeqCst) >= 2;
        let limits = Limits {
            max_expression_bytes: 4096,
            max_depth: 16,
            max_nodes: 1024,
            max_bytes: 4096,
            max_work_units: 65536,
        };
        let result = crate::DEFAULT_RUNTIME.compile_bounded(
            "a.b.c.d",
            limits,
            Control {
                deadline: None,
                cancelled: Some(&cancelled),
            },
        );
        assert!(matches!(
            result,
            Err(JmespathError {
                reason: ErrorReason::Runtime(RuntimeError::Cancelled),
                ..
            })
        ));
        assert!(calls.load(Ordering::SeqCst) < 16);
    }
    /// A projection must stop at its real internal work checkpoints, not only after result creation.
    #[test]
    fn active_interpretation_stops_on_original_cancellation() -> Result<(), JmespathError> {
        let limits = Limits {
            max_expression_bytes: 4096,
            max_depth: 16,
            max_nodes: 1024,
            max_bytes: 4096,
            max_work_units: 65536,
        };
        let expression =
            crate::DEFAULT_RUNTIME.compile_bounded("[].value", limits, Control::default())?;
        let input = Rcvar::new(
            Variable::from_json(r#"[{"value":1},{"value":2},{"value":3}]"#)
                .map_err(|error| JmespathError::new("", 0, ErrorReason::Parse(error)))?,
        );
        let calls = AtomicUsize::new(0);
        let cancelled = || calls.fetch_add(1, Ordering::SeqCst) >= 8;
        let mut context = Context::with_limits(
            expression.as_str(),
            &crate::DEFAULT_RUNTIME,
            limits,
            Control {
                deadline: None,
                cancelled: Some(&cancelled),
            },
        )?;
        assert!(matches!(
            crate::interpret(&input, expression.as_ast(), &mut context),
            Err(JmespathError {
                reason: ErrorReason::Runtime(RuntimeError::Cancelled),
                ..
            })
        ));
        assert!(calls.load(Ordering::SeqCst) < 64);
        Ok(())
    }
    /// Native stages receive the same absolute Instant, never a renewed timeout.
    #[test]
    fn expired_absolute_deadline_is_typed_before_compile() {
        let limits = Limits {
            max_expression_bytes: 4096,
            max_depth: 16,
            max_nodes: 1024,
            max_bytes: 4096,
            max_work_units: 65536,
        };
        let result = crate::DEFAULT_RUNTIME.compile_bounded(
            "value",
            limits,
            Control {
                deadline: Some(Instant::now() - Duration::from_millis(1)),
                cancelled: None,
            },
        );
        assert!(matches!(
            result,
            Err(JmespathError {
                reason: ErrorReason::Runtime(RuntimeError::DeadlineElapsed),
                ..
            })
        ));
    }
}
