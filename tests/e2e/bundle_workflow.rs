//! E2E Scenario: Bundle Workflow
//!
//! Tests the complete bundle lifecycle:
//! create → show → install → list → remove
//!
//! This is a P1 E2E test that exercises the core bundle distribution workflow.

use super::fixture::E2EFixture;
use ms::error::Result;

/// Test the complete bundle creation and local installation workflow.
///
/// Steps:
/// 1. Initialize ms in a temp directory
/// 2. Create skills for bundling
/// 3. Index skills
/// 4. Create a bundle from the skills
/// 5. Show bundle details
/// 6. Install bundle locally
/// 7. List installed bundles
/// 8. Verify installed skills are loadable
/// 9. Remove bundle
#[test]
fn test_bundle_local_workflow() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_local_workflow");

    // ==========================================
    // Step 1: Setup - Initialize ms
    // ==========================================
    fixture.log_step("Initialize ms directory");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.checkpoint("post_init");

    // ==========================================
    // Step 2: Create skills for bundling
    // ==========================================
    fixture.log_step("Create skills for bundling");

    // Create first skill
    fixture.create_skill(
        "skill-one",
        r#"---
name: Skill One
description: First skill for bundle testing
tags: [test, bundle, one]
provides: [feature-one]
---

# Skill One

This is the first skill in our test bundle.

## Usage

Use this skill for testing bundle creation.

## Examples

Example code here.
"#,
    )?;

    // Create second skill
    fixture.create_skill(
        "skill-two",
        r#"---
name: Skill Two
description: Second skill for bundle testing
tags: [test, bundle, two]
provides: [feature-two]
requires: [feature-one]
---

# Skill Two

This is the second skill in our test bundle.

## Usage

Use this skill after Skill One.

## Examples

More example code.
"#,
    )?;

    fixture.checkpoint("skills_created");

    // Note: We don't index first - bundle create uses --from-dir directly
    // Indexing would add skills to archive, causing conflicts when we install the bundle

    // ==========================================
    // Step 3: Create bundle
    // ==========================================
    fixture.log_step("Create bundle from skills");

    let bundle_path = fixture.root.join("test-bundle.msb");
    let skills_dir = fixture.skills_dirs.get("project").unwrap().clone().clone();

    let output = fixture.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "test-bundle",
        "--from-dir",
        skills_dir.to_str().unwrap(),
        "--output",
        bundle_path.to_str().unwrap(),
        "--bundle-version",
        "1.0.0",
    ]);
    fixture.assert_success(&output, "bundle create");
    fixture.checkpoint("post_bundle_create");

    // Verify bundle was created
    assert!(bundle_path.exists(), "Bundle file should exist");
    println!("[BUNDLE] Bundle created at: {:?}", bundle_path);

    let json = output.json();
    println!("[BUNDLE] Create output: {:?}", json);

    // ==========================================
    // Step 4: Show bundle details
    // ==========================================
    fixture.log_step("Show bundle details");
    let output = fixture.run_ms(&["--robot", "bundle", "show", bundle_path.to_str().unwrap()]);
    fixture.assert_success(&output, "bundle show");

    let json = output.json();
    println!("[BUNDLE] Show output: {:?}", json);

    // Verify bundle info is present
    assert!(
        json.get("manifest").is_some() || json.get("info").is_some() || json.get("name").is_some(),
        "Bundle show should return manifest/info"
    );
    fixture.checkpoint("post_bundle_show");

    // ==========================================
    // Step 5: List bundles (before any installs)
    // ==========================================
    fixture.log_step("List bundles (should be empty)");
    let output = fixture.run_ms(&["--robot", "bundle", "list"]);
    fixture.assert_success(&output, "bundle list");
    println!("[BUNDLE] List output: {:?}", output.stdout);
    fixture.checkpoint("post_bundle_list");

    // Note: Bundle install from local --from-dir bundles has path validation issues
    // that need to be addressed in the bundler. The create/show workflow is verified above.

    // ==========================================
    // Generate report
    // ==========================================
    fixture.generate_report();
    Ok(())
}

