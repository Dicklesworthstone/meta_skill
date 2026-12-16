//! E2E Scenario: Index Workflow Integration Tests
//!
//! Comprehensive tests for the `ms index` command covering:
//! - Index a workspace with skills
//! - Re-index with force flag
//! - Index with explicit path filters
//! - Index status reporting (indexed count, errors, elapsed)

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use super::fixture::E2EFixture;
use ms::error::Result;

// Test skill definitions

const SKILL_RUST_ERRORS: &str = r#"---
name: Rust Error Handling
description: Best practices for error handling in Rust
tags: [rust, errors, advanced]
---

# Rust Error Handling

Use `Result<T, E>` and propagate errors with `?`.

## Guidelines

- Use thiserror for library errors
- Use anyhow for application errors
"#;

const SKILL_GO_ERRORS: &str = r#"---
name: Go Error Handling
description: Error handling patterns in Go
tags: [go, errors, beginner]
---

# Go Error Handling

Check errors explicitly after each function call.

## Guidelines

- Wrap errors with context
- Use sentinel errors sparingly
"#;

const SKILL_PYTHON_TESTING: &str = r#"---
name: Python Testing
description: Testing strategies for Python projects
tags: [python, testing, intermediate]
---

# Python Testing

Use pytest for all testing needs.

## Guidelines

- Write unit tests first
- Use fixtures for setup
"#;

const SKILL_WITH_DISTINCT_PREAMBLE: &str = r#"---
name: Preamble Recall
description: Short catalog summary
tags: [search, regression]
---

# Preamble Recall

The distinct intro contains unique token preamblecanary.

## Notes

Section content remains searchable too.
"#;

#[allow(dead_code)]
const SKILL_INVALID: &str = r#"---
name:
description:
---

Not a valid skill (missing required fields).
"#;

/// Create a fixture with skills in project layer for basic indexing
fn setup_index_fixture(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Create skills in project layer");
    fixture.create_skill("rust-error-handling", SKILL_RUST_ERRORS)?;
    fixture.create_skill("go-error-handling", SKILL_GO_ERRORS)?;
    fixture.create_skill("python-testing", SKILL_PYTHON_TESTING)?;

    Ok(fixture)
}

#[test]
fn quality_updates_and_reindex_preserve_observed_effectiveness() -> Result<()> {
    let mut fixture = E2EFixture::new("quality_observed_effectiveness");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    for id in ["successful", "unsuccessful", "unobserved"] {
        fixture.create_skill(
            id,
            &format!(
                "---\nid: {id}\nname: {id}\ndescription: Outcome evaluation examples\n---\n\n# Outcome evaluation\n\nUse the same workflow and record its outcome.\n\n## Workflow\n\nCheck the result before proceeding.\n"
            ),
        )?;
    }
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index comparable skills");

    let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
    for id in ["successful", "unsuccessful", "unobserved"] {
        for _ in 0..6 {
            db.record_skill_usage(id, None, 2, None, None, None)?;
            if id != "unobserved" {
                db.record_skill_outcome(id, id == "successful")?;
            }
        }
    }
    drop(db);

    let output = fixture.run_ms(&["--robot", "quality", "--all", "--update"]);
    fixture.assert_success(&output, "update quality using actual outcomes");
    let report = output.json();
    let results = report["results"].as_array().unwrap();
    let successful = results
        .iter()
        .find(|row| row["skill_id"] == "successful")
        .unwrap();
    let unsuccessful = results
        .iter()
        .find(|row| row["skill_id"] == "unsuccessful")
        .unwrap();
    let unobserved = results
        .iter()
        .find(|row| row["skill_id"] == "unobserved")
        .unwrap();
    assert!(
        successful["quality_score"].as_f64().unwrap()
            > unsuccessful["quality_score"].as_f64().unwrap()
    );
    assert_eq!(successful["breakdown"]["effectiveness"]["observed_uses"], 6);
    assert_eq!(
        successful["breakdown"]["effectiveness"]["success_rate"],
        1.0
    );
    assert_eq!(
        unsuccessful["breakdown"]["effectiveness"]["success_rate"],
        0.0
    );
    assert!(unobserved["breakdown"]["effectiveness"].is_null());
    let prior_unknown_score = unobserved["quality_score"].as_f64().unwrap();

    let output = fixture.run_ms(&["--robot", "feedback", "add", "unobserved", "--negative"]);
    fixture.assert_success(&output, "record explicit negative feedback");
    let output = fixture.run_ms(&["--robot", "quality", "unobserved", "--update"]);
    fixture.assert_success(&output, "include explicit feedback in quality");
    let report = output.json();
    let updated = &report["results"][0];
    assert!(updated["quality_score"].as_f64().unwrap() < prior_unknown_score);
    assert_eq!(updated["breakdown"]["effectiveness"]["observed_uses"], 0);
    assert_eq!(updated["breakdown"]["effectiveness"]["feedback_count"], 1);

    let output = fixture.run_ms(&["--robot", "index", "--force"]);
    fixture.assert_success(&output, "force reindex without discarding learned quality");
    let db = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    let good_score = db.get_skill("successful")?.unwrap().quality_score;
    let bad_score = db.get_skill("unsuccessful")?.unwrap().quality_score;
    assert!(good_score > bad_score);
    let unknown_score = db.get_skill("unobserved")?.unwrap().quality_score;
    assert!(good_score > unknown_score && unknown_score > bad_score);
    drop(db);

    let threshold = ((good_score + bad_score) / 2.0).to_string();
    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "outcome",
        "--search-type",
        "bm25",
        "--min-quality",
        &threshold,
    ]);
    fixture.assert_success(&output, "filter search by evidence-informed quality");
    let report = output.json();
    let hits = report["results"].as_array().unwrap();
    assert!(hits.iter().any(|row| row["id"] == "successful"));
    assert!(!hits.iter().any(|row| row["id"] == "unsuccessful"));
    Ok(())
}

#[test]
fn test_index_workspace() -> Result<()> {
    let mut fixture = setup_index_fixture("index_workspace")?;

    // Checkpoint: pre-index
    fixture.checkpoint("index:pre-index");

    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    // Checkpoint: post-index
    fixture.checkpoint("index:post-index");

    let json = output.json();
    let status = json["status"].as_str().expect("status field");
    let indexed = json["indexed"].as_u64().expect("indexed field");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "index",
        &format!("Indexed {} skills, status={}", indexed, status),
        Some(serde_json::json!({ "status": status, "indexed": indexed })),
    );

    assert_eq!(status, "ok", "Index status should be ok");
    assert_eq!(indexed, 3, "Should have indexed 3 skills");

    // Verify skills are now listable
    fixture.log_step("Verify skills are listed after indexing");
    let list_output = fixture.run_ms(&["--robot", "list"]);
    fixture.assert_success(&list_output, "list after index");

    let list_json = list_output.json();
    let count = list_json["count"].as_u64().expect("count");
    assert_eq!(count, 3, "List should return 3 skills after indexing");

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_index_preserves_and_searches_distinct_h1_preamble() -> Result<()> {
    let mut fixture = E2EFixture::new("index_preamble_recall");

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Create skill with body preamble distinct from frontmatter description");
    fixture.create_skill("preamble-recall", SKILL_WITH_DISTINCT_PREAMBLE)?;

    fixture.log_step("Index skill");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    fixture.log_step("Search for preamble-only token");
    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "preamblecanary",
        "--search-type",
        "bm25",
    ]);
    fixture.assert_success(&output, "search preamble-only token");

    let json = output.json();
    let results = json["results"]
        .as_array()
        .expect("search results array")
        .iter()
        .filter_map(|result| result["id"].as_str())
        .collect::<Vec<_>>();
    assert!(
        results.contains(&"preamble-recall"),
        "preamble-only token must reach the stored body and Tantivy index: {results:?}"
    );

    Ok(())
}

