//! Accessibility-tree snapshots and stable `ref` tracking for `da session`.

use std::collections::{BTreeMap, HashMap};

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

struct ChildFrameAx {
    frame_id: String,
    loader_id: String,
    owner_backend_node_id: i64,
    root_node_id: String,
    raw_nodes: Vec<Value>,
}

struct ChildFrameIndex<'a> {
    frame_id: &'a str,
    loader_id: &'a str,
    owner_backend_node_id: i64,
    root_node_id: &'a str,
    by_id: HashMap<&'a str, &'a Value>,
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
    reason = "recursive frame-tree collector passing CDP connection and deadline directly"
)]
fn collect_same_origin_child_frames(
    connection: &mut Connection,
    scope: &PageScope,
    children: &[FrameNode],
    depth: usize,
    max_frame_depth: usize,
    deadline: Deadline,
    dialog: &mut DialogContext,
    out: &mut Vec<ChildFrameAx>,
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
        let Ok(ax_reply) = page_call(
            connection,
            scope,
            "Accessibility.getFullAXTree",
            json!({ "frameId": child.frame_id }),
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
        out.push(ChildFrameAx {
            frame_id: child.frame_id.clone(),
            loader_id: child.loader_id.clone(),
            owner_backend_node_id,
            root_node_id,
            raw_nodes,
        });
        collect_same_origin_child_frames(
            connection,
            scope,
            &child.children,
            depth + 1,
            max_frame_depth,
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

fn find_ax_node_by_backend_id(raw_nodes: &[Value], backend_id: i64) -> Option<&str> {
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
}

fn build_ax_index(raw_nodes: &[Value]) -> HashMap<&str, &Value> {
    let mut by_id = HashMap::with_capacity(raw_nodes.len());
    for node in raw_nodes {
        if let Some(id) = node.get("nodeId").and_then(Value::as_str) {
            by_id.insert(id, node);
        }
    }
    by_id
}

/// Captures a compact accessibility-tree snapshot (expanding accessible
/// same-origin `<iframe>`/`<frame>` child documents) and refreshes `RefStore`.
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

    let url = page_evaluate(connection, scope, "location.href", deadline, dialog)
        .map_err(|failure| failure.describe("could not read the current URL"))?
        .as_str()
        .unwrap_or_default()
        .to_string();
    let title = page_evaluate(connection, scope, "document.title", deadline, dialog)
        .map_err(|failure| failure.describe("could not read the document title"))?
        .as_str()
        .unwrap_or_default()
        .to_string();
    let frame_tree =
        fetch_frame_tree(connection, scope, deadline, dialog).map_err(step_error_text)?;
    let loader_id = frame_tree.loader_id.clone();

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
        .ok_or_else(|| "the browser did not return accessibility nodes".to_string())?;

    let mut child_frames_raw = Vec::new();
    collect_same_origin_child_frames(
        connection,
        scope,
        &frame_tree.children,
        1,
        max_depth.min(MAX_FRAME_DEPTH),
        deadline,
        dialog,
        &mut child_frames_raw,
    );

    let main_by_id = build_ax_index(raw_nodes);
    let mut child_frames_by_owner: HashMap<i64, ChildFrameIndex<'_>> =
        HashMap::with_capacity(child_frames_raw.len());
    let mut child_frames_by_id: HashMap<&str, usize> =
        HashMap::with_capacity(child_frames_raw.len());
    for (idx, frame) in child_frames_raw.iter().enumerate() {
        child_frames_by_id.insert(frame.frame_id.as_str(), idx);
        child_frames_by_owner.insert(
            frame.owner_backend_node_id,
            ChildFrameIndex {
                frame_id: frame.frame_id.as_str(),
                loader_id: frame.loader_id.as_str(),
                owner_backend_node_id: frame.owner_backend_node_id,
                root_node_id: frame.root_node_id.as_str(),
                by_id: build_ax_index(&frame.raw_nodes),
            },
        );
    }

    let (start_by_id, root_id, initial_chain) = match scoped_entry {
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
                let frame = &child_frames_raw[frame_idx];
                let found_id =
                    find_ax_node_by_backend_id(&frame.raw_nodes, backend_id).ok_or_else(|| {
                        format!(
                            "ref `{}` is no longer in the accessibility tree; run `da session snapshot` without `--ref`",
                            scope_ref.unwrap_or("")
                        )
                    })?;
                let target_index = child_frames_by_owner
                    .get(&frame.owner_backend_node_id)
                    .map(|idx| &idx.by_id)
                    .unwrap_or(&main_by_id);
                (target_index, found_id, frame_chain)
            } else {
                let found_id = find_ax_node_by_backend_id(raw_nodes, backend_id).ok_or_else(
                    || {
                        format!(
                            "ref `{}` is no longer in the accessibility tree; run `da session snapshot` without `--ref`",
                            scope_ref.unwrap_or("")
                        )
                    },
                )?;
                (&main_by_id, found_id, Vec::new())
            }
        }
        None => {
            let root = raw_nodes
                .iter()
                .find(|node| node.get("parentId").is_none())
                .or_else(|| raw_nodes.first())
                .and_then(|node| node.get("nodeId").and_then(Value::as_str))
                .ok_or_else(|| "the accessibility tree is empty".to_string())?;
            (&main_by_id, root, Vec::new())
        }
    };

    let mut visited_frames: Vec<String> = initial_chain
        .iter()
        .map(|entry| entry.frame_id.clone())
        .collect();
    let mut builder = TreeBuilder {
        loader_id: &loader_id,
        child_frames: &child_frames_by_owner,
        max_depth,
        max_nodes,
        emitted: 0,
        next_ref: 1,
        truncated: false,
        refs: RefStore::default(),
    };

    let tree = builder.collect_node(
        start_by_id,
        root_id,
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

struct TreeBuilder<'a> {
    loader_id: &'a str,
    child_frames: &'a HashMap<i64, ChildFrameIndex<'a>>,
    max_depth: usize,
    max_nodes: usize,
    emitted: usize,
    next_ref: usize,
    truncated: bool,
    refs: RefStore,
}

impl<'a> TreeBuilder<'a> {
    #[allow(
        clippy::too_many_arguments,
        reason = "recursive AX tree walk carries active frame index, chain, and cycle guard"
    )]
    fn collect_node(
        &mut self,
        by_id: &HashMap<&'a str, &'a Value>,
        node_id: &str,
        depth: usize,
        parent_role: &str,
        parent_name: &str,
        frame_chain: &[FrameRef],
        unwrap_root_web_area: bool,
        visited_frames: &mut Vec<String>,
    ) -> Vec<Value> {
        let Some(&node) = by_id.get(node_id) else {
            return Vec::new();
        };

        let ignored = node.get("ignored").and_then(Value::as_bool) == Some(true);
        let role = node
            .pointer("/role/value")
            .and_then(Value::as_str)
            .unwrap_or_default();

        if matches!(role, "InlineTextBox" | "LineBreak") {
            return Vec::new();
        }

        let name = node
            .pointer("/name/value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();

        let child_ids: Vec<&str> = node
            .get("childIds")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        if ignored {
            return self.collect_children(
                by_id,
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
            return self.collect_children(
                by_id,
                &child_ids,
                depth,
                role,
                name,
                frame_chain,
                visited_frames,
            );
        }

        let backend_id = node.get("backendDOMNodeId").and_then(Value::as_i64);
        let matching_child_frame = backend_id
            .and_then(|id| self.child_frames.get(&id))
            .filter(|frame| !visited_frames.iter().any(|seen| seen == frame.frame_id));
        // Always route frame expansion through `expand_child_frame` so same-origin
        // child frames record `FrameRef` in `frame_chain` and inaccessible frames
        // never leak an inlined `RootWebArea` from the parent AX tree.
        let is_frame_owner =
            matching_child_frame.is_some() || matches!(role, "Iframe" | "IframePresentational");
        let child_ids: Vec<&str> = if is_frame_owner {
            child_ids
                .into_iter()
                .filter(|cid| {
                    by_id
                        .get(cid)
                        .and_then(|child| child.pointer("/role/value"))
                        .and_then(Value::as_str)
                        != Some("RootWebArea")
                })
                .collect()
        } else {
            child_ids
        };

        let value_prop = node.pointer("/value/value").cloned();
        let states = extract_states(node);

        if matches!(role, "generic" | "none")
            && name.is_empty()
            && value_prop.is_none()
            && states.is_empty()
        {
            let mut out = self.collect_children(
                by_id,
                &child_ids,
                depth,
                parent_role,
                parent_name,
                frame_chain,
                visited_frames,
            );
            if let Some(child_frame) = matching_child_frame {
                out.extend(self.expand_child_frame(
                    child_frame,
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

        obj.insert("role".to_string(), Value::String(role.to_string()));
        if !name.is_empty() {
            obj.insert("name".to_string(), Value::String(name.to_string()));
        }
        if let Some(val) = value_prop {
            obj.insert("value".to_string(), val);
        }
        for (k, v) in states {
            obj.insert(k, v);
        }

        let mut children = self.collect_children(
            by_id,
            &child_ids,
            depth + 1,
            role,
            name,
            frame_chain,
            visited_frames,
        );
        if let Some(child_frame) = matching_child_frame {
            children.extend(self.expand_child_frame(
                child_frame,
                depth + 1,
                role,
                name,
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
        child_frame: &ChildFrameIndex<'a>,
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
        visited_frames.push(child_frame.frame_id.to_string());
        let mut next_chain = Vec::with_capacity(frame_chain.len() + 1);
        next_chain.extend_from_slice(frame_chain);
        next_chain.push(FrameRef {
            frame_id: child_frame.frame_id.to_string(),
            loader_id: child_frame.loader_id.to_string(),
            owner_backend_node_id: child_frame.owner_backend_node_id,
        });
        let out = self.collect_node(
            &child_frame.by_id,
            child_frame.root_node_id,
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
        by_id: &HashMap<&'a str, &'a Value>,
        child_ids: &[&str],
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
                by_id,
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

        let main_by_id = build_ax_index(&main_nodes);
        let child_by_id = build_ax_index(&child_nodes);
        let mut child_frames = HashMap::new();
        child_frames.insert(
            100,
            ChildFrameIndex {
                frame_id: "frame-pay",
                loader_id: "loader-pay",
                owner_backend_node_id: 100,
                root_node_id: "child-root",
                by_id: child_by_id,
            },
        );

        let mut builder = TreeBuilder {
            loader_id: "loader-main",
            child_frames: &child_frames,
            max_depth: DEFAULT_MAX_DEPTH,
            max_nodes: DEFAULT_MAX_NODES,
            emitted: 0,
            next_ref: 1,
            truncated: false,
            refs: RefStore::default(),
        };
        let mut visited = Vec::new();
        let tree =
            builder.collect_node(&main_by_id, "main-root", 0, "", "", &[], true, &mut visited);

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
}
