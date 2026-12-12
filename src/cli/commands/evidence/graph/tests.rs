use super::*;
use clap::Parser;
use serde_json::json;

fn cite(session: &str, range: (u32, u32), hash: &str) -> EvidenceRef {
    EvidenceRef {
        session_id: session.into(),
        message_range: range,
        confidence: 0.75,
        snippet_hash: hash.into(),
        source_hash: None,
        level: EvidenceLevel::Excerpt,
        excerpt: Some("private transcript text".into()),
    }
}

#[test]
fn reverse_lookup_returns_every_matching_rule_and_only_its_matching_edges() {
    let source = "/one/work.jsonl";
    let a = [
        cite(source, (1, 3), "first"),
        cite("/two/work.jsonl", (1, 4), "same-basename"),
        cite(source, (8, 9), "distant"),
    ];
    let b = [cite(source, (3, 3), "second")];
    let records = [
        ("beta", "same-rule", b.as_slice()),
        ("alpha", "same-rule", a.as_slice()),
        ("uncited", "empty", &[]),
    ];
    let graph_at =
        |message| ProvenanceGraph::build(records.into_iter(), None, Some((source, message)));
    let graph = graph_at(Some(3));
    let parsed = serde_json::to_value(&graph).unwrap();
    assert_eq!(parsed["format"], "provenance_graph");
    assert_eq!(parsed["version"], "1.0");
    assert_eq!(parsed["nodes"].as_array().unwrap().len(), 5);
    let evidence_edges: Vec<_> = parsed["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "evidence")
        .collect();
    assert_eq!(evidence_edges.len(), 2);
    assert_eq!(
        evidence_edges[0],
        &json!({
            "from": "rule:alpha:same-rule", "to": "session:/one/work.jsonl",
            "type": "evidence", "message_range": [1, 3], "snippet_hash": "first",
            "confidence": 0.75, "level": "excerpt",
        })
    );
    assert_eq!(evidence_edges[1]["from"], "rule:beta:same-rule");
    assert_eq!(evidence_edges[1]["message_range"], json!([3, 3]));
    let dot = graph.to_dot();
    assert!(dot.contains(r#""skill:alpha" -> "rule:alpha:same-rule""#));
    assert!(dot.contains(r#""rule:alpha:same-rule" -> "session:/one/work.jsonl""#));
    assert!(dot.contains(r"messages 1..=3\nfirst"));
    for hidden in [
        "same-basename",
        "distant",
        "private transcript text",
        "uncited",
    ] {
        assert!(!parsed.to_string().contains(hidden));
        assert!(!dot.contains(hidden));
    }
    assert_eq!(graph_at(Some(1)).edges.len(), 2);
    assert_eq!(graph_at(None).edges.len(), 5);
    assert!(graph_at(Some(0)).nodes.is_empty());
    assert!(graph_at(Some(4)).edges.is_empty());
}

#[test]
fn forward_export_preserves_empty_rules_and_compound_rule_identities() {
    let citations = [cite("s", (0, 0), "hash")];
    let records = [
        ("a:b", "c", citations.as_slice()),
        ("a", "b:c", citations.as_slice()),
        ("a%3Ab", "c", &[]),
    ];
    let graph =
        serde_json::to_value(ProvenanceGraph::build(records.into_iter(), None, None)).unwrap();
    let rule_ids: Vec<_> = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|node| node["type"] == "rule")
        .map(|node| node["id"].as_str().unwrap())
        .collect();
    assert_eq!(rule_ids, ["rule:a%253Ab:c", "rule:a%3Ab:c", "rule:a:b%3Ac"]);
    assert_eq!(graph["edges"].as_array().unwrap().len(), 5);
    let one_rule = ProvenanceGraph::build(records.into_iter(), Some("b:c"), None);
    assert_eq!(one_rule.edges.len(), 2);
    assert_eq!(one_rule.nodes.len(), 3);
}

#[test]
fn serialization_is_stable_and_dot_preserves_unusual_source_ids() {
    let session = "/space/\"quoted\"/windows\\file.jsonl";
    let a = cite(session, (4, 5), "second");
    let b = cite(session, (0, 1), "first");
    let original = [a.clone(), b.clone()];
    let swapped = [b, a];
    let first = ProvenanceGraph::build(
        [("b", "R", &[][..]), ("a", "R", original.as_slice())].into_iter(),
        None,
        None,
    );
    let second = ProvenanceGraph::build(
        [("a", "R", swapped.as_slice()), ("b", "R", &[][..])].into_iter(),
        None,
        None,
    );
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap()
    );
    let dot = first.to_dot();
    assert_eq!(dot, second.to_dot());
    assert!(dot.contains(r#""session:/space/\"quoted\"/windows%5Cfile.jsonl""#));
    let info = serde_json::to_value(first).unwrap();
    assert!(
        info["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["label"] == session)
    );
}

#[test]
fn cli_rejects_ambiguous_filter_combinations() {
    #[derive(Parser)]
    struct ExportCommand {
        #[command(flatten)]
        args: super::super::ExportEvidenceArgs,
    }
    for invalid in [["export", "--rule", "r"], ["export", "--message", "0"]] {
        assert!(ExportCommand::try_parse_from(invalid).is_err());
    }
    let args = ExportCommand::try_parse_from([
        "export",
        "--skill",
        "s",
        "--rule",
        "r",
        "--session",
        "source",
        "--message",
        "0",
    ])
    .unwrap()
    .args;
    assert_eq!(args.message, Some(0));
    assert_eq!(args.session.as_deref(), Some("source"));
    assert_eq!(args.rule.as_deref(), Some("r"));
    assert_eq!(args.skill.as_deref(), Some("s"));
}
