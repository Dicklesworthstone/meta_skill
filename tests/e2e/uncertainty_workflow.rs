//! Deferred candidates become traceable, independently published skill packages.

use std::fs;
use std::path::PathBuf;

use ms::error::Result;
use serde_json::{Value, json};

use super::fixture::E2EFixture;

fn candidate(id: &str) -> Value {
    json!({
        "id":id, "confidence":0.6, "threshold":0.75,
        "pattern_candidate":{
            "id":format!("{id}-rule"),
            "pattern_type":{"type":"command_pattern","commands":["cargo test"],"frequency":1,"contexts":["Rust workspace"]},
            "evidence":[{"session_id":"seed","message_indices":[4,5],"relevance":0.8,"snippet":"Run cargo test before publishing."}],
            "confidence":0.6,"frequency":1,"tags":["rust"],"description":"Verify packages with cargo test"
        },
        "reason":{"type":"insufficient_instances","have":1,"need":3,"variance":0.4},
        "suggested_queries":[], "status":{"status":"pending"},
        "created_at":chrono::Utc::now(), "updated_at":chrono::Utc::now(), "attempts":[]
    })
}

fn queue_path(fixture: &E2EFixture) -> PathBuf {
    fixture.ms_root.join(".ms/uncertainties.json")
}

fn seed_queue(fixture: &E2EFixture, items: &[Value]) -> Result<()> {
    let path = queue_path(fixture);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, serde_json::to_vec_pretty(items)?)?;
    Ok(())
}

fn read_queue(fixture: &E2EFixture) -> Result<Vec<Value>> {
    Ok(serde_json::from_slice(&fs::read(queue_path(fixture))?)?)
}

fn head(fixture: &E2EFixture) -> Result<String> {
    Ok(
        ms::storage::GitArchive::open(fixture.ms_root.join("archive"))?.recent_commits(1)?[0]
            .oid
            .clone(),
    )
}

