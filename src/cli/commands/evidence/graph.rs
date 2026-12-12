//! Offline provenance graph built from the citations stored for each rule.

use std::collections::BTreeMap;
use std::fmt::Write;

use serde::Serialize;

use crate::core::{EvidenceLevel, EvidenceRef};

#[derive(Serialize)]
pub(super) struct ProvenanceGraph<'a> {
    format: &'static str,
    version: &'static str,
    nodes: Vec<Node<'a>>,
    edges: Vec<Edge<'a>>,
}

#[derive(Serialize)]
struct Node<'a> {
    id: String,
    label: &'a str,
    #[serde(flatten)]
    kind: NodeKind<'a>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum NodeKind<'a> {
    Skill,
    Rule { parent_skill: &'a str },
    Session,
}

#[derive(Serialize)]
struct Edge<'a> {
    from: String,
    to: String,
    #[serde(flatten)]
    kind: EdgeKind<'a>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum EdgeKind<'a> {
    Contains,
    Evidence {
        message_range: (u32, u32),
        snippet_hash: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        source_hash: Option<&'a str>,
        confidence: f32,
        level: EvidenceLevel,
    },
}

impl<'a> ProvenanceGraph<'a> {
    pub(super) fn build(
        records: impl Iterator<Item = (&'a str, &'a str, &'a [EvidenceRef])>,
        rule_filter: Option<&str>,
        source: Option<(&str, Option<u32>)>,
    ) -> Self {
        let mut nodes = BTreeMap::new();
        let mut edges = Vec::new();
        let mut records: Vec<_> = records
            .filter(|(_, rule, _)| rule_filter.is_none_or(|selected| selected == *rule))
            .collect();
        records.sort_by_key(|(skill, rule, _)| (*skill, *rule));

        for (skill, rule, refs) in records {
            let mut citations: Vec<_> = refs
                .iter()
                .filter(|citation| {
                    source.is_none_or(|(session, message)| {
                        session == citation.session_id
                            && message.is_none_or(|index| {
                                (citation.message_range.0..=citation.message_range.1)
                                    .contains(&index)
                            })
                    })
                })
                .collect();
            // A forward export includes known rules with no citations. A reverse
            // lookup contains only the rules and edges reached from this source.
            if source.is_some() && citations.is_empty() {
                continue;
            }
            citations.sort_by(|a, b| {
                a.session_id
                    .cmp(&b.session_id)
                    .then(a.message_range.cmp(&b.message_range))
                    .then(a.snippet_hash.cmp(&b.snippet_hash))
                    .then(a.source_hash.cmp(&b.source_hash))
                    .then(a.confidence.total_cmp(&b.confidence))
                    .then((a.level as u8).cmp(&(b.level as u8)))
            });

            let skill_node = format!("skill:{}", id_component(skill, false));
            let rule_node = format!(
                "rule:{}:{}",
                id_component(skill, true),
                id_component(rule, true)
            );
            nodes
                .entry(skill_node.clone())
                .or_insert((skill, NodeKind::Skill));
            nodes.insert(
                rule_node.clone(),
                (
                    rule,
                    NodeKind::Rule {
                        parent_skill: skill,
                    },
                ),
            );
            edges.push(Edge {
                from: skill_node,
                to: rule_node.clone(),
                kind: EdgeKind::Contains,
            });
            for citation in citations {
                let session_node = format!("session:{}", id_component(&citation.session_id, false));
                nodes
                    .entry(session_node.clone())
                    .or_insert((&citation.session_id, NodeKind::Session));
                edges.push(Edge {
                    from: rule_node.clone(),
                    to: session_node,
                    kind: EdgeKind::Evidence {
                        message_range: citation.message_range,
                        snippet_hash: &citation.snippet_hash,
                        source_hash: citation.source_hash.as_deref(),
                        confidence: citation.confidence,
                        level: citation.level,
                    },
                });
            }
        }
        Self {
            format: "provenance_graph",
            version: "1.0",
            nodes: nodes
                .into_iter()
                .map(|(id, (label, kind))| Node { id, label, kind })
                .collect(),
            edges,
        }
    }

    pub(super) fn to_dot(&self) -> String {
        let mut dot = String::from("digraph provenance {\n  rankdir=LR;\n");
        for node in &self.nodes {
            let shape = match node.kind {
                NodeKind::Skill => "box",
                NodeKind::Rule { .. } => "ellipse",
                NodeKind::Session => "folder",
            };
            writeln!(
                dot,
                "  {} [label={} shape={shape}];",
                dot_string(&node.id),
                dot_string(node.label)
            )
            .unwrap();
        }
        for edge in &self.edges {
            let label = match &edge.kind {
                EdgeKind::Contains => "contains".to_owned(),
                EdgeKind::Evidence {
                    message_range: (start, end),
                    snippet_hash,
                    source_hash,
                    confidence,
                    level,
                } => {
                    let source = source_hash
                        .map(|hash| format!("\nsource {hash}"))
                        .unwrap_or_default();
                    format!(
                        "messages {start}..={end}\n{snippet_hash}{source}\n{level:?}, confidence {confidence}"
                    )
                }
            };
            writeln!(
                dot,
                "  {} -> {} [label={}];",
                dot_string(&edge.from),
                dot_string(&edge.to),
                dot_string(&label)
            )
            .unwrap();
        }
        dot.push_str("}\n");
        dot
    }
}

// Keep ordinary IDs readable in both formats. Encode characters interpreted
// by Graphviz, plus the separator inside the two-part rule identity. The
// unmodified ID/path is always available as the node label.
fn id_component(value: &str, compound: bool) -> String {
    let mut output = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch == '%' || ch == '\\' || ch.is_control() || (compound && ch == ':') {
            write!(output, "%{:02X}", ch as u32).unwrap();
        } else {
            output.push(ch);
        }
    }
    output
}

fn dot_string(value: &str) -> String {
    let mut output = String::from("\"");
    for ch in value.chars() {
        match ch {
            '\\' => output.push_str("\\\\"),
            '"' => output.push_str("\\\""),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            ch if ch.is_control() => write!(output, "\\\\u{{{:x}}}", ch as u32).unwrap(),
            _ => output.push(ch),
        }
    }
    output.push('"');
    output
}

#[cfg(test)]
mod tests;
