//! Accessibility-tree snapshots and stable `ref` tracking for `da session`.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::cdp::{Connection, Deadline};
use super::{
    DialogContext, PageScope, page_call, page_call_function, page_evaluate, step_error_text,
};
use crate::core::registry::StepError;

/// Default maximum tree depth returned by a snapshot.
pub const DEFAULT_MAX_DEPTH: usize = 12;

/// Default maximum node count returned by a snapshot before truncation.
pub const DEFAULT_MAX_NODES: usize = 150;

/// Maximum nested same-origin iframe depth expanded during a snapshot.
const MAX_FRAME_DEPTH: usize = 8;

/// Initial shallow depth requested from `Accessibility.getFullAXTree` before
/// lazily expanding only visited frontier nodes via `Accessibility.getChildAXNodes`.
///
/// Depth 7 covers typical pages in one fast RPC while avoiding multi-megabyte
/// full-tree serialization on large production DOMs (e.g. 24k+ node articles).
const AX_SEED_DEPTH: usize = 7;

/// JavaScript checking whether a resolved `<iframe>`/`<frame>` owner element has
/// an accessible same-origin `contentDocument` (matching `within` container rules).
const FRAME_SAME_ORIGIN_ACCESSIBLE_FN: &str = r#"function () {
  try {
    if (!this || !this.isConnected) return false;
    var doc = this.contentDocument;
    if (!doc || !doc.documentElement) return false;
    void doc.URL;
    return true;
  } catch (e) {
    return false;
  }
}"#;

/// One enclosing same-origin frame in the chain from the main document to a node.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FrameRef {
    pub frame_id: String,
    pub loader_id: String,
    pub owner_backend_node_id: i64,
}

/// One element reference recorded in the latest snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RefEntry {
    pub backend_node_id: i64,
    pub loader_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frame_chain: Vec<FrameRef>,
}

/// Element references from the most recent snapshot of a browser session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RefStore {
    #[serde(default)]
    pub refs: BTreeMap<String, RefEntry>,
}

#[derive(Debug, Clone)]
struct FrameNode {
    frame_id: String,
    loader_id: String,
    children: Vec<FrameNode>,
}

/// In-memory AX node cache for one document frame (main document or child iframe),
/// populated initially via a shallow `getFullAXTree({ depth })` or `getPartialAXTree`
/// seed and expanded lazily in DFS order as `TreeBuilder` traverses frontier nodes.
struct AxFrameStore {
    frame_id: Option<String>,
    loader_id: String,
    owner_backend_node_id: Option<i64>,
    root_node_id: String,
    nodes: HashMap<String, Value>,
    complete: bool,
    expanded_parents: HashSet<String>,
}

impl AxFrameStore {
    fn from_nodes(
        frame_id: Option<String>,
        loader_id: String,
        owner_backend_node_id: Option<i64>,
        root_node_id: String,
        raw_nodes: Vec<Value>,
        complete: bool,
    ) -> Self {
        let mut nodes = HashMap::with_capacity(raw_nodes.len());
        for node in raw_nodes {
            if let Some(id) = node.get("nodeId").and_then(Value::as_str) {
                nodes.insert(id.to_string(), node);
            }
        }
        Self {
            frame_id,
            loader_id,
            owner_backend_node_id,
            root_node_id,
            nodes,
            complete,
            expanded_parents: HashSet::new(),
        }
    }

    fn insert_nodes(&mut self, raw_nodes: Vec<Value>) {
        for node in raw_nodes {
            if let Some(id) = node.get("nodeId").and_then(Value::as_str) {
                self.nodes.insert(id.to_string(), node);
            }
        }
    }
}

trait AxChildFetcher {
    fn fetch_children(
        &mut self,
        frame_id: Option<&str>,
        parent_node_id: &str,
    ) -> Result<Vec<Value>, ()>;

    fn fetch_full_tree(&mut self, frame_id: Option<&str>) -> Result<Vec<Value>, ()>;
}

struct CdpAxFetcher<'a> {
    connection: &'a mut Connection,
    scope: &'a PageScope,
    deadline: Deadline,
    dialog: &'a mut DialogContext,
}

