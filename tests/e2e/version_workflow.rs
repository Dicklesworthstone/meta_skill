//! Restore complete historical packages through the public CLI.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use super::fixture::E2EFixture;
use ms::core::skill::{IncludePosition, IncludeTarget, SkillInclude};
use ms::core::{
    BlockType, EvidenceCoverage, EvidenceLevel, EvidenceRef, SkillBlock, SkillEvidenceIndex,
    SkillSection, SkillSpec,
};
use ms::error::Result;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn source(id: &str, version: &str, content: &str) -> SkillSpec {
    let mut spec = SkillSpec::new(id, id);
    spec.metadata.version = version.into();
    spec.metadata.description = format!("Historical package fixture for {id}");
    spec.sections.push(SkillSection {
        id: "rules".into(),
        title: "Rules".into(),
        blocks: vec![SkillBlock {
            id: format!("{id}-rule"),
            block_type: BlockType::Rule,
            content: content.into(),
        }],
    });
    spec
}

fn write_source(fixture: &E2EFixture, spec: &SkillSpec, layer: &str) -> Result<PathBuf> {
    fixture.create_skill_in_layer(
        &spec.metadata.id,
        &ms::core::spec_lens::compile_markdown(spec),
        layer,
    )?;
    let path = fixture.skills_dirs[layer].join(&spec.metadata.id);
    fs::write(
        path.join("skill.spec.json"),
        serde_json::to_vec_pretty(spec)?,
    )?;
    Ok(path)
}

fn write_evidence(path: &std::path::Path, spec: &SkillSpec, session: &str) -> Result<()> {
    let evidence = SkillEvidenceIndex {
        rules: BTreeMap::from([(
            spec.sections[0].blocks[0].id.clone(),
            vec![EvidenceRef {
                session_id: session.into(),
                message_range: (2, 4),
                snippet_hash: hex::encode(Sha256::digest(session.as_bytes())),
                source_hash: None,
                excerpt: None,
                level: EvidenceLevel::Pointer,
                confidence: 0.75,
            }],
        )]),
        coverage: EvidenceCoverage {
            total_rules: 1,
            rules_with_evidence: 1,
            avg_confidence: 0.75,
        },
    };
    fs::write(
        path.join("evidence.json"),
        serde_json::to_vec_pretty(&evidence)?,
    )?;
    Ok(())
}

fn archive_head(fixture: &E2EFixture) -> Result<String> {
    let repo = git2::Repository::open(fixture.ms_root.join("archive"))?;
    Ok(repo.head()?.peel_to_commit()?.id().to_string())
}

fn package(fixture: &E2EFixture, id: &str) -> Result<Vec<Value>> {
    let path = fixture.ms_root.join("archive/skills/by-id").join(id);
    ["skill.spec.json", "evidence.json", "assets.json"]
        .into_iter()
        .map(|name| Ok(serde_json::from_slice(&fs::read(path.join(name))?)?))
        .collect()
}

fn record(fixture: &E2EFixture, id: &str) -> Result<Value> {
    let db = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
    let record = db.get_skill(id)?.expect("indexed fixture skill");
    Ok(json!({
        "content_hash": record.content_hash,
        "metadata": record.metadata_json,
        "body": record.body,
        "layer": record.source_layer,
        "assets": record.assets_json,
    }))
}