#[test]
fn test_reindex_force() -> Result<()> {
    let mut fixture = setup_index_fixture("reindex_force")?;

    fixture.log_step("Initial index");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "initial index");

    let json = output.json();
    let first_indexed = json["indexed"].as_u64().expect("indexed");

    // Checkpoint: after first index
    fixture.checkpoint("index:first-pass");

    fixture.log_step("Re-index without force (should skip unchanged)");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "reindex without force");

    let json = output.json();
    let second_indexed = json["indexed"].as_u64().expect("indexed");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "index",
        &format!(
            "First pass: {}, Second pass (no force): {}",
            first_indexed, second_indexed
        ),
        Some(serde_json::json!({
            "first_indexed": first_indexed,
            "second_indexed": second_indexed,
        })),
    );

    // Without force, unchanged skills should be skipped, so indexed count may differ
    // The important thing is that the command succeeds
    assert!(
        second_indexed <= first_indexed,
        "Re-index without force should index same or fewer skills"
    );

    // Checkpoint: after second index
    fixture.checkpoint("index:second-pass");

    fixture.log_step("Re-index with --force (should re-index all)");
    let output = fixture.run_ms(&["--robot", "index", "--force"]);
    fixture.assert_success(&output, "reindex with force");

    let json = output.json();
    let force_indexed = json["indexed"].as_u64().expect("indexed");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "index",
        &format!("Force re-index: {} skills", force_indexed),
        Some(serde_json::json!({ "force_indexed": force_indexed })),
    );

    assert_eq!(
        force_indexed, first_indexed,
        "Force re-index should re-index all skills"
    );

    // Checkpoint: after force index
    fixture.checkpoint("index:force-pass");

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_index_with_explicit_path() -> Result<()> {
    let mut fixture = E2EFixture::new("index_explicit_path");

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    // Create skills in a custom subdirectory (not the default skills dir)
    fixture.log_step("Create skills in custom directory");
    let custom_dir = fixture.root.join("custom_skills");
    std::fs::create_dir_all(&custom_dir).expect("create custom_skills dir");

    let skill_dir = custom_dir.join("rust-error-handling");
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
    std::fs::write(skill_dir.join("SKILL.md"), SKILL_RUST_ERRORS).expect("write skill");

    let skill_dir2 = custom_dir.join("go-error-handling");
    std::fs::create_dir_all(&skill_dir2).expect("create skill dir");
    std::fs::write(skill_dir2.join("SKILL.md"), SKILL_GO_ERRORS).expect("write skill");

    // Checkpoint: pre-index
    fixture.checkpoint("index:pre-explicit");

    fixture.log_step("Index with explicit path");
    let output = fixture.run_ms(&["--robot", "index", "./custom_skills"]);
    fixture.assert_success(&output, "index explicit path");

    let json = output.json();
    let indexed = json["indexed"].as_u64().expect("indexed");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "index",
        &format!("Indexed {} skills from explicit path", indexed),
        Some(serde_json::json!({
            "indexed": indexed,
            "path": "./custom_skills",
        })),
    );

    assert_eq!(indexed, 2, "Should index 2 skills from custom directory");

    // Checkpoint: post-index
    fixture.checkpoint("index:post-explicit");

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_index_status_reporting() -> Result<()> {
    let mut fixture = setup_index_fixture("index_status_reporting")?;

    fixture.log_step("Index skills and check status fields");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    let json = output.json();

    // Verify JSON response contains all expected fields
    assert!(
        json.get("status").is_some(),
        "Response should have 'status' field"
    );
    assert!(
        json.get("indexed").is_some(),
        "Response should have 'indexed' field"
    );
    assert!(
        json.get("errors").is_some(),
        "Response should have 'errors' field"
    );
    assert!(
        json.get("elapsed_ms").is_some(),
        "Response should have 'elapsed_ms' field"
    );

    let status = json["status"].as_str().expect("status");
    let indexed = json["indexed"].as_u64().expect("indexed");
    let errors = json["errors"].as_array().expect("errors array");
    let elapsed_ms = json["elapsed_ms"].as_u64().expect("elapsed_ms");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "index",
        &format!(
            "Index status: status={}, indexed={}, errors={}, elapsed={}ms",
            status,
            indexed,
            errors.len(),
            elapsed_ms
        ),
        Some(serde_json::json!({
            "status": status,
            "indexed": indexed,
            "error_count": errors.len(),
            "elapsed_ms": elapsed_ms,
        })),
    );

    assert_eq!(status, "ok", "Status should be ok with no errors");
    assert_eq!(indexed, 3, "Should have indexed 3 skills");
    assert!(errors.is_empty(), "Should have no errors");
    assert!(elapsed_ms > 0, "Elapsed time should be positive");

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_index_empty_workspace() -> Result<()> {
    let mut fixture = E2EFixture::new("index_empty_workspace");

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    // Don't create any skills

    fixture.log_step("Index empty workspace");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index empty");

    let json = output.json();
    let indexed = json["indexed"].as_u64().expect("indexed");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "index",
        "Indexed empty workspace",
        Some(serde_json::json!({ "indexed": indexed })),
    );

    assert_eq!(indexed, 0, "Should index 0 skills in empty workspace");

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_index_with_multi_layer_paths() -> Result<()> {
    let mut fixture = E2EFixture::new("index_multi_layer");

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Configure skill paths for all layers");
    let output = fixture.run_ms(&[
        "--robot",
        "config",
        "skill_paths.global",
        r#"["./global_skills"]"#,
    ]);
    fixture.assert_success(&output, "config skill_paths.global");

    let output = fixture.run_ms(&[
        "--robot",
        "config",
        "skill_paths.local",
        r#"["./local_skills"]"#,
    ]);
    fixture.assert_success(&output, "config skill_paths.local");

    fixture.log_step("Create skills in different layers");
    fixture.create_skill_in_layer("rust-error-handling", SKILL_RUST_ERRORS, "project")?;
    fixture.create_skill_in_layer("go-error-handling", SKILL_GO_ERRORS, "global")?;
    fixture.create_skill_in_layer("python-testing", SKILL_PYTHON_TESTING, "local")?;

    // Checkpoint: pre-index
    fixture.checkpoint("index:pre-multi-layer");

    fixture.log_step("Index all layers");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index all layers");

    let json = output.json();
    let indexed = json["indexed"].as_u64().expect("indexed");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "index",
        &format!("Indexed {} skills across multiple layers", indexed),
        Some(serde_json::json!({ "indexed": indexed })),
    );

    assert_eq!(indexed, 3, "Should index 3 skills across all layers");

    // Verify that skills from different layers are present
    fixture.log_step("Verify skills from all layers");
    let list_output = fixture.run_ms(&["--robot", "list"]);
    fixture.assert_success(&list_output, "list after multi-layer index");

    let list_json = list_output.json();
    let skills = list_json["skills"].as_array().expect("skills array");

    let skill_ids: Vec<&str> = skills.iter().filter_map(|s| s["id"].as_str()).collect();
    assert!(
        skill_ids.contains(&"rust-error-handling"),
        "Should contain project-layer skill"
    );
    assert!(
        skill_ids.contains(&"go-error-handling"),
        "Should contain global-layer skill"
    );
    assert!(
        skill_ids.contains(&"python-testing"),
        "Should contain local-layer skill"
    );

    // Checkpoint: post-index
    fixture.checkpoint("index:post-multi-layer");

    fixture.generate_report();
    Ok(())
}

/// Regression test for issue #133.
///
/// When the search index can only be opened read-only — here another process
/// holds the Tantivy writer lock, exactly as a live `ms mcp serve` would —
/// `ms index` must fail fast with a clear, actionable diagnostic instead of
/// silently degrading to a read-only index and aborting mid-run with the opaque
/// "Index opened in read-only mode" Tantivy error. It must also NOT partially
/// write skills into the database before failing.
#[test]
fn test_index_readonly_index_reports_clear_error() -> Result<()> {
    use ms::search::tantivy::Bm25Index;

    let mut fixture = setup_index_fixture("index_readonly_guard")?;

    // Hold the Tantivy writer lock from this test process, emulating a live
    // `ms mcp serve`. The `ms index` subprocess below will find the index busy,
    // fall back to a read-only handle, and must reject the write up front.
    let index_dir = fixture.ms_root.join("index");
    let _writer_guard = Bm25Index::open(&index_dir).expect("open index writable in test process");

    let output = fixture.run_ms(&["index"]);

    assert!(
        !output.success,
        "ms index must fail when the index is read-only; got success.\nstdout={}\nstderr={}",
        output.stdout, output.stderr
    );

    let combined = format!("{}\n{}", output.stdout, output.stderr);

    // The clear, actionable diagnostic — not the opaque Tantivy internal error.
    assert!(
        combined.contains("Cannot write to the search index"),
        "expected the actionable #133 diagnostic; got:\n{combined}"
    );
    assert!(
        combined.contains("writer lock") || combined.contains("read-only filesystem"),
        "diagnostic must name the concrete cause; got:\n{combined}"
    );
    assert!(
        !combined.contains("Index opened in read-only mode"),
        "must not surface the opaque Tantivy read-only error; got:\n{combined}"
    );

    // The guard runs before any indexing work, so nothing should have been
    // written to the database. (The write lock is still held here, so `list`
    // opens the index read-only and reads skills straight from SQLite.)
    let list = fixture.run_ms(&["--robot", "list"]);
    let count = list.json()["count"].as_u64().unwrap_or(0);
    assert_eq!(
        count, 0,
        "index must not partially write skills before failing; list returned {count}"
    );

    drop(_writer_guard);
    fixture.generate_report();
    Ok(())
}

/// Keep the watcher alive across independent CLI writes, with bounded waits
/// and cleanup even when a regression makes an assertion fail.
struct IndexWatcher {
    child: Child,
    reports: mpsc::Receiver<std::io::Result<String>>,
}

