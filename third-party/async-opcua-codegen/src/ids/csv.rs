//! Strict bounded numeric CSV with admitted row indexes and borrowed ordinary names.
use crate::{
    error::{CodeGenError, CodeGenErrorKind},
    input::context::{GenerationContext, InputLimits},
};
use ng_gateway_runtime::admission::ByteLease;
use std::{alloc::Layout, borrow::Cow};

/// Node classes accepted by the normative address-space domain; Custom is the two-column form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum NodeClass {
    DataType,
    Method,
    Object,
    ObjectType,
    ReferenceType,
    Variable,
    VariableType,
    View,
    Custom,
}
impl NodeClass {
    /// Stable group ordering, independent of maps or hash seeds.
    pub(crate) const ALL: [Self; 9] = [
        Self::DataType,
        Self::Method,
        Self::Object,
        Self::ObjectType,
        Self::ReferenceType,
        Self::Variable,
        Self::VariableType,
        Self::View,
        Self::Custom,
    ];
    /// Exact public NodeClass spelling; Custom is owned by the target's required fallback.
    pub(crate) fn name(self) -> Option<&'static str> {
        Some(match self {
            Self::DataType => "DataType",
            Self::Method => "Method",
            Self::Object => "Object",
            Self::ObjectType => "ObjectType",
            Self::ReferenceType => "ReferenceType",
            Self::Variable => "Variable",
            Self::VariableType => "VariableType",
            Self::View => "View",
            Self::Custom => return None,
        })
    }
    fn parse(value: &str, record: usize) -> Result<Self, CodeGenError> {
        Self::ALL
            .into_iter()
            .find(|class| class.name() == Some(value))
            .ok_or_else(|| failure(record, "unknown NodeClass"))
    }
}
fn failure(record: usize, reason: &'static str) -> CodeGenError {
    CodeGenError::new(CodeGenErrorKind::Csv { record, reason })
}

/// Borrowed raw field contents; escaped quotes are decoded only after explicit allocation admission.
#[derive(Clone, Copy)]
struct Field<'a> {
    raw: &'a str,
    escaped: bool,
}
impl Field<'_> {
    const EMPTY: Self = Self {
        raw: "",
        escaped: false,
    };
}
struct Record<'a> {
    fields: [Field<'a>; 3],
    width: usize,
    number: usize,
}

