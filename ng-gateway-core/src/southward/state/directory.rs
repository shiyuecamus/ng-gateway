//! Parameterized 32-way structural-sharing CoW directory tree over 64-point leaf pages.
//!
//! Unpopulated slot ranges allocate no pages (`None` subtrees). Each batch update
//! deduplicates touched pages, reserves every new `PreparedShared<StatePage<P>>`
//! and `PreparedShared<BranchNode<F, P>>` from `ByteBudget` upfront before mutating
//! anything, copies each affected page at most once, and shares every untouched
//! subtree via O(1) `Shared::clone()`.

use super::pages::{SlotState, StatePage, DEFAULT_PAGE_SIZE};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{PreparedShared, Shared},
};
use std::{
    array,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    ops::Range,
};

/// Default fanout of internal directory nodes (`32`-way branching).
pub(crate) const DEFAULT_BRANCH_FANOUT: usize = 32;

/// One slot mutation targeted at a concrete channel-local slot offset.
#[derive(Clone, Debug)]
pub(crate) struct SlotMutation {
    /// Channel-local dense slot index.
    pub(crate) local_slot: u32,
    /// Fully projected replacement slot state.
    pub(crate) state: SlotState,
}

/// Internal directory node referencing up to `F` child subtrees (`F <= 64`).
#[derive(Clone, Debug)]
pub(crate) struct BranchNode<
    const F: usize = DEFAULT_BRANCH_FANOUT,
    const P: usize = DEFAULT_PAGE_SIZE,
> {
    /// Bitmask of populated child slots in `0..F`.
    pub(crate) child_mask: u64,
    /// Fixed array of optional child subtrees (`None` = empty subtree).
    pub(crate) children: [Option<StateNode<F, P>>; F],
}

impl<const F: usize, const P: usize> BranchNode<F, P> {
    fn empty() -> Self {
        Self {
            child_mask: 0,
            children: array::from_fn(|_| None),
        }
    }

    fn set_child(&mut self, index: usize, child: StateNode<F, P>) {
        self.children[index] = Some(child);
        self.child_mask |= 1u64 << index;
    }
}

/// Structural-sharing tree node (either a leaf [`StatePage`] or an internal [`BranchNode`]).
#[derive(Clone, Debug)]
pub(crate) enum StateNode<
    const F: usize = DEFAULT_BRANCH_FANOUT,
    const P: usize = DEFAULT_PAGE_SIZE,
> {
    /// Leaf 64-point page.
    Leaf(Shared<StatePage<P>>),
    /// Internal `F`-way directory branch.
    Branch(Shared<BranchNode<F, P>>),
}

