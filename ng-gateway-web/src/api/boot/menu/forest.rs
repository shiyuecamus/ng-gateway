//! Menu-only flat ownership and iterative JSON output; no recursive owned nodes.
use crate::response::{
    error::{output_failure, WebError},
    WebResponse,
};
use actix_web::{
    body::BoxBody,
    http::{header, StatusCode},
    HttpRequest, HttpResponse, Responder,
};
use bytes::Bytes;
use header::HeaderValue;
use ng_gateway_domain::{
    domain::menu::{MenuInfo, MenuMeta},
    DEFAULT_ROOT_TREE_ID,
};
use ng_gateway_runtime::{
    admission::{
        output::{Buffer as OutputBuffer, Output},
        ByteBudget,
    },
    allocation::Buffer,
};
use serde::Serialize;
use std::io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write as _};

#[derive(Clone, Copy, Default)]
struct Range {
    start: usize,
    end: usize,
}
#[derive(Clone, Copy, Default)]
struct Frame {
    node: usize,
    next: usize,
    end: usize,
}
struct Node {
    id: i32,
    parent_id: i32,
    name: String,
    path: String,
    component: Option<String>,
    meta: MenuMeta,
}
impl From<MenuInfo> for Node {
    fn from(info: MenuInfo) -> Self {
        Self {
            id: info.id,
            parent_id: info.parent_id,
            name: info.name,
            path: info.path.unwrap_or_default(),
            component: info.component,
            meta: MenuMeta {
                sort: info.sort,
                title: info.title.unwrap_or_default(),
                affix_tab: info.affix_tab.then_some(true),
                keep_alive: info.keep_alive.then_some(true),
                icon: info.icon,
                no_basic_layout: None,
                hide_in_menu: info.hide_in_menu.then_some(true),
                hide_children_in_menu: info.hide_children_in_menu.then_some(true),
            },
        }
    }
}
/// Stored-data faults are distinct from original-domain allocation refusal.
#[derive(Debug, thiserror::Error)]
pub(super) enum TreeError {
    /// Duplicate identities are invalid stored data after endpoint filtering.
    #[error("duplicate menu id: {0}")]
    DuplicateId(i32),
    /// A cycle reachable from the virtual root cannot be represented as a tree.
    #[error("root-reachable menu cycle at id: {0}")]
    ReachableCycle(i32),
    /// The original domain or physical fallible allocation refused backing.
    #[error("menu tree receiving capacity exhausted")]
    Capacity,
    /// Internal traversal state must never exceed the proven node count.
    #[error("menu tree traversal invariant failed")]
    Invariant,
}
impl From<TreeError> for WebError {
    fn from(error: TreeError) -> Self {
        match error {
            TreeError::Capacity => Self::TooManyRequests,
            other => Self::InternalError(other.to_string()),
        }
    }
}
/// Flat owned arena, child-index ranges and reusable admitted traversal storage.
/// Every dynamic payload has a flat destructor regardless of logical menu depth.
pub(in crate::api::boot) struct MenuResponse {
    nodes: Buffer<Option<Node>>,
    order: Buffer<usize>,
    ranges: Buffer<Range>,
    roots: Range,
    stack: Buffer<Frame>,
}
impl MenuResponse {
    /// The caller completes all SQL decoding and any all-menu filtering first.
    pub(super) fn new(menus: Vec<MenuInfo>, original: &ByteBudget) -> Result<Self, TreeError> {
        let n = menus.len();
        let mut ids =
            Buffer::try_new(original, n, |index| index).map_err(|_| TreeError::Capacity)?;
        ids.sort_unstable_by_key(|index| menus[*index].id);
        for pair in ids.windows(2) {
            if menus[pair[0]].id == menus[pair[1]].id {
                return Err(TreeError::DuplicateId(menus[pair[0]].id));
            }
        }
        drop(ids);
        let mut order =
            Buffer::try_new(original, n, |index| index).map_err(|_| TreeError::Capacity)?;
        // Ordinal is the SQL-input ordinal (retain preserves relative order). It is
        // only the tie witness for the original stable, single-key sort comparator.
        order.sort_unstable_by_key(|index| {
            (
                menus[*index].parent_id,
                menus[*index].sort.unwrap_or(0),
                *index,
            )
        });
        let range_for = |id| Range {
            start: order.partition_point(|index| menus[*index].parent_id < id),
            end: order.partition_point(|index| menus[*index].parent_id <= id),
        };
        let roots = range_for(DEFAULT_ROOT_TREE_ID);
        let ranges = Buffer::try_new(original, n, |index| range_for(menus[index].id))
            .map_err(|_| TreeError::Capacity)?;
        let mut state = Buffer::try_new(original, n, |_| 0u8).map_err(|_| TreeError::Capacity)?;
        let mut stack =
            Buffer::try_new(original, n, |_| Frame::default()).map_err(|_| TreeError::Capacity)?;
        // Only virtual-root-zero reachability is traversed. Orphans and isolated
        // cycles remain omitted; no caller-visible depth bound is introduced.
        for position in roots.start..roots.end {
            let root = order[position];
            if state[root] == 2 {
                continue;
            }
            state[root] = 1;
            let mut depth = 1;
            stack[0] = Frame {
                node: root,
                next: ranges[root].start,
                end: ranges[root].end,
            };
            while depth != 0 {
                let top = depth - 1;
                if stack[top].next < stack[top].end {
                    let next = stack[top].next;
                    stack[top].next += 1;
                    let child = order[next];
                    match state[child] {
                        1 => return Err(TreeError::ReachableCycle(menus[child].id)),
                        0 => {
                            if depth >= stack.len() {
                                return Err(TreeError::Invariant);
                            }
                            state[child] = 1;
                            stack[depth] = Frame {
                                node: child,
                                next: ranges[child].start,
                                end: ranges[child].end,
                            };
                            depth += 1;
                        }
                        _ => {}
                    }
                } else {
                    state[stack[top].node] = 2;
                    depth -= 1;
                }
            }
        }
        let mut nodes = Buffer::try_new(original, n, |_| None).map_err(|_| TreeError::Capacity)?;
        for (index, menu) in menus.into_iter().enumerate() {
            if state[index] == 2 {
                nodes[index] = Some(menu.into());
            }
        }
        drop(state);
        Ok(Self {
            nodes,
            order,
            ranges,
            roots,
            stack,
        })
    }
    fn node(&self, index: usize) -> StdResult<&Node> {
        self.nodes
            .get(index)
            .and_then(Option::as_ref)
            .ok_or_else(|| StdErrorKind::InvalidData.into())
    }
    fn value<T: Serialize>(output: &mut OutputBuffer, value: &T) -> StdResult<()> {
        serde_json::to_writer(output, value).map_err(|error| {
            IoError::from(error.io_error_kind().unwrap_or(StdErrorKind::InvalidData))
        })
    }
    fn begin(output: &mut OutputBuffer, node: &Node) -> StdResult<()> {
        output.write_all(b"{\"id\":")?;
        Self::value(output, &node.id)?;
        output.write_all(b",\"parent_id\":")?;
        Self::value(output, &node.parent_id)?;
        output.write_all(b",\"name\":")?;
        Self::value(output, &node.name)?;
        output.write_all(b",\"path\":")?;
        Self::value(output, &node.path)?;
        output.write_all(b",\"component\":")?;
        Self::value(output, &node.component)?;
        output.write_all(b",\"meta\":")?;
        Self::value(output, &node.meta)?;
        output.write_all(b",\"children\":[")
    }
    fn write(&mut self, output: &mut OutputBuffer) -> StdResult<()> {
        let envelope = WebResponse::ok(());
        output.write_all(b"{\"code\":")?;
        Self::value(output, &envelope.code)?;
        output.write_all(b",\"message\":")?;
        Self::value(output, &envelope.message)?;
        output.write_all(b",\"data\":[")?;
        for position in self.roots.start..self.roots.end {
            if position != self.roots.start {
                output.write_all(b",")?;
            }
            let index = self.order[position];
            Self::begin(output, self.node(index)?)?;
            let range = self.ranges[index];
            self.stack[0] = Frame {
                node: index,
                next: range.start,
                end: range.end,
            };
            let mut depth = 1;
            while depth != 0 {
                let top = depth - 1;
                let frame = self.stack[top];
                if frame.next < frame.end {
                    if frame.next != self.ranges[frame.node].start {
                        output.write_all(b",")?;
                    }
                    let child = self.order[frame.next];
                    self.stack[top].next += 1;
                    Self::begin(output, self.node(child)?)?;
                    if depth >= self.stack.len() {
                        return Err(StdErrorKind::InvalidData.into());
                    }
                    let range = self.ranges[child];
                    self.stack[depth] = Frame {
                        node: child,
                        next: range.start,
                        end: range.end,
                    };
                    depth += 1;
                } else {
                    output.write_all(b"],\"has_children\":")?;
                    Self::value(
                        output,
                        &(self.ranges[frame.node].start != self.ranges[frame.node].end),
                    )?;
                    output.write_all(b"}")?;
                    depth -= 1;
                }
            }
        }
        output.write_all(b"]}")
    }
    fn render(mut self) -> StdResult<HttpResponse> {
        let owner = Output::current()?;
        let mut bytes = OutputBuffer::new(owner.clone())?;
        self.write(&mut bytes)?;
        let body = BoxBody::try_new(Bytes::from_owner(bytes), owner.allocation_budget())?;
        let mut response = HttpResponse::with_body(StatusCode::OK, body);
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        response.head_mut().output_owner = Some(owner);
        Ok(response)
    }
}
impl Responder for MenuResponse {
    type Body = BoxBody;
    fn respond_to(self, _: &HttpRequest) -> HttpResponse {
        match self.render() {
            Ok(response) => response,
            Err(error) => output_failure(error),
        }
    }
}