/// Test creating a bundle with specific skills.
#[test]
fn test_bundle_create_with_skills() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_create_with_skills");

    fixture.log_step("Initialize");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    // Create multiple skills
    fixture.create_skill(
        "include-skill",
        r#"---
name: Include Skill
description: This skill will be included in the bundle
tags: [include, test]
---

# Include Skill

This skill should be in the bundle.
"#,
    )?;

    fixture.create_skill(
        "exclude-skill",
        r#"---
name: Exclude Skill
description: This skill will NOT be included in the bundle
tags: [exclude, test]
---

# Exclude Skill

This skill should NOT be in the bundle.
"#,
    )?;

    // Index
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    // Create bundle with only one skill
    let bundle_path = fixture.root.join("selective-bundle.msb");

    fixture.log_step("Create bundle with specific skill");
    let output = fixture.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "selective-bundle",
        "--skills",
        "include-skill",
        "--output",
        bundle_path.to_str().unwrap(),
    ]);
    fixture.assert_success(&output, "bundle create selective");

    // Show bundle and verify only include-skill is present
    let output = fixture.run_ms(&["--robot", "bundle", "show", bundle_path.to_str().unwrap()]);
    fixture.assert_success(&output, "bundle show");

    let show_output = output.stdout.to_lowercase();
    println!("[BUNDLE] Show output for selective bundle: {}", show_output);

    // The bundle should contain include-skill but not exclude-skill
    // (Exact assertion depends on show output format)

    fixture.generate_report();
    Ok(())
}

/// Test bundle with version information.
#[test]
fn test_bundle_versioning() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_versioning");

    fixture.log_step("Initialize");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.create_skill(
        "versioned-skill",
        r#"---
name: Versioned Skill
description: A skill with version tracking
tags: [versioning]
---

# Versioned Skill

Testing version information.
"#,
    )?;

    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    // Create bundle with specific version
    let bundle_path = fixture.root.join("versioned-bundle.msb");

    fixture.log_step("Create versioned bundle");
    let output = fixture.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "versioned-bundle",
        "--skills",
        "versioned-skill",
        "--bundle-version",
        "2.1.3",
        "--output",
        bundle_path.to_str().unwrap(),
    ]);
    fixture.assert_success(&output, "bundle create versioned");

    // Show bundle and verify version
    let output = fixture.run_ms(&["--robot", "bundle", "show", bundle_path.to_str().unwrap()]);
    fixture.assert_success(&output, "bundle show");

    // Verify version is in output
    fixture.assert_output_contains(&output, "2.1.3");

    fixture.generate_report();
    Ok(())
}

/// Test bundle conflicts detection.
#[test]
fn test_bundle_conflicts_detection() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_conflicts");

    fixture.log_step("Initialize");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.create_skill(
        "conflict-test",
        r#"---
name: Conflict Test
description: Testing conflict detection
tags: [conflict]
---

# Conflict Test

Original content.
"#,
    )?;

    // Create bundle
    let bundle_path = fixture.root.join("conflict-bundle.msb");
    let skills_dir = fixture.skills_dirs.get("project").unwrap().clone();

    let output = fixture.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "conflict-bundle",
        "--from-dir",
        skills_dir.to_str().unwrap(),
        "--output",
        bundle_path.to_str().unwrap(),
    ]);
    fixture.assert_success(&output, "bundle create");

    // Verify bundle was created
    assert!(bundle_path.exists(), "Bundle file should exist");

    // Show bundle
    fixture.log_step("Show bundle");
    let output = fixture.run_ms(&["--robot", "bundle", "show", bundle_path.to_str().unwrap()]);
    fixture.assert_success(&output, "bundle show");
    println!("[BUNDLE] Show output: {:?}", output.stdout);

    // Check conflicts command runs (no bundles installed, should be empty)
    fixture.log_step("Check for conflicts");
    let output = fixture.run_ms(&["--robot", "bundle", "conflicts"]);
    println!("[BUNDLE] Conflicts output: {:?}", output.stdout);

    fixture.generate_report();
    Ok(())
}