fn revision(fixture: &mut E2EFixture, id: &str) -> String {
    let output = fixture.run_ms(&["--robot", "version", "history", id]);
    fixture.assert_success(&output, "inspect archived version");
    output.json()["entries"][0]["revision"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn test_version_restore_complete_package_and_dependent_search() -> Result<()> {
    let mut fixture = E2EFixture::new("version_restore_complete");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let original = source(
        "restorable",
        "1.0.0",
        "RESTOREDCOBALTGUIDANCE original procedure.",
    );
    let path = write_source(&fixture, &original, "local")?;
    write_evidence(&path, &original, "original-evidence-session")?;
    fs::create_dir_all(path.join("scripts"))?;
    fs::write(
        path.join("scripts/run.sh"),
        b"echo exact-original-companion\n",
    )?;
    let mut child = source("dependent", "1.0.0", "DEPENDENTGUIDANCE final procedure.");
    child.extends = Some("restorable".into());
    write_source(&fixture, &child, "project")?;
    write_source(
        &fixture,
        &source("unrelated", "1.0.0", "UNRELATEDGUIDANCE preserved."),
        "project",
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index original packages");
    let selected = revision(&mut fixture, "restorable");
    let original_package = package(&fixture, "restorable")?;
    let unrelated = package(&fixture, "unrelated")?;

    let updated = source(
        "restorable",
        "2.0.0",
        "NEWAMBERGUIDANCE replacement procedure.",
    );
    write_source(&fixture, &updated, "local")?;
    write_evidence(&path, &updated, "newer-evidence-session")?;
    fs::write(path.join("scripts/run.sh"), b"echo newer-companion\n")?;
    fs::write(
        path.join("scripts/extra.sh"),
        b"echo newer-extra-companion\n",
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index replacement package");
    let loaded = fixture.run_ms(&["--robot", "load", "dependent", "--full"]);
    fixture.assert_success(&loaded, "populate current inheritance cache");
    assert!(loaded.stdout.contains("NEWAMBERGUIDANCE"));

    let head = archive_head(&fixture)?;
    let current_package = package(&fixture, "restorable")?;
    let db_bytes = fs::read(fixture.ms_root.join("ms.db"))?;
    let authoring_bytes = fs::read(path.join("skill.spec.json"))?;
    let preview = fixture.run_ms(&["--robot", "version", "restore", "restorable", "v1.0.0"]);
    fixture.assert_success(&preview, "preview one historical package");
    let plan = preview.json();
    assert_eq!(plan["source_revision"], selected);
    assert_eq!(plan["restored"], false);
    assert_eq!(plan["requires_approval"], true);
    assert_eq!(plan["previous_version"], "2.0.0");
    assert_eq!(plan["restored_version"], "1.0.0");
    assert_eq!(plan["layer"], "user");
    assert_eq!(plan["companion_files"], 1);
    assert!(
        plan["affected_skills"]
            .as_array()
            .unwrap()
            .contains(&json!("dependent"))
    );
    assert_eq!(archive_head(&fixture)?, head);
    assert_eq!(package(&fixture, "restorable")?, current_package);
    assert_eq!(fs::read(fixture.ms_root.join("ms.db"))?, db_bytes);

    let restored = fixture.run_ms(&[
        "--robot",
        "version",
        "restore",
        "restorable",
        &selected,
        "--approve",
    ]);
    fixture.assert_success(&restored, "restore historical package");
    let report = restored.json();
    assert_eq!(report["restored"], true);
    assert_eq!(report["changed"], true);
    assert_eq!(report["layer"], "user");
    assert_ne!(archive_head(&fixture)?, head);
    assert_eq!(package(&fixture, "restorable")?, original_package);
    assert_eq!(package(&fixture, "unrelated")?, unrelated);
    assert_eq!(fs::read(path.join("skill.spec.json"))?, authoring_bytes);
    assert_eq!(record(&fixture, "restorable")?["layer"], "user");

    let loaded = fixture.run_ms(&["--robot", "load", "restorable", "--complete", "--no-track"]);
    fixture.assert_success(&loaded, "load historical captured companions");
    assert!(loaded.stdout.contains("exact-original-companion"));
    assert!(!loaded.stdout.contains("newer-companion"));
    assert!(!loaded.stdout.contains("extra.sh"));
    let loaded = fixture.run_ms(&["--robot", "load", "dependent", "--full"]);
    fixture.assert_success(&loaded, "load restored inheritance");
    assert!(loaded.stdout.contains("RESTOREDCOBALTGUIDANCE"));
    assert!(!loaded.stdout.contains("NEWAMBERGUIDANCE"));
    for (query, expected) in [
        ("RESTOREDCOBALTGUIDANCE", true),
        ("NEWAMBERGUIDANCE", false),
    ] {
        let search = fixture.run_ms(&["--robot", "search", query, "--search-type", "bm25"]);
        fixture.assert_success(&search, "search refreshed historical content");
        let results = search.json();
        for id in ["restorable", "dependent"] {
            assert_eq!(
                results["results"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["id"] == id),
                expected,
                "{query}: {id}: {results}"
            );
        }
    }

    let head = archive_head(&fixture)?;
    let repeated = fixture.run_ms(&[
        "--robot",
        "version",
        "restore",
        "restorable",
        &selected,
        "--approve",
    ]);
    fixture.assert_success(&repeated, "repeat identical restoration");
    assert_eq!(repeated.json()["changed"], false);
    assert_eq!(archive_head(&fixture)?, head);

    // Restoration deliberately leaves authoring sources authoritative. It is
    // not a pin that silently suppresses a later explicit indexing command.
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "reimport unchanged authoring source");
    assert_eq!(package(&fixture, "restorable")?, current_package);
    Ok(())
}

#[test]
fn test_version_restore_recreates_deleted_ids_without_shadowing_aliases() -> Result<()> {
    let mut fixture = E2EFixture::new("version_restore_deleted");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    for id in ["deleted", "shadowed", "survivor"] {
        write_source(
            &fixture,
            &source(id, "1.0.0", "RECOVERABLEPACKAGE guidance."),
            "project",
        )?;
    }
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index packages before deletion");
    let selected = revision(&mut fixture, "deleted");
    let original = package(&fixture, "deleted")?;
    for id in ["deleted", "shadowed"] {
        fs::rename(
            fixture.skills_dirs["project"].join(id),
            fixture.root.join(format!("parked-{id}")),
        )?;
    }
    let removed = fixture.run_ms(&["--robot", "prune", "stale-sources", "--remove"]);
    fixture.assert_success(&removed, "remove packages whose sources were moved");
    assert_eq!(removed.json()["removed"].as_array().unwrap().len(), 2);
    let alias = fixture.run_ms(&[
        "--robot", "alias", "add", "shadowed", "--target", "survivor",
    ]);
    fixture.assert_success(&alias, "reuse a deleted name as an alias");
    let head = archive_head(&fixture)?;
    let refused = fixture.run_ms(&[
        "--robot",
        "version",
        "restore",
        "shadowed",
        &selected,
        "--approve",
    ]);
    assert!(!refused.success);
    assert!(
        refused.stdout.contains("shadow the alias"),
        "{}",
        refused.stdout
    );
    assert_eq!(archive_head(&fixture)?, head);

    let restored = fixture.run_ms(&[
        "--robot",
        "version",
        "restore",
        "deleted",
        &selected,
        "--approve",
    ]);
    fixture.assert_success(&restored, "restore a deleted exact ID");
    assert_eq!(restored.json()["recreated"], true);
    assert_eq!(restored.json()["layer"], "project");
    assert_eq!(package(&fixture, "deleted")?, original);
    let loaded = fixture.run_ms(&["--robot", "load", "deleted", "--full", "--no-track"]);
    fixture.assert_success(&loaded, "load recreated package");
    assert!(loaded.stdout.contains("RECOVERABLEPACKAGE"));
    Ok(())
}

#[test]
fn test_version_restore_refuses_dirty_archive_packages() -> Result<()> {
    let mut fixture = E2EFixture::new("version_restore_dirty");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    write_source(
        &fixture,
        &source("dirty", "1.0.0", "ORIGINALPACKAGE guidance."),
        "project",
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index original package");
    let selected = revision(&mut fixture, "dirty");
    let markdown = fixture.ms_root.join("archive/skills/by-id/dirty/SKILL.md");
    let mut edited = fs::read(&markdown)?;
    edited.extend_from_slice(b"\nUnpublished author edit to preserve.\n");
    fs::write(&markdown, &edited)?;
    let head = archive_head(&fixture)?;
    let indexed_record = record(&fixture, "dirty")?;
    for approve in [false, true] {
        let mut args = vec!["--robot", "version", "restore", "dirty", &selected];
        if approve {
            args.push("--approve");
        }
        let refused = fixture.run_ms(&args);
        assert!(!refused.success);
        assert!(
            refused.stdout.contains("uncommitted package edits"),
            "{}",
            refused.stdout
        );
        assert_eq!(fs::read(&markdown)?, edited);
        assert_eq!(archive_head(&fixture)?, head);
        assert_eq!(record(&fixture, "dirty")?, indexed_record);
    }
    Ok(())
}

#[test]
fn test_version_restore_preflights_uncached_alias_dependents() -> Result<()> {
    let mut fixture = E2EFixture::new("version_restore_dependents");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let old_parent = source("parent", "1.0.0", "ORIGINALPARENT guidance.");
    write_source(&fixture, &old_parent, "project")?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index old parent");
    let selected = revision(&mut fixture, "parent");
    let mut parent = old_parent;
    parent.metadata.version = "2.0.0".into();
    parent.sections[0].blocks.push(SkillBlock {
        id: "added-prerequisite".into(),
        block_type: BlockType::Rule,
        content: "NEWPREREQUISITE preparation.".into(),
    });
    write_source(&fixture, &parent, "project")?;
    let alias = fixture.run_ms(&[
        "--robot",
        "alias",
        "add",
        "parent-shortcut",
        "--target",
        "parent",
    ]);
    fixture.assert_success(&alias, "create parent alias");
    let mut child = source(
        "child",
        "1.0.0",
        "::: requires added-prerequisite :::\nCHILDPROCEDURE follows preparation.",
    );
    child.includes.push(SkillInclude {
        skill: "parent-shortcut".into(),
        id_namespace: None,
        into: IncludeTarget::Rules,
        prefix: None,
        sections: Some(vec!["rules".into()]),
        position: IncludePosition::Prepend,
    });
    write_source(&fixture, &child, "project")?;
    let mut grandchild = source("grandchild", "1.0.0", "GRANDCHILDPROCEDURE followup.");
    grandchild.extends = Some("child".into());
    write_source(&fixture, &grandchild, "project")?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index dependent packages");
    {
        let db = ms::storage::Database::open(fixture.ms_root.join("ms.db"))?;
        db.conn().execute("DELETE FROM resolved_skill_cache")?;
        db.conn().execute("DELETE FROM skill_dependency_graph")?;
    }
    let head = archive_head(&fixture)?;
    let current = package(&fixture, "parent")?;
    let indexed_record = record(&fixture, "parent")?;
    let refused = fixture.run_ms(&[
        "--robot",
        "version",
        "restore",
        "parent",
        &selected,
        "--approve",
    ]);
    assert!(!refused.success);
    assert!(
        refused
            .stdout
            .contains("required slice 'added-prerequisite'"),
        "{}",
        refused.stdout
    );
    assert!(refused.stdout.contains("child"), "{}", refused.stdout);
    assert_eq!(archive_head(&fixture)?, head);
    assert_eq!(package(&fixture, "parent")?, current);
    assert_eq!(record(&fixture, "parent")?, indexed_record);
    Ok(())
}

#[test]
fn test_version_restore_rejects_a_new_cycle_through_a_canonical_alias() -> Result<()> {
    let mut fixture = E2EFixture::new("version_restore_cycle");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let parent = source("parent", "1.0.0", "PARENTGUIDANCE preparation.");
    let mut old = source("target", "1.0.0", "TARGETGUIDANCE followup.");
    old.extends = Some("parent".into());
    write_source(&fixture, &parent, "project")?;
    write_source(&fixture, &old, "project")?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index original dependency direction");
    let selected = revision(&mut fixture, "target");
    let alias = fixture.run_ms(&[
        "--robot",
        "alias",
        "add",
        "target-shortcut",
        "--target",
        "target",
    ]);
    fixture.assert_success(&alias, "create target alias");
    let mut current = old;
    current.metadata.version = "2.0.0".into();
    current.extends = None;
    let mut parent = parent;
    parent.extends = Some("target-shortcut".into());
    write_source(&fixture, &current, "project")?;
    write_source(&fixture, &parent, "project")?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "reverse dependency direction");
    let head = archive_head(&fixture)?;
    let original = package(&fixture, "target")?;
    let indexed_record = record(&fixture, "target")?;
    let refused = fixture.run_ms(&[
        "--robot",
        "version",
        "restore",
        "target",
        &selected,
        "--approve",
    ]);
    assert!(!refused.success);
    assert!(
        refused.stdout.to_ascii_lowercase().contains("cyc"),
        "{}",
        refused.stdout
    );
    assert_eq!(archive_head(&fixture)?, head);
    assert_eq!(package(&fixture, "target")?, original);
    assert_eq!(record(&fixture, "target")?, indexed_record);
    Ok(())
}

#[test]
fn test_version_restore_preserves_retired_id_resolution_during_preflight() -> Result<()> {
    let mut fixture = E2EFixture::new("version_restore_retired");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let old = source("retired", "1.0.0", "RETIREDORIGINAL guidance.");
    write_source(&fixture, &old, "project")?;
    write_source(
        &fixture,
        &source("replacement", "1.0.0", "ACTIVEREPLACEMENT preparation."),
        "project",
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index original packages");
    let selected = revision(&mut fixture, "retired");
    let original = package(&fixture, "retired")?;
    write_source(
        &fixture,
        &source("retired", "2.0.0", "RETIREDLATER guidance."),
        "project",
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index later retired package");
    let merged = fixture.run_ms(&[
        "--robot",
        "dedup",
        "merge",
        "replacement",
        "retired",
        "--reason",
        "Use the maintained replacement",
    ]);
    fixture.assert_success(&merged, "retire the exact ID with a replacement");
    let replacement = package(&fixture, "replacement")?;

    // The caller needs content supplied only by the active replacement. The
    // archived retired package deliberately cannot satisfy that requirement.
    let mut child = source(
        "consumer",
        "1.0.0",
        "::: requires replacement-rule :::\nCONSUMERGUIDANCE uses replacement preparation.",
    );
    child.includes.push(SkillInclude {
        skill: "retired".into(),
        id_namespace: None,
        into: IncludeTarget::Rules,
        prefix: None,
        sections: Some(vec!["rules".into()]),
        position: IncludePosition::Prepend,
    });
    let child_path = write_source(&fixture, &child, "project")?;
    let indexed = fixture.run_ms(&["--robot", "index", child_path.to_str().unwrap()]);
    fixture.assert_success(&indexed, "index a caller of the retired name");
    let head = archive_head(&fixture)?;
    let preview = fixture.run_ms(&["--robot", "version", "restore", "retired", &selected]);
    fixture.assert_success(&preview, "preview the retired exact package");
    assert_eq!(preview.json()["deprecated"], true);
    assert_eq!(archive_head(&fixture)?, head);
    let restored = fixture.run_ms(&[
        "--robot",
        "version",
        "restore",
        "retired",
        &selected,
        "--approve",
    ]);
    fixture.assert_success(&restored, "restore without reactivating the retired ID");
    assert_eq!(restored.json()["deprecated"], true);
    assert_eq!(package(&fixture, "retired")?, original);
    assert_eq!(package(&fixture, "replacement")?, replacement);
    {
        let db = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?;
        let retired = db.get_skill("retired")?.unwrap();
        assert!(retired.is_deprecated);
        assert_eq!(
            retired.deprecation_reason.as_deref(),
            Some("Use the maintained replacement")
        );
        assert_eq!(
            db.resolve_alias("retired")?.unwrap().canonical_id,
            "replacement"
        );
    }
    for id in ["retired", "consumer"] {
        let loaded = fixture.run_ms(&["--robot", "load", id, "--full", "--no-track"]);
        fixture.assert_success(&loaded, "load the unchanged replacement content");
        assert!(loaded.stdout.contains("ACTIVEREPLACEMENT"));
        assert!(loaded.stdout.contains("RETIREDLATER"));
        assert!(!loaded.stdout.contains("RETIREDORIGINAL"));
        if id == "retired" {
            assert_eq!(loaded.json()["data"]["skill_id"], "replacement");
        }
    }
    Ok(())
}

#[test]
fn test_version_restore_requires_historical_include_sections_to_still_exist() -> Result<()> {
    let mut fixture = E2EFixture::new("version_restore_historical_sections");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    let mut included = source("included", "1.0.0", "INCLUDEDGUIDANCE preparation.");
    included.sections[0].id = "legacy-rules".into();
    included.sections[0].title = "Legacy rules".into();
    let mut old = source("selector", "1.0.0", "SELECTORGUIDANCE followup.");
    old.includes.push(SkillInclude {
        skill: "included".into(),
        id_namespace: None,
        into: IncludeTarget::Rules,
        prefix: None,
        sections: Some(vec!["legacy-rules".into()]),
        position: IncludePosition::Prepend,
    });
    write_source(&fixture, &included, "project")?;
    write_source(&fixture, &old, "project")?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index historical section selection");
    let selected = revision(&mut fixture, "selector");

    included.metadata.version = "2.0.0".into();
    included.sections[0].id = "modern-rules".into();
    included.sections[0].title = "Modern rules".into();
    let mut current = old;
    current.metadata.version = "2.0.0".into();
    current.includes[0].sections = Some(vec!["modern-rules".into()]);
    write_source(&fixture, &included, "project")?;
    write_source(&fixture, &current, "project")?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index the current compatible section selection");
    let head = archive_head(&fixture)?;
    let current_package = package(&fixture, "selector")?;
    let indexed_record = record(&fixture, "selector")?;
    for approve in [false, true] {
        let mut args = vec!["--robot", "version", "restore", "selector", &selected];
        if approve {
            args.push("--approve");
        }
        let refused = fixture.run_ms(&args);
        assert!(!refused.success);
        assert!(
            refused.stdout.contains("missing section 'legacy-rules'"),
            "{}",
            refused.stdout
        );
        assert_eq!(archive_head(&fixture)?, head);
        assert_eq!(package(&fixture, "selector")?, current_package);
        assert_eq!(record(&fixture, "selector")?, indexed_record);
    }
    Ok(())
}

#[test]
fn diff_working_skill_uses_its_committed_baseline() -> Result<()> {
    let mut fixture = E2EFixture::new("diff_working_baseline");
    let init = fixture.init();
    fixture.assert_success(&init, "init");
    let mut skill = source("reviewable", "1.0.0", "Run the original check.");
    let dir = write_source(&fixture, &skill, "local")?;
    let index = fixture.run_ms(&["index"]);
    fixture.assert_success(&index, "index baseline");

    let before = archive_head(&fixture)?;
    let same = fixture.run_ms(&["--robot", "diff", "reviewable", "--semantic"]);
    fixture.assert_success(&same, "compare unchanged source");
    assert_eq!(same.json()["same"], true);

    skill.sections[0].blocks[0].content = "Run the revised check.".into();
    write_source(&fixture, &skill, "local")?;
    let diff = fixture.run_ms(&["--robot", "diff", "reviewable"]);
    fixture.assert_success(&diff, "review unindexed edits by ID");
    assert_eq!(diff.json()["skill_a"], "HEAD:reviewable");
    assert_eq!(
        diff.json()["differences"],
        json!(["sections[0].blocks[0].content differs"])
    );
    let structured = fixture.run_ms(&[
        "--robot",
        "diff",
        dir.join("skill.spec.json").to_str().unwrap(),
        "--structure-only",
    ]);
    fixture.assert_success(&structured, "ignore content-only edits");
    assert_eq!(structured.json()["same"], true);
    assert_eq!(archive_head(&fixture)?, before);
    Ok(())
}

#[test]
fn bump_publishes_source_notes_and_companions_as_one_package_revision() -> Result<()> {
    let mut fixture = E2EFixture::new("version_bump");
    let init = fixture.init();
    fixture.assert_success(&init, "init");
    let original = source("release-me", "1.4.7", "Release instructions.");
    let path = write_source(&fixture, &original, "local")?;
    write_evidence(&path, &original, "original-session")?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index authoring source");
    let before = archive_head(&fixture)?;
    let source_before = fs::read(path.join("skill.spec.json"))?;
    fs::create_dir_all(path.join("scripts"))?;
    fs::write(path.join("scripts/check.sh"), "echo release-check")?;
    let mut args = vec![
        "--robot",
        "version",
        "bump",
        "release-me",
        "--minor",
        "--from",
        "1.4.7",
        "--message",
        "Publish recovery examples",
        "--breaking",
        "Remove retired option",
    ];
    args.push("--dry-run");
    let preview = fixture.run_ms(&args);
    fixture.assert_success(&preview, "preview release");
    assert_eq!(preview.json()["to_version"], "1.5.0");
    assert_eq!(preview.json()["published"], false);
    assert_eq!(fs::read(path.join("skill.spec.json"))?, source_before);
    assert_eq!(archive_head(&fixture)?, before);

    args.pop();
    let release = fixture.run_ms(&args);
    fixture.assert_success(&release, "publish release");
    let revision = archive_head(&fixture)?;
    assert_eq!(release.json()["revision"], revision);
    assert_eq!(record(&fixture, "release-me")?["layer"], "user");
    let stored = package(&fixture, "release-me")?;
    assert_eq!(stored[0]["metadata"]["version"], "1.5.0");
    assert_eq!(stored[2]["files"][0]["path"], "scripts/check.sh");
    let source_after: Value = serde_json::from_slice(&fs::read(path.join("skill.spec.json"))?)?;
    assert_eq!(source_after, stored[0]);
    let history = fixture.run_ms(&["--robot", "version", "history", "release-me"]);
    fixture.assert_success(&history, "release history");
    let history = history.json();
    assert_eq!(
        history["entries"][0]["message"],
        "Release release-me 1.5.0: Publish recovery examples"
    );
    assert_eq!(
        history["entries"][0]["breaking_changes"],
        json!(["Remove retired option"])
    );
    let retry = fixture.run_ms(&args);
    assert!(!retry.success);
    assert_eq!(archive_head(&fixture)?, revision);
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "reindex released source");
    assert_eq!(package(&fixture, "release-me")?, stored);
    Ok(())
}

#[test]
fn interrupted_release_source_recovers_before_indexing_and_live_watch_polls() -> Result<()> {
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Command, Stdio};

    let mut fixture = E2EFixture::new("release_source_recovery");
    let init = fixture.init();
    fixture.assert_success(&init, "init");
    let id = "release-recovery";
    let original = source(id, "1.0.0", "Keep the release instructions intact.");
    let dir = write_source(&fixture, &original, "local")?.canonicalize()?;
    write_evidence(&dir, &original, "source-recovery-session")?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index original source");

    let parent = archive_head(&fixture)?;
    let origin = ms::storage::Database::open_readonly(fixture.ms_root.join("ms.db"))?
        .get_skill_origin(id)?
        .unwrap()
        .0;
    let marker = fixture.ms_root.join("pending-release-source.json");
    let markdown = dir.join("SKILL.md");
    let sidecar = dir.join("skill.spec.json");
    let original_markdown = fs::read(&markdown)?;
    let original_spec = fs::read(&sidecar)?;
    let evidence = fs::read(dir.join("evidence.json"))?;
    let blob = |bytes: &[u8]| {
        git2::Oid::hash_object(git2::ObjectType::Blob, bytes).map(|oid| oid.to_string())
    };
    let mut next = original.clone();
    next.metadata.version = "1.1.0".into();
    let target_spec = blob(&serde_json::to_vec_pretty(&next)?)?;
    let target_markdown = blob(ms::core::spec_lens::compile_markdown(&next).as_bytes())?;
    let mut journal = json!({
        "skill_id": id, "origin": origin, "directory": dir, "archive_parent": parent,
        "spec_blob": target_spec, "message": "Release release-recovery 1.1.0: Recovery fixture",
        "files": {
            "markdown": {"before": blob(&original_markdown)?, "after": target_markdown},
            "spec": {"before": blob(&original_spec)?, "after": target_spec},
            "lens": {"before": null, "after": null},
            "evidence": {"before": blob(&evidence)?, "after": blob(&evidence)?}
        }
    });
    fs::write(&marker, serde_json::to_vec_pretty(&journal)?)?;
    let precommit = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&precommit, "discard release intent before its commit");
    assert!(!marker.exists());
    assert_eq!(archive_head(&fixture)?, parent);
    assert_eq!(fs::read(&markdown)?, original_markdown);
    assert_eq!(fs::read(&sidecar)?, original_spec);

    let bumped = fixture.run_ms(&[
        "--robot",
        "version",
        "bump",
        id,
        "--minor",
        "--message",
        "Recovery fixture",
    ]);
    fixture.assert_success(
        &bumped,
        "capture an actual release commit and authoring bytes",
    );
    let released = archive_head(&fixture)?;
    let released_markdown = fs::read(&markdown)?;
    let released_spec = fs::read(&sidecar)?;
    let repo = git2::Repository::open(fixture.ms_root.join("archive"))?;
    let commit = repo.find_commit(git2::Oid::from_str(&released)?)?;
    assert_eq!(commit.parent_id(0)?.to_string(), parent);
    let tree = commit.tree()?;
    let spec_blob = tree
        .get_path(
            &PathBuf::from("skills/by-id")
                .join(id)
                .join("skill.spec.json"),
        )?
        .id();
    journal["spec_blob"] = json!(spec_blob.to_string());
    journal["message"] = json!(String::from_utf8_lossy(commit.message_bytes()));
    for (key, file) in [
        ("markdown", "SKILL.md"),
        ("spec", "skill.spec.json"),
        ("lens", "spec.lens.json"),
        ("evidence", "evidence.json"),
    ] {
        let path = dir.join(file);
        journal["files"][key]["after"] = if path.try_exists()? {
            json!(blob(&fs::read(path)?)?)
        } else {
            Value::Null
        };
    }
    let published = serde_json::to_vec_pretty(&journal)?;
    fs::write(&markdown, &original_markdown)?;
    let concurrent = b"independent source edit made after the release";
    fs::write(&sidecar, concurrent)?;
    fs::write(&marker, &published)?;
    let conflict = fixture.run_ms(&["--robot", "index"]);
    assert!(
        !conflict.success,
        "a changed source must hold back indexing"
    );
    assert_eq!(fs::read(&sidecar)?.as_slice(), concurrent);
    assert_eq!(fs::read(&markdown)?, original_markdown);
    assert_eq!(fs::read(&marker)?, published);
    assert_eq!(archive_head(&fixture)?, released);

    fs::write(&sidecar, &released_spec)?;
    let recovered = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(
        &recovered,
        "finish a partially applied release before indexing",
    );
    assert!(!marker.exists());
    assert_eq!(fs::read(&markdown)?, released_markdown);
    assert_eq!(fs::read(&sidecar)?, released_spec);
    assert_eq!(archive_head(&fixture)?, released);

    // Wait for the first indexing pass to finish so this interruption can
    // only be repaired by the next pass in an already-running process.
    let mut watcher = Command::new(env!("CARGO_BIN_EXE_ms"))
        .args(["--output-format", "human", "index", "--watch"])
        .current_dir(&fixture.root)
        .env("HOME", &fixture.root)
        .env("MS_ROOT", &fixture.ms_root)
        .env("MS_CONFIG", &fixture.config_path)
        .env("MS_WATCH_MAX_POLLS", "3")
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdout = BufReader::new(watcher.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            stdout.read_line(&mut line)? > 0,
            "watcher exited before the initial pass finished"
        );
        if line.contains("Watching ") {
            break;
        }
    }
    {
        let _lock = ms::storage::GlobalLock::acquire(&fixture.ms_root)?;
        fs::write(&marker, &published)?;
        fs::write(&markdown, &original_markdown)?;
        fs::File::open(&markdown)?
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3))?;
    }
    let mut remaining = String::new();
    stdout.read_to_string(&mut remaining)?;
    assert!(watcher.wait()?.success(), "{remaining}");
    assert!(
        !marker.exists(),
        "watcher did not consume the release intent"
    );
    assert_eq!(fs::read(markdown)?, released_markdown);
    assert_eq!(fs::read(sidecar)?, released_spec);
    assert_eq!(archive_head(&fixture)?, released);
    Ok(())
}

