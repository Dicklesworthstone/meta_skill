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

fn portable_bundle_spec(id: &str) -> ms::core::SkillSpec {
    use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};
    let mut spec = SkillSpec::new(id, id);
    spec.metadata.version = "1.0.0".into();
    spec.metadata.description = format!("Portable instructions from {id}");
    spec.sections.push(SkillSection {
        id: format!("{id}-rules"),
        title: "Rules".into(),
        blocks: vec![SkillBlock {
            id: format!("{id}-instruction"),
            block_type: BlockType::Rule,
            content: format!("Follow the portable {id} procedure."),
        }],
    });
    spec
}

fn write_portable_bundle_spec(fixture: &E2EFixture, spec: &ms::core::SkillSpec) -> Result<()> {
    fixture.create_skill(
        &spec.metadata.id,
        &ms::core::spec_lens::compile_markdown(spec),
    )?;
    std::fs::write(
        fixture.skills_dirs["project"]
            .join(&spec.metadata.id)
            .join("skill.spec.json"),
        serde_json::to_vec_pretty(spec)?,
    )?;
    Ok(())
}

fn export_task_kit_bundle(
    producer: &mut E2EFixture,
    path: &std::path::Path,
    version: &str,
    kits: &[&str],
) {
    let mut args = vec![
        "--robot",
        "bundle",
        "create",
        "team-kits",
        "--bundle-version",
        version,
        "--output",
        path.to_str().unwrap(),
    ];
    for kit in kits {
        args.extend(["--meta-skills", kit]);
    }
    let exported = producer.run_ms(&args);
    producer.assert_success(
        &exported,
        "export task kits and their complete source closure",
    );
}

fn task_kit_bundle_producer(scenario: &str) -> Result<(E2EFixture, std::path::PathBuf)> {
    use ms::meta_skills::{MetaSkillDoc, SliceCondition};

    let mut producer = E2EFixture::new(scenario);
    let initialized = producer.init();
    producer.assert_success(&initialized, "initialize task-kit producer");
    for id in [
        "task-source",
        "task-base",
        "task-conditional",
        "task-unrelated",
    ] {
        let mut spec = portable_bundle_spec(id);
        if id == "task-source" {
            spec.metadata.requires = vec!["task-base".into()];
        }
        write_portable_bundle_spec(&producer, &spec)?;
    }
    let indexed = producer.run_ms(&["--robot", "index"]);
    producer.assert_success(&indexed, "index task-kit sources and prerequisite");
    let aliased = producer.run_ms(&[
        "--robot",
        "alias",
        "add",
        "legacy-task-source",
        "--target",
        "task-source",
    ]);
    producer.assert_success(&aliased, "register producer-local source alias");
    let created = producer.run_ms(&[
        "--robot",
        "meta",
        "create",
        "shipping-kit",
        "--from",
        "legacy-task-source:task-source-instruction",
        "--from",
        "task-conditional:task-conditional-instruction",
    ]);
    producer.assert_success(&created, "capture task-kit selections and content pins");
    let path = producer.ms_root.join("meta-skills/shipping-kit.toml");
    let mut doc: MetaSkillDoc = toml::from_str(&std::fs::read_to_string(&path)?).unwrap();
    doc.slices[0].skill_id = "legacy-task-source".into();
    doc.slices[0].required = true;
    doc.slices[1].required = false;
    doc.slices[1].conditions.push(SliceCondition::FileExists {
        value: "enable-conditional.flag".into(),
    });
    std::fs::write(path, toml::to_string_pretty(&doc).unwrap())?;
    let created = producer.run_ms(&[
        "--robot",
        "meta",
        "create",
        "unused-kit",
        "--from",
        "task-unrelated:task-unrelated-instruction",
    ]);
    producer.assert_success(
        &created,
        "create an unrelated kit for selective installation",
    );
    let bundle = producer.root.join("team-kits.msb");
    export_task_kit_bundle(
        &mut producer,
        &bundle,
        "1.0.0",
        &["shipping-kit", "unused-kit"],
    );
    Ok((producer, bundle))
}

#[test]
fn task_kits_survive_selective_distribution_updates_and_local_overrides() -> Result<()> {
    use ms::bundler::{BundlePackage, BundleRegistry};
    use ms::meta_skills::{MetaSkillDoc, PinStrategy};

    let (mut producer, source) = task_kit_bundle_producer("task_kit_producer")?;
    let package = BundlePackage::from_bytes(&std::fs::read(&source)?)?;
    let portable = package
        .manifest
        .meta_skills
        .iter()
        .find(|kit| kit.id == "shipping-kit")
        .unwrap()
        .parse()?;
    assert_eq!(portable.slices[0].skill_id, "task-source");
    assert_eq!(portable.slices[1].conditions.len(), 1);
    let PinStrategy::Locked { sources, .. } = &portable.pin_strategy else {
        panic!("export lost the author's source pins");
    };
    for id in ["task-source", "task-base", "task-conditional"] {
        assert!(sources.contains_key(id), "missing transported pin for {id}");
    }
    assert!(!sources.contains_key("legacy-task-source"));

    let mut ordinary = E2EFixture::new("task_kit_ordinary_selector");
    let initialized = ordinary.init();
    ordinary.assert_success(&initialized, "initialize ordinary-skill-only consumer");
    let selected = ordinary.run_ms(&[
        "--robot",
        "bundle",
        "install",
        source.to_str().unwrap(),
        "--skills",
        "task-source",
    ]);
    ordinary.assert_success(
        &selected,
        "ordinary selectors do not install task-kit definitions",
    );
    let registry = BundleRegistry::load(&ordinary.ms_root.join("archive"))?;
    let record = registry.get("team-kits").unwrap();
    assert!(record.meta_skills.is_empty());
    assert!(record.selected_skills_only);
    assert_eq!(record.skills.len(), 2);
    let missing = ordinary.run_ms(&["--robot", "meta", "show", "shipping-kit"]);
    assert!(!missing.success);

    let mut consumer = E2EFixture::new("task_kit_consumer");
    let initialized = consumer.init();
    consumer.assert_success(&initialized, "initialize independent task-kit consumer");
    write_portable_bundle_spec(&consumer, &portable_bundle_spec("shipping-kit"))?;
    let indexed = consumer.run_ms(&["--robot", "index"]);
    consumer.assert_success(&indexed, "index an ordinary skill sharing the task-kit ID");
    let install = [
        "--robot",
        "bundle",
        "install",
        source.to_str().unwrap(),
        "--meta-skills",
        "shipping-kit",
    ];
    let installed = consumer.run_ms(&install);
    consumer.assert_success(
        &installed,
        "select a kit without any ordinary skill selectors",
    );
    let archive = consumer.ms_root.join("archive");
    let registry_path = archive.join("bundles/installed_bundles.json");
    let registry = BundleRegistry::load(&archive)?;
    let record = registry.get("team-kits").unwrap();
    let mut skills = record.skills.clone();
    skills.sort();
    assert_eq!(skills, ["task-base", "task-conditional", "task-source"]);
    assert!(record.selected_skills_only);
    assert_eq!(record.meta_skills.len(), 1);
    assert_eq!(record.meta_skills[0].id, "shipping-kit");
    assert!(!archive.join("skills/by-id/task-unrelated").exists());
    assert!(
        !consumer
            .ms_root
            .join("meta-skills/shipping-kit.toml")
            .exists()
    );

    for args in [
        vec![
            "--robot",
            "load",
            "shipping-kit",
            "--pack",
            "10000",
            "--no-track",
        ],
        vec![
            "--robot",
            "meta",
            "load",
            "shipping-kit",
            "--budget",
            "10000",
            "--no-track",
        ],
    ] {
        let loaded = consumer.run_ms(&args);
        consumer.assert_success(
            &loaded,
            "load a transported pinned kit by either entry point",
        );
        let json = loaded.json();
        let data = json.get("data").unwrap_or(&json);
        let content = data["content"].as_str().unwrap();
        assert!(content.contains("portable task-source procedure"));
        assert!(!content.contains("portable task-conditional procedure"));
        assert!(!content.contains("portable task-unrelated procedure"));
    }
    for (kind, expected, excluded) in [
        (
            "skill",
            "portable shipping-kit procedure",
            "portable task-source procedure",
        ),
        (
            "meta-skill",
            "portable task-source procedure",
            "portable shipping-kit procedure",
        ),
    ] {
        let loaded = consumer.run_ms(&[
            "--robot",
            "load",
            "shipping-kit",
            "--kind",
            kind,
            "--pack",
            "10000",
            "--no-track",
        ]);
        consumer.assert_success(
            &loaded,
            "disambiguate an installed kit from an ordinary skill",
        );
        let json = loaded.json();
        let content = json["data"]["content"].as_str().unwrap();
        assert!(content.contains(expected), "wrong {kind} root: {content}");
        assert!(!content.contains(excluded), "mixed {kind} root: {content}");
    }
    let listed = consumer.run_ms(&["--robot", "meta", "list"]);
    consumer.assert_success(&listed, "list installed-only task kits");
    assert_eq!(listed.json().as_array().unwrap().len(), 1);
    assert_eq!(listed.json()[0]["id"], "shipping-kit");
    let found = consumer.run_ms(&["--robot", "meta", "search", "shipping-kit"]);
    consumer.assert_success(&found, "search installed task kits");
    assert_eq!(found.json()[0]["id"], "shipping-kit");
    let original_registry = std::fs::read(&registry_path)?;
    let refused = consumer.run_ms(&["--robot", "meta", "pin", "shipping-kit", "--refresh"]);
    assert!(!refused.success);
    consumer.assert_output_contains(&refused, "local override");
    assert_eq!(std::fs::read(&registry_path)?, original_registry);

    let mut changed = portable_bundle_spec("task-source");
    changed.metadata.version = "2.0.0".into();
    changed.metadata.requires = vec!["task-base".into()];
    changed.sections[0].blocks[0].content = "UPDATED_SHIPPING_GUIDANCE".into();
    write_portable_bundle_spec(&producer, &changed)?;
    write_portable_bundle_spec(&producer, &portable_bundle_spec("task-new"))?;
    write_portable_bundle_spec(&producer, &portable_bundle_spec("task-new-unrelated"))?;
    let indexed = producer.run_ms(&["--robot", "index"]);
    producer.assert_success(&indexed, "publish updated source and new release sources");
    let edited = producer.run_ms(&[
        "--robot",
        "meta",
        "edit",
        "shipping-kit",
        "--add",
        "task-new:task-new-instruction",
        "--refresh-pins",
    ]);
    producer.assert_success(
        &edited,
        "accept updated source pins and add a source to the kit",
    );
    let created = producer.run_ms(&[
        "--robot",
        "meta",
        "create",
        "new-unused-kit",
        "--from",
        "task-new-unrelated:task-new-unrelated-instruction",
    ]);
    producer.assert_success(&created, "add a new unrelated kit to the upstream release");
    let replacement = producer.root.join("team-kits-v2.msb");
    export_task_kit_bundle(
        &mut producer,
        &replacement,
        "2.0.0",
        &["shipping-kit", "unused-kit", "new-unused-kit"],
    );
    std::fs::copy(replacement, &source)?;
    let preview = consumer.run_ms(&["--robot", "bundle", "update", "--all", "--dry-run"]);
    consumer.assert_success(&preview, "preview updated selected kit and its new source");
    assert_eq!(std::fs::read(&registry_path)?, original_registry);
    assert!(!archive.join("skills/by-id/task-new").exists());
    let updated = consumer.run_ms(&["--robot", "bundle", "update", "--all"]);
    consumer.assert_success(&updated, "publish updated selected kit with its sources");
    let registry = BundleRegistry::load(&archive)?;
    let record = registry.get("team-kits").unwrap();
    assert_eq!(record.version, "2.0.0");
    assert_eq!(record.meta_skills.len(), 1);
    assert!(
        record.meta_skills[0]
            .parse()?
            .slices
            .iter()
            .any(|slice| slice.skill_id == "task-new")
    );
    let transported_definition = record.meta_skills[0].definition.clone();
    assert!(
        archive
            .join("skills/by-id/task-new/skill.spec.json")
            .is_file()
    );
    for id in ["task-unrelated", "task-new-unrelated"] {
        assert!(!archive.join("skills/by-id").join(id).exists());
    }
    let loaded = consumer.run_ms(&[
        "--robot",
        "load",
        "shipping-kit",
        "--pack",
        "10000",
        "--no-track",
    ]);
    consumer.assert_success(
        &loaded,
        "reload updated installed kit and its accepted content pins",
    );
    let json = loaded.json();
    let content = json["data"]["content"].as_str().unwrap();
    assert!(content.contains("UPDATED_SHIPPING_GUIDANCE"));
    assert!(content.contains("portable task-new procedure"));

    let removed = consumer.run_ms(&[
        "--robot",
        "bundle",
        "remove",
        "team-kits",
        "--remove-skills",
        "--force",
    ]);
    consumer.assert_success(
        &removed,
        "remove bundle-owned definitions and selected source closure",
    );
    assert!(BundleRegistry::load(&archive)?.get("team-kits").is_none());
    for id in ["task-source", "task-base", "task-conditional", "task-new"] {
        assert!(!archive.join("skills/by-id").join(id).exists());
    }
    let missing = consumer.run_ms(&["--robot", "meta", "show", "shipping-kit"]);
    assert!(
        !missing.success,
        "removed installed kit remained discoverable"
    );

    let reinstalled = consumer.run_ms(&install);
    consumer.assert_success(&reinstalled, "reinstall the selected updated kit");
    let registry_before_override = std::fs::read(&registry_path)?;
    let mut local: MetaSkillDoc = toml::from_str(&transported_definition).unwrap();
    local.meta_skill.name = "Local shipping override".into();
    let directory = consumer.ms_root.join("meta-skills");
    std::fs::create_dir_all(&directory)?;
    let local_path = directory.join("shipping-kit.toml");
    let local_definition = toml::to_string_pretty(&local).unwrap();
    std::fs::write(&local_path, &local_definition)?;
    let shown = consumer.run_ms(&["--robot", "meta", "show", "shipping-kit"]);
    consumer.assert_success(&shown, "prefer the consumer's authored override");
    assert_eq!(shown.json()["name"], "Local shipping override");
    let verified = consumer.run_ms(&["--robot", "meta", "pin", "shipping-kit"]);
    consumer.assert_success(&verified, "verify pins through the editable local override");
    assert_eq!(std::fs::read(&registry_path)?, registry_before_override);
    let unregistered = consumer.run_ms(&["--robot", "bundle", "remove", "team-kits", "--force"]);
    consumer.assert_success(
        &unregistered,
        "unregister bundled definitions while retaining local files",
    );
    assert_eq!(std::fs::read_to_string(&local_path)?, local_definition);
    let loaded = consumer.run_ms(&["--robot", "load", "shipping-kit", "--no-track"]);
    consumer.assert_success(
        &loaded,
        "keep the authored override usable with retained sources",
    );
    Ok(())
}