impl AxChildFetcher for CdpAxFetcher<'_> {
    fn fetch_children(
        &mut self,
        frame_id: Option<&str>,
        parent_node_id: &str,
    ) -> Result<Vec<Value>, ()> {
        let mut params = Map::new();
        params.insert("id".to_string(), Value::String(parent_node_id.to_string()));
        if let Some(fid) = frame_id {
            params.insert("frameId".to_string(), Value::String(fid.to_string()));
        }
        let reply = page_call(
            self.connection,
            self.scope,
            "Accessibility.getChildAXNodes",
            Value::Object(params),
            self.deadline,
            self.dialog,
        )
        .map_err(|_| ())?;
        Ok(reply
            .get("nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    fn fetch_full_tree(&mut self, frame_id: Option<&str>) -> Result<Vec<Value>, ()> {
        let params = match frame_id {
            Some(fid) => json!({ "frameId": fid }),
            None => json!({}),
        };
        let reply = page_call(
            self.connection,
            self.scope,
            "Accessibility.getFullAXTree",
            params,
            self.deadline,
            self.dialog,
        )
        .map_err(|_| ())?;
        Ok(reply
            .get("nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }
}

fn parse_frame_node(value: &Value) -> Option<FrameNode> {
    let frame = value.get("frame")?;
    let frame_id = frame.get("id").and_then(Value::as_str)?.to_string();
    let loader_id = frame
        .get("loaderId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let children = value
        .get("childFrames")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(parse_frame_node).collect())
        .unwrap_or_default();
    Some(FrameNode {
        frame_id,
        loader_id,
        children,
    })
}

fn find_frame_loader_id<'a>(root: &'a FrameNode, frame_id: &str) -> Option<&'a str> {
    if root.frame_id == frame_id {
        return Some(root.loader_id.as_str());
    }
    for child in &root.children {
        if let Some(found) = find_frame_loader_id(child, frame_id) {
            return Some(found);
        }
    }
    None
}

fn fetch_frame_tree(
    connection: &mut Connection,
    scope: &PageScope,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<FrameNode, StepError> {
    let reply = page_call(
        connection,
        scope,
        "Page.getFrameTree",
        json!({}),
        deadline,
        dialog,
    )
    .map_err(|failure| failure.environment("could not inspect the current frame"))?;
    reply
        .get("frameTree")
        .and_then(parse_frame_node)
        .ok_or_else(|| {
            StepError::Environment("the browser returned an incomplete frame tree".to_string())
        })
}

/// Resolves a snapshot `ref` to a live DOM `objectId` and `backendDOMNodeId`,
/// failing immediately if the ref is unknown, from a prior document or iframe,
/// or detached.
pub fn resolve_ref_object_id(
    connection: &mut Connection,
    scope: &PageScope,
    ref_store: &RefStore,
    ref_id: &str,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(String, i64), StepError> {
    let entry = ref_store.refs.get(ref_id).ok_or_else(|| {
        StepError::Execution(format!(
            "ref `{ref_id}` is not in the latest snapshot; run `da session snapshot` to get current element refs"
        ))
    })?;

    let frame_tree = fetch_frame_tree(connection, scope, deadline, dialog)?;
    if frame_tree.loader_id != entry.loader_id {
        return Err(StepError::Execution(format!(
            "ref `{ref_id}` is stale because the page changed; run `da session snapshot` to get current element refs"
        )));
    }
    for frame_ref in &entry.frame_chain {
        if find_frame_loader_id(&frame_tree, &frame_ref.frame_id)
            != Some(frame_ref.loader_id.as_str())
        {
            return Err(StepError::Execution(format!(
                "ref `{ref_id}` is stale because its iframe changed; run `da session snapshot` to get current element refs"
            )));
        }
    }

    let resolved = page_call(
        connection,
        scope,
        "DOM.resolveNode",
        json!({ "backendNodeId": entry.backend_node_id }),
        deadline,
        dialog,
    )
    .map_err(|failure| {
        if failure.is_death() {
            return failure.environment(&format!("could not resolve ref `{ref_id}`"));
        }
        match failure.error() {
            super::cdp::CdpError::Method { .. } => StepError::Execution(format!(
                "ref `{ref_id}` is stale because the element is no longer on the page; run `da session snapshot` to get current element refs"
            )),
            _ => failure.environment(&format!("could not resolve ref `{ref_id}`")),
        }
    })?;

    let object_id = resolved
        .pointer("/object/objectId")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            StepError::Execution(format!(
                "ref `{ref_id}` is stale because the element is no longer on the page; run `da session snapshot` to get current element refs"
            ))
        })?
        .to_string();

    let connected = page_call_function(
        connection,
        scope,
        &object_id,
        "function () { return Boolean(this && this.isConnected); }",
        deadline,
        dialog,
    )
    .map_err(|failure| failure.environment(&format!("could not verify ref `{ref_id}`")))?;

    if connected != Value::Bool(true) {
        return Err(StepError::Execution(format!(
            "ref `{ref_id}` is stale because the element was removed from the page; run `da session snapshot` to get current element refs"
        )));
    }

    Ok((object_id, entry.backend_node_id))
}

#[allow(
    clippy::too_many_arguments,
    reason = "recursive frame-tree collector passing CDP connection, scoping hints, and deadline directly"
)]
fn collect_same_origin_child_frames(
    connection: &mut Connection,
    scope: &PageScope,
    children: &[FrameNode],
    depth: usize,
    max_frame_depth: usize,
    lazy_supported: bool,
    scoped_frame_id: Option<&str>,
    deadline: Deadline,
    dialog: &mut DialogContext,
    out: &mut Vec<AxFrameStore>,
) {
    if depth > max_frame_depth || deadline.passed() {
        return;
    }
    for child in children {
        let Ok(owner) = page_call(
            connection,
            scope,
            "DOM.getFrameOwner",
            json!({ "frameId": child.frame_id }),
            deadline,
            dialog,
        ) else {
            continue;
        };
        let Some(owner_backend_node_id) = owner.get("backendNodeId").and_then(Value::as_i64) else {
            continue;
        };
        let Ok(resolved_owner) = page_call(
            connection,
            scope,
            "DOM.resolveNode",
            json!({ "backendNodeId": owner_backend_node_id }),
            deadline,
            dialog,
        ) else {
            continue;
        };
        let Some(owner_object_id) = resolved_owner
            .pointer("/object/objectId")
            .and_then(Value::as_str)
        else {
            continue;
        };
        let accessible = page_call_function(
            connection,
            scope,
            owner_object_id,
            FRAME_SAME_ORIGIN_ACCESSIBLE_FN,
            deadline,
            dialog,
        );
        if !matches!(accessible, Ok(Value::Bool(true))) {
            continue;
        }
        let need_full_frame = !lazy_supported || scoped_frame_id == Some(child.frame_id.as_str());
        let ax_params = if need_full_frame {
            json!({ "frameId": child.frame_id })
        } else {
            json!({ "frameId": child.frame_id, "depth": AX_SEED_DEPTH })
        };
        let Ok(ax_reply) = page_call(
            connection,
            scope,
            "Accessibility.getFullAXTree",
            ax_params,
            deadline,
            dialog,
        ) else {
            continue;
        };
        let Some(raw_nodes) = ax_reply.get("nodes").and_then(Value::as_array).cloned() else {
            continue;
        };
        let Some(root_node_id) = find_ax_root_id(&raw_nodes) else {
            continue;
        };
        out.push(AxFrameStore::from_nodes(
            Some(child.frame_id.clone()),
            child.loader_id.clone(),
            Some(owner_backend_node_id),
            root_node_id,
            raw_nodes,
            need_full_frame,
        ));
        collect_same_origin_child_frames(
            connection,
            scope,
            &child.children,
            depth + 1,
            max_frame_depth,
            lazy_supported,
            scoped_frame_id,
            deadline,
            dialog,
            out,
        );
    }
}

