//! Pure original address/PDU planning; no gateway values, points, I/O or clock.

/// Native read service and its original address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Function {
    /// 01H coil memory.
    Coils,
    /// 02H discrete-input memory.
    DiscreteInputs,
    /// 03H holding-register memory.
    HoldingRegisters,
    /// 04H input-register memory.
    InputRegisters,
}
impl Function {
    /// Original maximum quantity in one request PDU, independent of logical-field size.
    pub fn maximum_quantity(self) -> u16 {
        match self {
            Self::Coils | Self::DiscreteInputs => 2000,
            Self::HoldingRegisters | Self::InputRegisters => 125,
        }
    }
    /// Memory needed for one decoded native logical value before SDK projection.
    pub fn value_bytes(self) -> usize {
        match self {
            Self::Coils | Self::DiscreteInputs => 1,
            Self::HoldingRegisters | Self::InputRegisters => 2,
        }
    }
}

/// Native planning/admission failure; gateway error mapping belongs to the adapter.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// An original range is empty or exceeds the complete sixteen-bit address space.
    #[error("invalid native Modbus range address={address} quantity={quantity}")]
    Range { address: u16, quantity: u16 },
    /// Explicit configuration or native work/memory admission is invalid.
    #[error("native Modbus planning capacity: {0}")]
    Capacity(&'static str),
}

/// Complete original logical field, before any PDU segmentation or SDK conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Input {
    /// Exact original read function/address space.
    pub function: Function,
    /// First native zero-based address.
    pub address: u16,
    /// Full logical field length; it may require several original PDUs.
    pub quantity: u16,
}
impl Input {
    /// Original exclusive end uses a wider type; saturation cannot hide invalid addresses.
    pub fn end(self) -> Result<u32, Error> {
        let end = u32::from(self.address) + u32::from(self.quantity);
        if self.quantity == 0 || end > 65536 {
            Err(Error::Range {
                address: self.address,
                quantity: self.quantity,
            })
        } else {
            Ok(end)
        }
    }
}

/// Fully explicit bounds on native range planning and decoded result ownership.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Register PDU soft limit, within 1..125.
    pub registers: u16,
    /// Bit PDU soft limit, within 1..2000.
    pub bits: u16,
    /// Number of unbound register addresses that may be coalesced between fields.
    pub register_gap: u16,
    /// Number of unbound bit addresses that may be coalesced between fields.
    pub bit_gap: u16,
    /// Maximum admitted logical inputs.
    pub inputs: usize,
    /// Maximum PDU-to-logical-field references retained by one complete plan.
    pub references: usize,
    /// Maximum complete decoded logical-field bytes retained by the adapter.
    pub value_bytes: usize,
}
impl Limits {
    /// Qualify the complete work and memory contract before creating any batch.
    pub fn validate(self) -> Result<(), Error> {
        if self.registers == 0
            || self.registers > Function::HoldingRegisters.maximum_quantity()
            || self.bits == 0
            || self.bits > Function::Coils.maximum_quantity()
            || self.inputs == 0
            || self.references == 0
            || self.value_bytes == 0
        {
            return Err(Error::Capacity(
                "limits must be positive and within original PDU bounds",
            ));
        }
        Ok(())
    }
    fn pdu(self, function: Function) -> u16 {
        match function {
            Function::Coils | Function::DiscreteInputs => self.bits,
            _ => self.registers,
        }
    }
    fn gap(self, function: Function) -> u32 {
        u32::from(match function {
            Function::Coils | Function::DiscreteInputs => self.bit_gap,
            _ => self.register_gap,
        })
    }
}