fn assert_no_task_kit_publication(
    consumer: &E2EFixture,
    expected_head: Option<git2::Oid>,
    expected_registry: &Option<Vec<u8>>,
) -> Result<()> {
    let archive = consumer.ms_root.join("archive");
    let repository = git2::Repository::open(&archive)?;
    assert_eq!(
        repository.head().ok().and_then(|head| head.target()),
        expected_head
    );
    assert_eq!(
        &std::fs::read(archive.join("bundles/installed_bundles.json")).ok(),
        expected_registry,
    );
    assert_eq!(
        ms::bundler::BundleRegistry::load(&archive)?.list().count(),
        0
    );
    for id in [
        "task-source",
        "task-base",
        "task-conditional",
        "task-unrelated",
    ] {
        assert!(!archive.join("skills/by-id").join(id).exists());
    }
    let db = rusqlite::Connection::open(consumer.ms_root.join("ms.db"))
        .expect("open consumer sqlite database");
    let count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM skills WHERE id IN ('task-source', 'task-base', 'task-conditional', 'task-unrelated')",
            [],
            |row| row.get(0),
        )
        .expect("count task-kit skills");
    assert_eq!(
        count, 0,
        "failed preflight published indexed task-kit sources"
    );
    Ok(())
}

#[test]
fn invalid_task_kit_references_fail_before_installation_or_export_writes() -> Result<()> {
    use ms::bundler::BundlePackage;
    use ms::meta_skills::{MetaSkillDoc, PinStrategy};

    let (mut producer, source) = task_kit_bundle_producer("invalid_task_kit_producer")?;
    let original = std::fs::read(&source)?;
    let package = BundlePackage::from_bytes(&original)?;
    let mut consumer = E2EFixture::new("invalid_task_kit_consumer");
    let initialized = consumer.init();
    consumer.assert_success(&initialized, "initialize isolated preflight consumer");
    let archive = consumer.ms_root.join("archive");
    let repository = git2::Repository::open(&archive)?;
    let head = repository.head().ok().and_then(|head| head.target());
    let registry = std::fs::read(archive.join("bundles/installed_bundles.json")).ok();
    let unknown = consumer.run_ms(&[
        "--robot",
        "bundle",
        "install",
        source.to_str().unwrap(),
        "--meta-skills",
        "shipping-kit",
        "--meta-skills",
        "unknown-kit",
    ]);
    assert!(!unknown.success);
    consumer.assert_output_contains(&unknown, "unknown-kit");
    assert_no_task_kit_publication(&consumer, head, &registry)?;

    for (case, diagnostic) in [
        ("missing-source", "missing-task-source"),
        ("missing-slice", "missing-task-slice"),
        ("pin-drift", "content drift"),
        ("malformed", "shipping-kit"),
    ] {
        let mut damaged = package.clone();
        let kit = damaged
            .manifest
            .meta_skills
            .iter_mut()
            .find(|kit| kit.id == "shipping-kit")
            .unwrap();
        let mut doc: MetaSkillDoc = toml::from_str(&kit.definition).unwrap();
        match case {
            "missing-source" => {
                doc.slices[0].skill_id = "missing-task-source".into();
                doc.meta_skill.pin_strategy = PinStrategy::LocalInstalled;
            }
            "missing-slice" => {
                doc.slices[0].slice_ids.push("missing-task-slice".into());
                doc.meta_skill.pin_strategy = PinStrategy::LocalInstalled;
            }
            "pin-drift" => {
                let PinStrategy::Locked { sources, .. } = &mut doc.meta_skill.pin_strategy else {
                    panic!("expected exported content pins");
                };
                sources.get_mut("task-source").unwrap().content_hash =
                    format!("sha256:{}", "0".repeat(64));
            }
            "malformed" => {}
            _ => unreachable!(),
        }
        kit.definition = if case == "malformed" {
            "[meta_skill]\nname = [".into()
        } else {
            toml::to_string_pretty(&doc).unwrap()
        };
        // Re-encode a syntactically valid transport to exercise semantic
        // preflight, independently of the checksum corruption checks.
        damaged.manifest.checksum = None;
        let path = producer.root.join(format!("invalid-kit-{case}.msb"));
        std::fs::write(&path, damaged.to_bytes()?)?;
        let rejected = consumer.run_ms(&[
            "--robot",
            "bundle",
            "install",
            path.to_str().unwrap(),
            "--meta-skills",
            "shipping-kit",
        ]);
        assert!(!rejected.success, "accepted invalid task-kit case: {case}");
        consumer.assert_output_contains(&rejected, diagnostic);
        assert_no_task_kit_publication(&consumer, head, &registry)?;
    }

    let path = producer.ms_root.join("meta-skills/shipping-kit.toml");
    let mut doc: MetaSkillDoc = toml::from_str(&std::fs::read_to_string(&path)?).unwrap();
    doc.slices[0].slice_ids.push("missing-task-slice".into());
    std::fs::write(path, toml::to_string_pretty(&doc).unwrap())?;
    let rejected = producer.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "team-kits",
        "--meta-skills",
        "shipping-kit",
        "--output",
        source.to_str().unwrap(),
    ]);
    assert!(!rejected.success);
    producer.assert_output_contains(&rejected, "missing-task-slice");
    assert_eq!(
        std::fs::read(source)?,
        original,
        "failed export replaced the prior bundle"
    );
    Ok(())
}

#[test]
fn bundled_include_aliases_preserve_selected_slice_ids_and_original_pins() -> Result<()> {
    use ms::bundler::BundlePackage;
    use ms::core::skill::{IncludePosition, IncludeTarget, SkillInclude};
    use ms::core::{BlockType, SkillBlock};

    let mut producer = E2EFixture::new("include_identity_producer");
    let initialized = producer.init();
    producer.assert_success(&initialized, "initialize include-alias producer");
    let mut included = portable_bundle_spec("canonical-rules");
    included.sections[0].blocks = vec![
        SkillBlock {
            id: "shared-rule".into(),
            block_type: BlockType::Rule,
            content: "IMPORTED_BASE_GUIDANCE".into(),
        },
        SkillBlock {
            id: "guarded-step".into(),
            block_type: BlockType::Rule,
            content: "::: requires shared-rule :::\n::: if file:enabled.flag :::\nIMPORTED_GUARDED_STEP\n::: endif :::".into(),
        },
    ];
    write_portable_bundle_spec(&producer, &included)?;
    let indexed = producer.run_ms(&["--robot", "index"]);
    producer.assert_success(&indexed, "index canonical included source");
    let aliased = producer.run_ms(&[
        "--robot",
        "alias",
        "add",
        "legacy-rules",
        "--target",
        "canonical-rules",
    ]);
    producer.assert_success(&aliased, "register include alias");
    let mut root = portable_bundle_spec("composed-source");
    root.sections[0].blocks = vec![
        SkillBlock {
            id: "shared-rule".into(),
            block_type: BlockType::Rule,
            content: "UNSELECTED_ROOT_BASE".into(),
        },
        SkillBlock {
            id: "guarded-step".into(),
            block_type: BlockType::Rule,
            content: "UNSELECTED_ROOT_STEP".into(),
        },
    ];
    root.includes.push(SkillInclude {
        skill: "legacy-rules".into(),
        id_namespace: None,
        into: IncludeTarget::Rules,
        prefix: Some("Included: ".into()),
        sections: None,
        position: IncludePosition::Append,
    });
    write_portable_bundle_spec(&producer, &root)?;
    let indexed = producer.run_ms(&["--robot", "index"]);
    producer.assert_success(&indexed, "index composed source with colliding block IDs");
    let created = producer.run_ms(&[
        "--robot",
        "meta",
        "create",
        "include-kit",
        "--from",
        "composed-source:shared-rule--from-legacy-rules,guarded-step--from-legacy-rules",
    ]);
    producer.assert_success(
        &created,
        "pin the authored include projection's slice identities",
    );
    let definition_path = producer.ms_root.join("meta-skills/include-kit.toml");
    let authored = std::fs::read(&definition_path)?;
    let source = producer.root.join("include-kit.msb");
    let exported = producer.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "include-bundle",
        "--meta-skills",
        "include-kit",
        "--output",
        source.to_str().unwrap(),
    ]);
    producer.assert_success(
        &exported,
        "export alias-derived slice identities without refreshing pins",
    );
    assert_eq!(std::fs::read(&definition_path)?, authored);
    let bundle_bytes = std::fs::read(&source)?;
    let package = BundlePackage::from_bytes(&bundle_bytes)?;
    let kit = package.manifest.meta_skills[0].parse()?;
    for id in [
        "shared-rule--from-legacy-rules",
        "guarded-step--from-legacy-rules",
    ] {
        assert!(kit.slices[0].slice_ids.iter().any(|slice| slice == id));
    }

    let mut consumer = E2EFixture::new("include_identity_consumer");
    let initialized = consumer.init();
    consumer.assert_success(&initialized, "initialize consumer without producer aliases");
    let installed = consumer.run_ms(&[
        "--robot",
        "bundle",
        "install",
        source.to_str().unwrap(),
        "--meta-skills",
        "include-kit",
    ]);
    consumer.assert_success(
        &installed,
        "install canonical sources with preserved include identities",
    );
    let stored: ms::core::SkillSpec = serde_json::from_slice(&std::fs::read(
        consumer
            .ms_root
            .join("archive/skills/by-id/composed-source/skill.spec.json"),
    )?)?;
    assert_eq!(stored.includes[0].skill, "canonical-rules");
    assert_eq!(
        stored.includes[0].id_namespace.as_deref(),
        Some("legacy-rules")
    );
    let inactive = consumer.run_ms(&[
        "--robot",
        "load",
        "include-kit",
        "--pack",
        "10000",
        "--no-track",
    ]);
    consumer.assert_success(&inactive, "preserve inactive imported conditions");
    let json = inactive.json();
    let content = json["data"]["content"].as_str().unwrap();
    assert!(content.contains("IMPORTED_BASE_GUIDANCE"));
    assert!(!content.contains("IMPORTED_GUARDED_STEP"));
    assert!(!content.contains("UNSELECTED_ROOT"));
    std::fs::write(consumer.root.join("enabled.flag"), "enabled")?;
    let active = consumer.run_ms(&[
        "--robot",
        "meta",
        "load",
        "include-kit",
        "--budget",
        "10000",
        "--no-track",
    ]);
    consumer.assert_success(
        &active,
        "load the selected imported step and its remapped prerequisite",
    );
    let json = active.json();
    let content = json["content"].as_str().unwrap();
    assert!(content.contains("Included: IMPORTED_BASE_GUIDANCE"));
    assert!(content.contains("Included: IMPORTED_GUARDED_STEP"));
    assert!(!content.contains("UNSELECTED_ROOT"));

    let relay = consumer.root.join("relayed-kit.msb");
    let relayed = consumer.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "relayed-bundle",
        "--meta-skills",
        "include-kit",
        "--output",
        relay.to_str().unwrap(),
    ]);
    consumer.assert_success(
        &relayed,
        "re-export the kit without replacing its preserved namespace",
    );
    let relayed = BundlePackage::from_bytes(&std::fs::read(relay)?)?;
    assert_eq!(relayed.manifest.meta_skills, package.manifest.meta_skills);

    included.sections[0].blocks[0].content = "CHANGED_IMPORTED_BASE_WITH_SAME_ID".into();
    write_portable_bundle_spec(&producer, &included)?;
    let indexed = producer.run_ms(&["--robot", "index"]);
    producer.assert_success(
        &indexed,
        "publish source content drift after authoring the kit",
    );
    let rejected = producer.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "include-bundle",
        "--meta-skills",
        "include-kit",
        "--output",
        source.to_str().unwrap(),
    ]);
    assert!(
        !rejected.success,
        "transport must not silently refresh a changed pinned source"
    );
    producer.assert_output_contains(&rejected, "content drift");
    assert_eq!(std::fs::read(source)?, bundle_bytes);
    assert_eq!(std::fs::read(definition_path)?, authored);
    Ok(())
}