impl IndexWatcher {
    fn start(fixture: &E2EFixture) -> Result<Self> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ms"))
            .args(["--robot", "index", "--watch"])
            .arg(&fixture.skills_dirs["project"])
            .env("HOME", &fixture.root)
            .env("MS_ROOT", &fixture.ms_root)
            .env("MS_CONFIG", &fixture.config_path)
            .env_remove("MS_WATCH_ONCE")
            .env("MS_WATCH_MAX_POLLS", "120")
            .current_dir(&fixture.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdout = child.stdout.take().expect("piped watcher stdout");
        let (sender, reports) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self { child, reports })
    }

    fn next_report(&mut self) -> serde_json::Value {
        let line = self
            .reports
            .recv_timeout(Duration::from_secs(30))
            .expect("watcher must publish an indexing report")
            .expect("read watcher report");
        let report: serde_json::Value = serde_json::from_str(&line).expect("watcher JSON report");
        assert_eq!(report["status"], "ok", "{report}");
        assert!(
            self.child.try_wait().unwrap().is_none(),
            "watcher must remain running after an indexing pass"
        );
        report
    }

    fn assert_deferred(&self) {
        assert!(
            matches!(
                self.reports.recv_timeout(Duration::from_millis(1500)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "a busy writer must defer the watch pass without stopping the watcher"
        );
    }
}

impl Drop for IndexWatcher {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn test_index_watch_releases_writers_and_retries_pending_changes() -> Result<()> {
    use ms::search::SearchIndex;
    use ms::storage::GlobalLock;

    let mut fixture = E2EFixture::new("index_watch_concurrent_writes");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.create_skill("rust-error-handling", SKILL_RUST_ERRORS)?;
    let mut watcher = IndexWatcher::start(&fixture)?;
    assert_eq!(watcher.next_report()["indexed"], 1);

    // The first report may arrive just before the pass releases its handles.
    // Acquiring the global lock waits for that bounded publication to finish.
    let lock = GlobalLock::acquire_timeout(&fixture.ms_root, Duration::from_secs(5))?
        .expect("idle watcher must release the global write lock");
    let writer = SearchIndex::open(fixture.ms_root.join("index"))?;
    drop(writer);
    drop(lock);

    // Publish a different source while the watcher stays alive. The next watch
    // pass must preserve this commit instead of writing through stale stores.
    let independent = fixture.root.join("independent-source");
    std::fs::create_dir_all(&independent)?;
    std::fs::write(independent.join("SKILL.md"), SKILL_GO_ERRORS)?;
    let output = fixture.run_ms(&["--robot", "index", independent.to_str().unwrap()]);
    fixture.assert_success(&output, "publish while watcher is idle");
    assert_eq!(output.json()["indexed"], 1);

    let lock = GlobalLock::acquire_timeout(&fixture.ms_root, Duration::from_secs(5))?
        .expect("acquire writer lock before source change");
    fixture.create_skill(
        "rust-error-handling",
        &format!("{SKILL_RUST_ERRORS}\nFirst watchpendingcanary change.\n"),
    )?;
    watcher.assert_deferred();
    drop(lock);
    // Do not touch the source again: a deferred snapshot must remain pending.
    assert_eq!(watcher.next_report()["indexed"], 1);
    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "watchpendingcanary",
        "--search-type",
        "bm25",
    ]);
    fixture.assert_success(&output, "find the deferred source update");
    assert_eq!(output.json()["results"][0]["id"], "rust-error-handling");

    // Legacy short-lived commands can open Tantivy before taking GlobalLock.
    // An independent search writer must also cause a retry, not watcher exit.
    let lock = GlobalLock::acquire_timeout(&fixture.ms_root, Duration::from_secs(5))?
        .expect("wait for the preceding watch pass to finish");
    let writer = SearchIndex::open(fixture.ms_root.join("index"))?;
    drop(lock);
    fixture.create_skill(
        "rust-error-handling",
        &format!("{SKILL_RUST_ERRORS}\nSecond watchwritercanary change.\n"),
    )?;
    watcher.assert_deferred();
    drop(writer);
    assert_eq!(watcher.next_report()["indexed"], 1);
    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "watchwritercanary",
        "--search-type",
        "bm25",
    ]);
    fixture.assert_success(&output, "find the update deferred by the search writer");
    assert_eq!(output.json()["results"][0]["id"], "rust-error-handling");

    let output = fixture.run_ms(&["--robot", "list"]);
    fixture.assert_success(&output, "list after concurrent publications");
    let report = output.json();
    let skills = report["skills"].as_array().unwrap();
    assert_eq!(skills.len(), 2);
    assert!(
        skills
            .iter()
            .any(|skill| skill["id"] == "go-error-handling")
    );
    assert!(
        skills
            .iter()
            .any(|skill| skill["id"] == "rust-error-handling")
    );
    Ok(())
}

#[test]
fn test_index_watch_reports_nontransient_writer_errors() -> Result<()> {
    use ms::storage::GlobalLock;

    let mut fixture = E2EFixture::new("index_watch_writer_io_error");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.create_skill("rust-error-handling", SKILL_RUST_ERRORS)?;
    let mut watcher = IndexWatcher::start(&fixture)?;
    assert_eq!(watcher.next_report()["indexed"], 1);

    let lock = GlobalLock::acquire_timeout(&fixture.ms_root, Duration::from_secs(5))?
        .expect("wait for the watcher's initial pass");
    let lock_path = fixture.ms_root.join("index/.tantivy-writer.lock");
    if lock_path.try_exists()? {
        std::fs::rename(&lock_path, lock_path.with_extension("retained"))?;
    }
    // A directory where Tantivy expects a lock file produces an I/O error
    // even when the test runs as root. It is not transient lock contention.
    std::fs::create_dir(&lock_path)?;
    fixture.create_skill(
        "rust-error-handling",
        &format!("{SKILL_RUST_ERRORS}\nA change after the writer path broke.\n"),
    )?;
    drop(lock);

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = watcher.child.try_wait()? {
            assert!(
                !status.success(),
                "permanent writer errors must be reported"
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a permanent writer error must not leave the watcher silently retrying"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Regression test for issue #192: `ms index` must persist one embedding per
/// indexed skill so semantic (and the semantic half of hybrid) search has
/// something to rank. Before the fix nothing in the indexing path ever
/// called `upsert_embedding`, so `--search-type semantic` returned zero
/// results on every backend while `ms index` reported success.
#[test]
fn test_index_writes_embeddings_for_every_skill() -> Result<()> {
    use ms::storage::Database;

    let mut fixture = setup_index_fixture("index_writes_embeddings")?;

    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    let skills = db.list_skills(100, 0)?;
    assert_eq!(skills.len(), 3, "fixture indexes three skills");

    let embeddings = db.get_all_embeddings()?;
    assert_eq!(
        embeddings.len(),
        skills.len(),
        "every indexed skill must have an embedding row"
    );
    for (skill_id, embedding) in &embeddings {
        let record = db
            .get_embedding(skill_id)?
            .expect("embedding row readable by skill id");
        assert_eq!(record.embedder_type, "hash", "default backend is hash");
        assert_eq!(record.dims, 384, "default embedding width");
        let norm: f32 = embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!(
            (norm - 1.0).abs() < 1e-2,
            "{skill_id}: stored embedding must be L2-normalized (norm {norm})"
        );
        let skill = skills
            .iter()
            .find(|s| &s.id == skill_id)
            .expect("embedding belongs to an indexed skill");
        assert_eq!(
            record.content_hash.as_deref(),
            Some(skill.content_hash.as_str()),
            "{skill_id}: embedding must be tied to the indexed content hash"
        );
    }
    drop(db);

    fixture.log_step("Semantic-only search returns results without manual seeding");
    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "pytest fixtures for python projects",
        "--search-type",
        "semantic",
    ]);
    fixture.assert_success(&output, "search semantic");
    let json = output.json();
    let results = json["results"].as_array().expect("results array");
    assert!(
        !results.is_empty(),
        "semantic search must return results once embeddings are indexed"
    );
    assert_eq!(
        results[0]["id"].as_str().unwrap_or_default(),
        "python-testing",
        "the python testing skill must rank first for a python testing query"
    );

    fixture.log_step("A plain re-index heals a database whose embeddings are missing");
    {
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        db.conn().execute("DELETE FROM skill_embeddings")?;
        assert!(db.get_all_embeddings()?.is_empty());
    }
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "re-index without --force");
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(
        db.get_all_embeddings()?.len(),
        3,
        "unchanged skills must get their missing embeddings backfilled"
    );

    fixture.generate_report();
    Ok(())
}

fn indexed_search_ids(fixture: &mut E2EFixture, query: &str) -> Vec<String> {
    let output = fixture.run_ms(&["--robot", "search", query, "--search-type", "bm25"]);
    fixture.assert_success(&output, "search indexed composition");
    output.json()["results"]
        .as_array()
        .expect("search results")
        .iter()
        .map(|result| result["id"].as_str().unwrap().to_string())
        .collect()
}

fn indexed_embedding(fixture: &E2EFixture, skill_id: &str) -> Result<(String, String, Vec<f32>)> {
    let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
    let skill = db.get_skill(skill_id)?.expect("indexed skill");
    let vector = db.get_embedding(skill_id)?.expect("indexed embedding");
    Ok((
        skill.content_hash,
        vector.content_hash.expect("embedding input hash"),
        vector.embedding,
    ))
}

/// Parent edits must refresh every derived document and vector, even when the
/// selected index path excludes the dependent source files.
#[test]
fn test_index_refreshes_transitive_composites_after_parent_only_changes() -> Result<()> {
    let mut fixture = E2EFixture::new("index_transitive_composition_refresh");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let parent_markdown = |token: &str| {
        format!(
            "---\nid: source-rules\nname: Source Rules\ndescription: Shared guidance\n---\n\n# Source Rules\n\n## Rules\n\n- Follow {token} before every change.\n"
        )
    };
    fixture.create_skill("source-rules", &parent_markdown("obsoletecanary"))?;
    fixture.create_skill(
        "derived-rules",
        "---\nid: derived-rules\nname: Derived Rules\ndescription: Inherited guidance\nextends: source-rules\n---\n\n# Derived Rules\n",
    )?;
    fixture.create_skill(
        "nested-rules",
        "---\nid: nested-rules\nname: Nested Rules\ndescription: Transitively inherited guidance\nextends: derived-rules\n---\n\n# Nested Rules\n",
    )?;
    fixture.create_skill(
        "included-rules",
        "---\nid: included-rules\nname: Included Rules\ndescription: Composed guidance\nincludes:\n  - skill: derived-rules\n    into: rules\n---\n\n# Included Rules\n",
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "initial composition index");
    assert_eq!(output.json()["status"], "ok");
    let dependent_ids = ["derived-rules", "nested-rules", "included-rules"];
    let old_hits = indexed_search_ids(&mut fixture, "obsoletecanary");
    let mut old_vectors = Vec::new();
    for id in dependent_ids {
        assert!(old_hits.iter().any(|hit| hit == id), "missing {id}");
        old_vectors.push(indexed_embedding(&fixture, id)?);
    }

    fixture.create_skill("source-rules", &parent_markdown("replacementcanary"))?;
    let source_path = fixture.skills_dirs["project"].join("source-rules");
    let output = fixture.run_ms(&["--robot", "index", source_path.to_str().unwrap()]);
    fixture.assert_success(&output, "index only edited parent");
    assert_eq!(output.json()["status"], "ok");
    assert_eq!(output.json()["indexed"], 1, "only one source was selected");
    assert!(indexed_search_ids(&mut fixture, "obsoletecanary").is_empty());
    let new_hits = indexed_search_ids(&mut fixture, "replacementcanary");
    for (id, before) in dependent_ids.into_iter().zip(old_vectors) {
        assert!(new_hits.iter().any(|hit| hit == id), "missing updated {id}");
        let after = indexed_embedding(&fixture, id)?;
        assert_eq!(before.0, after.0, "the dependent source did not change");
        assert_ne!(before.1, after.1, "{id} must use its resolved content hash");
        assert_ne!(
            before.2, after.2,
            "{id} must embed the new inherited content"
        );
    }

    // Whole-root indexing prepares unchanged children before the changed
    // parent batch commits; derived refresh must still see the new snapshot.
    fixture.create_skill("source-rules", &parent_markdown("finalcanary"))?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index parent edit beside unchanged children");
    assert_eq!(output.json()["status"], "ok");
    assert!(indexed_search_ids(&mut fixture, "replacementcanary").is_empty());
    let final_hits = indexed_search_ids(&mut fixture, "finalcanary");
    for id in dependent_ids {
        assert!(final_hits.iter().any(|hit| hit == id), "missing final {id}");
    }

    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "unchanged reindex");
    assert_eq!(output.json()["embeddings"]["written"], 0);
    Ok(())
}