fn find_ax_root_id(raw_nodes: &[Value]) -> Option<String> {
    raw_nodes
        .iter()
        .find(|node| node.get("parentId").is_none())
        .or_else(|| raw_nodes.first())
        .and_then(|node| node.get("nodeId").and_then(Value::as_str))
        .map(str::to_string)
}

fn find_ax_node_by_backend_id(raw_nodes: &[Value], backend_id: i64) -> Option<String> {
    raw_nodes
        .iter()
        .find(|node| {
            node.get("backendDOMNodeId").and_then(Value::as_i64) == Some(backend_id)
                && node.get("ignored").and_then(Value::as_bool) != Some(true)
        })
        .or_else(|| {
            raw_nodes.iter().find(|node| {
                node.get("backendDOMNodeId").and_then(Value::as_i64) == Some(backend_id)
            })
        })
        .and_then(|node| node.get("nodeId").and_then(Value::as_str))
        .map(str::to_string)
}

fn find_ax_node_in_map_by_backend_id(
    nodes: &HashMap<String, Value>,
    backend_id: i64,
) -> Option<String> {
    nodes
        .values()
        .find(|node| {
            node.get("backendDOMNodeId").and_then(Value::as_i64) == Some(backend_id)
                && node.get("ignored").and_then(Value::as_bool) != Some(true)
        })
        .or_else(|| {
            nodes.values().find(|node| {
                node.get("backendDOMNodeId").and_then(Value::as_i64) == Some(backend_id)
            })
        })
        .and_then(|node| node.get("nodeId").and_then(Value::as_str))
        .map(str::to_string)
}