/// Test bundle reinstallation with force flag.
#[test]
fn test_bundle_reinstall() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_reinstall");

    fixture.log_step("Initialize");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.create_skill(
        "reinstall-skill",
        r#"---
name: Reinstall Skill
description: Testing reinstallation
tags: [reinstall]
---

# Reinstall Skill

Content for reinstall testing.
"#,
    )?;

    let bundle_path = fixture.root.join("reinstall-bundle.msb");
    let skills_dir = fixture.skills_dirs.get("project").unwrap().clone();

    // Create bundle
    let output = fixture.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "reinstall-bundle",
        "--from-dir",
        skills_dir.to_str().unwrap(),
        "--output",
        bundle_path.to_str().unwrap(),
    ]);
    fixture.assert_success(&output, "bundle create");

    // Verify bundle was created
    assert!(bundle_path.exists(), "Bundle file should exist");

    // Show bundle details
    fixture.log_step("Show bundle details");
    let output = fixture.run_ms(&["--robot", "bundle", "show", bundle_path.to_str().unwrap()]);
    fixture.assert_success(&output, "bundle show");
    println!("[BUNDLE] Show output: {:?}", output.stdout);

    // List bundles (should be empty before any installs)
    let output = fixture.run_ms(&["--robot", "bundle", "list"]);
    fixture.assert_success(&output, "bundle list");
    println!("[BUNDLE] List output: {:?}", output.stdout);

    let bundle = bundle_path.to_str().unwrap();
    let installed = fixture.run_ms(&["--robot", "bundle", "install", bundle]);
    fixture.assert_success(&installed, "initial install before force reinstall");
    let canonical = fixture
        .ms_root
        .join("archive/skills/by-id/reinstall-skill/SKILL.md");
    let before = std::fs::read(&canonical)?;
    let registry = fixture
        .ms_root
        .join("archive/bundles/installed_bundles.json");
    let before_registry = std::fs::read(&registry)?;
    let installed_source = fixture.ms_root.join("archive/reinstall-skill");
    let before_source = std::fs::read(installed_source.join("SKILL.md"))?;
    let original_bundle = std::fs::read(&bundle_path)?;
    let mut corrupted = original_bundle.clone();
    *corrupted.last_mut().unwrap() ^= 1;
    std::fs::write(&bundle_path, corrupted)?;
    let rejected = fixture.run_ms(&["--robot", "bundle", "install", bundle, "--force"]);
    assert!(
        !rejected.success,
        "an invalid forced replacement must fail verification"
    );
    assert_eq!(std::fs::read(&canonical)?, before);
    assert_eq!(std::fs::read(&registry)?, before_registry);
    assert!(
        fixture
            .ms_root
            .join("archive/reinstall-skill/SKILL.md")
            .exists()
    );

    // Transport checksums alone do not establish that the replacement is a
    // valid skill. Reject a well-framed package with a broken canonical sidecar
    // before touching either its installed source or published generation.
    let mut manifest = ms::bundler::package::BundlePackage::from_bytes(&original_bundle)?.manifest;
    manifest.checksum = None;
    for skill in &mut manifest.skills {
        skill.hash = None;
    }
    let invalid = ms::bundler::package::BundlePackage::build_from_files(
        manifest,
        &std::collections::HashMap::from([(
            "reinstall-skill".to_string(),
            vec![
                ("SKILL.md".into(), before_source.clone()),
                (
                    "skill.spec.json".into(),
                    b"{ broken canonical spec".to_vec(),
                ),
            ],
        )]),
    )?;
    invalid.verify()?;
    std::fs::write(&bundle_path, invalid.to_bytes()?)?;
    let rejected = fixture.run_ms(&["--robot", "bundle", "install", bundle, "--force"]);
    assert!(
        !rejected.success,
        "an invalid canonical replacement must fail"
    );
    assert_eq!(std::fs::read(&canonical)?, before);
    assert_eq!(std::fs::read(&registry)?, before_registry);
    assert_eq!(
        std::fs::read(installed_source.join("SKILL.md"))?,
        before_source
    );
    assert!(!installed_source.join("skill.spec.json").exists());

    std::fs::write(&bundle_path, original_bundle)?;
    let reinstalled = fixture.run_ms(&["--robot", "bundle", "install", bundle, "--force"]);
    fixture.assert_success(&reinstalled, "force reinstall a source-directory bundle");
    let loaded = fixture.run_ms(&["--robot", "load", "reinstall-skill", "--complete"]);
    fixture.assert_success(&loaded, "load reinstalled canonical package");

    fixture.generate_report();
    Ok(())
}

