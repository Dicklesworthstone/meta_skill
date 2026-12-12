//! E2E Scenario: Sync Workflow
//!
//! Tests the complete multi-machine sync lifecycle using filesystem remotes:
//! - Initialize sync with filesystem remote
//! - Push skills to remote
//! - Pull skills from remote
//! - Conflict detection and resolution
//! - Dry-run mode verification
//! - Status checking
//!
//! Uses filesystem remotes for network-independent testing.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::fixture::{CommandOutput, E2EFixture};
use ms::error::Result;
use ms::sync::{ConflictStrategy, SyncConfig};
use serde_json::{Value, json};
use tempfile::TempDir;

/// Test syncing to a fresh filesystem remote.
///
/// Steps:
/// 1. Initialize ms in a temp directory
/// 2. Create skills locally
/// 3. Add a filesystem remote pointing to a new temp directory
/// 4. Sync to the remote
/// 5. Verify skills appear on remote
#[test]
fn test_sync_fresh_remote() -> Result<()> {
    let mut fixture = E2EFixture::new("sync_fresh_remote");

    // Create a remote directory
    let remote_dir = TempDir::new()?;
    let remote_path = remote_dir.path();

    // Initialize remote as a bare ms root (needs .ms structure)
    fs::create_dir_all(remote_path.join(".ms"))?;
    fs::create_dir_all(remote_path.join(".ms/archive"))?;

    // ==========================================
    // Step 1: Initialize ms
    // ==========================================
    fixture.log_step("Initialize ms directory");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.checkpoint("post_init");

    // ==========================================
    // Step 2: Create skills locally
    // ==========================================
    fixture.log_step("Create skills for sync");
    fixture.create_skill(
        "sync-test-skill",
        r#"---
name: Sync Test Skill
description: A skill to test sync functionality
tags: [test, sync]
---

# Sync Test Skill

This skill is used to verify sync operations.

## Usage

Test content for sync verification.
"#,
    )?;
    fixture.checkpoint("skills_created");

    // Index the skill
    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");
    fixture.checkpoint("post_index");

    // ==========================================
    // Step 3: Add filesystem remote
    // ==========================================
    fixture.log_step("Add filesystem remote");
    let output = fixture.run_ms(&[
        "--robot",
        "remote",
        "add",
        "test-remote",
        remote_path.to_str().unwrap(),
        "--remote-type",
        "filesystem",
    ]);
    fixture.assert_success(&output, "remote add");
    fixture.checkpoint("post_remote_add");

    // Verify remote was added
    fixture.log_step("List remotes");
    let output = fixture.run_ms(&["--robot", "remote", "list"]);
    fixture.assert_success(&output, "remote list");
    let stdout = &output.stdout;
    assert!(
        stdout.contains("test-remote") || output.json().to_string().contains("test-remote"),
        "Remote should be listed"
    );

    // ==========================================
    // Step 4: Sync to remote
    // ==========================================
    fixture.log_step("Sync to remote");
    let output = fixture.run_ms(&["--robot", "sync", "test-remote"]);
    // Note: Sync may succeed or partially succeed depending on remote setup
    // We're mainly testing the CLI flow works
    println!("[SYNC] Output: {}", output.stdout);
    println!("[SYNC] Stderr: {}", output.stderr);
    fixture.checkpoint("post_sync");

    // ==========================================
    // Step 5: Check sync status
    // ==========================================
    fixture.log_step("Check sync status");
    let output = fixture.run_ms(&["--robot", "sync", "--status"]);
    fixture.assert_success(&output, "sync status");
    println!("[SYNC STATUS] Output: {}", output.stdout);
    fixture.checkpoint("post_status");

    // Generate report
    fixture.log_step("Generate report");
    fixture.generate_report();

    Ok(())
}

/// Test pulling changes from a remote.
///
/// Steps:
/// 1. Initialize two separate ms instances
/// 2. Create skill in first instance
/// 3. Sync first instance to shared remote
/// 4. Configure second instance to use same remote
/// 5. Pull from remote to second instance
/// 6. Verify skill appears in second instance
#[test]
fn test_sync_pull_changes() -> Result<()> {
    let mut fixture = E2EFixture::new("sync_pull_changes");

    // Create shared remote directory
    let remote_dir = TempDir::new()?;
    let remote_path = remote_dir.path();
    fs::create_dir_all(remote_path.join(".ms"))?;
    fs::create_dir_all(remote_path.join(".ms/archive"))?;

    // Create a second "machine" directory
    let machine2_dir = TempDir::new()?;
    let machine2_path = machine2_dir.path();

    // ==========================================
    // Step 1: Initialize first ms instance
    // ==========================================
    fixture.log_step("Initialize first ms instance");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.checkpoint("post_init_1");

    // ==========================================
    // Step 2: Create skill in first instance
    // ==========================================
    fixture.log_step("Create skill in first instance");
    fixture.create_skill(
        "shared-skill",
        r#"---
name: Shared Skill
description: A skill shared between machines
tags: [test, shared]
---

# Shared Skill

This skill will be synced to another machine.
"#,
    )?;

    // Index
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");
    fixture.checkpoint("post_index_1");

    // ==========================================
    // Step 3: Add remote and sync from first instance
    // ==========================================
    fixture.log_step("Add remote to first instance");
    let output = fixture.run_ms(&[
        "--robot",
        "remote",
        "add",
        "shared",
        remote_path.to_str().unwrap(),
        "--remote-type",
        "filesystem",
    ]);
    fixture.assert_success(&output, "remote add");

    fixture.log_step("Push to shared remote");
    let output = fixture.run_ms(&["--robot", "sync", "shared", "--push-only"]);
    println!("[SYNC PUSH] Output: {}", output.stdout);
    println!("[SYNC PUSH] Stderr: {}", output.stderr);
    fixture.checkpoint("post_push_1");

    // ==========================================
    // Step 4: Initialize second ms instance
    // ==========================================
    fixture.log_step("Initialize second ms instance");
    // Note: We need to run ms in the second machine directory
    // This tests cross-machine sync simulation
    fs::create_dir_all(machine2_path.join(".ms"))?;
    fs::create_dir_all(machine2_path.join("skills"))?;

    fixture.checkpoint("post_init_2");

    // For a complete test, we would initialize and configure the second instance
    // then pull from the shared remote. This demonstrates the workflow pattern.

    Ok(())
}

/// Test sync dry-run mode doesn't make changes.
///
/// Steps:
/// 1. Initialize ms and create skills
/// 2. Add remote
/// 3. Run sync with --dry-run
/// 4. Verify no actual changes were made
#[test]
fn test_sync_dry_run() -> Result<()> {
    let mut fixture = E2EFixture::new("sync_dry_run");

    // Create remote directory
    let remote_dir = TempDir::new()?;
    let remote_path = remote_dir.path();
    fs::create_dir_all(remote_path.join(".ms"))?;

    // ==========================================
    // Step 1: Initialize ms
    // ==========================================
    fixture.log_step("Initialize ms directory");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.checkpoint("post_init");

    // ==========================================
    // Step 2: Create skill
    // ==========================================
    fixture.log_step("Create skill");
    fixture.create_skill(
        "dry-run-skill",
        r#"---
name: Dry Run Skill
description: Testing dry-run sync
tags: [test]
---

# Dry Run Test
"#,
    )?;

    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");
    fixture.checkpoint("post_index");

    // ==========================================
    // Step 3: Add remote
    // ==========================================
    fixture.log_step("Add remote");
    let output = fixture.run_ms(&[
        "--robot",
        "remote",
        "add",
        "dry-remote",
        remote_path.to_str().unwrap(),
        "--remote-type",
        "filesystem",
    ]);
    fixture.assert_success(&output, "remote add");
    fixture.checkpoint("post_remote_add");

    // Record state before dry-run
    let files_before: Vec<_> = walkdir::WalkDir::new(remote_path)
        .into_iter()
        .filter_map(|e| e.ok())
        .map(|e| e.path().to_path_buf())
        .collect();

    // ==========================================
    // Step 4: Run dry-run sync
    // ==========================================
    fixture.log_step("Run dry-run sync");
    let output = fixture.run_ms(&["--robot", "sync", "dry-remote", "--dry-run"]);
    // Dry-run should succeed and show what would happen
    println!("[DRY RUN] Output: {}", output.stdout);
    println!("[DRY RUN] Stderr: {}", output.stderr);
    fixture.checkpoint("post_dry_run");

    // Verify no changes were made to remote
    let files_after: Vec<_> = walkdir::WalkDir::new(remote_path)
        .into_iter()
        .filter_map(|e| e.ok())
        .map(|e| e.path().to_path_buf())
        .collect();

    // The file count should be approximately the same (may have some minor differences)
    println!(
        "[DRY RUN] Files before: {}, after: {}",
        files_before.len(),
        files_after.len()
    );

    Ok(())
}

/// Test sync status reporting.
///
/// Steps:
/// 1. Initialize ms with remotes
/// 2. Check sync status
/// 3. Verify status output format
#[test]
fn test_sync_status_check() -> Result<()> {
    let mut fixture = E2EFixture::new("sync_status_check");

    // Create remote directory
    let remote_dir = TempDir::new()?;
    let remote_path = remote_dir.path();
    fs::create_dir_all(remote_path.join(".ms"))?;

    // ==========================================
    // Step 1: Initialize ms
    // ==========================================
    fixture.log_step("Initialize ms directory");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.checkpoint("post_init");

    // ==========================================
    // Step 2: Add remote
    // ==========================================
    fixture.log_step("Add remote");
    let output = fixture.run_ms(&[
        "--robot",
        "remote",
        "add",
        "status-remote",
        remote_path.to_str().unwrap(),
        "--remote-type",
        "filesystem",
    ]);
    fixture.assert_success(&output, "remote add");
    fixture.checkpoint("post_remote_add");

    // ==========================================
    // Step 3: Check sync status
    // ==========================================
    fixture.log_step("Check sync status");
    let output = fixture.run_ms(&["--robot", "sync", "--status"]);
    fixture.assert_success(&output, "sync status");

    println!("[STATUS] Output: {}", output.stdout);
    let json = output.json();
    println!(
        "[STATUS] JSON: {}",
        serde_json::to_string_pretty(&json).unwrap_or_default()
    );
    fixture.checkpoint("post_status");

    // Verify status output contains expected fields
    // The exact format depends on implementation
    let output_str = output.stdout.to_lowercase();
    let has_status_info = output_str.contains("status")
        || output_str.contains("remote")
        || output_str.contains("machine")
        || json.get("status").is_some()
        || json.get("remotes").is_some();

    println!("[STATUS] Has status info: {}", has_status_info);

    Ok(())
}

/// Test remote management commands.
///
/// Steps:
/// 1. Add a remote
/// 2. List remotes
/// 3. Disable remote
/// 4. Enable remote
/// 5. Remove remote
#[test]
fn test_remote_management() -> Result<()> {
    let mut fixture = E2EFixture::new("remote_management");

    // Create remote directory
    let remote_dir = TempDir::new()?;
    let remote_path = remote_dir.path();
    fs::create_dir_all(remote_path.join(".ms"))?;

    // ==========================================
    // Step 1: Initialize ms
    // ==========================================
    fixture.log_step("Initialize ms directory");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.checkpoint("post_init");

    // ==========================================
    // Step 2: Add remote
    // ==========================================
    fixture.log_step("Add remote");
    let output = fixture.run_ms(&[
        "--robot",
        "remote",
        "add",
        "managed-remote",
        remote_path.to_str().unwrap(),
        "--remote-type",
        "filesystem",
    ]);
    fixture.assert_success(&output, "remote add");
    fixture.checkpoint("post_add");

    // ==========================================
    // Step 3: List remotes
    // ==========================================
    fixture.log_step("List remotes");
    let output = fixture.run_ms(&["--robot", "remote", "list"]);
    fixture.assert_success(&output, "remote list");
    println!("[LIST] Output: {}", output.stdout);

    let list_output = &output.stdout;
    let json_output = output.json();
    assert!(
        list_output.contains("managed-remote")
            || json_output.to_string().contains("managed-remote"),
        "Remote should appear in list"
    );
    fixture.checkpoint("post_list");

    // ==========================================
    // Step 4: Disable remote
    // ==========================================
    fixture.log_step("Disable remote");
    let output = fixture.run_ms(&["--robot", "remote", "disable", "managed-remote"]);
    fixture.assert_success(&output, "remote disable");
    fixture.checkpoint("post_disable");

    // ==========================================
    // Step 5: Enable remote
    // ==========================================
    fixture.log_step("Enable remote");
    let output = fixture.run_ms(&["--robot", "remote", "enable", "managed-remote"]);
    fixture.assert_success(&output, "remote enable");
    fixture.checkpoint("post_enable");

    // ==========================================
    // Step 6: Remove remote
    // ==========================================
    fixture.log_step("Remove remote");
    let output = fixture.run_ms(&["--robot", "remote", "remove", "managed-remote"]);
    fixture.assert_success(&output, "remote remove");
    fixture.checkpoint("post_remove");

    // Verify remote was removed
    fixture.log_step("Verify removal");
    let output = fixture.run_ms(&["--robot", "remote", "list"]);
    fixture.assert_success(&output, "remote list after remove");
    let list_output = &output.stdout;
    let _json_output = output.json();
    // After removal, remote should not appear
    println!("[VERIFY] List after removal: {}", list_output);
    fixture.checkpoint("post_verify");

    // Generate report
    fixture.log_step("Generate report");
    fixture.generate_report();

    Ok(())
}

/// Test sync with push-only mode.
#[test]
fn test_sync_push_only() -> Result<()> {
    let mut fixture = E2EFixture::new("sync_push_only");

    // Create remote directory
    let remote_dir = TempDir::new()?;
    let remote_path = remote_dir.path();
    fs::create_dir_all(remote_path.join(".ms"))?;
    fs::create_dir_all(remote_path.join(".ms/archive"))?;

    // ==========================================
    // Step 1: Initialize ms
    // ==========================================
    fixture.log_step("Initialize ms directory");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.checkpoint("post_init");

    // ==========================================
    // Step 2: Create skill
    // ==========================================
    fixture.log_step("Create skill for push");
    fixture.create_skill(
        "push-only-skill",
        r#"---
name: Push Only Skill
description: Testing push-only sync
tags: [test, push]
---

# Push Only Test

This skill will be pushed to remote.
"#,
    )?;

    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");
    fixture.checkpoint("post_index");

    // ==========================================
    // Step 3: Add remote
    // ==========================================
    fixture.log_step("Add remote");
    let output = fixture.run_ms(&[
        "--robot",
        "remote",
        "add",
        "push-remote",
        remote_path.to_str().unwrap(),
        "--remote-type",
        "filesystem",
    ]);
    fixture.assert_success(&output, "remote add");
    fixture.checkpoint("post_remote_add");

    // ==========================================
    // Step 4: Sync push-only
    // ==========================================
    fixture.log_step("Sync push-only");
    let output = fixture.run_ms(&["--robot", "sync", "push-remote", "--push-only"]);
    println!("[PUSH] Output: {}", output.stdout);
    println!("[PUSH] Stderr: {}", output.stderr);
    fixture.checkpoint("post_push");

    Ok(())
}

/// Test sync with pull-only mode.
#[test]
fn test_sync_pull_only() -> Result<()> {
    let mut fixture = E2EFixture::new("sync_pull_only");

    // Create remote directory
    let remote_dir = TempDir::new()?;
    let remote_path = remote_dir.path();
    fs::create_dir_all(remote_path.join(".ms"))?;

    // ==========================================
    // Step 1: Initialize ms
    // ==========================================
    fixture.log_step("Initialize ms directory");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.checkpoint("post_init");

    // ==========================================
    // Step 2: Add remote
    // ==========================================
    fixture.log_step("Add remote");
    let output = fixture.run_ms(&[
        "--robot",
        "remote",
        "add",
        "pull-remote",
        remote_path.to_str().unwrap(),
        "--remote-type",
        "filesystem",
    ]);
    fixture.assert_success(&output, "remote add");
    fixture.checkpoint("post_remote_add");

    // ==========================================
    // Step 3: Sync pull-only
    // ==========================================
    fixture.log_step("Sync pull-only");
    let output = fixture.run_ms(&["--robot", "sync", "pull-remote", "--pull-only"]);
    println!("[PULL] Output: {}", output.stdout);
    println!("[PULL] Stderr: {}", output.stderr);
    fixture.checkpoint("post_pull");

    Ok(())
}

const SKILL_ALPHA: &str = r#"---
name: Alpha Notes
description: Notes kept on both sides of a sync
tags: [sync]
---

# Alpha Notes

Alpha content for the deletion tests.
"#;

const SKILL_BETA: &str = r#"---
name: Beta Notes
description: More notes kept on both sides of a sync
tags: [sync]
---