/// Captures a compact accessibility-tree snapshot (expanding accessible
/// same-origin `<iframe>`/`<frame>` child documents) and refreshes `RefStore`.
///
/// Uses a shallow `Accessibility.getFullAXTree({ depth: 7 })` seed (or
/// `Accessibility.getPartialAXTree` for main-frame `--ref` scoping) followed by
/// lazy DFS `Accessibility.getChildAXNodes` expansion so large production DOMs
/// avoid serializing and parsing tens of thousands of unused AX nodes.
#[allow(
    clippy::too_many_arguments,
    reason = "explicit snapshot options avoid wrapping parameters in a single-use struct"
)]
pub fn capture_snapshot(
    connection: &mut Connection,
    scope: &PageScope,
    existing_refs: &RefStore,
    scope_ref: Option<&str>,
    max_depth: Option<usize>,
    max_nodes: Option<usize>,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(Value, RefStore), String> {
    let max_depth = max_depth.unwrap_or(DEFAULT_MAX_DEPTH);
    let max_nodes = max_nodes.unwrap_or(DEFAULT_MAX_NODES);

    let scoped_entry = match scope_ref {
        Some(ref_id) => {
            let (_obj, backend_id) =
                resolve_ref_object_id(connection, scope, existing_refs, ref_id, deadline, dialog)
                    .map_err(step_error_text)?;
            let frame_chain = existing_refs
                .refs
                .get(ref_id)
                .map(|entry| entry.frame_chain.clone())
                .unwrap_or_default();
            Some((backend_id, frame_chain))
        }
        None => None,
    };

    let (url, title) = match page_evaluate(
        connection,
        scope,
        "([location.href, document.title])",
        deadline,
        dialog,
    ) {
        Ok(Value::Array(items)) if items.len() >= 2 => (
            items[0].as_str().unwrap_or_default().to_string(),
            items[1].as_str().unwrap_or_default().to_string(),
        ),
        Ok(_) => (String::new(), String::new()),
        Err(failure) => return Err(failure.describe("could not read the current URL and title")),
    };
    let frame_tree =
        fetch_frame_tree(connection, scope, deadline, dialog).map_err(step_error_text)?;
    let loader_id = frame_tree.loader_id.clone();

    // Enable the Accessibility domain so `Accessibility.getChildAXNodes` and
    // `Accessibility.getPartialAXTree` can fetch only the visited DFS frontier.
    // Falls back cleanly to full `Accessibility.getFullAXTree({})` when unsupported.
    let lazy_supported = page_call(
        connection,
        scope,
        "Accessibility.enable",
        json!({}),
        deadline,
        dialog,
    )
    .is_ok();

    let scoped_frame_id = scoped_entry
        .as_ref()
        .and_then(|(_, chain)| chain.last().map(|f| f.frame_id.clone()));

    // 1. Seed the main-frame AX store (index 0).
    let (main_store, scoped_main_root_id) = match (&scoped_entry, lazy_supported) {
        (Some((backend_id, chain)), true) if chain.is_empty() => {
            // Fast path for main-frame `--ref` scoping: locate the starting AX node via
            // `Accessibility.getPartialAXTree` instead of fetching tens of thousands of nodes.
            let partial = page_call(
                connection,
                scope,
                "Accessibility.getPartialAXTree",
                json!({ "backendNodeId": *backend_id, "fetchRelatives": false }),
                deadline,
                dialog,
            )
            .ok()
            .and_then(|reply| reply.get("nodes").and_then(Value::as_array).cloned())
            .and_then(|nodes| {
                let found_id = find_ax_node_by_backend_id(&nodes, *backend_id)?;
                Some((nodes, found_id))
            });
            if let Some((partial_nodes, found_id)) = partial {
                (
                    AxFrameStore::from_nodes(
                        None,
                        loader_id.clone(),
                        None,
                        found_id.clone(),
                        partial_nodes,
                        false,
                    ),
                    Some(found_id),
                )
            } else {
                let ax_reply = page_call(
                    connection,
                    scope,
                    "Accessibility.getFullAXTree",
                    json!({}),
                    deadline,
                    dialog,
                )
                .map_err(|failure| failure.describe("could not read the accessibility tree"))?;
                let raw_nodes = ax_reply
                    .get("nodes")
                    .and_then(Value::as_array)
                    .cloned()
                    .ok_or_else(|| "the browser did not return accessibility nodes".to_string())?;
                let found_id = find_ax_node_by_backend_id(&raw_nodes, *backend_id).ok_or_else(
                    || {
                        format!(
                            "ref `{}` is no longer in the accessibility tree; run `da session snapshot` without `--ref`",
                            scope_ref.unwrap_or("")
                        )
                    },
                )?;
                let root_id = find_ax_root_id(&raw_nodes).unwrap_or_else(|| found_id.clone());
                (
                    AxFrameStore::from_nodes(
                        None,
                        loader_id.clone(),
                        None,
                        root_id,
                        raw_nodes,
                        true,
                    ),
                    Some(found_id),
                )
            }
        }
        (Some((backend_id, chain)), false) if chain.is_empty() => {
            let ax_reply = page_call(
                connection,
                scope,
                "Accessibility.getFullAXTree",
                json!({}),
                deadline,
                dialog,
            )
            .map_err(|failure| failure.describe("could not read the accessibility tree"))?;
            let raw_nodes = ax_reply
                .get("nodes")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| "the browser did not return accessibility nodes".to_string())?;
            let found_id = find_ax_node_by_backend_id(&raw_nodes, *backend_id).ok_or_else(|| {
                format!(
                    "ref `{}` is no longer in the accessibility tree; run `da session snapshot` without `--ref`",
                    scope_ref.unwrap_or("")
                )
            })?;
            let root_id = find_ax_root_id(&raw_nodes).unwrap_or_else(|| found_id.clone());
            (
                AxFrameStore::from_nodes(None, loader_id.clone(), None, root_id, raw_nodes, true),
                Some(found_id),
            )
        }
        _ => {
            let ax_params = if lazy_supported {
                json!({ "depth": AX_SEED_DEPTH })
            } else {
                json!({})
            };
            let ax_reply = page_call(
                connection,
                scope,
                "Accessibility.getFullAXTree",
                ax_params,
                deadline,
                dialog,
            )
            .map_err(|failure| failure.describe("could not read the accessibility tree"))?;
            let raw_nodes = ax_reply
                .get("nodes")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| "the browser did not return accessibility nodes".to_string())?;
            let root_id = find_ax_root_id(&raw_nodes)
                .ok_or_else(|| "the accessibility tree is empty".to_string())?;
            (
                AxFrameStore::from_nodes(
                    None,
                    loader_id.clone(),
                    None,
                    root_id,
                    raw_nodes,
                    !lazy_supported,
                ),
                None,
            )
        }
    };

    // 2. Collect accessible same-origin child frames (indices 1..).
    let mut frames = vec![main_store];
    collect_same_origin_child_frames(
        connection,
        scope,
        &frame_tree.children,
        1,
        max_depth.min(MAX_FRAME_DEPTH),
        lazy_supported,
        scoped_frame_id.as_deref(),
        deadline,
        dialog,
        &mut frames,
    );

    let mut child_frames_by_owner: HashMap<i64, usize> =
        HashMap::with_capacity(frames.len().saturating_sub(1));
    let mut child_frames_by_id: HashMap<String, usize> =
        HashMap::with_capacity(frames.len().saturating_sub(1));
    for (idx, frame) in frames.iter().enumerate().skip(1) {
        if let Some(ref fid) = frame.frame_id {
            child_frames_by_id.insert(fid.clone(), idx);
        }
        if let Some(owner_id) = frame.owner_backend_node_id {
            child_frames_by_owner.insert(owner_id, idx);
        }
    }

    let (start_frame_idx, start_root_id, initial_chain) = match scoped_entry {
        Some((backend_id, frame_chain)) => {
            if let Some(last_frame) = frame_chain.last() {
                let frame_idx = child_frames_by_id
                    .get(last_frame.frame_id.as_str())
                    .copied()
                    .ok_or_else(|| {
                        format!(
                            "ref `{}` is in an iframe that is no longer accessible; run `da session snapshot` without `--ref`",
                            scope_ref.unwrap_or("")
                        )
                    })?;
                let found_id =
                    find_ax_node_in_map_by_backend_id(&frames[frame_idx].nodes, backend_id)
                        .ok_or_else(|| {
                            format!(
                                "ref `{}` is no longer in the accessibility tree; run `da session snapshot` without `--ref`",
                                scope_ref.unwrap_or("")
                            )
                        })?;
                (frame_idx, found_id, frame_chain)
            } else {
                let found_id = scoped_main_root_id.ok_or_else(|| {
                    format!(
                        "ref `{}` is no longer in the accessibility tree; run `da session snapshot` without `--ref`",
                        scope_ref.unwrap_or("")
                    )
                })?;
                (0, found_id, Vec::new())
            }
        }
        None => {
            let root = frames[0].root_node_id.clone();
            (0, root, Vec::new())
        }
    };

    let mut visited_frames: Vec<String> = initial_chain
        .iter()
        .map(|entry| entry.frame_id.clone())
        .collect();
    let mut fetcher = CdpAxFetcher {
        connection,
        scope,
        deadline,
        dialog,
    };
    let mut builder = TreeBuilder {
        loader_id: &loader_id,
        frames: &mut frames,
        child_frames_by_owner: &child_frames_by_owner,
        fetcher: &mut fetcher,
        max_depth,
        max_nodes,
        emitted: 0,
        next_ref: 1,
        truncated: false,
        refs: RefStore::default(),
    };

    let tree = builder.collect_node(
        start_frame_idx,
        &start_root_id,
        0,
        "",
        "",
        &initial_chain,
        scope_ref.is_none(),
        &mut visited_frames,
    );

    let snapshot = json!({
        "url": url,
        "title": title,
        "truncated": builder.truncated,
        "node_count": builder.emitted,
        "max_depth": max_depth,
        "max_nodes": max_nodes,
        "tree": tree,
    });

    Ok((snapshot, builder.refs))
}