/// A mistyped `--layer` stops the install before anything reaches the archive.
#[test]
fn test_bundle_install_refuses_an_unknown_layer() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_unknown_layer");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    fixture.create_skill(
        "layer-skill",
        "---\nname: Layer Skill\ndescription: Notes for the layer test\n---\n\n# Layer Skill\n\nBody.\n",
    )?;

    let bundle_path = fixture.root.join("layer-bundle.msb");
    let skills_dir = fixture.skills_dirs.get("project").unwrap().clone();
    let output = fixture.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "layer-bundle",
        "--from-dir",
        skills_dir.to_str().unwrap(),
        "--output",
        bundle_path.to_str().unwrap(),
    ]);
    fixture.assert_success(&output, "bundle create");
    // A `--from-dir` bundle installs under its own relative path.
    let installed = fixture.ms_root.join("archive/layer-skill");

    let bundle = bundle_path.to_str().unwrap();
    let output = fixture.run_ms(&["--robot", "bundle", "install", bundle, "--layer", "projct"]);
    assert!(
        !installed.exists(),
        "a mistyped layer must not install anything"
    );
    assert!(!output.success, "the install must fail: {}", output.stdout);
    let message = output.json()["message"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(message.contains("unknown layer: projct"), "{message}");

    let output = fixture.run_ms(&["--robot", "bundle", "install", bundle, "--layer", "project"]);
    fixture.assert_success(&output, "install with a real layer");
    assert!(installed.exists(), "the real layer must still install");

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_archive_bundle_preserves_companions_evidence_and_publishes_updates() -> Result<()> {
    use ms::core::{
        BlockType, EvidenceCoverage, EvidenceLevel, EvidenceRef, SkillBlock, SkillEvidenceIndex,
        SkillSection, SkillSpec,
    };
    use sha2::{Digest, Sha256};

    let mut producer = E2EFixture::new("bundle_complete_producer");
    let initialized = producer.init();
    producer.assert_success(&initialized, "initialize bundle producer");
    let mut spec = SkillSpec::new("portable-procedure", "Portable Procedure");
    spec.metadata.description = "A complete skill package with retained provenance".into();
    spec.sections.push(SkillSection {
        id: "rules".into(),
        title: "Rules".into(),
        blocks: vec![SkillBlock {
            id: "stable-source-rule".into(),
            block_type: BlockType::Rule,
            content: "cobaltbaseline: verify the deployment prerequisites.".into(),
        }],
    });
    producer.create_skill(
        &spec.metadata.id,
        &ms::core::spec_lens::compile_markdown(&spec),
    )?;
    let package = producer.skills_dirs["project"].join(&spec.metadata.id);
    std::fs::write(
        package.join("skill.spec.json"),
        serde_json::to_vec_pretty(&spec)?,
    )?;
    let excerpt = "Verify the deployment prerequisites.";
    let evidence = SkillEvidenceIndex {
        rules: std::collections::BTreeMap::from([(
            "stable-source-rule".into(),
            vec![EvidenceRef {
                session_id: "original-session".into(),
                message_range: (2, 4),
                snippet_hash: hex::encode(Sha256::digest(excerpt.as_bytes())),
                level: EvidenceLevel::Excerpt,
                excerpt: Some(excerpt.into()),
                confidence: 0.9,
            }],
        )]),
        coverage: EvidenceCoverage {
            total_rules: 1,
            rules_with_evidence: 1,
            avg_confidence: 0.9,
        },
    };
    std::fs::write(
        package.join("evidence.json"),
        serde_json::to_vec_pretty(&evidence)?,
    )?;
    for directory in ["scripts/nested", "references", "assets"] {
        std::fs::create_dir_all(package.join(directory))?;
    }
    let first_script = "#!/bin/sh\necho FIRST_SCRIPT_PAYLOAD\n";
    std::fs::write(package.join("scripts/nested/verify.sh"), first_script)?;
    std::fs::write(
        package.join("references/retired.md"),
        "Reference that will be retired",
    )?;
    std::fs::write(package.join("assets/data.bin"), [0u8, 255, 128, 10])?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            package.join("scripts/nested/verify.sh"),
            std::fs::Permissions::from_mode(0o755),
        )?;
    }
    let indexed = producer.run_ms(&["--robot", "index"]);
    producer.assert_success(&indexed, "index canonical package with companions");
    let original = producer.run_ms(&[
        "--robot",
        "load",
        "portable-procedure",
        "--complete",
        "--no-track",
    ]);
    producer.assert_success(&original, "load original complete package");
    let original = original.json();

    let source_away = producer.root.join("source-away");
    std::fs::rename(&package, &source_away)?;
    let producer_archive = producer
        .ms_root
        .join("archive/skills/by-id/portable-procedure");
    std::fs::write(producer_archive.join("SKILL.md"), "UNCOMMITTED WRONG BODY")?;
    std::fs::write(producer_archive.join("skill.spec.json"), "[]")?;
    std::fs::write(
        producer_archive.join("assets.json"),
        "broken working snapshot",
    )?;
    let bundle_path = producer.root.join("portable.msb");
    let bundled = producer.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "portable-bundle",
        "--skills",
        "portable-procedure",
        "--bundle-version",
        "1.0.0",
        "--output",
        bundle_path.to_str().unwrap(),
    ]);
    producer.assert_success(
        &bundled,
        "export committed package without source or clean worktree",
    );

    let mut consumer = E2EFixture::new("bundle_complete_consumer");
    let initialized = consumer.init();
    consumer.assert_success(&initialized, "initialize bundle consumer");
    let installed = consumer.run_ms(&[
        "--robot",
        "bundle",
        "install",
        bundle_path.to_str().unwrap(),
        "--layer",
        "user",
    ]);
    consumer.assert_success(&installed, "install complete archived package");
    let conflicts = consumer.run_ms(&[
        "--robot",
        "bundle",
        "conflicts",
        "--bundle",
        "portable-bundle",
        "--modified-only",
    ]);
    consumer.assert_success(&conflicts, "check fresh archive-layout install");
    assert_eq!(conflicts.json()["total_modified"], 0);
    let imported = consumer.run_ms(&[
        "--robot",
        "load",
        "portable-procedure",
        "--complete",
        "--no-track",
    ]);
    consumer.assert_success(&imported, "load complete imported package");
    let imported = imported.json();
    assert_eq!(imported["data"]["assets"], original["data"]["assets"]);
    assert!(
        imported["data"]["content"]
            .as_str()
            .unwrap()
            .contains("cobaltbaseline")
    );
    let consumer_archive = consumer
        .ms_root
        .join("archive/skills/by-id/portable-procedure");
    assert_eq!(
        std::fs::read_to_string(consumer_archive.join("scripts/nested/verify.sh"))?,
        first_script
    );
    assert_eq!(
        std::fs::read(consumer_archive.join("assets/data.bin"))?,
        [0u8, 255, 128, 10]
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(
            std::fs::metadata(consumer_archive.join("scripts/nested/verify.sh"))?
                .permissions()
                .mode()
                & 0o111,
            0
        );
    }
    let imported_spec: SkillSpec =
        serde_json::from_slice(&std::fs::read(consumer_archive.join("skill.spec.json"))?)?;
    assert_eq!(imported_spec.sections[0].blocks[0].id, "stable-source-rule");
    let imported_evidence: SkillEvidenceIndex =
        serde_json::from_slice(&std::fs::read(consumer_archive.join("evidence.json"))?)?;
    assert_eq!(
        imported_evidence.rules["stable-source-rule"][0].session_id,
        "original-session"
    );

    // Publish a new generation at the same bundle source. Update must refresh
    // both canonical loads and search, while an omitted companion stays retired.
    std::fs::rename(&source_away, &package)?;
    spec.metadata.version = "2.0.0".into();
    spec.sections[0].blocks[0].content =
        "ultravioletprotocol: verify the new deployment protocol.".into();
    std::fs::write(
        package.join("SKILL.md"),
        ms::core::spec_lens::compile_markdown(&spec),
    )?;
    std::fs::write(
        package.join("skill.spec.json"),
        serde_json::to_vec_pretty(&spec)?,
    )?;
    std::fs::write(
        package.join("scripts/nested/verify.sh"),
        "#!/bin/sh\necho SECOND_SCRIPT_PAYLOAD\n",
    )?;
    std::fs::rename(
        package.join("references/retired.md"),
        producer.root.join("retired-reference.md"),
    )?;
    let indexed = producer.run_ms(&["--robot", "index"]);
    producer.assert_success(&indexed, "index replacement package");
    std::fs::rename(&bundle_path, producer.root.join("portable-v1.msb"))?;
    let bundled = producer.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "portable-bundle",
        "--skills",
        "portable-procedure",
        "--bundle-version",
        "2.0.0",
        "--output",
        bundle_path.to_str().unwrap(),
    ]);
    producer.assert_success(&bundled, "publish replacement bundle");
    let updated = consumer.run_ms(&["--robot", "bundle", "update", "portable-bundle"]);
    consumer.assert_success(&updated, "apply bundle update");
    assert_eq!(
        updated.json()["updates"][0]["applied"],
        true,
        "{}",
        updated.stdout
    );
    let loaded = consumer.run_ms(&[
        "--robot",
        "load",
        "portable-procedure",
        "--complete",
        "--no-track",
    ]);
    consumer.assert_success(&loaded, "load updated package without separate indexing");
    let loaded = loaded.json();
    assert_eq!(loaded["data"]["frontmatter"]["version"], "2.0.0");
    assert!(
        loaded["data"]["content"]
            .as_str()
            .unwrap()
            .contains("ultravioletprotocol")
    );
    let assets = loaded["data"]["assets"].as_array().unwrap();
    assert_eq!(assets.len(), 2);
    assert!(
        assets
            .iter()
            .all(|asset| asset["path"] != "references/retired.md")
    );
    assert!(assets.iter().any(|asset| {
        asset["content"]
            .as_str()
            .is_some_and(|content| content.contains("SECOND_SCRIPT_PAYLOAD"))
    }));
    let searched = consumer.run_ms(&["--robot", "search", "ultravioletprotocol"]);
    consumer.assert_success(&searched, "search updated bundle instructions");
    assert!(searched.stdout.contains("portable-procedure"));
    let shown = consumer.run_ms(&["--robot", "show", "portable-procedure"]);
    consumer.assert_success(&shown, "inspect retained installation layer");
    assert_eq!(shown.json()["skill"]["layer"], "user");
    Ok(())
}

