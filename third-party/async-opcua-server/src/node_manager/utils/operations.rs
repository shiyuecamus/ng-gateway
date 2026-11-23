use crate::node_manager::{NodeManagerCollection, RequestContext};
use opcua_types::{namespaces::NamespaceMap, StatusCode};

/// Resolve the actual visible namespace owners before publishing any activation map.
pub fn get_namespaces_for_user(
    context: &RequestContext,
    node_managers: &impl NodeManagerCollection,
) -> opcua_types::EncodingResult<NamespaceMap> {
    let budget = context.namespaces.allocation_budget();
    let mut namespaces = NamespaceMap::new(budget.clone());
    for manager in node_managers.iter_node_managers() {
        let visible = manager.namespaces_for_user(context)?;
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            visible.allocation_budget(),
            budget,
        ) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        for namespace in visible {
            if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                namespace.allocation_budget(),
                budget,
            ) {
                return Err(StatusCode::BadInvalidArgument.into());
            }
            namespaces.insert(&namespace.namespace_uri, namespace.namespace_index)?;
        }
    }
    Ok(namespaces)
}