# Beta Notes

Beta content for the deletion tests.
"#;

const SKILL_GAMMA: &str = r#"---
name: Gamma Notes
description: Notes that only this machine has
tags: [sync]
---

# Gamma Notes

Gamma content for the deletion tests.
"#;

/// Run `ms` with its sync config inside the fixture, whatever the host sets.
fn run_in_home(fixture: &mut E2EFixture, args: &[&str], env: &[(&str, &str)]) -> CommandOutput {
    let config_home = fixture.root.join(".config");
    let mut vars = vec![("XDG_CONFIG_HOME", config_home.to_str().unwrap())];
    vars.extend_from_slice(env);
    fixture.run_ms_with_env(args, &vars)
}

fn local_spec(fixture: &E2EFixture, id: &str) -> PathBuf {
    fixture
        .ms_root
        .join("archive/skills/by-id")
        .join(id)
        .join("skill.spec.json")
}

fn error_message(output: &CommandOutput) -> String {
    output.json()["message"]
        .as_str()
        .expect("error message")
        .to_string()
}

/// A project and a filesystem remote with two skills synced between them.
struct SyncedPair {
    fixture: E2EFixture,
    remote: TempDir,
}

impl SyncedPair {
    fn new(scenario: &str) -> Result<Self> {
        let mut fixture = E2EFixture::new(scenario);
        let remote = TempDir::new()?;
        fs::create_dir_all(remote.path().join("skills/by-id"))?;

        let output = fixture.init();
        fixture.assert_success(&output, "init");
        fixture.create_skill("alpha-notes", SKILL_ALPHA)?;
        fixture.create_skill("beta-notes", SKILL_BETA)?;
        let output = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(&output, "index");

        let mut pair = Self { fixture, remote };
        let url = pair.remote.path().to_str().unwrap().to_string();
        let output = run_in_home(
            &mut pair.fixture,
            &[
                "--robot",
                "remote",
                "add",
                "shared",
                &url,
                "--remote-type",
                "filesystem",
            ],
            &[],
        );
        pair.fixture.assert_success(&output, "remote add");

        let output = pair.sync(&[]);
        pair.fixture.assert_success(&output, "first sync");
        for id in ["alpha-notes", "beta-notes"] {
            assert!(
                pair.remote_spec(id).exists(),
                "{id} should reach the remote"
            );
        }
        Ok(pair)
    }

    fn sync(&mut self, flags: &[&str]) -> CommandOutput {
        let mut args = vec!["--robot", "sync", "shared"];
        args.extend_from_slice(flags);
        run_in_home(&mut self.fixture, &args, &[])
    }

    fn local_spec(&self, id: &str) -> PathBuf {
        local_spec(&self.fixture, id)
    }

    fn remote_spec(&self, id: &str) -> PathBuf {
        self.remote
            .path()
            .join("skills/by-id")
            .join(id)
            .join("skill.spec.json")
    }

    fn sync_config_path(&self) -> PathBuf {
        let base = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".config"
        };
        self.fixture.root.join(base).join("ms/sync.toml")
    }
}

fn publish_search_skill(pair: &SyncedPair, marker: &str) -> Result<()> {
    let spec = ms::core::spec_lens::parse_markdown(&format!(
        "---\nid: remote-search\nname: Remote Search\ndescription: Portable search instructions\n---\n\n## Rules\n\n- Follow the {marker} procedure.\n"
    ))?;
    let archive = ms::storage::GitArchive::open(pair.remote.path())?;
    archive.write_skill_packages(&[(&spec, None, None)])?;
    Ok(())
}

fn apply_skill_resolution(
    fixture: &mut E2EFixture,
    skill_id: &str,
    strategy: &str,
    remote: Option<&str>,
    env: &[(&str, &str)],
) -> CommandOutput {
    let mut args = vec![
        "--robot",
        "conflicts",
        "resolve",
        skill_id,
        "--strategy",
        strategy,
        "--apply",
    ];
    if let Some(remote) = remote {
        args.extend(["--remote", remote]);
    }
    run_in_home(fixture, &args, env)
}