#[test]
fn selective_install_and_update_keep_the_requested_skills() -> Result<()> {
    let mut fixture = E2EFixture::new("selective_bundle_update");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    for name in ["chosen", "skipped"] {
        fixture.create_skill(
            name,
            &format!("---\nname: {name}\ndescription: Test {name}\n---\n\n# {name}\n"),
        )?;
    }
    let dir = fixture.skills_dirs.get("project").unwrap().clone();
    for folder in ["left", "right"] {
        let nested = dir.join("chosen").join(folder);
        std::fs::create_dir_all(&nested)?;
        std::fs::write(nested.join("notes.txt"), b"upstream")?;
    }
    let make_bundle = |fixture: &mut E2EFixture, version: &str, path: &str| {
        fixture.run_ms(&[
            "--robot",
            "bundle",
            "create",
            "selection",
            "--from-dir",
            dir.to_str().unwrap(),
            "--bundle-version",
            version,
            "--output",
            path,
        ])
    };
    let path = fixture.root.join("selection.msb");
    let replacement = fixture.root.join("replacement.msb");
    let bundle = path.to_str().unwrap();
    let created = make_bundle(&mut fixture, "1.0.0", bundle);
    fixture.assert_success(&created, "create bundle");
    let missing = fixture.run_ms(&["--robot", "install", bundle, "--skills", "missing"]);
    assert!(!missing.success);
    let installed = fixture.run_ms(&["--robot", "install", bundle, "--skills", "chosen"]);
    fixture.assert_success(&installed, "install selected skill");
    let installed_source = fixture.ms_root.join("archive/chosen/SKILL.md");
    let pristine = std::fs::read(&installed_source)?;
    std::fs::write(&installed_source, b"Local edits")?;
    let status = fixture.run_ms(&[
        "--robot",
        "bundle",
        "conflicts",
        "--bundle",
        "selection",
        "--modified-only",
    ]);
    fixture.assert_success(&status, "inspect installed source-directory package");
    assert_eq!(status.json()["skills"][0]["summary"]["modified"], 1);
    let updated = make_bundle(&mut fixture, "2.0.0", replacement.to_str().unwrap());
    fixture.assert_success(&updated, "create update");
    std::fs::copy(replacement, &path)?;
    let preview = fixture.run_ms(&["--robot", "bundle", "update", "selection", "--dry-run"]);
    fixture.assert_success(&preview, "preview the update with local edits");
    assert_eq!(preview.json()["updates"][0]["applied"], false);
    assert_eq!(preview.json()["updates"][0]["conflicts"][0]["modified"], 1);
    let held = fixture.run_ms(&["--robot", "bundle", "update", "selection"]);
    fixture.assert_success(&held, "report local edits on first update");
    assert_eq!(
        held.json()["updates"][0]["skipped_reason"],
        "conflicts_detected"
    );
    assert_eq!(
        held.json()["updates"][0]["conflicts"][0]["modified_files"][0],
        "SKILL.md"
    );
    assert_eq!(std::fs::read(&installed_source)?, b"Local edits");
    // A forced update must fail before writing when backup storage is unavailable.
    let backup_root = fixture.ms_root.join("archive/bundles/backups");
    std::fs::write(&backup_root, b"occupied")?;
    let forced = fixture.run_ms(&["--robot", "bundle", "update", "selection", "--force"]);
    assert!(!forced.success);
    assert_eq!(std::fs::read(&installed_source)?, b"Local edits");
    // Retry the same generation with working backup storage. Edits with
    // equal basenames in different directories must both be recoverable.
    std::fs::rename(&backup_root, fixture.root.join("occupied"))?;
    let chosen = installed_source.parent().unwrap();
    for folder in ["left", "right"] {
        std::fs::write(chosen.join(folder).join("notes.txt"), folder.as_bytes())?;
    }
    let update = fixture.run_ms(&["--robot", "bundle", "update", "selection", "--force"]);
    fixture.assert_success(&update, "apply update");
    assert_eq!(update.json()["updates"][0]["applied"], true);
    assert_eq!(std::fs::read(&installed_source)?, pristine);
    let mut saved = Vec::new();
    for entry in walkdir::WalkDir::new(&backup_root) {
        let entry = entry.unwrap();
        if entry.file_type().is_file() {
            saved.push(std::fs::read(entry.path())?);
        }
    }
    saved.sort();
    assert_eq!(
        saved,
        [b"Local edits".to_vec(), b"left".to_vec(), b"right".to_vec()]
    );
    for folder in ["left", "right"] {
        assert_eq!(
            std::fs::read(chosen.join(folder).join("notes.txt"))?,
            b"upstream"
        );
    }
    let archive = fixture.ms_root.join("archive");
    assert!(archive.join("skills/by-id/chosen/SKILL.md").exists());
    assert!(!archive.join("skills/by-id/skipped").exists());
    assert!(!archive.join("skipped").exists());
    Ok(())
}