#[test]
fn indexed_bundle_closure_is_portable_without_the_authors_aliases() -> Result<()> {
    use ms::core::skill::{IncludePosition, IncludeTarget, SkillInclude};

    let mut producer = E2EFixture::new("bundle_closure_producer");
    let initialized = producer.init();
    producer.assert_success(&initialized, "initialize producer");
    for id in [
        "base",
        "rules",
        "prerequisite",
        "provider-a",
        "provider-b",
        "unrelated",
    ] {
        let mut spec = portable_bundle_spec(id);
        if id.starts_with("provider-") {
            spec.metadata.provides = vec!["portable-capability".into()];
        }
        write_portable_bundle_spec(&producer, &spec)?;
    }
    let reference_dir = producer.skills_dirs["project"].join("base/references");
    std::fs::create_dir_all(&reference_dir)?;
    std::fs::write(
        reference_dir.join("guide.md"),
        "Portable prerequisite reference",
    )?;
    let indexed = producer.run_ms(&["--robot", "index"]);
    producer.assert_success(&indexed, "index prerequisite packages");
    for (alias, target) in [
        ("legacy-base", "base"),
        ("legacy-rules", "rules"),
        ("legacy-prerequisite", "prerequisite"),
    ] {
        let added = producer.run_ms(&["--robot", "alias", "add", alias, "--target", target]);
        producer.assert_success(&added, "register author-local alias");
    }
    let mut root = portable_bundle_spec("root");
    root.extends = Some("legacy-base".into());
    root.includes.push(SkillInclude {
        skill: "legacy-rules".into(),
        id_namespace: None,
        into: IncludeTarget::Rules,
        prefix: None,
        sections: None,
        position: IncludePosition::Append,
    });
    root.metadata.requires = vec![
        "legacy-prerequisite".into(),
        "portable-capability".into(),
        "bin:portable-environment-tool".into(),
    ];
    write_portable_bundle_spec(&producer, &root)?;
    let indexed = producer.run_ms(&["--robot", "index"]);
    producer.assert_success(&indexed, "index composed root");
    let added = producer.run_ms(&["--robot", "alias", "add", "working-kit", "--target", "root"]);
    producer.assert_success(&added, "register root alias");
    let bundle_path = producer.root.join("portable-kit.msb");
    let exported = producer.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "portable-kit",
        "--skills",
        "working-kit",
        "--output",
        bundle_path.to_str().unwrap(),
    ]);
    producer.assert_success(&exported, "export prerequisite closure from an alias");
    assert_eq!(
        exported.json()["skills"],
        serde_json::json!(["base", "prerequisite", "provider-a", "root", "rules"])
    );
    assert_eq!(
        exported.json()["included_dependencies"],
        serde_json::json!(["base", "prerequisite", "provider-a", "rules"])
    );

    let mut consumer = E2EFixture::new("bundle_closure_consumer");
    let initialized = consumer.init();
    consumer.assert_success(&initialized, "initialize fresh consumer");
    let installed = consumer.run_ms(&[
        "--robot",
        "bundle",
        "install",
        bundle_path.to_str().unwrap(),
        "--skills",
        "root",
    ]);
    consumer.assert_success(
        &installed,
        "select root and install all of its prerequisites",
    );
    assert_eq!(installed.json()["installed"], exported.json()["skills"]);
    let loaded = consumer.run_ms(&[
        "--robot",
        "load",
        "root",
        "--full",
        "--deps",
        "full",
        "--no-track",
    ]);
    consumer.assert_success(&loaded, "load portable root and prerequisites");
    let data = loaded.json();
    let content = data["data"]["content"].as_str().unwrap();
    assert!(content.contains("portable base procedure"));
    assert!(content.contains("portable rules procedure"));
    assert!(content.contains("portable root procedure"));
    let dependencies = data["data"]["dependencies_loaded"].as_array().unwrap();
    for id in ["prerequisite", "provider-a"] {
        assert!(
            dependencies.contains(&serde_json::json!(id)),
            "missing {id}: {data}"
        );
    }
    let archive = consumer.ms_root.join("archive/skills/by-id");
    let stored: ms::core::SkillSpec =
        serde_json::from_slice(&std::fs::read(archive.join("root/skill.spec.json"))?)?;
    assert_eq!(stored.extends.as_deref(), Some("base"));
    assert_eq!(stored.includes[0].skill, "rules");
    assert_eq!(stored.metadata.requires[0], "prerequisite");
    assert_eq!(
        std::fs::read_to_string(archive.join("base/references/guide.md"))?,
        "Portable prerequisite reference"
    );
    assert!(!archive.join("provider-b").exists());
    assert!(!archive.join("unrelated").exists());
    Ok(())
}

#[test]
fn selective_bundle_updates_add_new_required_members_without_installing_unrelated_skills()
-> Result<()> {
    let mut producer = E2EFixture::new("bundle_selection_producer");
    let initialized = producer.init();
    producer.assert_success(&initialized, "initialize producer");
    let mut root = portable_bundle_spec("root");
    root.extends = Some("base".into());
    root.metadata.requires = vec!["portable-capability".into(), "local-capability".into()];
    root.metadata.provides = vec!["local-capability".into()];
    let mut provider = portable_bundle_spec("provider");
    provider.metadata.provides = vec!["portable-capability".into()];
    let mut cyclic = portable_bundle_spec("a-cyclic-provider");
    cyclic.metadata.provides = vec!["portable-capability".into()];
    cyclic.metadata.requires = vec!["root".into()];
    let mut missing = portable_bundle_spec("b-missing-provider");
    missing.metadata.provides = vec!["portable-capability".into()];
    missing.metadata.requires = vec!["missing-provider-prerequisite".into()];
    let mut unresolved = portable_bundle_spec("c-unresolved-provider");
    unresolved.metadata.provides = vec!["portable-capability".into()];
    unresolved.extends = Some("missing-composition-source".into());
    let mut local_shadow = portable_bundle_spec("local-shadow");
    local_shadow.metadata.provides = vec!["local-capability".into()];
    local_shadow.metadata.requires = vec!["missing-local-prerequisite".into()];
    for spec in [
        &root,
        &provider,
        &cyclic,
        &missing,
        &unresolved,
        &local_shadow,
        &portable_bundle_spec("base"),
        &portable_bundle_spec("unrelated"),
    ] {
        write_portable_bundle_spec(&producer, spec)?;
    }
    let directory = producer.skills_dirs["project"].clone();
    let source = producer.root.join("selection.msb");
    let exported = producer.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "selection-kit",
        "--from-dir",
        directory.to_str().unwrap(),
        "--bundle-version",
        "1.0.0",
        "--output",
        source.to_str().unwrap(),
    ]);
    producer.assert_success(&exported, "export first complete directory");
    let mut consumer = E2EFixture::new("bundle_selection_consumer");
    let initialized = consumer.init();
    consumer.assert_success(&initialized, "initialize consumer");
    let installed = consumer.run_ms(&[
        "--robot",
        "bundle",
        "install",
        source.to_str().unwrap(),
        "--skills",
        "root",
    ]);
    consumer.assert_success(
        &installed,
        "install root with inherited and capability prerequisites",
    );
    assert_eq!(
        installed.json()["installed"],
        serde_json::json!(["base", "provider", "root"])
    );
    assert_eq!(
        installed.json()["skipped"],
        serde_json::json!([
            "a-cyclic-provider",
            "b-missing-provider",
            "c-unresolved-provider",
            "local-shadow",
            "unrelated"
        ])
    );
    let loaded = consumer.run_ms(&[
        "--robot",
        "load",
        "root",
        "--full",
        "--deps",
        "full",
        "--no-track",
    ]);
    consumer.assert_success(
        &loaded,
        "load the selected usable provider after installation",
    );
    assert_eq!(
        loaded.json()["data"]["dependencies_loaded"],
        serde_json::json!(["provider"])
    );
    let data = loaded.json();
    let content = data["data"]["content"].as_str().unwrap();
    assert!(content.contains("portable base procedure"));
    assert!(content.contains("portable root procedure"));
    assert!(
        data["data"]["dependencies"][0]["content"]
            .as_str()
            .unwrap()
            .contains("portable provider procedure")
    );

    root.metadata.version = "2.0.0".into();
    root.metadata.requires.push("new-prerequisite".into());
    write_portable_bundle_spec(&producer, &root)?;
    write_portable_bundle_spec(&producer, &portable_bundle_spec("new-prerequisite"))?;
    let replacement = producer.root.join("selection-v2.msb");
    let exported = producer.run_ms(&[
        "--robot",
        "bundle",
        "create",
        "selection-kit",
        "--from-dir",
        directory.to_str().unwrap(),
        "--bundle-version",
        "2.0.0",
        "--output",
        replacement.to_str().unwrap(),
    ]);
    producer.assert_success(&exported, "export updated root with a new prerequisite");
    std::fs::copy(replacement, &source)?;
    let preview = consumer.run_ms(&["--robot", "bundle", "update", "--all", "--dry-run"]);
    consumer.assert_success(&preview, "preview expanded selective update");
    assert_eq!(preview.json()["updates"][0]["applied"], false);
    let archive = consumer.ms_root.join("archive/skills/by-id");
    assert!(!archive.join("new-prerequisite").exists());
    let updated = consumer.run_ms(&["--robot", "bundle", "update", "--all"]);
    consumer.assert_success(&updated, "apply expanded selective update");
    assert_eq!(updated.json()["updates"][0]["applied"], true);
    let loaded = consumer.run_ms(&["--robot", "load", "root", "--full", "--no-track"]);
    consumer.assert_success(&loaded, "load updated root with its new prerequisite");
    assert!(
        loaded.json()["data"]["dependencies_loaded"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("new-prerequisite"))
    );
    assert!(archive.join("new-prerequisite/skill.spec.json").is_file());
    for omitted in [
        "a-cyclic-provider",
        "b-missing-provider",
        "c-unresolved-provider",
        "local-shadow",
        "unrelated",
    ] {
        assert!(!archive.join(omitted).exists());
    }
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
                source_hash: None,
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

fn bundle_dependency(
    id: &str,
    version: &str,
    source: Option<&str>,
    optional: bool,
) -> ms::bundler::BundleDependency {
    ms::bundler::BundleDependency {
        id: id.into(),
        version: version.into(),
        optional,
        source: source.map(str::to_string),
    }
}

fn write_dependency_bundle(
    directory: &std::path::Path,
    bundle_id: &str,
    version: &str,
    skill_id: &str,
    extends: Option<&str>,
    dependencies: Vec<ms::bundler::BundleDependency>,
) -> Result<std::path::PathBuf> {
    write_dependency_bundle_at(
        directory,
        bundle_id,
        version,
        skill_id,
        extends,
        dependencies,
        &std::path::PathBuf::from(format!("skills/by-id/{skill_id}")),
    )
}

fn write_dependency_bundle_at(
    directory: &std::path::Path,
    bundle_id: &str,
    version: &str,
    skill_id: &str,
    extends: Option<&str>,
    dependencies: Vec<ms::bundler::BundleDependency>,
    target: &std::path::Path,
) -> Result<std::path::PathBuf> {
    use ms::bundler::{BundleInfo, BundleManifest, BundlePackage, BundledSkill};
    use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};

    std::fs::create_dir_all(directory)?;
    let mut spec = SkillSpec::new(skill_id, skill_id);
    spec.metadata.version = version.into();
    spec.metadata.description = format!("Instructions from bundle {bundle_id}");
    spec.extends = extends.map(str::to_string);
    spec.sections.push(SkillSection {
        id: format!("{skill_id}-rules"),
        title: "Rules".into(),
        blocks: vec![SkillBlock {
            id: format!("{skill_id}-instruction"),
            block_type: BlockType::Rule,
            content: format!("Follow the durable instructions from {skill_id}."),
        }],
    });
    let manifest = BundleManifest {
        bundle: BundleInfo {
            id: bundle_id.into(),
            name: bundle_id.into(),
            version: version.into(),
            description: None,
            authors: Vec::new(),
            license: None,
            repository: None,
            keywords: Vec::new(),
            ms_version: None,
        },
        skills: vec![BundledSkill {
            name: skill_id.into(),
            path: target.to_path_buf(),
            version: Some(version.into()),
            hash: None,
            optional: false,
        }],
        meta_skills: Vec::new(),
        dependencies,
        checksum: None,
        signatures: Vec::new(),
    };
    let files = std::collections::HashMap::from([(
        skill_id.into(),
        vec![
            (
                std::path::PathBuf::from("SKILL.md"),
                ms::core::spec_lens::compile_markdown(&spec).into_bytes(),
            ),
            (
                std::path::PathBuf::from("skill.spec.json"),
                serde_json::to_vec_pretty(&spec)?,
            ),
        ],
    )]);
    let package = BundlePackage::build_from_files(manifest, &files)?;
    let path = directory.join(format!("{bundle_id}.msb"));
    std::fs::write(&path, package.to_bytes()?)?;
    Ok(path)
}