/// A strict record cursor over the already admitted immutable source bytes.
struct Records<'a> {
    input: &'a str,
    position: usize,
    number: usize,
    maximum: usize,
    context: &'a GenerationContext,
}
impl<'a> Records<'a> {
    fn new(input: &'a str, maximum: usize, context: &'a GenerationContext) -> Self {
        Self {
            input: input.strip_prefix('\u{feff}').unwrap_or(input),
            position: 0,
            number: 0,
            maximum,
            context,
        }
    }
    fn advance(&mut self, start: usize) -> Result<(), CodeGenError> {
        self.position += 1;
        if self.position - start > self.maximum {
            return Err(failure(self.number, "record byte limit exceeded"));
        }
        if self.position & 1023 == 0 {
            self.context.check()?;
        }
        Ok(())
    }
    fn next(&mut self) -> Result<Option<Record<'a>>, CodeGenError> {
        self.context.check()?;
        let bytes = self.input.as_bytes();
        if self.position == bytes.len() {
            return Ok(None);
        }
        self.number += 1;
        let record_start = self.position;
        let mut fields = [Field::EMPTY; 3];
        let mut width = 0;
        loop {
            if width == 3 {
                return Err(failure(self.number, "expected two or three fields"));
            }
            let quoted = bytes.get(self.position) == Some(&b'"');
            if quoted {
                self.advance(record_start)?;
            }
            let start = self.position;
            let mut escaped = false;
            let end;
            if quoted {
                loop {
                    match bytes.get(self.position) {
                        None => return Err(failure(self.number, "unterminated quoted field")),
                        Some(b'"') => {
                            if bytes.get(self.position + 1) == Some(&b'"') {
                                escaped = true;
                                self.advance(record_start)?;
                                self.advance(record_start)?;
                            } else {
                                end = self.position;
                                self.advance(record_start)?;
                                break;
                            }
                        }
                        Some(_) => self.advance(record_start)?,
                    }
                }
            } else {
                while let Some(byte) = bytes.get(self.position) {
                    if matches!(byte, b',' | b'\r' | b'\n') {
                        break;
                    }
                    if *byte == b'"' {
                        return Err(failure(self.number, "quote in an unquoted field"));
                    }
                    self.advance(record_start)?;
                }
                end = self.position;
            }
            fields[width] = Field {
                raw: self
                    .input
                    .get(start..end)
                    .ok_or_else(|| failure(self.number, "invalid UTF8 field boundary"))?,
                escaped,
            };
            width += 1;
            match bytes.get(self.position) {
                Some(b',') => self.advance(record_start)?,
                Some(b'\n') => {
                    self.position += 1;
                    break;
                }
                Some(b'\r') => {
                    if bytes.get(self.position + 1) != Some(&b'\n') {
                        return Err(failure(self.number, "bare CR record terminator"));
                    }
                    self.position += 2;
                    break;
                }
                None => break,
                _ => return Err(failure(self.number, "characters after closing quote")),
            }
        }
        Ok(Some(Record {
            fields,
            width,
            number: self.number,
        }))
    }
}
impl Record<'_> {
    fn validate(
        &self,
        width: &mut Option<usize>,
        fallback: Option<&str>,
    ) -> Result<(u32, NodeClass), CodeGenError> {
        if !matches!(self.width, 2 | 3) {
            return Err(failure(self.number, "expected two or three fields"));
        }
        if width.is_some_and(|width| width != self.width) {
            return Err(failure(self.number, "inconsistent record width"));
        }
        *width = Some(self.width);
        if self.fields[0].raw.is_empty() {
            return Err(failure(self.number, "empty SymbolName"));
        }
        if self.fields[0].raw.chars().any(char::is_control) {
            return Err(failure(
                self.number,
                "SymbolName contains a Unicode control character",
            ));
        }
        let raw = self.fields[1].raw;
        if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(failure(
                self.number,
                "identifier must be unsigned ASCII decimal",
            ));
        }
        let id = raw
            .parse::<u32>()
            .map_err(|_| failure(self.number, "numeric identifier overflows UInt32"))?;
        let class = if self.width == 3 {
            if fallback.is_some() {
                return Err(failure(
                    self.number,
                    "type_name cannot be ignored for three-column input",
                ));
            }
            NodeClass::parse(self.fields[2].raw, self.number)?
        } else {
            if fallback.is_none_or(str::is_empty) {
                return Err(failure(
                    self.number,
                    "two-column input requires a nonempty type_name",
                ));
            }
            NodeClass::Custom
        };
        Ok((id, class))
    }
}

/// One semantic row; normal symbols borrow the original source, quoted escapes own an exact lease.
pub(crate) struct IdRow<'a> {
    /// Original decoded SymbolName; never an already projected Rust identifier.
    pub(crate) symbol: Cow<'a, str>,
    /// Released only after the optional owned symbol is destroyed.
    _symbol_lease: Option<ByteLease>,
    /// Original UInt32 value, checked before storage.
    pub(crate) id: u32,
    /// Declared NodeClass, not inferred from a name.
    pub(crate) class: NodeClass,
    /// Original input record for deterministic output order and diagnostics.
    record: usize,
}