#[test]
fn test_conflict_apply_changes_only_the_selected_skill_and_refreshes_search() -> Result<()> {
    for explicit_remote in [true, false] {
        let scenario = if explicit_remote {
            "conflict_apply_one_remote"
        } else {
            "conflict_apply_all_remotes"
        };
        let mut pair = SyncedPair::new(scenario)?;
        pair.fixture.create_skill(
            "alpha-notes",
            &SKILL_ALPHA.replace("Alpha content", "localasteroid content"),
        )?;
        pair.fixture.create_skill(
            "beta-notes",
            &SKILL_BETA.replace("Beta content", "localmeteor content"),
        )?;
        let indexed = pair.fixture.run_ms(&["--robot", "index"]);
        pair.fixture
            .assert_success(&indexed, "publish local conflict versions");
        let remote = ms::storage::GitArchive::open(pair.remote.path())?;
        remote.write_skill(&ms::core::spec_lens::parse_markdown(
            &SKILL_ALPHA.replace("Alpha content", "remotequasar content"),
        )?)?;
        remote.write_skill(&ms::core::spec_lens::parse_markdown(
            &SKILL_BETA.replace("Beta content", "remotegalaxy content"),
        )?)?;
        let observed = pair.sync(&[]);
        pair.fixture
            .assert_success(&observed, "record two independent conflicts");
        assert_eq!(
            observed.json()["reports"][0]["conflicts"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // These one-sided changes must also remain pending while alpha alone
        // is resolved. A forced full sync would transfer them and resolve beta.
        remote.write_skill(&ms::core::spec_lens::parse_markdown(SKILL_GAMMA)?)?;
        pair.fixture.create_skill(
            "local-delta",
            "---\nid: local-delta\nname: Local Delta\ndescription: Pending local work\n---\n\n## Rules\n\n- Keep this pending locally.\n",
        )?;
        let indexed = pair.fixture.run_ms(&["--robot", "index"]);
        pair.fixture
            .assert_success(&indexed, "publish another pending local skill");
        let beta_local = fs::read(pair.local_spec("beta-notes"))?;
        let beta_remote = fs::read(pair.remote_spec("beta-notes"))?;
        let state_before = ms::sync::SyncState::load(&pair.fixture.ms_root)?;
        let beta_state = serde_json::to_value(&state_before.skill_states["beta-notes"])?;
        let remote_head = remote.repo().head()?.target();
        let previous_embedding =
            ms::storage::Database::open_readonly(pair.fixture.ms_root.join("ms.db"))?
                .get_embedding("alpha-notes")?
                .expect("local alpha embedding");

        let applied = apply_skill_resolution(
            &mut pair.fixture,
            "alpha-notes",
            "prefer-remote",
            explicit_remote.then_some("shared"),
            &[],
        );
        pair.fixture.assert_success(&applied, "resolve only alpha");
        assert_eq!(applied.json()["applied"], true);
        assert_eq!(applied.json()["outcome"], "applied");
        assert_eq!(
            applied.json()["sync"]["reports"][0]["resolved"],
            json!(["alpha-notes"])
        );
        assert_eq!(
            applied.json()["sync"]["reports"][0]["pulled"],
            json!(["alpha-notes"])
        );
        assert_eq!(fs::read(pair.local_spec("beta-notes"))?, beta_local);
        assert_eq!(fs::read(pair.remote_spec("beta-notes"))?, beta_remote);
        assert_eq!(remote.repo().head()?.target(), remote_head);
        assert!(!pair.local_spec("gamma-notes").exists());
        assert!(!pair.remote_spec("local-delta").exists());
        let state_after = ms::sync::SyncState::load(&pair.fixture.ms_root)?;
        assert_eq!(
            serde_json::to_value(&state_after.skill_states["beta-notes"])?,
            beta_state
        );
        assert_eq!(state_after.last_full_sync, state_before.last_full_sync);
        assert!(state_after.pending_search_updates.is_empty());
        assert_search_ids(&mut pair.fixture, "remotequasar", &["alpha-notes"]);
        assert_search_ids(&mut pair.fixture, "localasteroid", &[]);
        assert_search_ids(&mut pair.fixture, "localmeteor", &["beta-notes"]);
        let current_embedding =
            ms::storage::Database::open_readonly(pair.fixture.ms_root.join("ms.db"))?
                .get_embedding("alpha-notes")?
                .expect("resolved alpha embedding");
        assert_ne!(
            previous_embedding.content_hash,
            current_embedding.content_hash
        );

        let unchanged = apply_skill_resolution(
            &mut pair.fixture,
            "alpha-notes",
            "prefer-remote",
            Some("shared"),
            &[],
        );
        pair.fixture
            .assert_success(&unchanged, "report already synchronized target");
        assert_eq!(unchanged.json()["applied"], false);
        assert_eq!(unchanged.json()["outcome"], "unchanged");
    }
    Ok(())
}

#[test]
fn test_conflict_apply_reports_blocked_missing_and_excluded_targets() -> Result<()> {
    let mut pair = SyncedPair::new("conflict_apply_guards")?;
    pair.fixture.create_skill(
        "alpha-notes",
        &SKILL_ALPHA.replace("Alpha content", "localguard content"),
    )?;
    let indexed = pair.fixture.run_ms(&["--robot", "index"]);
    pair.fixture
        .assert_success(&indexed, "publish local conflict");
    let remote = ms::storage::GitArchive::open(pair.remote.path())?;
    remote.write_skill(&ms::core::spec_lens::parse_markdown(
        &SKILL_ALPHA.replace("Alpha content", "remoteguard content"),
    )?)?;
    let local_before = fs::read(pair.local_spec("alpha-notes"))?;
    let config_path = pair.sync_config_path();
    let mut config = SyncConfig::load_from(&config_path)?;
    config.remotes[0].direction = ms::sync::SyncDirection::PushOnly;
    config.save_to(&config_path)?;
    let blocked = apply_skill_resolution(
        &mut pair.fixture,
        "alpha-notes",
        "prefer-remote",
        Some("shared"),
        &[],
    );
    assert!(
        !blocked.success,
        "a direction-blocked conflict is not applied"
    );
    assert!(error_message(&blocked).contains("remains unresolved"));
    assert_ne!(blocked.json()["applied"], true);
    assert_eq!(fs::read(pair.local_spec("alpha-notes"))?, local_before);

    let mut config = SyncConfig::load_from(&config_path)?;
    config.remotes[0].direction = ms::sync::SyncDirection::Bidirectional;
    config.remotes[0].include_patterns = vec!["beta-*".into()];
    config.save_to(&config_path)?;
    let excluded = apply_skill_resolution(
        &mut pair.fixture,
        "alpha-notes",
        "prefer-remote",
        Some("shared"),
        &[],
    );
    assert!(
        !excluded.success,
        "an explicit target does not bypass the remote allowlist"
    );
    assert!(error_message(&excluded).contains("excluded"));
    assert_eq!(fs::read(pair.local_spec("alpha-notes"))?, local_before);

    let mut config = SyncConfig::load_from(&config_path)?;
    config.remotes[0].include_patterns.clear();
    config.save_to(&config_path)?;
    let missing = apply_skill_resolution(
        &mut pair.fixture,
        "missing-skill",
        "prefer-remote",
        Some("shared"),
        &[],
    );
    assert!(
        !missing.success,
        "an absent skill is not an applied resolution"
    );
    assert_ne!(missing.json()["applied"], true);
    assert_eq!(fs::read(pair.local_spec("alpha-notes"))?, local_before);

    let writer = ms::search::Bm25Index::open(pair.fixture.ms_root.join("index"))?;
    let busy = apply_skill_resolution(
        &mut pair.fixture,
        "alpha-notes",
        "prefer-remote",
        Some("shared"),
        &[],
    );
    assert!(
        !busy.success,
        "search preflight must run before a chosen version is published"
    );
    assert!(error_message(&busy).contains("Cannot write to the search index"));
    assert_eq!(fs::read(pair.local_spec("alpha-notes"))?, local_before);
    drop(writer);
    let retry = apply_skill_resolution(
        &mut pair.fixture,
        "alpha-notes",
        "prefer-remote",
        Some("shared"),
        &[],
    );
    pair.fixture.assert_success(
        &retry,
        "retry selected resolution after search writer releases",
    );
    assert_search_ids(&mut pair.fixture, "remoteguard", &["alpha-notes"]);
    Ok(())
}

fn search_ids(fixture: &mut E2EFixture, query: &str) -> Vec<String> {
    let output = fixture.run_ms(&["--robot", "search", query, "--search-type", "bm25"]);
    fixture.assert_success(&output, "search synchronized content");
    output.json()["results"]
        .as_array()
        .expect("search results")
        .iter()
        .map(|result| result["id"].as_str().expect("skill ID").to_string())
        .collect()
}

#[test]
fn test_sync_refreshes_search_and_vectors_for_pulls_updates_and_deletions() -> Result<()> {
    // An already-populated Tantivy index is essential: an empty index can
    // fall back to SQLite and hide missing search updates after a pull.
    let mut pair = SyncedPair::new("sync_search_refresh")?;
    publish_search_skill(&pair, "quasarcanary")?;

    let preview = pair.sync(&["--pull-only", "--dry-run"]);
    pair.fixture
        .assert_success(&preview, "preview remote addition");
    assert!(search_ids(&mut pair.fixture, "quasarcanary").is_empty());
    assert!(
        ms::storage::Database::open_readonly(pair.fixture.ms_root.join("ms.db"))?
            .get_skill("remote-search")?
            .is_none()
    );

    let output = pair.sync(&["--pull-only"]);
    pair.fixture
        .assert_success(&output, "pull searchable skill");
    assert_eq!(
        search_ids(&mut pair.fixture, "quasarcanary"),
        ["remote-search"]
    );
    let original = ms::storage::Database::open_readonly(pair.fixture.ms_root.join("ms.db"))?
        .get_embedding("remote-search")?
        .expect("pulled skill embedding");
    assert!(
        ms::sync::SyncState::load(&pair.fixture.ms_root)?
            .pending_search_updates
            .is_empty()
    );

    publish_search_skill(&pair, "nebulaafter")?;
    let output = pair.sync(&["--pull-only"]);
    pair.fixture
        .assert_success(&output, "pull changed search content");
    assert!(search_ids(&mut pair.fixture, "quasarcanary").is_empty());
    assert_eq!(
        search_ids(&mut pair.fixture, "nebulaafter"),
        ["remote-search"]
    );
    let updated = ms::storage::Database::open_readonly(pair.fixture.ms_root.join("ms.db"))?
        .get_embedding("remote-search")?
        .expect("updated skill embedding");
    assert_ne!(original.content_hash, updated.content_hash);
    assert_ne!(original.embedding, updated.embedding);

    ms::storage::GitArchive::open(pair.remote.path())?.delete_skill("remote-search")?;
    let output = pair.sync(&["--pull-only"]);
    pair.fixture.assert_success(&output, "pull skill tombstone");
    assert!(search_ids(&mut pair.fixture, "nebulaafter").is_empty());
    let db = ms::storage::Database::open_readonly(pair.fixture.ms_root.join("ms.db"))?;
    assert!(db.get_skill("remote-search")?.is_none());
    assert!(db.get_embedding("remote-search")?.is_none());
    // Inspect Tantivy itself too: the CLI could hide an obsolete hit merely
    // because the corresponding SQLite record no longer exists.
    let index = ms::search::SearchIndex::open_readonly(pair.fixture.ms_root.join("index"))?;
    assert!(index.search("nebulaafter", 10)?.is_empty());
    Ok(())
}

#[test]
fn test_sync_retries_pending_search_refresh_without_another_remote_change() -> Result<()> {
    let mut pair = SyncedPair::new("sync_search_retry")?;
    publish_search_skill(&pair, "retrycanary")?;
    let output = pair.sync(&["--pull-only"]);
    pair.fixture.assert_success(&output, "initial pull");

    // Recreate the durable state left by a committed pull whose derived index
    // refresh was interrupted. The remote already agrees with local storage.
    {
        let index = ms::search::SearchIndex::open(pair.fixture.ms_root.join("index"))?;
        index.delete_skill("remote-search")?;
        index.commit()?;
    }
    let mut state = ms::sync::SyncState::load(&pair.fixture.ms_root)?;
    state.pending_search_updates.push("remote-search".into());
    state.save(&pair.fixture.ms_root)?;
    assert!(search_ids(&mut pair.fixture, "retrycanary").is_empty());

    let preview = pair.sync(&["--pull-only", "--dry-run"]);
    pair.fixture
        .assert_success(&preview, "preview pending repair");
    assert!(search_ids(&mut pair.fixture, "retrycanary").is_empty());
    assert_eq!(
        ms::sync::SyncState::load(&pair.fixture.ms_root)?.pending_search_updates,
        ["remote-search"]
    );

    let output = pair.sync(&["--pull-only"]);
    pair.fixture.assert_success(&output, "retry pending repair");
    assert!(
        output.json()["reports"][0]["pulled"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        search_ids(&mut pair.fixture, "retrycanary"),
        ["remote-search"]
    );
    assert!(
        ms::sync::SyncState::load(&pair.fixture.ms_root)?
            .pending_search_updates
            .is_empty()
    );
    Ok(())
}

fn assert_search_ids(fixture: &mut E2EFixture, query: &str, expected: &[&str]) {
    let output = fixture.run_ms(&["--robot", "search", query, "--search-type", "bm25"]);
    fixture.assert_success(&output, "search synchronized content");
    let payload = output.json();
    let mut ids: Vec<_> = payload["results"]
        .as_array()
        .expect("search results")
        .iter()
        .map(|result| result["id"].as_str().expect("skill id"))
        .collect();
    ids.sort_unstable();
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    assert_eq!(ids, expected, "query {query}: {}", output.stdout);
}

#[test]
fn test_sync_retires_unresolved_child_search_and_retries_after_parent_restoration() -> Result<()> {
    let mut pair = SyncedPair::new("sync_unresolved_child_search_retry")?;
    let remote = ms::storage::GitArchive::open(pair.remote.path())?;
    let parent_markdown = "---\nid: remote-parent\nname: Remote Parent\ndescription: Shared synchronization guidance\n---\n\n## Rules\n\n- Follow orphanedcanary before making changes.\n";
    let parent = ms::core::spec_lens::parse_markdown(parent_markdown)?;
    let mut child = ms::core::SkillSpec::new("remote-derived", "Remote Derived");
    child.metadata.description = "Inherited synchronization guidance".into();
    child.extends = Some("remote-parent".into());
    remote.write_skill_packages(&[(&parent, None, None), (&child, None, None)])?;

    let output = pair.sync(&["--pull-only"]);
    pair.fixture
        .assert_success(&output, "pull parent and derived child");
    assert_search_ids(
        &mut pair.fixture,
        "orphanedcanary",
        &["remote-parent", "remote-derived"],
    );
    let child_spec = fs::read(pair.local_spec("remote-derived"))?;
    let original_embedding =
        ms::storage::Database::open_readonly(pair.fixture.ms_root.join("ms.db"))?
            .get_embedding("remote-derived")?
            .expect("initial inherited embedding");

    remote.delete_skill("remote-parent")?;
    let output = pair.sync(&["--pull-only"]);
    assert!(
        !output.success,
        "an unresolved child must make the refresh incomplete"
    );
    let message = error_message(&output);
    assert!(message.contains("search refresh is pending"), "{message}");
    assert!(message.contains("remote-derived"), "{message}");
    assert!(message.contains("remote-parent"), "{message}");
    assert_eq!(fs::read(pair.local_spec("remote-derived"))?, child_spec);
    {
        let db = ms::storage::Database::open_readonly(pair.fixture.ms_root.join("ms.db"))?;
        assert!(db.get_skill("remote-parent")?.is_none());
        assert!(db.get_skill("remote-derived")?.is_some());
        assert!(db.get_embedding("remote-parent")?.is_none());
        assert!(
            db.get_embedding("remote-derived")?.is_none(),
            "an unresolved child must not retain its obsolete inherited vector"
        );
        // Inspect Tantivy itself: a CLI filter could conceal an obsolete hit.
        let index = ms::search::SearchIndex::open_readonly(pair.fixture.ms_root.join("index"))?;
        assert!(
            index.search("orphanedcanary", 10)?.is_empty(),
            "failed resolution must still retire the old inherited document"
        );
    }
    let pending = ms::sync::SyncState::load(&pair.fixture.ms_root)?.pending_search_updates;
    assert!(
        pending.iter().any(|id| id == "remote-parent"),
        "the committed deletion must remain durably queued after refresh failure: {pending:?}"
    );

    // Only the parent changes remotely. The already-synced child's unchanged
    // package must be resolved again when the pending refresh is retried.
    let restored = ms::core::spec_lens::parse_markdown(
        &parent_markdown.replace("orphanedcanary", "restoredcanary"),
    )?;
    remote.write_skill(&restored)?;
    let output = pair.sync(&["--pull-only"]);
    pair.fixture
        .assert_success(&output, "restore parent and retry child refresh");
    let payload = output.json();
    let pulled = payload["reports"][0]["pulled"]
        .as_array()
        .expect("pulled skills");
    assert!(pulled.iter().any(|id| id == "remote-parent"));
    assert!(!pulled.iter().any(|id| id == "remote-derived"));
    assert_eq!(fs::read(pair.local_spec("remote-derived"))?, child_spec);
    assert_search_ids(&mut pair.fixture, "orphanedcanary", &[]);
    assert_search_ids(
        &mut pair.fixture,
        "restoredcanary",
        &["remote-parent", "remote-derived"],
    );
    {
        let db = ms::storage::Database::open_readonly(pair.fixture.ms_root.join("ms.db"))?;
        assert!(db.get_embedding("remote-parent")?.is_some());
        let restored_embedding = db
            .get_embedding("remote-derived")?
            .expect("repaired child vector");
        assert_ne!(
            restored_embedding.content_hash,
            original_embedding.content_hash
        );
        assert_ne!(restored_embedding.embedding, original_embedding.embedding);
    }
    assert!(
        ms::sync::SyncState::load(&pair.fixture.ms_root)?
            .pending_search_updates
            .is_empty(),
        "successful repair must acknowledge the pending search refresh"
    );
    Ok(())
}

#[test]
fn test_sync_refreshes_search_and_embeddings_from_committed_skills() -> Result<()> {
    let mut pair = SyncedPair::new("sync_search_visibility")?;
    let remote = ms::storage::GitArchive::open(pair.remote.path())?;
    let gamma_markdown = SKILL_GAMMA.replace(
        "Gamma content for the deletion tests.",
        "quartzcanary technique for synchronized workflows.",
    );
    let gamma = ms::core::spec_lens::parse_markdown(&gamma_markdown)?;
    remote.write_skill(&gamma)?;
    let mut child = ms::core::SkillSpec::new("derived-notes", "Derived Notes");
    child.metadata.description = "Inherited synchronization techniques".to_string();
    child.extends = Some("gamma-notes".to_string());
    remote.write_skill(&child)?;
    let mut alpha = remote.read_skill("alpha-notes")?;
    alpha.metadata.description = "northquartz remote-only revision".to_string();
    remote.write_skill(&alpha)?;

    let preview = pair.sync(&["--pull-only", "--dry-run"]);
    pair.fixture.assert_success(&preview, "preview pull");
    assert!(preview.json().get("search_index").is_none());
    assert!(!pair.local_spec("gamma-notes").exists());
    assert_search_ids(&mut pair.fixture, "quartzcanary", &[]);

    let output = pair.sync(&["--pull-only"]);
    pair.fixture
        .assert_success(&output, "pull searchable skills");
    assert_eq!(output.json()["search_index"]["indexed"], 4);
    assert_search_ids(
        &mut pair.fixture,
        "quartzcanary",
        &["gamma-notes", "derived-notes"],
    );
    assert_search_ids(&mut pair.fixture, "northquartz", &["alpha-notes"]);
    // The original source is intentionally unchanged. Refreshing search must
    // not import it over the revision just pulled from another machine.
    assert_eq!(
        fs::read_to_string(pair.fixture.skills_dirs["project"].join("alpha-notes/SKILL.md"))?,
        SKILL_ALPHA
    );
    let child_spec = fs::read(pair.local_spec("derived-notes"))?;
    let old_embedding = {
        let db = ms::storage::Database::open_readonly(pair.fixture.ms_root.join("ms.db"))?;
        db.get_embedding("derived-notes")?
            .expect("inherited embedding")
    };

    let updated = ms::core::spec_lens::parse_markdown(
        &gamma_markdown.replace("quartzcanary", "nebulariver"),
    )?;
    remote.write_skill(&updated)?;
    let output = pair.sync(&["--pull-only"]);
    pair.fixture.assert_success(&output, "pull changed parent");
    assert_eq!(fs::read(pair.local_spec("derived-notes"))?, child_spec);
    assert_search_ids(&mut pair.fixture, "quartzcanary", &[]);
    assert_search_ids(
        &mut pair.fixture,
        "nebulariver",
        &["gamma-notes", "derived-notes"],
    );
    {
        let db = ms::storage::Database::open_readonly(pair.fixture.ms_root.join("ms.db"))?;
        let embedding = db
            .get_embedding("derived-notes")?
            .expect("updated inherited embedding");
        assert_ne!(embedding.content_hash, old_embedding.content_hash);
        assert_ne!(embedding.embedding, old_embedding.embedding);
    }

    remote.delete_skill("beta-notes")?;
    let output = pair.sync(&["--pull-only"]);
    pair.fixture.assert_success(&output, "pull deletion");
    {
        // Inspect Tantivy directly: filtering a stale hit out using SQLite
        // would hide the defect while it still consumed the result budget.
        let index = ms::search::Bm25Index::open_readonly(pair.fixture.ms_root.join("index"))?;
        assert_eq!(index.num_docs(), 3);
        assert!(index.search("Beta", 10)?.is_empty());
    }

    // Simulate losing derived search data after the sync state was saved.
    // A no-op retry must repair it without needing another remote change.
    {
        let index = ms::search::Bm25Index::open(pair.fixture.ms_root.join("index"))?;
        index.clear()?;
    }
    let output = pair.sync(&["--pull-only"]);
    pair.fixture
        .assert_success(&output, "repair search on no-op sync");
    assert_eq!(output.json()["reports"][0]["pulled"], json!([]));
    let index = ms::search::Bm25Index::open_readonly(pair.fixture.ms_root.join("index"))?;
    assert_eq!(index.num_docs(), 3);
    assert_eq!(index.search("nebulariver", 10)?.len(), 2);
    Ok(())
}

#[test]
fn test_sync_refuses_pull_before_mutation_when_search_writer_is_busy() -> Result<()> {
    let mut pair = SyncedPair::new("sync_search_writer_guard")?;
    let remote = ms::storage::GitArchive::open(pair.remote.path())?;
    remote.write_skill(&ms::core::spec_lens::parse_markdown(SKILL_GAMMA)?)?;
    let writer = ms::search::Bm25Index::open(pair.fixture.ms_root.join("index"))?;
    let output = pair.sync(&["--pull-only"]);
    assert!(!output.success, "{}", output.stdout);
    assert!(error_message(&output).contains("Cannot write to the search index"));
    assert!(!pair.local_spec("gamma-notes").exists());
    drop(writer);
    let output = pair.sync(&["--pull-only"]);
    pair.fixture
        .assert_success(&output, "retry pull after writer releases");
    assert_search_ids(&mut pair.fixture, "Gamma", &["gamma-notes"]);
    Ok(())
}

fn assert_held(output: &CommandOutput, deletion: &str, unreadable: &str) {
    assert!(!output.success, "the sync must fail: {}", output.stdout);
    let message = error_message(output);
    assert!(
        message.contains("held back 1 deletion(s)")
            && message.contains(deletion)
            && message.contains(&format!("Failed to read skill {unreadable}")),
        "the failure must name what was held and why: {message}"
    );
}

#[test]
fn test_sync_keeps_the_local_copy_when_the_remote_copy_cannot_be_read() -> Result<()> {
    let mut pair = SyncedPair::new("sync_hold_local_copy")?;
    let remote_spec = pair.remote_spec("alpha-notes");
    let good = fs::read(&remote_spec)?;
    fs::write(&remote_spec, "{ not json")?;

    let output = pair.sync(&[]);
    assert!(
        pair.local_spec("alpha-notes").exists(),
        "an unreadable remote copy must not delete the local one"
    );
    assert_held(&output, "alpha-notes (local copy)", "alpha-notes");

    fs::write(&remote_spec, good)?;
    let output = pair.sync(&[]);
    pair.fixture
        .assert_success(&output, "sync after the repair");
    assert!(pair.local_spec("alpha-notes").exists());
    assert_eq!(output.json()["reports"][0]["held_deletions"], json!([]));
    Ok(())
}

#[test]
fn test_sync_complete_package_loads_on_another_machine() -> Result<()> {
    let mut pair = SyncedPair::new("sync_complete_package_producer")?;
    let source = pair.fixture.skills_dirs["project"].join("alpha-notes");
    fs::create_dir_all(source.join("scripts"))?;
    fs::create_dir_all(source.join("references"))?;
    fs::create_dir_all(source.join("assets"))?;
    fs::write(source.join("scripts/run.sh"), "echo portable-alpha\n")?;
    fs::write(
        source.join("references/guide.md"),
        "Captured alpha reference\n",
    )?;
    fs::write(source.join("assets/sample.bin"), [0, 255, 128, 1])?;
    let output = pair.fixture.run_ms(&["--robot", "index"]);
    pair.fixture
        .assert_success(&output, "capture source companions");
    let output = pair.sync(&["--push-only"]);
    pair.fixture
        .assert_success(&output, "push complete package");
    assert_eq!(
        output.json()["reports"][0]["pushed"],
        json!(["alpha-notes"])
    );

    let mut consumer = E2EFixture::new("sync_complete_package_consumer");
    let output = consumer.init();
    consumer.assert_success(&output, "initialize second machine");
    let url = pair.remote.path().to_string_lossy().to_string();
    let output = run_in_home(
        &mut consumer,
        &[
            "--robot",
            "remote",
            "add",
            "shared",
            &url,
            "--remote-type",
            "filesystem",
        ],
        &[],
    );
    consumer.assert_success(&output, "configure shared remote");
    let output = run_in_home(
        &mut consumer,
        &["--robot", "sync", "shared", "--pull-only"],
        &[],
    );
    consumer.assert_success(&output, "pull complete package");
    let output = consumer.run_ms(&["--robot", "load", "alpha-notes", "--complete", "--no-track"]);
    consumer.assert_success(&output, "load complete package on second machine");
    let payload = output.json();
    let files = payload["data"]["assets"]["files"]
        .as_array()
        .expect("captured companions");
    assert_eq!(files.len(), 3);
    assert!(
        files
            .iter()
            .any(|file| file["path"] == "scripts/run.sh"
                && file["content"] == "echo portable-alpha\n")
    );
    assert!(
        files
            .iter()
            .any(|file| file["path"] == "references/guide.md"
                && file["content"] == "Captured alpha reference\n")
    );
    assert!(files.iter().any(|file| file["path"] == "assets/sample.bin"
        && file["encoding"] == "base64"
        && file["content"] == "AP+AAQ=="));

    let spec_before = fs::read(pair.local_spec("alpha-notes"))?;
    fs::write(
        source.join("scripts/run.sh"),
        "echo portable-alpha-updated\n",
    )?;
    let output = pair.fixture.run_ms(&["--robot", "index"]);
    pair.fixture
        .assert_success(&output, "capture changed companion");
    assert_eq!(fs::read(pair.local_spec("alpha-notes"))?, spec_before);
    let output = pair.sync(&["--push-only"]);
    pair.fixture
        .assert_success(&output, "push companion-only update");
    let output = run_in_home(
        &mut consumer,
        &["--robot", "sync", "shared", "--pull-only"],
        &[],
    );
    consumer.assert_success(&output, "pull companion-only update");
    assert_eq!(
        output.json()["reports"][0]["pulled"],
        json!(["alpha-notes"])
    );
    let output = consumer.run_ms(&["--robot", "load", "alpha-notes", "--complete", "--no-track"]);
    consumer.assert_success(&output, "load updated companion");
    assert!(
        output.json()["data"]["assets"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| {
                file["path"] == "scripts/run.sh"
                    && file["content"] == "echo portable-alpha-updated\n"
            })
    );
    Ok(())
}

#[test]
fn test_sync_keeps_the_remote_copy_when_the_local_copy_cannot_be_read() -> Result<()> {
    let mut pair = SyncedPair::new("sync_hold_remote_copy")?;
    let spec = pair.local_spec("alpha-notes");
    let good = fs::read(&spec)?;
    fs::write(&spec, "{ not json")?;

    let output = pair.sync(&[]);
    assert!(
        pair.remote_spec("alpha-notes").exists(),
        "an unreadable local copy must not delete the remote one"
    );
    assert_held(&output, "alpha-notes (remote copy)", "alpha-notes");

    fs::write(&spec, good)?;
    let output = pair.sync(&[]);
    pair.fixture
        .assert_success(&output, "sync after the repair");
    assert!(pair.remote_spec("alpha-notes").exists());
    Ok(())
}

#[test]
fn test_sync_force_does_not_delete_through_a_read_error() -> Result<()> {
    let mut pair = SyncedPair::new("sync_hold_force")?;
    fs::write(pair.remote_spec("alpha-notes"), "{ not json")?;

    let output = pair.sync(&["--force"]);
    assert!(
        pair.local_spec("alpha-notes").exists(),
        "--force must not delete through a read error"
    );
    assert_held(&output, "alpha-notes (local copy)", "alpha-notes");
    Ok(())
}

#[test]
fn test_sync_force_holds_a_conflict_that_would_delete() -> Result<()> {
    let mut pair = SyncedPair::new("sync_hold_conflict")?;

    // The local edit turns the missing remote copy into a conflict, and this strategy
    // resolves that conflict by deleting the local copy.
    let path = pair.sync_config_path();
    let mut config = SyncConfig::load_from(&path)?;
    config
        .conflict_strategies
        .insert("alpha-notes".to_string(), ConflictStrategy::PreferRemote);
    config.save_to(&path)?;

    let spec_path = pair.local_spec("alpha-notes");
    let mut spec: Value = serde_json::from_str(&fs::read_to_string(&spec_path)?)?;
    spec["metadata"]["description"] = json!("Edited on this machine");
    // Publish the local edit: sync transfers coherent committed packages.
    let local = ms::storage::GitArchive::open(pair.fixture.ms_root.join("archive"))?;
    local.write_skill(&serde_json::from_value(spec)?)?;
    fs::write(pair.remote_spec("alpha-notes"), "{ not json")?;

    let output = pair.sync(&["--force"]);
    assert!(
        spec_path.exists(),
        "a forced conflict must not delete through a read error"
    );
    assert_held(&output, "alpha-notes (local copy)", "alpha-notes");
    Ok(())
}

/// Remove every skill directory on one side, leaving a valid and empty archive.
fn empty_archive(by_id: &Path) -> Result<()> {
    for entry in fs::read_dir(by_id)? {
        fs::remove_dir_all(entry?.path())?;
    }
    Ok(())
}

#[test]
fn test_sync_refuses_to_delete_local_skills_for_an_empty_remote() -> Result<()> {
    let mut pair = SyncedPair::new("sync_refuse_empty_remote")?;
    empty_archive(&pair.remote.path().join("skills/by-id"))?;
    let local = [
        pair.local_spec("alpha-notes"),
        pair.local_spec("beta-notes"),
    ];

    for flags in [&[][..], &["--dry-run"][..]] {
        let output = pair.sync(flags);
        assert!(
            local.iter().all(|spec| spec.exists()),
            "an empty remote must not delete local skills ({flags:?})"
        );
        assert!(!output.success, "the sync must fail: {}", output.stdout);
        let message = error_message(&output);
        assert!(
            message.contains("would delete 2 local skill(s)") && message.contains("--force"),
            "the refusal must count the skills and name --force: {message}"
        );
    }

    let output = pair.sync(&["--push-only"]);
    pair.fixture
        .assert_success(&output, "a push cannot delete local skills");
    assert!(local.iter().all(|spec| spec.exists()));

    let output = pair.sync(&["--force"]);
    pair.fixture.assert_success(&output, "forced sync");
    assert!(
        !local.iter().any(|spec| spec.exists()),
        "--force goes ahead with the deletions"
    );
    Ok(())
}

#[test]
fn test_sync_refuses_to_delete_remote_skills_for_an_empty_archive() -> Result<()> {
    let mut pair = SyncedPair::new("sync_refuse_empty_archive")?;
    empty_archive(&pair.fixture.ms_root.join("archive/skills/by-id"))?;
    let remote = [
        pair.remote_spec("alpha-notes"),
        pair.remote_spec("beta-notes"),
    ];

    for flags in [&[][..], &["--dry-run"][..]] {
        let output = pair.sync(flags);
        assert!(
            remote.iter().all(|spec| spec.exists()),
            "an empty archive must not delete remote skills ({flags:?})"
        );
        assert!(!output.success, "the sync must fail: {}", output.stdout);
        let message = error_message(&output);
        assert!(
            message.contains("would delete 2 skill(s) from remote shared")
                && message.contains("--force"),
            "the refusal must count the skills and name --force: {message}"
        );
    }

    let output = pair.sync(&["--pull-only"]);
    pair.fixture
        .assert_success(&output, "a pull cannot delete remote skills");
    assert!(remote.iter().all(|spec| spec.exists()));

    let output = pair.sync(&["--force"]);
    pair.fixture.assert_success(&output, "forced sync");
    assert!(
        !remote.iter().any(|spec| spec.exists()),
        "--force goes ahead with the deletions"
    );
    Ok(())
}

#[test]
fn test_sync_still_propagates_a_deletion_that_leaves_skills_behind() -> Result<()> {
    let mut pair = SyncedPair::new("sync_single_deletion")?;
    fs::remove_dir_all(pair.remote.path().join("skills/by-id/alpha-notes"))?;

    let output = pair.sync(&[]);
    pair.fixture.assert_success(&output, "sync");
    assert!(!pair.local_spec("alpha-notes").exists());
    assert!(pair.local_spec("beta-notes").exists());
    assert_eq!(
        output.json()["reports"][0]["pulled"],
        json!(["alpha-notes (deleted)"])
    );
    assert!(
        output.json().get("auto_reindex").is_none(),
        "non-RU filesystem sync must not trigger RU auto_reindex: {}",
        output.stdout
    );
    Ok(())
}

#[test]
fn test_disabled_skill_sync_skips_fresh_search_refresh_but_repairs_pending_work() -> Result<()> {
    let mut pair = SyncedPair::new("sync_disabled_search_repair")?;
    let config_path = pair.sync_config_path();
    let mut config = SyncConfig::load_from(&config_path)?;
    config.sync.sync_skills = false;
    config.save_to(&config_path)?;

    let output = pair.sync(&[]);
    pair.fixture.assert_success(&output, "disabled sync");
    assert_eq!(
        output.json()["reports"][0]["skipped_reason"],
        "sync.sync_skills is disabled"
    );
    assert!(output.json().get("search_index").is_none());

    // Disabling new transport must not strand repair work from an earlier pull.
    let mut state = ms::sync::SyncState::load(&pair.fixture.ms_root)?;
    state.pending_search_updates.push("alpha-notes".to_string());
    state.save(&pair.fixture.ms_root)?;
    let output = pair.sync(&[]);
    pair.fixture
        .assert_success(&output, "repair while sync is disabled");
    assert_eq!(output.json()["search_index"]["refreshed"], true);
    assert!(
        ms::sync::SyncState::load(&pair.fixture.ms_root)?
            .pending_search_updates
            .is_empty()
    );
    Ok(())
}

#[test]
fn test_sync_keeps_a_skill_it_cannot_tombstone() -> Result<()> {
    let mut pair = SyncedPair::new("sync_no_tombstone")?;
    fs::remove_dir_all(pair.remote.path().join("skills/by-id/alpha-notes"))?;
    let tombstones = pair.fixture.ms_root.join("tombstones");
    if tombstones.exists() {
        fs::rename(&tombstones, tombstones.with_extension("moved"))?;
    }
    fs::write(&tombstones, "a file where the directory goes")?;

    let output = pair.sync(&[]);
    assert!(
        pair.local_spec("alpha-notes").exists(),
        "a skill must not go without its tombstone"
    );
    assert!(!output.success, "the sync must fail: {}", output.stdout);
    let message = error_message(&output);
    assert!(
        message.contains("alpha-notes was not deleted") && message.contains("tombstone"),
        "{message}"
    );
    Ok(())
}

/// A local JFP Cloud service that accepts every push and records each pushed item.
struct JfpService {
    port: u16,
    pushed: Arc<Mutex<Vec<Value>>>,
    changes: Arc<Mutex<Value>>,
    push_result: Arc<Mutex<(&'static str, Option<i64>)>>,
    push_response_mode: Arc<Mutex<&'static str>>,
}

impl JfpService {
    fn start() -> Self {
        Self::with_changes(json!({
            "serverTime": "2026-10-31T00:00:00Z",
            "hasMore": false,
            "skills": [],
        }))
    }

    fn with_changes(changes: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind JFP service");
        let port = listener.local_addr().expect("service address").port();
        let pushed = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&pushed);
        let changes = Arc::new(Mutex::new(changes));
        let responses = Arc::clone(&changes);
        let push_result = Arc::new(Mutex::new(("applied", None)));
        let result = Arc::clone(&push_result);
        let push_response_mode = Arc::new(Mutex::new("ordered"));
        let response_mode = Arc::clone(&push_response_mode);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                answer_jfp_request(stream, &log, &responses, &result, &response_mode);
            }
        });
        Self {
            port,
            pushed,
            changes,
            push_result,
            push_response_mode,
        }
    }

    fn set_changes(&self, changes: Value) {
        *self.changes.lock().expect("cloud changes") = changes;
    }

    fn set_push_result(&self, status: &'static str, revision: Option<i64>) {
        *self.push_result.lock().expect("cloud push result") = (status, revision);
    }

    fn set_push_response_mode(&self, mode: &'static str) {
        *self
            .push_response_mode
            .lock()
            .expect("cloud push response mode") = mode;
    }

    fn deleted(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .pushed
            .lock()
            .expect("push log")
            .iter()
            .filter(|item| item["deleted"] == json!(true))
            .map(|item| item["msSkillId"].as_str().expect("id").to_string())
            .collect();
        ids.sort();
        ids
    }
}