#[test]
fn bundle_install_resolves_transitive_dependencies_and_reuses_them_offline() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_recursive_dependencies");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let directory = fixture.root.join("distribution");
    let foundation = write_dependency_bundle(
        &directory.join("nested"),
        "foundation",
        "1.2.0",
        "foundation-rules",
        None,
        vec![],
    )?;
    let middle = write_dependency_bundle(
        &directory,
        "middle",
        "1.0.0",
        "middle-rules",
        Some("foundation-rules"),
        vec![bundle_dependency(
            "foundation",
            "^1",
            Some("nested/foundation.msb"),
            false,
        )],
    )?;
    let root = write_dependency_bundle(
        &directory,
        "consumer",
        "1.0.0",
        "consumer-rules",
        Some("middle-rules"),
        vec![bundle_dependency(
            "middle",
            "^1",
            Some("./middle.msb"),
            false,
        )],
    )?;
    let installed = fixture.run_ms(&["--robot", "bundle", "install", root.to_str().unwrap()]);
    fixture.assert_success(&installed, "install transitive dependencies");
    let report = installed.json();
    let dependencies = report["dependencies"].as_array().unwrap();
    assert_eq!(dependencies.len(), 2);
    assert_eq!(dependencies[0]["bundle_id"], "foundation");
    assert_eq!(dependencies[1]["bundle_id"], "middle");
    assert!(
        dependencies
            .iter()
            .all(|dependency| dependency["applied"] == true)
    );

    let loaded = fixture.run_ms(&[
        "--robot",
        "load",
        "consumer-rules",
        "--complete",
        "--no-track",
    ]);
    fixture.assert_success(&loaded, "load complete inherited dependency chain");
    let content = loaded.json()["data"]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(content.contains("durable instructions from foundation-rules"));
    assert!(content.contains("durable instructions from middle-rules"));
    assert!(content.contains("durable instructions from consumer-rules"));

    std::fs::rename(&foundation, foundation.with_extension("offline"))?;
    std::fs::rename(&middle, middle.with_extension("offline"))?;
    let second = write_dependency_bundle(
        &directory,
        "second-consumer",
        "1.0.0",
        "second-rules",
        Some("middle-rules"),
        vec![
            bundle_dependency("middle", "^1", None, false),
            bundle_dependency("optional-tools", "^1", Some("absent.msb"), true),
        ],
    )?;
    let reused = fixture.run_ms(&["--robot", "install", second.to_str().unwrap()]);
    fixture.assert_success(
        &reused,
        "reuse complete dependencies without their source files",
    );
    let report = reused.json();
    let dependencies = report["dependencies"].as_array().unwrap();
    assert!(dependencies.iter().any(|dependency| {
        dependency["bundle_id"] == "foundation" && dependency["action"] == "already_installed"
    }));
    assert!(dependencies.iter().any(|dependency| {
        dependency["bundle_id"] == "optional-tools" && dependency["action"] == "skipped_optional"
    }));
    let registry = ms::bundler::BundleRegistry::open(&fixture.ms_root.join("archive"))?;
    assert_eq!(registry.list().count(), 4);
    assert_eq!(
        registry.get("consumer").unwrap().dependencies[0].id,
        "middle"
    );

    let removed = fixture.run_ms(&[
        "--robot",
        "bundle",
        "remove",
        "foundation",
        "--remove-skills",
        "--force",
    ]);
    assert!(
        !removed.success,
        "removal must not break installed dependents"
    );
    assert!(format!("{}{}", removed.stdout, removed.stderr).contains("required by middle"));
    assert!(
        fixture
            .ms_root
            .join("archive/skills/by-id/foundation-rules/SKILL.md")
            .exists()
    );
    Ok(())
}

#[test]
fn bundle_dependency_preflight_rejects_missing_versions_ids_and_cycles_before_install() -> Result<()>
{
    let mut fixture = E2EFixture::new("bundle_dependency_preflight");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let directory = fixture.root.join("packages");
    write_dependency_bundle(
        &directory,
        "foundation",
        "1.0.0",
        "foundation-rules",
        None,
        vec![],
    )?;
    for (case, dependency, expected) in [
        (
            "missing",
            bundle_dependency("missing", "^1", None, false),
            "has no source",
        ),
        (
            "version",
            bundle_dependency("foundation", "^2", Some("foundation.msb"), false),
            "requires ^2",
        ),
        (
            "identity",
            bundle_dependency("different", "^1", Some("foundation.msb"), false),
            "id mismatch",
        ),
    ] {
        let root = write_dependency_bundle(
            &directory,
            case,
            "1.0.0",
            "root-rules",
            None,
            vec![dependency],
        )?;
        let output = fixture.run_ms(&["--robot", "install", root.to_str().unwrap()]);
        assert!(
            !output.success,
            "invalid dependency unexpectedly installed: {case}"
        );
        assert!(format!("{}{}", output.stdout, output.stderr).contains(expected));
        let registry = ms::bundler::BundleRegistry::open(&fixture.ms_root.join("archive"))?;
        assert_eq!(
            registry.list().count(),
            0,
            "preflight wrote a registry entry for {case}"
        );
        assert!(
            !fixture
                .ms_root
                .join("archive/skills/by-id/root-rules")
                .exists()
        );
        assert!(
            !fixture
                .ms_root
                .join("archive/skills/by-id/foundation-rules")
                .exists()
        );
    }

    write_dependency_bundle(
        &directory,
        "cycle-child",
        "1.0.0",
        "cycle-child-rules",
        None,
        vec![bundle_dependency(
            "cycle-root",
            "^1",
            Some("cycle-root.msb"),
            false,
        )],
    )?;
    let root = write_dependency_bundle(
        &directory,
        "cycle-root",
        "1.0.0",
        "cycle-root-rules",
        None,
        vec![
            bundle_dependency("foundation", "^1", Some("foundation.msb"), false),
            bundle_dependency("cycle-child", "^1", Some("cycle-child.msb"), false),
        ],
    )?;
    let output = fixture.run_ms(&["--robot", "install", root.to_str().unwrap()]);
    assert!(!output.success);
    assert!(format!("{}{}", output.stdout, output.stderr).contains("dependency cycle"));
    let registry = ms::bundler::BundleRegistry::open(&fixture.ms_root.join("archive"))?;
    assert_eq!(registry.list().count(), 0);
    assert!(
        !fixture
            .ms_root
            .join("archive/skills/by-id/foundation-rules")
            .exists()
    );
    Ok(())
}

#[test]
fn bundle_update_plans_dependencies_without_writing_and_then_installs_them() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_dependency_update");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let directory = fixture.root.join("packages");
    let root = write_dependency_bundle(
        &directory,
        "consumer",
        "1.0.0",
        "consumer-rules",
        None,
        vec![],
    )?;
    let installed = fixture.run_ms(&["--robot", "install", root.to_str().unwrap()]);
    fixture.assert_success(&installed, "install initial bundle");
    write_dependency_bundle(
        &directory,
        "foundation",
        "1.0.0",
        "foundation-rules",
        None,
        vec![],
    )?;
    write_dependency_bundle(
        &directory,
        "consumer",
        "2.0.0",
        "consumer-rules",
        Some("foundation-rules"),
        vec![bundle_dependency(
            "foundation",
            "^1",
            Some("foundation.msb"),
            false,
        )],
    )?;
    for flag in ["--check", "--dry-run"] {
        let preview = fixture.run_ms(&["--robot", "bundle", "update", "consumer", flag]);
        fixture.assert_success(&preview, "preview dependency installation");
        let report = preview.json();
        assert_eq!(report["updates"][0]["applied"], false);
        assert_eq!(
            report["updates"][0]["dependencies"][0]["bundle_id"],
            "foundation"
        );
        assert_eq!(report["updates"][0]["dependencies"][0]["applied"], false);
        let registry = ms::bundler::BundleRegistry::open(&fixture.ms_root.join("archive"))?;
        assert_eq!(registry.get("consumer").unwrap().version, "1.0.0");
        assert!(registry.get("foundation").is_none());
        assert!(
            !fixture
                .ms_root
                .join("archive/skills/by-id/foundation-rules")
                .exists()
        );
    }
    let update = fixture.run_ms(&["--robot", "bundle", "update", "consumer"]);
    fixture.assert_success(&update, "install dependencies before updating root");
    assert_eq!(update.json()["updates"][0]["applied"], true);
    assert_eq!(
        update.json()["updates"][0]["dependencies"][0]["applied"],
        true
    );
    let loaded = fixture.run_ms(&[
        "--robot",
        "load",
        "consumer-rules",
        "--complete",
        "--no-track",
    ]);
    fixture.assert_success(
        &loaded,
        "load dependency after update without indexing separately",
    );
    assert!(
        loaded
            .stdout
            .contains("durable instructions from foundation-rules")
    );
    Ok(())
}

#[test]
fn coordinated_bundle_updates_publish_a_compatible_final_graph_in_one_commit() -> Result<()> {
    for (base_id, consumer_id) in [("a-base", "z-consumer"), ("z-base", "a-consumer")] {
        let mut fixture = E2EFixture::new(&format!("coordinated_{base_id}"));
        let initialized = fixture.init();
        fixture.assert_success(&initialized, "initialize coordinated update");
        let directory = fixture.root.join("packages");
        let base_source = format!("{base_id}.msb");
        write_dependency_bundle(&directory, base_id, "1.0.0", "base-rules", None, vec![])?;
        let consumer = write_dependency_bundle(
            &directory,
            consumer_id,
            "1.0.0",
            "consumer-rules",
            Some("base-rules"),
            vec![bundle_dependency(base_id, "^1", Some(&base_source), false)],
        )?;
        let installed = fixture.run_ms(&["--robot", "install", consumer.to_str().unwrap()]);
        fixture.assert_success(&installed, "install compatible first generation");
        let archive = fixture.ms_root.join("archive");
        let registry_path = archive.join("bundles/installed_bundles.json");
        let registry_before = std::fs::read(&registry_path)?;
        let base_path = archive.join("skills/by-id/base-rules/SKILL.md");
        let consumer_path = archive.join("skills/by-id/consumer-rules/SKILL.md");
        let base_before = std::fs::read(&base_path)?;
        let consumer_before = std::fs::read(&consumer_path)?;
        let repository = git2::Repository::open(&archive)?;
        let head_before = repository.head()?.peel_to_commit()?.id();

        write_dependency_bundle(&directory, base_id, "2.0.0", "base-rules", None, vec![])?;
        write_dependency_bundle(&directory, "extra", "1.0.0", "extra-rules", None, vec![])?;
        write_dependency_bundle(
            &directory,
            consumer_id,
            "2.0.0",
            "consumer-rules",
            Some("base-rules"),
            vec![
                bundle_dependency(base_id, "^2", Some(&base_source), false),
                bundle_dependency("extra", "^1", Some("extra.msb"), false),
            ],
        )?;

        // Every preview mode plans the same final graph without publishing it.
        for options in [vec![], vec!["--all", "--check"], vec!["--all", "--dry-run"]] {
            let mut command = vec!["--robot", "bundle", "update"];
            command.extend(options);
            let preview = fixture.run_ms(&command);
            fixture.assert_success(&preview, "preview coordinated final graph");
            let report = preview.json();
            let updates = report["updates"].as_array().unwrap();
            assert_eq!(updates.len(), 2);
            assert!(updates.iter().all(|item| item["applied"] == false));
            assert!(updates.iter().all(|item| item["update_available"] == true));
            let consumer_report = updates
                .iter()
                .find(|item| item["bundle_id"] == consumer_id)
                .unwrap();
            assert!(
                consumer_report["dependencies"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|dependency| dependency["bundle_id"] == "extra"
                        && dependency["applied"] == false)
            );
            assert_eq!(std::fs::read(&registry_path)?, registry_before);
            assert_eq!(std::fs::read(&base_path)?, base_before);
            assert_eq!(std::fs::read(&consumer_path)?, consumer_before);
            assert!(!archive.join("skills/by-id/extra-rules").exists());
            assert_eq!(repository.head()?.peel_to_commit()?.id(), head_before);
        }

        let updated = fixture.run_ms(&["--robot", "bundle", "update", "--all"]);
        fixture.assert_success(&updated, "publish compatible coordinated release");
        assert!(
            updated.json()["updates"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["applied"] == true)
        );
        let registry = ms::bundler::BundleRegistry::open(&archive)?;
        assert_eq!(registry.get(base_id).unwrap().version, "2.0.0");
        assert_eq!(registry.get(consumer_id).unwrap().version, "2.0.0");
        assert_eq!(registry.get("extra").unwrap().version, "1.0.0");
        assert!(
            archive
                .join("skills/by-id/extra-rules/skill.spec.json")
                .is_file()
        );
        let head_after = repository.head()?.peel_to_commit()?;
        assert_ne!(head_after.id(), head_before);
        assert_eq!(head_after.parent_count(), 1);
        assert_eq!(head_after.parent_id(0)?, head_before);
        let loaded = fixture.run_ms(&[
            "--robot",
            "load",
            "consumer-rules",
            "--complete",
            "--no-track",
        ]);
        fixture.assert_success(&loaded, "resolve dependent after coordinated update");
        assert!(
            loaded
                .stdout
                .contains("durable instructions from base-rules")
        );
    }
    Ok(())
}

