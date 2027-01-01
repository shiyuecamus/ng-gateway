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
    allocation::{Buffer, BufferIntoIter, PreparedShared, Shared},
};
use std::{
    array,
    borrow::{Borrow, BorrowMut},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    ops::{ControlFlow, Range},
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

impl SlotMutation {
    /// The dense device range bounds the search. A final large device costs a
    /// single check, and a singleton never probes the rest of the channel.
    pub(super) fn device_prefix<T: Borrow<Self>>(updates: &[T], end: u32) -> usize {
        let Some(first) = updates.first() else {
            return 0;
        };
        let upper = updates
            .len()
            .min(end.saturating_sub(first.borrow().local_slot) as usize);
        if upper <= 1 {
            return upper;
        }
        let inside = |item: &T| item.borrow().local_slot < end;
        if inside(&updates[upper - 1]) {
            return upper;
        }
        1 + updates[1..upper - 1]
            .iter()
            .take_while(|item| inside(item))
            .count()
    }

    /// Producer-order handoffs are already captured. A complete dense span
    /// (including interleaved missing points) is a permutation of its own slots.
    /// Return false only for a sparse permutation that requires comparison sorting.
    /// In that case the input remains unchanged for the caller.
    fn arrange_runs<T: BorrowMut<Self>>(updates: &mut [T]) -> StdResult<bool> {
        let Some(split) = updates
            .windows(2)
            .position(|pair| pair[0].borrow().local_slot > pair[1].borrow().local_slot)
            .map(|i| i + 1)
        else {
            return Ok(true);
        };
        // The missing run may straddle unpolled write-only slots. Insert it
        // once when its whole range fits one gap between observed samples.
        let tail = &updates[split..];
        let first = tail[0].borrow().local_slot;
        let pivot = updates[..split].partition_point(|entry| entry.borrow().local_slot < first);
        if updates[updates.len() - 1].borrow().local_slot < updates[pivot].borrow().local_slot
            && tail.is_sorted_by_key(|entry| entry.borrow().local_slot)
        {
            let count = tail.len();
            updates[pivot..].rotate_right(count);
            return Ok(true);
        }
        let (low, high) = updates.iter().fold((u32::MAX, 0), |(low, high), item| {
            let slot = item.borrow().local_slot;
            (low.min(slot), high.max(slot))
        });
        if (high - low) as usize != updates.len() - 1 {
            return Ok(false);
        }
        Self::place(updates, low)?;
        Ok(true)
    }

    /// A dense channel can never address u32::MAX. Temporary empty positions
    /// allow the same cycle placement to handle cold, unpopulated slots.
    pub(super) fn place<T: BorrowMut<Self>>(updates: &mut [T], low: u32) -> StdResult<()> {
        for i in 0..updates.len() {
            loop {
                let local = updates[i].borrow().local_slot;
                if local == u32::MAX {
                    break;
                }
                let target = local.checked_sub(low).ok_or(StdErrorKind::InvalidInput)? as usize;
                if target == i {
                    break;
                }
                if updates
                    .get(target)
                    .is_none_or(|other| other.borrow().local_slot == local)
                {
                    return Err(StdErrorKind::InvalidInput.into());
                }
                updates.swap(i, target);
            }
        }
        Ok(())
    }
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
    leaves: BufferIntoIter<PreparedShared<StatePage<P>>>,
    branches: BufferIntoIter<PreparedShared<BranchNode<F, P>>>,
}

impl<const F: usize, const P: usize> ReservedNodes<F, P> {
    fn reserve(budget: &ByteBudget, leaf_count: usize, branch_count: usize) -> StdResult<Self> {
        let mut leaves = Buffer::try_with_capacity(budget, leaf_count)?;
        let mut branches = Buffer::try_with_capacity(budget, branch_count)?;
        for _ in 0..leaf_count {
            let leaf = PreparedShared::try_new(budget)?;
            leaves.try_push_with(|| leaf)?;
        }
        for _ in 0..branch_count {
            let branch = PreparedShared::try_new(budget)?;
            branches.try_push_with(|| branch)?;
        }
        Ok(Self {
            leaves: leaves.into_iter(),
            branches: branches.into_iter(),
        })
    }

    fn init_leaf(&mut self, page: StatePage<P>) -> StdResult<Shared<StatePage<P>>> {
        let slot = self.leaves.next().ok_or(StdErrorKind::OutOfMemory)?;
        slot.initialize(page)
    }

    fn init_branch(&mut self, node: BranchNode<F, P>) -> StdResult<Shared<BranchNode<F, P>>> {
        let slot = self.branches.next().ok_or(StdErrorKind::OutOfMemory)?;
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
        self.leaf(local_slot)?.get(local_slot as usize % P)
    }

    /// A filtered reader consults only the slots in its original grant.
    pub(super) fn last_loss(&self, local_slot: u32) -> u64 {
        self.leaf(local_slot)
            .map_or(0, |page| page.last_loss[local_slot as usize % P])
    }

    fn leaf(&self, local_slot: u32) -> Option<&StatePage<P>> {
        if local_slot >= self.capacity {
            return None;
        }
        let mut node = self.root.as_ref()?;
        let page_idx = (local_slot as usize) / P;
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
            StateNode::Leaf(page) => Some(page),
            StateNode::Branch(_) => None,
        }
    }

    /// Visit every populated slot whose `local_slot` lies inside `range` in ascending order.
    pub(crate) fn for_each_in_range(
        &self,
        range: Range<u32>,
        mut visit: impl FnMut(u32, &SlotState),
    ) {
        self.visit_since(range, None, |slot, state| {
            visit(slot, state);
            ControlFlow::Continue(())
        });
    }

    /// Visit populated points newer than a cursor, pruning unmodified branches and pages.
    pub(crate) fn visit_since(
        &self,
        range: Range<u32>,
        since: Option<u64>,
        mut visit: impl FnMut(u32, &SlotState) -> ControlFlow<()>,
    ) -> usize {
        self.walk(range, since, false, |item| {
            if let RangeItem::Point(slot, state) = item {
                return visit(slot, state);
            }
            ControlFlow::Continue(())
        })
    }

    /// Count points in each scope using subtree totals for fully covered regions.
    pub(crate) fn counts(&self, range: Range<u32>, since: Option<u64>) -> [usize; 4] {
        let mut totals = [0; 4];
        self.walk(range, since, since.is_none(), |item| {
            match item {
                RangeItem::Totals(counts) => {
                    for (total, count) in totals.iter_mut().zip(counts) {
                        *total += count as usize;
                    }
                }
                RangeItem::Point(_, state) => totals[state.flags.scope().index()] += 1,
            }
            ControlFlow::Continue(())
        });
        totals
    }

    fn walk(
        &self,
        range: Range<u32>,
        since: Option<u64>,
        aggregate: bool,
        mut visit: impl FnMut(RangeItem<'_>) -> ControlFlow<()>,
    ) -> usize {
        if let Some(root) = &self.root {
            let mut query = RangeQuery {
                inspected: 0,
                slots: range.start as usize..range.end as usize,
                since,
                aggregate,
            };
            let _outcome = query.visit(root, self.height, 0, &mut visit);
            return query.inspected;
        }
        0
    }

    /// Apply a batch of mutations atomically using structural sharing.
    ///
    /// Ordered updates need no sorting. Repeated slots are rejected before
    /// publication. Every affected page is copied at most once,
    /// and all new nodes are reserved in `budget` before building the replacement tree.
    pub(crate) fn apply_batch<T: BorrowMut<SlotMutation>>(
        &self,
        budget: &ByteBudget,
        mutations: &mut [T],
        accepted_ns: i64,
    ) -> StdResult<Self> {
        if mutations.is_empty() {
            return Ok(self.clone());
        }
        if !SlotMutation::arrange_runs(mutations)? {
            mutations.sort_unstable_by_key(|item| item.borrow().local_slot);
        }
        if mutations
            .windows(2)
            .any(|pair| pair[0].borrow().local_slot == pair[1].borrow().local_slot)
        {
            return Err(StdErrorKind::InvalidInput.into());
        }
        // Reject out-of-range slots before reserving anything.
        if mutations
            .last()
            .is_some_and(|item| item.borrow().local_slot >= self.capacity)
        {
            return Err(StdErrorKind::InvalidInput.into());
        }

        // Count exact distinct touched leaf pages and internal branch nodes upfront.
        let (leaf_count, branch_count) = count_affected_nodes::<F, P, T>(self.height, mutations);
        let mut pool = ReservedNodes::<F, P>::reserve(budget, leaf_count, branch_count)?;
        let next_root = update_subtree::<F, P, T>(
            self.root.as_ref(),
            self.height,
            0,
            mutations,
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

fn count_affected_nodes<const F: usize, const P: usize, T: BorrowMut<SlotMutation>>(
    height: u8,
    sorted_mutations: &[T],
) -> (usize, usize) {
    let mut distinct_pages = 0usize;
    let mut prev_page = usize::MAX;
    for item in sorted_mutations {
        let page = (item.borrow().local_slot as usize) / P;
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
            let group = ((item.borrow().local_slot as usize) / P) / pages_per_node;
            if group != prev_group {
                branch_count += 1;
                prev_group = group;
            }
        }
    }
    (distinct_pages, branch_count)
}

fn update_subtree<const F: usize, const P: usize, T: BorrowMut<SlotMutation>>(
    current: Option<&StateNode<F, P>>,
    level: u8,
    base_page: usize,
    slice: &mut [T],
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
            let item = item.borrow_mut();
            let offset = (item.local_slot as usize) % P;
            page.set(offset, mem::take(&mut item.state));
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
        let page_idx = (slice[cursor].borrow().local_slot as usize) / P;
        let child_idx = (page_idx - base_page) / child_pages;
        let child_base_page = base_page + child_idx * child_pages;
        let child_end_page = child_base_page + child_pages;
        let mut end = cursor + 1;
        while end < slice.len() && ((slice[end].borrow().local_slot as usize) / P) < child_end_page
        {
            end += 1;
        }
        let next_child = update_subtree::<F, P, T>(
            branch.children[child_idx].as_ref(),
            level - 1,
            child_base_page,
            &mut slice[cursor..end],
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
        emit: &mut impl FnMut(RangeItem<'_>) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let end = base.saturating_add(branch_stride::<F>(level).saturating_mul(P));
        if end <= self.slots.start || base >= self.slots.end {
            return ControlFlow::Continue(());
        }
        let (latest, counts) = node.summary();
        if self.since.is_some_and(|cursor| latest <= cursor) {
            return ControlFlow::Continue(());
        }
        if self.aggregate && self.slots.start <= base && end <= self.slots.end {
            return emit(RangeItem::Totals(counts));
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
                        return emit(RangeItem::Point((base + offset) as u32, state));
                    }
                    ControlFlow::Continue(())
                },
            ),
            StateNode::Branch(branch) => {
                let stride = branch_stride::<F>(level - 1) * P;
                let first = self.slots.start.saturating_sub(base) / stride;
                let end = (self.slots.end - base).div_ceil(stride).min(F);
                let upper = if end >= 64 {
                    u64::MAX
                } else {
                    (1u64 << end) - 1
                };
                let mut mask = branch.child_mask & upper & (u64::MAX << first);
                while mask != 0 {
                    let i = mask.trailing_zeros() as usize;
                    mask &= mask - 1;
                    if let Some(child) = &branch.children[i] {
                        self.visit(child, level - 1, base + i * stride, emit)?;
                    }
                }
                ControlFlow::Continue(())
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
    use std::{
        borrow::Borrow,
        cell::Cell,
        io::{ErrorKind as StdErrorKind, Result as StdResult},
        ops::ControlFlow,
        ptr,
    };

    impl<const F: usize, const P: usize> StateTree<F, P> {
        /// Replay the actual producer order, then compare live page identities across the
        /// publication. Holding both versions excludes allocator address reuse.
        pub(crate) fn check_publication(
            &self,
            previous: &Self,
            slots: impl IntoIterator<Item = u32>,
            expected_copies: usize,
        ) -> StdResult<()> {
            let mut updates: Vec<_> = slots
                .into_iter()
                .map(|local_slot| SlotMutation {
                    local_slot,
                    state: SlotState::empty(),
                })
                .collect();
            assert!(!updates.is_empty());
            assert!(SlotMutation::arrange_runs(&mut updates)?);
            assert!(updates
                .windows(2)
                .all(|p| p[0].local_slot < p[1].local_slot));
            assert_eq!(self.capacity, previous.capacity);
            let mut copies = 0;
            for start in (0..self.capacity).step_by(P) {
                let cold = previous.leaf(start);
                let hot = self.leaf(start);
                let dirty = updates
                    .iter()
                    .any(|u| u.local_slot as usize / P == start as usize / P);
                match (cold, hot) {
                    (Some(a), Some(b)) => {
                        assert_eq!(!ptr::eq(a, b), dirty, "wrong retained leaf at {start}");
                        copies += usize::from(dirty);
                    }
                    (None, Some(_)) => assert!(dirty),
                    (None, None) => assert!(!dirty),
                    (Some(_), None) => panic!("lost occupied page at {start}"),
                }
            }
            assert_eq!(copies, expected_copies);
            Ok(())
        }
    }

    #[test]
    fn scattered_runs_keep_the_complete_input_for_ordering() -> StdResult<()> {
        let mut updates = [8, 1, 10, 4].map(|local_slot| SlotMutation {
            local_slot,
            state: SlotState::empty(),
        });
        assert!(!SlotMutation::arrange_runs(&mut updates)?);
        assert_eq!(updates.each_ref().map(|m| m.local_slot), [8, 1, 10, 4]);
        Ok(())
    }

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
    fn dense_device_prefix_checks_only_its_edges() {
        struct Counted<'a> {
            mutation: SlotMutation,
            reads: &'a Cell<usize>,
        }
        impl Borrow<SlotMutation> for Counted<'_> {
            fn borrow(&self) -> &SlotMutation {
                self.reads.set(self.reads.get() + 1);
                &self.mutation
            }
        }
        let reads = Cell::new(0);
        let inputs = (0..2048)
            .map(|local_slot| Counted {
                mutation: SlotMutation {
                    local_slot,
                    state: scalar_slot(7, 1),
                },
                reads: &reads,
            })
            .collect::<Vec<_>>();
        for end in [1, 1024, 2048] {
            assert_eq!(SlotMutation::device_prefix(&inputs, end), end as usize);
            assert!(reads.take() <= 2);
        }
        assert_eq!(SlotMutation::device_prefix(&inputs[100..], 100), 0);
    }

    #[test]
    fn sparse_delta_inspects_only_the_modified_leaf_in_a_populated_large_device() -> StdResult<()> {
        let points = 100_000;
        let budget = budget(96 * 1024 * 1024);
        let base = StateTree::<32, 64>::empty(points).apply_batch(
            &budget,
            &mut (0..points)
                .map(|local_slot| SlotMutation {
                    local_slot,
                    state: scalar_slot(10, 1),
                })
                .collect::<Vec<_>>(),
            1,
        )?;
        let current = base.apply_batch(
            &budget,
            &mut [SlotMutation {
                local_slot: points - 12,
                state: scalar_slot(11, 2),
            }],
            2,
        )?;
        let mut changed = Vec::new();
        let inspected = current.visit_since(0..points, Some(1), |slot, _| {
            changed.push(slot);
            ControlFlow::Continue(())
        });
        assert_eq!(changed, [points - 12]);
        assert!(inspected <= 64);
        assert_eq!(
            current.counts(0..points, None).iter().sum::<usize>(),
            points as usize
        );
        assert_eq!(current.counts(0..points, Some(1)).iter().sum::<usize>(), 1);
        // Count actual leaf inspections. Breaking at the visitor only would
        // inspect the entire suffix on every resumed frame.
        for chunk in [1u32, 20, 100, 500, 1822] {
            let mut next = 0u32;
            let mut total = 0usize;
            while next < points {
                let before = next;
                total += current.visit_since(next..points, None, |index, _| {
                    assert_eq!(index, next);
                    next += 1;
                    if next - before == chunk {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                });
                assert!(next > before);
            }
            assert_eq!(total, points as usize);
        }
        Ok(())
    }

    #[test]
    fn sparse_update_shares_untouched_pages_and_old_reader_accounts_physical_bytes() {
        let b = budget(1024 * 1024);
        let root_used = b.used_bytes();
        let empty = StateTree::<32, 64>::empty(4096);
        assert_eq!(empty.height(), 2);

        // Populate 200 points across 4 pages.
        let mut initial_muts: Vec<SlotMutation> = (0..200u32)
            .map(|slot| SlotMutation {
                local_slot: slot,
                state: scalar_slot(slot as u16, 1),
            })
            .collect();
        let v1 = empty.apply_batch(&b, &mut initial_muts, 100).expect("v1");
        let used_v1 = b.used_bytes();
        assert!(used_v1 > root_used);

        // Update 1 point on page 0 while keeping v1 alive (simulating an old reader).
        let v2 = v1
            .apply_batch(
                &b,
                &mut [SlotMutation {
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
            diffed.push((slot, state.revisions.semantic));
            ControlFlow::Continue(())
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
    fn unordered_cross_page_updates_reject_duplicate_or_out_of_range_slots() -> StdResult<()> {
        let b = budget(1024 * 1024);
        let baseline = b.used_bytes();
        let tree = StateTree::<32, 64>::empty(130);
        let batch = |slots: [u32; 4]| {
            slots
                .into_iter()
                .map(|local_slot| SlotMutation {
                    local_slot,
                    state: scalar_slot(local_slot as u16, 1),
                })
                .collect::<Vec<_>>()
        };
        for invalid in [[129, 63, 0, 63], [64, 130, 63, 0]] {
            assert!(
                matches!(tree.apply_batch(&b, &mut batch(invalid), 100), Err(err) if err.kind()==StdErrorKind::InvalidInput)
            );
            assert_eq!(b.used_bytes(), baseline);
        }
        let valid = tree.apply_batch(&b, &mut batch([129, 63, 0, 64]), 100)?;
        for slot in [0, 63, 64, 129] {
            assert!(
                matches!(valid.get(slot).map(|s| &s.value),Some(SlotValue::UInt16(v)) if u32::from(*v)==slot)
            );
            assert!(tree.get(slot).is_none());
        }
        drop(valid);
        assert_eq!(b.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn exhausted_budget_fails_closed_without_partial_commit() {
        let b = budget(64 * 1024);
        let t0 = StateTree::<32, 64>::empty(256);
        let t1 = t0
            .apply_batch(
                &b,
                &mut [SlotMutation {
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
            &mut [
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