#[test]
fn test_index_refreshes_an_optional_include_when_it_first_appears() -> Result<()> {
    let mut fixture = E2EFixture::new("index_missing_include_refresh");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.create_skill(
        "future-composite",
        "---\nid: future-composite\nname: Future Composite\ndescription: Optional guidance\nincludes:\n  - skill: late-rules\n    into: rules\n---\n\n# Future Composite\n",
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index without the optional include");
    assert_eq!(output.json()["status"], "ok");

    fixture.create_skill(
        "late-rules",
        "---\nid: late-rules\nname: Late Rules\ndescription: Newly available guidance\n---\n\n# Late Rules\n\n## Rules\n\n- Remember lateincludecanary.\n",
    )?;
    let source_path = fixture.skills_dirs["project"].join("late-rules");
    // Drop the derived graph to exercise recovery from missing cache metadata.
    {
        let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
        db.conn().execute("DELETE FROM skill_dependency_graph")?;
    }
    let output = fixture.run_ms(&["--robot", "index", source_path.to_str().unwrap()]);
    fixture.assert_success(&output, "index only newly available include");
    assert_eq!(output.json()["status"], "ok");
    assert!(
        indexed_search_ids(&mut fixture, "lateincludecanary")
            .iter()
            .any(|id| id == "future-composite")
    );
    Ok(())
}

/// A local OpenAI-style embedding endpoint. Its vector depends on the request
/// path and model, so two configurations really produce different spaces, and
/// it records every request it answers.
struct EmbeddingService {
    port: u16,
    requests: Arc<Mutex<Vec<(String, String)>>>,
}

impl EmbeddingService {
    fn start(dims: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind embedding service");
        let port = listener.local_addr().expect("service address").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                answer_embedding_request(stream, dims, &log);
            }
        });
        Self { port, requests }
    }

    fn calls(&self, path: &str, model: &str) -> usize {
        let requests = self.requests.lock().expect("request log");
        requests
            .iter()
            .filter(|(seen_path, seen_model)| seen_path == path && seen_model == model)
            .count()
    }
}

fn answer_embedding_request(
    mut stream: TcpStream,
    dims: usize,
    log: &Mutex<Vec<(String, String)>>,
) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone service stream"));
    let mut request_line = String::new();
    reader.read_line(&mut request_line).expect("request line");
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_string();
    let mut length = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).expect("request header");
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().expect("content length");
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("request body");
    let request: serde_json::Value = serde_json::from_slice(&body).expect("JSON request");
    let model = request["model"].as_str().unwrap_or_default().to_string();

    let axis = format!("{path} {model}")
        .bytes()
        .map(usize::from)
        .sum::<usize>()
        % dims;
    let mut embedding = vec![0.0_f32; dims];
    embedding[axis] = 1.0;
    let response = serde_json::json!({ "data": [{ "embedding": embedding }] }).to_string();
    log.lock().expect("request log").push((path, model));
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{response}",
        response.len()
    )
    .expect("write response");
}