#[test]
fn version_check_plans_intermediate_releases_without_changing_the_selected_package() -> Result<()> {
    let mut fixture = E2EFixture::new("version_check");
    let init = fixture.init();
    fixture.assert_success(&init, "init");
    let id = "release-check";
    let path = write_source(
        &fixture,
        &source(id, "1.0.0", "Use the primary rule."),
        "local",
    )?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index initial release");
    let minor = fixture.run_ms(&[
        "--robot",
        "version",
        "bump",
        id,
        "--minor",
        "--message",
        "Add a fallback rule",
        "--breaking",
        "Rename the fallback option",
    ]);
    fixture.assert_success(&minor, "publish minor release with explicit breaking notes");
    let major = fixture.run_ms(&[
        "--robot",
        "version",
        "bump",
        id,
        "--major",
        "--message",
        "Reorganize sections",
    ]);
    fixture.assert_success(&major, "publish major release");
    let head = archive_head(&fixture)?;
    let db = fs::read(fixture.ms_root.join("ms.db"))?;
    let sidecar = fs::read(path.join("skill.spec.json"))?;
    let plan = fixture.run_ms(&["--robot", "version", "check", id, "--from", "v1.0.0"]);
    fixture.assert_success(&plan, "plan cross-release upgrade");
    let plan = plan.json();
    assert_eq!(plan["scope"], "local_archive");
    assert_eq!(plan["outcome"], "upgrade_available");
    assert_eq!(plan["current_version"], "2.0.0");
    assert_eq!(plan["from_version"], "1.0.0");
    assert_eq!(plan["to_version"], "2.0.0");
    assert_eq!(plan["review_steps"], 2);
    assert_eq!(plan["steps"].as_array().unwrap().len(), 2);
    let first = &plan["steps"][0];
    assert_eq!(first["revision"], minor.json()["revision"]);
    assert_eq!(
        first["message"],
        "Release release-check 1.1.0: Add a fallback rule"
    );
    assert_eq!(
        first["breaking_changes"],
        json!(["Rename the fallback option"])
    );
    assert_eq!(first["major_change"], false);
    assert_eq!(first["requires_review"], true);
    let second = &plan["steps"][1];
    assert_eq!(second["revision"], major.json()["revision"]);
    assert_eq!(second["from_version"], "1.1.0");
    assert_eq!(second["major_change"], true);
    assert_eq!(second["requires_review"], true);
    let current = fixture.run_ms(&["--robot", "version", "check", id]);
    fixture.assert_success(&current, "check current release");
    assert_eq!(current.json()["outcome"], "at_target");
    assert_eq!(current.json()["steps"], json!([]));
    assert_eq!(archive_head(&fixture)?, head);
    assert_eq!(fs::read(fixture.ms_root.join("ms.db"))?, db);
    assert_eq!(fs::read(path.join("skill.spec.json"))?, sidecar);

    let restored = fixture.run_ms(&["--robot", "version", "restore", id, "1.0.0", "--approve"]);
    fixture.assert_success(&restored, "restore the original package");
    let from_head = fixture.run_ms(&["--robot", "version", "check", id]);
    fixture.assert_success(
        &from_head,
        "discover a newer archived release after restore",
    );
    let from_head = from_head.json();
    assert_eq!(from_head["current_version"], "1.0.0");
    assert_eq!(from_head["target_revision"], head);
    assert_eq!(from_head["steps"], plan["steps"]);

    let limited = fixture.run_ms(&["--robot", "version", "check", id, "--to", "1.1.0"]);
    fixture.assert_success(&limited, "plan to a selected release");
    assert_eq!(limited.json()["steps"], json!([first]));
    let missing = fixture.run_ms(&["--robot", "version", "check", id, "--to", "9.0.0"]);
    assert!(!missing.success);
    let reverse = fixture.run_ms(&[
        "--robot", "version", "check", id, "--from", "2.0.0", "--to", "1.1.0",
    ]);
    assert!(!reverse.success);
    Ok(())
}
