//! The save-time approval manifest: every permission prompt a run of a graph
//! will raise, computed statically so a save+enable card can ask for all of
//! them at once instead of parking the run node by node.
//!
//! Split in two so the host keeps the policy. [`manifest_candidates`] walks the
//! graph, including inline `sub_workflow` children, and names every node that
//! could be gated; the host classifies each
//! (its tiers, its tool registry, its action catalogue; possibly async) and
//! [`assemble_manifest`] turns the answers into the wire entries.

use std::collections::HashSet;

use serde_json::{Value, json};
use tinyflows::compat::max_sub_workflow_depth;
use tinyflows::model::{NodeKind, WorkflowGraph};

/// One node that may prompt, as read from the graph.
#[derive(Debug, Clone, PartialEq)]
pub enum ManifestCandidate {
    /// HTTP request node.
    Http {
        /// Node id.
        node_id: String,
        /// Configured method, upper-cased (`GET` when unset).
        method: String,
        /// Configured URL, or a generic label.
        url: String,
    },
    /// Sandboxed code node.
    Code {
        /// Node id.
        node_id: String,
    },
    /// Tool slug resolved from runtime data.
    DynamicTool {
        /// Node id.
        node_id: String,
    },
    /// Host-native tool call.
    NativeTool {
        /// Node id.
        node_id: String,
        /// Tool name with the native prefix stripped.
        tool_name: String,
        /// The node's args.
        args: Value,
    },
    /// Connector action.
    ConnectorTool {
        /// Node id.
        node_id: String,
        /// Action slug.
        slug: String,
    },
    /// Agent with an inner harness turn.
    Agent {
        /// Node id.
        node_id: String,
    },
    /// Sub-workflow whose child cannot be listed from the graph: a saved flow
    /// referenced by id, or an inline child past the nesting cap.
    SubWorkflow {
        /// Node id.
        node_id: String,
    },
}

/// Host policy classification for a manifest candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestClass {
    /// Product-defined command class name.
    pub name: String,
    /// Whether policy blocks the action.
    pub blocked: bool,
    /// Whether a curated read action can be omitted from the manifest.
    pub skip: bool,
}

/// Walks `graph` and lists every node that could raise an approval prompt, in
/// graph order. `native_prefix` is the slug prefix of host-native tools.
///
/// Inline `sub_workflow` children are walked in place, to the nesting cap the
/// graph declares, and their nodes are named `<sub_workflow id>::<child id>`
/// like the engine names their gates.
#[must_use]
pub fn manifest_candidates(graph: &WorkflowGraph, native_prefix: &str) -> Vec<ManifestCandidate> {
    let mut out = Vec::new();
    collect_candidates(
        graph,
        "",
        0,
        max_sub_workflow_depth(graph),
        native_prefix,
        &mut out,
    );
    out
}

fn collect_candidates(
    graph: &WorkflowGraph,
    id_prefix: &str,
    depth: u64,
    max_depth: u64,
    native_prefix: &str,
    out: &mut Vec<ManifestCandidate>,
) {
    for node in &graph.nodes {
        let node_id = format!("{id_prefix}{}", node.id);
        match node.kind {
            NodeKind::HttpRequest => out.push(ManifestCandidate::Http {
                node_id,
                method: node
                    .config
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET")
                    .to_ascii_uppercase(),
                url: node
                    .config
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("HTTP request")
                    .to_string(),
            }),
            NodeKind::Code => out.push(ManifestCandidate::Code { node_id }),
            NodeKind::ToolCall => {
                let slug = node.config.get("slug").and_then(Value::as_str);
                match slug {
                    Some(s) if s.trim_start().starts_with('=') => {
                        out.push(ManifestCandidate::DynamicTool { node_id });
                    }
                    Some(s) if s.starts_with(native_prefix) => {
                        let tool_name = s.trim_start_matches(native_prefix).trim().to_string();
                        if tool_name.is_empty() {
                            continue; // structurally invalid; validate rejects it
                        }
                        out.push(ManifestCandidate::NativeTool {
                            node_id,
                            tool_name,
                            args: node.config.get("args").cloned().unwrap_or(json!({})),
                        });
                    }
                    Some(s) if !s.trim().is_empty() => out.push(ManifestCandidate::ConnectorTool {
                        node_id,
                        slug: s.to_string(),
                    }),
                    _ => {}
                }
            }
            NodeKind::Agent
                if node
                    .config
                    .get("agent_ref")
                    .and_then(Value::as_str)
                    .is_some_and(|r| !r.trim().is_empty()) =>
            {
                out.push(ManifestCandidate::Agent { node_id });
            }
            NodeKind::SubWorkflow => {
                let inline = node
                    .config
                    .get("workflow")
                    .and_then(|w| serde_json::from_value::<WorkflowGraph>(w.clone()).ok());
                match inline {
                    Some(child) if depth < max_depth => collect_candidates(
                        &child,
                        &format!("{node_id}::"),
                        depth + 1,
                        max_depth,
                        native_prefix,
                        out,
                    ),
                    _ => out.push(ManifestCandidate::SubWorkflow { node_id }),
                }
            }
            _ => {}
        }
    }
}

