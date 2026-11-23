//! Actual collected-graph admission and native reference-semantic regressions.

use super::*;
use crate::browser::RequestWithRetries;
use futures::{FutureExt, Stream, TryStreamExt};
use opcua_types::admission::DecodeScope;
use opcua_types::{
    BrowseDescription, BrowseDirection, BrowseResultMaskFlags, Error, ReferenceDescription,
    ReferenceTypeId, StatusCode,
};
use std::panic::AssertUnwindSafe;

/// Fold finite in-memory fixtures; production collection owns its native execution directly.
async fn collect_fixture<T: Stream<Item = Result<Decoded<Vec<BrowseResultItem>>, Error>>>(
    stream: T,
    budget: &ByteBudget,
) -> Result<BrowserResult, Error> {
    let mut graph = BrowserResult::new(budget);
    futures::pin_mut!(stream);
    while let Some(batch) = stream.try_next().await? {
        graph
            .append_batch(batch)
            .map_err(|status| Error::new(status, "fixture graph rejected"))?;
    }
    Ok(graph)
}

/// Build one already-admitted native response without any network or synthetic graph adapter.
fn batch(
    budget: &ByteBudget,
    references: Vec<ReferenceDescription>,
    status: StatusCode,
) -> Result<Decoded<Vec<BrowseResultItem>>, Error> {
    let scope = DecodeScope::new(budget);
    scope.reserve_array::<BrowseResultItem>(1)?;
    scope.reserve_array::<ReferenceDescription>(references.capacity())?;
    for reference in &references {
        scope.reserve_array::<u8>(reference.node_id.node_id.heap_bytes())?;
        scope.reserve_array::<u8>(
            reference
                .node_id
                .namespace_uri
                .value()
                .as_ref()
                .map_or(0, String::capacity),
        )?;
    }
    Ok(scope.finish(vec![BrowseResultItem {
        request: RequestWithRetries {
            request: BrowseDescription {
                node_id: NodeId::from(1u32),
                browse_direction: BrowseDirection::Both,
                result_mask: BrowseResultMaskFlags::all().bits(),
                ..Default::default()
            },
            ..Default::default()
        },
        references,
        status,
        from_continuation: false,
    }]))
}

/// A local numeric target keeps fixture backing independent of string allocation details.
fn reference(target: u32, forward: bool) -> ReferenceDescription {
    ReferenceDescription {
        node_id: NodeId::from(target).into(),
        reference_type_id: ReferenceTypeId::HasComponent.into(),
        is_forward: forward,
        node_class: NodeClass::Variable,
        ..Default::default()
    }
}

/// A full original domain must reject map/index growth before retaining a collected graph.
#[tokio::test]
async fn native_browse_cache_full_domain_refuses_graph_metadata() -> anyhow::Result<()> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let input = batch(&budget, vec![reference(2, true)], StatusCode::Good)?;
    let fill = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or_else(|| anyhow::anyhow!("fixture could not fill original domain"))?;
    let result = collect_fixture(futures::stream::iter([Ok(input)]), &budget).await;
    assert!(
        matches!(result, Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded),
        "collected node/reference indexes bypassed the full original byte domain"
    );
    drop(fill);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Inverse Browse results describe target-to-parent edges rather than a new forward edge.
#[tokio::test]
async fn native_browse_cache_preserves_inverse_direction() -> anyhow::Result<()> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let input = batch(&budget, vec![reference(2, false)], StatusCode::Good)?;
    let graph = collect_fixture(futures::stream::iter([Ok(input)]), &budget).await?;
    assert!(
        graph.has_reference(
            &ExpandedNodeId::from(NodeId::from(2u32)),
            &ExpandedNodeId::from(NodeId::from(1u32)),
            &NodeId::from(ReferenceTypeId::HasComponent)
        ),
        "inverse Browse reference was stored in the wrong direction"
    );
    drop(graph);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Remote identities must not collapse merely because their inner numeric NodeIds match.