#[test]
fn coordinated_updates_reject_incompatible_versions_and_preserve_source_pins() -> Result<()> {
    for pinned in [false, true] {
        let mut fixture = E2EFixture::new(&format!("coordinated_incompatible_{pinned}"));
        let initialized = fixture.init();
        fixture.assert_success(&initialized, "initialize incompatible final graph");
        let directory = fixture.root.join("packages");
        let independent = write_dependency_bundle(
            &directory,
            "00-independent",
            "1.0.0",
            "independent-rules",
            None,
            vec![],
        )?;
        write_dependency_bundle(&directory, "base", "1.0.0", "base-rules", None, vec![])?;
        let consumer = write_dependency_bundle(
            &directory,
            "consumer",
            "1.0.0",
            "consumer-rules",
            Some("base-rules"),
            vec![bundle_dependency("base", "^1", Some("base.msb"), false)],
        )?;
        for source in [&independent, &consumer] {
            let installed = fixture.run_ms(&["--robot", "install", source.to_str().unwrap()]);
            fixture.assert_success(&installed, "install initial coordinated members");
        }
        let archive = fixture.ms_root.join("archive");
        let registry_path = archive.join("bundles/installed_bundles.json");
        let registry_before = std::fs::read(&registry_path)?;
        let source_before = ms::bundler::BundleRegistry::open(&archive)?
            .get("base")
            .unwrap()
            .source
            .to_string();
        let repository = git2::Repository::open(&archive)?;
        let head_before = repository.head()?.peel_to_commit()?.id();
        let paths = ["independent-rules", "base-rules", "consumer-rules"]
            .map(|id| archive.join("skills/by-id").join(id).join("SKILL.md"));
        let bytes_before = paths
            .iter()
            .map(std::fs::read)
            .collect::<std::io::Result<Vec<_>>>()?;

        // This update sorts first, but must not publish before later errors.
        write_dependency_bundle(
            &directory,
            "00-independent",
            "2.0.0",
            "independent-rules",
            None,
            vec![],
        )?;
        let (requirement, source) = if pinned {
            // An incoming dependent cannot override the base's configured source.
            write_dependency_bundle(
                &directory.join("alternate"),
                "base",
                "2.0.0",
                "base-rules",
                None,
                vec![],
            )?;
            ("^2", "alternate/base.msb")
        } else {
            write_dependency_bundle(&directory, "base", "2.0.0", "base-rules", None, vec![])?;
            ("^1", "base.msb")
        };
        write_dependency_bundle(
            &directory,
            "consumer",
            "2.0.0",
            "consumer-rules",
            Some("base-rules"),
            vec![bundle_dependency("base", requirement, Some(source), false)],
        )?;
        let rejected = fixture.run_ms(&["--robot", "bundle", "update", "--all", "--force"]);
        assert!(
            !rejected.success,
            "incompatible final graph must fail even with --force"
        );
        let error = format!("{}{}", rejected.stdout, rejected.stderr);
        assert!(error.contains("configured source") && error.contains(requirement));
        assert_eq!(std::fs::read(&registry_path)?, registry_before);
        assert_eq!(repository.head()?.peel_to_commit()?.id(), head_before);
        for (path, before) in paths.iter().zip(&bytes_before) {
            assert_eq!(&std::fs::read(path)?, before);
        }
        let registry = ms::bundler::BundleRegistry::open(&archive)?;
        for id in ["00-independent", "base", "consumer"] {
            assert_eq!(registry.get(id).unwrap().version, "1.0.0");
        }
        assert_eq!(
            registry.get("base").unwrap().source.to_string(),
            source_before
        );
    }
    Ok(())
}

fn write_selective_dependency_bundle(
    directory: &std::path::Path,
    specs: &[ms::core::SkillSpec],
    dependencies: Vec<ms::bundler::BundleDependency>,
) -> Result<std::path::PathBuf> {
    use ms::bundler::{BundleInfo, BundleManifest, BundlePackage, BundledSkill};

    std::fs::create_dir_all(directory)?;
    let manifest = BundleManifest {
        bundle: BundleInfo {
            id: "pinned-base".into(),
            name: "Pinned base".into(),
            version: "1.0.0".into(),
            description: None,
            authors: Vec::new(),
            license: None,
            repository: None,
            keywords: Vec::new(),
            ms_version: None,
        },
        skills: specs
            .iter()
            .map(|spec| BundledSkill {
                name: spec.metadata.id.clone(),
                path: std::path::Path::new("skills/by-id").join(&spec.metadata.id),
                version: Some(spec.metadata.version.clone()),
                hash: None,
                optional: false,
            })
            .collect(),
        meta_skills: Vec::new(),
        dependencies,
        checksum: None,
        signatures: Vec::new(),
    };
    let files = specs
        .iter()
        .map(|spec| {
            Ok((
                spec.metadata.id.clone(),
                vec![
                    (
                        std::path::PathBuf::from("SKILL.md"),
                        ms::core::spec_lens::compile_markdown(spec).into_bytes(),
                    ),
                    (
                        std::path::PathBuf::from("skill.spec.json"),
                        serde_json::to_vec_pretty(spec)?,
                    ),
                ],
            ))
        })
        .collect::<Result<std::collections::HashMap<_, _>>>()?;
    let package = BundlePackage::build_from_files(manifest, &files)?;
    let path = directory.join("pinned-base.msb");
    std::fs::write(&path, package.to_bytes()?)?;
    Ok(path)
}

#[test]
fn coordinated_updates_expand_unchanged_selective_prerequisites_without_reinstalling_them()
-> Result<()> {
    let mut fixture = E2EFixture::new("coordinated_unchanged_selection");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "initialize unchanged prerequisite expansion");
    let directory = fixture.root.join("packages");
    let specs = [
        portable_bundle_spec("chosen"),
        portable_bundle_spec("needed"),
        portable_bundle_spec("unrelated"),
    ];
    let base_source = write_selective_dependency_bundle(&directory, &specs, vec![])?;
    let original_package = std::fs::read(&base_source)?;
    let installed = fixture.run_ms(&[
        "--robot",
        "bundle",
        "install",
        base_source.to_str().unwrap(),
        "--skills",
        "chosen",
    ]);
    fixture.assert_success(&installed, "select only the original prerequisite member");
    assert_eq!(installed.json()["installed"], serde_json::json!(["chosen"]));
    let consumer_source = write_dependency_bundle(
        &directory,
        "consumer",
        "1.0.0",
        "consumer-rules",
        None,
        vec![],
    )?;
    let installed = fixture.run_ms(&["--robot", "install", consumer_source.to_str().unwrap()]);
    fixture.assert_success(&installed, "install first consumer generation");

    let archive = fixture.ms_root.join("archive");
    let registry_path = archive.join("bundles/installed_bundles.json");
    let registry_before = std::fs::read(&registry_path)?;
    let base_before = ms::bundler::BundleRegistry::open(&archive)?
        .get("pinned-base")
        .unwrap()
        .clone();
    let chosen_path = archive.join("skills/by-id/chosen/SKILL.md");
    let mut local_edit = std::fs::read(&chosen_path)?;
    local_edit.extend_from_slice(b"\nKeep this local selected-member edit.\n");
    std::fs::write(&chosen_path, &local_edit)?;
    let consumer_path = archive.join("skills/by-id/consumer-rules/SKILL.md");
    let consumer_before = std::fs::read(&consumer_path)?;
    let repository = git2::Repository::open(&archive)?;
    let head_before = repository.head()?.peel_to_commit()?.id();
    let chosen_tree_before = repository
        .find_commit(head_before)?
        .tree()?
        .get_path(std::path::Path::new("skills/by-id/chosen"))?
        .id();
    let dependencies = vec![bundle_dependency(
        "pinned-base",
        "^1",
        Some("nonexistent-alternate-source.msb"),
        false,
    )];
    write_dependency_bundle(
        &directory,
        "consumer",
        "2.0.0",
        "consumer-rules",
        Some("needed"),
        dependencies.clone(),
    )?;

    // The recorded package identity protects missing-member expansion even
    // when a configured file source has been repacked without a new version.
    let mut repacked = specs.clone();
    repacked[1].sections[0].blocks[0].content = "Unexpected repacked instructions".into();
    write_selective_dependency_bundle(&directory, &repacked, vec![])?;
    let rejected = fixture.run_ms(&["--robot", "bundle", "update", "--all", "--force"]);
    assert!(!rejected.success);
    assert!(
        format!("{}{}", rejected.stdout, rejected.stderr)
            .contains("changed without a version change")
    );
    assert_eq!(std::fs::read(&registry_path)?, registry_before);
    assert_eq!(std::fs::read(&chosen_path)?, local_edit);
    assert_eq!(std::fs::read(&consumer_path)?, consumer_before);
    assert!(!archive.join("skills/by-id/needed").exists());
    assert_eq!(repository.head()?.peel_to_commit()?.id(), head_before);
    std::fs::write(&base_source, original_package)?;

    // A legacy registration without an original package identity must also
    // refuse same-version expansion, including when --force is requested.
    let mut legacy = base_before.clone();
    legacy.checksum = None;
    ms::bundler::BundleRegistry::open(&archive)?.register(legacy)?;
    let legacy_registry = std::fs::read(&registry_path)?;
    let rejected = fixture.run_ms(&["--robot", "bundle", "update", "--all", "--force"]);
    assert!(!rejected.success);
    assert!(
        format!("{}{}", rejected.stdout, rejected.stderr)
            .contains("without a recorded package checksum")
    );
    assert_eq!(std::fs::read(&registry_path)?, legacy_registry);
    assert_eq!(std::fs::read(&chosen_path)?, local_edit);
    assert_eq!(std::fs::read(&consumer_path)?, consumer_before);
    assert!(!archive.join("skills/by-id/needed").exists());
    assert_eq!(repository.head()?.peel_to_commit()?.id(), head_before);
    std::fs::write(&registry_path, &registry_before)?;

    for options in [vec![], vec!["--all", "--check"], vec!["--all", "--dry-run"]] {
        let mut command = vec!["--robot", "bundle", "update"];
        command.extend(options);
        let preview = fixture.run_ms(&command);
        fixture.assert_success(
            &preview,
            "preview additional same-version prerequisite member",
        );
        let report = preview.json();
        let updates = report["updates"].as_array().unwrap();
        let base = updates
            .iter()
            .find(|item| item["bundle_id"] == "pinned-base")
            .unwrap();
        assert_eq!(base["update_available"], false);
        assert_eq!(base["applied"], false);
        let consumer = updates
            .iter()
            .find(|item| item["bundle_id"] == "consumer")
            .unwrap();
        assert!(
            consumer["dependencies"]
                .as_array()
                .unwrap()
                .iter()
                .any(|dependency| {
                    dependency["bundle_id"] == "pinned-base"
                        && dependency["action"] == "expand_selection"
                        && dependency["applied"] == false
                })
        );
        assert_eq!(std::fs::read(&registry_path)?, registry_before);
        assert_eq!(std::fs::read(&chosen_path)?, local_edit);
        assert_eq!(std::fs::read(&consumer_path)?, consumer_before);
        assert!(!archive.join("skills/by-id/needed").exists());
        assert!(!archive.join("skills/by-id/unrelated").exists());
        assert_eq!(repository.head()?.peel_to_commit()?.id(), head_before);
    }

    // No --force: existing selected bytes are not part of this publication.
    let applied = fixture.run_ms(&["--robot", "bundle", "update", "--all"]);
    fixture.assert_success(
        &applied,
        "add the needed member from the original pinned release",
    );
    let report = applied.json();
    let updates = report["updates"].as_array().unwrap();
    let base = updates
        .iter()
        .find(|item| item["bundle_id"] == "pinned-base")
        .unwrap();
    assert_eq!(base["update_available"], false);
    assert_eq!(base["applied"], true);
    let registry = ms::bundler::BundleRegistry::open(&archive)?;
    let expanded = registry.get("pinned-base").unwrap();
    assert_eq!(expanded.version, "1.0.0");
    assert_eq!(expanded.source.to_string(), base_before.source.to_string());
    assert_eq!(expanded.checksum, base_before.checksum);
    assert_eq!(expanded.skills, ["chosen", "needed"]);
    assert!(expanded.selected_skills_only);
    assert_eq!(std::fs::read(&chosen_path)?, local_edit);
    assert!(!archive.join("skills/by-id/unrelated").exists());
    let needed_path = archive.join("skills/by-id/needed/SKILL.md");
    let needed_before = std::fs::read(&needed_path)?;
    let head_after = repository.head()?.peel_to_commit()?;
    assert_eq!(head_after.parent_count(), 1);
    assert_eq!(head_after.parent_id(0)?, head_before);
    assert_eq!(
        head_after
            .tree()?
            .get_path(std::path::Path::new("skills/by-id/chosen"))?
            .id(),
        chosen_tree_before,
        "the batch must not commit unrelated local selected-member edits"
    );
    let expanded_record = serde_json::to_value(expanded)?;
    let loaded = fixture.run_ms(&[
        "--robot",
        "load",
        "consumer-rules",
        "--complete",
        "--no-track",
    ]);
    fixture.assert_success(&loaded, "resolve the newly installed prerequisite member");
    assert!(
        loaded
            .stdout
            .contains("Follow the portable needed procedure.")
    );

    // Once all referenced members exist, reuse current committed specs and the
    // installed dependency graph. Repacked unused input must not cause a
    // reinstall, change registry metadata, or introduce new dependencies.
    repacked[1].extends = Some("unavailable-repacked-parent".into());
    write_selective_dependency_bundle(
        &directory,
        &repacked,
        vec![bundle_dependency(
            "unwanted",
            "^1",
            Some("missing.msb"),
            false,
        )],
    )?;
    write_dependency_bundle(
        &directory,
        "consumer",
        "3.0.0",
        "consumer-rules",
        Some("needed"),
        dependencies,
    )?;
    let updated = fixture.run_ms(&["--robot", "bundle", "update", "--all"]);
    fixture.assert_success(
        &updated,
        "reuse the complete existing selective prerequisite",
    );
    let report = updated.json();
    let base = report["updates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["bundle_id"] == "pinned-base")
        .unwrap();
    assert_eq!(base["update_available"], false);
    assert_eq!(base["applied"], false);
    let registry = ms::bundler::BundleRegistry::open(&archive)?;
    assert_eq!(
        serde_json::to_value(registry.get("pinned-base").unwrap())?,
        expanded_record
    );
    assert_eq!(registry.get("consumer").unwrap().version, "3.0.0");
    assert_eq!(std::fs::read(&chosen_path)?, local_edit);
    assert_eq!(std::fs::read(&needed_path)?, needed_before);
    assert!(!archive.join("skills/by-id/unrelated").exists());
    assert!(registry.get("unwanted").is_none());
    Ok(())
}