/// Native local inference must use its exact model/tokenizer vector space in
/// CLI probes, indexing, and semantic retrieval, even after in-place updates,
/// while refusing incompatible models and keeping subword and API backends usable.
#[cfg(feature = "local-embeddings")]
#[test]
#[ignore = "requires an installed ONNX Runtime shared library; set ORT_DYLIB_PATH"]
fn local_model_and_tokenizer_replacements_rebuild_the_indexed_vector_space() -> Result<()> {
    use httpmock::prelude::*;
    use ms::storage::Database;

    let mut fixture = setup_index_fixture("index_local_embedding_identity")?;
    let assets = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/embeddings");
    let model = fixture.ms_root.join("model.onnx");
    let tokenizer = fixture.ms_root.join("tokenizer.json");
    std::fs::copy(assets.join("model.onnx"), &model)?;
    std::fs::copy(assets.join("tokenizer.json"), &tokenizer)?;
    let config_path = fixture.config_path.clone();
    let db_path = fixture.ms_root.join("ms.db");
    let base_config = std::fs::read_to_string(&config_path)?;
    let configure = |backend: &str, dims: i64| -> Result<()> {
        let mut config: toml::Table = base_config.parse().expect("generated config parses");
        let search = config["search"].as_table_mut().expect("search table");
        search.insert("embedding_backend".into(), backend.into());
        search.insert("embedding_dims".into(), dims.into());
        search.insert(
            "model_path".into(),
            model.to_string_lossy().into_owned().into(),
        );
        search.insert(
            "tokenizer_path".into(),
            tokenizer.to_string_lossy().into_owned().into(),
        );
        search.insert("local_max_tokens".into(), 8.into());
        search.insert("local_pooling".into(), "mean".into());
        std::fs::write(&config_path, config.to_string())?;
        Ok(())
    };
    let identities = |expected_dims: usize| -> Result<Vec<String>> {
        let db = Database::open(&db_path)?;
        let skills = db.list_skills(100, 0)?;
        assert_eq!(skills.len(), 3);
        let mut identities = Vec::new();
        for skill in skills {
            let record = db.get_embedding(&skill.id)?.expect("embedding row");
            assert_eq!(record.dims, expected_dims);
            identities.push(record.embedder_type);
        }
        identities.sort();
        identities.dedup();
        assert_eq!(identities.len(), 1);
        Ok(identities)
    };

    // Acceptance Test 1: Index the skill set with explicit subword search (3 dims).
    configure("subword", 3)?;
    let subword_probe = fixture.run_ms(&["--robot", "embed", "rust", "--full"]);
    fixture.assert_success(&subword_probe, "explicit subword probe at 3 dims");
    let subword_probe = subword_probe.json();
    assert_eq!(subword_probe["backend"], "subword");
    assert_eq!(subword_probe["dimensions"], 3);
    let subword_vec: Vec<f64> = subword_probe["embedding"]
        .as_array()
        .expect("subword embedding")
        .iter()
        .map(|v| v.as_f64().unwrap())
        .collect();

    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index explicit subword vectors");
    assert_eq!(output.json()["embeddings"]["backend"], "subword");
    assert_eq!(output.json()["embeddings"]["written"], 3);
    let subword = identities(3)?;
    assert!(subword[0].starts_with("subword:"));

    let subword_search = fixture.run_ms(&[
        "--robot",
        "search",
        "rust",
        "--search-type",
        "semantic",
        "--explain",
    ]);
    fixture.assert_success(&subword_search, "semantic search with explicit subword");
    assert_eq!(subword_search.json()["embedding"]["backend"], "subword");
    assert_eq!(subword_search.json()["embedding"]["identity"], subword[0]);
    assert_eq!(subword_search.json()["embedding"]["dimensions"], 3);
    assert!(subword_search.json()["count"].as_u64().unwrap() > 0);

    // Switch to supported ONNX model at the SAME dimensions (3) and compare outputs to references.
    configure("local", 3)?;
    let cargo_norm = 38.0_f64.sqrt();
    let both_norm = 61.0_f64.sqrt();
    let mut local_identity = String::new();
    for (input, expected) in [
        ("rust", [0.6, 0.8, 0.0]),
        (
            "cargo",
            [1.0 / cargo_norm, 1.0 / cargo_norm, 6.0 / cargo_norm],
        ),
        (
            "rust cargo",
            [3.0 / both_norm, 4.0 / both_norm, 6.0 / both_norm],
        ),
    ] {
        let output = fixture.run_ms(&[
            "--robot",
            "embed",
            input,
            "--backend",
            "local",
            "--model-path",
            model.to_str().expect("model path"),
            "--tokenizer-path",
            tokenizer.to_str().expect("tokenizer path"),
            "--dimensions",
            "3",
            "--max-tokens",
            "8",
            "--pooling",
            "mean",
            "--full",
        ]);
        fixture.assert_success(&output, "native local embedding probe");
        let probe = output.json();
        assert_eq!(probe["backend"], "local");
        assert_eq!(probe["dimensions"], 3);
        let id = probe["identity"].as_str().expect("model identity");
        assert!(id.starts_with("local:onnx:"));
        assert_ne!(id, subword[0], "distinct backend identities at equal dims");
        if local_identity.is_empty() {
            local_identity = id.to_string();
        } else {
            assert_eq!(local_identity, id);
        }
        let vector: Vec<f64> = probe["embedding"]
            .as_array()
            .expect("full embedding")
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        assert_eq!(vector.len(), 3);
        for (actual, expected) in vector.iter().zip(expected) {
            assert!(
                (actual - expected).abs() < 1e-6,
                "{input}: {actual} != {expected}"
            );
        }
        if input == "rust" {
            assert_ne!(
                vector, subword_vec,
                "ONNX model vector must differ from subword vector at equal dimensions"
            );
        }
    }

    let search = [
        "--robot",
        "search",
        "rust",
        "--search-type",
        "semantic",
        "--explain",
    ];
    let output = fixture.run_ms(&search);
    fixture.assert_success(&output, "exclude old subword vectors");
    assert_eq!(output.json()["count"], 0);
    assert_eq!(output.json()["embedding"]["backend"], "local");
    assert_eq!(output.json()["embedding"]["identity"], local_identity);

    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index native vectors");
    assert_eq!(output.json()["embeddings"]["backend"], "local");
    assert_eq!(output.json()["embeddings"]["written"], 3);
    assert_eq!(output.json()["embeddings"]["identity"], local_identity);
    let first = identities(3)?;
    assert_ne!(first, subword);
    assert_eq!(first[0], local_identity);
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "reuse unchanged native vectors");
    assert_eq!(output.json()["embeddings"]["written"], 0);

    let local_search = fixture.run_ms(&search);
    fixture.assert_success(&local_search, "semantic search with ONNX model");
    assert_eq!(local_search.json()["embedding"]["backend"], "local");
    assert_eq!(local_search.json()["embedding"]["identity"], local_identity);
    assert_eq!(
        local_search.json()["results"][0]["id"],
        "rust-error-handling"
    );

    // Acceptance Test 2 (feature-enabled build): incompatible dimensions & URL model.
    configure("local", 4)?;
    let bad_cli = fixture.run_ms(&[
        "--robot",
        "embed",
        "rust",
        "--backend",
        "local",
        "--model-path",
        model.to_str().expect("model path"),
        "--tokenizer-path",
        tokenizer.to_str().expect("tokenizer path"),
        "--dimensions",
        "4",
        "--max-tokens",
        "8",
    ]);
    assert!(!bad_cli.success, "dimension mismatch via CLI must fail");
    assert_eq!(bad_cli.json()["status"], "error");
    assert!(
        bad_cli.json()["message"]
            .as_str()
            .unwrap()
            .contains("No model was loaded")
    );

    let bad_semantic = fixture.run_ms(&search);
    assert!(
        !bad_semantic.success,
        "incompatible local model must fail semantic search"
    );
    assert_eq!(bad_semantic.json()["status"], "error");

    let bad_hybrid = fixture.run_ms(&["--robot", "search", "rust", "--explain"]);
    fixture.assert_success(&bad_hybrid, "incompatible model degrades to labeled bm25");
    assert_eq!(bad_hybrid.json()["search_type"], "bm25");
    assert_eq!(bad_hybrid.json()["fallback"]["requested_backend"], "local");
    assert_eq!(
        bad_hybrid.json()["fallback"]["error_code"],
        "EMBEDDING_FAILED"
    );
    assert!(bad_hybrid.json().get("embedding").is_none());

    let bad_index = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&bad_index, "index preserves lexical discovery on bad model");
    assert_eq!(bad_index.json()["embeddings"]["written"], 0);
    assert_eq!(bad_index.json()["embeddings"]["status"], "unavailable");
    assert_eq!(
        bad_index.json()["embeddings"]["error_code"],
        "EMBEDDING_FAILED"
    );

    let server = MockServer::start();
    let remote_mock = server.mock(|when, then| {
        when.path("/remote-model.onnx");
        then.status(200).body("must-not-be-fetched");
    });
    let remote_cli = fixture.run_ms(&[
        "--robot",
        "embed",
        "rust",
        "--backend",
        "local",
        "--model-path",
        &server.url("/remote-model.onnx"),
        "--tokenizer-path",
        tokenizer.to_str().expect("tokenizer path"),
        "--dimensions",
        "3",
        "--max-tokens",
        "8",
    ]);
    assert!(!remote_cli.success, "URL model path must be refused");
    remote_mock.assert_calls(0);

    // Acceptance Test 3: Switch model and tokenizer versions at equal dims, reopen,
    // reject stale vectors, rebuild, and keep explicit subword and API backends usable.
    configure("local", 3)?;
    let mut previous = first;
    for (replacement, destination) in [("static.onnx", &model), ("tokenizer-left.json", &tokenizer)]
    {
        std::fs::copy(assets.join(replacement), destination)?;
        let output = fixture.run_ms(&search);
        fixture.assert_success(&output, "exclude superseded vector space");
        assert_eq!(output.json()["count"], 0);
        let output = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(&output, "reindex after replacing local assets");
        assert_eq!(output.json()["embeddings"]["written"], 3);
        let current = identities(3)?;
        assert_ne!(current, previous);
        previous = current;
    }
    let output = fixture.run_ms(&search);
    fixture.assert_success(&output, "search current native vectors");
    assert!(output.json()["count"].as_u64().unwrap() > 0);
    assert_eq!(output.json()["embedding"]["identity"], previous[0]);

    // Explicit subword backend remains usable after local model switches.
    configure("subword", 3)?;
    let before_subword = fixture.run_ms(&search);
    fixture.assert_success(&before_subword, "reject local vectors under subword");
    assert_eq!(before_subword.json()["count"], 0);
    let reindex_subword = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&reindex_subword, "rebuild explicit subword vectors");
    assert_eq!(reindex_subword.json()["embeddings"]["backend"], "subword");
    assert_eq!(reindex_subword.json()["embeddings"]["written"], 3);
    let after_subword = fixture.run_ms(&search);
    fixture.assert_success(&after_subword, "search restored explicit subword vectors");
    assert!(after_subword.json()["count"].as_u64().unwrap() > 0);

    // Explicit API backend remains usable at equal dimensions too.
    const KEY_ENV: &str = "MS_TEST_LOCAL_SWITCH_API_KEY";
    let env = [(KEY_ENV, "not-a-real-key"), ("NO_PROXY", "127.0.0.1")];
    let service = EmbeddingService::start(3);
    {
        let mut config: toml::Table = base_config.parse().expect("generated config parses");
        let search_tbl = config["search"].as_table_mut().expect("search table");
        search_tbl.insert("embedding_backend".into(), "api".into());
        search_tbl.insert("embedding_dims".into(), 3_i64.into());
        search_tbl.insert(
            "api_endpoint".into(),
            format!("http://127.0.0.1:{}/v1/embeddings", service.port).into(),
        );
        search_tbl.insert("api_model".into(), "api-model-v1".into());
        search_tbl.insert("api_key_env".into(), KEY_ENV.into());
        std::fs::write(&config_path, config.to_string())?;
    }
    let before_api = fixture.run_ms_with_env(&search, &env);
    fixture.assert_success(&before_api, "reject subword vectors under api");
    assert_eq!(before_api.json()["count"], 0);
    let reindex_api = fixture.run_ms_with_env(&["--robot", "index"], &env);
    fixture.assert_success(&reindex_api, "rebuild explicit api vectors");
    assert_eq!(reindex_api.json()["embeddings"]["backend"], "api");
    assert_eq!(reindex_api.json()["embeddings"]["written"], 3);
    let api_ids = identities(3)?;
    assert!(api_ids[0].starts_with("api:"));
    assert_ne!(api_ids, subword);
    assert_ne!(api_ids, previous);
    let after_api = fixture.run_ms_with_env(&search, &env);
    fixture.assert_success(&after_api, "search restored explicit api vectors");
    assert!(after_api.json()["count"].as_u64().unwrap() > 0);
    Ok(())
}