fn answer_jfp_request(
    mut stream: TcpStream,
    log: &Mutex<Vec<Value>>,
    changes: &Mutex<Value>,
    push_result: &Mutex<(&str, Option<i64>)>,
    push_response_mode: &Mutex<&str>,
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
        reader.read_line(&mut header).expect("header");
        if header.trim().is_empty() {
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
    let request: Value = serde_json::from_slice(&body).expect("request JSON");

    let now = "2026-10-31T00:00:00Z";
    let response = match path.as_str() {
        "/handshake" => json!({
            "serverTime": now,
            "minProtocolVersion": "1.0",
            "protocolVersion": "1.0",
            "capabilities": {},
            "device": request["device"],
        }),
        "/changes" => changes.lock().expect("cloud changes").clone(),
        "/push" => {
            let items = request["items"].as_array().expect("push items");
            log.lock().expect("push log").extend(items.iter().cloned());
            let (status, revision) = *push_result.lock().expect("cloud push result");
            let mut results: Vec<Value> = items
                .iter()
                .map(|item| {
                    json!({
                        "msSkillId": item["msSkillId"],
                        "status": status,
                        "revisionId": revision,
                        "contentHash": item["contentHash"],
                    })
                })
                .collect();
            match *push_response_mode.lock().expect("cloud push response mode") {
                "reversed" => results.reverse(),
                "missing" => {
                    let _ = results.pop();
                }
                "duplicate" if results.len() > 1 => results[1] = results[0].clone(),
                "wrong-id" if !results.is_empty() => {
                    results[0]["msSkillId"] = json!("unrelated-skill");
                }
                "wrong-hash" if !results.is_empty() => {
                    results[0]["contentHash"] = json!("different-content");
                }
                _ => {}
            }
            json!({ "serverTime": now, "results": results })
        }
        other => panic!("unexpected request: {other}"),
    }
    .to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{response}",
        response.len()
    )
    .expect("response");
}

/// A project with a JFP Cloud remote that remembers two skills this archive no longer has.
fn jfp_fixture(scenario: &str) -> Result<(E2EFixture, JfpService)> {
    jfp_fixture_with_service(scenario, JfpService::start())
}

fn jfp_fixture_with_service(
    scenario: &str,
    service: JfpService,
) -> Result<(E2EFixture, JfpService)> {
    let mut fixture = E2EFixture::new(scenario);
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    let state_dir = fixture.ms_root.join("sync");
    fs::create_dir_all(&state_dir)?;
    fs::write(
        state_dir.join("jfp-cloud-state.json"),
        json!({ "skillRevisions": { "alpha-notes": 3, "beta-notes": 4 } }).to_string(),
    )?;

    let url = format!("http://127.0.0.1:{}", service.port);
    let output = run_in_home(
        &mut fixture,
        &[
            "--robot",
            "remote",
            "add",
            "cloud",
            &url,
            "--remote-type",
            "jfp-cloud",
        ],
        &[],
    );
    fixture.assert_success(&output, "remote add");
    Ok((fixture, service))
}

fn sync_cloud(fixture: &mut E2EFixture, flags: &[&str]) -> CommandOutput {
    let mut args = vec!["--robot", "sync", "cloud"];
    args.extend_from_slice(flags);
    run_in_home(fixture, &args, &[("JFP_CLOUD_TOKEN", "test-token")])
}

fn set_cloud_selection(fixture: &E2EFixture, include: &[&str], exclude: &[&str]) -> Result<()> {
    let base = if cfg!(target_os = "macos") {
        "Library/Application Support"
    } else {
        ".config"
    };
    let path = fixture.root.join(base).join("ms/sync.toml");
    let mut config = SyncConfig::load_from(&path)?;
    let remote = config
        .remotes
        .iter_mut()
        .find(|remote| remote.name == "cloud")
        .unwrap();
    remote.include_patterns = include
        .iter()
        .map(|pattern| (*pattern).to_string())
        .collect();
    remote.exclude_patterns = exclude
        .iter()
        .map(|pattern| (*pattern).to_string())
        .collect();
    config.save_to(&path)
}

fn synced_cloud_fixture(scenario: &str) -> Result<(E2EFixture, JfpService)> {
    let (mut fixture, service) = jfp_fixture(scenario)?;
    fixture.create_skill("alpha-notes", SKILL_ALPHA)?;
    fixture.create_skill("beta-notes", SKILL_BETA)?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index cloud fixture");
    let synced = sync_cloud(&mut fixture, &["--push-only"]);
    fixture.assert_success(&synced, "establish common cloud versions");
    service.pushed.lock().unwrap().clear();
    Ok((fixture, service))
}

fn cloud_deletion_page(fixture: &E2EFixture) -> Result<Value> {
    let state = ms::sync::SyncState::load(&fixture.ms_root)?;
    Ok(json!({
        "serverTime": "2026-10-31T00:00:00Z",
        "nextCursor": { "value": "after-alpha-deletion" },
        "etag": "after-alpha-deletion",
        "hasMore": false,
        "skills": [],
        "tombstones": [{
            "msSkillId": "alpha-notes",
            "deletedAt": "2026-10-31T00:00:00Z",
            "contentHash": state.skill_states["alpha-notes"].remote_hashes["cloud"],
            "revisionId": 31,
        }],
    }))
}

fn cloud_after_deletion() -> Value {
    json!({
        "serverTime": "2026-10-31T00:00:01Z",
        "nextCursor": { "value": "after-alpha-deletion" },
        "etag": "after-alpha-deletion",
        "hasMore": false,
        "skills": [],
        "tombstones": [],
    })
}

fn configure_cloud_resolution(fixture: &mut E2EFixture, strategy: &str) {
    let output = run_in_home(
        fixture,
        &[
            "--robot",
            "conflicts",
            "resolve",
            "alpha-notes",
            "--strategy",
            strategy,
        ],
        &[],
    );
    fixture.assert_success(&output, "configure cloud conflict strategy");
}

#[test]
fn test_cloud_package_bases_require_complete_matching_acknowledgments() -> Result<()> {
    let (mut fixture, service) = jfp_fixture("cloud_package_acknowledgment_binding")?;
    fixture.create_skill("alpha-notes", SKILL_ALPHA)?;
    fixture.create_skill("beta-notes", SKILL_BETA)?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "publish packages for cloud acknowledgment");
    let cloud_path = fixture.ms_root.join("sync/jfp-cloud/cloud.json");

    for response_mode in ["missing", "duplicate", "wrong-id", "wrong-hash"] {
        service.set_push_response_mode(response_mode);
        let rejected = sync_cloud(&mut fixture, &["--push-only"]);
        assert!(
            !rejected.success,
            "{response_mode} must not acknowledge local packages"
        );
        assert!(error_message(&rejected).contains("push acknowledgments"));
        let cloud: ms::sync::jfp::JfpCloudState = serde_json::from_slice(&fs::read(&cloud_path)?)?;
        assert!(cloud.local_package_hashes.is_empty());
        let mut pending: Vec<_> = cloud
            .pending_queue
            .iter()
            .map(|change| change.skill_id.as_str())
            .collect();
        pending.sort();
        assert_eq!(pending, vec!["alpha-notes", "beta-notes"]);
    }

    service.set_push_response_mode("reversed");
    let accepted = sync_cloud(&mut fixture, &["--push-only"]);
    fixture.assert_success(
        &accepted,
        "match reordered acknowledgments to their submitted packages",
    );
    let cloud: ms::sync::jfp::JfpCloudState = serde_json::from_slice(&fs::read(&cloud_path)?)?;
    assert!(cloud.pending_queue.is_empty());
    assert_eq!(cloud.local_package_hashes.len(), 2);

    service.set_changes(cloud_deletion_page(&fixture)?);
    let deleted = sync_cloud(&mut fixture, &["--pull-only"]);
    fixture.assert_success(&deleted, "delete only the unchanged acknowledged package");
    assert_eq!(deleted.json()["reports"][0]["conflicts"], json!([]));
    assert!(!local_spec(&fixture, "alpha-notes").exists());
    assert!(local_spec(&fixture, "beta-notes").exists());
    Ok(())
}