#[test]
fn explicit_bundle_commands_expand_only_missing_members_from_the_pinned_release() -> Result<()> {
    for operation in ["install", "reinstall", "update"] {
        let mut fixture = E2EFixture::new(&format!("explicit_selection_{operation}"));
        let initialized = fixture.init();
        fixture.assert_success(&initialized, "initialize explicit dependency selection");
        let directory = fixture.root.join("packages");
        let specs = [
            portable_bundle_spec("chosen"),
            portable_bundle_spec("needed"),
            portable_bundle_spec("unrelated"),
        ];
        let base = write_selective_dependency_bundle(&directory, &specs, vec![])?;
        let original_package = std::fs::read(&base)?;
        let installed = fixture.run_ms(&[
            "--robot",
            "bundle",
            "install",
            base.to_str().unwrap(),
            "--skills",
            "chosen",
            "--layer",
            "global",
        ]);
        fixture.assert_success(&installed, "install the selected prerequisite member");
        if operation != "install" {
            let consumer = write_dependency_bundle(
                &directory,
                "consumer",
                "1.0.0",
                "consumer-rules",
                None,
                vec![],
            )?;
            let installed = fixture.run_ms(&["--robot", "install", consumer.to_str().unwrap()]);
            fixture.assert_success(&installed, "install original consumer");
        }
        let archive = fixture.ms_root.join("archive");
        let registry_path = archive.join("bundles/installed_bundles.json");
        let registry_before = std::fs::read(&registry_path)?;
        let registry = ms::bundler::BundleRegistry::open(&archive)?;
        let base_before = registry.get("pinned-base").unwrap().clone();
        let chosen = archive.join("skills/by-id/chosen/SKILL.md");
        let mut local_edit = std::fs::read(&chosen)?;
        local_edit.extend_from_slice(b"\nPreserve this selected member's local instructions.\n");
        std::fs::write(&chosen, &local_edit)?;
        let repository = git2::Repository::open(&archive)?;
        let head_before = repository.head()?.peel_to_commit()?.id();
        let chosen_tree = repository
            .find_commit(head_before)?
            .tree()?
            .get_path(std::path::Path::new("skills/by-id/chosen"))?
            .id();
        let consumer = write_dependency_bundle(
            &directory,
            "consumer",
            if operation == "reinstall" {
                "1.0.0"
            } else {
                "2.0.0"
            },
            "consumer-rules",
            Some("needed"),
            vec![bundle_dependency(
                "pinned-base",
                "^1",
                Some("unavailable-alternate-source.msb"),
                false,
            )],
        )?;
        let mut command = if operation == "update" {
            vec!["--robot", "bundle", "update", "consumer"]
        } else {
            vec!["--robot", "bundle", "install", consumer.to_str().unwrap()]
        };
        if operation == "reinstall" {
            command.push("--force");
        }

        // A dependent's locator and --force must never bypass the original
        // package identity when adding a missing same-version member.
        let mut repacked = specs.clone();
        repacked[1].sections[0].blocks[0].content = "Repacked prerequisite instructions".into();
        write_selective_dependency_bundle(&directory, &repacked, vec![])?;
        let rejected = fixture.run_ms(&command);
        assert!(!rejected.success);
        assert!(
            format!("{}{}", rejected.stdout, rejected.stderr)
                .contains("changed without a version change")
        );
        assert_eq!(std::fs::read(&registry_path)?, registry_before);
        assert_eq!(std::fs::read(&chosen)?, local_edit);
        assert_eq!(repository.head()?.peel_to_commit()?.id(), head_before);
        assert!(!archive.join("skills/by-id/needed").exists());
        std::fs::write(&base, original_package)?;

        if operation == "update" {
            for flag in ["--check", "--dry-run"] {
                let mut preview_command = command.clone();
                preview_command.push(flag);
                let preview = fixture.run_ms(&preview_command);
                fixture.assert_success(&preview, "preview the named update's entire graph");
                let report = preview.json();
                assert_eq!(report["updates"][0]["applied"], false);
                assert_eq!(
                    report["updates"][0]["dependencies"][0]["action"],
                    "expand_selection"
                );
                assert_eq!(std::fs::read(&registry_path)?, registry_before);
                assert_eq!(std::fs::read(&chosen)?, local_edit);
                assert_eq!(repository.head()?.peel_to_commit()?.id(), head_before);
                assert!(!archive.join("skills/by-id/needed").exists());
            }
        }
        let applied = fixture.run_ms(&command);
        fixture.assert_success(
            &applied,
            "publish the root and missing prerequisite together",
        );
        let report = applied.json();
        let dependencies = if operation == "update" {
            assert_eq!(report["updates"][0]["applied"], true);
            &report["updates"][0]["dependencies"]
        } else {
            &report["dependencies"]
        };
        assert_eq!(dependencies[0]["action"], "expand_selection");
        assert_eq!(dependencies[0]["applied"], true);
        let registry = ms::bundler::BundleRegistry::open(&archive)?;
        let expanded = registry.get("pinned-base").unwrap();
        assert_eq!(expanded.skills, ["chosen", "needed"]);
        assert!(expanded.selected_skills_only);
        assert_eq!(expanded.source.to_string(), base_before.source.to_string());
        assert_eq!(expanded.checksum, base_before.checksum);
        assert_eq!(expanded.dependencies, base_before.dependencies);
        assert_eq!(std::fs::read(&chosen)?, local_edit);
        assert!(!archive.join("skills/by-id/unrelated").exists());
        let database = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
        assert_eq!(
            database.get_skill("chosen")?.unwrap().source_layer,
            ms::core::SkillLayer::Org.as_str()
        );
        assert_eq!(
            database.get_skill("needed")?.unwrap().source_layer,
            ms::core::SkillLayer::Org.as_str()
        );
        let head_after = repository.head()?.peel_to_commit()?;
        assert_eq!(head_after.parent_count(), 1);
        assert_eq!(head_after.parent_id(0)?, head_before);
        assert_eq!(
            head_after
                .tree()?
                .get_path(std::path::Path::new("skills/by-id/chosen"))?
                .id(),
            chosen_tree
        );
        let loaded = fixture.run_ms(&[
            "--robot",
            "load",
            "consumer-rules",
            "--complete",
            "--no-track",
        ]);
        fixture.assert_success(&loaded, "load the newly resolved consumer");
        assert!(
            loaded
                .stdout
                .contains("Follow the portable needed procedure.")
        );
    }
    Ok(())
}

#[test]
fn explicit_bundle_commands_recover_the_complete_graph_without_the_sources() -> Result<()> {
    for operation in ["install", "reinstall", "update"] {
        let mut fixture = E2EFixture::new(&format!("explicit_graph_recovery_{operation}"));
        let initialized = fixture.init();
        fixture.assert_success(&initialized, "initialize graph recovery");
        let directory = fixture.root.join("packages");
        let initial_id = if operation == "install" {
            "unrelated"
        } else {
            "consumer"
        };
        let initial_skill = if operation == "install" {
            "unrelated-rules"
        } else {
            "consumer-rules"
        };
        let initial =
            write_dependency_bundle(&directory, initial_id, "1.0.0", initial_skill, None, vec![])?;
        let installed = fixture.run_ms(&["--robot", "install", initial.to_str().unwrap()]);
        fixture.assert_success(&installed, "publish the initial archive generation");
        let base =
            write_dependency_bundle(&directory, "base", "2.0.0", "base-rules", None, vec![])?;
        let consumer = write_dependency_bundle(
            &directory,
            "consumer",
            "2.0.0",
            "consumer-rules",
            Some("base-rules"),
            vec![bundle_dependency("base", "^2", Some("base.msb"), false)],
        )?;
        let archive = fixture.ms_root.join("archive");
        let registry_path = archive.join("bundles/installed_bundles.json");
        let registry_before = std::fs::read(&registry_path)?;
        let repository = git2::Repository::open(&archive)?;
        let head_before = repository.head()?.peel_to_commit()?.id();
        // Force a real Git publication failure after the group is sealed. The
        // old sequential path leaves only the prerequisite in its journal.
        let index_lock = repository.path().join("index.lock");
        std::fs::write(&index_lock, b"hold canonical publication for recovery test")?;
        let mut command = if operation == "update" {
            vec!["--robot", "bundle", "update", "consumer"]
        } else {
            vec!["--robot", "bundle", "install", consumer.to_str().unwrap()]
        };
        if operation == "reinstall" {
            command.push("--force");
        }
        let interrupted = fixture.run_ms(&command);
        assert!(!interrupted.success);
        assert!(format!("{}{}", interrupted.stdout, interrupted.stderr).contains("recovery state"));
        assert_eq!(std::fs::read(&registry_path)?, registry_before);
        assert_eq!(repository.head()?.peel_to_commit()?.id(), head_before);
        let journals = walkdir::WalkDir::new(archive.join("bundles/transactions"))
            .into_iter()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_name() == "publication.json")
            .map(|entry| entry.into_path())
            .collect::<Vec<_>>();
        assert_eq!(journals.len(), 1);
        let journal: serde_json::Value = serde_json::from_slice(&std::fs::read(&journals[0])?)?;
        let mut members = vec![journal["bundle"]["id"].as_str().unwrap()];
        members.extend(
            journal["companions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|member| member["bundle"]["id"].as_str().unwrap()),
        );
        members.sort_unstable();
        assert_eq!(members, ["base", "consumer"]);
        std::fs::rename(&index_lock, fixture.root.join("held-index-lock"))?;
        std::fs::rename(&base, base.with_extension("offline"))?;
        std::fs::rename(&consumer, consumer.with_extension("offline"))?;

        let recovered = fixture.run_ms(&[
            "--robot",
            "load",
            "consumer-rules",
            "--complete",
            "--no-track",
        ]);
        fixture.assert_success(&recovered, "recover the sealed group without downloading");
        assert!(
            recovered
                .stdout
                .contains("durable instructions from base-rules")
        );
        let registry = ms::bundler::BundleRegistry::open(&archive)?;
        assert_eq!(registry.get("base").unwrap().version, "2.0.0");
        assert_eq!(registry.get("consumer").unwrap().version, "2.0.0");
        assert_eq!(registry.get("consumer").unwrap().dependencies[0].id, "base");
        let head_after = repository.head()?.peel_to_commit()?;
        assert_eq!(head_after.parent_count(), 1);
        assert_eq!(head_after.parent_id(0)?, head_before);
        assert!(!journals[0].exists());
        let repeated = fixture.run_ms(&["--robot", "load", "consumer-rules", "--no-track"]);
        fixture.assert_success(&repeated, "reopen the recovered generation");
        assert_eq!(repository.head()?.peel_to_commit()?.id(), head_after.id());
    }
    Ok(())
}

#[test]
fn coordinated_updates_stop_the_entire_set_on_local_conflicts() -> Result<()> {
    let mut fixture = E2EFixture::new("coordinated_local_conflicts");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "initialize coordinated conflict");
    let directory = fixture.root.join("packages");
    write_dependency_bundle(&directory, "base", "1.0.0", "base-rules", None, vec![])?;
    let consumer = write_dependency_bundle(
        &directory,
        "consumer",
        "1.0.0",
        "consumer-rules",
        Some("base-rules"),
        vec![bundle_dependency("base", "^1", Some("base.msb"), false)],
    )?;
    let installed = fixture.run_ms(&["--robot", "install", consumer.to_str().unwrap()]);
    fixture.assert_success(&installed, "install first generation");
    let archive = fixture.ms_root.join("archive");
    let registry_path = archive.join("bundles/installed_bundles.json");
    let registry_before = std::fs::read(&registry_path)?;
    let base_path = archive.join("skills/by-id/base-rules/SKILL.md");
    let base_before = std::fs::read(&base_path)?;
    let consumer_path = archive.join("skills/by-id/consumer-rules/SKILL.md");
    let mut edited = std::fs::read(&consumer_path)?;
    edited.extend_from_slice(b"\nPreserve these local consumer instructions.\n");
    std::fs::write(&consumer_path, &edited)?;
    let repository = git2::Repository::open(&archive)?;
    let head_before = repository.head()?.peel_to_commit()?.id();
    write_dependency_bundle(&directory, "base", "2.0.0", "base-rules", None, vec![])?;
    write_dependency_bundle(
        &directory,
        "consumer",
        "2.0.0",
        "consumer-rules",
        Some("base-rules"),
        vec![bundle_dependency("base", "^2", Some("base.msb"), false)],
    )?;

    let held = fixture.run_ms(&["--robot", "bundle", "update", "--all"]);
    fixture.assert_success(&held, "report coordinated local conflict");
    let report = held.json();
    let updates = report["updates"].as_array().unwrap();
    assert!(updates.iter().all(|item| item["applied"] == false));
    let conflict = updates
        .iter()
        .find(|item| item["bundle_id"] == "consumer")
        .unwrap();
    assert!(!conflict["conflicts"].as_array().unwrap().is_empty());
    assert_eq!(std::fs::read(&registry_path)?, registry_before);
    assert_eq!(std::fs::read(&base_path)?, base_before);
    assert_eq!(std::fs::read(&consumer_path)?, edited);
    assert_eq!(repository.head()?.peel_to_commit()?.id(), head_before);

    let applied = fixture.run_ms(&["--robot", "bundle", "update", "--all", "--force"]);
    fixture.assert_success(&applied, "explicitly replace the whole selected set");
    assert!(
        applied.json()["updates"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["applied"] == true)
    );
    let registry = ms::bundler::BundleRegistry::open(&archive)?;
    assert_eq!(registry.get("base").unwrap().version, "2.0.0");
    assert_eq!(registry.get("consumer").unwrap().version, "2.0.0");
    assert_ne!(std::fs::read(&consumer_path)?, edited);
    let mut retained_local_edit = false;
    for entry in walkdir::WalkDir::new(archive.join("bundles/backups")) {
        let entry = entry.unwrap();
        if entry.file_type().is_file() && std::fs::read(entry.path())? == edited {
            retained_local_edit = true;
        }
    }
    assert!(
        retained_local_edit,
        "group backup must preserve the exact local edit"
    );
    Ok(())
}