#[tokio::test]
async fn native_browse_cache_keeps_remote_server_and_namespace_identity() -> anyhow::Result<()> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let a = ReferenceDescription {
        node_id: ExpandedNodeId {
            node_id: NodeId::from(2u32),
            server_index: 1,
            namespace_uri: "urn:remote:a".into(),
        },
        ..reference(2, true)
    };
    let b = ReferenceDescription {
        node_id: ExpandedNodeId {
            node_id: NodeId::from(2u32),
            server_index: 2,
            namespace_uri: "urn:remote:b".into(),
        },
        ..reference(2, true)
    };
    let input = batch(
        &budget,
        vec![
            a,
            b,
            ReferenceDescription {
                node_id: ExpandedNodeId {
                    node_id: NodeId::from(2u32),
                    server_index: 1,
                    namespace_uri: "urn:remote:b".into(),
                },
                ..reference(2, true)
            },
            ReferenceDescription {
                node_id: ExpandedNodeId {
                    node_id: NodeId::from(2u32),
                    server_index: 2,
                    namespace_uri: "urn:remote:a".into(),
                },
                ..reference(2, true)
            },
        ],
        StatusCode::Good,
    )?;
    let graph = collect_fixture(futures::stream::iter([Ok(input)]), &budget).await?;
    assert_eq!(
        graph.nodes().count(),
        4,
        "remote ExpandedNodeIds lost their server/namespace identity"
    );
    drop(graph);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Untrusted browse data cannot panic through a server-only self-reference assumption.
#[tokio::test]
async fn native_browse_cache_custom_self_reference_never_panics() -> anyhow::Result<()> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let input = batch(
        &budget,
        vec![ReferenceDescription {
            reference_type_id: NodeId::new(2, 6000u32),
            ..reference(1, true)
        }],
        StatusCode::Good,
    )?;
    let result = AssertUnwindSafe(collect_fixture(futures::stream::iter([Ok(input)]), &budget))
        .catch_unwind()
        .await;
    assert!(
        result.is_ok(),
        "untrusted Browse result reached a panicking reference store"
    );
    let graph = result.map_err(|_| anyhow::anyhow!("untrusted input panicked"))??;
    assert_eq!(graph.reference_count(), 1);
    assert_eq!(
        graph
            .references(
                &ExpandedNodeId::from(NodeId::from(1u32)),
                BrowseDirection::Both
            )?
            .count(),
        1
    );
    drop(graph);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// A failed node browse cannot be reported as a complete successful collected graph.
#[tokio::test]
async fn native_browse_cache_propagates_failed_node_status() -> anyhow::Result<()> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let input = batch(&budget, Vec::new(), StatusCode::BadNodeIdUnknown)?;
    let result = collect_fixture(futures::stream::iter([Ok(input)]), &budget).await;
    assert!(
        matches!(result, Err(error) if error.status()==StatusCode::BadNodeIdUnknown),
        "failed node browse was silently projected into a successful empty graph"
    );
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Forward and inverse observations of the same physical reference produce one canonical edge.
#[tokio::test]
async fn native_browse_cache_deduplicates_opposite_traversals_and_keeps_adjacency(
) -> anyhow::Result<()> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let forward = batch(&budget, vec![reference(2, true)], StatusCode::Good)?;
    let inverse = batch(&budget, vec![reference(1, false)], StatusCode::Good)?.map(|mut values| {
        values[0].request.request.node_id = NodeId::from(2u32);
        values
    });
    let graph = collect_fixture(futures::stream::iter([Ok(forward), Ok(inverse)]), &budget).await?;
    assert_eq!(graph.reference_count(), 1);
    let one = ExpandedNodeId::from(NodeId::from(1u32));
    let two = ExpandedNodeId::from(NodeId::from(2u32));
    assert_eq!(graph.references(&one, BrowseDirection::Forward)?.count(), 1);
    assert_eq!(graph.references(&one, BrowseDirection::Inverse)?.count(), 0);
    assert_eq!(graph.references(&two, BrowseDirection::Inverse)?.count(), 1);
    assert_eq!(graph.references(&two, BrowseDirection::Both)?.count(), 1);
    drop(graph);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Unrequested metadata is distinct from an explicitly returned protocol default value.