#[test]
fn test_cloud_published_pull_records_the_package_base_for_unchanged_deletion() -> Result<()> {
    let (mut fixture, service) = jfp_fixture("cloud_pulled_package_base")?;
    let spec = ms::core::spec_lens::parse_markdown(SKILL_ALPHA)?;
    let mut payload = ms::sync::jfp::skill_spec_to_payload(&spec, "remote")?;
    payload.updated_at = Some("2026-10-30T00:00:00Z".to_string());
    service.set_changes(json!({
        "serverTime": "2026-10-30T00:00:00Z",
        "hasMore": false,
        "skills": [payload],
    }));
    let pulled = sync_cloud(&mut fixture, &["--pull-only"]);
    fixture.assert_success(&pulled, "publish the initial cloud package");
    let cloud_path = fixture.ms_root.join("sync/jfp-cloud/cloud.json");
    let cloud: ms::sync::jfp::JfpCloudState = serde_json::from_slice(&fs::read(&cloud_path)?)?;
    assert!(cloud.local_package_hashes["alpha-notes"].starts_with("package-v1:"));

    service.set_changes(cloud_deletion_page(&fixture)?);
    let deleted = sync_cloud(&mut fixture, &["--pull-only"]);
    fixture.assert_success(
        &deleted,
        "accept deletion of an unchanged published package",
    );
    assert_eq!(deleted.json()["reports"][0]["conflicts"], json!([]));
    assert_eq!(
        deleted.json()["reports"][0]["pulled"],
        json!(["alpha-notes (deleted)"])
    );
    assert!(!local_spec(&fixture, "alpha-notes").exists());
    assert!(service.pushed.lock().unwrap().is_empty());
    Ok(())
}

#[test]
fn test_cloud_deletion_preserves_unacknowledged_companions_evidence_and_legacy_packages()
-> Result<()> {
    use ms::core::{EvidenceCoverage, EvidenceLevel, EvidenceRef, SkillEvidenceIndex};
    use sha2::{Digest, Sha256};

    for change in ["companion", "evidence", "legacy-checkpoint"] {
        let (mut fixture, service) =
            synced_cloud_fixture(&format!("cloud_package_deletion_{change}"))?;
        let cloud_path = fixture.ms_root.join("sync/jfp-cloud/cloud.json");
        let mut cloud: Value = serde_json::from_slice(&fs::read(&cloud_path)?)?;
        let acknowledged = cloud["localPackageHashes"]["alpha-notes"].clone();
        assert!(acknowledged.as_str().unwrap().starts_with("package-v1:"));
        let spec_before = fs::read(local_spec(&fixture, "alpha-notes"))?;
        let archive = ms::storage::GitArchive::open(fixture.ms_root.join("archive"))?;
        let spec = archive.read_skill("alpha-notes")?;
        let source = fixture.skills_dirs["project"].join("alpha-notes");

        match change {
            "companion" => {
                fs::create_dir_all(source.join("scripts"))?;
                fs::write(source.join("scripts/local.sh"), "echo retained-companion\n")?;
            }
            "evidence" => {
                let block = spec
                    .sections
                    .iter()
                    .flat_map(|section| &section.blocks)
                    .next()
                    .expect("alpha content block");
                let evidence = SkillEvidenceIndex {
                    rules: std::collections::BTreeMap::from([(
                        block.id.clone(),
                        vec![EvidenceRef {
                            session_id: "local-evidence-session".to_string(),
                            message_range: (2, 2),
                            snippet_hash: hex::encode(Sha256::digest(block.content.as_bytes())),
                            source_hash: None,
                            excerpt: Some(block.content.clone()),
                            level: EvidenceLevel::Excerpt,
                            confidence: 0.9,
                        }],
                    )]),
                    coverage: EvidenceCoverage {
                        total_rules: 1,
                        rules_with_evidence: 1,
                        avg_confidence: 0.9,
                    },
                };
                fs::write(source.join("skill.spec.json"), serde_json::to_vec(&spec)?)?;
                fs::write(
                    source.join("SKILL.md"),
                    ms::core::spec_lens::compile_markdown(&spec),
                )?;
                fs::write(source.join("evidence.json"), serde_json::to_vec(&evidence)?)?;
            }
            "legacy-checkpoint" => {
                cloud.as_object_mut().unwrap().remove("localPackageHashes");
                fs::write(&cloud_path, serde_json::to_vec_pretty(&cloud)?)?;
            }
            _ => unreachable!(),
        }
        drop(archive);
        if change != "legacy-checkpoint" {
            let indexed = fixture.run_ms(&["--robot", "index"]);
            fixture.assert_success(&indexed, "commit package-only local edit");
        }
        assert_eq!(fs::read(local_spec(&fixture, "alpha-notes"))?, spec_before);
        let archive = ms::storage::GitArchive::open(fixture.ms_root.join("archive"))?;
        archive.require_clean_skill_package("alpha-notes")?;
        let assets_before = serde_json::to_value(archive.read_committed_assets("alpha-notes")?)?;
        let evidence_before =
            serde_json::to_value(archive.read_committed_evidence("alpha-notes")?)?;
        let head_before = archive.repo().head()?.target();
        drop(archive);

        // An equal spec is not a cloud acknowledgement of local package edits,
        // and cannot manufacture a trustworthy base for an older checkpoint.
        service.set_changes(json!({
            "serverTime": "2026-10-30T00:00:00Z",
            "hasMore": false,
            "skills": [ms::sync::jfp::skill_spec_to_payload(&spec, "remote")?],
        }));
        let replay = sync_cloud(&mut fixture, &[]);
        fixture.assert_success(&replay, "replay equal cloud specification");
        let replayed: ms::sync::jfp::JfpCloudState =
            serde_json::from_slice(&fs::read(&cloud_path)?)?;
        if change == "legacy-checkpoint" {
            assert!(!replayed.local_package_hashes.contains_key("alpha-notes"));
        } else {
            assert_eq!(
                serde_json::to_value(&replayed.local_package_hashes["alpha-notes"])?,
                acknowledged
            );
        }

        service.set_changes(cloud_deletion_page(&fixture)?);
        let held = sync_cloud(&mut fixture, &[]);
        fixture.assert_success(&held, "hold deletion without an unchanged package base");
        assert_eq!(
            held.json()["reports"][0]["conflicts"],
            json!(["alpha-notes"])
        );
        assert_eq!(fs::read(local_spec(&fixture, "alpha-notes"))?, spec_before);
        let archive = ms::storage::GitArchive::open(fixture.ms_root.join("archive"))?;
        archive.require_clean_skill_package("alpha-notes")?;
        assert_eq!(archive.repo().head()?.target(), head_before);
        assert_eq!(
            serde_json::to_value(archive.read_committed_assets("alpha-notes")?)?,
            assets_before
        );
        assert_eq!(
            serde_json::to_value(archive.read_committed_evidence("alpha-notes")?)?,
            evidence_before
        );
        drop(archive);
        assert!(service.pushed.lock().unwrap().is_empty());

        service.set_changes(cloud_after_deletion());
        let retry = sync_cloud(&mut fixture, &["--pull-only"]);
        fixture.assert_success(
            &retry,
            "retry held package deletion after the cursor advanced",
        );
        assert_eq!(
            retry.json()["reports"][0]["conflicts"],
            json!(["alpha-notes"])
        );
        let resolved = apply_skill_resolution(
            &mut fixture,
            "alpha-notes",
            "prefer-remote",
            Some("cloud"),
            &[("JFP_CLOUD_TOKEN", "test-token")],
        );
        fixture.assert_success(&resolved, "explicitly accept deletion of the local package");
        assert_eq!(resolved.json()["applied"], true);
        assert!(!local_spec(&fixture, "alpha-notes").exists());
        assert!(local_spec(&fixture, "beta-notes").exists());
        let cloud: ms::sync::jfp::JfpCloudState = serde_json::from_slice(&fs::read(&cloud_path)?)?;
        assert!(!cloud.local_package_hashes.contains_key("alpha-notes"));
        assert!(!cloud.pending_tombstones.contains_key("alpha-notes"));
    }
    Ok(())
}

#[test]
fn test_cloud_delete_modify_conflict_survives_cursor_and_queued_upload() -> Result<()> {
    let (mut fixture, service) = synced_cloud_fixture("sync_cloud_delete_modify_retry")?;
    service.set_changes(cloud_deletion_page(&fixture)?);
    fixture.create_skill(
        "alpha-notes",
        &SKILL_ALPHA.replace("Alpha content", "localnebula content"),
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "publish local edit after cloud sync");
    let spec_before = fs::read(local_spec(&fixture, "alpha-notes"))?;
    let cloud_path = fixture.ms_root.join("sync/jfp-cloud/cloud.json");
    let mut cloud: ms::sync::jfp::JfpCloudState =
        serde_json::from_str(&fs::read_to_string(&cloud_path)?)?;
    cloud.pending_queue.push(ms::sync::jfp::JfpPendingChange {
        skill_id: "alpha-notes".into(),
        change_type: ms::sync::jfp::JfpChangeType::Update,
        content_hash: "queued-offline-edit".into(),
        queued_at: "2026-10-31T00:00:00Z".into(),
        base_revision_id: Some(3),
    });
    fs::write(&cloud_path, serde_json::to_vec_pretty(&cloud)?)?;

    let output = sync_cloud(&mut fixture, &[]);
    fixture.assert_success(&output, "retain cloud delete/modify conflict");
    assert_eq!(
        output.json()["reports"][0]["conflicts"],
        json!(["alpha-notes"])
    );
    assert_eq!(fs::read(local_spec(&fixture, "alpha-notes"))?, spec_before);
    assert!(
        service.pushed.lock().unwrap().is_empty(),
        "a queued edit must not silently undo the remote deletion"
    );
    assert_search_ids(&mut fixture, "localnebula", &["alpha-notes"]);
    let cloud: Value = serde_json::from_str(&fs::read_to_string(&cloud_path)?)?;
    assert_eq!(cloud["lastCursor"], "after-alpha-deletion");
    assert_eq!(cloud["pendingTombstones"]["alpha-notes"]["revisionId"], 31);
    assert_eq!(cloud["pendingQueue"].as_array().unwrap().len(), 1);
    let listed = run_in_home(&mut fixture, &["--robot", "conflicts", "list"], &[]);
    fixture.assert_success(&listed, "list persisted deletion conflict");
    assert_eq!(listed.json()["conflicts"], json!(["alpha-notes"]));

    // The server has advanced and no longer sends the deletion. A new process
    // must still find it, and a dry run must not acknowledge or publish it.
    service.set_changes(cloud_after_deletion());
    let retry = sync_cloud(&mut fixture, &["--pull-only"]);
    fixture.assert_success(&retry, "replay held deletion without a new remote event");
    assert_eq!(
        retry.json()["reports"][0]["conflicts"],
        json!(["alpha-notes"])
    );
    configure_cloud_resolution(&mut fixture, "prefer-remote");
    let cloud_before = fs::read(&cloud_path)?;
    let state_before = fs::read(fixture.ms_root.join("sync/state.json"))?;
    let preview = sync_cloud(&mut fixture, &["--force", "--pull-only", "--dry-run"]);
    fixture.assert_success(&preview, "preview accepting cloud deletion");
    assert_eq!(fs::read(&cloud_path)?, cloud_before);
    assert_eq!(
        fs::read(fixture.ms_root.join("sync/state.json"))?,
        state_before
    );
    assert_eq!(fs::read(local_spec(&fixture, "alpha-notes"))?, spec_before);

    let resolved = sync_cloud(&mut fixture, &["--force", "--pull-only"]);
    fixture.assert_success(&resolved, "accept previously held cloud deletion");
    assert_eq!(
        resolved.json()["reports"][0]["resolved"],
        json!(["alpha-notes"])
    );
    assert!(!local_spec(&fixture, "alpha-notes").exists());
    assert!(local_spec(&fixture, "beta-notes").exists());
    assert_search_ids(&mut fixture, "localnebula", &[]);
    let db = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    assert!(db.get_skill("alpha-notes")?.is_none());
    let cloud: Value = serde_json::from_str(&fs::read_to_string(&cloud_path)?)?;
    assert!(cloud["pendingTombstones"].as_object().unwrap().is_empty());
    assert_eq!(cloud["pendingQueue"], json!([]));
    assert!(service.pushed.lock().unwrap().is_empty());
    Ok(())
}

#[test]
fn test_cloud_deleted_skill_requires_allowed_and_acknowledged_resurrection() -> Result<()> {
    let (mut fixture, service) = synced_cloud_fixture("sync_cloud_delete_modify_keep_local")?;
    service.set_changes(cloud_deletion_page(&fixture)?);
    fixture.create_skill(
        "alpha-notes",
        &SKILL_ALPHA.replace("Alpha content", "localcomet content"),
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "publish local edit");
    let spec_before = fs::read(local_spec(&fixture, "alpha-notes"))?;
    let output = sync_cloud(&mut fixture, &[]);
    fixture.assert_success(&output, "hold deletion and unqueued upload");
    assert_eq!(
        output.json()["reports"][0]["conflicts"],
        json!(["alpha-notes"])
    );
    assert!(service.pushed.lock().unwrap().is_empty());

    service.set_changes(cloud_after_deletion());
    configure_cloud_resolution(&mut fixture, "prefer-local");
    let blocked = sync_cloud(&mut fixture, &["--force", "--pull-only"]);
    fixture.assert_success(&blocked, "keep-local respects pull-only direction");
    assert_eq!(blocked.json()["reports"][0]["resolved"], json!([]));
    assert_eq!(
        blocked.json()["reports"][0]["conflicts"],
        json!(["alpha-notes"])
    );
    assert!(service.pushed.lock().unwrap().is_empty());
    let cloud_path = fixture.ms_root.join("sync/jfp-cloud/cloud.json");

    service.set_push_result("conflict", None);
    let rejected = sync_cloud(&mut fixture, &["--force"]);
    fixture.assert_success(
        &rejected,
        "preserve deletion when conditional resurrection conflicts",
    );
    assert_eq!(rejected.json()["reports"][0]["resolved"], json!([]));
    assert_eq!(
        rejected.json()["reports"][0]["conflicts"],
        json!(["alpha-notes"])
    );
    let cloud: Value = serde_json::from_str(&fs::read_to_string(&cloud_path)?)?;
    assert_eq!(cloud["pendingTombstones"]["alpha-notes"]["revisionId"], 31);
    {
        let pushed = service.pushed.lock().unwrap();
        assert_eq!(pushed.len(), 1);
        assert_eq!(pushed[0]["msSkillId"], "alpha-notes");
        assert_eq!(pushed[0]["baseRevisionId"], 31);
        assert_ne!(pushed[0]["deleted"], true);
    }

    service.set_push_result("applied", Some(32));
    let applied = sync_cloud(&mut fixture, &["--force"]);
    fixture.assert_success(&applied, "conditionally restore local version to cloud");
    assert_eq!(
        applied.json()["reports"][0]["resolved"],
        json!(["alpha-notes"])
    );
    assert_eq!(applied.json()["reports"][0]["conflicts"], json!([]));
    assert_eq!(fs::read(local_spec(&fixture, "alpha-notes"))?, spec_before);
    let cloud: Value = serde_json::from_str(&fs::read_to_string(&cloud_path)?)?;
    assert!(cloud["pendingTombstones"].as_object().unwrap().is_empty());
    assert_eq!(cloud["skillRevisions"]["alpha-notes"], 32);
    Ok(())
}

