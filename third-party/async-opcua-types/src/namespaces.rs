//! Admitted namespace snapshots and bounded NodeSet index remapping.

use crate::{
    array::{values::Values, Array},
    EncodingResult, Error, ExpandedNodeId, NodeId, StatusCode, UAString,
};
use hashbrown::HashMap;
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use std::{alloc::Layout, fmt, sync::Arc};

/// Namespace zero has this URI in every conforming server.
const BASE_URI: &str = "http://opcfoundation.org/UA/";

/// Actual immutable snapshot storage; no public weak handle can detach its charge.
struct NamespaceData {
    /// Vetted hashbrown lookup, excluding the allocation-free standard namespace.
    entries: HashMap<String, u16>,
    /// The next unassigned index; UInt16 exhaustion remains representable.
    next_index: u32,
    /// Last field: variable backing retires before returning aggregate credit.
    lease: ByteLease,
}

/// A base table needs only its domain; variable snapshots carry the domain in their lease.
enum NamespaceBacking {
    /// Allocation-free standard namespace bound to the original domain.
    Base(ByteBudget),
    /// One private shared allocation retains both namespace backing and its original credit.
    Shared(Arc<NamespaceData>),
}

/// A namespace snapshot retains one original admitted owner across all observers.
/// Construct it with the caller's original budget. There is no infallible
/// `Default` that silently constructs a separate root allocation domain.
pub struct NamespaceMap {
    /// Each clone increments exactly one shared owner, without a second budget Arc.
    backing: NamespaceBacking,
}

impl Clone for NamespaceMap {
    fn clone(&self) -> Self {
        Self {
            backing: match &self.backing {
                NamespaceBacking::Base(budget) => NamespaceBacking::Base(budget.clone()),
                NamespaceBacking::Shared(data) => NamespaceBacking::Shared(Arc::clone(data)),
            },
        }
    }
}
impl fmt::Debug for NamespaceMap {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("NamespaceMap")
            .field("entries", &self.len())
            .finish_non_exhaustive()
    }
}
impl NamespaceMap {
    /// Fallibly create the ordinary default root; no infallible Default is retained.
    /// Hosted callers should pass their existing original domain to `new` instead.
    pub fn try_default() -> EncodingResult<Self> {
        let original = ByteBudget::try_new(crate::ContextOwned::DEFAULT_ALLOCATION_BYTES)
            .map_err(|_| Error::from(StatusCode::BadOutOfMemory))?;
        Ok(Self::new(original))
    }

    /// Borrow the actual table while preserving its opaque shared owner.
    fn data(&self) -> Option<&NamespaceData> {
        match &self.backing {
            NamespaceBacking::Base(_) => None,
            NamespaceBacking::Shared(data) => Some(data),
        }
    }

    /// Bind a domain without allocating URI or table backing for namespace zero.
    pub fn new(budget: ByteBudget) -> Self {
        Self {
            backing: NamespaceBacking::Base(budget),
        }
    }

    /// Borrow the domain shared by every actual snapshot observer.
    pub fn allocation_budget(&self) -> &ByteBudget {
        match &self.backing {
            NamespaceBacking::Base(budget) => budget,
            NamespaceBacking::Shared(data) => data.lease.budget(),
        }
    }