struct TreeBuilder<'a, F: AxChildFetcher> {
    loader_id: &'a str,
    frames: &'a mut [AxFrameStore],
    child_frames_by_owner: &'a HashMap<i64, usize>,
    fetcher: &'a mut F,
    max_depth: usize,
    max_nodes: usize,
    emitted: usize,
    next_ref: usize,
    truncated: bool,
    refs: RefStore,
}

impl<F: AxChildFetcher> TreeBuilder<'_, F> {
    /// Lazily loads any missing direct children of `parent_node_id` via
    /// `Accessibility.getChildAXNodes`, falling back once to `Accessibility.getFullAXTree`
    /// if the target does not support incremental child queries.
    fn ensure_children_loaded(
        &mut self,
        frame_idx: usize,
        parent_node_id: &str,
        child_ids: &[String],
    ) {
        if child_ids.is_empty() || self.emitted >= self.max_nodes {
            return;
        }
        let needs_fetch = {
            let frame = &self.frames[frame_idx];
            !frame.complete
                && !frame.expanded_parents.contains(parent_node_id)
                && child_ids.iter().any(|cid| !frame.nodes.contains_key(cid))
        };
        if !needs_fetch {
            return;
        }
        let frame_id = self.frames[frame_idx].frame_id.clone();
        self.frames[frame_idx]
            .expanded_parents
            .insert(parent_node_id.to_string());
        match self
            .fetcher
            .fetch_children(frame_id.as_deref(), parent_node_id)
        {
            Ok(children) => {
                self.frames[frame_idx].insert_nodes(children);
            }
            Err(()) => {
                if let Ok(all_nodes) = self.fetcher.fetch_full_tree(frame_id.as_deref()) {
                    self.frames[frame_idx].insert_nodes(all_nodes);
                    self.frames[frame_idx].complete = true;
                }
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "recursive AX tree walk carries active frame index, chain, and cycle guard"
    )]
    fn collect_node(
        &mut self,
        frame_idx: usize,
        node_id: &str,
        depth: usize,
        parent_role: &str,
        parent_name: &str,
        frame_chain: &[FrameRef],
        unwrap_root_web_area: bool,
        visited_frames: &mut Vec<String>,
    ) -> Vec<Value> {
        let Some((ignored, role, name, backend_id, value_prop, states, child_ids)) =
            self.frames[frame_idx].nodes.get(node_id).map(|node| {
                let ignored = node.get("ignored").and_then(Value::as_bool) == Some(true);
                let role = node
                    .pointer("/role/value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let name = node
                    .pointer("/name/value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let backend_id = node.get("backendDOMNodeId").and_then(Value::as_i64);
                let value_prop = node.pointer("/value/value").cloned();
                let states = extract_states(node);
                let child_ids: Vec<String> = node
                    .get("childIds")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                (
                    ignored, role, name, backend_id, value_prop, states, child_ids,
                )
            })
        else {
            return Vec::new();
        };

        if matches!(role.as_str(), "InlineTextBox" | "LineBreak") {
            return Vec::new();
        }

        if ignored {
            self.ensure_children_loaded(frame_idx, node_id, &child_ids);
            return self.collect_children(
                frame_idx,
                &child_ids,
                depth,
                parent_role,
                parent_name,
                frame_chain,
                visited_frames,
            );
        }

        if role == "StaticText"
            && !parent_name.is_empty()
            && name == parent_name
            && matches!(
                parent_role,
                "button"
                    | "link"
                    | "heading"
                    | "menuitem"
                    | "menuitemcheckbox"
                    | "menuitemradio"
                    | "tab"
                    | "checkbox"
                    | "radio"
                    | "option"
                    | "switch"
                    | "label"
            )
        {
            return Vec::new();
        }

        if unwrap_root_web_area && role == "RootWebArea" {
            self.ensure_children_loaded(frame_idx, node_id, &child_ids);
            return self.collect_children(
                frame_idx,
                &child_ids,
                depth,
                &role,
                &name,
                frame_chain,
                visited_frames,
            );
        }

        let matching_child_frame_idx = backend_id
            .and_then(|id| self.child_frames_by_owner.get(&id).copied())
            .filter(|&child_idx| {
                let Some(ref fid) = self.frames[child_idx].frame_id else {
                    return false;
                };
                !visited_frames.iter().any(|seen| seen == fid)
            });

        // Always route frame expansion through `expand_child_frame` so same-origin
        // child frames record `FrameRef` in `frame_chain` and inaccessible frames
        // never leak an inlined `RootWebArea` from the parent AX tree.
        let is_frame_owner = matching_child_frame_idx.is_some()
            || matches!(role.as_str(), "Iframe" | "IframePresentational");
        let child_ids: Vec<String> = if is_frame_owner {
            self.ensure_children_loaded(frame_idx, node_id, &child_ids);
            child_ids
                .into_iter()
                .filter(|cid| {
                    self.frames[frame_idx]
                        .nodes
                        .get(cid)
                        .and_then(|child| child.pointer("/role/value"))
                        .and_then(Value::as_str)
                        != Some("RootWebArea")
                })
                .collect()
        } else {
            child_ids
        };

        if matches!(role.as_str(), "generic" | "none")
            && name.is_empty()
            && value_prop.is_none()
            && states.is_empty()
        {
            self.ensure_children_loaded(frame_idx, node_id, &child_ids);
            let mut out = self.collect_children(
                frame_idx,
                &child_ids,
                depth,
                parent_role,
                parent_name,
                frame_chain,
                visited_frames,
            );
            if let Some(child_idx) = matching_child_frame_idx {
                out.extend(self.expand_child_frame(
                    child_idx,
                    depth,
                    parent_role,
                    parent_name,
                    frame_chain,
                    visited_frames,
                ));
            }
            return out;
        }

        if self.emitted >= self.max_nodes || depth > self.max_depth {
            self.truncated = true;
            return Vec::new();
        }

        self.emitted += 1;
        let mut obj = Map::new();

        if let Some(backend_id) = backend_id {
            let ref_id = format!("e{}", self.next_ref);
            self.next_ref += 1;
            self.refs.refs.insert(
                ref_id.clone(),
                RefEntry {
                    backend_node_id: backend_id,
                    loader_id: self.loader_id.to_string(),
                    frame_chain: frame_chain.to_vec(),
                },
            );
            obj.insert("ref".to_string(), Value::String(ref_id));
        }

        obj.insert("role".to_string(), Value::String(role.clone()));
        if !name.is_empty() {
            obj.insert("name".to_string(), Value::String(name.clone()));
        }
        if let Some(val) = value_prop {
            obj.insert("value".to_string(), val);
        }
        for (k, v) in states {
            obj.insert(k, v);
        }

        // In Chromium's accessibility tree, `StaticText` nodes only hold
        // `InlineTextBox`/`LineBreak` children which `collect_node` discards;
        // skipping remote `getChildAXNodes` fetches for `StaticText` eliminates
        // unnecessary round-trips on text-heavy pages.
        if role != "StaticText" {
            self.ensure_children_loaded(frame_idx, node_id, &child_ids);
        }
        let mut children = self.collect_children(
            frame_idx,
            &child_ids,
            depth + 1,
            &role,
            &name,
            frame_chain,
            visited_frames,
        );
        if let Some(child_idx) = matching_child_frame_idx {
            children.extend(self.expand_child_frame(
                child_idx,
                depth + 1,
                &role,
                &name,
                frame_chain,
                visited_frames,
            ));
        }
        if !children.is_empty() {
            obj.insert("children".to_string(), Value::Array(children));
        }

        vec![Value::Object(obj)]
    }

    fn expand_child_frame(
        &mut self,
        child_idx: usize,
        depth: usize,
        parent_role: &str,
        parent_name: &str,
        frame_chain: &[FrameRef],
        visited_frames: &mut Vec<String>,
    ) -> Vec<Value> {
        if self.emitted >= self.max_nodes || depth > self.max_depth {
            self.truncated = true;
            return Vec::new();
        }
        let Some(frame_id) = self.frames[child_idx].frame_id.clone() else {
            return Vec::new();
        };
        let Some(owner_backend_node_id) = self.frames[child_idx].owner_backend_node_id else {
            return Vec::new();
        };
        let child_loader_id = self.frames[child_idx].loader_id.clone();
        let child_root_id = self.frames[child_idx].root_node_id.clone();

        visited_frames.push(frame_id.clone());
        let mut next_chain = Vec::with_capacity(frame_chain.len() + 1);
        next_chain.extend_from_slice(frame_chain);
        next_chain.push(FrameRef {
            frame_id,
            loader_id: child_loader_id,
            owner_backend_node_id,
        });
        let out = self.collect_node(
            child_idx,
            &child_root_id,
            depth,
            parent_role,
            parent_name,
            &next_chain,
            true,
            visited_frames,
        );
        visited_frames.pop();
        out
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "recursive AX tree walk carries active frame index, chain, and cycle guard"
    )]
    fn collect_children(
        &mut self,
        frame_idx: usize,
        child_ids: &[String],
        depth: usize,
        parent_role: &str,
        parent_name: &str,
        frame_chain: &[FrameRef],
        visited_frames: &mut Vec<String>,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        for child_id in child_ids {
            if self.emitted >= self.max_nodes {
                self.truncated = true;
                break;
            }
            out.extend(self.collect_node(
                frame_idx,
                child_id,
                depth,
                parent_role,
                parent_name,
                frame_chain,
                false,
                visited_frames,
            ));
        }
        out
    }
}

fn extract_states(node: &Value) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let Some(props) = node.get("properties").and_then(Value::as_array) else {
        return out;
    };
    for prop in props {
        let Some(prop_name) = prop.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(val) = prop.pointer("/value/value") else {
            continue;
        };
        match prop_name {
            "disabled" | "selected" if val == &Value::Bool(true) => {
                out.push((prop_name.to_string(), Value::Bool(true)));
            }
            "expanded" if val.is_boolean() => {
                out.push((prop_name.to_string(), val.clone()));
            }
            "checked" => {
                out.push((prop_name.to_string(), val.clone()));
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoopFetcher;

    impl AxChildFetcher for NoopFetcher {
        fn fetch_children(
            &mut self,
            _frame_id: Option<&str>,
            _parent_node_id: &str,
        ) -> Result<Vec<Value>, ()> {
            Err(())
        }

        fn fetch_full_tree(&mut self, _frame_id: Option<&str>) -> Result<Vec<Value>, ()> {
            Err(())
        }
    }

    struct MockLazyFetcher {
        all_nodes: HashMap<String, Value>,
        fail_children: bool,
        child_calls: Vec<String>,
        full_calls: usize,
    }

    impl AxChildFetcher for MockLazyFetcher {
        fn fetch_children(
            &mut self,
            _frame_id: Option<&str>,
            parent_node_id: &str,
        ) -> Result<Vec<Value>, ()> {
            self.child_calls.push(parent_node_id.to_string());
            if self.fail_children {
                return Err(());
            }
            let Some(parent) = self.all_nodes.get(parent_node_id) else {
                return Ok(Vec::new());
            };
            let children = parent
                .get("childIds")
                .and_then(Value::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(Value::as_str)
                        .filter_map(|id| self.all_nodes.get(id).cloned())
                        .collect()
                })
                .unwrap_or_default();
            Ok(children)
        }

        fn fetch_full_tree(&mut self, _frame_id: Option<&str>) -> Result<Vec<Value>, ()> {
            self.full_calls += 1;
            Ok(self.all_nodes.values().cloned().collect())
        }
    }

    #[test]
    fn ref_entry_deserializes_legacy_handles_without_frame_chain() {
        let legacy = json!({
            "refs": {
                "e1": {
                    "backend_node_id": 42,
                    "loader_id": "loader-1"
                }
            }
        });
        let store: RefStore = serde_json::from_value(legacy).expect("legacy ref store");
        assert_eq!(store.refs["e1"].backend_node_id, 42);
        assert!(store.refs["e1"].frame_chain.is_empty());
    }

    #[test]
    fn find_frame_loader_id_walks_nested_frame_tree() {
        let raw = json!({
            "frame": { "id": "main", "loaderId": "L0" },
            "childFrames": [
                {
                    "frame": { "id": "child-1", "loaderId": "L1" },
                    "childFrames": [
                        {
                            "frame": { "id": "grandchild", "loaderId": "L2" }
                        }
                    ]
                }
            ]
        });
        let root = parse_frame_node(&raw).expect("valid frame tree");
        assert_eq!(find_frame_loader_id(&root, "main"), Some("L0"));
        assert_eq!(find_frame_loader_id(&root, "child-1"), Some("L1"));
        assert_eq!(find_frame_loader_id(&root, "grandchild"), Some("L2"));
        assert_eq!(find_frame_loader_id(&root, "missing"), None);
    }

    #[test]
    fn tree_builder_tracks_frame_chain_and_blocks_inlined_inaccessible_iframe_web_area() {
        let main_nodes = vec![
            json!({
                "nodeId": "main-root",
                "role": { "value": "RootWebArea" },
                "childIds": ["same-iframe", "opaque-iframe"]
            }),
            json!({
                "nodeId": "same-iframe",
                "backendDOMNodeId": 100,
                "role": { "value": "Iframe" },
                "name": { "value": "Payment" },
                "childIds": ["inlined-same-doc"]
            }),
            json!({
                "nodeId": "inlined-same-doc",
                "role": { "value": "RootWebArea" },
                "childIds": ["inlined-dup-btn"]
            }),
            json!({
                "nodeId": "inlined-dup-btn",
                "backendDOMNodeId": 200,
                "role": { "value": "button" },
                "name": { "value": "Pay" }
            }),
            json!({
                "nodeId": "opaque-iframe",
                "backendDOMNodeId": 300,
                "role": { "value": "Iframe" },
                "name": { "value": "Sandboxed" },
                "childIds": ["inlined-opaque-doc"]
            }),
            json!({
                "nodeId": "inlined-opaque-doc",
                "role": { "value": "RootWebArea" },
                "childIds": ["opaque-secret-btn"]
            }),
            json!({
                "nodeId": "opaque-secret-btn",
                "backendDOMNodeId": 301,
                "role": { "value": "button" },
                "name": { "value": "Secret" }
            }),
        ];
        let child_nodes = vec![
            json!({
                "nodeId": "child-root",
                "role": { "value": "RootWebArea" },
                "childIds": ["child-pay-btn"]
            }),
            json!({
                "nodeId": "child-pay-btn",
                "backendDOMNodeId": 200,
                "role": { "value": "button" },
                "name": { "value": "Pay" }
            }),
        ];

        let mut frames = vec![
            AxFrameStore::from_nodes(
                None,
                "loader-main".to_string(),
                None,
                "main-root".to_string(),
                main_nodes,
                true,
            ),
            AxFrameStore::from_nodes(
                Some("frame-pay".to_string()),
                "loader-pay".to_string(),
                Some(100),
                "child-root".to_string(),
                child_nodes,
                true,
            ),
        ];
        let mut child_frames_by_owner = HashMap::new();
        child_frames_by_owner.insert(100, 1);

        let mut fetcher = NoopFetcher;
        let mut builder = TreeBuilder {
            loader_id: "loader-main",
            frames: &mut frames,
            child_frames_by_owner: &child_frames_by_owner,
            fetcher: &mut fetcher,
            max_depth: DEFAULT_MAX_DEPTH,
            max_nodes: DEFAULT_MAX_NODES,
            emitted: 0,
            next_ref: 1,
            truncated: false,
            refs: RefStore::default(),
        };
        let mut visited = Vec::new();
        let tree = builder.collect_node(0, "main-root", 0, "", "", &[], true, &mut visited);

        let rendered = serde_json::to_string(&tree).expect("serialize tree");
        assert!(
            rendered.contains("\"Pay\""),
            "expected child frame button: {rendered}"
        );
        assert!(
            !rendered.contains("\"Secret\""),
            "inaccessible iframe must not leak inlined RootWebArea: {rendered}"
        );
        let pay_entries: Vec<&RefEntry> = builder
            .refs
            .refs
            .values()
            .filter(|entry| entry.backend_node_id == 200)
            .collect();
        assert_eq!(
            pay_entries.len(),
            1,
            "Pay button must be emitted exactly once"
        );
        assert_eq!(
            pay_entries[0].frame_chain,
            vec![FrameRef {
                frame_id: "frame-pay".to_string(),
                loader_id: "loader-pay".to_string(),
                owner_backend_node_id: 100,
            }]
        );
    }

    #[test]
    fn lazy_dfs_matches_full_tree_stops_at_max_nodes_and_skips_static_text_children() {
        // Build a synthetic AX tree with 10 generic/ignored wrapper levels (past AX_SEED_DEPTH),
        // followed by a list containing 20 items: each item has a StaticText with an InlineTextBox
        // child plus a button, and a second huge sibling subtree that must never be fetched once
        // `max_nodes = 8` is reached.
        let mut all_vec = Vec::new();
        all_vec.push(json!({
            "nodeId": "root",
            "role": { "value": "RootWebArea" },
            "childIds": ["wrap-0", "huge-tail"]
        }));
        for i in 0..10 {
            let next = if i == 9 {
                "list".to_string()
            } else {
                format!("wrap-{}", i + 1)
            };
            all_vec.push(json!({
                "nodeId": format!("wrap-{i}"),
                "ignored": i % 2 == 0,
                "role": { "value": "generic" },
                "childIds": [next]
            }));
        }
        let item_ids: Vec<String> = (0..10).map(|i| format!("item-{i}")).collect();
        all_vec.push(json!({
            "nodeId": "list",
            "backendDOMNodeId": 500,
            "role": { "value": "list" },
            "childIds": item_ids
        }));
        for i in 0..10 {
            all_vec.push(json!({
                "nodeId": format!("item-{i}"),
                "backendDOMNodeId": 600 + i as i64,
                "role": { "value": "listitem" },
                "childIds": [format!("txt-{i}"), format!("btn-{i}")]
            }));
            all_vec.push(json!({
                "nodeId": format!("txt-{i}"),
                "backendDOMNodeId": 700 + i as i64,
                "role": { "value": "StaticText" },
                "name": { "value": format!("Row {i}") },
                "childIds": [format!("inline-{i}")]
            }));
            all_vec.push(json!({
                "nodeId": format!("inline-{i}"),
                "role": { "value": "InlineTextBox" },
                "name": { "value": format!("Row {i}") }
            }));
            all_vec.push(json!({
                "nodeId": format!("btn-{i}"),
                "backendDOMNodeId": 800 + i as i64,
                "role": { "value": "button" },
                "name": { "value": format!("Open {i}") }
            }));
        }
        all_vec.push(json!({
            "nodeId": "huge-tail",
            "role": { "value": "generic" },
            "childIds": ["tail-leaf"]
        }));
        all_vec.push(json!({
            "nodeId": "tail-leaf",
            "backendDOMNodeId": 9999,
            "role": { "value": "button" },
            "name": { "value": "Unreachable" }
        }));

        // 1. Full-tree reference run.
        let mut full_frames = vec![AxFrameStore::from_nodes(
            None,
            "L1".to_string(),
            None,
            "root".to_string(),
            all_vec.clone(),
            true,
        )];
        let empty_owners = HashMap::new();
        let mut noop = NoopFetcher;
        let mut full_builder = TreeBuilder {
            loader_id: "L1",
            frames: &mut full_frames,
            child_frames_by_owner: &empty_owners,
            fetcher: &mut noop,
            max_depth: DEFAULT_MAX_DEPTH,
            max_nodes: 8,
            emitted: 0,
            next_ref: 1,
            truncated: false,
            refs: RefStore::default(),
        };
        let full_tree = full_builder.collect_node(0, "root", 0, "", "", &[], true, &mut Vec::new());

        // 2. Shallow seed (only root + wrap-0..wrap-3) + lazy DFS run.
        let seed_nodes: Vec<Value> = all_vec
            .iter()
            .filter(|n| {
                matches!(
                    n.get("nodeId").and_then(Value::as_str),
                    Some("root" | "wrap-0" | "wrap-1" | "wrap-2" | "wrap-3")
                )
            })
            .cloned()
            .collect();
        let all_map: HashMap<String, Value> = all_vec
            .iter()
            .filter_map(|n| {
                n.get("nodeId")
                    .and_then(Value::as_str)
                    .map(|id| (id.to_string(), n.clone()))
            })
            .collect();
        let mut lazy_frames = vec![AxFrameStore::from_nodes(
            None,
            "L1".to_string(),
            None,
            "root".to_string(),
            seed_nodes.clone(),
            false,
        )];
        let mut lazy_fetcher = MockLazyFetcher {
            all_nodes: all_map.clone(),
            fail_children: false,
            child_calls: Vec::new(),
            full_calls: 0,
        };
        let mut lazy_builder = TreeBuilder {
            loader_id: "L1",
            frames: &mut lazy_frames,
            child_frames_by_owner: &empty_owners,
            fetcher: &mut lazy_fetcher,
            max_depth: DEFAULT_MAX_DEPTH,
            max_nodes: 8,
            emitted: 0,
            next_ref: 1,
            truncated: false,
            refs: RefStore::default(),
        };
        let lazy_tree = lazy_builder.collect_node(0, "root", 0, "", "", &[], true, &mut Vec::new());

        assert_eq!(lazy_tree, full_tree, "lazy DFS output must match full tree");
        assert_eq!(lazy_builder.emitted, full_builder.emitted);
        assert_eq!(lazy_builder.truncated, full_builder.truncated);
        assert_eq!(lazy_builder.refs.refs, full_builder.refs.refs);
        assert_eq!(lazy_fetcher.full_calls, 0);
        assert!(
            !lazy_fetcher
                .child_calls
                .iter()
                .any(|id| id.starts_with("txt-")),
            "StaticText nodes must not trigger getChildAXNodes: {:?}",
            lazy_fetcher.child_calls
        );
        assert!(
            !lazy_fetcher.child_calls.iter().any(|id| id == "huge-tail"),
            "subtrees past max_nodes must never be fetched: {:?}",
            lazy_fetcher.child_calls
        );

        // 3. Fallback when getChildAXNodes fails: falls back once to fetch_full_tree and matches!
        let mut fb_frames = vec![AxFrameStore::from_nodes(
            None,
            "L1".to_string(),
            None,
            "root".to_string(),
            seed_nodes,
            false,
        )];
        let mut fb_fetcher = MockLazyFetcher {
            all_nodes: all_map,
            fail_children: true,
            child_calls: Vec::new(),
            full_calls: 0,
        };
        let mut fb_builder = TreeBuilder {
            loader_id: "L1",
            frames: &mut fb_frames,
            child_frames_by_owner: &empty_owners,
            fetcher: &mut fb_fetcher,
            max_depth: DEFAULT_MAX_DEPTH,
            max_nodes: 8,
            emitted: 0,
            next_ref: 1,
            truncated: false,
            refs: RefStore::default(),
        };
        let fb_tree = fb_builder.collect_node(0, "root", 0, "", "", &[], true, &mut Vec::new());
        assert_eq!(fb_tree, full_tree);
        assert_eq!(fb_fetcher.full_calls, 1);
    }
}