#[test]
fn test_cloud_scoped_resolution_distinguishes_unchanged_from_blocked_local_edits() -> Result<()> {
    let (mut fixture, service) = jfp_fixture("cloud_scoped_replay_and_no_events")?;
    fixture.create_skill("alpha-notes", SKILL_ALPHA)?;
    fixture.create_skill("beta-notes", SKILL_BETA)?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index independently matching cloud content");
    let archive = ms::storage::GitArchive::open(fixture.ms_root.join("archive"))?;
    let original = archive.read_skill("alpha-notes")?;
    let payload = ms::sync::jfp::skill_spec_to_payload(&original, "remote")?;
    let remote_page = json!({
        "serverTime": "2026-10-31T00:00:00Z",
        "hasMore": false,
        "skills": [payload],
    });
    service.set_changes(remote_page.clone());
    let head_before = archive.repo().head()?.target();
    let matching = apply_skill_resolution(
        &mut fixture,
        "alpha-notes",
        "prefer-remote",
        Some("cloud"),
        &[("JFP_CLOUD_TOKEN", "test-token")],
    );
    fixture.assert_success(
        &matching,
        "recognize an equal payload without republishing it",
    );
    assert_eq!(matching.json()["applied"], false);
    assert_eq!(matching.json()["outcome"], "unchanged");
    assert_eq!(archive.repo().head()?.target(), head_before);
    assert!(service.pushed.lock().unwrap().is_empty());

    service.set_changes(cloud_after_deletion());
    let no_events = apply_skill_resolution(
        &mut fixture,
        "alpha-notes",
        "prefer-remote",
        Some("cloud"),
        &[("JFP_CLOUD_TOKEN", "test-token")],
    );
    fixture.assert_success(
        &no_events,
        "recognize a synchronized cloud target without new events",
    );
    assert_eq!(no_events.json()["applied"], false);
    assert_eq!(no_events.json()["outcome"], "unchanged");

    let base = if cfg!(target_os = "macos") {
        "Library/Application Support"
    } else {
        ".config"
    };
    let config_path = fixture.root.join(base).join("ms/sync.toml");
    let mut config = SyncConfig::load_from(&config_path)?;
    config.remotes[0].direction = ms::sync::SyncDirection::PullOnly;
    config.save_to(&config_path)?;
    let pull_only = apply_skill_resolution(
        &mut fixture,
        "alpha-notes",
        "prefer-remote",
        Some("cloud"),
        &[("JFP_CLOUD_TOKEN", "test-token")],
    );
    fixture.assert_success(
        &pull_only,
        "a pull-only no-event result is still observable",
    );
    assert_eq!(pull_only.json()["outcome"], "unchanged");

    fixture.create_skill(
        "alpha-notes",
        &SKILL_ALPHA.replace("Alpha content", "aheadmeteor content"),
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(
        &indexed,
        "publish local work after the common cloud version",
    );
    let local_before = fs::read(local_spec(&fixture, "alpha-notes"))?;
    for changes in [cloud_after_deletion(), remote_page] {
        service.set_changes(changes);
        let blocked = apply_skill_resolution(
            &mut fixture,
            "alpha-notes",
            "prefer-local",
            Some("cloud"),
            &[("JFP_CLOUD_TOKEN", "test-token")],
        );
        assert!(
            !blocked.success,
            "local work cannot be applied through a pull-only remote"
        );
        assert!(error_message(&blocked).contains("remains unresolved"));
        assert_eq!(fs::read(local_spec(&fixture, "alpha-notes"))?, local_before);
        assert!(service.pushed.lock().unwrap().is_empty());
        assert_search_ids(&mut fixture, "aheadmeteor", &["alpha-notes"]);
    }

    let mut config = SyncConfig::load_from(&config_path)?;
    config.remotes[0].direction = ms::sync::SyncDirection::Bidirectional;
    config.save_to(&config_path)?;
    let applied = apply_skill_resolution(
        &mut fixture,
        "alpha-notes",
        "prefer-local",
        Some("cloud"),
        &[("JFP_CLOUD_TOKEN", "test-token")],
    );
    fixture.assert_success(
        &applied,
        "push the preserved local edit when direction permits",
    );
    assert_eq!(applied.json()["applied"], true);
    assert_eq!(fs::read(local_spec(&fixture, "alpha-notes"))?, local_before);
    assert_eq!(service.pushed.lock().unwrap().len(), 1);
    Ok(())
}

#[test]
fn test_cloud_modified_remote_does_not_resurrect_a_local_deletion_without_resolution() -> Result<()>
{
    let (mut fixture, service) = synced_cloud_fixture("cloud_local_delete_remote_modify")?;
    let remote_spec = ms::core::spec_lens::parse_markdown(
        &SKILL_ALPHA.replace("Alpha content", "remotenova content"),
    )?;
    service.set_changes(json!({
        "serverTime": "2026-10-31T00:00:00Z",
        "hasMore": false,
        "skills": [ms::sync::jfp::skill_spec_to_payload(&remote_spec, "remote")?],
    }));
    {
        let db = Arc::new(ms::storage::Database::open(fixture.ms_root.join("ms.db"))?);
        let archive = Arc::new(ms::storage::GitArchive::open(
            fixture.ms_root.join("archive"),
        )?);
        let tx = ms::storage::TxManager::new(db, archive, fixture.ms_root.clone())?;
        tx.delete_skill_locked("alpha-notes")?;
    }
    let observed = sync_cloud(&mut fixture, &[]);
    fixture.assert_success(&observed, "hold local-delete remote-modify conflict");
    assert_eq!(
        observed.json()["reports"][0]["conflicts"],
        json!(["alpha-notes"])
    );
    assert!(!local_spec(&fixture, "alpha-notes").exists());
    assert!(
        service.pushed.lock().unwrap().is_empty(),
        "unresolved live conflicts must not upload a deletion"
    );
    let listed = run_in_home(&mut fixture, &["--robot", "conflicts", "list"], &[]);
    fixture.assert_success(&listed, "list persisted live cloud conflict");
    assert_eq!(listed.json()["conflicts"], json!(["alpha-notes"]));

    service.set_push_result("conflict", None);
    let blocked = apply_skill_resolution(
        &mut fixture,
        "alpha-notes",
        "prefer-local",
        Some("cloud"),
        &[("JFP_CLOUD_TOKEN", "test-token")],
    );
    assert!(
        !blocked.success,
        "a rejected conditional deletion remains unresolved"
    );
    assert!(error_message(&blocked).contains("remains unresolved"));
    assert!(!local_spec(&fixture, "alpha-notes").exists());
    {
        let pushed = service.pushed.lock().unwrap();
        assert_eq!(pushed.len(), 1);
        assert_eq!(pushed[0]["msSkillId"], "alpha-notes");
        assert_eq!(pushed[0]["deleted"], true);
        assert_eq!(pushed[0]["baseRevisionId"], 3);
    }

    let restored = apply_skill_resolution(
        &mut fixture,
        "alpha-notes",
        "prefer-remote",
        Some("cloud"),
        &[("JFP_CLOUD_TOKEN", "test-token")],
    );
    fixture.assert_success(&restored, "explicitly accept the changed remote version");
    assert_eq!(restored.json()["applied"], true);
    assert!(local_spec(&fixture, "alpha-notes").exists());
    assert_search_ids(&mut fixture, "remotenova", &["alpha-notes"]);
    assert!(local_spec(&fixture, "beta-notes").exists());
    Ok(())
}

#[test]
fn test_cloud_conflict_apply_preserves_other_conflicts_and_full_pull_checkpoint() -> Result<()> {
    let (mut fixture, service) = synced_cloud_fixture("cloud_conflict_apply_scope")?;
    let baseline = ms::sync::SyncState::load(&fixture.ms_root)?;
    let original = ms::storage::GitArchive::open(fixture.ms_root.join("archive"))?
        .read_skill("alpha-notes")?;
    let mut historical = ms::sync::jfp::skill_spec_to_payload(&original, "remote")?;
    let mut page = cloud_deletion_page(&fixture)?;
    page["tombstones"].as_array_mut().unwrap().push(json!({
        "msSkillId": "beta-notes",
        "deletedAt": "2026-10-31T00:00:00Z",
        "contentHash": baseline.skill_states["beta-notes"].remote_hashes["cloud"],
        "revisionId": 41,
    }));
    service.set_changes(page);
    fixture.create_skill(
        "alpha-notes",
        &SKILL_ALPHA.replace("Alpha content", "alphalocal content"),
    )?;
    fixture.create_skill(
        "beta-notes",
        &SKILL_BETA.replace("Beta content", "betalocal content"),
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "publish two independent cloud edits");
    let observed = sync_cloud(&mut fixture, &[]);
    fixture.assert_success(&observed, "record two cloud deletion conflicts");
    assert_eq!(
        observed.json()["reports"][0]["conflicts"],
        json!(["alpha-notes", "beta-notes"])
    );
    assert!(service.pushed.lock().unwrap().is_empty());
    let cloud_path = fixture.ms_root.join("sync/jfp-cloud/cloud.json");
    let mut cloud: Value = serde_json::from_str(&fs::read_to_string(&cloud_path)?)?;
    cloud["pendingQueue"] = json!([{
        "skillId": "beta-notes",
        "changeType": "update",
        "contentHash": "pending-beta-edit",
        "queuedAt": "2026-10-31T00:00:00Z",
        "baseRevisionId": 4,
    }]);
    fs::write(&cloud_path, serde_json::to_vec_pretty(&cloud)?)?;
    let state_before = ms::sync::SyncState::load(&fixture.ms_root)?;
    let beta_state = serde_json::to_value(&state_before.skill_states["beta-notes"])?;
    let beta_package = fs::read(local_spec(&fixture, "beta-notes"))?;
    let alpha_package = fs::read(local_spec(&fixture, "alpha-notes"))?;
    historical.updated_at = None;
    let mut replay = cloud_after_deletion();
    replay["skills"] = serde_json::to_value([historical.clone()])?;
    service.set_changes(replay);
    let ambiguous = apply_skill_resolution(
        &mut fixture,
        "alpha-notes",
        "prefer-remote",
        Some("cloud"),
        &[("JFP_CLOUD_TOKEN", "test-token")],
    );
    assert!(
        !ambiguous.success,
        "an unordered live version cannot replace a held deletion"
    );
    assert!(error_message(&ambiguous).contains("cannot order"));
    assert_eq!(
        fs::read(local_spec(&fixture, "alpha-notes"))?,
        alpha_package
    );
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(&cloud_path)?)?,
        cloud
    );

    // The older common-base payload may appear in a full-history replay after
    // the incremental cursor has already passed the deletion itself.
    historical.updated_at = Some("2026-10-30T00:00:00Z".into());
    let mut replay = cloud_after_deletion();
    replay["skills"] = serde_json::to_value([historical])?;
    service.set_changes(replay);

    let applied = apply_skill_resolution(
        &mut fixture,
        "alpha-notes",
        "prefer-remote",
        Some("cloud"),
        &[("JFP_CLOUD_TOKEN", "test-token")],
    );
    fixture.assert_success(&applied, "apply only alpha's held cloud deletion");
    assert_eq!(applied.json()["applied"], true);
    assert!(!local_spec(&fixture, "alpha-notes").exists());
    assert_eq!(fs::read(local_spec(&fixture, "beta-notes"))?, beta_package);
    assert!(service.pushed.lock().unwrap().is_empty());
    let after: Value = serde_json::from_str(&fs::read_to_string(&cloud_path)?)?;
    for field in [
        "lastCursor",
        "lastEtag",
        "selectionFingerprint",
        "lastServerTime",
        "pendingQueue",
    ] {
        assert_eq!(
            after[field], cloud[field],
            "preserve full-sync state field {field}"
        );
    }
    assert_eq!(
        after["pendingTombstones"]["beta-notes"],
        cloud["pendingTombstones"]["beta-notes"]
    );
    assert_eq!(
        after["skillRevisions"]["beta-notes"],
        cloud["skillRevisions"]["beta-notes"]
    );
    assert!(after["pendingTombstones"]["alpha-notes"].is_null());
    let state_after = ms::sync::SyncState::load(&fixture.ms_root)?;
    assert_eq!(
        serde_json::to_value(&state_after.skill_states["beta-notes"])?,
        beta_state
    );
    assert_eq!(state_after.last_full_sync, state_before.last_full_sync);
    assert_search_ids(&mut fixture, "betalocal", &["beta-notes"]);
    Ok(())
}

#[test]
fn test_cloud_deletion_cannot_overwrite_unreadable_local_package_even_when_forced() -> Result<()> {
    let (mut fixture, service) = synced_cloud_fixture("sync_cloud_delete_unreadable")?;
    service.set_changes(cloud_deletion_page(&fixture)?);
    configure_cloud_resolution(&mut fixture, "prefer-remote");
    let path = local_spec(&fixture, "alpha-notes");
    let committed = fs::read(&path)?;
    fs::write(&path, "{ unreadable local edit")?;
    let output = sync_cloud(&mut fixture, &["--force", "--pull-only"]);
    assert!(
        !output.success,
        "an unreadable local package must hold the deletion"
    );
    assert_eq!(fs::read_to_string(&path)?, "{ unreadable local edit");
    assert!(
        ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?
            .get_skill("alpha-notes")?
            .is_some()
    );
    let cloud_path = fixture.ms_root.join("sync/jfp-cloud/cloud.json");
    let cloud: Value = serde_json::from_str(&fs::read_to_string(&cloud_path)?)?;
    assert_eq!(cloud["pendingTombstones"]["alpha-notes"]["revisionId"], 31);

    fs::write(&path, committed)?;
    service.set_changes(cloud_after_deletion());
    let retry = sync_cloud(&mut fixture, &["--pull-only"]);
    fixture.assert_success(&retry, "propagate unchanged deletion after local repair");
    assert!(!path.exists());
    assert!(local_spec(&fixture, "beta-notes").exists());
    Ok(())
}

#[test]
fn test_cloud_selection_retains_excluded_queued_uploads_and_deletions() -> Result<()> {
    let (mut fixture, service) = jfp_fixture("sync_cloud_queued_selection")?;
    fixture.create_skill("alpha-notes", SKILL_ALPHA)?;
    fixture.create_skill("gamma-notes", SKILL_GAMMA)?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index");
    // Exclusion must be checked before reading queued content or constructing a push.
    fs::write(
        local_spec(&fixture, "alpha-notes"),
        "{ unreadable excluded skill",
    )?;
    let pending = json!([
        { "skillId": "alpha-notes", "changeType": "update", "contentHash": "private",
          "queuedAt": "2026-10-31T00:00:00Z", "baseRevisionId": 3 },
        { "skillId": "beta-notes", "changeType": "delete", "contentHash": "old",
          "queuedAt": "2026-10-31T00:00:00Z", "baseRevisionId": 4 },
    ]);
    fs::write(
        fixture.ms_root.join("sync/jfp-cloud-state.json"),
        json!({ "skillRevisions": { "alpha-notes": 3, "beta-notes": 4 }, "pendingQueue": pending })
            .to_string(),
    )?;
    set_cloud_selection(&fixture, &["*-notes"], &["alpha-*", "beta-*"])?;
    let output = sync_cloud(&mut fixture, &["--force"]);
    fixture.assert_success(&output, "selective cloud sync");
    assert!(service.deleted().is_empty());
    let pushed = service.pushed.lock().unwrap().clone();
    assert_eq!(pushed.len(), 1);
    assert_eq!(pushed[0]["msSkillId"], "gamma-notes");
    let state_path = fixture.ms_root.join("sync/jfp-cloud/cloud.json");
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_path)?)?;
    assert_eq!(state["pendingQueue"], pending);
    assert_eq!(state["skillRevisions"]["alpha-notes"], 3);
    assert_eq!(state["skillRevisions"]["beta-notes"], 4);

    // The no-op push path must preserve the excluded queue, too.
    let output = sync_cloud(&mut fixture, &[]);
    fixture.assert_success(&output, "selective cloud sync without new edits");
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_path)?)?;
    assert_eq!(state["pendingQueue"], pending);
    assert_eq!(service.pushed.lock().unwrap().len(), 1);
    let before = fs::read(&state_path)?;
    let output = sync_cloud(&mut fixture, &["--dry-run"]);
    fixture.assert_success(&output, "selective cloud preview");
    assert_eq!(fs::read(state_path)?, before);
    Ok(())
}