    /// Check domain identity, never just a matching numeric limit.
    pub fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        ng_gateway_runtime::admission::ByteBudget::is_same_domain(self.allocation_budget(), budget)
    }

    /// Check whether every original URI still has the same wire index in this snapshot.
    /// Unchanged shared snapshots and the standard-only table need no hash lookups.
    pub fn preserves_indices_of(&self, original: &Self) -> bool {
        match (&self.backing, &original.backing) {
            (_, NamespaceBacking::Base(_)) => true,
            (NamespaceBacking::Shared(current), NamespaceBacking::Shared(previous))
                if Arc::ptr_eq(current, previous) =>
            {
                true
            }
            _ => {
                self.len() >= original.len()
                    && original
                        .iter()
                        .all(|(uri, index)| self.get_index(uri) == Some(index))
            }
        }
    }

    /// Namespace zero and all retained nonstandard declarations.
    pub fn len(&self) -> usize {
        self.data().map_or(1, |data| data.entries.len() + 1)
    }

    /// Every valid map contains the standard namespace.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Borrow declarations without allocating a temporary map or exposing shared ownership.
    pub fn iter(&self) -> impl Clone + Iterator<Item = (&str, u16)> {
        std::iter::once((BASE_URI, 0)).chain(self.data().into_iter().flat_map(|data| {
            data.entries
                .iter()
                .map(|(uri, index)| (uri.as_str(), *index))
        }))
    }

    /// Look up an exact URI without allocating or cloning its backing.
    pub fn get_index(&self, namespace: &str) -> Option<u16> {
        if namespace == BASE_URI {
            return Some(0);
        }
        self.data()?.entries.get(namespace).copied()
    }

    /// Check dense wire tables in constant time while preserving sparse server indexes.
    pub fn contains_index(&self, index: u16) -> bool {
        if index == 0 {
            return true;
        }
        let Some(data) = self.data() else {
            return false;
        };
        if data.entries.len() + 1 == data.next_index as usize {
            return u32::from(index) < data.next_index;
        }
        data.entries.values().any(|entry| *entry == index)
    }

    /// Parse a complete network NamespaceArray using the caller's original domain.
    pub fn from_array(array: &Array, budget: &ByteBudget) -> EncodingResult<Self> {
        if array.dimensions().is_some() {
            return Err(Error::decoding("NamespaceArray must be one-dimensional"));
        }
        let Values::String(values) = array.values() else {
            return Err(Error::decoding("NamespaceArray is not a String array"));
        };
        Self::from_uris(values.as_slice(), budget)
    }

    /// Preserve wire indexes, rejecting invalid identities before snapshot publication.
    pub fn from_uris(values: &[UAString], budget: &ByteBudget) -> EncodingResult<Self> {
        if values.is_empty() || values.len() > usize::from(u16::MAX) + 1 {
            return Err(Error::decoding(
                "NamespaceArray cardinality is outside UInt16 indexes",
            ));
        }
        // Cardinality validation above makes every original wire index representable.
        Self::from_entries(
            values
                .iter()
                .enumerate()
                .map(|(index, value)| (value.as_ref(), index as u16)),
            budget,
        )
    }

    /// Add a declaration using the next available original index, without UInt16 wraparound.
    pub fn add_namespace(&mut self, namespace: &str) -> EncodingResult<u16> {
        if let Some(index) = self.get_index(namespace) {
            return Ok(index);
        }
        let next = self.data().map_or(1, |data| data.next_index);
        let index = u16::try_from(next).map_err(|_| {
            Error::new(StatusCode::BadOutOfRange, "namespace index space exhausted")
        })?;
        self.insert(namespace, index)?;
        Ok(index)
    }

    /// Insert an explicitly assigned server index without renumbering user-visible declarations.
    pub fn insert(&mut self, namespace: &str, index: u16) -> EncodingResult<()> {
        if namespace.is_empty()
            || (index == 0 && namespace != BASE_URI)
            || (namespace == BASE_URI && index != 0)
        {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "invalid namespace URI/index binding",
            ));
        }
        if let Some(existing) = self.get_index(namespace) {
            return if existing == index {
                Ok(())
            } else {
                Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "namespace URI already has another index",
                ))
            };
        }
        if self.contains_index(index) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "namespace index already belongs to another URI",
            ));
        }
        if let NamespaceBacking::Shared(data) = &mut self.backing {
            if let Some(data) = Arc::get_mut(data) {
                return data.insert(namespace, index);
            }
        }
        let replacement = Self::from_entries(
            self.iter().chain(std::iter::once((namespace, index))),
            self.allocation_budget(),
        )?;
        *self = replacement;
        Ok(())
    }

    /// Resolve an expanded identity without copying namespace storage.
    pub fn resolve_node_id<'a>(
        &self,
        id: &'a ExpandedNodeId,
    ) -> Option<std::borrow::Cow<'a, NodeId>> {
        id.try_resolve(self)
    }

    /// Plan and admit the complete shared owner before allocating any variable backing.
    fn from_entries<'a>(
        entries: impl Clone + Iterator<Item = (&'a str, u16)>,
        budget: &ByteBudget,
    ) -> EncodingResult<Self> {
        let mut count = 0usize;
        let mut strings = 0usize;
        let mut next_index = 1u32;
        for (uri, index) in entries.clone() {
            // UAString maps both null and empty values to the empty borrowed view.
            if uri.is_empty() || ((index == 0) != (uri == BASE_URI)) {
                return Err(Error::decoding(
                    "NamespaceArray contains a null/empty URI or an invalid namespace zero",
                ));
            }
            if uri == BASE_URI && index == 0 {
                continue;
            }
            count = count.checked_add(1).ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "namespace count overflow",
                )
            })?;
            strings = strings.checked_add(uri.len()).ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "namespace string size overflow",
                )
            })?;
            next_index = next_index.max(u32::from(index) + 1);
        }
        if count == 0 {
            return Ok(Self::new(budget.clone()));
        }
        if count > usize::from(u16::MAX) {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "too many namespace declarations",
            ));
        }
        let slots = Layout::array::<(String, u16)>(count)
            .map_err(|_| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "namespace data-slot overflow",
                )
            })?
            .size();
        let owner = std::mem::size_of::<NamespaceData>();
        let bytes = owner
            .checked_add(slots)
            .and_then(|bytes| bytes.checked_add(strings))
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "namespace owner size overflow",
                )
            })?;
        let lease = budget.reserve(bytes).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "aggregate namespace bytes exhausted",
            )
        })?;
        let mut retained = HashMap::new();
        retained.try_reserve(count).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "namespace table allocation failed",
            )
        })?;
        for (uri, index) in entries {
            if uri == BASE_URI && index == 0 {
                continue;
            }
            if retained.len() == count {
                return Err(Error::new(
                    StatusCode::BadInternalError,
                    "namespace iterator changed its admitted plan",
                ));
            }
            let mut owned = String::new();
            owned.try_reserve_exact(uri.len()).map_err(|_| {
                Error::new(
                    StatusCode::BadOutOfMemory,
                    "namespace URI allocation failed",
                )
            })?;
            if owned.capacity() != uri.len() {
                return Err(Error::new(
                    StatusCode::BadInternalError,
                    "namespace URI capacity differs from admitted plan",
                ));
            }
            owned.push_str(uri);
            if retained.insert(owned, index).is_some() {
                return Err(Error::decoding("NamespaceArray contains duplicate URIs"));
            }
        }
        if retained.len() != count {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "namespace iterator changed its admitted count",
            ));
        }
        Ok(Self {
            backing: NamespaceBacking::Shared(Arc::new(NamespaceData {
                entries: retained,
                next_index,
                lease,
            })),
        })
    }
}

