use super::*;

fn graph() -> WorkflowGraph {
    serde_json::from_value(json!({
        "name": "m",
        "nodes": [
            { "id": "t", "kind": "trigger", "name": "T" },
            { "id": "h", "kind": "http_request", "name": "H", "config": { "url": "https://x.test" } },
            { "id": "c", "kind": "code", "name": "C" },
            { "id": "d", "kind": "tool_call", "name": "D", "config": { "slug": "=nodes.t.item.json.s" } },
            { "id": "n1", "kind": "tool_call", "name": "N1", "config": { "slug": "oh:shell", "args": {"a": 1} } },
            { "id": "n2", "kind": "tool_call", "name": "N2", "config": { "slug": "oh:shell" } },
            { "id": "e", "kind": "tool_call", "name": "E", "config": { "slug": "oh:" } },
            { "id": "g", "kind": "tool_call", "name": "G", "config": { "slug": "GMAIL_SEND" } },
            { "id": "r", "kind": "tool_call", "name": "R", "config": { "slug": "GMAIL_LIST" } },
            { "id": "a", "kind": "agent", "name": "A", "config": { "agent_ref": "x" } },
            { "id": "a2", "kind": "agent", "name": "A2", "config": { "agent_ref": " " } }
        ],
        "edges": []
    }))
    .unwrap()
}

fn class(name: &str, blocked: bool, skip: bool) -> Option<ManifestClass> {
    Some(ManifestClass {
        name: name.into(),
        blocked,
        skip,
    })
}

#[test]
fn candidates_follow_graph_order_and_skip_invalid_nodes() {
    let c = manifest_candidates(&graph(), "oh:");
    let ids: Vec<&str> = c
        .iter()
        .map(|c| match c {
            ManifestCandidate::Http { node_id, .. }
            | ManifestCandidate::Code { node_id }
            | ManifestCandidate::DynamicTool { node_id }
            | ManifestCandidate::NativeTool { node_id, .. }
            | ManifestCandidate::ConnectorTool { node_id, .. }
            | ManifestCandidate::Agent { node_id }
            | ManifestCandidate::SubWorkflow { node_id } => node_id.as_str(),
        })
        .collect();
    assert_eq!(ids, ["h", "c", "d", "n1", "n2", "g", "r", "a"]);
}

#[test]
fn assemble_dedupes_on_tool_name_skips_reads_and_marks_blocked() {
    let c = manifest_candidates(&graph(), "oh:");
    let classes = vec![
        class("Network", false, false),
        class("Write", true, false),
        None,
        class("Write", false, false),
        class("Write", false, false),
        class("Write", false, false),
        class("Read", false, true),
        None,
    ];
    let entries = assemble_manifest(&c, &classes);
    let kinds: Vec<(&str, &str)> = entries
        .iter()
        .map(|e| (e["kind"].as_str().unwrap(), e["node_id"].as_str().unwrap()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("approvable", "h"),
            ("blocked", "c"),
            ("dynamic", "d"),
            ("approvable", "n1"),
            ("approvable", "g"),
            ("agent", "a")
        ]
    );
    assert_eq!(entries[0]["label"], "Call GET https://x.test");
    assert_eq!(entries[0]["tool_name"], "flows_http_request");
    assert_eq!(entries[0]["class"], "Network");
}

#[test]
fn split_trust_reports_nothing_without_a_gate() {
    let entries = vec![
        json!({"kind": "approvable", "tool_name": "a"}),
        json!({"kind": "blocked", "tool_name": "b"}),
    ];
    assert_eq!(
        split_manifest_trust(&entries, false, &HashSet::new()),
        (vec![], vec![])
    );
    assert_eq!(
        split_manifest_trust(&entries, true, &HashSet::new()),
        (vec!["a".to_string()], vec![])
    );
    let trusted: HashSet<String> = ["a".to_string()].into();
    assert_eq!(
        split_manifest_trust(&entries, true, &trusted),
        (vec![], vec!["a".to_string()])
    );
}

fn classify(candidates: &[ManifestCandidate]) -> Vec<Option<ManifestClass>> {
    candidates
        .iter()
        .map(|candidate| match candidate {
            ManifestCandidate::Http { .. }
            | ManifestCandidate::Code { .. }
            | ManifestCandidate::NativeTool { .. }
            | ManifestCandidate::ConnectorTool { .. } => class("Network", false, false),
            _ => None,
        })
        .collect()
}