const HTTP_TOOL: &str = "flows_http_request";

/// Builds the manifest entries from `candidates` and the host's `classes`
/// (index-aligned; entries for [`ManifestCandidate::DynamicTool`],
/// [`ManifestCandidate::Agent`] and [`ManifestCandidate::SubWorkflow`] are
/// ignored, and a missing class skips the candidate).
///
/// Entry kinds: `approvable` (will park; pre-approving `tool_name` clears it),
/// `blocked` (the policy refuses the class; informational), `dynamic` (slug
/// resolved at run time, best-effort disclosure), `agent` and `sub_workflow`
/// (inner calls cannot be enumerated). Approvable and blocked rows dedupe on
/// `tool_name`, except HTTP rows, which dedupe on method and URL so every
/// destination is listed even though they share the `flows_http_request` grant.
#[must_use]
pub fn assemble_manifest(
    candidates: &[ManifestCandidate],
    classes: &[Option<ManifestClass>],
) -> Vec<Value> {
    let mut entries = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_gated = |entries: &mut Vec<Value>,
                          node_id: &str,
                          tool_name: String,
                          label: String,
                          class: &ManifestClass| {
        let key = if tool_name == HTTP_TOOL {
            format!("{tool_name} {label}")
        } else {
            tool_name.clone()
        };
        if class.skip || !seen.insert(key) {
            return;
        }
        entries.push(json!({
            "kind": if class.blocked { "blocked" } else { "approvable" },
            "node_id": node_id,
            "tool_name": tool_name,
            "label": label,
            "class": class.name,
        }));
    };
    for (i, candidate) in candidates.iter().enumerate() {
        let class = classes.get(i).and_then(Option::as_ref);
        match candidate {
            ManifestCandidate::Http {
                node_id,
                method,
                url,
            } => {
                if let Some(class) = class {
                    push_gated(
                        &mut entries,
                        node_id,
                        HTTP_TOOL.into(),
                        format!("Call {method} {url}"),
                        class,
                    );
                }
            }
            ManifestCandidate::Code { node_id } => {
                if let Some(class) = class {
                    push_gated(
                        &mut entries,
                        node_id,
                        "flows_code".into(),
                        "Run sandboxed code".into(),
                        class,
                    );
                }
            }
            ManifestCandidate::NativeTool {
                node_id, tool_name, ..
            } => {
                if let Some(class) = class {
                    push_gated(
                        &mut entries,
                        node_id,
                        tool_name.clone(),
                        format!("Use tool {tool_name}"),
                        class,
                    );
                }
            }
            ManifestCandidate::ConnectorTool { node_id, slug } => {
                if let Some(class) = class {
                    push_gated(
                        &mut entries,
                        node_id,
                        slug.clone(),
                        format!("Use {slug}"),
                        class,
                    );
                }
            }
            ManifestCandidate::DynamicTool { node_id } => entries.push(json!({
                "kind": "dynamic",
                "node_id": node_id,
                "label": "Tool chosen at run time",
            })),
            ManifestCandidate::Agent { node_id } => entries.push(json!({
                "kind": "agent",
                "node_id": node_id,
                "label": "AI step — may ask for permission for its own actions",
            })),
            ManifestCandidate::SubWorkflow { node_id } => entries.push(json!({
                "kind": "sub_workflow",
                "node_id": node_id,
                "label": "Nested flow — may ask for permission for its own actions",
            })),
        }
    }
    entries
}

/// Splits a manifest's approvable entries into the trust keys a run will have to
/// ask for (`missing`) and the ones the flow already holds a grant for.
///
/// With no gate installed both lists are empty: nothing ever parks, so nothing is
/// missing, and nothing was granted, so nothing is already trusted. Naming the
/// approvable keys there would tell the card that permissions are authorized on
/// a host that holds no grant for them.
#[must_use]
pub fn split_manifest_trust(
    entries: &[Value],
    gate_installed: bool,
    trusted: &HashSet<String>,
) -> (Vec<String>, Vec<String>) {
    let mut missing = Vec::new();
    let mut already_trusted = Vec::new();
    if !gate_installed {
        return (missing, already_trusted);
    }
    for entry in entries {
        if entry.get("kind").and_then(Value::as_str) != Some("approvable") {
            continue;
        }
        let Some(tool_name) = entry.get("tool_name").and_then(Value::as_str) else {
            continue;
        };
        let list = if trusted.contains(tool_name) {
            &mut already_trusted
        } else {
            &mut missing
        };
        if !list.iter().any(|t| t == tool_name) {
            list.push(tool_name.to_string());
        }
    }
    (missing, already_trusted)
}

#[cfg(test)]
#[path = "approval_manifest_tests.rs"]
mod tests;