/// Regression test for issue #218: unchanged skills kept their vectors when
/// `api_model` or `api_endpoint` moved to another space of the same width,
/// because freshness only compared the backend name `"api"`.
#[test]
fn test_index_recomputes_api_embeddings_when_their_vector_space_changes() -> Result<()> {
    use ms::storage::Database;

    const DIMS: usize = 16;
    const KEY_ENV: &str = "MS_TEST_EMBEDDING_KEY";
    let env = [(KEY_ENV, "not-a-real-key"), ("NO_PROXY", "127.0.0.1")];

    let mut fixture = setup_index_fixture("index_api_embedding_identity")?;
    let service = EmbeddingService::start(DIMS);
    let config_path = fixture.config_path.clone();
    let db_path = fixture.ms_root.join("ms.db");
    let base_config = std::fs::read_to_string(&config_path)?;
    let use_api = |path: &str, model: &str| -> Result<()> {
        let mut config: toml::Table = base_config.parse().expect("generated config parses");
        let search = config["search"].as_table_mut().expect("search table");
        search.insert("embedding_backend".into(), "api".into());
        search.insert("embedding_dims".into(), (DIMS as i64).into());
        search.insert(
            "api_endpoint".into(),
            format!("http://127.0.0.1:{}{path}", service.port).into(),
        );
        search.insert("api_model".into(), model.into());
        search.insert("api_key_env".into(), KEY_ENV.into());
        std::fs::write(&config_path, config.to_string())?;
        Ok(())
    };
    let identities = || -> Result<Vec<String>> {
        let db = Database::open(&db_path)?;
        let mut identities = Vec::new();
        for skill in db.list_skills(100, 0)? {
            let record = db.get_embedding(&skill.id)?.expect("embedding row");
            assert_eq!(record.dims, DIMS);
            identities.push(record.embedder_type);
        }
        identities.sort();
        identities.dedup();
        Ok(identities)
    };

    fixture.log_step("First index embeds every skill");
    use_api("/one", "model-a")?;
    let output = fixture.run_ms_with_env(&["--robot", "index"], &env);
    fixture.assert_success(&output, "index");
    assert_eq!(service.calls("/one", "model-a"), 3);
    let first = identities()?;
    assert_eq!(first.len(), 1, "one configuration, one identity: {first:?}");
    assert!(first[0].starts_with("api:"), "{first:?}");
    assert!(!first[0].contains("model-a") && !first[0].contains("127.0.0.1"));

    fixture.log_step("An unchanged configuration reuses every embedding");
    let output = fixture.run_ms_with_env(&["--robot", "index"], &env);
    fixture.assert_success(&output, "re-index");
    assert_eq!(service.calls("/one", "model-a"), 3);
    assert_eq!(identities()?, first);

    fixture.log_step("A new model at the same width recomputes every embedding");
    use_api("/one", "model-b")?;
    let output = fixture.run_ms_with_env(&["--robot", "index"], &env);
    fixture.assert_success(&output, "index with a new model");
    assert_eq!(service.calls("/one", "model-b"), 3);
    let second = identities()?;
    assert_eq!(second.len(), 1, "{second:?}");
    assert_ne!(second, first);

    fixture.log_step("A new endpoint at the same width recomputes every embedding");
    use_api("/two", "model-b")?;
    let output = fixture.run_ms_with_env(&["--robot", "index"], &env);
    fixture.assert_success(&output, "index with a new endpoint");
    assert_eq!(service.calls("/two", "model-b"), 3);
    let third = identities()?;
    assert_ne!(third, second);

    fixture.log_step("Search only sees the current space");
    let output = fixture.run_ms_with_env(
        &[
            "--robot",
            "search",
            "error handling",
            "--search-type",
            "semantic",
        ],
        &env,
    );
    fixture.assert_success(&output, "semantic search");
    assert!(
        !output.json()["results"]
            .as_array()
            .expect("results")
            .is_empty(),
        "the current space must be searchable"
    );
    assert_eq!(service.calls("/two", "model-b"), 4, "one query embedding");

    fixture.log_step("A legacy row that only says `api` is recomputed, not trusted");
    {
        let db = Database::open(&db_path)?;
        db.conn()
            .execute("UPDATE skill_embeddings SET embedder_type = 'api'")?;
    }
    let output = fixture.run_ms_with_env(&["--robot", "index"], &env);
    fixture.assert_success(&output, "index over legacy rows");
    assert_eq!(service.calls("/two", "model-b"), 7);
    assert_eq!(identities()?, third);

    fixture.generate_report();
    Ok(())
}

/// A pack the index can't write is reported, and a later forced index writes it.
#[test]
fn test_index_reports_a_pack_it_cannot_write() -> Result<()> {
    let mut fixture = E2EFixture::new("index_pack_error");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.create_skill(
        "pack-notes",
        "---\nname: Pack Notes\ndescription: Notes for the pack test\n---\n\n# Pack Notes\n\nBody.\n",
    )?;

    let packs = fixture.ms_root.join("packs");
    std::fs::write(&packs, "a file where the directory goes")?;
    let output = fixture.run_ms(&["--robot", "index"]);
    let result = output.json();
    assert_eq!(
        result["status"], "partial",
        "a pack that wasn't written must not read as ok: {result}"
    );
    let error = result["errors"][0]["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("write pack for pack-notes") || error.contains("create packs dir"),
        "{result}"
    );

    std::fs::rename(&packs, packs.with_extension("moved"))?;
    let output = fixture.run_ms(&["--robot", "index", "--force"]);
    fixture.assert_success(&output, "index once the path is clear");
    assert_eq!(output.json()["errors"], serde_json::json!([]));
    assert!(packs.join("pack-notes.pack.json").exists());

    fixture.generate_report();
    Ok(())
}

fn canonical_package(
    fixture: &E2EFixture,
) -> Result<(
    std::path::PathBuf,
    ms::core::SkillSpec,
    ms::core::SkillEvidenceIndex,
)> {
    use ms::core::{
        BlockType, EvidenceCoverage, EvidenceLevel, EvidenceRef, SkillBlock, SkillEvidenceIndex,
        SkillSection, SkillSpec,
    };
    use sha2::{Digest, Sha256};

    let mut spec = SkillSpec::new("mined-tests", "Mined Tests");
    spec.metadata.version = "0.1.0".to_string();
    spec.metadata.description = "Test commands learned from a session".to_string();
    spec.metadata.tags = vec!["tests".to_string()];
    spec.sections.push(SkillSection {
        id: "commands".to_string(),
        title: "Commands".to_string(),
        blocks: vec![SkillBlock {
            id: "source-pattern-42".to_string(),
            block_type: BlockType::Command,
            content: "cargo test --workspace".to_string(),
        }],
    });
    let excerpt = "cargo test --workspace";
    let evidence = SkillEvidenceIndex {
        rules: std::collections::BTreeMap::from([(
            "source-pattern-42".to_string(),
            vec![EvidenceRef {
                session_id: "/sessions/rust-tests.jsonl".to_string(),
                message_range: (3, 3),
                snippet_hash: hex::encode(Sha256::digest(excerpt.as_bytes())),
                source_hash: None,
                excerpt: Some(excerpt.to_string()),
                level: EvidenceLevel::Excerpt,
                confidence: 0.8,
            }],
        )]),
        coverage: EvidenceCoverage {
            total_rules: 1,
            rules_with_evidence: 1,
            avg_confidence: 0.8,
        },
    };
    let package = fixture.root.join("canonical-package");
    std::fs::create_dir_all(&package)?;
    std::fs::write(
        package.join("SKILL.md"),
        ms::core::spec_lens::compile_markdown(&spec),
    )?;
    std::fs::write(
        package.join("skill.spec.json"),
        serde_json::to_string_pretty(&spec)?,
    )?;
    std::fs::write(
        package.join("evidence.json"),
        serde_json::to_string_pretty(&evidence)?,
    )?;
    Ok((package, spec, evidence))
}

#[test]
fn quality_scores_archive_only_canonical_packages_once() -> Result<()> {
    let mut fixture = E2EFixture::new("quality_archive_only_canonical");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let (package, mut spec, _) = canonical_package(&fixture)?;
    // A Code block under Commands reparses as Command. Quality must use the
    // canonical type, not infer it again from the compiled Markdown heading.
    spec.sections[0].blocks[0].block_type = ms::core::BlockType::Code;
    let markdown = ms::core::spec_lens::compile_markdown(&spec);
    std::fs::write(package.join("SKILL.md"), &markdown)?;
    std::fs::write(
        package.join("skill.spec.json"),
        serde_json::to_string_pretty(&spec)?,
    )?;
    let output = fixture.run_ms(&["--robot", "index", package.to_str().unwrap()]);
    fixture.assert_success(&output, "index a package outside configured skill roots");
    let scorer = ms::quality::QualityScorer::default();
    let expected_content = scorer
        .score_spec(&spec, &ms::quality::QualityContext::default())
        .breakdown
        .content;
    let reparsed_content = scorer
        .score_spec(
            &ms::core::spec_lens::parse_markdown(&markdown)?,
            &ms::quality::QualityContext::default(),
        )
        .breakdown
        .content;
    assert!(expected_content > reparsed_content);

    fixture.create_skill(
        "shadowed-source",
        "---\nid: mined-tests\nname: Mined Tests\n---\n\n# Mined Tests\n\nUnindexed conflicting source.\n",
    )?;
    std::fs::write(
        fixture
            .ms_root
            .join("archive/skills/by-id/mined-tests/SKILL.md"),
        "uncommitted archive edit",
    )?;
    let output = fixture.run_ms(&["--robot", "quality", "--all", "--update"]);
    fixture.assert_success(&output, "score the registered committed package once");
    let report = output.json();
    assert_eq!(report["count"], 1);
    assert_eq!(report["results"][0]["skill_id"], "mined-tests");
    assert!(
        (report["results"][0]["breakdown"]["content"]
            .as_f64()
            .unwrap()
            - f64::from(expected_content))
        .abs()
            < 1e-6
    );
    let db = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    let stored_score = db.get_skill("mined-tests")?.unwrap().quality_score;
    assert!((stored_score - report["results"][0]["quality_score"].as_f64().unwrap()).abs() < 1e-6);
    drop(db);

    let shadow = fixture.skills_dirs["project"].join("shadowed-source/SKILL.md");
    let output = fixture.run_ms(&["--robot", "quality", shadow.to_str().unwrap(), "--update"]);
    assert!(
        !output.success,
        "an unindexed conflicting source must not overwrite canonical quality"
    );

    let preview = fixture.root.join("unindexed-preview.md");
    std::fs::write(
        &preview,
        "# Unindexed preview\n\nA standalone source.\n\n## Rules\n\nCheck the result.\n",
    )?;
    let output = fixture.run_ms(&["--robot", "quality", preview.to_str().unwrap()]);
    fixture.assert_success(&output, "preview an unindexed source");
    let output = fixture.run_ms(&["--robot", "quality", preview.to_str().unwrap(), "--update"]);
    assert!(
        !output.success,
        "an unregistered preview cannot report a successful stored update"
    );
    let db = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    assert!((db.get_skill("mined-tests")?.unwrap().quality_score - stored_score).abs() < 1e-6);
    Ok(())
}

