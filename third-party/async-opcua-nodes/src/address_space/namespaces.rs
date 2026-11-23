//! Immutable ownership of registered namespaces; snapshots share original URI backing.

use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope},
    EncodingResult, Error, StatusCode,
};

#[derive(Clone, Debug)]
struct Registration {
    index: u16,
    uri: SharedDecoded<String>,
}

#[derive(Debug)]
struct NamespaceData {
    by_index: Vec<Registration>,
    by_uri: Vec<usize>,
}

#[derive(Clone, Debug)]
enum Backing {
    Empty(ByteBudget),
    Shared(SharedDecoded<NamespaceData>),
}

/// A node manager's immutable ownership snapshot, with checked index and URI uniqueness.
#[derive(Clone, Debug)]
pub struct NamespaceOwnership {
    backing: Backing,
}

impl NamespaceOwnership {
    /// Bind an empty ownership set to the original domain without allocating backing.
    pub fn new(budget: &ByteBudget) -> Self {
        Self {
            backing: Backing::Empty(budget.clone()),
        }
    }

    fn data(&self) -> Option<&NamespaceData> {
        match &self.backing {
            Backing::Empty(_) => None,
            Backing::Shared(data) => Some(data),
        }
    }

    /// Original domain shared by every stored URI and snapshot observer.
    pub fn allocation_budget(&self) -> &ByteBudget {
        match &self.backing {
            Backing::Empty(budget) => budget,
            Backing::Shared(data) => data.allocation_budget(),
        }
    }

    /// Look up a registered index without allocating or copying its URI.
    pub fn uri(&self, index: u16) -> Option<&str> {
        let data = self.data()?;
        let position = data
            .by_index
            .binary_search_by_key(&index, |entry| entry.index)
            .ok()?;
        Some(data.by_index[position].uri.as_str())
    }

    /// Look up a URI in the admitted secondary index without cloning any backing.
    pub fn index(&self, uri: &str) -> Option<u16> {
        let data = self.data()?;
        let position = data
            .by_uri
            .binary_search_by(|position| data.by_index[*position].uri.as_str().cmp(uri))
            .ok()?;
        Some(data.by_index[data.by_uri[position]].index)
    }

    /// Borrow registered identities through this snapshot's actual original owner.
    pub fn iter(&self) -> impl Iterator<Item = (u16, &str)> {
        self.data().into_iter().flat_map(|data| {
            data.by_index
                .iter()
                .map(|entry| (entry.index, entry.uri.as_str()))
        })
    }

    /// Stage a complete declaration batch. Existing observers and old state are unchanged on error.
    pub fn registered(&self, declarations: &[(u16, &str)]) -> EncodingResult<Self> {
        let invalid = || {
            Error::new(
                StatusCode::BadInvalidArgument,
                "Namespace ownership conflicts with an existing index or URI",
            )
        };
        let mut needs_storage = false;
        for (index, uri) in declarations {
            if uri.is_empty()
                || ((*index == 0) != (*uri == "http://opcfoundation.org/UA/"))
                || self.uri(*index).is_some_and(|old| old != *uri)
                || self.index(uri).is_some_and(|old| old != *index)
            {
                return Err(invalid());
            }
            needs_storage |= self.uri(*index).is_none();
        }
        if !needs_storage {
            return Ok(self.clone());
        }
        let temporary = DecodeScope::new(self.allocation_budget());
        let mut input = temporary.vector::<(u16, &str)>(declarations.len())?;
        input.extend_from_slice(declarations);
        input.sort_unstable_by(|a, b| a.1.cmp(b.1).then(a.0.cmp(&b.0)));
        if input
            .windows(2)
            .any(|pair| pair[0].1 == pair[1].1 && pair[0].0 != pair[1].0)
        {
            return Err(invalid());
        }
        input.sort_unstable_by_key(|entry| entry.0);
        if input
            .windows(2)
            .any(|pair| pair[0].0 == pair[1].0 && pair[0].1 != pair[1].1)
        {
            return Err(invalid());
        }
        input.dedup();
        for (index, uri) in &input {
            if uri.is_empty()
                || ((*index == 0) != (*uri == "http://opcfoundation.org/UA/"))
                || self.uri(*index).is_some_and(|old| old != *uri)
                || self.index(uri).is_some_and(|old| old != *index)
            {
                return Err(invalid());
            }
        }
        let added = input
            .iter()
            .filter(|(index, _)| self.uri(*index).is_none())
            .count();
        if added == 0 {
            return Ok(self.clone());
        }
        let count = self
            .data()
            .map_or(0, |data| data.by_index.len())
            .checked_add(added)
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "Namespace ownership count overflows",
                )
            })?;
        let data = SharedDecoded::build(DecodeScope::new(self.allocation_budget()), |scope| {
            let mut by_index = scope.vector::<Registration>(count)?;
            if let Some(old) = self.data() {
                by_index.extend(old.by_index.iter().cloned());
            }
            for (index, uri) in &input {
                if self.uri(*index).is_some() {
                    continue;
                }
                let uri = SharedDecoded::build(scope.child()?, |scope| {
                    let mut bytes = scope.vector::<u8>(uri.len())?;
                    bytes.extend_from_slice(uri.as_bytes());
                    String::from_utf8(bytes).map_err(|_| {
                        Error::new(
                            StatusCode::BadInternalError,
                            "Namespace URI changed UTF-8 validity",
                        )
                    })
                })?;
                by_index.push(Registration { index: *index, uri });
            }
            by_index.sort_unstable_by_key(|entry| entry.index);
            let mut by_uri = scope.vector::<usize>(count)?;
            by_uri.extend(0..count);
            by_uri
                .sort_unstable_by(|a, b| by_index[*a].uri.as_str().cmp(by_index[*b].uri.as_str()));
            Ok(NamespaceData { by_index, by_uri })
        })?;
        Ok(Self {
            backing: Backing::Shared(data),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_snapshot_shares_uris_and_preserves_both_indexes_on_refusal() -> EncodingResult<()>
    {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let empty = NamespaceOwnership::new(&budget);
        assert!(empty.registered(&[(0, "urn:not-standard")]).is_err());
        assert!(empty
            .registered(&[(3, "http://opcfoundation.org/UA/")])
            .is_err());
        let first = empty.registered(&[(3, "urn:first")])?;
        let next = first.registered(&[(7, "urn:second")])?;
        assert!(empty.uri(3).is_none());
        assert_eq!(first.index("urn:first"), Some(3));
        assert_eq!(next.uri(7), Some("urn:second"));
        assert_eq!(first.uri(3).map(str::as_ptr), next.uri(3).map(str::as_ptr));
        let baseline = budget.used_bytes();
        assert!(first.registered(&[(3, "urn:wrong")]).is_err());
        assert!(first.registered(&[(8, "urn:first")]).is_err());
        assert!(first.registered(&[(8, "urn:new"), (9, "urn:new")]).is_err());
        assert_eq!(budget.used_bytes(), baseline);
        let pressure = budget.reserve(budget.limit() - baseline).ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Cannot fill namespace test domain",
            )
        })?;
        drop(first.registered(&[(3, "urn:first")])?);
        assert!(
            matches!(next.registered(&[(9, "urn:third")]), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(next.index("urn:second"), Some(7));
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(pressure);
        drop(next);
        drop(first);
        drop(empty);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