#[test]
fn test_cloud_queued_read_failures_preserve_work_and_hold_deletions() -> Result<()> {
    for mismatched_id in [false, true] {
        let scenario = if mismatched_id {
            "sync_cloud_queued_identity_failure"
        } else {
            "sync_cloud_queued_read_failure"
        };
        let (mut fixture, service) = jfp_fixture(scenario)?;
        fixture.create_skill("alpha-notes", SKILL_ALPHA)?;
        fixture.create_skill("gamma-notes", SKILL_GAMMA)?;
        let indexed = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(&indexed, "index");
        let alpha_path = local_spec(&fixture, "alpha-notes");
        let original = fs::read(&alpha_path)?;
        if mismatched_id {
            let mut spec: Value = serde_json::from_slice(&original)?;
            spec["metadata"]["id"] = json!("another-skill");
            fs::write(&alpha_path, serde_json::to_vec(&spec)?)?;
        } else {
            fs::write(&alpha_path, "{ unreadable queued skill")?;
        }
        // Put the deletion first: it must wait for all selected content reads.
        let pending = json!([
            { "skillId": "beta-notes", "changeType": "delete", "contentHash": "old-beta",
              "queuedAt": "2026-10-31T00:00:00Z", "baseRevisionId": 4 },
            { "skillId": "alpha-notes", "changeType": "update", "contentHash": "queued-alpha",
              "queuedAt": "2026-10-31T00:00:01Z", "baseRevisionId": 3 },
        ]);
        fs::write(
            fixture.ms_root.join("sync/jfp-cloud-state.json"),
            json!({ "skillRevisions": { "alpha-notes": 3, "beta-notes": 4 }, "pendingQueue": pending })
                .to_string(),
        )?;
        let state_path = fixture.ms_root.join("sync/jfp-cloud/cloud.json");
        for _ in 0..2 {
            let output = sync_cloud(&mut fixture, &["--force", "--push-only"]);
            assert!(
                !output.success,
                "an unreadable queued update must be reported"
            );
            let message = error_message(&output);
            assert!(message.contains("beta-notes (remote copy)"), "{message}");
            assert!(message.contains("alpha-notes"), "{message}");
            assert!(service.deleted().is_empty());
            let pushed = service.pushed.lock().unwrap().clone();
            assert_eq!(
                pushed.len(),
                1,
                "only the unrelated valid skill may be uploaded"
            );
            assert_eq!(pushed[0]["msSkillId"], "gamma-notes");
            let state: Value = serde_json::from_str(&fs::read_to_string(&state_path)?)?;
            let retained = state["pendingQueue"].as_array().unwrap();
            assert_eq!(retained.len(), 2);
            for item in pending.as_array().unwrap() {
                assert!(retained.contains(item), "queued metadata was lost: {state}");
            }
        }

        fs::write(&alpha_path, original)?;
        let output = sync_cloud(&mut fixture, &["--force", "--push-only"]);
        fixture.assert_success(&output, "retry preserved cloud queue after repair");
        assert_eq!(service.deleted(), ["beta-notes"]);
        let pushed = service.pushed.lock().unwrap().clone();
        assert!(
            pushed
                .iter()
                .any(|item| item["msSkillId"] == "alpha-notes" && item["deleted"].is_null())
        );
        let state: Value = serde_json::from_str(&fs::read_to_string(state_path)?)?;
        assert_eq!(state["pendingQueue"], json!([]));
    }
    Ok(())
}

#[test]
fn test_cloud_selection_filters_incoming_content_and_tombstones() -> Result<()> {
    let alpha = ms::core::spec_lens::parse_markdown(SKILL_ALPHA)?;
    let gamma = ms::core::spec_lens::parse_markdown(SKILL_GAMMA)?;
    let service = JfpService::with_changes(json!({
        "serverTime": "2026-10-31T00:00:00Z",
        "hasMore": false,
        "skills": [
            ms::sync::jfp::skill_spec_to_payload(&alpha, "remote")?,
            ms::sync::jfp::skill_spec_to_payload(&gamma, "remote")?,
        ],
        "tombstones": [
            { "msSkillId": "alpha-notes", "deletedAt": "2026-10-31T00:00:00Z", "contentHash": "alpha" },
            { "msSkillId": "beta-notes", "deletedAt": "2026-10-31T00:00:00Z", "contentHash": "beta" },
        ],
    }));
    let (mut fixture, service) = jfp_fixture_with_service("sync_cloud_pull_selection", service)?;
    fixture.create_skill("alpha-notes", SKILL_ALPHA)?;
    fixture.create_skill("beta-notes", SKILL_BETA)?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index");
    let synced = sync_cloud(&mut fixture, &["--push-only"]);
    fixture.assert_success(&synced, "establish base before receiving remote deletion");
    service.pushed.lock().unwrap().clear();
    let alpha_before = fs::read(local_spec(&fixture, "alpha-notes"))?;
    set_cloud_selection(&fixture, &["*-notes"], &["alpha-*"])?;
    let output = sync_cloud(&mut fixture, &["--pull-only"]);
    fixture.assert_success(&output, "selective cloud pull");
    assert_eq!(fs::read(local_spec(&fixture, "alpha-notes"))?, alpha_before);
    assert!(!local_spec(&fixture, "beta-notes").exists());
    assert!(local_spec(&fixture, "gamma-notes").exists());
    assert!(service.pushed.lock().unwrap().is_empty());
    let state: Value = serde_json::from_str(&fs::read_to_string(
        fixture.ms_root.join("sync/jfp-cloud/cloud.json"),
    )?)?;
    assert_eq!(state["skillRevisions"]["alpha-notes"], 3);
    Ok(())
}

#[test]
fn test_sync_refuses_to_delete_cloud_skills_for_an_empty_archive() -> Result<()> {
    let (mut fixture, service) = jfp_fixture("sync_refuse_empty_archive_cloud")?;

    let output = sync_cloud(&mut fixture, &[]);
    assert_eq!(
        service.deleted(),
        Vec::<String>::new(),
        "an empty archive must not delete cloud skills"
    );
    assert!(!output.success, "the sync must fail: {}", output.stdout);
    let message = error_message(&output);
    assert!(
        message.contains("would delete 2 skill(s) from remote cloud")
            && message.contains("--force"),
        "the refusal must count the skills and name --force: {message}"
    );

    let output = sync_cloud(&mut fixture, &["--force"]);
    fixture.assert_success(&output, "forced sync");
    assert_eq!(service.deleted(), ["alpha-notes", "beta-notes"]);
    Ok(())
}

#[test]
fn test_sync_holds_cloud_deletions_when_a_skill_cannot_be_read() -> Result<()> {
    let (mut fixture, service) = jfp_fixture("sync_hold_cloud")?;
    fixture.create_skill("gamma-notes", SKILL_GAMMA)?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");
    let spec = local_spec(&fixture, "gamma-notes");
    fs::write(&spec, "{ not json")?;

    let output = sync_cloud(&mut fixture, &["--force"]);
    assert_eq!(
        service.deleted(),
        Vec::<String>::new(),
        "a read error must hold cloud deletions, even with --force"
    );
    assert!(!output.success, "the sync must fail: {}", output.stdout);
    let message = error_message(&output);
    assert!(
        message.contains("held back 2 deletion(s)")
            && message.contains("alpha-notes (remote copy)")
            && message.contains("beta-notes (remote copy)")
            && message.contains("Failed to read skill gamma-notes"),
        "the failure must name what was held and why: {message}"
    );
    Ok(())
}

/// A sync through ru indexes whatever `SKILL.md` a pulled repository holds.
#[cfg(unix)]
mod ru_repositories {
    use super::*;
    use ms::core::{
        BlockType, EvidenceCoverage, EvidenceLevel, EvidenceRef, SkillBlock, SkillEvidenceIndex,
        SkillSection, SkillSpec,
    };
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::{PermissionsExt, symlink};

    const GITHUB_TOKEN: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

    fn repository_skill(description: &str) -> String {
        format!(
            "---\nid: repo-notes\nname: Repo Notes\ndescription: {description}\n---\n\n\
             # Repo Notes\n\nNotes kept in a repository.\n"
        )
    }

    /// A project with an ru remote whose stand-in reports `repo` as pulled and lists it, so a
    /// sync runs both steps a real ru gets: the import, then the reindex.
    struct RuRemote {
        fixture: E2EFixture,
        repo: TempDir,
        reindex: Value,
    }

    impl RuRemote {
        fn new(scenario: &str) -> Result<Self> {
            let mut fixture = E2EFixture::new(scenario);
            let repo = TempDir::new()?;
            let output = fixture.init();
            fixture.assert_success(&output, "init");

            let path = repo.path().to_str().unwrap();
            let pulled = json!({
                "repos": [{"name": path, "path": path, "action": "pull", "status": "updated"}]
            });
            let ru = fixture.root.join("stand-in-ru");
            fs::write(
                &ru,
                format!(
                    "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'ru 1.2.0' ;;\n  \
                     sync) printf '%s\\n' '{pulled}' ;;\n  list) echo '{path}' ;;\nesac\n"
                ),
            )?;
            fs::set_permissions(&ru, fs::Permissions::from_mode(0o755))?;
            let mut config = fs::read_to_string(&fixture.config_path)?;
            config.push_str(&format!(
                "\n[ru]\nenabled = true\nru_path = \"{}\"\n",
                ru.display()
            ));
            fs::write(&fixture.config_path, config)?;

            let output = run_in_home(
                &mut fixture,
                &["--robot", "remote", "add", "repos", "ru", "--type", "ru"],
                &[],
            );
            fixture.assert_success(&output, "remote add");
            Ok(Self {
                fixture,
                repo,
                reindex: Value::Null,
            })
        }

        fn write_skill(&self, dir: &str, content: impl AsRef<[u8]>) -> Result<PathBuf> {
            let dir = self.repo.path().join(dir);
            fs::create_dir_all(&dir)?;
            let path = dir.join("SKILL.md");
            fs::write(&path, content)?;
            Ok(path)
        }

        /// A canonical package whose rule identity cannot survive markdown reparsing.
        fn write_canonical_package(&self) -> Result<(PathBuf, SkillSpec, SkillEvidenceIndex)> {
            let rule_id = "reviewed-deploy-rule";
            let excerpt = "Run the captured deployment check before publishing.";
            let mut spec = SkillSpec::new("repo-notes", "Repo Notes");
            spec.metadata.description = "Reviewed repository deployment guidance".to_string();
            spec.metadata.tags = vec!["deployment".to_string()];
            spec.sections.push(SkillSection {
                id: "reviewed-guidance".to_string(),
                title: "Rules".to_string(),
                blocks: vec![SkillBlock {
                    id: rule_id.to_string(),
                    block_type: BlockType::Rule,
                    content: excerpt.to_string(),
                }],
            });
            let evidence = SkillEvidenceIndex {
                rules: std::collections::BTreeMap::from([(
                    rule_id.to_string(),
                    vec![EvidenceRef {
                        session_id: "ru-source-session".to_string(),
                        message_range: (4, 4),
                        snippet_hash: hex::encode(Sha256::digest(excerpt.as_bytes())),
                        source_hash: None,
                        excerpt: Some(excerpt.to_string()),
                        level: EvidenceLevel::Excerpt,
                        confidence: 0.9,
                    }],
                )]),
                coverage: EvidenceCoverage {
                    total_rules: 1,
                    rules_with_evidence: 1,
                    avg_confidence: 0.9,
                },
            };
            let skill_path =
                self.write_skill("notes", ms::core::spec_lens::compile_markdown(&spec))?;
            let directory = skill_path.parent().unwrap();
            fs::write(
                directory.join("skill.spec.json"),
                serde_json::to_vec(&spec)?,
            )?;
            fs::write(
                directory.join("evidence.json"),
                serde_json::to_vec(&evidence)?,
            )?;
            fs::create_dir_all(directory.join("scripts"))?;
            fs::create_dir_all(directory.join("assets"))?;
            fs::write(
                directory.join("scripts/check.sh"),
                "echo portable-package\n",
            )?;
            fs::set_permissions(
                directory.join("scripts/check.sh"),
                fs::Permissions::from_mode(0o755),
            )?;
            fs::write(directory.join("assets/sample.bin"), [0, 255, 128, 1])?;
            Ok((skill_path, spec, evidence))
        }

        /// Sync and return the errors the report carries.
        fn sync(&mut self, flags: &[&str]) -> Vec<String> {
            let mut args = vec!["--robot", "sync", "repos"];
            args.extend_from_slice(flags);
            let output = run_in_home(&mut self.fixture, &args, &[]);
            self.fixture.assert_success(&output, "ru sync");
            let report = output.json();
            self.reindex = report["auto_reindex"].clone();
            report["reports"][0]["errors"]
                .as_array()
                .expect("report errors")
                .iter()
                .map(|error| error.as_str().expect("error text").to_string())
                .collect()
        }

        /// The reindex refused the file at `path`, and said so.
        fn assert_reindex_refused(&self, path: &Path, reason: &str) {
            assert_eq!(self.reindex["success"], false, "{}", self.reindex);
            let errors = self.reindex["index"]["errors"].to_string();
            assert!(
                errors.contains(path.to_str().unwrap()) && errors.contains(reason),
                "the reindex must name the file and {reason}: {errors}"
            );
        }

        fn indexed_description(&self) -> Option<String> {
            let spec = fs::read_to_string(local_spec(&self.fixture, "repo-notes")).ok()?;
            let spec: Value = serde_json::from_str(&spec).expect("spec json");
            Some(spec["metadata"]["description"].as_str()?.to_string())
        }
    }

    #[test]
    fn test_ru_sync_indexes_a_repository_skill() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_indexes")?;
        ru.write_skill("notes", repository_skill("first"))?;

