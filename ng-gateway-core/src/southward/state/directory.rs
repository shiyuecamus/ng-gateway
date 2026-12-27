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
    populated: [u32; 4],
    max_version: u64,
    /// Fixed array of optional child subtrees (`None` = empty subtree).
    pub(crate) children: [Option<StateNode<F, P>>; F],
}

impl<const F: usize, const P: usize> BranchNode<F, P> {
    fn empty() -> Self {
        Self {
            child_mask: 0,
            populated: [0; 4],
            max_version: 0,
            children: array::from_fn(|_| None),
        }
    }

    fn set_child(&mut self, index: usize, child: StateNode<F, P>) {
        let (latest, counts) = child.summary();
        let previous = self.children[index]
            .as_ref()
            .map_or([0; 4], |node| node.summary().1);
        for i in 0..4 {
            self.populated[i] = self.populated[i] - previous[i] + counts[i];
        }
        self.max_version = self.max_version.max(latest);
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
    fn summary(&self) -> (u64, [u32; 4]) {
        match self {
            Self::Leaf(page) => (page.max_version, page.populated),
            Self::Branch(branch) => (branch.max_version, branch.populated),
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

    /// A pure suffix extension at unchanged height shares the entire tree.
    pub(super) fn extend_capacity(&self, capacity: u32) -> Option<Self> {
        (self.capacity <= capacity && self.height == compute_height::<F, P>(capacity)).then(|| {
            Self {
                capacity,
                height: self.height,
                root: self.root.clone(),
            }
        })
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
        self.visit_since(range, None, &mut visit);
    }

    /// Visit populated points newer than a cursor, pruning unmodified branches and pages.
    pub(crate) fn visit_since(
        &self,
        range: Range<u32>,
        since: Option<u64>,
        mut visit: impl FnMut(u32, &SlotState),
    ) -> usize {
        self.walk(range, since, false, |item| {
            if let RangeItem::Point(slot, state) = item {
                visit(slot, state);
            }
        })
    }

    /// Count points in each scope using subtree totals for fully covered regions.
    pub(crate) fn counts(&self, range: Range<u32>, since: Option<u64>) -> [usize; 4] {
        let mut totals = [0; 4];
        self.walk(range, since, since.is_none(), |item| match item {
            RangeItem::Totals(counts) => {
                for (total, count) in totals.iter_mut().zip(counts) {
                    *total += count as usize;
                }
            }
            RangeItem::Point(_, state) => totals[state.flags.scope().index()] += 1,
        });
        totals
    }

    fn walk(
        &self,
        range: Range<u32>,
        since: Option<u64>,
        aggregate: bool,
        mut visit: impl FnMut(RangeItem<'_>),
    ) -> usize {
        if let Some(root) = &self.root {
            let mut query = RangeQuery {
                inspected: 0,
                slots: range.start as usize..range.end as usize,
                since,
                aggregate,
            };
            query.visit(root, self.height, 0, &mut visit);
            return query.inspected;
        }
        0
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

enum RangeItem<'a> {
    Totals([u32; 4]),
    Point(u32, &'a SlotState),
}

struct RangeQuery {
    inspected: usize,
    slots: Range<usize>,
    since: Option<u64>,
    aggregate: bool,
}

impl RangeQuery {
    fn visit<const F: usize, const P: usize>(
        &mut self,
        node: &StateNode<F, P>,
        level: u8,
        base: usize,
        emit: &mut impl FnMut(RangeItem<'_>),
    ) {
        let end = base.saturating_add(branch_stride::<F>(level).saturating_mul(P));
        if end <= self.slots.start || base >= self.slots.end {
            return;
        }
        let (latest, counts) = node.summary();
        if self.since.is_some_and(|cursor| latest <= cursor) {
            return;
        }
        if self.aggregate && self.slots.start <= base && end <= self.slots.end {
            emit(RangeItem::Totals(counts));
            return;
        }
        match node {
            StateNode::Leaf(page) => page.visit_window(
                self.slots.start.saturating_sub(base),
                self.slots.end - base,
                |offset, state| {
                    self.inspected += 1;
                    if self
                        .since
                        .is_none_or(|cursor| state.last_channel_version > cursor)
                    {
                        emit(RangeItem::Point((base + offset) as u32, state));
                    }
                },
            ),
            StateNode::Branch(branch) => {
                let stride = branch_stride::<F>(level - 1) * P;
                let mut mask = branch.child_mask;
                while mask != 0 {
                    let i = mask.trailing_zeros() as usize;
                    mask &= mask - 1;
                    if let Some(child) = &branch.children[i] {
                        self.visit(child, level - 1, base + i * stride, emit);
                    }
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
    use std::io::Result as StdResult;

    fn budget(extra: usize) -> ByteBudget {
        let root = ByteBudget::control_bytes().expect("root");
        ByteBudget::try_new(root + extra).expect("budget")
    }

    fn scalar_slot(value: u16, rev: u64) -> SlotState {
        let mut slot = SlotState::empty();
        slot.value = SlotValue::UInt16(value);
        slot.last_channel_version = rev;
        slot.revisions = RevisionPair {
            semantic: rev,
            observation: rev,
        };
        slot
    }

    #[test]
    fn sparse_delta_inspects_only_the_modified_leaf_in_a_populated_large_device() -> StdResult<()> {
        let points = 100_000;
        let budget = budget(96 * 1024 * 1024);
        let base = StateTree::<32, 64>::empty(points).apply_batch(
            &budget,
            (0..points)
                .map(|local_slot| SlotMutation {
                    local_slot,
                    state: scalar_slot(10, 1),
                })
                .collect(),
            1,
        )?;
        let current = base.apply_batch(
            &budget,
            vec![SlotMutation {
                local_slot: points - 12,
                state: scalar_slot(11, 2),
            }],
            2,
        )?;
        let mut changed = Vec::new();
        let inspected = current.visit_since(0..points, Some(1), |slot, _| changed.push(slot));
        assert_eq!(changed, [points - 12]);
        assert!(inspected <= 64);
        assert_eq!(
            current.counts(0..points, None).iter().sum::<usize>(),
            points as usize
        );
        assert_eq!(current.counts(0..points, Some(1)).iter().sum::<usize>(), 1);
        Ok(())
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
        v2.visit_since(0..200, Some(1), |slot, state| {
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
