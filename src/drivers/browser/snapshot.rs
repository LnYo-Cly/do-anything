//! Accessibility-tree snapshots and stable `ref` tracking for `da session`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::cdp::{CdpError, Connection, Deadline};
use super::{
    DialogContext, PageFailure, PageScope, page_call, page_call_function, page_evaluate,
    step_error_text,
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

/// Returns `true` when `failure` is a non-death CDP protocol error (e.g., an
/// unsupported optional Accessibility method or detached iframe/node) where
/// falling back to a full tree or skipping a child frame is safe. Fatal
/// conditions (target death/abort, transport disconnect, deadline expiry, or
/// fail-fast JS dialog) return `false` and must be propagated immediately.
fn is_recoverable_method_error(failure: &PageFailure) -> bool {
    !failure.is_death() && matches!(failure.error(), CdpError::Method { .. })
}

/// In-memory AX node cache for one document frame (main document or child iframe),
/// populated initially via a shallow `getFullAXTree({ depth })` or `getPartialAXTree`
/// seed and expanded lazily in DFS order as `TreeBuilder` traverses frontier nodes.
struct AxFrameStore {
    frame_id: Option<String>,
    loader_id: String,
    owner_backend_node_id: Option<i64>,
    root_node_id: String,
    scoped_node_id: Option<String>,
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
            scoped_node_id: None,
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum AxFetchError {
    /// Non-death `CdpError::Method` eligible for full-tree fallback.
    Method(String),
    /// Fatal CDP failure (dialog, target death/abort, transport, timeout)
    /// that must abort snapshot capture immediately without fallback.
    Fatal(String),
}

trait AxChildFetcher {
    fn fetch_children(
        &mut self,
        frame_id: Option<&str>,
        parent_node_id: &str,
    ) -> Result<Vec<Value>, AxFetchError>;

    fn fetch_full_tree(&mut self, frame_id: Option<&str>) -> Result<Vec<Value>, AxFetchError>;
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
    ) -> Result<Vec<Value>, AxFetchError> {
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
        .map_err(|failure| {
            let msg = failure.describe("could not read the accessibility tree");
            if is_recoverable_method_error(&failure) {
                AxFetchError::Method(msg)
            } else {
                AxFetchError::Fatal(msg)
            }
        })?;
        Ok(reply
            .get("nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    fn fetch_full_tree(&mut self, frame_id: Option<&str>) -> Result<Vec<Value>, AxFetchError> {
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
        .map_err(|failure| {
            let msg = failure.describe("could not read the accessibility tree");
            if is_recoverable_method_error(&failure) {
                AxFetchError::Method(msg)
            } else {
                AxFetchError::Fatal(msg)
            }
        })?;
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
            CdpError::Method { .. } => StepError::Execution(format!(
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
    scoped_target: Option<(&str, i64)>,
    deadline: Deadline,
    dialog: &mut DialogContext,
    out: &mut Vec<AxFrameStore>,
) -> Result<(), String> {
    if depth > max_frame_depth || deadline.passed() {
        return Ok(());
    }
    for child in children {
        let owner = match page_call(
            connection,
            scope,
            "DOM.getFrameOwner",
            json!({ "frameId": child.frame_id }),
            deadline,
            dialog,
        ) {
            Ok(reply) => reply,
            Err(failure) if is_recoverable_method_error(&failure) => continue,
            Err(failure) => return Err(failure.describe("could not inspect child frame")),
        };
        let Some(owner_backend_node_id) = owner.get("backendNodeId").and_then(Value::as_i64) else {
            continue;
        };
        let resolved_owner = match page_call(
            connection,
            scope,
            "DOM.resolveNode",
            json!({ "backendNodeId": owner_backend_node_id }),
            deadline,
            dialog,
        ) {
            Ok(reply) => reply,
            Err(failure) if is_recoverable_method_error(&failure) => continue,
            Err(failure) => return Err(failure.describe("could not inspect child frame")),
        };
        let Some(owner_object_id) = resolved_owner
            .pointer("/object/objectId")
            .and_then(Value::as_str)
        else {
            continue;
        };
        let accessible = match page_call_function(
            connection,
            scope,
            owner_object_id,
            FRAME_SAME_ORIGIN_ACCESSIBLE_FN,
            deadline,
            dialog,
        ) {
            Ok(value) => value,
            Err(failure)
                if is_recoverable_method_error(&failure)
                    || matches!(failure.error(), CdpError::Script(_)) =>
            {
                continue;
            }
            Err(failure) => return Err(failure.describe("could not inspect child frame")),
        };
        if accessible != Value::Bool(true) {
            continue;
        }
        let is_scoped_frame = scoped_target.is_some_and(|(fid, _)| fid == child.frame_id.as_str());
        let need_full_frame = !lazy_supported || is_scoped_frame;
        let ax_params = if need_full_frame {
            json!({ "frameId": child.frame_id })
        } else {
            json!({ "frameId": child.frame_id, "depth": AX_SEED_DEPTH })
        };
        let ax_reply = match page_call(
            connection,
            scope,
            "Accessibility.getFullAXTree",
            ax_params,
            deadline,
            dialog,
        ) {
            Ok(reply) => reply,
            Err(failure) if is_recoverable_method_error(&failure) => continue,
            Err(failure) => {
                return Err(failure.describe("could not read child frame accessibility tree"));
            }
        };
        let Some(raw_nodes) = ax_reply.get("nodes").and_then(Value::as_array).cloned() else {
            continue;
        };
        let Some(root_node_id) = find_ax_root_id(&raw_nodes) else {
            continue;
        };
        // Resolve the scoped `--ref` node in deterministic CDP document order
        // before indexing `raw_nodes` into the HashMap.
        let scoped_node_id = scoped_target.and_then(|(fid, backend_id)| {
            if fid == child.frame_id.as_str() {
                find_ax_node_by_backend_id(&raw_nodes, backend_id)
            } else {
                None
            }
        });
        let mut store = AxFrameStore::from_nodes(
            Some(child.frame_id.clone()),
            child.loader_id.clone(),
            Some(owner_backend_node_id),
            root_node_id,
            raw_nodes,
            need_full_frame,
        );
        store.scoped_node_id = scoped_node_id;
        out.push(store);
        collect_same_origin_child_frames(
            connection,
            scope,
            &child.children,
            depth + 1,
            max_frame_depth,
            lazy_supported,
            scoped_target,
            deadline,
            dialog,
            out,
        )?;
    }
    Ok(())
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
    // Only non-death `CdpError::Method` falls back to full `getFullAXTree({})`;
    // fatal CDP errors (including fail-fast JS dialogs) propagate immediately.
    let mut lazy_supported = match page_call(
        connection,
        scope,
        "Accessibility.enable",
        json!({}),
        deadline,
        dialog,
    ) {
        Ok(_) => true,
        Err(failure) if is_recoverable_method_error(&failure) => false,
        Err(failure) => return Err(failure.describe("could not enable accessibility")),
    };

    let scoped_target = scoped_entry
        .as_ref()
        .and_then(|(backend_id, chain)| chain.last().map(|f| (f.frame_id.as_str(), *backend_id)));

    // 1. Seed the main-frame AX store (index 0).
    let (main_store, scoped_main_root_id) = match (&scoped_entry, lazy_supported) {
        (Some((backend_id, chain)), true) if chain.is_empty() => {
            // Fast path for main-frame `--ref` scoping: locate the starting AX node via
            // `Accessibility.getPartialAXTree` instead of fetching tens of thousands of nodes.
            let partial = match page_call(
                connection,
                scope,
                "Accessibility.getPartialAXTree",
                json!({ "backendNodeId": *backend_id, "fetchRelatives": false }),
                deadline,
                dialog,
            ) {
                Ok(reply) => reply
                    .get("nodes")
                    .and_then(Value::as_array)
                    .cloned()
                    .and_then(|nodes| {
                        let found_id = find_ax_node_by_backend_id(&nodes, *backend_id)?;
                        Some((nodes, found_id))
                    }),
                Err(failure) if is_recoverable_method_error(&failure) => None,
                Err(failure) => {
                    return Err(failure.describe("could not read the accessibility tree"));
                }
            };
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
            let (ax_reply, main_complete) = if lazy_supported {
                match page_call(
                    connection,
                    scope,
                    "Accessibility.getFullAXTree",
                    json!({ "depth": AX_SEED_DEPTH }),
                    deadline,
                    dialog,
                ) {
                    Ok(reply) => (reply, false),
                    Err(failure) if is_recoverable_method_error(&failure) => {
                        lazy_supported = false;
                        let full = page_call(
                            connection,
                            scope,
                            "Accessibility.getFullAXTree",
                            json!({}),
                            deadline,
                            dialog,
                        )
                        .map_err(|f| f.describe("could not read the accessibility tree"))?;
                        (full, true)
                    }
                    Err(failure) => {
                        return Err(failure.describe("could not read the accessibility tree"));
                    }
                }
            } else {
                let full = page_call(
                    connection,
                    scope,
                    "Accessibility.getFullAXTree",
                    json!({}),
                    deadline,
                    dialog,
                )
                .map_err(|failure| failure.describe("could not read the accessibility tree"))?;
                (full, true)
            };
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
                    main_complete,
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
        scoped_target,
        deadline,
        dialog,
        &mut frames,
    )?;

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
        Some((_backend_id, frame_chain)) => {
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
                let found_id = frames[frame_idx].scoped_node_id.clone().ok_or_else(|| {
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
        fatal_error: None,
        refs: RefStore::default(),
    };

    let mut tree = builder.collect_node(
        start_frame_idx,
        &start_root_id,
        0,
        "",
        "",
        &initial_chain,
        scope_ref.is_none(),
        &mut visited_frames,
    );

    let (truncated, emitted, fatal_error, refs) = (
        builder.truncated,
        builder.emitted,
        builder.fatal_error,
        builder.refs,
    );
    if let Some(error) = fatal_error {
        return Err(error);
    }

    enrich_unnamed_icon_hints(connection, scope, &mut tree, &refs, deadline, dialog)?;

    let snapshot = json!({
        "url": url,
        "title": title,
        "truncated": truncated,
        "node_count": emitted,
        "max_depth": max_depth,
        "max_nodes": max_nodes,
        "tree": tree,
    });

    Ok((snapshot, refs))
}

/// Maximum unnamed icon/control nodes enriched with a static DOM `hint` per snapshot.
const MAX_DOM_HINT_ENRICHMENTS: usize = 48;

/// Maximum length in characters for one derived static DOM `hint`.
const MAX_DOM_HINT_LEN: usize = 48;

/// Classifies how `enrich_unnamed_icon_hints` reacts to a `DOM.describeNode` failure:
/// - `SkipNode`: non-death CDP `Method` error (e.g. detached node) -> skip that node.
/// - `StopEnriching`: non-death `Timeout` -> preserve best-effort hints already collected.
/// - `Fatal`: target death, abort, transport disconnect, or fail-fast JS dialog -> propagate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HintEnrichErrorAction {
    SkipNode,
    StopEnriching,
    Fatal,
}

fn classify_hint_enrich_error(failure: &PageFailure) -> HintEnrichErrorAction {
    if is_recoverable_method_error(failure) {
        HintEnrichErrorAction::SkipNode
    } else if !failure.is_death() && matches!(failure.error(), CdpError::Timeout { .. }) {
        HintEnrichErrorAction::StopEnriching
    } else {
        HintEnrichErrorAction::Fatal
    }
}

/// Best-effort static DOM `hint` enrichment for unnamed non-editable visual/control nodes
/// (such as CSS-icon `<span>` controls, icon-only `<button>` elements, or empty-`alt` images).
///
/// Security invariant: strictly limited to non-editable roles (`image`, `button`, `link`,
/// `menuitem`, `tab`, `canvas`, `generic`) with empty AX `name` and no `value`, reading only
/// static DOM attributes via `DOM.describeNode`—never editable inputs or live `.value`.
/// Locator invariant: writes `"hint"` (never overwrites `"name"`), preserving WAI-ARIA
/// accessible-name semantics.
fn enrich_unnamed_icon_hints(
    connection: &mut Connection,
    scope: &PageScope,
    tree: &mut [Value],
    refs: &RefStore,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(), String> {
    let mut candidate_refs = Vec::new();
    collect_dom_hint_candidates(tree, &mut candidate_refs);
    if candidate_refs.is_empty() {
        return Ok(());
    }

    let mut hints: HashMap<String, String> = HashMap::new();
    for ref_id in candidate_refs {
        if deadline.passed() {
            break;
        }
        let Some(entry) = refs.refs.get(&ref_id) else {
            continue;
        };
        let reply = match page_call(
            connection,
            scope,
            "DOM.describeNode",
            json!({ "backendNodeId": entry.backend_node_id, "depth": 0 }),
            deadline,
            dialog,
        ) {
            Ok(reply) => reply,
            Err(failure) => match classify_hint_enrich_error(&failure) {
                HintEnrichErrorAction::SkipNode => continue,
                HintEnrichErrorAction::StopEnriching => break,
                HintEnrichErrorAction::Fatal => {
                    return Err(failure.describe("could not inspect unnamed snapshot elements"));
                }
            },
        };
        let Some(node) = reply.get("node") else {
            continue;
        };
        let local_name = node
            .get("localName")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let attrs = parse_dom_attribute_pairs(node.get("attributes"));
        if let Some(hint) = derive_dom_hint(&attrs, local_name) {
            hints.insert(ref_id, hint);
        }
    }

    if !hints.is_empty() {
        apply_dom_hints(tree, &hints);
    }
    Ok(())
}

fn is_dom_hint_eligible_role(role: &str) -> bool {
    role.eq_ignore_ascii_case("image")
        || role.eq_ignore_ascii_case("button")
        || role.eq_ignore_ascii_case("link")
        || role.eq_ignore_ascii_case("menuitem")
        || role.eq_ignore_ascii_case("tab")
        || role.eq_ignore_ascii_case("canvas")
        || role.eq_ignore_ascii_case("generic")
}

fn collect_dom_hint_candidates(nodes: &[Value], out: &mut Vec<String>) {
    for node in nodes {
        if out.len() >= MAX_DOM_HINT_ENRICHMENTS {
            return;
        }
        let Some(obj) = node.as_object() else {
            continue;
        };
        let has_name = obj
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| !n.trim().is_empty());
        let has_value = obj.contains_key("value");
        let role = obj.get("role").and_then(Value::as_str).unwrap_or_default();
        let has_children = obj
            .get("children")
            .and_then(Value::as_array)
            .is_some_and(|kids| !kids.is_empty());
        let is_non_leaf_generic = role.eq_ignore_ascii_case("generic") && has_children;
        if !has_name
            && !has_value
            && !is_non_leaf_generic
            && is_dom_hint_eligible_role(role)
            && let Some(ref_id) = obj.get("ref").and_then(Value::as_str)
        {
            out.push(ref_id.to_string());
        }
        if let Some(children) = obj.get("children").and_then(Value::as_array) {
            collect_dom_hint_candidates(children, out);
        }
    }
}

fn apply_dom_hints(nodes: &mut [Value], hints: &HashMap<String, String>) {
    for node in nodes {
        let Some(obj) = node.as_object_mut() else {
            continue;
        };
        if let Some(ref_id) = obj.get("ref").and_then(Value::as_str)
            && let Some(hint) = hints.get(ref_id)
        {
            obj.insert("hint".to_string(), Value::String(hint.clone()));
        }
        if let Some(children) = obj.get_mut("children").and_then(Value::as_array_mut) {
            apply_dom_hints(children, hints);
        }
    }
}

fn parse_dom_attribute_pairs(raw: Option<&Value>) -> Vec<(String, String)> {
    let Some(items) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len() / 2);
    for [k_val, v_val] in items.as_chunks::<2>().0 {
        if let (Some(k), Some(v)) = (k_val.as_str(), v_val.as_str()) {
            out.push((k.to_ascii_lowercase(), v.to_string()));
        }
    }
    out
}

fn normalize_hint_text(raw: &str) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let truncated: String = collapsed.chars().take(MAX_DOM_HINT_LEN).collect();
    let trimmed = truncated.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn looks_like_generated_identifier(id: &str) -> bool {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_DOM_HINT_LEN {
        return true;
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with(":r")
        || lower.starts_with("ember")
        || lower.starts_with("react-")
        || lower.starts_with("mui-")
        || lower.starts_with("radix-")
        || lower.starts_with("uid")
        || lower.starts_with("el-")
        || lower.starts_with("css-")
        || lower.starts_with("sc-")
        || lower.starts_with("jsx-")
    {
        return true;
    }
    // Reject hex-like UUIDs / hashes (e.g. `9f8e7d6c5b4a`).
    let hex_len = lower
        .chars()
        .filter(|c| c.is_ascii_hexdigit() || *c == '-')
        .count();
    let digit_count = lower.chars().filter(char::is_ascii_digit).count();
    trimmed.len() >= 8 && hex_len == trimmed.len() && digit_count >= 2
}

fn is_noise_class_token(tok: &str) -> bool {
    if tok.len() <= 1 || tok.len() > 36 || tok.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if tok.contains(':') || tok.contains('[') || tok.contains('/') {
        return true;
    }
    let lower = tok.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "flex"
            | "grid"
            | "block"
            | "inline"
            | "inline-block"
            | "inline-flex"
            | "relative"
            | "absolute"
            | "fixed"
            | "sticky"
            | "static"
            | "hidden"
            | "hide"
            | "show"
            | "visible"
            | "invisible"
            | "sr-only"
            | "clearfix"
            | "container"
            | "wrapper"
            | "wrap"
            | "inner"
            | "outer"
            | "row"
            | "col"
            | "btn"
            | "button"
            | "icon"
            | "img"
            | "image"
            | "svg"
            | "fa"
            | "fas"
            | "far"
            | "fab"
            | "fal"
            | "fad"
            | "bi"
            | "mdi"
            | "material-icons"
            | "material-symbols-outlined"
            | "glyphicon"
    ) {
        return true;
    }
    const UTILITY_PREFIXES: &[&str] = &[
        "w-",
        "h-",
        "min-w-",
        "min-h-",
        "max-w-",
        "max-h-",
        "p-",
        "px-",
        "py-",
        "pt-",
        "pb-",
        "pl-",
        "pr-",
        "m-",
        "mx-",
        "my-",
        "mt-",
        "mb-",
        "ml-",
        "mr-",
        "text-",
        "bg-",
        "border-",
        "rounded",
        "shadow",
        "opacity-",
        "z-",
        "gap-",
        "space-",
        "items-",
        "justify-",
        "self-",
        "col-",
        "row-",
        "grid-",
        "flex-",
        "font-",
        "leading-",
        "tracking-",
        "overflow-",
        "cursor-",
        "select-",
        "pointer-events-",
        "transition",
        "duration-",
        "ease-",
        "css-",
        "sc-",
        "jsx-",
        "svelte-",
        "ng-",
    ];
    if UTILITY_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    // Reject hashed suffixes like `foo_a1b2c3d4` where trailing segment is >=6 mixed hex/digits.
    if let Some((_, suffix)) = lower.rsplit_once('_')
        && suffix.len() >= 6
        && suffix.chars().all(|c| c.is_ascii_hexdigit())
        && suffix.chars().any(|c| c.is_ascii_digit())
    {
        return true;
    }
    false
}

fn extract_src_stem(src: &str) -> Option<String> {
    let trimmed = src.trim();
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.is_empty() || lower.starts_with("data:") || lower.starts_with("blob:") {
        return None;
    }
    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let file_name = without_query.rsplit('/').next().unwrap_or(without_query);
    let stem = file_name
        .rsplit_once('.')
        .map_or(file_name, |(base, _)| base);
    if stem.is_empty() || looks_like_generated_identifier(stem) {
        return None;
    }
    normalize_hint_text(stem)
}

fn derive_dom_hint(attrs: &[(String, String)], local_name: &str) -> Option<String> {
    let attr = |name: &str| -> Option<&str> {
        attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    for key in [
        "aria-label",
        "title",
        "alt",
        "data-testid",
        "data-test-id",
        "data-action",
    ] {
        if let Some(val) = attr(key).and_then(normalize_hint_text) {
            return Some(val);
        }
    }
    if let Some(id) = attr("id")
        && !looks_like_generated_identifier(id)
        && let Some(hint) = normalize_hint_text(id)
    {
        return Some(hint);
    }
    if let Some(classes) = attr("class") {
        let semantic: Vec<&str> = classes
            .split_whitespace()
            .filter(|tok| !is_noise_class_token(tok))
            .take(3)
            .collect();
        if !semantic.is_empty()
            && let Some(hint) = normalize_hint_text(&semantic.join(" "))
        {
            return Some(hint);
        }
    }
    if local_name.eq_ignore_ascii_case("img")
        && let Some(src) = attr("src").and_then(extract_src_stem)
    {
        return Some(src);
    }
    None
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
    fatal_error: Option<String>,
    refs: RefStore,
}

impl<F: AxChildFetcher> TreeBuilder<'_, F> {
    /// Lazily loads any missing direct children of `parent_node_id` via
    /// `Accessibility.getChildAXNodes`, falling back once to `Accessibility.getFullAXTree`
    /// on non-death `CdpError::Method` errors. Fatal errors (and failed main-frame
    /// fallbacks) record `self.fatal_error` so traversal aborts cleanly instead of
    /// returning a silently partial snapshot.
    fn ensure_children_loaded(
        &mut self,
        frame_idx: usize,
        parent_node_id: &str,
        child_ids: &[String],
        child_depth: usize,
    ) {
        if self.fatal_error.is_some()
            || child_ids.is_empty()
            || self.emitted >= self.max_nodes
            || (self.truncated && child_depth > self.max_depth)
        {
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
            Err(AxFetchError::Fatal(msg)) => {
                self.fatal_error = Some(msg);
            }
            Err(AxFetchError::Method(_)) => {
                match self.fetcher.fetch_full_tree(frame_id.as_deref()) {
                    Ok(all_nodes) => {
                        self.frames[frame_idx].insert_nodes(all_nodes);
                        self.frames[frame_idx].complete = true;
                    }
                    Err(AxFetchError::Fatal(msg)) => {
                        self.fatal_error = Some(msg);
                    }
                    Err(AxFetchError::Method(msg)) => {
                        if frame_idx == 0 {
                            self.fatal_error = Some(msg);
                        } else {
                            // Child iframe became unavailable mid-snapshot: mark complete so
                            // remaining frontier siblings do not retry doomed RPCs.
                            self.frames[frame_idx].complete = true;
                        }
                    }
                }
            }
        }
    }

    fn filter_frame_owner_children(
        &self,
        frame_idx: usize,
        is_frame_owner: bool,
        child_ids: Vec<String>,
    ) -> Vec<String> {
        if !is_frame_owner {
            return child_ids;
        }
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
        if self.fatal_error.is_some()
            || (self.truncated && (depth > self.max_depth || self.emitted >= self.max_nodes))
        {
            return Vec::new();
        }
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
                let states = extract_states(node, &role);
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
            self.ensure_children_loaded(frame_idx, node_id, &child_ids, depth);
            let child_parent_role = if role == "MenuListPopup" {
                "MenuListPopup"
            } else {
                parent_role
            };
            return self.collect_children(
                frame_idx,
                &child_ids,
                depth,
                child_parent_role,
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
            self.ensure_children_loaded(frame_idx, node_id, &child_ids, depth);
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

        if matches!(role.as_str(), "generic" | "none")
            && name.is_empty()
            && value_prop.is_none()
            && states.is_empty()
        {
            if depth > self.max_depth && matching_child_frame_idx.is_some() {
                self.truncated = true;
                return Vec::new();
            }
            self.ensure_children_loaded(frame_idx, node_id, &child_ids, depth);
            if self.fatal_error.is_some() {
                return Vec::new();
            }
            let child_ids = self.filter_frame_owner_children(frame_idx, is_frame_owner, child_ids);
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

        // Native single-select `<select>` dropdown popups (`MenuListPopup`) and their
        // `<option>` children are OS-rendered and cannot be clicked directly via CDP;
        // keep them in the tree so callers can read option labels and `selected` state,
        // but omit clickable `ref` handles so callers target the parent `combobox` via
        // `browser.select`. Visible `listbox` options (`<select multiple>` / ARIA)
        // retain their refs unchanged.
        let omit_ref = matches!(role.as_str(), "MenuListPopup" | "MenuListOption")
            || (role == "option" && parent_role == "MenuListPopup");
        if !omit_ref && let Some(backend_id) = backend_id {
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

        let child_depth = depth + 1;
        // In Chromium's accessibility tree, `StaticText` nodes only hold
        // `InlineTextBox`/`LineBreak` children which `collect_node` discards;
        // skipping remote `getChildAXNodes` fetches for `StaticText` eliminates
        // unnecessary round-trips on text-heavy pages.
        if role != "StaticText" {
            self.ensure_children_loaded(frame_idx, node_id, &child_ids, child_depth);
        }
        if self.fatal_error.is_some() {
            return Vec::new();
        }
        let child_ids = self.filter_frame_owner_children(frame_idx, is_frame_owner, child_ids);
        let mut children = self.collect_children(
            frame_idx,
            &child_ids,
            child_depth,
            &role,
            &name,
            frame_chain,
            visited_frames,
        );
        if let Some(child_idx) = matching_child_frame_idx {
            children.extend(self.expand_child_frame(
                child_idx,
                child_depth,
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
        if self.fatal_error.is_some() {
            return Vec::new();
        }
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
        let prioritized: Vec<String>;
        let ordered_ids: &[String] = if depth == 0 && child_ids.len() > 1 {
            let priorities: Vec<TopLevelPriority> = child_ids
                .iter()
                .map(|cid| classify_top_level_subtree(&self.frames[frame_idx], cid))
                .collect();
            if priorities.windows(2).all(|pair| pair[0] <= pair[1]) {
                child_ids
            } else {
                let mut modal = Vec::new();
                let mut primary = Vec::with_capacity(child_ids.len());
                let mut secondary = Vec::new();
                for (cid, priority) in child_ids.iter().zip(priorities) {
                    match priority {
                        TopLevelPriority::Modal => modal.push(cid.clone()),
                        TopLevelPriority::Primary => primary.push(cid.clone()),
                        TopLevelPriority::Secondary => secondary.push(cid.clone()),
                    }
                }
                modal.extend(primary);
                modal.extend(secondary);
                prioritized = modal;
                &prioritized
            }
        } else {
            child_ids
        };

        let mut out = Vec::new();
        for child_id in ordered_ids {
            if self.fatal_error.is_some()
                || (self.truncated && (depth > self.max_depth || self.emitted >= self.max_nodes))
            {
                break;
            }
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

/// Ordering tier for top-level (`depth == 0`) AX subtrees before `max_nodes`
/// truncation: active modals first, primary page content second, and unfocused
/// ancillary landmarks (`complementary` sidebars, `contentinfo` footers) last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TopLevelPriority {
    Modal,
    Primary,
    Secondary,
}

/// Classifies an already-loaded top-level AX subtree in `frame` within a tight
/// BFS depth/node budget (zero extra CDP RPCs):
/// - `Modal`: contains a non-ignored `dialog`, `alertdialog`, or `modal: true`.
/// - `Secondary`: every unwrapped semantic root is `complementary` or
///   `contentinfo`, with no modal and no focused descendant within the scan.
/// - `Primary`: everything else (including focused sidebars, mixed layout
///   wrappers, or incomplete/unloaded containers).
fn classify_top_level_subtree(frame: &AxFrameStore, start_id: &str) -> TopLevelPriority {
    const MAX_SCAN_DEPTH: usize = 6;
    const MAX_SCAN_NODES: usize = 64;

    let mut queue: VecDeque<(&str, usize, bool)> = VecDeque::from([(start_id, 0, false)]);
    let mut seen: HashSet<&str> = HashSet::new();
    let mut visited = 0usize;
    let mut saw_semantic_root = false;
    let mut all_semantic_roots_secondary = true;
    let mut has_focus = false;
    let mut unwrapped_incomplete = false;

    while let Some((id, depth, inside_semantic_root)) = queue.pop_front() {
        if !seen.insert(id) {
            continue;
        }
        if visited >= MAX_SCAN_NODES {
            if !inside_semantic_root {
                unwrapped_incomplete = true;
            }
            continue;
        }
        visited += 1;
        let Some(node) = frame.nodes.get(id) else {
            if !inside_semantic_root {
                unwrapped_incomplete = true;
            }
            continue;
        };
        let ignored = node.get("ignored").and_then(Value::as_bool) == Some(true);
        let role = node
            .pointer("/role/value")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if matches!(role, "InlineTextBox" | "LineBreak") {
            continue;
        }

        let states = extract_states(node, role);
        if !ignored {
            if matches!(role, "dialog" | "alertdialog")
                || states
                    .iter()
                    .any(|(k, v)| k == "modal" && v == &Value::Bool(true))
            {
                return TopLevelPriority::Modal;
            }
            if states
                .iter()
                .any(|(k, v)| k == "focused" && v == &Value::Bool(true))
            {
                has_focus = true;
            }
        }

        let name = node
            .pointer("/name/value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let value_prop = node.pointer("/value/value");
        let is_transparent = ignored
            || (matches!(role, "generic" | "none")
                && name.is_empty()
                && value_prop.is_none()
                && states.is_empty());

        let next_inside_semantic = if inside_semantic_root {
            true
        } else if is_transparent {
            false
        } else {
            saw_semantic_root = true;
            if !matches!(role, "complementary" | "contentinfo") {
                all_semantic_roots_secondary = false;
            }
            true
        };

        if let Some(children) = node.get("childIds").and_then(Value::as_array) {
            if depth < MAX_SCAN_DEPTH {
                for cid in children.iter().filter_map(Value::as_str) {
                    queue.push_back((cid, depth + 1, next_inside_semantic));
                }
            } else if !next_inside_semantic && !children.is_empty() {
                unwrapped_incomplete = true;
            }
        }
    }

    if !unwrapped_incomplete && saw_semantic_root && all_semantic_roots_secondary && !has_focus {
        TopLevelPriority::Secondary
    } else {
        TopLevelPriority::Primary
    }
}

fn extract_states(node: &Value, role: &str) -> Vec<(String, Value)> {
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
            "disabled" | "selected" | "modal" if val == &Value::Bool(true) => {
                out.push((prop_name.to_string(), Value::Bool(true)));
            }
            "focused" if role != "RootWebArea" && val == &Value::Bool(true) => {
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
        ) -> Result<Vec<Value>, AxFetchError> {
            Err(AxFetchError::Method("noop".to_string()))
        }

        fn fetch_full_tree(&mut self, _frame_id: Option<&str>) -> Result<Vec<Value>, AxFetchError> {
            Err(AxFetchError::Method("noop".to_string()))
        }
    }

    struct MockLazyFetcher {
        all_nodes: HashMap<String, Value>,
        child_error: Option<AxFetchError>,
        full_error: Option<AxFetchError>,
        child_calls: Vec<String>,
        full_calls: usize,
    }

    impl AxChildFetcher for MockLazyFetcher {
        fn fetch_children(
            &mut self,
            _frame_id: Option<&str>,
            parent_node_id: &str,
        ) -> Result<Vec<Value>, AxFetchError> {
            self.child_calls.push(parent_node_id.to_string());
            if let Some(ref err) = self.child_error {
                return Err(err.clone());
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

        fn fetch_full_tree(&mut self, _frame_id: Option<&str>) -> Result<Vec<Value>, AxFetchError> {
            self.full_calls += 1;
            if let Some(ref err) = self.full_error {
                return Err(err.clone());
            }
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
            fatal_error: None,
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
            fatal_error: None,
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
            child_error: None,
            full_error: None,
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
            fatal_error: None,
            refs: RefStore::default(),
        };
        let lazy_tree = lazy_builder.collect_node(0, "root", 0, "", "", &[], true, &mut Vec::new());

        assert!(lazy_builder.fatal_error.is_none());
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

        // 3. Fallback when getChildAXNodes returns a recoverable Method error:
        //    falls back once to fetch_full_tree and matches full tree identically.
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
            child_error: Some(AxFetchError::Method("unsupported".to_string())),
            full_error: None,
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
            fatal_error: None,
            refs: RefStore::default(),
        };
        let fb_tree = fb_builder.collect_node(0, "root", 0, "", "", &[], true, &mut Vec::new());
        assert!(fb_builder.fatal_error.is_none());
        assert_eq!(fb_tree, full_tree);
        assert_eq!(fb_fetcher.full_calls, 1);
    }

    #[test]
    fn lazy_dfs_propagates_fatal_and_failed_fallback_errors_without_retry_storm() {
        let seed_nodes = vec![
            json!({
                "nodeId": "root",
                "role": { "value": "RootWebArea" },
                "childIds": ["branch-a", "branch-b", "branch-c"]
            }),
            json!({
                "nodeId": "branch-a",
                "backendDOMNodeId": 10,
                "role": { "value": "region" },
                "name": { "value": "A" },
                "childIds": ["missing-a"]
            }),
            json!({
                "nodeId": "branch-b",
                "backendDOMNodeId": 11,
                "role": { "value": "region" },
                "name": { "value": "B" },
                "childIds": ["missing-b"]
            }),
            json!({
                "nodeId": "branch-c",
                "backendDOMNodeId": 12,
                "role": { "value": "region" },
                "name": { "value": "C" },
                "childIds": ["missing-c"]
            }),
        ];
        let empty_owners = HashMap::new();

        // Case 1: Fatal CDP failure (e.g. fail-fast JS dialog or target death) on
        // `fetch_children` must NOT fall back to `fetch_full_tree` and must abort
        // immediately without touching subsequent frontier siblings.
        let mut dialog_frames = vec![AxFrameStore::from_nodes(
            None,
            "L1".to_string(),
            None,
            "root".to_string(),
            seed_nodes.clone(),
            false,
        )];
        let mut dialog_fetcher = MockLazyFetcher {
            all_nodes: HashMap::new(),
            child_error: Some(AxFetchError::Fatal(
                "unexpected JavaScript `alert` dialog opened: boom".to_string(),
            )),
            full_error: None,
            child_calls: Vec::new(),
            full_calls: 0,
        };
        let mut dialog_builder = TreeBuilder {
            loader_id: "L1",
            frames: &mut dialog_frames,
            child_frames_by_owner: &empty_owners,
            fetcher: &mut dialog_fetcher,
            max_depth: DEFAULT_MAX_DEPTH,
            max_nodes: DEFAULT_MAX_NODES,
            emitted: 0,
            next_ref: 1,
            truncated: false,
            fatal_error: None,
            refs: RefStore::default(),
        };
        let _ = dialog_builder.collect_node(0, "root", 0, "", "", &[], true, &mut Vec::new());
        assert_eq!(
            dialog_builder.fatal_error.as_deref(),
            Some("unexpected JavaScript `alert` dialog opened: boom")
        );
        assert_eq!(
            dialog_fetcher.full_calls, 0,
            "fatal error must not trigger getFullAXTree fallback"
        );
        assert_eq!(
            dialog_fetcher.child_calls,
            vec!["branch-a".to_string()],
            "traversal must stop immediately without retrying sibling frontier nodes"
        );

        // Case 2: Main-frame `fetch_children` + fallback `fetch_full_tree` both fail:
        // records `fatal_error` and stops after 1 child call + 1 full call (no retry storm).
        let mut both_fail_frames = vec![AxFrameStore::from_nodes(
            None,
            "L1".to_string(),
            None,
            "root".to_string(),
            seed_nodes,
            false,
        )];
        let mut both_fail_fetcher = MockLazyFetcher {
            all_nodes: HashMap::new(),
            child_error: Some(AxFetchError::Method("unsupported".to_string())),
            full_error: Some(AxFetchError::Method("main tree failed".to_string())),
            child_calls: Vec::new(),
            full_calls: 0,
        };
        let mut both_fail_builder = TreeBuilder {
            loader_id: "L1",
            frames: &mut both_fail_frames,
            child_frames_by_owner: &empty_owners,
            fetcher: &mut both_fail_fetcher,
            max_depth: DEFAULT_MAX_DEPTH,
            max_nodes: DEFAULT_MAX_NODES,
            emitted: 0,
            next_ref: 1,
            truncated: false,
            fatal_error: None,
            refs: RefStore::default(),
        };
        let _ = both_fail_builder.collect_node(0, "root", 0, "", "", &[], true, &mut Vec::new());
        assert_eq!(
            both_fail_builder.fatal_error.as_deref(),
            Some("main tree failed")
        );
        assert_eq!(both_fail_fetcher.child_calls, vec!["branch-a".to_string()]);
        assert_eq!(both_fail_fetcher.full_calls, 1);

        // Case 3: Detached child iframe (`frame_idx == 1`) fails both `fetch_children`
        // and `fetch_full_tree` with recoverable `Method` errors: marks the child
        // frame complete (zero retries on subsequent child frontier siblings) and
        // preserves main-frame siblings without aborting the whole snapshot.
        let main_with_iframe = vec![
            json!({
                "nodeId": "main-root",
                "role": { "value": "RootWebArea" },
                "childIds": ["iframe-owner", "after-btn"]
            }),
            json!({
                "nodeId": "iframe-owner",
                "backendDOMNodeId": 100,
                "role": { "value": "Iframe" },
                "name": { "value": "Widget" }
            }),
            json!({
                "nodeId": "after-btn",
                "backendDOMNodeId": 101,
                "role": { "value": "button" },
                "name": { "value": "After Iframe" }
            }),
        ];
        let child_seed = vec![
            json!({
                "nodeId": "child-root",
                "role": { "value": "RootWebArea" },
                "childIds": ["c-branch-1", "c-branch-2"]
            }),
            json!({
                "nodeId": "c-branch-1",
                "backendDOMNodeId": 201,
                "role": { "value": "region" },
                "name": { "value": "C1" },
                "childIds": ["c-missing-1"]
            }),
            json!({
                "nodeId": "c-branch-2",
                "backendDOMNodeId": 202,
                "role": { "value": "region" },
                "name": { "value": "C2" },
                "childIds": ["c-missing-2"]
            }),
        ];
        let mut iframe_frames = vec![
            AxFrameStore::from_nodes(
                None,
                "L-main".to_string(),
                None,
                "main-root".to_string(),
                main_with_iframe.clone(),
                true,
            ),
            AxFrameStore::from_nodes(
                Some("frame-widget".to_string()),
                "L-child".to_string(),
                Some(100),
                "child-root".to_string(),
                child_seed.clone(),
                false,
            ),
        ];
        let mut child_owners = HashMap::new();
        child_owners.insert(100, 1);
        let mut child_fail_fetcher = MockLazyFetcher {
            all_nodes: HashMap::new(),
            child_error: Some(AxFetchError::Method("frame detached".to_string())),
            full_error: Some(AxFetchError::Method("frame detached".to_string())),
            child_calls: Vec::new(),
            full_calls: 0,
        };
        let mut iframe_builder = TreeBuilder {
            loader_id: "L-main",
            frames: &mut iframe_frames,
            child_frames_by_owner: &child_owners,
            fetcher: &mut child_fail_fetcher,
            max_depth: DEFAULT_MAX_DEPTH,
            max_nodes: DEFAULT_MAX_NODES,
            emitted: 0,
            next_ref: 1,
            truncated: false,
            fatal_error: None,
            refs: RefStore::default(),
        };
        let tree =
            iframe_builder.collect_node(0, "main-root", 0, "", "", &[], true, &mut Vec::new());
        assert!(iframe_builder.fatal_error.is_none());
        assert!(
            iframe_builder.frames[1].complete,
            "detached child iframe must be marked complete to prevent retry storms"
        );
        assert_eq!(
            child_fail_fetcher.child_calls,
            vec!["c-branch-1".to_string()]
        );
        assert_eq!(child_fail_fetcher.full_calls, 1);
        let rendered = serde_json::to_string(&tree).expect("serialize tree");
        assert!(
            rendered.contains("\"After Iframe\""),
            "main-frame siblings after detached iframe must still be emitted: {rendered}"
        );

        // Case 4: Fatal CDP failure during child iframe lazy expansion (e.g. fail-fast
        // dialog or transport error) must NOT fall back and must abort the whole snapshot.
        let mut iframe_fatal_frames = vec![
            AxFrameStore::from_nodes(
                None,
                "L-main".to_string(),
                None,
                "main-root".to_string(),
                main_with_iframe,
                true,
            ),
            AxFrameStore::from_nodes(
                Some("frame-widget".to_string()),
                "L-child".to_string(),
                Some(100),
                "child-root".to_string(),
                child_seed,
                false,
            ),
        ];
        let mut child_fatal_fetcher = MockLazyFetcher {
            all_nodes: HashMap::new(),
            child_error: Some(AxFetchError::Fatal("transport disconnected".to_string())),
            full_error: None,
            child_calls: Vec::new(),
            full_calls: 0,
        };
        let mut iframe_fatal_builder = TreeBuilder {
            loader_id: "L-main",
            frames: &mut iframe_fatal_frames,
            child_frames_by_owner: &child_owners,
            fetcher: &mut child_fatal_fetcher,
            max_depth: DEFAULT_MAX_DEPTH,
            max_nodes: DEFAULT_MAX_NODES,
            emitted: 0,
            next_ref: 1,
            truncated: false,
            fatal_error: None,
            refs: RefStore::default(),
        };
        let _ = iframe_fatal_builder.collect_node(
            0,
            "main-root",
            0,
            "",
            "",
            &[],
            true,
            &mut Vec::new(),
        );
        assert_eq!(
            iframe_fatal_builder.fatal_error.as_deref(),
            Some("transport disconnected")
        );
        assert_eq!(child_fatal_fetcher.full_calls, 0);
        assert_eq!(
            child_fatal_fetcher.child_calls,
            vec!["c-branch-1".to_string()]
        );
    }

    #[test]
    fn lazy_dfs_prunes_wrapper_rpcs_past_max_depth_once_truncated() {
        // Build a tree with `max_depth = 1` and `max_nodes = 100`:
        // - `sec` (depth 0) contains `item-0`, `item-1`, `item-2` (depth 1 == max_depth).
        // - `item-0` has children at depth 2 (> max_depth):
        //   * `w0-hit` (generic wrapper) -> `btn-deep` (sets truncated=true) + `w0-hit-tail` (unexpanded wrapper)
        //   * `w0-skip-ignored` (ignored wrapper, unexpanded)
        //   * `w0-skip-generic` (generic wrapper, unexpanded)
        // - `item-1` and `item-2` (depth 1 == max_depth) each have unexpanded children at depth 2.
        // Once `btn-deep` sets `truncated = true`, zero further `fetch_children` RPCs may fire
        // for any wrapper subtree at `depth > max_depth` OR for `item-1`/`item-2`'s depth-2 children,
        // while `item-1` and `item-2` themselves are still emitted identically to full-tree mode.
        let all_vec = vec![
            json!({
                "nodeId": "root",
                "role": { "value": "RootWebArea" },
                "childIds": ["sec"]
            }),
            json!({
                "nodeId": "sec",
                "backendDOMNodeId": 10,
                "role": { "value": "region" },
                "name": { "value": "List" },
                "childIds": ["item-0", "item-1", "item-2"]
            }),
            json!({
                "nodeId": "item-0",
                "backendDOMNodeId": 20,
                "role": { "value": "listitem" },
                "name": { "value": "Item 0" },
                "childIds": ["w0-hit", "w0-skip-ignored", "w0-skip-generic"]
            }),
            json!({
                "nodeId": "w0-hit",
                "role": { "value": "generic" },
                "childIds": ["btn-deep", "w0-hit-tail"]
            }),
            json!({
                "nodeId": "btn-deep",
                "backendDOMNodeId": 30,
                "role": { "value": "button" },
                "name": { "value": "Too Deep" }
            }),
            json!({
                "nodeId": "w0-hit-tail",
                "role": { "value": "generic" },
                "childIds": ["w0-hit-tail-leaf"]
            }),
            json!({
                "nodeId": "w0-hit-tail-leaf",
                "backendDOMNodeId": 31,
                "role": { "value": "button" },
                "name": { "value": "Tail Leaf" }
            }),
            json!({
                "nodeId": "w0-skip-ignored",
                "ignored": true,
                "role": { "value": "generic" },
                "childIds": ["w0-skip-ignored-leaf"]
            }),
            json!({
                "nodeId": "w0-skip-ignored-leaf",
                "backendDOMNodeId": 32,
                "role": { "value": "button" },
                "name": { "value": "Ignored Leaf" }
            }),
            json!({
                "nodeId": "w0-skip-generic",
                "role": { "value": "generic" },
                "childIds": ["w0-skip-generic-leaf"]
            }),
            json!({
                "nodeId": "w0-skip-generic-leaf",
                "backendDOMNodeId": 33,
                "role": { "value": "button" },
                "name": { "value": "Generic Leaf" }
            }),
            json!({
                "nodeId": "item-1",
                "backendDOMNodeId": 21,
                "role": { "value": "listitem" },
                "name": { "value": "Item 1" },
                "childIds": ["w1-deep"]
            }),
            json!({
                "nodeId": "w1-deep",
                "role": { "value": "generic" },
                "childIds": ["w1-leaf"]
            }),
            json!({
                "nodeId": "w1-leaf",
                "backendDOMNodeId": 34,
                "role": { "value": "button" },
                "name": { "value": "Item 1 Deep" }
            }),
            json!({
                "nodeId": "item-2",
                "backendDOMNodeId": 22,
                "role": { "value": "listitem" },
                "name": { "value": "Item 2" },
                "childIds": ["w2-deep"]
            }),
            json!({
                "nodeId": "w2-deep",
                "ignored": true,
                "role": { "value": "generic" },
                "childIds": ["w2-leaf"]
            }),
            json!({
                "nodeId": "w2-leaf",
                "backendDOMNodeId": 35,
                "role": { "value": "button" },
                "name": { "value": "Item 2 Deep" }
            }),
        ];

        let empty_owners = HashMap::new();
        let mut full_frames = vec![AxFrameStore::from_nodes(
            None,
            "L1".to_string(),
            None,
            "root".to_string(),
            all_vec.clone(),
            true,
        )];
        let mut noop = NoopFetcher;
        let mut full_builder = TreeBuilder {
            loader_id: "L1",
            frames: &mut full_frames,
            child_frames_by_owner: &empty_owners,
            fetcher: &mut noop,
            max_depth: 1,
            max_nodes: 100,
            emitted: 0,
            next_ref: 1,
            truncated: false,
            fatal_error: None,
            refs: RefStore::default(),
        };
        let full_tree = full_builder.collect_node(0, "root", 0, "", "", &[], true, &mut Vec::new());

        // Seed only through `item-0..item-2` plus the outer wrappers of `item-0` so their
        // children require lazy `fetch_children` calls if traversed.
        let seed_nodes: Vec<Value> = all_vec
            .iter()
            .filter(|n| {
                matches!(
                    n.get("nodeId").and_then(Value::as_str),
                    Some(
                        "root"
                            | "sec"
                            | "item-0"
                            | "item-1"
                            | "item-2"
                            | "w0-hit"
                            | "w0-skip-ignored"
                            | "w0-skip-generic"
                    )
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
            seed_nodes,
            false,
        )];
        let mut lazy_fetcher = MockLazyFetcher {
            all_nodes: all_map,
            child_error: None,
            full_error: None,
            child_calls: Vec::new(),
            full_calls: 0,
        };
        let mut lazy_builder = TreeBuilder {
            loader_id: "L1",
            frames: &mut lazy_frames,
            child_frames_by_owner: &empty_owners,
            fetcher: &mut lazy_fetcher,
            max_depth: 1,
            max_nodes: 100,
            emitted: 0,
            next_ref: 1,
            truncated: false,
            fatal_error: None,
            refs: RefStore::default(),
        };
        let lazy_tree = lazy_builder.collect_node(0, "root", 0, "", "", &[], true, &mut Vec::new());

        assert!(lazy_builder.fatal_error.is_none());
        assert_eq!(
            lazy_tree, full_tree,
            "pruned depth traversal must match full tree"
        );
        assert_eq!(lazy_builder.emitted, full_builder.emitted);
        assert_eq!(lazy_builder.emitted, 4, "sec + item-0 + item-1 + item-2");
        assert!(lazy_builder.truncated);
        assert_eq!(lazy_builder.refs.refs, full_builder.refs.refs);
        assert_eq!(
            lazy_fetcher.child_calls,
            vec!["w0-hit".to_string()],
            "only the first depth-2 wrapper needed to observe truncation may be fetched"
        );
    }

    #[test]
    fn find_ax_node_by_backend_id_prefers_first_non_ignored_in_document_order() {
        let raw_nodes = vec![
            json!({ "nodeId": "n-ignored", "backendDOMNodeId": 77, "ignored": true }),
            json!({ "nodeId": "n-first", "backendDOMNodeId": 77, "ignored": false }),
            json!({ "nodeId": "n-second", "backendDOMNodeId": 77 }),
        ];
        assert_eq!(
            find_ax_node_by_backend_id(&raw_nodes, 77).as_deref(),
            Some("n-first")
        );
    }

    #[test]
    fn is_recoverable_method_error_distinguishes_method_from_fatal_cdp_errors() {
        use std::time::Duration;

        use super::super::cdp::OpenedDialog;
        use super::super::{PageFailureDetail, PageScope};

        let make_failure = |error: CdpError| {
            PageFailure(Box::new(PageFailureDetail {
                error,
                events: Vec::new(),
                scope: PageScope {
                    target_id: "t1".to_string(),
                    session_id: "s1".to_string(),
                },
            }))
        };

        assert!(is_recoverable_method_error(&make_failure(
            CdpError::Method {
                method: "Accessibility.getChildAXNodes".to_string(),
                message: "Method not found".to_string(),
            }
        )));
        assert!(!is_recoverable_method_error(&make_failure(
            CdpError::Method {
                method: "Accessibility.getChildAXNodes".to_string(),
                message: "Target closed".to_string(),
            }
        )));
        assert!(!is_recoverable_method_error(&make_failure(
            CdpError::Dialog(OpenedDialog {
                dialog_type: "alert".to_string(),
                message: "confirm".to_string(),
                accepted: false,
            })
        )));
        assert!(!is_recoverable_method_error(&make_failure(
            CdpError::Timeout {
                waiting_for: "Accessibility.enable".to_string(),
                timeout: Duration::from_secs(1),
            }
        )));
        assert!(!is_recoverable_method_error(&make_failure(
            CdpError::Aborted {
                waiting_for: "Accessibility.enable".to_string(),
            }
        )));
        assert!(!is_recoverable_method_error(&make_failure(
            CdpError::Transport("socket closed".to_string())
        )));
        assert!(!is_recoverable_method_error(&make_failure(
            CdpError::Script("ReferenceError".to_string())
        )));
    }

    #[test]
    fn modal_portal_at_end_of_body_is_prioritized_before_max_nodes_and_exposes_focus_and_modal_states()
     {
        // Build a large page with 12 background buttons before an end-of-body
        // modal portal (`dialog` with `modal: true`, focused `searchbox`, selected `option`),
        // then build with `max_nodes = 8` so background siblings would otherwise truncate the modal.
        let mut child_ids: Vec<Value> = Vec::new();
        let mut raw_nodes: Vec<Value> = Vec::new();

        for idx in 0..12 {
            let id = format!("bg-{idx}");
            child_ids.push(json!(id));
            raw_nodes.push(json!({
                "nodeId": id,
                "role": { "value": "button" },
                "name": { "value": format!("Background {idx}") },
                "backendDOMNodeId": 100 + idx as i64
            }));
        }
        child_ids.push(json!("portal-wrap"));
        raw_nodes.insert(
            0,
            json!({
                "nodeId": "root",
                "role": { "value": "RootWebArea" },
                "name": { "value": "SPA App" },
                "properties": [{ "name": "focused", "value": { "value": true } }],
                "childIds": child_ids
            }),
        );
        raw_nodes.push(json!({
            "nodeId": "portal-wrap",
            "role": { "value": "generic" },
            "childIds": ["modal-dlg"]
        }));
        raw_nodes.push(json!({
            "nodeId": "modal-dlg",
            "role": { "value": "dialog" },
            "name": { "value": "Search docs" },
            "backendDOMNodeId": 500,
            "properties": [{ "name": "modal", "value": { "value": true } }],
            "childIds": ["search-input", "results-list"]
        }));
        raw_nodes.push(json!({
            "nodeId": "search-input",
            "role": { "value": "searchbox" },
            "name": { "value": "Search" },
            "value": { "value": "Locators" },
            "backendDOMNodeId": 501,
            "properties": [{ "name": "focused", "value": { "value": true } }]
        }));
        raw_nodes.push(json!({
            "nodeId": "results-list",
            "role": { "value": "listbox" },
            "backendDOMNodeId": 502,
            "childIds": ["opt-1"]
        }));
        raw_nodes.push(json!({
            "nodeId": "opt-1",
            "role": { "value": "option" },
            "name": { "value": "Locators" },
            "backendDOMNodeId": 503,
            "properties": [{ "name": "selected", "value": { "value": true } }]
        }));

        let mut frames = vec![AxFrameStore::from_nodes(
            None,
            "loader-1".to_string(),
            None,
            "root".to_string(),
            raw_nodes,
            true,
        )];
        let child_frames_by_owner = HashMap::new();
        let mut fetcher = NoopFetcher;
        let mut builder = TreeBuilder {
            loader_id: "loader-1",
            frames: &mut frames,
            child_frames_by_owner: &child_frames_by_owner,
            fetcher: &mut fetcher,
            max_depth: DEFAULT_MAX_DEPTH,
            max_nodes: 8,
            emitted: 0,
            next_ref: 1,
            truncated: false,
            fatal_error: None,
            refs: RefStore::default(),
        };
        let mut visited_frames = Vec::new();
        let tree = builder.collect_node(0, "root", 0, "", "", &[], true, &mut visited_frames);

        assert!(builder.fatal_error.is_none());
        assert!(builder.truncated);
        assert_eq!(
            tree[0]["role"], "dialog",
            "end-of-body modal portal must be surfaced first before background siblings: {tree:?}"
        );
        assert_eq!(tree[0]["modal"], true);
        let search_node = &tree[0]["children"][0];
        assert_eq!(search_node["role"], "searchbox");
        assert_eq!(search_node["focused"], true);
        assert_eq!(search_node["value"], "Locators");
        let option_node = &tree[0]["children"][1]["children"][0];
        assert_eq!(option_node["role"], "option");
        assert_eq!(option_node["name"], "Locators");
        assert_eq!(option_node["selected"], true);

        // `RootWebArea` must not emit `"focused": true`, whereas focused controls must.
        let root_focus_node = json!({
            "role": { "value": "RootWebArea" },
            "properties": [{ "name": "focused", "value": { "value": true } }]
        });
        assert!(extract_states(&root_focus_node, "RootWebArea").is_empty());
        assert_eq!(
            extract_states(&root_focus_node, "searchbox"),
            vec![("focused".to_string(), Value::Bool(true))]
        );
    }

    #[test]
    fn unfocused_complementary_and_contentinfo_are_deferred_behind_main_while_focused_and_modals_stay_prioritized()
     {
        let build_page = |sidebar_focused: bool, include_modal: bool, max_nodes: usize| {
            let mut raw_nodes: Vec<Value> = Vec::new();
            let mut sidebar_children: Vec<Value> = Vec::new();
            for idx in 0..10 {
                let id = format!("side-link-{idx}");
                sidebar_children.push(json!(id));
                let props = if sidebar_focused && idx == 0 {
                    json!([{ "name": "focused", "value": { "value": true } }])
                } else {
                    json!([])
                };
                raw_nodes.push(json!({
                    "nodeId": id,
                    "role": { "value": "link" },
                    "name": { "value": format!("Sidebar Link {idx}") },
                    "properties": props,
                    "backendDOMNodeId": 200 + idx as i64
                }));
            }

            let mut root_children = vec![json!("banner"), json!("layout-shell"), json!("footer")];
            if include_modal {
                root_children.push(json!("modal-wrap"));
            }

            raw_nodes.insert(
                0,
                json!({
                    "nodeId": "root",
                    "role": { "value": "RootWebArea" },
                    "name": { "value": "Enterprise Table Docs" },
                    "childIds": root_children
                }),
            );
            raw_nodes.push(json!({
                "nodeId": "banner",
                "role": { "value": "banner" },
                "backendDOMNodeId": 10,
                "childIds": ["top-nav"]
            }));
            raw_nodes.push(json!({
                "nodeId": "top-nav",
                "role": { "value": "link" },
                "name": { "value": "Home" },
                "backendDOMNodeId": 11
            }));
            // Transparent layout wrapper holding both `<aside>` and `<main>`,
            // matching real docs/enterprise DOM shells (DataTables, Docusaurus).
            raw_nodes.push(json!({
                "nodeId": "layout-shell",
                "role": { "value": "generic" },
                "childIds": ["sidebar", "main-area"]
            }));
            raw_nodes.push(json!({
                "nodeId": "sidebar",
                "role": { "value": "complementary" },
                "backendDOMNodeId": 20,
                "childIds": sidebar_children
            }));
            raw_nodes.push(json!({
                "nodeId": "main-area",
                "role": { "value": "main" },
                "backendDOMNodeId": 30,
                "childIds": ["table-search", "age-th"]
            }));
            raw_nodes.push(json!({
                "nodeId": "table-search",
                "role": { "value": "searchbox" },
                "name": { "value": "Search:" },
                "backendDOMNodeId": 31
            }));
            raw_nodes.push(json!({
                "nodeId": "age-th",
                "role": { "value": "columnheader" },
                "name": { "value": "Age Age: Activate to sort" },
                "backendDOMNodeId": 32,
                "childIds": ["age-sort-btn"]
            }));
            raw_nodes.push(json!({
                "nodeId": "age-sort-btn",
                "role": { "value": "button" },
                "name": { "value": "Age: Activate to sort" },
                "backendDOMNodeId": 33
            }));
            raw_nodes.push(json!({
                "nodeId": "footer",
                "role": { "value": "contentinfo" },
                "backendDOMNodeId": 40,
                "childIds": ["footer-link"]
            }));
            raw_nodes.push(json!({
                "nodeId": "footer-link",
                "role": { "value": "link" },
                "name": { "value": "Privacy" },
                "backendDOMNodeId": 41
            }));
            if include_modal {
                raw_nodes.push(json!({
                    "nodeId": "modal-wrap",
                    "role": { "value": "generic" },
                    "childIds": ["modal-dlg"]
                }));
                raw_nodes.push(json!({
                    "nodeId": "modal-dlg",
                    "role": { "value": "dialog" },
                    "name": { "value": "Quick Search" },
                    "backendDOMNodeId": 50,
                    "properties": [{ "name": "modal", "value": { "value": true } }]
                }));
            }

            let mut frames = vec![AxFrameStore::from_nodes(
                None,
                "loader-1".to_string(),
                None,
                "root".to_string(),
                raw_nodes,
                true,
            )];
            let child_frames_by_owner = HashMap::new();
            let mut fetcher = NoopFetcher;
            let mut builder = TreeBuilder {
                loader_id: "loader-1",
                frames: &mut frames,
                child_frames_by_owner: &child_frames_by_owner,
                fetcher: &mut fetcher,
                max_depth: DEFAULT_MAX_DEPTH,
                max_nodes,
                emitted: 0,
                next_ref: 1,
                truncated: false,
                fatal_error: None,
                refs: RefStore::default(),
            };
            let mut visited_frames = Vec::new();
            let tree = builder.collect_node(0, "root", 0, "", "", &[], true, &mut visited_frames);
            (tree, builder.truncated, builder.fatal_error)
        };

        // Case 1: Under tight `max_nodes = 10`, unfocused `complementary` (10 links)
        // must be deferred behind `main`, surfacing `searchbox` and `Age: Activate to sort`.
        let (tree, truncated, fatal) = build_page(false, false, 10);
        assert!(fatal.is_none());
        assert!(truncated);
        let roles: Vec<&str> = tree
            .iter()
            .filter_map(|n| n.get("role").and_then(Value::as_str))
            .collect();
        assert_eq!(
            &roles[..2],
            &["banner", "main"],
            "banner and main must precede deferred complementary sidebar: {tree:?}"
        );
        let main_json = serde_json::to_string(&tree[1]).expect("serialize main");
        assert!(
            main_json.contains("Age: Activate to sort"),
            "sortable thead button inside main must survive truncation: {main_json}"
        );

        // Case 2: With ample budget (`max_nodes = 100`), secondary landmarks are
        // deferred behind `main` but still emitted in full (never dropped).
        let (full_tree, full_truncated, full_fatal) = build_page(false, false, 100);
        assert!(full_fatal.is_none());
        assert!(!full_truncated);
        let full_roles: Vec<&str> = full_tree
            .iter()
            .filter_map(|n| n.get("role").and_then(Value::as_str))
            .collect();
        assert_eq!(
            full_roles,
            vec!["banner", "main", "complementary", "contentinfo"],
            "secondary landmarks must remain present after main when budget permits"
        );

        // Case 3: Negative control — when `complementary` contains a focused control,
        // it must stay at primary priority ahead of `main`.
        let (focused_tree, _, focused_fatal) = build_page(true, false, 100);
        assert!(focused_fatal.is_none());
        let focused_roles: Vec<&str> = focused_tree
            .iter()
            .filter_map(|n| n.get("role").and_then(Value::as_str))
            .collect();
        assert_eq!(
            focused_roles,
            vec!["banner", "complementary", "main", "contentinfo"],
            "focused complementary sidebar must not be deferred behind main"
        );

        // Case 4: Modal dominance — active `dialog` still orders strictly ahead of
        // `banner`, `main`, `complementary`, and `contentinfo`.
        let (modal_tree, _, modal_fatal) = build_page(false, true, 100);
        assert!(modal_fatal.is_none());
        let modal_roles: Vec<&str> = modal_tree
            .iter()
            .filter_map(|n| n.get("role").and_then(Value::as_str))
            .collect();
        assert_eq!(
            modal_roles,
            vec!["dialog", "banner", "main", "complementary", "contentinfo"],
            "modal portal must strictly precede primary and secondary landmarks"
        );
    }

    #[test]
    fn native_select_menu_list_options_omit_refs_while_listbox_options_keep_refs() {
        for popup_ignored in [false, true] {
            let raw_nodes = vec![
                json!({
                    "nodeId": "root",
                    "role": { "value": "RootWebArea" },
                    "childIds": ["sel-combo", "aria-lb"]
                }),
                json!({
                    "nodeId": "sel-combo",
                    "role": { "value": "combobox" },
                    "name": { "value": "Choice" },
                    "value": { "value": "Alpha" },
                    "backendDOMNodeId": 100,
                    "childIds": ["sel-popup"]
                }),
                json!({
                    "nodeId": "sel-popup",
                    "ignored": popup_ignored,
                    "role": { "value": "MenuListPopup" },
                    "backendDOMNodeId": 101,
                    "childIds": ["sel-opt-1", "sel-opt-2"]
                }),
                json!({
                    "nodeId": "sel-opt-1",
                    "role": { "value": "option" },
                    "name": { "value": "Alpha" },
                    "backendDOMNodeId": 102,
                    "properties": [{ "name": "selected", "value": { "value": true } }]
                }),
                json!({
                    "nodeId": "sel-opt-2",
                    "role": { "value": "option" },
                    "name": { "value": "Beta" },
                    "backendDOMNodeId": 103
                }),
                json!({
                    "nodeId": "aria-lb",
                    "role": { "value": "listbox" },
                    "name": { "value": "Custom List" },
                    "backendDOMNodeId": 200,
                    "childIds": ["aria-opt-1"]
                }),
                json!({
                    "nodeId": "aria-opt-1",
                    "role": { "value": "option" },
                    "name": { "value": "Item 1" },
                    "backendDOMNodeId": 201
                }),
            ];

            let mut frames = vec![AxFrameStore::from_nodes(
                None,
                "loader-1".to_string(),
                None,
                "root".to_string(),
                raw_nodes,
                true,
            )];
            let child_frames_by_owner = HashMap::new();
            let mut fetcher = NoopFetcher;
            let mut builder = TreeBuilder {
                loader_id: "loader-1",
                frames: &mut frames,
                child_frames_by_owner: &child_frames_by_owner,
                fetcher: &mut fetcher,
                max_depth: DEFAULT_MAX_DEPTH,
                max_nodes: 50,
                emitted: 0,
                next_ref: 1,
                truncated: false,
                fatal_error: None,
                refs: RefStore::default(),
            };
            let mut visited_frames = Vec::new();
            let tree = builder.collect_node(0, "root", 0, "", "", &[], true, &mut visited_frames);

            assert!(builder.fatal_error.is_none());
            // Native <select> combobox retains its ref, while MenuListPopup and its options omit refs.
            let combo = &tree[0];
            assert_eq!(combo["role"], "combobox");
            assert!(combo.get("ref").and_then(Value::as_str).is_some());
            let opts = if popup_ignored {
                combo["children"].as_array().expect("flattened option kids")
            } else {
                let popup = &combo["children"][0];
                assert_eq!(popup["role"], "MenuListPopup");
                assert!(
                    popup.get("ref").is_none(),
                    "MenuListPopup must not get a clickable ref: {popup}"
                );
                popup["children"].as_array().expect("popup option kids")
            };
            assert_eq!(opts.len(), 2);
            assert_eq!(opts[0]["name"], "Alpha");
            assert_eq!(opts[0]["selected"], true);
            assert_eq!(opts[1]["name"], "Beta");
            assert!(opts[0].get("ref").is_none());
            assert!(opts[1].get("ref").is_none());

            // ARIA / multi-select listbox options retain clickable refs.
            let lb = &tree[1];
            assert_eq!(lb["role"], "listbox");
            let lb_opt = &lb["children"][0];
            assert_eq!(lb_opt["role"], "option");
            assert_eq!(lb_opt["name"], "Item 1");
            assert!(
                lb_opt.get("ref").and_then(Value::as_str).is_some(),
                "listbox option must keep clickable ref: {lb_opt}"
            );
            // Ref store only holds combobox (100), listbox (200), and listbox option (201).
            assert_eq!(builder.refs.refs.len(), 3);
        }
    }

    #[test]
    fn derive_dom_hint_extracts_semantic_icon_hints_and_filters_noise() {
        let pairs = |raw: &[(&str, &str)]| -> Vec<(String, String)> {
            raw.iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), (*v).to_string()))
                .collect()
        };

        assert_eq!(
            derive_dom_hint(&pairs(&[("title", "Like Post"), ("class", "like")]), "span"),
            Some("Like Post".to_string())
        );
        assert_eq!(
            derive_dom_hint(&pairs(&[("id", "send-reply")]), "span"),
            Some("send-reply".to_string())
        );
        assert_eq!(
            derive_dom_hint(&pairs(&[("class", "like active")]), "span"),
            Some("like active".to_string())
        );
        assert_eq!(
            derive_dom_hint(
                &pairs(&[("class", "flex w-4 h-4 p-2 hover:opacity-80 close-modal btn")]),
                "button"
            ),
            Some("close-modal".to_string())
        );
        assert_eq!(
            derive_dom_hint(&pairs(&[("src", "/assets/icons/trash-bin.svg?v=2")]), "img"),
            Some("trash-bin".to_string())
        );

        // Negative controls: noise utilities, generated IDs, CSS-in-JS hashes, and data URIs yield None.
        assert_eq!(
            derive_dom_hint(
                &pairs(&[
                    ("id", "ember42"),
                    ("class", "flex w-4 h-4 text-sm css-1a2b3c btn icon")
                ]),
                "span"
            ),
            None
        );
        assert_eq!(
            derive_dom_hint(
                &pairs(&[
                    ("id", "9f8e7d6c5b4a"),
                    ("src", "data:image/png;base64,AAAA")
                ]),
                "img"
            ),
            None
        );
    }

    #[test]
    fn collect_dom_hint_candidates_skips_named_and_editable_nodes() {
        let mut tree = vec![
            json!({"ref": "e1", "role": "image"}),
            json!({"ref": "e2", "role": "button", "name": "Save"}),
            json!({"ref": "e3", "role": "button", "children": [{"ref": "e4", "role": "image"}]}),
            json!({"ref": "e5", "role": "Canvas"}),
            json!({"ref": "e6", "role": "textbox", "value": "secret"}),
            json!({"ref": "e7", "role": "textbox"}),
            json!({"ref": "e8", "role": "combobox"}),
            json!({"ref": "e9", "role": "spinbutton"}),
            json!({"ref": "e10", "role": "generic", "children": [{"ref": "e11", "role": "button", "name": "Submit"}]}),
            json!({"ref": "e12", "role": "generic"}),
        ];
        let mut refs = Vec::new();
        collect_dom_hint_candidates(&tree, &mut refs);
        assert_eq!(refs, vec!["e1", "e3", "e4", "e5", "e12"]);

        let hints = HashMap::from([
            ("e1".to_string(), "like".to_string()),
            ("e3".to_string(), "close-modal".to_string()),
            ("e5".to_string(), "click-canvas".to_string()),
        ]);
        apply_dom_hints(&mut tree, &hints);
        assert_eq!(tree[0]["hint"], "like");
        assert!(tree[0].get("name").is_none());
        assert!(tree[1].get("hint").is_none());
        assert_eq!(tree[2]["hint"], "close-modal");
        assert_eq!(tree[3]["hint"], "click-canvas");
        assert!(tree[4].get("hint").is_none());
    }

    #[test]
    fn classify_hint_enrich_error_distinguishes_recoverable_timeout_and_fatal() {
        use std::time::Duration;

        use super::super::PageFailureDetail;
        use super::super::cdp::OpenedDialog;

        let make_failure = |error: CdpError| {
            PageFailure(Box::new(PageFailureDetail {
                error,
                events: Vec::new(),
                scope: PageScope {
                    target_id: "t1".to_string(),
                    session_id: "s1".to_string(),
                },
            }))
        };

        assert_eq!(
            classify_hint_enrich_error(&make_failure(CdpError::Method {
                method: "DOM.describeNode".to_string(),
                message: "Could not find node with given id".to_string(),
            })),
            HintEnrichErrorAction::SkipNode
        );
        assert_eq!(
            classify_hint_enrich_error(&make_failure(CdpError::Timeout {
                waiting_for: "DOM.describeNode".to_string(),
                timeout: Duration::from_millis(50),
            })),
            HintEnrichErrorAction::StopEnriching
        );
        assert_eq!(
            classify_hint_enrich_error(&make_failure(CdpError::Dialog(OpenedDialog {
                dialog_type: "alert".to_string(),
                message: "boom".to_string(),
                accepted: false,
            }))),
            HintEnrichErrorAction::Fatal
        );
        assert_eq!(
            classify_hint_enrich_error(&make_failure(CdpError::Aborted {
                waiting_for: "DOM.describeNode".to_string(),
            })),
            HintEnrichErrorAction::Fatal
        );
        assert_eq!(
            classify_hint_enrich_error(&make_failure(CdpError::Transport(
                "socket closed".to_string(),
            ))),
            HintEnrichErrorAction::Fatal
        );
        assert_eq!(
            classify_hint_enrich_error(&make_failure(CdpError::Method {
                method: "DOM.describeNode".to_string(),
                message: "Target closed".to_string(),
            })),
            HintEnrichErrorAction::Fatal
        );
    }
}