#[test]
fn reviewed_candidate_publication_is_complete_previewed_and_recoverable() -> Result<()> {
    let mut fixture = E2EFixture::new("uncertainty_publication");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    seed_queue(&fixture, &[candidate("deferred"), candidate("untouched")])?;
    let original = fs::read(queue_path(&fixture))?;
    let no_reason = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "resolve",
        "deferred",
        "--accept",
    ]);
    assert!(!no_reason.success);
    assert_eq!(fs::read(queue_path(&fixture))?, original);
    let accepted = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "resolve",
        "deferred",
        "--accept",
        "--reason",
        "Verified this procedure against the cited session.",
    ]);
    fixture.assert_success(&accepted, "explicit review");
    assert!((accepted.json()["item"]["confidence"].as_f64().unwrap() - 0.6).abs() < 0.00001);
    let accepted_bytes = fs::read(queue_path(&fixture))?;
    let directory = fixture.root.join("recovered-package");
    fs::create_dir_all(directory.join("references"))?;
    fs::write(
        directory.join("references/review.md"),
        "Review companion retained with the package.",
    )?;
    let output = directory.to_str().unwrap();
    let preview = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "publish",
        "deferred",
        "--name",
        "recovered-skill",
        "--output",
        output,
    ]);
    fixture.assert_success(&preview, "preview accepted candidate");
    assert_eq!(preview.json()["status"], "preview");
    assert_eq!(preview.json()["published"], false);
    assert_eq!(
        fs::read(queue_path(&fixture))?,
        accepted_bytes,
        "preview must not authorize publication"
    );
    assert!(!directory.join("SKILL.md").exists());
    {
        let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
        assert!(db.get_skill("recovered-skill")?.is_none());
    }
    let published = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "publish",
        "deferred",
        "--name",
        "recovered-skill",
        "--output",
        output,
        "--approve",
    ]);
    fixture.assert_success(&published, "publish complete package");
    assert_eq!(published.json()["status"], "published");
    let spec: ms::core::SkillSpec =
        serde_json::from_slice(&fs::read(directory.join("skill.spec.json"))?)?;
    let evidence: ms::core::SkillEvidenceIndex =
        serde_json::from_slice(&fs::read(directory.join("evidence.json"))?)?;
    assert_eq!(evidence.rules["deferred-rule"][0].message_range, (4, 5));
    assert_eq!(evidence.rules["deferred-rule"][0].session_id, "seed");
    assert!(
        evidence.rules["refinement-note"].is_empty(),
        "review is not fabricated session evidence"
    );
    let archive = ms::storage::GitArchive::open(fixture.ms_root.join("archive"))?;
    let assets = archive.read_committed_assets("recovered-skill")?.unwrap();
    assert!(archive.skill_package_committed(&spec, Some(&evidence), Some(&assets))?);
    assert_eq!(assets.files.len(), 1);
    {
        let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
        assert!(db.skill_came_from("recovered-skill", &directory.join("SKILL.md"))?);
        assert_eq!(
            serde_json::to_value(db.get_evidence("recovered-skill")?)?,
            serde_json::to_value(&evidence)?
        );
    }
    let loaded = fixture.run_ms(&[
        "--robot",
        "load",
        "recovered-skill",
        "--complete",
        "--no-track",
    ]);
    fixture.assert_success(&loaded, "load without another index command");
    assert!(loaded.stdout.contains("cargo test"));
    let search = fixture.run_ms(&["--robot", "search", "cargo", "--search-type", "bm25"]);
    fixture.assert_success(&search, "search published candidate");
    assert!(
        search.json()["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|result| result["id"] == "recovered-skill")
    );
    let published_head = head(&fixture)?;
    let retried = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "publish",
        "deferred",
        "--name",
        "recovered-skill",
        "--approve",
    ]);
    fixture.assert_success(&retried, "idempotent publication retry");
    assert_eq!(retried.json()["status"], "already_published");
    assert_eq!(head(&fixture)?, published_head);

    // A completed receipt alone cannot establish that its current projections
    // still exist. Approved retry must repair them before reporting success.
    let receipt = fs::read(queue_path(&fixture))?;
    {
        let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
        db.delete_skill("recovered-skill")?;
    }
    fs::rename(directory.join("SKILL.md"), directory.join("saved-SKILL.md"))?;
    let repaired = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "publish",
        "deferred",
        "--name",
        "recovered-skill",
        "--approve",
    ]);
    fixture.assert_success(&repaired, "repair projections of completed publication");
    assert_eq!(repaired.json()["status"], "already_published");
    assert_eq!(head(&fixture)?, published_head);
    assert_eq!(fs::read(queue_path(&fixture))?, receipt);
    assert_eq!(
        fs::read(directory.join("SKILL.md"))?,
        fs::read(directory.join("saved-SKILL.md"))?
    );
    let loaded = fixture.run_ms(&[
        "--robot",
        "load",
        "recovered-skill",
        "--complete",
        "--no-track",
    ]);
    fixture.assert_success(&loaded, "load repaired publication");

    // Model a process loss after package publication but before the durable
    // completion marker. The exact frozen package must safely complete again.
    let mut queue = read_queue(&fixture)?;
    queue[0]["publication"]["completed_at"] = Value::Null;
    seed_queue(&fixture, &queue)?;
    let recovered = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "publish",
        "deferred",
        "--name",
        "recovered-skill",
        "--approve",
    ]);
    fixture.assert_success(&recovered, "resume interrupted publication");
    assert_eq!(head(&fixture)?, published_head);
    let queue = read_queue(&fixture)?;
    assert!(queue[0]["publication"]["completed_at"].is_string());
    assert_eq!(queue[1]["status"]["status"], "pending");
    assert!(queue[1].get("publication").is_none());
    Ok(())
}

#[test]
fn publication_refuses_occupied_ids_and_preserves_existing_files() -> Result<()> {
    let mut fixture = E2EFixture::new("uncertainty_collisions");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let mut ready = candidate("ready");
    ready["status"] = json!({"status":"resolved", "new_confidence":0.6,
        "resolution":{"type":"human_clarified", "annotation":"Reviewed original evidence"},
        "resolved_at":chrono::Utc::now()});
    seed_queue(&fixture, &[ready])?;
    fixture.create_skill("occupied", "---\nid: occupied\nname: Occupied\ndescription: Existing package\n---\n\n# Occupied\n\n## Rules\n\nPreserve the existing package.\n")?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index occupied target");
    let before = head(&fixture)?;
    let original_queue = fs::read(queue_path(&fixture))?;
    let output = fixture.root.join("candidate-output");
    let collision = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "publish",
        "ready",
        "--name",
        "occupied",
        "--output",
        output.to_str().unwrap(),
        "--approve",
    ]);
    assert!(!collision.success);
    assert_eq!(head(&fixture)?, before);
    assert_eq!(fs::read(queue_path(&fixture))?, original_queue);
    assert!(!output.exists());
    fs::create_dir_all(&output)?;
    fs::write(output.join("SKILL.md"), "Unregistered user data")?;
    let collision = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "publish",
        "ready",
        "--name",
        "new-target",
        "--output",
        output.to_str().unwrap(),
        "--approve",
    ]);
    assert!(!collision.success);
    assert_eq!(
        fs::read_to_string(output.join("SKILL.md"))?,
        "Unregistered user data"
    );
    assert_eq!(head(&fixture)?, before);
    assert_eq!(fs::read(queue_path(&fixture))?, original_queue);
    Ok(())
}