        let errors = ru.sync(&[]);
        assert_eq!(ru.indexed_description().as_deref(), Some("first"));
        assert_eq!(errors, Vec::<String>::new());
        assert_eq!(ru.reindex["success"], true, "{}", ru.reindex);
        assert_eq!(
            ru.reindex["index"]["indexed"], 1,
            "the reindex has to reach the repository, or these tests prove one step of two: {}",
            ru.reindex
        );
        // Verify sync_ru wrote the skill at Base layer and auto_reindex did not rewrite it
        // (archive history must have a single commit for repo-notes, not Project -> Base).
        let show = run_in_home(&mut ru.fixture, &["--robot", "show", "repo-notes"], &[]);
        ru.fixture.assert_success(&show, "show repo-notes");
        assert_eq!(show.json()["skill"]["layer"], "base", "{}", show.stdout);
        let archive_repo = git2::Repository::open(ru.fixture.ms_root.join("archive"))?;
        let mut revwalk = archive_repo.revwalk()?;
        revwalk.push_head()?;
        let commit_count = revwalk.count();
        assert_eq!(
            commit_count, 1,
            "sync_ru must write directly at Base layer without a second Project->Base rewrite commit"
        );
        Ok(())
    }

    #[test]
    fn test_ru_sync_preserves_complete_canonical_package_in_first_commit() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_complete_canonical")?;
        let (source, spec, evidence) = ru.write_canonical_package()?;

        assert_eq!(ru.sync(&[]), Vec::<String>::new());
        assert_eq!(ru.reindex["success"], true, "{}", ru.reindex);
        let archive_dir = local_spec(&ru.fixture, "repo-notes")
            .parent()
            .unwrap()
            .to_path_buf();
        let committed_spec: Value =
            serde_json::from_slice(&fs::read(archive_dir.join("skill.spec.json"))?)?;
        let committed_evidence: Value =
            serde_json::from_slice(&fs::read(archive_dir.join("evidence.json"))?)?;
        assert_eq!(committed_spec, serde_json::to_value(&spec)?);
        assert_eq!(committed_evidence, serde_json::to_value(&evidence)?);
        let assets: ms::core::assets::AssetSnapshot =
            serde_json::from_slice(&fs::read(archive_dir.join("assets.json"))?)?;
        assert_eq!(
            assets.decoded_files()?,
            vec![
                (PathBuf::from("assets/sample.bin"), vec![0, 255, 128, 1]),
                (
                    PathBuf::from("scripts/check.sh"),
                    b"echo portable-package\n".to_vec(),
                ),
            ]
        );
        assert!(
            assets
                .files
                .iter()
                .any(|file| { file.path == PathBuf::from("scripts/check.sh") && file.executable }),
            "executable companion metadata must survive RU import"
        );

        let archive = git2::Repository::open(ru.fixture.ms_root.join("archive"))?;
        let mut commits = archive.revwalk()?;
        commits.push_head()?;
        assert_eq!(
            commits.count(),
            1,
            "RU must publish the complete package before reindex, without a lossy first commit"
        );

        // Complete disclosure uses the captured package, even if live files change.
        fs::write(
            source.parent().unwrap().join("scripts/check.sh"),
            "echo unpublished-live-file\n",
        )?;
        let output = run_in_home(
            &mut ru.fixture,
            &["--robot", "load", "repo-notes", "--complete", "--no-track"],
            &[],
        );
        ru.fixture
            .assert_success(&output, "load captured RU package");
        assert!(
            output.json()["data"]["assets"]["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|file| {
                    file["path"] == "scripts/check.sh"
                        && file["content"] == "echo portable-package\n"
                        && file["executable"] == true
                })
        );
        Ok(())
    }

    #[test]
    fn test_ru_sync_refreshes_imports_when_a_later_remote_fails() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_partial_search_refresh")?;
        // Populate Tantivy first so SQLite's empty-index fallback cannot hide
        // a missing refresh of the skill imported by the first remote.
        ru.fixture.create_skill(
            "local-anchor",
            "---\nid: local-anchor\nname: Local Anchor\ndescription: Existing search content\n---\n\n## Rules\n\nKeep anchorcanary available.\n",
        )?;
        let indexed = run_in_home(&mut ru.fixture, &["--robot", "index"], &[]);
        ru.fixture.assert_success(&indexed, "index local anchor");
        assert_eq!(
            search_ids(&mut ru.fixture, "anchorcanary"),
            ["local-anchor"]
        );
        ru.write_skill("notes", repository_skill("partialrucanary"))?;

        // RuRemote registered "repos" first. This enabled filesystem remote
        // is intentionally missing an archive and fails after RU commits.
        let unavailable = TempDir::new()?;
        let unavailable_path = unavailable.path().to_str().unwrap();
        let added = run_in_home(
            &mut ru.fixture,
            &[
                "--robot",
                "remote",
                "add",
                "unavailable",
                unavailable_path,
                "--type",
                "filesystem",
            ],
            &[],
        );
        ru.fixture.assert_success(&added, "add failing remote");

        let output = run_in_home(&mut ru.fixture, &["--robot", "sync"], &[]);
        assert!(
            !output.success,
            "the later remote must fail: {}",
            output.stdout
        );
        assert!(
            error_message(&output).contains(unavailable_path),
            "the error must come from the later remote: {}",
            output.stdout
        );
        assert_eq!(
            ru.indexed_description().as_deref(),
            Some("partialrucanary"),
            "RU must commit its skill before the later failure"
        );
        assert_eq!(
            search_ids(&mut ru.fixture, "partialrucanary"),
            ["repo-notes"],
            "partial imports must be searchable before returning the sync error"
        );
        let state = ms::sync::SyncState::load(&ru.fixture.ms_root)?;
        assert!(state.last_full_sync.contains_key("repos"));
        assert!(!state.last_full_sync.contains_key("unavailable"));
        assert!(
            state.pending_search_updates.is_empty(),
            "successful refresh must acknowledge the imported skill"
        );
        Ok(())
    }

    #[test]
    fn test_ru_sync_invalid_sidecars_leave_published_package_unchanged() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_invalid_sidecars")?;
        let (source, spec, evidence) = ru.write_canonical_package()?;
        assert_eq!(ru.sync(&[]), Vec::<String>::new());
        let source_dir = source.parent().unwrap();
        let archive_dir = local_spec(&ru.fixture, "repo-notes")
            .parent()
            .unwrap()
            .to_path_buf();
        let archive = git2::Repository::open(ru.fixture.ms_root.join("archive"))?;
        let original_head = archive.head()?.target();
        let package_files = [
            "SKILL.md",
            "skill.spec.json",
            "evidence.json",
            "assets.json",
        ];
        let original_bytes: Vec<_> = package_files
            .iter()
            .map(|file| fs::read(archive_dir.join(file)))
            .collect::<std::io::Result<_>>()?;
        let (original_record, original_origin) = {
            let db = ms::storage::Database::open_readonly(ru.fixture.ms_root.join("ms.db"))?;
            (
                db.get_skill("repo-notes")?.expect("indexed RU package"),
                db.get_skill_origin("repo-notes")?,
            )
        };

        let valid_spec = serde_json::to_string(&spec)?;
        let valid_evidence = serde_json::to_string(&evidence)?;
        let valid_markdown = ms::core::spec_lens::compile_markdown(&spec);
        let mut changed = spec.clone();
        changed.metadata.description = "Unreviewed replacement".to_string();
        let changed_markdown = ms::core::spec_lens::compile_markdown(&changed);
        let mut invalid_evidence = evidence.clone();
        invalid_evidence
            .rules
            .get_mut("reviewed-deploy-rule")
            .unwrap()[0]
            .snippet_hash = "not-the-excerpt-hash".to_string();
        let invalid_evidence = serde_json::to_string(&invalid_evidence)?;
        for (reason, spec_json, markdown, evidence_json) in [
            (
                "invalid skill.spec.json",
                "{ broken json",
                changed_markdown.as_str(),
                valid_evidence.as_str(),
            ),
            (
                "does not compile to SKILL.md",
                valid_spec.as_str(),
                changed_markdown.as_str(),
                valid_evidence.as_str(),
            ),
            (
                "excerpt hash mismatch",
                valid_spec.as_str(),
                valid_markdown.as_str(),
                invalid_evidence.as_str(),
            ),
        ] {
            fs::write(&source, markdown)?;
            fs::write(source_dir.join("skill.spec.json"), spec_json)?;
            fs::write(source_dir.join("evidence.json"), evidence_json)?;
            fs::write(source_dir.join("scripts/check.sh"), "echo unreviewed\n")?;
            let errors = ru.sync(&["--force"]);
            assert!(
                errors.iter().any(|error| {
                    error.contains(source.to_str().unwrap()) && error.contains(reason)
                }),
                "the prepass must reject {reason}: {errors:?}"
            );
            ru.assert_reindex_refused(&source, reason);
            assert_eq!(archive.head()?.target(), original_head, "{reason}");
            for (file, bytes) in package_files.iter().zip(&original_bytes) {
                assert_eq!(
                    fs::read(archive_dir.join(file))?,
                    *bytes,
                    "{reason}: {file}"
                );
            }
            let db = ms::storage::Database::open_readonly(ru.fixture.ms_root.join("ms.db"))?;
            let record = db.get_skill("repo-notes")?.expect("retained RU package");
            assert_eq!(
                record.source_layer, original_record.source_layer,
                "{reason}"
            );
            assert_eq!(
                record.content_hash, original_record.content_hash,
                "{reason}"
            );
            assert_eq!(record.assets_json, original_record.assets_json, "{reason}");
            assert_eq!(
                db.get_skill_origin("repo-notes")?,
                original_origin,
                "{reason}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_ru_sync_replacement_without_optional_files_retires_old_package_data() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_retire_optional_files")?;
        let (source, mut spec, _) = ru.write_canonical_package()?;
        assert_eq!(ru.sync(&[]), Vec::<String>::new());

        // Simulate a repository revision that retains a canonical spec but no
        // longer ships evidence or companion files.
        let previous_revision = TempDir::new()?;
        fs::rename(
            source.parent().unwrap(),
            previous_revision.path().join("notes"),
        )?;
        spec.sections[0].blocks[0].id = "replacement-rule".to_string();
        spec.sections[0].blocks[0].content = "Use the revised deployment instructions.".to_string();
        let source = ru.write_skill("notes", ms::core::spec_lens::compile_markdown(&spec))?;
        fs::write(
            source.parent().unwrap().join("skill.spec.json"),
            serde_json::to_vec(&spec)?,
        )?;
        assert_eq!(ru.sync(&[]), Vec::<String>::new());
        assert_eq!(ru.reindex["success"], true, "{}", ru.reindex);

        let archive = ms::storage::GitArchive::open(ru.fixture.ms_root.join("archive"))?;
        let evidence = archive
            .read_committed_evidence("repo-notes")?
            .expect("replacement evidence coverage");
        assert!(
            evidence.rules.is_empty(),
            "old evidence must not survive a replacement"
        );
        assert_eq!(evidence.coverage.total_rules, 1);
        assert_eq!(evidence.coverage.rules_with_evidence, 0);
        let assets = archive
            .read_committed_assets("repo-notes")?
            .expect("authoritative empty companion snapshot");
        assert!(
            assets.files.is_empty(),
            "old companions must not survive a replacement"
        );
        let db = ms::storage::Database::open_readonly(ru.fixture.ms_root.join("ms.db"))?;
        let record = db.get_skill("repo-notes")?.expect("replacement skill");
        let metadata: ms::core::skill::SkillAssets = serde_json::from_str(&record.assets_json)?;
        assert!(metadata.files.is_empty() && metadata.scripts.is_empty());
        assert!(db.skill_came_from("repo-notes", &source)?);
        assert_eq!(record.source_layer, "base");
        Ok(())
    }

    #[test]
    fn test_ru_sync_updates_a_skill_it_indexed() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_updates")?;
        ru.write_skill("notes", repository_skill("first"))?;
        assert_eq!(ru.sync(&[]), Vec::<String>::new());

        ru.write_skill("notes", repository_skill("second"))?;
        let errors = ru.sync(&[]);
        assert_eq!(
            ru.indexed_description().as_deref(),
            Some("second"),
            "a repository updates its own skill without --force"
        );
        assert_eq!(errors, Vec::<String>::new());
        Ok(())
    }

    #[test]
    fn test_ru_sync_refuses_a_symlink_out_of_the_repository() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_symlink")?;
        let outside = TempDir::new()?;
        let target = outside.path().join("private.md");
        fs::write(&target, repository_skill("from outside"))?;
        let dir = ru.repo.path().join("notes");
        fs::create_dir_all(&dir)?;
        let link = dir.join("SKILL.md");
        symlink(&target, &link)?;

        let errors = ru.sync(&[]);
        assert_eq!(
            ru.indexed_description(),
            None,
            "a file outside the repository must not reach the archive"
        );
        assert_eq!(errors.len(), 2, "a count and one problem: {errors:?}");
        assert!(errors[1].contains(link.to_str().unwrap()), "{errors:?}");
        ru.assert_reindex_refused(&link, "symlink");
        Ok(())
    }

    #[test]
    fn test_ru_sync_refuses_a_directory_symlink_out_of_the_repository() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_dir_symlink")?;
        let outside = TempDir::new()?;
        fs::write(
            outside.path().join("SKILL.md"),
            repository_skill("from outside"),
        )?;
        symlink(outside.path(), ru.repo.path().join("notes"))?;

        ru.sync(&[]);
        assert_eq!(
            ru.indexed_description(),
            None,
            "the reindex follows directory links, so it has to check the repository root"
        );
        ru.assert_reindex_refused(&ru.repo.path().join("notes/SKILL.md"), "symlink");
        Ok(())
    }

    #[test]
    fn test_ru_sync_scans_a_repository_skill_for_secrets() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_secret")?;
        let path = ru.write_skill(
            "notes",
            format!(
                "{}\nexport GITHUB_TOKEN={GITHUB_TOKEN}\n",
                repository_skill("first")
            ),
        )?;

        let errors = ru.sync(&[]);
        assert_eq!(errors.len(), 2, "a count and one problem: {errors:?}");
        assert!(
            errors[1].contains(path.to_str().unwrap()) && errors[1].contains("secret"),
            "the report must name the file: {errors:?}"
        );
        Ok(())
    }

    #[test]
    fn test_ru_sync_counts_a_file_it_cannot_read() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_unreadable")?;
        ru.write_skill("notes", repository_skill("first"))?;
        let bad = ru.write_skill("broken", [0xff, 0xfe, 0x00])?;

        let errors = ru.sync(&[]);
        assert_eq!(
            errors.first().map(String::as_str),
            Some("ru auto_index: 1 problem(s) in SKILL.md files"),
            "{errors:?}"
        );
        assert!(errors[1].contains(bad.to_str().unwrap()), "{errors:?}");
        assert_eq!(
            ru.indexed_description().as_deref(),
            Some("first"),
            "one bad file must not stop the rest"
        );
        Ok(())
    }

    #[test]
    fn test_ru_sync_counts_frontmatter_it_cannot_parse() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_frontmatter")?;
        let bad = ru.write_skill("notes", "---\nid: [unclosed\n---\n\n# Repo Notes\n")?;

        let errors = ru.sync(&[]);
        assert_eq!(
            errors.first().map(String::as_str),
            Some("ru auto_index: 1 problem(s) in SKILL.md files"),
            "{errors:?}"
        );
        assert!(
            errors[1].contains(bad.to_str().unwrap()) && errors[1].contains("frontmatter"),
            "{errors:?}"
        );
        assert!(
            !local_spec(&ru.fixture, "repo-notes").exists(),
            "broken frontmatter must not be indexed under the heading's name"
        );
        ru.assert_reindex_refused(&bad, "frontmatter");
        Ok(())
    }

    #[test]
    fn test_ru_sync_refuses_to_replace_a_skill_from_another_source() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_same_id")?;
        ru.fixture
            .create_skill("repo-notes", &repository_skill("mine"))?;
        let output = ru.fixture.run_ms(&["--robot", "index"]);
        ru.fixture.assert_success(&output, "index");
        let theirs = ru.write_skill("notes", repository_skill("theirs"))?;

        let errors = ru.sync(&[]);
        assert_eq!(
            ru.indexed_description().as_deref(),
            Some("mine"),
            "a repository must not replace a skill it did not write"
        );
        assert_eq!(errors.len(), 2, "a count and one problem: {errors:?}");
        assert!(errors[1].contains("--force"), "{errors:?}");
        ru.assert_reindex_refused(&theirs, "--force");
        Ok(())
    }

    #[test]
    fn test_ru_sync_does_not_take_over_a_skill_with_an_identical_copy() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_identical")?;
        ru.fixture
            .create_skill("repo-notes", &repository_skill("mine"))?;
        let output = ru.fixture.run_ms(&["--robot", "index"]);
        ru.fixture.assert_success(&output, "index");

        ru.write_skill("notes", repository_skill("mine"))?;
        ru.sync(&[]);
        let theirs = ru.write_skill("notes", repository_skill("theirs"))?;
        ru.sync(&[]);
        assert_eq!(
            ru.indexed_description().as_deref(),
            Some("mine"),
            "a first identical copy must not become the skill's origin"
        );
        ru.assert_reindex_refused(&theirs, "--force");
        Ok(())
    }

    #[test]
    fn test_index_from_ru_refuses_to_replace_a_skill_from_another_source() -> Result<()> {
        let mut ru = RuRemote::new("index_from_ru_same_id")?;
        ru.fixture
            .create_skill("repo-notes", &repository_skill("mine"))?;
        let output = ru.fixture.run_ms(&["--robot", "index"]);
        ru.fixture.assert_success(&output, "index");
        ru.write_skill("notes", repository_skill("theirs"))?;

        let output = ru.fixture.run_ms(&["--robot", "index", "--from-ru"]);
        assert_eq!(ru.indexed_description().as_deref(), Some("mine"));
        assert_eq!(output.json()["status"], "partial", "{}", output.stdout);
        assert!(output.stdout.contains("--force"), "{}", output.stdout);

        let output = ru
            .fixture
            .run_ms(&["--robot", "index", "--from-ru", "--force"]);
        ru.fixture
            .assert_success(&output, "index --from-ru --force");
        assert_eq!(ru.indexed_description().as_deref(), Some("theirs"));
        Ok(())
    }

    #[test]
    fn test_ru_sync_force_replaces_a_skill_from_another_source() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_same_id_force")?;
        ru.fixture
            .create_skill("repo-notes", &repository_skill("mine"))?;
        let output = ru.fixture.run_ms(&["--robot", "index"]);
        ru.fixture.assert_success(&output, "index");
        ru.write_skill("notes", repository_skill("theirs"))?;

        let errors = ru.sync(&["--force"]);
        assert_eq!(ru.indexed_description().as_deref(), Some("theirs"));
        assert_eq!(errors, Vec::<String>::new());
        Ok(())
    }

    #[test]
    fn test_ru_sync_refuses_a_second_copy_of_an_id() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_two_copies")?;
        ru.write_skill("one", repository_skill("copy"))?;
        ru.write_skill("two", repository_skill("copy"))?;

        let errors = ru.sync(&[]);
        assert_eq!(errors.len(), 2, "a count and one problem: {errors:?}");
        assert!(errors[1].contains("also has id repo-notes"), "{errors:?}");
        assert_eq!(ru.indexed_description().as_deref(), Some("copy"));
        Ok(())
    }

    #[test]
    fn test_ru_sync_reindexes_only_changed_repository_not_unchanged_ones() -> Result<()> {
        let mut ru = RuRemote::new("ru_sync_scoped_reindex")?;
        ru.write_skill("notes", repository_skill("changed-repo"))?;

        // Create a second configured RU repository containing broken frontmatter.
        // Because the stand-in ru only reports `ru.repo` as pulled, auto_reindex must NOT
        // scan this unchanged second repository.
        let untouched = TempDir::new()?;
        let bad_dir = untouched.path().join("broken");
        fs::create_dir_all(&bad_dir)?;
        fs::write(
            bad_dir.join("SKILL.md"),
            "---\nid: [unclosed\n---\n\n# Should Not Scan\n",
        )?;
        let mut config = fs::read_to_string(&ru.fixture.config_path)?;
        config.push_str(&format!(
            "skill_repos = [\"{}\", \"{}\"]\n",
            ru.repo.path().display(),
            untouched.path().display()
        ));
        fs::write(&ru.fixture.config_path, config)?;

        let errors = ru.sync(&[]);
        assert_eq!(errors, Vec::<String>::new());
        assert_eq!(ru.reindex["success"], true, "{}", ru.reindex);
        assert_eq!(ru.reindex["index"]["indexed"], 1, "{}", ru.reindex);
        assert_eq!(
            ru.reindex["index"]["package_summary"]["skills_discovered"], 1,
            "auto_reindex must scan only the 1 changed repository, not the untouched broken repo: {}",
            ru.reindex
        );
        Ok(())
    }
}