#[tokio::test]
async fn native_browse_cache_preserves_unrequested_metadata_absence() -> anyhow::Result<()> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let input = batch(&budget, vec![reference(2, true)], StatusCode::Good)?.map(|mut values| {
        values[0].request.request.result_mask =
            (BrowseResultMaskFlags::ReferenceTypeId | BrowseResultMaskFlags::IsForward).bits();
        values
    });
    let graph = collect_fixture(futures::stream::iter([Ok(input)]), &budget).await?;
    let description = graph
        .node(&ExpandedNodeId::from(NodeId::from(2u32)))
        .ok_or_else(|| anyhow::anyhow!("missing observed target"))?;
    assert!(
        description.node_class.is_none()
            && description.type_definition.is_none()
            && description.browse_name.is_none()
            && description.display_name.is_none()
    );
    drop(graph);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// A NamespaceUri replaces the unused embedded namespace index in native reference identity.
#[tokio::test]
async fn native_browse_cache_uri_identity_ignores_embedded_namespace_index() -> anyhow::Result<()> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let make = |index| ReferenceDescription {
        node_id: ExpandedNodeId {
            node_id: NodeId::new(index, 2u32),
            namespace_uri: "urn:remote:identity".into(),
            server_index: 1,
        },
        ..reference(2, true)
    };
    let input = batch(&budget, vec![make(3), make(7)], StatusCode::Good)?;
    let graph = collect_fixture(futures::stream::iter([Ok(input)]), &budget).await?;
    assert_eq!(graph.nodes().count(), 1);
    assert_eq!(graph.reference_count(), 1);
    let identity = ExpandedNodeId {
        node_id: NodeId::from(2u32),
        namespace_uri: "urn:remote:identity".into(),
        server_index: 1,
    };
    assert!(graph.node(&identity).is_some());
    drop(graph);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// A foreign response cannot substitute its unrelated admission for the original graph domain.
#[tokio::test]
async fn native_browse_cache_rejects_foreign_original_domain() -> anyhow::Result<()> {
    let original = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let foreign = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let input = batch(&foreign, vec![reference(2, true)], StatusCode::Good)?;
    let result = collect_fixture(futures::stream::iter([Ok(input)]), &original).await;
    assert!(matches!(result, Err(error) if error.status()==StatusCode::BadInvalidArgument));
    assert_eq!(
        original.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(
        foreign.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Duplicate request copies retire while the single retained graph identity remains alive.
#[tokio::test]
async fn native_browse_cache_duplicate_parent_releases_retired_backing() -> anyhow::Result<()> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let mut inputs = Vec::new();
    for target in [2, 3] {
        let input = batch(&budget, vec![reference(target, true)], StatusCode::Good)?;
        let scope = DecodeScope::new(&budget);
        scope.reserve_array::<u8>(20_000)?;
        let parent = scope.finish(NodeId::new(
            2,
            opcua_types::ByteString::from(vec![0x5a; 20_000]),
        ));
        inputs.push(
            input
                .merge(parent, |mut values, parent| {
                    values[0].request.request.node_id = parent;
                    values
                })
                .map_err(|status| anyhow::anyhow!("fixture changed byte domain: {status}"))?,
        );
    }
    let graph = collect_fixture(futures::stream::iter(inputs.into_iter().map(Ok)), &budget).await?;
    assert_eq!(graph.reference_count(), 2);
    assert!(
        budget.used_bytes() < 40_000 + ByteBudget::control_bytes().expect("root layout"),
        "retired duplicate request backing still occupies the graph's original budget"
    );
    assert!(
        budget.used_bytes() >= 20_000 + ByteBudget::control_bytes().expect("root layout"),
        "retained variable graph identity lost admission"
    );
    drop(graph);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