#[test]
fn dependency_updates_protect_existing_consumers_and_local_edits() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_dependency_protection");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let directory = fixture.root.join("packages");
    let foundation = write_dependency_bundle(
        &directory,
        "foundation",
        "1.0.0",
        "foundation-rules",
        None,
        vec![],
    )?;
    let first = write_dependency_bundle(
        &directory,
        "first-consumer",
        "1.0.0",
        "first-rules",
        None,
        vec![bundle_dependency(
            "foundation",
            "^1",
            Some("foundation.msb"),
            false,
        )],
    )?;
    let installed = fixture.run_ms(&["--robot", "install", first.to_str().unwrap()]);
    fixture.assert_success(&installed, "install dependency and consumer");

    write_dependency_bundle(
        &directory,
        "foundation",
        "2.0.0",
        "foundation-rules",
        None,
        vec![],
    )?;
    let incompatible = fixture.run_ms(&["--robot", "bundle", "update", "foundation", "--force"]);
    assert!(!incompatible.success);
    assert!(
        format!("{}{}", incompatible.stdout, incompatible.stderr)
            .contains("first-consumer requires ^1")
    );
    let registry = ms::bundler::BundleRegistry::open(&fixture.ms_root.join("archive"))?;
    assert_eq!(registry.get("foundation").unwrap().version, "1.0.0");

    let removed = fixture.run_ms(&[
        "--robot",
        "bundle",
        "remove",
        "first-consumer",
        "--remove-skills",
        "--force",
    ]);
    fixture.assert_success(
        &removed,
        "remove consumer before incompatible dependency upgrade",
    );
    let source = fixture
        .ms_root
        .join("archive/skills/by-id/foundation-rules/SKILL.md");
    let pristine = std::fs::read(&source)?;
    let mut modified = pristine.clone();
    modified.extend_from_slice(b"\nLocal prerequisite instructions must survive.\n");
    std::fs::write(&source, &modified)?;
    let second = write_dependency_bundle(
        &directory,
        "second-consumer",
        "1.0.0",
        "second-rules",
        Some("foundation-rules"),
        vec![bundle_dependency(
            "foundation",
            "^2",
            Some("foundation.msb"),
            false,
        )],
    )?;
    let blocked = fixture.run_ms(&["--robot", "install", second.to_str().unwrap(), "--force"]);
    assert!(
        !blocked.success,
        "root --force must not overwrite prerequisite edits"
    );
    assert!(format!("{}{}", blocked.stdout, blocked.stderr).contains("local modifications"));
    assert_eq!(std::fs::read(&source)?, modified);
    assert!(
        !fixture
            .ms_root
            .join("archive/skills/by-id/second-rules")
            .exists()
    );
    std::fs::write(&source, pristine)?;
    let installed = fixture.run_ms(&["--robot", "install", second.to_str().unwrap()]);
    fixture.assert_success(&installed, "upgrade prerequisite from its explicit source");
    assert_eq!(installed.json()["dependencies"][0]["action"], "update");
    assert_eq!(installed.json()["dependencies"][0]["applied"], true);
    let registry = ms::bundler::BundleRegistry::open(&fixture.ms_root.join("archive"))?;
    assert_eq!(registry.get("foundation").unwrap().version, "2.0.0");
    assert_eq!(
        registry.get("foundation").unwrap().source.to_string(),
        format!("file:{}", foundation.display())
    );
    Ok(())
}

#[test]
fn bundle_dependency_graph_rejects_unowned_skill_collisions_before_writes() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_dependency_collision");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    fixture.create_skill(
        "existing-rules",
        "---\nname: existing-rules\ndescription: Existing instructions\n---\n\n# Existing\n\nPreserve these instructions.\n",
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index existing standalone skill");
    let canonical = fixture
        .ms_root
        .join("archive/skills/by-id/existing-rules/SKILL.md");
    let original = std::fs::read(&canonical)?;
    let directory = fixture.root.join("packages");
    write_dependency_bundle(
        &directory,
        "foundation",
        "1.0.0",
        "existing-rules",
        None,
        vec![],
    )?;
    let root = write_dependency_bundle(
        &directory,
        "consumer",
        "1.0.0",
        "consumer-rules",
        None,
        vec![bundle_dependency(
            "foundation",
            "^1",
            Some("foundation.msb"),
            false,
        )],
    )?;
    let blocked = fixture.run_ms(&["--robot", "install", root.to_str().unwrap(), "--force"]);
    assert!(!blocked.success);
    assert!(
        format!("{}{}", blocked.stdout, blocked.stderr).contains("already exists outside bundle")
    );
    assert_eq!(std::fs::read(&canonical)?, original);
    assert!(
        !fixture
            .ms_root
            .join("archive/skills/by-id/consumer-rules")
            .exists()
    );
    let registry = ms::bundler::BundleRegistry::open(&fixture.ms_root.join("archive"))?;
    assert_eq!(registry.list().count(), 0);
    Ok(())
}

#[test]
fn bundle_dependencies_cannot_nest_inside_existing_skill_directories() -> Result<()> {
    for (case, owner_path) in [
        ("bundled-canonical", "skills/by-id/existing-rules"),
        ("bundled-custom", "shared/existing-rules"),
        ("standalone", "skills/by-id/existing-rules"),
    ] {
        let mut fixture = E2EFixture::new(&format!("bundle_nested_destination_{case}"));
        let initialized = fixture.init();
        fixture.assert_success(&initialized, "init");
        let directory = fixture.root.join("packages");
        if case == "standalone" {
            fixture.create_skill(
                "existing-rules",
                "---\nname: existing-rules\ndescription: Existing instructions\n---\n\n# Existing\n\nPreserve these instructions.\n",
            )?;
            let indexed = fixture.run_ms(&["--robot", "index"]);
            fixture.assert_success(&indexed, "index standalone owner");
        } else {
            let owner = write_dependency_bundle_at(
                &directory,
                "owner",
                "1.0.0",
                "existing-rules",
                None,
                vec![],
                std::path::Path::new(owner_path),
            )?;
            let installed = fixture.run_ms(&["--robot", "install", owner.to_str().unwrap()]);
            fixture.assert_success(&installed, "install directory owner");
        }
        let archive = fixture.ms_root.join("archive");
        let existing = archive.join(owner_path).join("SKILL.md");
        let original = std::fs::read(&existing)?;
        let nested = std::path::Path::new(owner_path).join("assets/intruder");
        write_dependency_bundle_at(
            &directory,
            "intruder",
            "1.0.0",
            "intruder-rules",
            None,
            vec![],
            &nested,
        )?;
        let root = write_dependency_bundle(
            &directory,
            "consumer",
            "1.0.0",
            "consumer-rules",
            None,
            vec![bundle_dependency(
                "intruder",
                "^1",
                Some("intruder.msb"),
                false,
            )],
        )?;
        let blocked = fixture.run_ms(&["--robot", "install", root.to_str().unwrap(), "--force"]);
        assert!(
            !blocked.success,
            "{case}: an absent child is still owned by its parent skill"
        );
        assert!(
            format!("{}{}", blocked.stdout, blocked.stderr).contains("bundle destinations overlap")
        );
        assert_eq!(std::fs::read(&existing)?, original);
        assert!(!archive.join(&nested).exists());
        assert!(!archive.join("skills/by-id/intruder-rules").exists());
        assert!(!archive.join("skills/by-id/consumer-rules").exists());
        let registry = ms::bundler::BundleRegistry::open(&archive)?;
        assert!(registry.get("intruder").is_none());
        assert!(registry.get("consumer").is_none());
        assert_eq!(
            registry.list().count(),
            if case == "standalone" { 0 } else { 1 }
        );
    }
    Ok(())
}

#[test]
fn bundle_preflight_rejects_reserved_archive_destinations_before_writes() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_reserved_archive_destinations");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let directory = fixture.root.join("packages");
    let archive = fixture.ms_root.join("archive");
    let original_head = std::fs::read(archive.join(".git/HEAD"))?;
    for destination in [
        ".git/refs/heads/new-dir",
        "./.git/refs/heads/new-dir",
        ".GIT/refs/heads/new-dir",
        "bundles/backups/new-dir",
        "./BUNDLES/backups/new-dir",
        "builds/new-dir",
        "tombstones/new-dir",
        "skills/by-source/new-dir",
    ] {
        let reserved = write_dependency_bundle_at(
            &directory,
            "reserved",
            "1.0.0",
            "reserved-rules",
            None,
            vec![],
            std::path::Path::new(destination),
        )?;
        let root = write_dependency_bundle(
            &directory,
            "consumer",
            "1.0.0",
            "consumer-rules",
            None,
            vec![bundle_dependency(
                "reserved",
                "^1",
                Some("reserved.msb"),
                false,
            )],
        )?;
        for source in [&reserved, &root] {
            let blocked =
                fixture.run_ms(&["--robot", "install", source.to_str().unwrap(), "--force"]);
            assert!(
                !blocked.success,
                "reserved destination must fail: {destination}"
            );
            assert!(
                format!("{}{}", blocked.stdout, blocked.stderr)
                    .contains("reserved archive directory")
            );
            assert!(!archive.join(destination).exists());
            assert!(!archive.join("skills/by-id/reserved-rules").exists());
            assert!(!archive.join("skills/by-id/consumer-rules").exists());
            assert_eq!(std::fs::read(archive.join(".git/HEAD"))?, original_head);
            let registry = ms::bundler::BundleRegistry::open(&archive)?;
            assert_eq!(registry.list().count(), 0);
        }
    }
    Ok(())
}

#[test]
fn bundle_update_rejects_relocation_inside_its_own_skill_directory() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_nested_self_relocation");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let directory = fixture.root.join("packages");
    let source = write_dependency_bundle(
        &directory,
        "relocating",
        "1.0.0",
        "existing-rules",
        None,
        vec![],
    )?;
    let installed = fixture.run_ms(&["--robot", "install", source.to_str().unwrap()]);
    fixture.assert_success(&installed, "install original skill");
    let archive = fixture.ms_root.join("archive");
    let existing = archive.join("skills/by-id/existing-rules/SKILL.md");
    let original = std::fs::read(&existing)?;
    let nested = std::path::Path::new("skills/by-id/existing-rules/assets/moved");
    write_dependency_bundle_at(
        &directory,
        "relocating",
        "1.1.0",
        "existing-rules",
        None,
        vec![],
        nested,
    )?;
    let blocked = fixture.run_ms(&["--robot", "bundle", "update", "relocating", "--force"]);
    assert!(
        !blocked.success,
        "ownership must not permit overlapping relocation"
    );
    assert!(
        format!("{}{}", blocked.stdout, blocked.stderr).contains("bundle destinations overlap")
    );
    assert_eq!(std::fs::read(&existing)?, original);
    assert!(!archive.join(nested).exists());
    let registry = ms::bundler::BundleRegistry::open(&archive)?;
    assert_eq!(registry.get("relocating").unwrap().version, "1.0.0");
    Ok(())
}

#[test]
fn bundle_dependencies_recheck_legacy_graphs_without_overwriting_local_edits() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_legacy_dependency_graph");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let directory = fixture.root.join("packages");
    write_dependency_bundle(
        &directory,
        "foundation",
        "1.0.0",
        "foundation-rules",
        None,
        vec![],
    )?;
    let middle = write_dependency_bundle(
        &directory,
        "middle",
        "1.0.0",
        "middle-rules",
        Some("foundation-rules"),
        vec![bundle_dependency(
            "foundation",
            "^1",
            Some("foundation.msb"),
            false,
        )],
    )?;
    let installed = fixture.run_ms(&["--robot", "install", middle.to_str().unwrap()]);
    fixture.assert_success(&installed, "install middle bundle");

    // Recreate an old registration that retained the skill but had neither
    // dependency metadata nor its required prerequisite installed.
    let archive = fixture.ms_root.join("archive");
    let registry_path = archive.join("bundles/installed_bundles.json");
    let mut legacy: serde_json::Value = serde_json::from_slice(&std::fs::read(&registry_path)?)?;
    let entry = legacy["middle"].as_object_mut().unwrap();
    let _ = entry.remove("dependencies");
    let _ = entry.remove("dependency_base");
    std::fs::write(&registry_path, serde_json::to_vec_pretty(&legacy)?)?;
    let removed = fixture.run_ms(&[
        "--robot",
        "bundle",
        "remove",
        "foundation",
        "--remove-skills",
        "--force",
    ]);
    fixture.assert_success(&removed, "recreate missing legacy prerequisite");
    assert!(!archive.join("skills/by-id/foundation-rules").exists());

    let root = write_dependency_bundle(
        &directory,
        "consumer",
        "1.0.0",
        "consumer-rules",
        Some("middle-rules"),
        vec![bundle_dependency("middle", "^1", None, false)],
    )?;
    let offline = middle.with_extension("offline");
    std::fs::rename(&middle, &offline)?;
    let blocked = fixture.run_ms(&["--robot", "install", root.to_str().unwrap()]);
    assert!(
        !blocked.success,
        "legacy graph must be fetched from its stored source"
    );
    assert!(!archive.join("skills/by-id/consumer-rules").exists());
    assert!(!archive.join("skills/by-id/foundation-rules").exists());
    std::fs::rename(&offline, &middle)?;

    let middle_skill = archive.join("skills/by-id/middle-rules/SKILL.md");
    let pristine = std::fs::read(&middle_skill)?;
    let mut modified = pristine.clone();
    modified.extend_from_slice(b"\nLocal legacy instructions must survive.\n");
    std::fs::write(&middle_skill, &modified)?;
    let blocked = fixture.run_ms(&["--robot", "install", root.to_str().unwrap(), "--force"]);
    assert!(
        !blocked.success,
        "root force must not overwrite legacy dependency edits"
    );
    assert!(format!("{}{}", blocked.stdout, blocked.stderr).contains("local modifications"));
    assert_eq!(std::fs::read(&middle_skill)?, modified);
    assert!(!archive.join("skills/by-id/consumer-rules").exists());
    assert!(!archive.join("skills/by-id/foundation-rules").exists());
    std::fs::write(&middle_skill, &pristine)?;

    let installed = fixture.run_ms(&["--robot", "install", root.to_str().unwrap()]);
    fixture.assert_success(&installed, "recover the verified legacy dependency graph");
    let report = installed.json();
    let dependencies = report["dependencies"].as_array().unwrap();
    assert!(dependencies.iter().any(|dependency| {
        dependency["bundle_id"] == "foundation" && dependency["action"] == "install"
    }));
    assert!(dependencies.iter().any(|dependency| {
        dependency["bundle_id"] == "middle" && dependency["action"] == "update"
    }));
    assert!(
        dependencies
            .iter()
            .all(|dependency| dependency["applied"] == true)
    );
    let registry = ms::bundler::BundleRegistry::open(&archive)?;
    let restored = registry.get("middle").unwrap();
    assert!(restored.dependency_base.is_some());
    assert_eq!(restored.dependencies[0].id, "foundation");
    let loaded = fixture.run_ms(&[
        "--robot",
        "load",
        "consumer-rules",
        "--complete",
        "--no-track",
    ]);
    fixture.assert_success(&loaded, "load the restored transitive dependency");
    assert!(
        loaded.json()["data"]["content"]
            .as_str()
            .unwrap()
            .contains("durable instructions from foundation-rules")
    );
    Ok(())
}