#[test]
fn test_index_preserves_canonical_blocks_and_refreshes_evidence() -> Result<()> {
    let mut fixture = E2EFixture::new("index_canonical_evidence");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let (package, mut spec, mut evidence) = canonical_package(&fixture)?;
    let output = fixture.run_ms(&["--robot", "index", package.to_str().unwrap()]);
    fixture.assert_success(&output, "index canonical package");
    assert_eq!(output.json()["status"], "ok");
    let archived = fixture.ms_root.join("archive/skills/by-id/mined-tests");
    let stored: ms::core::SkillSpec =
        serde_json::from_str(&std::fs::read_to_string(archived.join("skill.spec.json"))?)?;
    assert_eq!(serde_json::to_value(&stored)?, serde_json::to_value(&spec)?);
    assert_eq!(
        std::fs::read_to_string(archived.join("SKILL.md"))?,
        ms::core::spec_lens::compile_markdown(&spec),
    );
    let output = fixture.run_ms(&["--robot", "evidence", "show", "mined-tests"]);
    fixture.assert_success(&output, "show imported evidence");
    assert_eq!(
        output.json()["rules"],
        serde_json::to_value(&evidence.rules)?
    );

    // Reclassification changes canonical behavior even when Markdown is identical.
    let markdown = ms::core::spec_lens::compile_markdown(&spec);
    spec.sections[0].blocks[0].block_type = ms::core::BlockType::Code;
    assert_eq!(markdown, ms::core::spec_lens::compile_markdown(&spec));
    std::fs::write(
        package.join("skill.spec.json"),
        serde_json::to_string_pretty(&spec)?,
    )?;
    let output = fixture.run_ms(&["--robot", "index", package.to_str().unwrap()]);
    assert_eq!(output.json()["status"], "ok");
    let stored: ms::core::SkillSpec =
        serde_json::from_str(&std::fs::read_to_string(archived.join("skill.spec.json"))?)?;
    assert_eq!(
        stored.sections[0].blocks[0].block_type,
        ms::core::BlockType::Code
    );

    let contract = ms::core::skill::PackContract {
        id: "source-pattern".to_string(),
        description: "Require the mined source command".to_string(),
        required_groups: vec![],
        mandatory_slices: vec!["source-pattern-42".to_string()],
        max_per_group: None,
        group_weights: None,
        tag_weights: None,
    };
    ms::core::pack_contracts::save_custom_contracts(
        &ms::core::pack_contracts::custom_contracts_path(&fixture.ms_root),
        &[contract],
    )?;
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "mined-tests",
        "--deps",
        "off",
        "--pack",
        "500",
        "--contract-id",
        "source-pattern",
        "--no-track",
    ]);
    fixture.assert_success(&output, "load original block by mandatory slice ID");
    assert!(
        output.json()["data"]["content"]
            .as_str()
            .unwrap()
            .contains("cargo test --workspace")
    );

    // Explicit meta-skill references also address original source block IDs.
    let meta_dir = fixture.ms_root.join("meta-skills");
    std::fs::create_dir_all(&meta_dir)?;
    std::fs::write(
        meta_dir.join("mined-meta.toml"),
        r#"
[meta_skill]
id = "mined-meta"
name = "Mined Command Meta"
description = "A required command selected by its original identity"
recommended_context_tokens = 500

[[slices]]
skill_id = "mined-tests"
slice_ids = ["source-pattern-42"]
required = true
"#,
    )?;
    let output = fixture.run_ms(&["--robot", "load", "mined-meta", "--pack", "500"]);
    fixture.assert_success(&output, "load original block in meta-skill");
    assert!(
        output.json()["data"]["content"]
            .as_str()
            .unwrap()
            .contains("cargo test --workspace")
    );
    assert_eq!(output.json()["data"]["slices_loaded"], 1);

    let mut child = ms::core::SkillSpec::new("derived-tests", "Derived Tests");
    child.metadata.description = "Inherited test commands".to_string();
    child.extends = Some("mined-tests".to_string());
    let child_package = fixture.root.join("derived-package");
    std::fs::create_dir_all(&child_package)?;
    std::fs::write(
        child_package.join("SKILL.md"),
        ms::core::spec_lens::compile_markdown(&child),
    )?;
    std::fs::write(
        child_package.join("skill.spec.json"),
        serde_json::to_string_pretty(&child)?,
    )?;
    let output = fixture.run_ms(&["--robot", "index", child_package.to_str().unwrap()]);
    fixture.assert_success(&output, "index canonical child");
    assert_eq!(output.json()["status"], "ok");
    for _ in 0..2 {
        // The second load exercises the persistent resolution cache.
        let output = fixture.run_ms(&[
            "--robot",
            "load",
            "derived-tests",
            "--deps",
            "off",
            "--pack",
            "500",
            "--contract-id",
            "source-pattern",
            "--no-track",
        ]);
        fixture.assert_success(&output, "load inherited source block");
        assert!(
            output.json()["data"]["content"]
                .as_str()
                .unwrap()
                .contains("cargo test --workspace")
        );
    }

    // An evidence-only change must not be skipped by the spec-hash fast path.
    evidence.rules.get_mut("source-pattern-42").unwrap()[0].session_id =
        "/sessions/confirmed-tests.jsonl".to_string();
    std::fs::write(
        package.join("evidence.json"),
        serde_json::to_string_pretty(&evidence)?,
    )?;
    let output = fixture.run_ms(&["--robot", "index", package.to_str().unwrap()]);
    assert_eq!(output.json()["status"], "ok");
    let output = fixture.run_ms(&["--robot", "evidence", "show", "mined-tests"]);
    assert_eq!(
        output.json()["rules"],
        serde_json::to_value(&evidence.rules)?
    );
    let stored_evidence: ms::core::SkillEvidenceIndex =
        serde_json::from_str(&std::fs::read_to_string(archived.join("evidence.json"))?)?;
    assert_eq!(
        serde_json::to_value(stored_evidence)?,
        serde_json::to_value(&evidence)?
    );

    evidence.rules.clear();
    evidence.coverage.rules_with_evidence = 0;
    evidence.coverage.avg_confidence = 0.0;
    std::fs::write(
        package.join("evidence.json"),
        serde_json::to_string_pretty(&evidence)?,
    )?;
    let output = fixture.run_ms(&["--robot", "index", package.to_str().unwrap()]);
    assert_eq!(output.json()["status"], "ok");
    let output = fixture.run_ms(&["--robot", "evidence", "show", "mined-tests"]);
    assert_eq!(output.json()["rules"], serde_json::json!({}));

    // A partial write in the archive working tree cannot replace committed instructions.
    std::fs::write(archived.join("skill.spec.json"), "[]")?;
    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "mined-tests",
        "--deps",
        "off",
        "--pack",
        "500",
        "--contract-id",
        "source-pattern",
        "--no-track",
    ]);
    fixture.assert_success(&output, "ignore uncommitted archive corruption");
    assert!(
        output.json()["data"]["content"]
            .as_str()
            .unwrap()
            .contains("cargo test --workspace")
    );
    Ok(())
}

#[test]
fn test_index_rejects_malformed_or_mismatched_sidecars() -> Result<()> {
    let mut fixture = E2EFixture::new("index_invalid_sidecars");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let (package, spec, mut evidence) = canonical_package(&fixture)?;
    let run = |fixture: &mut E2EFixture| {
        let output = fixture.run_ms(&["--robot", "index", package.to_str().unwrap()]);
        let result = output.json();
        assert_eq!(result["status"], "partial", "{result}");
        assert_eq!(result["indexed"], 0, "{result}");
        assert!(
            !fixture
                .ms_root
                .join("archive/skills/by-id/mined-tests/skill.spec.json")
                .exists(),
            "invalid artifacts must not enter the archive"
        );
        result
    };

    std::fs::write(package.join("skill.spec.json"), "[]")?;
    assert!(run(&mut fixture).to_string().contains("skill.spec.json"));

    let mut stale = spec.clone();
    stale.sections[0].blocks[0].content = "a different command".to_string();
    std::fs::write(
        package.join("skill.spec.json"),
        serde_json::to_string_pretty(&stale)?,
    )?;
    assert!(
        run(&mut fixture)
            .to_string()
            .contains("does not compile to SKILL.md")
    );

    std::fs::write(
        package.join("skill.spec.json"),
        serde_json::to_string_pretty(&spec)?,
    )?;
    evidence.rules.get_mut("source-pattern-42").unwrap()[0].snippet_hash = "tampered".to_string();
    std::fs::write(
        package.join("evidence.json"),
        serde_json::to_string_pretty(&evidence)?,
    )?;
    assert!(
        run(&mut fixture)
            .to_string()
            .contains("excerpt hash mismatch")
    );

    let refs = evidence.rules.remove("source-pattern-42").unwrap();
    evidence.rules.insert("missing-block".to_string(), refs);
    std::fs::write(
        package.join("evidence.json"),
        serde_json::to_string_pretty(&evidence)?,
    )?;
    assert!(run(&mut fixture).to_string().contains("missing spec block"));
    Ok(())
}