/// One exact PDU slice into an admitted complete logical field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slice {
    /// Original input position, never a database identifier.
    pub input: usize,
    /// Offset within the full original logical field.
    pub input_offset: u16,
    /// Offset within this original PDU response.
    pub batch_offset: u16,
    /// Number of original addresses copied from this PDU.
    pub quantity: u16,
}
/// One bounded original PDU and all input/alias slices it supplies.
#[derive(Debug, PartialEq, Eq)]
pub struct Batch {
    /// Original read function/address space.
    pub function: Function,
    /// Original starting address.
    pub address: u16,
    /// Nonzero quantity bounded by both the configured and native PDU maximum.
    pub quantity: u16,
    /// Complete logical field projections, including aliases and split fields.
    pub slices: Vec<Slice>,
}
/// A completely admitted deterministic plan, before actual connection selection.
#[derive(Debug)]
pub struct Plan {
    batches: Vec<Batch>,
    /// Owned plan plus complete original-value buffer reservation for actual queue admission.
    pub retained_bytes: usize,
}
impl Plan {
    /// Plan the whole logical read set; reject any invalid field before returning any batch.
    pub fn new(inputs: &[Input], limits: Limits) -> Result<Self, Error> {
        limits.validate()?;
        if inputs.len() > limits.inputs {
            return Err(Error::Capacity("logical input count"));
        }
        let mut bytes = 0usize;
        let mut ordered = Vec::with_capacity(inputs.len());
        for (index, &input) in inputs.iter().enumerate() {
            input.end()?;
            bytes = bytes
                .checked_add(usize::from(input.quantity) * input.function.value_bytes())
                .filter(|bytes| *bytes <= limits.value_bytes)
                .ok_or(Error::Capacity("complete logical value bytes"))?;
            ordered.push(index);
        }
        ordered
            .sort_unstable_by_key(|&index| (inputs[index].function, inputs[index].address, index));
        let mut plan = Self {
            batches: Vec::new(),
            retained_bytes: 0,
        };
        let mut cursor = 0;
        let mut references = 0usize;
        while cursor < ordered.len() {
            let first = cursor;
            let input = inputs[ordered[cursor]];
            let function = input.function;
            let begin = u32::from(input.address);
            let mut end = input.end()?;
            cursor += 1;
            while cursor < ordered.len() {
                let next = inputs[ordered[cursor]];
                if next.function != function
                    || u32::from(next.address).saturating_sub(end) > limits.gap(function)
                {
                    break;
                }
                end = end.max(next.end()?);
                cursor += 1;
            }
            let range = &ordered[first..cursor];
            let mut entering = 0;
            let mut active: Vec<usize> = Vec::with_capacity(range.len());
            let mut batch_begin = begin;
            while batch_begin < end {
                let batch_end = (batch_begin + u32::from(limits.pdu(function))).min(end);
                active.retain(|&index| {
                    u32::from(inputs[index].address) + u32::from(inputs[index].quantity)
                        > batch_begin
                });
                while entering < range.len()
                    && u32::from(inputs[range[entering]].address) < batch_end
                {
                    active.push(range[entering]);
                    entering += 1;
                }
                let mut slices = Vec::with_capacity(active.len());
                for &index in &active {
                    let field = inputs[index];
                    let start = batch_begin.max(u32::from(field.address));
                    let stop = batch_end.min(field.end()?);
                    if start >= stop {
                        continue;
                    }
                    references = references
                        .checked_add(1)
                        .filter(|n| *n <= limits.references)
                        .ok_or(Error::Capacity("PDU input references"))?;
                    slices.push(Slice {
                        input: index,
                        input_offset: (start - u32::from(field.address)) as u16,
                        batch_offset: (start - batch_begin) as u16,
                        quantity: (stop - start) as u16,
                    });
                }
                // A permitted large gap can contain a whole chunk with no field. Do not send it.
                if !slices.is_empty() {
                    plan.batches.push(Batch {
                        function,
                        address: batch_begin as u16,
                        quantity: (batch_end - batch_begin) as u16,
                        slices,
                    });
                }
                batch_begin = batch_end;
            }
        }
        plan.retained_bytes = bytes
            .checked_add(plan.batches.capacity() * std::mem::size_of::<Batch>())
            .and_then(|size| {
                size.checked_add(
                    inputs.len()
                        * (std::mem::size_of::<Vec<u16>>()
                            + std::mem::size_of::<Input>()
                            + std::mem::size_of::<usize>()),
                )
            })
            .ok_or(Error::Capacity(
                "native result and plan reservation overflow",
            ))?;
        for batch in &plan.batches {
            plan.retained_bytes = plan
                .retained_bytes
                .checked_add(batch.slices.capacity() * std::mem::size_of::<Slice>())
                .ok_or(Error::Capacity("native slice reservation overflow"))?;
        }
        Ok(plan)
    }
    /// Borrow admitted original batches in deterministic function/address order.
    pub fn batches(&self) -> &[Batch] {
        &self.batches
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn limits() -> Limits {
        Limits {
            registers: 125,
            bits: 2000,
            register_gap: 0,
            bit_gap: 0,
            inputs: 4096,
            references: 65536,
            value_bytes: 16 * 1024 * 1024,
        }
    }
    fn input(address: u16, quantity: u16) -> Input {
        Input {
            function: Function::HoldingRegisters,
            address,
            quantity,
        }
    }
    #[test]
    fn native_read_admission_cannot_saturate_past_the_last_address() {
        assert!(matches!(
            Plan::new(&[input(65535, 2)], limits()),
            Err(Error::Range { .. })
        ));
    }
    #[test]
    fn a_single_point_cannot_escape_the_native_register_pdu_limit() -> Result<(), Error> {
        let plan = Plan::new(&[input(0, 126)], limits())?;
        assert_eq!(
            plan.batches()
                .iter()
                .map(|batch| batch.quantity)
                .collect::<Vec<_>>(),
            [125, 1]
        );
        assert_eq!(plan.batches()[1].slices[0].input_offset, 125);
        Ok(())
    }
    #[test]
    fn adjacent_and_duplicate_points_share_one_native_read_with_zero_unmapped_gap(
    ) -> Result<(), Error> {
        let plan = Plan::new(&[input(10, 1), input(11, 1), input(10, 1)], limits())?;
        assert_eq!(plan.batches().len(), 1);
        assert_eq!(plan.batches()[0].quantity, 2);
        assert_eq!(plan.batches()[0].slices.len(), 3);
        Ok(())
    }
    #[test]
    fn nested_aliases_and_last_address_have_complete_coverage_without_duplicate_pdus(
    ) -> Result<(), Error> {
        let fields = [input(65400, 136), input(65490, 46), input(65535, 1)];
        let plan = Plan::new(&fields, limits())?;
        assert_eq!(plan.batches().len(), 2);
        let mut covered = [0u32; 3];
        for batch in plan.batches() {
            for slice in &batch.slices {
                covered[slice.input] += u32::from(slice.quantity);
            }
        }
        assert_eq!(covered, [136, 46, 1]);
        assert_eq!(plan.batches()[1].address, 65525);
        Ok(())
    }
    #[test]
    fn work_and_complete_value_memory_are_admitted_before_any_plan_is_returned() {
        let mut budget = limits();
        budget.value_bytes = 1;
        assert!(matches!(
            Plan::new(&[input(0, 1)], budget),
            Err(Error::Capacity(_))
        ));
        let mut budget = limits();
        budget.references = 1;
        assert!(matches!(
            Plan::new(&[input(0, 126)], budget),
            Err(Error::Capacity(_))
        ));
        assert!(Plan::new(&[input(0, 0)], limits()).is_err());
    }
}