#[test]
fn unverified_legacy_resolution_and_corrupt_queue_are_not_published() -> Result<()> {
    let mut fixture = E2EFixture::new("uncertainty_legacy_proof");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let mut legacy = candidate("legacy");
    legacy["status"] = json!({"status":"resolved","new_confidence":0.9,
        "resolution":{"type":"evidence_gathered","new_sessions":["unverified-hit"]},
        "resolved_at":chrono::Utc::now()});
    seed_queue(&fixture, &[legacy])?;
    let before = fs::read(queue_path(&fixture))?;
    let blocked = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "publish",
        "legacy",
        "--name",
        "legacy-skill",
        "--approve",
    ]);
    assert!(!blocked.success);
    assert!(format!("{}{}", blocked.stdout, blocked.stderr).contains("captured evidence"));
    assert_eq!(fs::read(queue_path(&fixture))?, before);
    fs::write(queue_path(&fixture), b"[{ interrupted queue")?;
    let corrupt = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "resolve",
        "legacy",
        "--accept",
        "--reason",
        "Review",
    ]);
    assert!(!corrupt.success);
    assert_eq!(fs::read(queue_path(&fixture))?, b"[{ interrupted queue");
    Ok(())
}

#[cfg(unix)]
fn mining_binaries(fixture: &E2EFixture) -> Result<(PathBuf, PathBuf)> {
    use std::os::unix::fs::PermissionsExt;
    let cass = fixture.root.join("evidence-cass");
    fs::write(
        &cass,
        r#"#!/bin/sh
case "$1:$2" in
--version:) echo 'cass fixture' ;;
search:support|search:'"cargo test"') echo '{"hits":[{"source_path":"/sessions/one.jsonl"},{"source_path":"/sessions/copy.jsonl"},{"source_path":"/sessions/two.jsonl"},{"source_path":"/sessions/unrelated.jsonl"}]}' ;;
search:counter) echo '{"hits":[{"source_path":"/sessions/one.jsonl"}]}' ;;
search:boundary) echo '{"hits":[{"source_path":"/sessions/two.jsonl"}]}' ;;
search:alias-first) echo '{"hits":[{"session_id":"ordinary","path":"/never-export"},{"session_id":"first","path":"/sessions/two.jsonl"},{"session_id":"second","path":"/sessions/two.jsonl"},{"path":"/sessions/one.jsonl"}]}' ;;
search:alias-later) echo '{"hits":[{"session_id":"blocked","path":"/never-export"},{"session_id":"counterexample","path":"/sessions/two.jsonl"}]}' ;;
search:*) echo '{"hits":[]}' ;;
export:/sessions/one.jsonl|export:/sessions/copy.jsonl) echo '[{"role":"user","content":"First workspace"},{"role":"assistant","content":"Validate first workspace","tool_calls":[{"id":"one","name":"Bash","arguments":{"command":"cargo test"}}]}]' ;;
export:/sessions/two.jsonl) echo '[{"role":"user","content":"Second independent workspace"},{"role":"assistant","content":"Validate second workspace","tool_calls":[{"id":"two","name":"Bash","arguments":{"command":"cargo test"}}]}]' ;;
export:/sessions/unrelated.jsonl) echo '[{"role":"assistant","content":"Discussed cargo test without running it."}]' ;;
*) exit 1 ;;
esac
"#,
    )?;
    fs::set_permissions(&cass, fs::Permissions::from_mode(0o755))?;
    let dcg = fixture.root.join("evidence-dcg");
    fs::write(
        &dcg,
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'dcg fixture'; else echo '{\"decision\":\"allow\"}'; fi\n",
    )?;
    fs::set_permissions(&dcg, fs::Permissions::from_mode(0o755))?;
    Ok((cass, dcg))
}