/// Exact admitted row backing; its original raw source remains owned by the generation inputs.
pub(crate) struct IdTable<'a> {
    rows: Vec<IdRow<'a>>,
    _rows_lease: ByteLease,
    fallback: Option<&'a str>,
}
impl<'a> IdTable<'a> {
    /// Validate once without an index allocation, then admit exact storage and populate borrowed rows.
    pub(crate) fn parse(
        input: &'a str,
        fallback: Option<&'a str>,
        context: &'a GenerationContext,
        limits: InputLimits,
    ) -> Result<Self, CodeGenError> {
        let mut records = Records::new(input, limits.csv_record_bytes, context);
        let mut count = 0usize;
        let mut width = None;
        while let Some(record) = records.next()? {
            record.validate(&mut width, fallback)?;
            count = count
                .checked_add(1)
                .ok_or_else(|| failure(record.number, "record count overflow"))?;
            if count > limits.csv_rows {
                return Err(failure(record.number, "record count limit exceeded"));
            }
        }
        if count == 0 {
            return Err(failure(0, "numeric table is empty"));
        }
        let bytes = Layout::array::<IdRow<'a>>(count)
            .map_err(|_| failure(0, "row backing layout overflow"))?
            .size();
        let lease = context
            .budget
            .reserve(bytes)
            .ok_or_else(|| CodeGenError::new(CodeGenErrorKind::Quota))?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(count)
            .map_err(|_| CodeGenError::new(CodeGenErrorKind::Quota))?;
        if rows.capacity() != count {
            return Err(failure(0, "unsupported row backing capacity"));
        }
        let mut records = Records::new(input, limits.csv_record_bytes, context);
        while let Some(record) = records.next()? {
            let (id, class) = record.validate(&mut width, fallback)?;
            let field = record.fields[0];
            let (symbol, symbol_lease) = if field.escaped {
                let capacity =
                    field.raw.len() - field.raw.bytes().filter(|byte| *byte == b'"').count() / 2;
                let lease = context
                    .budget
                    .reserve(capacity)
                    .ok_or_else(|| CodeGenError::new(CodeGenErrorKind::Quota))?;
                let mut decoded = String::new();
                decoded
                    .try_reserve_exact(capacity)
                    .map_err(|_| CodeGenError::new(CodeGenErrorKind::Quota))?;
                if decoded.capacity() != capacity {
                    return Err(failure(
                        record.number,
                        "unsupported symbol backing capacity",
                    ));
                }
                for (index, chunk) in field.raw.split("\"\"").enumerate() {
                    if index != 0 {
                        decoded.push('"');
                    }
                    decoded.push_str(chunk);
                }
                (Cow::Owned(decoded), Some(lease))
            } else {
                (Cow::Borrowed(field.raw), None)
            };
            rows.push(IdRow {
                symbol,
                _symbol_lease: symbol_lease,
                id,
                class,
                record: record.number,
            });
        }
        rows.sort_unstable_by_key(|row| row.id);
        for pair in rows.windows(2) {
            if pair[0].id == pair[1].id {
                return Err(failure(pair[1].record, "duplicate numeric NodeId"));
            }
        }
        rows.sort_unstable_by(|a, b| a.symbol.cmp(&b.symbol));
        for pair in rows.windows(2) {
            if pair[0].symbol == pair[1].symbol {
                return Err(failure(pair[1].record, "duplicate SymbolName"));
            }
        }
        rows.sort_unstable_by_key(|row| (row.class, row.record));
        context.check()?;
        Ok(Self {
            rows,
            _rows_lease: lease,
            fallback,
        })
    }
    /// Borrow rows of one exact class without a grouping HashMap or duplicate symbol copies.
    pub(crate) fn rows(&self, class: NodeClass) -> impl Iterator<Item = &IdRow<'a>> {
        self.rows.iter().filter(move |row| row.class == class)
    }
    /// Resolve the real group name; a missing fallback is a typed invariant failure.
    pub(crate) fn group_name(&self, class: NodeClass) -> Result<&str, CodeGenError> {
        class
            .name()
            .or(self.fallback)
            .ok_or_else(|| failure(0, "missing validated group name"))
    }
}

#[cfg(test)]
mod tests {
    use super::{IdRow, IdTable, NodeClass, Records};
    use crate::{
        input::context::{GenerationContext, InputLimits},
        test_support,
    };
    use ng_gateway_runtime::{admission::ByteBudget, cancellation::Cancellation};
    use std::{
        alloc::Layout,
        time::{Duration, Instant},
    };