fn manifest_of(graph: Value) -> Vec<Value> {
    let graph: WorkflowGraph = serde_json::from_value(graph).unwrap();
    let candidates = manifest_candidates(&graph, "oh:");
    assemble_manifest(&candidates, &classify(&candidates))
}

fn rows(entries: &[Value]) -> Vec<(String, String)> {
    entries
        .iter()
        .map(|e| {
            (
                e["kind"].as_str().unwrap().to_string(),
                e["node_id"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn row(kind: &str, node_id: &str) -> (String, String) {
    (kind.to_string(), node_id.to_string())
}

#[test]
fn every_distinct_http_destination_is_listed_under_one_grant() {
    let entries = manifest_of(json!({
        "name": "m",
        "nodes": [
            { "id": "t", "kind": "trigger", "name": "T" },
            { "id": "h1", "kind": "http_request", "name": "H1", "config": { "url": "https://a.test" } },
            { "id": "h2", "kind": "http_request", "name": "H2", "config": { "method": "post", "url": "https://b.test" } },
            { "id": "h3", "kind": "http_request", "name": "H3", "config": { "method": "POST", "url": "https://a.test" } },
            { "id": "h4", "kind": "http_request", "name": "H4", "config": { "method": "GET", "url": "https://a.test" } }
        ],
        "edges": []
    }));
    assert_eq!(
        rows(&entries),
        [
            row("approvable", "h1"),
            row("approvable", "h2"),
            row("approvable", "h3")
        ]
    );
    assert_eq!(entries[0]["label"], "Call GET https://a.test");
    assert_eq!(entries[1]["label"], "Call POST https://b.test");
    assert_eq!(entries[2]["label"], "Call POST https://a.test");
    assert!(
        entries
            .iter()
            .all(|e| e["tool_name"] == "flows_http_request")
    );
    assert_eq!(
        split_manifest_trust(&entries, true, &HashSet::new()),
        (vec!["flows_http_request".to_string()], vec![])
    );
}

fn nested_graph(sub_first: bool) -> Value {
    let visible = json!({ "id": "h", "kind": "http_request", "name": "H", "config": { "url": "https://a.test" } });
    let sub = json!({
        "id": "s",
        "kind": "sub_workflow",
        "name": "S",
        "config": { "workflow": {
            "name": "child",
            "nodes": [
                { "id": "ct", "kind": "trigger", "name": "CT" },
                { "id": "cc", "kind": "code", "name": "CC" },
                { "id": "inner", "kind": "http_request", "name": "I", "config": { "method": "POST", "url": "https://c.test" } }
            ],
            "edges": []
        } }
    });
    let nodes = if sub_first {
        json!([{ "id": "t", "kind": "trigger", "name": "T" }, sub, visible])
    } else {
        json!([{ "id": "t", "kind": "trigger", "name": "T" }, visible, sub])
    };
    json!({ "name": "m", "nodes": nodes, "edges": [] })
}

#[test]
fn inline_sub_workflow_actions_are_listed_before_or_after_a_visible_node() {
    for sub_first in [true, false] {
        let entries = manifest_of(nested_graph(sub_first));
        let listed = rows(&entries);
        for expected in [
            row("approvable", "h"),
            row("approvable", "s::cc"),
            row("approvable", "s::inner"),
        ] {
            assert!(
                listed.contains(&expected),
                "sub_first={sub_first}: {expected:?} missing from {listed:?}"
            );
        }
        let inner = entries.iter().find(|e| e["node_id"] == "s::inner").unwrap();
        assert_eq!(inner["label"], "Call POST https://c.test");
    }
}

#[test]
fn sub_workflows_that_cannot_be_listed_are_flagged() {
    let entries = manifest_of(json!({
        "name": "m",
        "nodes": [
            { "id": "t", "kind": "trigger", "name": "T", "config": { "max_sub_workflow_depth": 1 } },
            { "id": "r", "kind": "sub_workflow", "name": "R", "config": { "workflow_id": "saved" } },
            { "id": "s", "kind": "sub_workflow", "name": "S", "config": { "workflow": {
                "name": "child",
                "nodes": [
                    { "id": "deep", "kind": "sub_workflow", "name": "D", "config": { "workflow": {
                        "name": "grandchild",
                        "nodes": [
                            { "id": "x", "kind": "http_request", "name": "X", "config": { "url": "https://d.test" } }
                        ],
                        "edges": []
                    } } }
                ],
                "edges": []
            } } }
        ],
        "edges": []
    }));
    assert_eq!(
        rows(&entries),
        [row("sub_workflow", "r"), row("sub_workflow", "s::deep")]
    );
}