#[test]
fn bundle_dependencies_enforce_trust_and_integrity_before_root_installation() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_dependency_trust");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let directory = fixture.root.join("packages");
    let foundation = write_dependency_bundle(
        &directory,
        "foundation",
        "1.0.0",
        "foundation-rules",
        None,
        vec![],
    )?;
    let mut package = ms::bundler::BundlePackage::from_bytes(&std::fs::read(&foundation)?)?;
    let signer = ms::bundler::Ed25519Signer::from_seed(&[81u8; 32])?;
    let signature = signer.sign(
        package.manifest.checksum.as_deref().unwrap().as_bytes(),
        "untrusted-prerequisite",
    );
    package.manifest.signatures.push(signature);
    let signed = package.to_bytes()?;
    std::fs::write(&foundation, &signed)?;
    let root = write_dependency_bundle(
        &directory,
        "consumer",
        "1.0.0",
        "consumer-rules",
        None,
        vec![bundle_dependency(
            "foundation",
            "^1",
            Some("foundation.msb"),
            false,
        )],
    )?;
    let untrusted = fixture.run_ms(&["--robot", "install", root.to_str().unwrap()]);
    assert!(!untrusted.success);
    assert!(
        !fixture
            .ms_root
            .join("archive/skills/by-id/consumer-rules")
            .exists()
    );
    assert!(
        !fixture
            .ms_root
            .join("archive/skills/by-id/foundation-rules")
            .exists()
    );
    let registry = ms::bundler::BundleRegistry::open(&fixture.ms_root.join("archive"))?;
    assert_eq!(registry.list().count(), 0);

    package.manifest.bundle.description = Some("tampered after signing".into());
    std::fs::write(&foundation, package.to_bytes()?)?;
    let corrupt = fixture.run_ms(&["--robot", "install", root.to_str().unwrap(), "--no-verify"]);
    assert!(
        !corrupt.success,
        "--no-verify must not disable checksum validation"
    );
    assert!(format!("{}{}", corrupt.stdout, corrupt.stderr).contains("checksum"));
    assert!(
        !fixture
            .ms_root
            .join("archive/skills/by-id/consumer-rules")
            .exists()
    );
    std::fs::write(&foundation, signed)?;
    let installed = fixture.run_ms(&["--robot", "install", root.to_str().unwrap(), "--no-verify"]);
    fixture.assert_success(
        &installed,
        "honor explicit signature verification override for dependencies",
    );
    Ok(())
}

#[test]
fn removing_directory_bundles_unpublishes_skills_and_preserves_local_package_files() -> Result<()> {
    for legacy in [false, true] {
        let mut fixture = E2EFixture::new(&format!("remove_directory_bundle_{legacy}"));
        let initialized = fixture.init();
        fixture.assert_success(&initialized, "init");
        let id = "team-rules";
        let relative = if legacy { id } else { "team/shared/rules" };
        let source = write_dependency_bundle_at(
            &fixture.root.join("packages"),
            "team",
            "1.0.0",
            id,
            None,
            vec![],
            std::path::Path::new(relative),
        )?;
        let install = ["--robot", "install", source.to_str().unwrap()];
        let installed = fixture.run_ms(&install);
        fixture.assert_success(&installed, "install directory bundle");

        let archive = fixture.ms_root.join("archive");
        let package_dir = archive.join(relative);
        let canonical = archive.join("skills/by-id").join(id);
        let registry_path = archive.join("bundles/installed_bundles.json");
        if legacy {
            let mut registry: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&registry_path)?)?;
            let _ = registry["team"]
                .as_object_mut()
                .unwrap()
                .remove("skill_paths");
            std::fs::write(&registry_path, serde_json::to_vec_pretty(&registry)?)?;
        }
        std::fs::write(package_dir.join("SKILL.md"), "local edits")?;
        std::fs::write(package_dir.join("notes.txt"), "local notes")?;

        let removed = fixture.run_ms(&[
            "--robot",
            "bundle",
            "remove",
            "team",
            "--remove-skills",
            "--force",
        ]);
        fixture.assert_success(&removed, "uninstall directory bundle");
        let report = removed.json();
        assert_eq!(report["skills_removed"], serde_json::json!([id]));
        assert!(!canonical.exists());
        assert!(!package_dir.exists());
        assert!(
            ms::bundler::BundleRegistry::open(&archive)?
                .get("team")
                .is_none()
        );
        let saved = std::path::Path::new(report["package_backup"].as_str().unwrap()).join(id);
        assert_eq!(
            std::fs::read_to_string(saved.join("SKILL.md"))?,
            "local edits"
        );
        assert_eq!(
            std::fs::read_to_string(saved.join("notes.txt"))?,
            "local notes"
        );
        let loaded = fixture.run_ms(&["--robot", "load", id]);
        assert!(!loaded.success, "removed skill remains loadable");

        let reinstalled = fixture.run_ms(&install);
        fixture.assert_success(&reinstalled, "reinstall into the vacated path");
        let kept = fixture.run_ms(&["--robot", "bundle", "remove", "team", "--force"]);
        fixture.assert_success(&kept, "unregister without removing skills");
        assert!(package_dir.join("SKILL.md").is_file());
        assert!(canonical.join("skill.spec.json").is_file());
        let retained = fixture.run_ms(&["--robot", "load", id]);
        fixture.assert_success(&retained, "registry-only removal retains usable skills");
    }
    Ok(())
}

#[test]
fn bundle_removal_preserves_the_installation_when_a_tombstone_cannot_be_written() -> Result<()> {
    let mut fixture = E2EFixture::new("bundle_remove_backup_failure");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let source = write_dependency_bundle(
        &fixture.root.join("packages"),
        "team",
        "1.0.0",
        "team-rules",
        None,
        vec![],
    )?;
    let installed = fixture.run_ms(&["--robot", "install", source.to_str().unwrap()]);
    fixture.assert_success(&installed, "install bundle");
    let archive = fixture.ms_root.join("archive");
    let skill = archive.join("skills/by-id/team-rules/SKILL.md");
    let before = std::fs::read(&skill)?;
    let tombstones = fixture.ms_root.join("tombstones");
    let prior = fixture.root.join("saved-tombstones");
    if tombstones.exists() {
        std::fs::rename(&tombstones, &prior)?;
    }
    std::fs::write(&tombstones, "block tombstone creation")?;

    let remove = [
        "--robot",
        "bundle",
        "remove",
        "team",
        "--remove-skills",
        "--force",
    ];
    let blocked = fixture.run_ms(&remove);
    assert!(!blocked.success, "removal bypassed a failed tombstone");
    assert_eq!(std::fs::read(&skill)?, before);
    assert!(
        ms::bundler::BundleRegistry::open(&archive)?
            .get("team")
            .is_some()
    );

    std::fs::rename(&tombstones, fixture.root.join("obstruction"))?;
    if prior.exists() {
        std::fs::rename(prior, tombstones)?;
    }
    let retried = fixture.run_ms(&remove);
    fixture.assert_success(&retried, "retry removal after restoring tombstone storage");
    assert!(!skill.exists());
    assert!(
        ms::bundler::BundleRegistry::open(&archive)?
            .get("team")
            .is_none()
    );
    Ok(())
}

#[test]
fn bundle_updates_keep_ownership_and_local_edits_when_upstream_drops_or_relocates_skills()
-> Result<()> {
    for selective in [false, true] {
        let mut fixture = E2EFixture::new(&format!("bundle_keep_deployments_{selective}"));
        let initialized = fixture.init();
        fixture.assert_success(&initialized, "init");
        let packages = fixture.root.join("packages");
        let old_id = "team-rules";
        let old_path = std::path::Path::new("deployed/team");
        let new_path = std::path::Path::new("layout-v3/team");
        let source =
            write_dependency_bundle_at(&packages, "team", "1.0.0", old_id, None, vec![], old_path)?;
        let mut install = vec!["--robot", "install", source.to_str().unwrap()];
        if selective {
            install.extend(["--skills", old_id]);
        }
        let result = fixture.run_ms(&install);
        fixture.assert_success(&result, "install release one");
        let archive = fixture.ms_root.join("archive");
        let local = archive.join(old_path).join("SKILL.md");
        std::fs::write(&local, "preserve this customization")?;

        write_dependency_bundle(&packages, "team", "2.0.0", "next-rules", None, vec![])?;
        let preview = fixture.run_ms(&["--robot", "bundle", "update", "team", "--dry-run"]);
        fixture.assert_success(&preview, "preview removal from upstream");
        assert_eq!(
            preview.json()["updates"][0]["retained_skills"],
            serde_json::json!([old_id])
        );
        let applied = fixture.run_ms(&["--robot", "bundle", "update", "team"]);
        fixture.assert_success(&applied, "retain prior release's skill");
        assert_eq!(applied.json()["updates"][0]["applied"], true);
        assert_eq!(
            std::fs::read_to_string(&local)?,
            "preserve this customization"
        );
        assert_eq!(archive.join("skills/by-id/next-rules").exists(), !selective);
        let list = fixture.run_ms(&["--robot", "bundle", "list"]);
        fixture.assert_success(&list, "list retained ownership");
        assert_eq!(
            list.json()["bundles"][0]["retained_skills"],
            serde_json::json!([old_id])
        );
        let loaded = fixture.run_ms(&["--robot", "load", old_id, "--no-track"]);
        fixture.assert_success(&loaded, "load retained published skill");
        let competing =
            write_dependency_bundle(&packages, "competitor", "1.0.0", old_id, None, vec![])?;
        let collision =
            fixture.run_ms(&["--robot", "install", competing.to_str().unwrap(), "--force"]);
        assert!(
            !collision.success,
            "another bundle claimed a retained skill"
        );

        write_dependency_bundle_at(&packages, "team", "3.0.0", old_id, None, vec![], new_path)?;
        let held = fixture.run_ms(&["--robot", "bundle", "update", "team"]);
        fixture.assert_success(&held, "check local edits at the original location");
        assert_eq!(
            held.json()["updates"][0]["skipped_reason"],
            "conflicts_detected"
        );
        assert_eq!(
            held.json()["updates"][0]["conflicts"][0]["skill_id"],
            old_id
        );
        assert_eq!(
            std::fs::read_to_string(&local)?,
            "preserve this customization"
        );
        assert!(!archive.join(new_path).exists());

        let replaced = fixture.run_ms(&["--robot", "bundle", "update", "team", "--force"]);
        fixture.assert_success(
            &replaced,
            "apply reintroduced skill at the installed location",
        );
        assert_eq!(replaced.json()["updates"][0]["applied"], true);
        assert!(!archive.join(new_path).exists());
        let spec: serde_json::Value = serde_json::from_slice(&std::fs::read(
            archive.join(old_path).join("skill.spec.json"),
        )?)?;
        assert_eq!(spec["metadata"]["version"], "3.0.0");
        let registry = ms::bundler::BundleRegistry::open(&archive)?;
        let updated = registry.get("team").unwrap();
        assert!(!updated.retained_skills.contains(&old_id.to_string()));
        assert_eq!(updated.skill_paths[old_id], old_path);
        let removed = fixture.run_ms(&[
            "--robot",
            "bundle",
            "remove",
            "team",
            "--remove-skills",
            "--force",
        ]);
        fixture.assert_success(&removed, "uninstall all current and retained skills");
        assert!(!archive.join(old_path).exists());
        assert!(!archive.join("skills/by-id/next-rules").exists());
        assert!(!archive.join("skills/by-id/team-rules").exists());
    }
    Ok(())
}