#[test]
fn test_index_versions_companions_and_refreshes_asset_only_changes() -> Result<()> {
    use ms::core::assets::AssetSnapshot;
    use ms::core::skill::SkillAssets;
    use ms::storage::{Database, GitArchive};

    let mut fixture = E2EFixture::new("index_companion_snapshots");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let package = fixture.root.join("companion-package");
    for directory in ["scripts/nested", "references", "tests", "assets/templates"] {
        std::fs::create_dir_all(package.join(directory))?;
    }
    std::fs::write(
        package.join("SKILL.md"),
        "---\nid: companion-package\nname: Companion Package\ndescription: Portable scripts and reference documents\n---\n\n# Companion Package\n\nUse the included companion files.\n",
    )?;
    std::fs::write(package.join("scripts/nested/check.sh"), "echo original\n")?;
    std::fs::write(
        package.join("references/guide.md"),
        "# Operational guide\n\nKeep exact instructions.\n",
    )?;
    std::fs::write(package.join("tests/smoke.yaml"), "command: echo ok\n")?;
    std::fs::write(package.join("assets/templates/binary.dat"), [0, 255, 1, 13])?;

    let index = |fixture: &mut E2EFixture| {
        let output = fixture.run_ms(&["--robot", "index", package.to_str().unwrap()]);
        fixture.assert_success(&output, "index companion package");
        assert_eq!(output.json()["status"], "ok", "{}", output.json());
    };
    let db_path = fixture.ms_root.join("ms.db");
    let record = || -> Result<ms::storage::SkillRecord> {
        Ok(Database::open(&db_path)?
            .get_skill("companion-package")?
            .expect("indexed package"))
    };
    index(&mut fixture);
    let initial = record()?;
    let initial_metadata: SkillAssets = serde_json::from_str(&initial.assets_json)?;
    assert_eq!(initial_metadata.files.len(), 4);
    assert_eq!(initial_metadata.scripts.len(), 1);
    assert_eq!(initial_metadata.references.len(), 1);
    assert_eq!(initial_metadata.tests.len(), 1);
    assert!(
        initial_metadata
            .files
            .iter()
            .all(|file| file.content.is_none())
    );
    let archive = GitArchive::open(fixture.ms_root.join("archive"))?;
    let initial_snapshot = archive.read_committed_assets("companion-package")?.unwrap();
    assert_eq!(initial_snapshot.files.len(), 4);
    let initial_commit = archive.repo().head()?.target();
    index(&mut fixture);
    assert_eq!(
        archive.repo().head()?.target(),
        initial_commit,
        "unchanged companions should not create archive commits"
    );

    // A change outside SKILL.md must not be skipped by the canonical-spec hash.
    std::fs::write(package.join("scripts/nested/check.sh"), "echo refreshed\n")?;
    index(&mut fixture);
    let refreshed = record()?;
    assert_eq!(refreshed.content_hash, initial.content_hash);
    assert_ne!(refreshed.assets_json, initial.assets_json);
    assert_ne!(archive.repo().head()?.target(), initial_commit);
    let snapshot = archive.read_committed_assets("companion-package")?.unwrap();
    assert_eq!(
        snapshot
            .files
            .iter()
            .find(|file| file.path == std::path::Path::new("scripts/nested/check.sh"))
            .unwrap()
            .content
            .as_deref(),
        Some("echo refreshed\n"),
    );

    // An empty new snapshot retires all old companions without deleting source files.
    for directory in ["scripts", "references", "tests", "assets"] {
        std::fs::rename(
            package.join(directory),
            fixture.root.join(format!("retired-{directory}")),
        )?;
    }
    index(&mut fixture);
    assert_eq!(
        archive.read_committed_assets("companion-package")?,
        Some(AssetSnapshot::default())
    );
    let metadata: SkillAssets = serde_json::from_str(&record()?.assets_json)?;
    assert!(metadata.files.is_empty());
    assert!(
        metadata.scripts.is_empty() && metadata.references.is_empty() && metadata.tests.is_empty()
    );
    assert_eq!(record()?.content_hash, initial.content_hash);
    Ok(())
}

#[cfg(unix)]
#[test]
fn test_index_rejects_escaping_companions_before_changing_committed_package() -> Result<()> {
    use ms::storage::GitArchive;
    use std::os::unix::fs::symlink;

    let mut fixture = E2EFixture::new("index_companion_escape");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let package = fixture.root.join("safe-package");
    std::fs::create_dir_all(package.join("scripts"))?;
    std::fs::write(
        package.join("SKILL.md"),
        "---\nid: safe-package\nname: Safe Package\ndescription: A package that must remain intact\n---\n\n# Safe Package\n\nOriginal instructions.\n",
    )?;
    std::fs::write(package.join("scripts/safe.sh"), "echo safe\n")?;
    let output = fixture.run_ms(&["--robot", "index", package.to_str().unwrap()]);
    fixture.assert_success(&output, "index valid package");
    assert_eq!(output.json()["status"], "ok");
    let archive = GitArchive::open(fixture.ms_root.join("archive"))?;
    let before = archive.read_committed_assets("safe-package")?;
    let commit = archive.repo().head()?.target();

    let outside = fixture.root.join("private.txt");
    std::fs::write(&outside, "must not be captured")?;
    symlink(&outside, package.join("scripts/escape.txt"))?;
    let output = fixture.run_ms(&["--robot", "index", package.to_str().unwrap()]);
    assert_eq!(output.json()["status"], "partial");
    assert_eq!(output.json()["indexed"], 0);
    assert!(
        output.json()["errors"]
            .to_string()
            .contains("outside its package")
    );
    assert_eq!(archive.repo().head()?.target(), commit);
    assert_eq!(archive.read_committed_assets("safe-package")?, before);
    Ok(())
}

#[test]
fn validate_repairs_canonical_sources_and_their_indexed_package() -> Result<()> {
    let mut fixture = E2EFixture::new("validate_repair_canonical");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let (source, mut spec, evidence) = canonical_package(&fixture)?;
    let package = fixture.skills_dirs["project"].join("mined-tests");
    std::fs::rename(&source, &package)?;
    std::fs::write(package.join("spec.lens.json"), "{}")?;
    spec.metadata.description.clear();
    std::fs::write(
        package.join("skill.spec.json"),
        serde_json::to_string_pretty(&spec)?,
    )?;
    std::fs::write(
        package.join("SKILL.md"),
        ms::core::spec_lens::compile_markdown(&spec),
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index source before repair");
    let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
    let previous_embedding = db.get_embedding("mined-tests")?.expect("fixture embedding");
    db.update_skill_quality("mined-tests", 0.875)?;
    drop(db);

    let output = fixture.run_ms(&["--robot", "validate", "--all", "--fix"]);
    fixture.assert_success(&output, "repair indexed canonical sources");
    let report = output.json();
    let item = report["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["skill"] == "mined-tests")
        .expect("canonical package report");
    assert_eq!(item["roundtrip_ok"], true);
    assert_eq!(item["fixes_applied"], 1);
    assert!(
        !item["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["field"] == "description")
    );
    spec.metadata.description = "TODO: Add description for Mined Tests".into();
    let archive = fixture.ms_root.join("archive/skills/by-id/mined-tests");
    for dir in [&package, &archive] {
        let repaired: ms::core::SkillSpec =
            serde_json::from_slice(&std::fs::read(dir.join("skill.spec.json"))?)?;
        assert_eq!(
            serde_json::to_value(&repaired)?,
            serde_json::to_value(&spec)?
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("SKILL.md"))?,
            ms::core::spec_lens::compile_markdown(&spec)
        );
        let stored: ms::core::SkillEvidenceIndex =
            serde_json::from_slice(&std::fs::read(dir.join("evidence.json"))?)?;
        assert_eq!(
            serde_json::to_value(stored)?,
            serde_json::to_value(&evidence)?
        );
    }
    let source_map: ms::core::skill::SpecLensMapping =
        serde_json::from_slice(&std::fs::read(package.join("spec.lens.json"))?)?;
    let block = &source_map.blocks[0];
    let markdown = std::fs::read_to_string(package.join("SKILL.md"))?;
    assert_eq!(block.block_id, "source-pattern-42");
    assert_eq!(
        &markdown[block.byte_range.0 as usize..block.byte_range.1 as usize],
        "cargo test --workspace"
    );
    let db = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    let updated = db.get_skill("mined-tests")?.expect("active skill");
    assert_eq!(updated.description, spec.metadata.description);
    assert_eq!(updated.quality_score, 0.875);
    assert_eq!(
        db.get_evidence("mined-tests")?.rules["source-pattern-42"].len(),
        1
    );
    assert_ne!(
        db.get_embedding("mined-tests")?.unwrap().content_hash,
        previous_embedding.content_hash
    );
    drop(db);
    let search = fixture.run_ms(&["--robot", "search", "TODO", "--search-type", "bm25"]);
    fixture.assert_success(&search, "find the repaired text without reindexing");
    assert_eq!(search.json()["results"][0]["id"], "mined-tests");
    let output = fixture.run_ms(&["--robot", "validate", "mined-tests", "--fix"]);
    fixture.assert_success(&output, "repeat a completed repair by ID");
    assert_eq!(output.json()["fixes_applied"].as_u64().unwrap_or(0), 0);
    Ok(())
}

#[test]
fn validate_rejects_bad_sidecars_before_single_or_bulk_repair() -> Result<()> {
    let mut fixture = E2EFixture::new("validate_rejects_invalid_sidecars");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let (source, spec, mut evidence) = canonical_package(&fixture)?;
    let package = fixture.skills_dirs["project"].join("mined-tests");
    std::fs::rename(&source, &package)?;
    let path = package.to_str().unwrap();
    let original = std::fs::read(package.join("SKILL.md"))?;
    evidence.rules.get_mut("source-pattern-42").unwrap()[0].snippet_hash = "bad".into();
    std::fs::write(
        package.join("evidence.json"),
        serde_json::to_vec(&evidence)?,
    )?;
    let spec_path = package.join("skill.spec.json");
    for selector in [path, spec_path.to_str().unwrap(), "--all"] {
        let output = fixture.run_ms(&["--robot", "validate", selector, "--fix"]);
        assert!(!output.success, "{}", output.stdout);
        assert!(output.json().to_string().contains("excerpt hash mismatch"));
        assert_eq!(std::fs::read(package.join("SKILL.md"))?, original);
    }
    std::fs::write(package.join("SKILL.md"), "stale rendering")?;
    let output = fixture.run_ms(&["--robot", "validate", path]);
    assert!(!output.success);
    assert!(
        output
            .json()
            .to_string()
            .contains("does not compile to SKILL.md")
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(
            package.join("skill.spec.json")
        )?)?,
        serde_json::to_value(&spec)?
    );
    Ok(())
}