impl<const F: usize, const P: usize> StateNode<F, P> {
    /// Fast pointer identity check enabling O(1) skip of unchanged subtrees during diffs.
    #[cfg(test)]
    pub(crate) fn ptr_eq(left: &Self, right: &Self) -> bool {
        match (left, right) {
            (Self::Leaf(a), Self::Leaf(b)) => Shared::ptr_eq(a, b),
            (Self::Branch(a), Self::Branch(b)) => Shared::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// Pre-reserved physical allocations required for an infallible CoW tree commit.
struct ReservedNodes<const F: usize, const P: usize> {
    leaves: Vec<PreparedShared<StatePage<P>>>,
    branches: Vec<PreparedShared<BranchNode<F, P>>>,
}

impl<const F: usize, const P: usize> ReservedNodes<F, P> {
    fn reserve(budget: &ByteBudget, leaf_count: usize, branch_count: usize) -> StdResult<Self> {
        let mut leaves = Vec::new();
        leaves
            .try_reserve_exact(leaf_count)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        for _ in 0..leaf_count {
            leaves.push(PreparedShared::try_new(budget)?);
        }
        let mut branches = Vec::new();
        branches
            .try_reserve_exact(branch_count)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        for _ in 0..branch_count {
            branches.push(PreparedShared::try_new(budget)?);
        }
        Ok(Self { leaves, branches })
    }

    fn init_leaf(&mut self, page: StatePage<P>) -> StdResult<Shared<StatePage<P>>> {
        let slot = self.leaves.pop().ok_or(StdErrorKind::OutOfMemory)?;
        slot.initialize(page)
    }

    fn init_branch(&mut self, node: BranchNode<F, P>) -> StdResult<Shared<BranchNode<F, P>>> {
        let slot = self.branches.pop().ok_or(StdErrorKind::OutOfMemory)?;
        slot.initialize(node)
    }
}

/// Persistent structural-sharing tree storing all point slots of one channel.
#[derive(Clone, Debug)]
pub(crate) struct StateTree<
    const F: usize = DEFAULT_BRANCH_FANOUT,
    const P: usize = DEFAULT_PAGE_SIZE,
> {
    /// Total addressable point slots in this channel activation.
    capacity: u32,
    /// Tree height (`0` = root is a `Leaf`, `h >= 1` = `h` branch levels above leaves).
    height: u8,
    /// Optional root node (`None` when zero points have been populated yet).
    root: Option<StateNode<F, P>>,
}

impl<const F: usize, const P: usize> StateTree<F, P> {
    /// Construct an empty tree sized for `capacity` point slots.
    pub(crate) fn empty(capacity: u32) -> Self {
        let height = compute_height::<F, P>(capacity);
        Self {
            capacity,
            height,
            root: None,
        }
    }

    /// Return the fixed height of this tree (`0` = single leaf page).
    #[cfg(test)]
    pub(crate) fn height(&self) -> u8 {
        self.height
    }

    /// O(height) lock-free lookup of a single populated slot.
    pub(crate) fn get(&self, local_slot: u32) -> Option<&SlotState> {
        if local_slot >= self.capacity {
            return None;
        }
        let mut node = self.root.as_ref()?;
        let page_idx = (local_slot as usize) / P;
        let offset = (local_slot as usize) % P;
        let mut level = self.height;
        while level > 0 {
            let stride = branch_stride::<F>(level - 1);
            let child_idx = (page_idx / stride) % F;
            match node {
                StateNode::Branch(branch) => {
                    node = branch.children[child_idx].as_ref()?;
                }
                StateNode::Leaf(_) => return None,
            }
            level -= 1;
        }
        match node {
            StateNode::Leaf(page) => page.get(offset),
            StateNode::Branch(_) => None,
        }
    }

    /// Visit every populated slot whose `local_slot` lies inside `range` in ascending order.
    pub(crate) fn for_each_in_range(
        &self,
        range: Range<u32>,
        mut visit: impl FnMut(u32, &SlotState),
    ) {
        let start = range.start.min(self.capacity);
        let end = range.end.min(self.capacity);
        if start >= end {
            return;
        }
        let Some(root) = self.root.as_ref() else {
            return;
        };
        visit_subtree::<F, P>(
            root,
            self.height,
            0,
            start as usize,
            end as usize,
            &mut visit,
        );
    }

    /// Visit every slot in `range` whose state differs between `base` and `self`.
    ///
    /// Identical `BranchNode` and `StatePage` pointers are skipped in O(1),
    /// yielding O(changed_pages) delta computation for WS and northward observers.
    #[cfg(test)]
    pub(crate) fn diff_range(
        &self,
        base: &Self,
        range: Range<u32>,
        mut visit: impl FnMut(u32, &SlotState),
    ) {
        let start = range.start.min(self.capacity);
        let end = range.end.min(self.capacity);
        if start >= end {
            return;
        }
        let Some(cur_root) = self.root.as_ref() else {
            return;
        };
        match base.root.as_ref() {
            Some(base_root) if base.height == self.height => {
                diff_subtrees::<F, P>(
                    cur_root,
                    Some(base_root),
                    self.height,
                    0,
                    start as usize,
                    end as usize,
                    &mut visit,
                );
            }
            _ => {
                visit_subtree::<F, P>(
                    cur_root,
                    self.height,
                    0,
                    start as usize,
                    end as usize,
                    &mut visit,
                );
            }
        }
    }

    /// Apply a batch of mutations atomically using structural sharing.
    ///
    /// Mutations are sorted by `local_slot` (deduplicated keeping the final entry
    /// if a caller supplies duplicate slots), every affected page is copied ONCE,
    /// and all new nodes are reserved in `budget` before building the replacement tree.
    pub(crate) fn apply_batch(
        &self,
        budget: &ByteBudget,
        mut mutations: Vec<SlotMutation>,
        accepted_ns: i64,
    ) -> StdResult<Self> {
        if mutations.is_empty() {
            return Ok(self.clone());
        }
        mutations.sort_by_key(|item| item.local_slot);
        // Reject out-of-range slots before reserving anything.
        if mutations
            .last()
            .is_some_and(|item| item.local_slot >= self.capacity)
        {
            return Err(StdErrorKind::InvalidInput.into());
        }

        // Count exact distinct touched leaf pages and internal branch nodes upfront.
        let (leaf_count, branch_count) = count_affected_nodes::<F, P>(self.height, &mutations);
        let mut pool = ReservedNodes::<F, P>::reserve(budget, leaf_count, branch_count)?;
        let next_root = update_subtree::<F, P>(
            self.root.as_ref(),
            self.height,
            0,
            &mutations,
            accepted_ns,
            &mut pool,
        )?;
        Ok(Self {
            capacity: self.capacity,
            height: self.height,
            root: Some(next_root),
        })
    }
}

fn compute_height<const F: usize, const P: usize>(capacity: u32) -> u8 {
    let pages = (capacity as usize).div_ceil(P).max(1);
    let mut covered = 1usize;
    let mut height = 0u8;
    while covered < pages {
        covered = covered.saturating_mul(F);
        height = height.saturating_add(1);
    }
    height
}

fn branch_stride<const F: usize>(sub_height: u8) -> usize {
    let mut stride = 1usize;
    for _ in 0..sub_height {
        stride = stride.saturating_mul(F);
    }
    stride
}

fn count_affected_nodes<const F: usize, const P: usize>(
    height: u8,
    sorted_mutations: &[SlotMutation],
) -> (usize, usize) {
    let mut distinct_pages = 0usize;
    let mut prev_page = usize::MAX;
    for item in sorted_mutations {
        let page = (item.local_slot as usize) / P;
        if page != prev_page {
            distinct_pages += 1;
            prev_page = page;
        }
    }
    let mut branch_count = 0usize;
    for level in 1..=height {
        let pages_per_node = branch_stride::<F>(level);
        let mut prev_group = usize::MAX;
        for item in sorted_mutations {
            let group = ((item.local_slot as usize) / P) / pages_per_node;
            if group != prev_group {
                branch_count += 1;
                prev_group = group;
            }
        }
    }
    (distinct_pages, branch_count)
}

fn update_subtree<const F: usize, const P: usize>(
    current: Option<&StateNode<F, P>>,
    level: u8,
    base_page: usize,
    slice: &[SlotMutation],
    accepted_ns: i64,
    pool: &mut ReservedNodes<F, P>,
) -> StdResult<StateNode<F, P>> {
    if level == 0 {
        let mut page = match current {
            Some(StateNode::Leaf(existing)) => (**existing).clone(),
            _ => StatePage::<P>::empty(),
        };
        page.last_batch_accepted_ns = accepted_ns;
        for item in slice {
            let offset = (item.local_slot as usize) % P;
            page.set(offset, item.state.clone());
        }
        return pool.init_leaf(page).map(StateNode::Leaf);
    }

    let mut branch = match current {
        Some(StateNode::Branch(existing)) => (**existing).clone(),
        _ => BranchNode::<F, P>::empty(),
    };
    let child_pages = branch_stride::<F>(level - 1);
    let mut cursor = 0usize;
    while cursor < slice.len() {
        let page_idx = (slice[cursor].local_slot as usize) / P;
        let child_idx = (page_idx - base_page) / child_pages;
        let child_base_page = base_page + child_idx * child_pages;
        let child_end_page = child_base_page + child_pages;
        let mut end = cursor + 1;
        while end < slice.len() && ((slice[end].local_slot as usize) / P) < child_end_page {
            end += 1;
        }
        let next_child = update_subtree::<F, P>(
            branch.children[child_idx].as_ref(),
            level - 1,
            child_base_page,
            &slice[cursor..end],
            accepted_ns,
            pool,
        )?;
        branch.set_child(child_idx, next_child);
        cursor = end;
    }
    pool.init_branch(branch).map(StateNode::Branch)
}

fn visit_subtree<const F: usize, const P: usize>(
    node: &StateNode<F, P>,
    level: u8,
    base_page: usize,
    start_slot: usize,
    end_slot: usize,
    visit: &mut impl FnMut(u32, &SlotState),
) {
    match node {
        StateNode::Leaf(page) => {
            let page_start = base_page * P;
            let page_end = page_start + P;
            if end_slot <= page_start || start_slot >= page_end {
                return;
            }
            let local_start = start_slot.saturating_sub(page_start);
            let local_end = (end_slot - page_start).min(P);
            page.for_each_present_in_window(local_start, local_end, |offset, slot| {
                visit((page_start + offset) as u32, slot);
            });
        }
        StateNode::Branch(branch) => {
            let child_pages = branch_stride::<F>(level - 1);
            let child_slots = child_pages * P;
            let mut mask = branch.child_mask;
            while mask != 0 {
                let child_idx = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let child_base_page = base_page + child_idx * child_pages;
                let child_start = child_base_page * P;
                let child_end = child_start + child_slots;
                if end_slot <= child_start || start_slot >= child_end {
                    continue;
                }
                if let Some(child) = branch.children[child_idx].as_ref() {
                    visit_subtree::<F, P>(
                        child,
                        level - 1,
                        child_base_page,
                        start_slot,
                        end_slot,
                        visit,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
fn diff_subtrees<const F: usize, const P: usize>(
    current: &StateNode<F, P>,
    base: Option<&StateNode<F, P>>,
    level: u8,
    base_page: usize,
    start_slot: usize,
    end_slot: usize,
    visit: &mut impl FnMut(u32, &SlotState),
) {
    if let Some(base_node) = base {
        if StateNode::ptr_eq(current, base_node) {
            return;
        }
    }
    match (current, base) {
        (StateNode::Leaf(cur_page), Some(StateNode::Leaf(base_page_ref))) => {
            let page_start = base_page * P;
            let page_end = page_start + P;
            if end_slot <= page_start || start_slot >= page_end {
                return;
            }
            let local_start = start_slot.saturating_sub(page_start);
            let local_end = (end_slot - page_start).min(P);
            cur_page.for_each_present_in_window(local_start, local_end, |offset, cur_slot| {
                let changed = match base_page_ref.get(offset) {
                    Some(prev_slot) => cur_slot.revisions != prev_slot.revisions,
                    None => true,
                };
                if changed {
                    visit((page_start + offset) as u32, cur_slot);
                }
            });
        }
        (StateNode::Leaf(_), _) => {
            visit_subtree::<F, P>(current, 0, base_page, start_slot, end_slot, visit);
        }
        (StateNode::Branch(cur_branch), base_opt) => {
            let base_branch = match base_opt {
                Some(StateNode::Branch(branch)) => Some(branch),
                _ => None,
            };
            let child_pages = branch_stride::<F>(level - 1);
            let child_slots = child_pages * P;
            let mut mask = cur_branch.child_mask;
            while mask != 0 {
                let child_idx = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let child_base_page = base_page + child_idx * child_pages;
                let child_start = child_base_page * P;
                let child_end = child_start + child_slots;
                if end_slot <= child_start || start_slot >= child_end {
                    continue;
                }
                if let Some(child) = cur_branch.children[child_idx].as_ref() {
                    let base_child = base_branch.and_then(|b| b.children[child_idx].as_ref());
                    diff_subtrees::<F, P>(
                        child,
                        base_child,
                        level - 1,
                        child_base_page,
                        start_slot,
                        end_slot,
                        visit,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SlotMutation, StateTree};
    use crate::southward::state::pages::{SlotState, SlotValue};
    use ng_gateway_models::snapshot::RevisionPair;
    use ng_gateway_runtime::admission::ByteBudget;

    fn budget(extra: usize) -> ByteBudget {
        let root = ByteBudget::control_bytes().expect("root");
        ByteBudget::try_new(root + extra).expect("budget")
    }

    fn scalar_slot(value: u16, rev: u64) -> SlotState {
        let mut slot = SlotState::empty();
        slot.value = SlotValue::UInt16(value);
        slot.revisions = RevisionPair {
            semantic: rev,
            observation: rev,
        };
        slot
    }

    #[test]
    fn sparse_update_shares_untouched_pages_and_old_reader_accounts_physical_bytes() {
        let b = budget(1024 * 1024);
        let root_used = b.used_bytes();
        let empty = StateTree::<32, 64>::empty(4096);
        assert_eq!(empty.height(), 2);

        // Populate 200 points across 4 pages.
        let initial_muts: Vec<SlotMutation> = (0..200u32)
            .map(|slot| SlotMutation {
                local_slot: slot,
                state: scalar_slot(slot as u16, 1),
            })
            .collect();
        let v1 = empty.apply_batch(&b, initial_muts, 100).expect("v1");
        let used_v1 = b.used_bytes();
        assert!(used_v1 > root_used);

        // Update 1 point on page 0 while keeping v1 alive (simulating an old reader).
        let v2 = v1
            .apply_batch(
                &b,
                vec![SlotMutation {
                    local_slot: 5,
                    state: scalar_slot(999, 2),
                }],
                200,
            )
            .expect("v2");
        let used_both = b.used_bytes();
        // v2 copied only 1 leaf + path branches, NOT all 4 pages; both versions stay billed.
        assert!(used_both > used_v1);
        assert_eq!(v1.get(5).expect("v1 slot 5").revisions.semantic, 1);
        assert_eq!(v2.get(5).expect("v2 slot 5").revisions.semantic, 2);
        assert_eq!(v2.get(150).expect("v2 slot 150").revisions.semantic, 1);

        // Diff v2 against v1 must emit ONLY slot 5.
        let mut diffed = Vec::new();
        v2.diff_range(&v1, 0..200, |slot, state| {
            diffed.push((slot, state.revisions.semantic))
        });
        assert_eq!(diffed, vec![(5, 2)]);

        // Dropping old reader v1 returns its exclusively held old page/branch bytes.
        drop(v1);
        let used_v2_only = b.used_bytes();
        assert_eq!(used_v2_only, used_v1);

        drop(v2);
        assert_eq!(b.used_bytes(), root_used);
    }

    #[test]
    fn exhausted_budget_fails_closed_without_partial_commit() {
        let b = budget(64 * 1024);
        let t0 = StateTree::<32, 64>::empty(256);
        let t1 = t0
            .apply_batch(
                &b,
                vec![SlotMutation {
                    local_slot: 0,
                    state: scalar_slot(11, 1),
                }],
                10,
            )
            .expect("t1");
        // Pin nearly all remaining budget so a second page + branch cannot fit.
        let remaining = b.limit().saturating_sub(b.used_bytes());
        let _pin = b.reserve(remaining.saturating_sub(64)).expect("pin");
        let failed = t1.apply_batch(
            &b,
            vec![
                SlotMutation {
                    local_slot: 0,
                    state: scalar_slot(22, 2),
                },
                SlotMutation {
                    local_slot: 128,
                    state: scalar_slot(33, 1),
                },
            ],
            20,
        );
        assert!(failed.is_err());
        assert_eq!(t1.get(0).expect("slot 0 intact").revisions.semantic, 1);
        assert!(t1.get(128).is_none());
    }
}