    #[test]
    fn strict_csv_accepts_quotes_bom_crlf_and_final_record_without_loss(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let context = test_support::context()?;
        let input = "\u{feff}\"A,B\",1,Object\r\n\"A\"\"B\",4294967295,Variable\nLast,2,Method";
        let table = IdTable::parse(input, None, &context, InputLimits::default())?;
        assert_eq!(
            table
                .rows(NodeClass::Object)
                .next()
                .ok_or("missing object")?
                .symbol,
            "A,B"
        );
        assert_eq!(
            table
                .rows(NodeClass::Variable)
                .next()
                .ok_or("missing variable")?
                .symbol,
            "A\"B"
        );
        assert_eq!(
            table
                .rows(NodeClass::Method)
                .next()
                .ok_or("missing method")?
                .symbol,
            "Last"
        );
        Ok(())
    }

    #[test]
    fn strict_csv_rejects_each_malformed_ambiguous_or_ignored_contract(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let context = test_support::context()?;
        for text in [
            "",
            "\n",
            "A,1,Object\n\n",
            "\"A,1,Object",
            "A\"B,1,Object",
            "\"A\"x,1,Object",
            "A,1,Object\r",
            "A,1,Object,extra",
            "A,1,Object\nB,2",
            "A,1,Unknown",
            "A,4294967296,Object",
            "A,-1,Object",
            "A,+1,Object",
            ",1,Object",
            "A,1,Object\nB,1,Variable",
            "A,1,Object\nA,2,Variable",
            "\"bad\nname\",1,Object",
            "A\u{85}B,1,Object",
        ] {
            assert!(
                IdTable::parse(text, None, &context, InputLimits::default()).is_err(),
                "{text:?}"
            );
        }
        assert!(IdTable::parse(
            "A,1,Object",
            Some("Ignored"),
            &context,
            InputLimits::default()
        )
        .is_err());
        assert!(IdTable::parse("A,1", None, &context, InputLimits::default()).is_err());
        assert!(IdTable::parse("A,1", Some("Custom"), &context, InputLimits::default()).is_ok());
        // CSV grammar can represent multiline fields; the OPC SymbolName domain rejects controls.
        let mut records = Records::new("\"multi\nline\",1,Object", 4096, &context);
        assert_eq!(
            records
                .next()?
                .ok_or("missing multiline grammar record")?
                .fields[0]
                .raw,
            "multi\nline"
        );
        Ok(())
    }

    #[test]
    fn row_and_unescaped_symbol_capacity_are_admitted_and_retained_by_actual_owners(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let measure = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = Cancellation::scope(None, measure.clone())?;
        let base = measure.used_bytes();
        drop(scope);
        let row_bytes = Layout::array::<IdRow<'_>>(1)?.size();
        let budget = ByteBudget::try_new(base + row_bytes).expect("test budget admission");
        let cancellation = Cancellation::scope(None, budget.clone())?;
        let context = GenerationContext::new(
            budget.clone(),
            cancellation,
            Instant::now() + Duration::from_secs(60),
        )?;
        let table = IdTable::parse("A,1,Object", None, &context, InputLimits::default())?;
        assert_eq!(budget.used_bytes(), base + row_bytes);
        let error = IdTable::parse("B,2,Object", None, &context, InputLimits::default())
            .err()
            .ok_or("unadmitted second row table")?;
        assert!(matches!(
            error.kind(),
            crate::error::CodeGenErrorKind::Quota
        ));
        drop(table);
        assert_eq!(budget.used_bytes(), base);
        let error = IdTable::parse(
            "\"A\"\"B\",1,Object",
            None,
            &context,
            InputLimits::default(),
        )
        .err()
        .ok_or("unadmitted quoted symbol backing")?;
        assert!(matches!(
            error.kind(),
            crate::error::CodeGenErrorKind::Quota
        ));
        assert_eq!(budget.used_bytes(), base);
        drop(context);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let budget = ByteBudget::try_new(base + row_bytes + 3).expect("test budget admission");
        let cancellation = Cancellation::scope(None, budget.clone())?;
        let context = GenerationContext::new(
            budget.clone(),
            cancellation,
            Instant::now() + Duration::from_secs(60),
        )?;
        let table = IdTable::parse(
            "\"A\"\"B\",1,Object",
            None,
            &context,
            InputLimits::default(),
        )?;
        assert_eq!(budget.used_bytes(), base + row_bytes + 3);
        drop(table);
        assert_eq!(budget.used_bytes(), base);
        drop(context);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