impl NamespaceData {
    /// Admit one logical data slot and its URI payload before any unique-owner mutation.
    /// Private buckets, Arc counters and native rehash peaks remain unmeasured.
    fn insert(&mut self, namespace: &str, index: u16) -> EncodingResult<()> {
        let old = self.lease.bytes();
        let additional = namespace
            .len()
            .checked_add(std::mem::size_of::<(String, u16)>())
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "namespace data growth overflow",
                )
            })?;
        if !self.lease.grow(additional) {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "aggregate namespace growth bytes exhausted",
            ));
        }
        let mut uri = String::new();
        if uri.try_reserve_exact(namespace.len()).is_err() {
            let _ = self.lease.shrink_to(old);
            return Err(Error::new(
                StatusCode::BadOutOfMemory,
                "namespace URI growth allocation failed",
            ));
        }
        if uri.capacity() != namespace.len() {
            drop(uri);
            let _ = self.lease.shrink_to(old);
            return Err(Error::new(
                StatusCode::BadInternalError,
                "namespace URI growth differs from admitted plan",
            ));
        }
        uri.push_str(namespace);
        if self.entries.try_reserve(1).is_err() {
            drop(uri);
            let _ = self.lease.shrink_to(old);
            return Err(Error::new(
                StatusCode::BadOutOfMemory,
                "namespace table growth allocation failed",
            ));
        }
        self.entries.insert(uri, index);
        self.next_index = self.next_index.max(u32::from(index) + 1);
        Ok(())
    }
}

/// Bounded document-to-server namespace remapping.
pub mod mapper;

#[cfg(test)]
#[path = "namespaces/tests.rs"]
mod tests;
