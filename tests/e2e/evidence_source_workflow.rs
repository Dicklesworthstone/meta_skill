//! Trace one stored source message back to every skill rule that cites it.

use ms::core::{EvidenceCoverage, EvidenceLevel, EvidenceRef, SkillLayer, SkillSpec};
use ms::error::Result;
use ms::storage::Database;
use serde_json::{Value, json};

use super::fixture::E2EFixture;

#[test]
fn export_from_source_message_and_narrow_back_to_one_rule() -> Result<()> {
    let mut fixture = E2EFixture::new("export_from_source_message");
    let init = fixture.init();
    fixture.assert_success(&init, "init");
    let source = "/cass/project-a/session.jsonl";
    {
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        for (skill, rule, range) in [
            ("alpha", "shared", (0, 1)),
            ("beta", "shared", (1, 3)),
            ("beta", "later", (2, 3)),
        ] {
            db.upsert_skill_pending(&SkillSpec::new(skill, skill), SkillLayer::Project, 0)?;
            let citation = EvidenceRef {
                session_id: source.into(),
                message_range: range,
                confidence: 0.75,
                level: EvidenceLevel::Excerpt,
                snippet_hash: format!("{skill}-{rule}-fingerprint"),
                source_hash: None,
                excerpt: Some("private cached excerpt".into()),
            };
            db.upsert_evidence(skill, rule, &[citation], &EvidenceCoverage::default())?;
        }
    }

    let result = fixture.run_ms(&[
        "--robot",
        "evidence",
        "export",
        "--session",
        source,
        "--message",
        "1",
    ]);
    fixture.assert_success(&result, "find every citing rule");
    let graph: Value = serde_json::from_str(&result.stdout)?;
    let refs: Vec<_> = graph["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "evidence")
        .collect();
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0]["from"], "rule:alpha:shared");
    assert_eq!(refs[0]["message_range"], json!([0, 1]));
    assert_eq!(refs[1]["from"], "rule:beta:shared");
    assert!(!result.stdout.contains("private cached excerpt"));

    let path = fixture.root.join("source.dot");
    let result = fixture.run_ms(&[
        "--robot",
        "evidence",
        "export",
        "--skill",
        "beta",
        "--rule",
        "shared",
        "--session",
        source,
        "--message",
        "1",
        "--format",
        "dot",
        "--output",
        path.to_str().unwrap(),
    ]);
    fixture.assert_success(&result, "export one rule's citation to DOT");
    let dot = std::fs::read_to_string(path)?;
    assert!(dot.contains(r#""skill:beta" -> "rule:beta:shared""#));
    assert!(dot.contains(r#""rule:beta:shared" -> "session:/cass/project-a/session.jsonl""#));
    assert!(dot.contains("beta-shared-fingerprint"));
    assert!(!dot.contains("alpha"));
    assert!(!dot.contains("later"));
    assert!(!dot.contains("private cached excerpt"));
    Ok(())
}