#[cfg(unix)]
#[test]
fn alias_marks_apply_across_queries_before_export_or_positive_credit() -> Result<()> {
    let mut fixture = E2EFixture::new("uncertainty_marked_alias");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let mut item = candidate("aliases");
    item["suggested_queries"] = json!([
        {"id":"first","query_type":"positive","query":"alias-first","expected_evidence":"occurrences","priority":3,"executed":false},
        {"id":"later","query_type":"positive","query":"alias-later","expected_evidence":"occurrences","priority":2,"executed":false}
    ]);
    seed_queue(&fixture, &[item])?;
    for (id, mark) in [
        ("blocked", "--ignore"),
        ("counterexample", "--anti-pattern"),
    ] {
        let marked = fixture.run_ms(&["--robot", "mark", id, mark]);
        fixture.assert_success(&marked, "mark alias");
    }
    let (cass, dcg) = mining_binaries(&fixture)?;
    let resolved = fixture.run_ms_with_env(
        &["--robot", "uncertainties", "resolve", "aliases", "--mine"],
        &[
            ("MS_CASS_PATH", cass.to_str().unwrap()),
            ("MS_SAFETY_DCG_BIN", dcg.to_str().unwrap()),
        ],
    );
    fixture.assert_success(
        &resolved,
        "ignore blocked paths and classify counterexamples",
    );
    let item = &resolved.json()["item"];
    let observations = item["assessment"]["observations"].as_array().unwrap();
    assert_eq!(observations.len(), 2, "{item}");
    assert!(
        observations
            .iter()
            .any(|o| o["session_id"] == "two" && o["query_type"] == "negative")
    );
    assert!(
        observations
            .iter()
            .any(|o| o["session_id"] == "one" && o["query_type"] == "positive")
    );
    assert_eq!(item["suggested_queries"][0]["results"]["sessions_found"], 2);
    assert_eq!(item["suggested_queries"][1]["results"]["sessions_found"], 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn targeted_mining_captures_real_sources_and_does_not_recount_them() -> Result<()> {
    let mut fixture = E2EFixture::new("uncertainty_verified_mining");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    seed_queue(&fixture, &[candidate("mined")])?;
    let (cass, dcg) = mining_binaries(&fixture)?;
    let environment = [
        ("MS_CASS_PATH", cass.to_str().unwrap()),
        ("MS_SAFETY_DCG_BIN", dcg.to_str().unwrap()),
    ];
    let resolved = fixture.run_ms_with_env(
        &[
            "--robot",
            "uncertainties",
            "resolve",
            "mined",
            "--mine",
            "--query",
            "support",
        ],
        &environment,
    );
    fixture.assert_success(&resolved, "mine independent occurrences");
    let item = &resolved.json()["item"];
    assert_eq!(item["status"]["status"], "resolved");
    assert_eq!(
        item["status"]["resolution"]["new_sessions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let confidence = item["confidence"].as_f64().unwrap();
    let observations = item["assessment"]["observations"].as_array().unwrap();
    assert_eq!(
        observations.len(),
        3,
        "copies remain auditable but are not independent trials"
    );
    assert!(
        observations
            .iter()
            .all(|observation| observation["source_hash"].as_str().unwrap().len() == 64)
    );
    assert!(
        observations
            .iter()
            .all(|observation| observation["evidence"][0]["message_indices"] == json!([1]))
    );
    let repeated = fixture.run_ms_with_env(
        &[
            "--robot",
            "uncertainties",
            "resolve",
            "mined",
            "--mine",
            "--query",
            "support",
        ],
        &environment,
    );
    fixture.assert_success(&repeated, "repeat evidence query");
    let item = &repeated.json()["item"];
    assert_eq!(item["confidence"].as_f64().unwrap(), confidence);
    assert_eq!(
        item["attempts"].as_array().unwrap().last().unwrap()["new_sessions_found"],
        0
    );
    let published = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "publish",
        "mined",
        "--name",
        "mined-skill",
        "--approve",
    ]);
    fixture.assert_success(&published, "publish verified mined sources");
    let references = published.json()["evidence"]["rules"]["mined-rule"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(
        references.len(),
        3,
        "original plus two independent source excerpts"
    );
    assert!(
        references
            .iter()
            .all(|reference| reference["session_id"] != "copy")
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn generated_and_legacy_queries_mine_supported_cass_literals_by_default() -> Result<()> {
    let mut fixture = E2EFixture::new("uncertainty_default_queries");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let mut legacy = candidate("legacy-generated");
    let historical_results = json!({"executed_at":chrono::Utc::now(), "sessions_found":1,
        "session_ids":["old-search-hit"], "relevance_scores":[0.9], "execution_time_ms":1});
    legacy["suggested_queries"] = json!([{
        "id":"old-positive", "query_type":"positive",
        "query":"Show sessions where I successfully applied Verify packages with cargo test techniques",
        "cass_query":"topic:rust AND outcome:success",
        "expected_evidence":"More positive examples supporting the pattern",
        "priority":3, "executed":true, "results":historical_results
    }]);
    seed_queue(&fixture, &[candidate("new-generated"), legacy])?;
    let (cass, dcg) = mining_binaries(&fixture)?;
    let environment = [
        ("MS_CASS_PATH", cass.to_str().unwrap()),
        ("MS_SAFETY_DCG_BIN", dcg.to_str().unwrap()),
    ];
    for id in ["new-generated", "legacy-generated"] {
        let resolved = fixture.run_ms_with_env(
            &["--robot", "uncertainties", "resolve", id, "--mine"],
            &environment,
        );
        fixture.assert_success(&resolved, "mine default supported query");
        assert_eq!(resolved.json()["item"]["status"]["status"], "resolved");
    }
    let queue = read_queue(&fixture)?;
    let queries = queue[1]["suggested_queries"].as_array().unwrap();
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0]["cass_query"], "topic:rust AND outcome:success");
    assert_eq!(queries[0]["results"], historical_results);
    assert_eq!(queries[0]["superseded_by"], queries[1]["id"]);
    assert_eq!(queries[1]["cass_query"], "\"cargo test\"");
    Ok(())
}

#[cfg(unix)]
#[test]
fn counterexample_and_boundary_matches_require_review_without_positive_credit() -> Result<()> {
    let mut fixture = E2EFixture::new("uncertainty_negative_boundary");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let mut mixed = candidate("mixed");
    mixed["suggested_queries"] = json!([
        {"id":"positive","query_type":"positive","query":"support","expected_evidence":"occurrences","priority":3,"executed":false},
        {"id":"negative","query_type":"negative","query":"counter","expected_evidence":"failures","priority":2,"executed":false},
        {"id":"boundary","query_type":"boundary","query":"boundary","expected_evidence":"limits","priority":1,"executed":false}
    ]);
    seed_queue(&fixture, &[mixed])?;
    let (cass, dcg) = mining_binaries(&fixture)?;
    let environment = [
        ("MS_CASS_PATH", cass.to_str().unwrap()),
        ("MS_SAFETY_DCG_BIN", dcg.to_str().unwrap()),
    ];
    let resolved = fixture.run_ms_with_env(
        &["--robot", "uncertainties", "resolve", "mixed", "--mine"],
        &environment,
    );
    fixture.assert_success(&resolved, "retain nonpositive review material");
    let item = &resolved.json()["item"];
    assert_eq!(item["status"]["status"], "needs_human");
    assert!((item["confidence"].as_f64().unwrap() - 0.6).abs() < 0.00001);
    let observations = item["assessment"]["observations"].as_array().unwrap();
    assert!(
        observations
            .iter()
            .any(|observation| observation["query_type"] == "negative")
    );
    assert!(
        observations
            .iter()
            .any(|observation| observation["query_type"] == "boundary")
    );
    let premature = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "publish",
        "mixed",
        "--name",
        "mixed-skill",
        "--approve",
    ]);
    assert!(!premature.success);
    let accepted = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "resolve",
        "mixed",
        "--accept",
        "--reason",
        "Reviewed both boundary cases; applicability is limited to the original procedure.",
    ]);
    fixture.assert_success(&accepted, "explicitly adjudicate boundary evidence");
    let published = fixture.run_ms(&[
        "--robot",
        "uncertainties",
        "publish",
        "mixed",
        "--name",
        "mixed-skill",
        "--approve",
    ]);
    fixture.assert_success(&published, "publish adjudicated candidate");
    let references = published.json()["evidence"]["rules"]["mixed-rule"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(references.len(), 1);
    assert_eq!(
        references[0]["session_id"], "seed",
        "nonpositive searches are not supporting references"
    );
    Ok(())
}

