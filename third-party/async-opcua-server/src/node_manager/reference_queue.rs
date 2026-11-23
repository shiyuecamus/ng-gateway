//! Owned Browse backlogs keep each reference and every live queue slot in the original domain.

use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{buffer::StagedVec, DecodeScope, Decoded},
    EncodingResult, Error, ReferenceDescription, StatusCode,
};

/// Shared concrete backlog shape for memory, diagnostics and external-reference continuation.
pub(crate) struct ReferenceQueue {
    rows: StagedVec<Option<Decoded<ReferenceDescription>>>,
    front: usize,
}

impl ReferenceQueue {
    pub(crate) fn new(budget: &ByteBudget) -> EncodingResult<Self> {
        Ok(Self {
            rows: StagedVec::new(&DecodeScope::new(budget), usize::MAX)?,
            front: 0,
        })
    }

    pub(crate) fn push(&mut self, value: Decoded<ReferenceDescription>) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            value.allocation_budget(),
            self.rows.allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Browse reference belongs to another domain",
            ));
        }
        self.rows.push_with(|| Ok(Some(value)))
    }

    pub(crate) fn pop_front(&mut self) -> Option<Decoded<ReferenceDescription>> {
        let row = self.rows.as_mut().get_mut(self.front)?.take();
        self.front += 1;
        row
    }

    pub(crate) fn pop_back(&mut self) -> Option<Decoded<ReferenceDescription>> {
        if self.is_empty() {
            return None;
        }
        self.rows
            .swap_remove(self.rows.as_slice().len() - 1)
            .flatten()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.front == self.rows.as_slice().len()
    }

    pub(crate) fn allocation_budget(&self) -> &ByteBudget {
        self.rows.allocation_budget()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua_types::{ExpandedNodeId, NodeId};

    #[test]
    fn real_reference_backlog_preserves_both_ends_and_final_capacity_credit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(16 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut queue = ReferenceQueue::new(&budget)?;
        for name in ["first", "middle", "last"] {
            let value = ReferenceDescription {
                node_id: ExpandedNodeId::new(NodeId::new(1, name)),
                ..Default::default()
            };
            queue.push(Decoded::cloned(&value, DecodeScope::new(&budget))?)?;
        }
        let value = queue.pop_back().ok_or("missing last reference")?;
        assert_eq!(value.node_id.node_id, NodeId::new(1, "last"));
        drop(value);
        let value = queue.pop_front().ok_or("missing first reference")?;
        assert_eq!(value.node_id.node_id, NodeId::new(1, "first"));
        drop(value);
        let value = queue.pop_back().ok_or("missing middle reference")?;
        assert_eq!(value.node_id.node_id, NodeId::new(1, "middle"));
        drop(value);
        assert!(queue.is_empty());
        assert!(queue.pop_front().is_none());
        assert!(queue.pop_back().is_none());
        assert!(
            budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"),
            "consumed rows returned still-live queue capacity credit"
        );
        drop(queue);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