#[test]
fn guided_completion_keeps_deferred_candidates_after_checkpoint_removal() -> Result<()> {
    use ms::cass::{
        BrennerWizard, CognitiveMove, CognitiveMoveTag, MoveDecision, MoveEvidence, QualityScorer,
        SelectedSession, Session, SessionMatch, SessionMessage, SessionMetadata,
    };
    use ms::core::recovery::Checkpoint;
    let mut fixture = E2EFixture::new("uncertainty_guided_completion");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    seed_queue(&fixture, &[candidate("existing-queue-item")])?;
    let started = fixture.run_ms(&[
        "--robot",
        "build",
        "--guided",
        "--from-cass",
        "guided uncertainty",
        "--min-session-quality",
        "0",
        "--name",
        "guided-accepted",
    ]);
    fixture.assert_success(&started, "start saved guided build");
    let id = started.json()["checkpoint_id"]
        .as_str()
        .unwrap()
        .to_string();
    let saved = ms::cass::brenner::PersistedWizard::load(
        &Checkpoint::load(&fixture.ms_root, &id)?.unwrap(),
    )?;
    let mut wizard = BrennerWizard::resume_saved(saved, fixture.ms_root.clone())?;
    let source = Session {
        id: "guided-source".into(),
        path: "/sessions/guided-source.jsonl".into(),
        messages: vec![SessionMessage {
            index: 0,
            role: "assistant".into(),
            content: "Verify source references before publication.".into(),
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
        }],
        metadata: SessionMetadata::default(),
        content_hash: "fixture-hash".into(),
    };
    wizard.confirm_sessions(vec![SelectedSession {
        match_data: SessionMatch {
            session_id: source.id.clone(),
            path: source.path.clone(),
            score: 0.9,
            snippet: None,
            content_hash: None,
            project: None,
            timestamp: None,
        },
        quality: QualityScorer::with_defaults().score(&source),
        session: source,
        confirmed: true,
        evidence_hashes: None,
    }])?;
    for (id, description) in [
        (
            "accepted-rule",
            "Validate source references before publishing.",
        ),
        (
            "deferred-rule",
            "Consider a broader procedure only after further evidence.",
        ),
    ] {
        wizard.add_move(CognitiveMove {
            id: id.into(),
            tag: CognitiveMoveTag::InnerTruth,
            description: description.into(),
            evidence: MoveEvidence {
                source_hash: None,
                session_id: "guided-source".into(),
                message_indices: vec![0],
                excerpt: "Verify source references before publication.".into(),
                notes: None,
            },
            confidence: 0.6,
            reviewed: false,
            decision: None,
        });
    }
    wizard.finish_extraction()?;
    wizard.review_move(MoveDecision::Accept)?;
    assert!(wizard.next_flagged_move());
    wizard.review_move(MoveDecision::NeedsEvidence)?;
    wizard.finish_guard()?;
    wizard.complete_configured()?;
    let saved = ms::cass::brenner::PersistedWizard::load(
        &Checkpoint::load(&fixture.ms_root, &id)?.unwrap(),
    )?;
    assert_eq!(saved.uncertainties.len(), 1);
    let deferred_id = saved.uncertainties[0].id.clone();
    let completed = fixture.run_ms(&["--robot", "build", "--resume", &id]);
    fixture.assert_success(&completed, "publish accepted guided rule");
    assert!(Checkpoint::load(&fixture.ms_root, &id)?.is_none());
    let queue = read_queue(&fixture)?;
    assert_eq!(queue.len(), 2);
    assert!(queue.iter().any(|item| item["id"] == "existing-queue-item"));
    let deferred = queue.iter().find(|item| item["id"] == deferred_id).unwrap();
    assert_eq!(
        deferred["pattern_candidate"]["evidence"][0]["message_indices"],
        json!([0])
    );
    let listed = fixture.run_ms(&["--robot", "uncertainties", "list", "--status", "pending"]);
    fixture.assert_success(&listed, "review durable guided deferrals");
    assert_eq!(listed.json()["items"].as_array().unwrap().len(), 2);
    Ok(())
}
