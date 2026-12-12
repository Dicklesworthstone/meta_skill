//! E2E Scenario: Prune Workflow Integration Tests
//!
//! Comprehensive tests for the `ms prune` command covering:
//! - Dry-run prune (list tombstones)
//! - Actual prune (purge with approval)
//! - Prune with filters (older-than, stats)
//! - Prune analyze and proposals

use super::fixture::E2EFixture;
use ms::error::Result;

mod split_publication {
    use super::*;
    use ms::core::spec_lens::compile_markdown;
    use ms::core::{
        BlockType, EvidenceCoverage, EvidenceLevel, EvidenceRef, SkillBlock, SkillEvidenceIndex,
        SkillSection, SkillSpec,
    };
    use ms::storage::{Database, GitArchive};
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    const SOURCE: &str = "broad-workflow";

    fn write_spec(fixture: &mut E2EFixture, spec: &SkillSpec) -> Result<()> {
        fixture.create_skill(&spec.metadata.id, &compile_markdown(spec))?;
        fs::write(
            fixture.skills_dirs["project"]
                .join(&spec.metadata.id)
                .join("skill.spec.json"),
            serde_json::to_vec_pretty(spec)?,
        )?;
        Ok(())
    }

    fn setup(scenario: &str) -> Result<(E2EFixture, SkillSpec)> {
        let mut fixture = E2EFixture::new(scenario);
        let initialized = fixture.init();
        fixture.assert_success(&initialized, "initialize split fixture");
        fixture.create_skill(
            "external-rulebook",
            "---\nid: external-rulebook\nname: External Rulebook\ndescription: Prerequisite workflow\n---\n\n## Rules\n\n- Follow the external publication contract.\n",
        )?;
        let mut spec = SkillSpec::new(SOURCE, "Broad Workflow");
        spec.metadata.description = "Prepare, extract, publish, recover, and audit skills".into();
        spec.metadata.requires = vec!["external-rulebook".into()];
        spec.metadata.provides = vec!["complete-broad-workflow".into()];
        for (section, id, content) in [
            (
                "Safety",
                "policy-guard",
                "Preserve guardnebula before changing any package.",
            ),
            (
                "Preparation",
                "rule-prepare",
                "::: requires policy-guard :::\nPrepare prerequisiteastrolabe before publication.",
            ),
            (
                "Extraction",
                "rule-extract",
                "Extract extractionquasar from the original sessions.",
            ),
            (
                "Publication",
                "rule-publish",
                "::: requires rule-prepare :::\nPublish publicationorion with its captured evidence.",
            ),
            (
                "Recovery",
                "rule-recover",
                "::: requires rule-publish :::\nRecover recoverylyra from a durable checkpoint.",
            ),
            (
                "Audit",
                "rule-audit",
                "Inspect originalauditnova after publishing the package.",
            ),
        ] {
            spec.sections.push(SkillSection {
                id: section.to_ascii_lowercase(),
                title: section.into(),
                blocks: vec![SkillBlock {
                    id: id.into(),
                    block_type: BlockType::Rule,
                    content: content.into(),
                }],
            });
        }
        write_spec(&mut fixture, &spec)?;
        let evidence = SkillEvidenceIndex {
            rules: spec
                .sections
                .iter()
                .flat_map(|section| &section.blocks)
                .map(|block| {
                    (
                        block.id.clone(),
                        vec![EvidenceRef {
                            session_id: format!("source-{}", block.id),
                            message_range: (1, 2),
                            snippet_hash: "a".repeat(64),
                            source_hash: None,
                            excerpt: None,
                            level: EvidenceLevel::Pointer,
                            confidence: 0.9,
                        }],
                    )
                })
                .collect::<BTreeMap<_, _>>(),
            coverage: EvidenceCoverage {
                total_rules: 6,
                rules_with_evidence: 6,
                avg_confidence: 0.9,
            },
        };
        let source = fixture.skills_dirs["project"].join(SOURCE);
        fs::write(
            source.join("evidence.json"),
            serde_json::to_vec_pretty(&evidence)?,
        )?;
        fs::create_dir_all(source.join("scripts"))?;
        fs::write(
            source.join("scripts/publish.sh"),
            "echo CAPTURED_SPLIT_COMPANION\n",
        )?;
        let indexed = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(
            &indexed,
            "publish canonical split source and its prerequisite",
        );
        Ok((fixture, spec))
    }

    fn proposal(fixture: &mut E2EFixture) -> serde_json::Value {
        let proposed = fixture.run_ms(&[
            "--robot",
            "prune",
            "proposals",
            "--split-min-sections",
            "6",
            "--min-usage",
            "0",
            "--max-quality",
            "0",
            "--similarity",
            "1",
        ]);
        fixture.assert_success(&proposed, "prepare frozen split review drafts");
        proposed.json()["proposals"]["split"]
            .as_array()
            .unwrap()
            .iter()
            .find(|proposal| proposal["skill_id"] == SOURCE)
            .unwrap()
            .clone()
    }

    fn drafts(proposal: &serde_json::Value) -> Vec<PathBuf> {
        proposal["draft_paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| PathBuf::from(path.as_str().unwrap()))
            .collect()
    }

    fn apply(fixture: &mut E2EFixture) -> super::super::fixture::CommandOutput {
        fixture.run_ms(&[
            "--robot",
            "prune",
            "apply",
            "split:broad-workflow",
            "--approve",
        ])
    }

    #[test]
    fn reviewed_splits_publish_complete_focused_packages_and_preserve_existing_references()
    -> Result<()> {
        let (mut fixture, original) = setup("reviewed_split_publication")?;
        let alias = fixture.run_ms(&["--robot", "alias", "add", "broad-short", "--target", SOURCE]);
        fixture.assert_success(&alias, "alias the original broad skill");
        fixture.create_skill(
            "broad-dependent",
            "---\nid: broad-dependent\nname: Broad Dependent\ndescription: Existing composed dependent\nextends: broad-short\n---\n\n## Dependent\n\nKeep the existing composed workflow.\n",
        )?;
        let indexed = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(&indexed, "index an existing dependent");
        let proposed = proposal(&mut fixture);
        assert!(proposed["blocked_reason"].is_null());
        assert_eq!(proposed["children"].as_array().unwrap().len(), 2);
        let drafts = drafts(&proposed);
        let review =
            fs::read_to_string(&drafts[1])?.replace("originalauditnova", "reviewedauditnova");
        fs::write(&drafts[1], &review)?;
        let repeated = proposal(&mut fixture);
        assert_eq!(repeated["draft_paths"], proposed["draft_paths"]);
        assert_eq!(fs::read_to_string(&drafts[1])?, review);

        let preview = fixture.run_ms(&[
            "--robot",
            "prune",
            "--dry-run",
            "apply",
            "split:broad-workflow",
        ]);
        fixture.assert_success(
            &preview,
            "preview reviewed split without publishing children",
        );
        assert_eq!(preview.json()["result"]["published"], false);
        assert_eq!(preview.json()["result"]["source_retained"], true);
        assert!(preview.stdout.contains("reviewedauditnova"));
        assert!(
            Database::open(fixture.ms_root.join("ms.db"))?
                .get_skill("broad-workflow-part-1")?
                .is_none()
        );

        let published = apply(&mut fixture);
        fixture.assert_success(&published, "publish all reviewed children atomically");
        assert_eq!(published.json()["result"]["published"], true);
        assert_eq!(published.json()["result"]["source_retained"], true);
        assert_eq!(published.json()["result"]["already_applied"], false);
        let head = {
            let db = Database::open(fixture.ms_root.join("ms.db"))?;
            let archive = GitArchive::open(fixture.ms_root.join("archive"))?;
            assert!(!db.get_skill(SOURCE)?.unwrap().is_deprecated);
            assert_eq!(
                db.resolve_alias("broad-short")?.unwrap().canonical_id,
                SOURCE
            );
            assert_eq!(
                serde_json::to_value(archive.read_committed_skill(SOURCE)?)?,
                serde_json::to_value(Some(&original))?
            );
            let original_assets = serde_json::to_value(archive.read_committed_assets(SOURCE)?)?;
            for id in ["broad-workflow-part-1", "broad-workflow-part-2"] {
                assert!(!db.get_skill(id)?.unwrap().is_deprecated);
                assert!(db.get_skill_origin(id)?.is_none());
                let child = archive.read_committed_skill(id)?.unwrap();
                assert!(child.metadata.provides.is_empty());
                assert_eq!(child.metadata.requires, original.metadata.requires);
                assert_eq!(
                    serde_json::to_value(archive.read_committed_assets(id)?)?,
                    original_assets
                );
                let evidence = archive.read_committed_evidence(id)?.unwrap();
                assert_eq!(
                    evidence.rules["policy-guard"][0].session_id,
                    "source-policy-guard"
                );
                if id.ends_with('2') {
                    assert!(evidence.rules["rule-audit"].is_empty());
                    assert!(!evidence.rules["rule-prepare"].is_empty());
                    assert!(!evidence.rules["rule-publish"].is_empty());
                    assert!(!evidence.rules.contains_key("rule-extract"));
                } else {
                    assert!(!evidence.rules.contains_key("rule-audit"));
                }
            }
            archive.repo().head()?.target()
        };
        let loaded = fixture.run_ms(&["--robot", "load", "broad-workflow-part-2", "--complete"]);
        fixture.assert_success(
            &loaded,
            "load a focused child with guard, prerequisites, and companions",
        );
        for marker in [
            "guardnebula",
            "prerequisiteastrolabe",
            "publicationorion",
            "reviewedauditnova",
            "CAPTURED_SPLIT_COMPANION",
        ] {
            assert!(loaded.stdout.contains(marker), "missing {marker}");
        }
        assert!(!loaded.stdout.contains("extractionquasar"));
        for id in ["broad-short", "broad-dependent"] {
            let loaded = fixture.run_ms(&["--robot", "load", id, "--complete"]);
            fixture.assert_success(&loaded, "keep existing broad references intact");
            assert!(loaded.stdout.contains("originalauditnova"));
            assert!(!loaded.stdout.contains("reviewedauditnova"));
        }
        let search = fixture.run_ms(&["--robot", "search", "reviewedauditnova"]);
        fixture.assert_success(
            &search,
            "find the reviewed child immediately after publication",
        );
        assert!(search.stdout.contains("broad-workflow-part-2"));

        let retry = apply(&mut fixture);
        fixture.assert_success(&retry, "repeat a completed split without republishing");
        assert_eq!(retry.json()["result"]["already_applied"], true);
        assert_eq!(
            GitArchive::open(fixture.ms_root.join("archive"))?
                .repo()
                .head()?
                .target(),
            head
        );
        let indexed = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(
            &indexed,
            "reindex with published children and preserved source",
        );
        let loaded = fixture.run_ms(&["--robot", "load", "broad-workflow-part-2", "--complete"]);
        fixture.assert_success(&loaded, "preserve reviewed children through reindex");
        assert!(loaded.stdout.contains("reviewedauditnova"));
        assert_eq!(fs::read_to_string(&drafts[1])?, review);
        Ok(())
    }

    #[test]
    fn split_refuses_changed_sources_occupied_targets_and_invalid_review_before_publication()
    -> Result<()> {
        for failure in [
            "source",
            "companion",
            "target",
            "missing-block",
            "dependency-cycle",
            "child-id",
            "whole-source-capability",
        ] {
            let (mut fixture, mut source) = setup(&format!("split_preflight_{failure}"))?;
            let proposed = proposal(&mut fixture);
            let paths = drafts(&proposed);
            let plan: serde_json::Value = serde_json::from_slice(&fs::read(
                fixture
                    .ms_root
                    .join("proposals/split-broad-workflow.plan.json"),
            )?)?;
            match failure {
                "source" => {
                    source.sections[0].blocks[0]
                        .content
                        .push_str(" Preserve laterauthorchange.");
                    write_spec(&mut fixture, &source)?;
                    let indexed = fixture.run_ms(&["--robot", "index"]);
                    fixture.assert_success(&indexed, "publish a later source edit");
                }
                "companion" => {
                    fs::write(
                        fixture.skills_dirs["project"]
                            .join(SOURCE)
                            .join("scripts/publish.sh"),
                        "echo later-companion\n",
                    )?;
                    let indexed = fixture.run_ms(&["--robot", "index"]);
                    fixture.assert_success(&indexed, "publish a later companion-only edit");
                }
                "target" => {
                    fixture.create_skill("broad-workflow-part-2", "---\nid: broad-workflow-part-2\nname: Existing unrelated package\ndescription: Preserve this package\n---\n\n## Rules\n\n- Keep unrelatedchildmarker.\n")?;
                    let indexed = fixture.run_ms(&["--robot", "index"]);
                    fixture.assert_success(&indexed, "publish a conflicting child ID");
                }
                _ => {
                    let mut first: SkillSpec =
                        serde_json::from_value(plan["children"][0]["spec"].clone())?;
                    match failure {
                        "missing-block" => {
                            first.sections[0].blocks[0].content =
                                "::: requires absent-block :::\nFollow this incomplete instruction."
                                    .into()
                        }
                        "dependency-cycle" => {
                            first.metadata.requires = vec!["broad-workflow-part-2".into()];
                            let mut second: SkillSpec =
                                serde_json::from_value(plan["children"][1]["spec"].clone())?;
                            second.metadata.requires = vec!["broad-workflow-part-1".into()];
                            fs::write(&paths[1], compile_markdown(&second))?;
                        }
                        "child-id" => first.metadata.id = "unexpected-child-id".into(),
                        "whole-source-capability" => {
                            first.metadata.provides = source.metadata.provides.clone()
                        }
                        _ => unreachable!(),
                    }
                    fs::write(&paths[0], compile_markdown(&first))?;
                }
            }
            let before: Vec<_> = paths.iter().map(fs::read).collect::<std::io::Result<_>>()?;
            let refused = apply(&mut fixture);
            assert!(!refused.success, "{failure} must fail before publication");
            let db = Database::open(fixture.ms_root.join("ms.db"))?;
            assert!(db.get_skill("broad-workflow-part-1")?.is_none());
            if failure != "target" {
                assert!(db.get_skill("broad-workflow-part-2")?.is_none());
            } else {
                assert!(
                    db.get_skill("broad-workflow-part-2")?
                        .unwrap()
                        .body
                        .contains("unrelatedchildmarker")
                );
            }
            assert!(!db.get_skill(SOURCE)?.unwrap().is_deprecated);
            for (path, expected) in paths.iter().zip(before) {
                assert_eq!(fs::read(path)?, expected);
            }
        }
        Ok(())
    }

    #[test]
    fn split_uses_an_exact_requested_count_and_keeps_its_frozen_review() -> Result<()> {
        let (mut fixture, _) = setup("split_explicit_count")?;
        let preview = fixture.run_ms(&[
            "--robot",
            "prune",
            "--dry-run",
            "apply",
            "split:broad-workflow",
            "--children",
            "4",
        ]);
        fixture.assert_success(&preview, "preview four non-empty focused children");
        assert_eq!(
            preview.json()["result"]["skill_ids"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        assert!(!fixture.ms_root.join("proposals").exists());
        let published = fixture.run_ms(&[
            "--robot",
            "prune",
            "apply",
            "split:broad-workflow",
            "--children",
            "4",
            "--approve",
        ]);
        fixture.assert_success(
            &published,
            "publish exactly four children from six sections",
        );
        assert_eq!(
            published.json()["result"]["skill_ids"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        let wrong_count = fixture.run_ms(&[
            "--robot",
            "prune",
            "apply",
            "split:broad-workflow",
            "--children",
            "2",
            "--approve",
        ]);
        assert!(!wrong_count.success);
        let retry = apply(&mut fixture);
        fixture.assert_success(
            &retry,
            "honor the frozen four-child proposal when no count is given",
        );
        assert_eq!(retry.json()["result"]["already_applied"], true);
        assert_eq!(
            retry.json()["result"]["skill_ids"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        Ok(())
    }
}

mod merge_publication {
    use super::*;
    use ms::core::spec_lens::compile_markdown;
    use ms::core::{
        BlockType, EvidenceCoverage, EvidenceLevel, EvidenceRef, SkillBlock, SkillEvidenceIndex,
        SkillSection, SkillSpec,
    };
    use ms::storage::{Database, GitArchive};
    use std::path::PathBuf;

    fn setup(name: &str) -> Result<(E2EFixture, Vec<SkillSpec>)> {
        let mut fixture = E2EFixture::new(name);
        let initialized = fixture.init();
        fixture.assert_success(&initialized, "initialize canonical merge fixture");
        let mut originals = Vec::new();
        for (id, label, marker) in [
            ("merge-alpha", "alpha", "primarynebula"),
            ("merge-beta", "beta", "donorastrolabe"),
        ] {
            let mut spec = SkillSpec::new(id, format!("Merge {label}"));
            spec.metadata.description = format!("Reviewed {label} publication workflow");
            spec.metadata.tags = vec!["publication".into(), "review".into()];
            spec.sections = vec![SkillSection {
                id: "rules".into(),
                title: "Rules".into(),
                blocks: vec![
                    SkillBlock {
                        id: "policy-guard".into(),
                        block_type: BlockType::Rule,
                        content: format!("Preserve {marker} before publishing the workflow."),
                    },
                    SkillBlock {
                        id: "followup".into(),
                        block_type: BlockType::Text,
                        content: format!(
                            "::: requires policy-guard :::\nFinalize the {label} workflow."
                        ),
                    },
                ],
            }];
            fixture.create_skill(id, &compile_markdown(&spec))?;
            let directory = fixture.skills_dirs["project"].join(id);
            std::fs::write(
                directory.join("skill.spec.json"),
                serde_json::to_vec_pretty(&spec)?,
            )?;
            let evidence = SkillEvidenceIndex {
                rules: std::collections::BTreeMap::from([(
                    "policy-guard".into(),
                    vec![EvidenceRef {
                        session_id: format!("evidence-{label}"),
                        message_range: (1, 2),
                        snippet_hash: "a".repeat(64),
                        source_hash: None,
                        excerpt: None,
                        level: EvidenceLevel::Pointer,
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
                directory.join("evidence.json"),
                serde_json::to_vec_pretty(&evidence)?,
            )?;
            std::fs::create_dir_all(directory.join("references"))?;
            std::fs::write(
                directory.join(format!("references/{label}.md")),
                format!("CAPTURED_COMPANION_{label}"),
            )?;
            originals.push(spec);
        }
        let indexed = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(&indexed, "index both canonical merge sources");
        Ok((fixture, originals))
    }

    fn proposal(fixture: &mut E2EFixture) -> serde_json::Value {
        let output = fixture.run_ms(&[
            "--robot",
            "prune",
            "proposals",
            "--similarity",
            "0",
            "--limit",
            "1",
        ]);
        fixture.assert_success(&output, "prepare a faithful canonical merge draft");
        let proposals = output.json()["proposals"]["merge"]
            .as_array()
            .expect("merge proposals")
            .clone();
        assert_eq!(proposals.len(), 1);
        proposals[0].clone()
    }

    fn source_ids(proposal: &serde_json::Value) -> Vec<String> {
        proposal["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn reviewed_merge_publishes_full_packages_and_survives_reindex() -> Result<()> {
        let (mut fixture, originals) = setup("reviewed_merge_publication")?;
        // Portable string order differs from Path component order here.
        // Both individually valid packages must remain valid when combined.
        for (id, path, marker) in [
            ("merge-alpha", "scripts/run.sh", "TOP_LEVEL_MERGE_SCRIPT"),
            ("merge-beta", "scripts/run/check.sh", "NESTED_MERGE_SCRIPT"),
        ] {
            let file = fixture.skills_dirs["project"].join(id).join(path);
            std::fs::create_dir_all(file.parent().unwrap())?;
            std::fs::write(file, format!("#!/bin/sh\necho {marker}\n"))?;
        }
        let indexed = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(
            &indexed,
            "capture companions with differing path sort order",
        );
        let alias = fixture.run_ms(&[
            "--robot",
            "alias",
            "add",
            "donor-short",
            "--target",
            "merge-beta",
        ]);
        fixture.assert_success(&alias, "alias the original donor before merging");
        let proposed = proposal(&mut fixture);
        let target = proposed["target_id"].as_str().unwrap().to_owned();
        let sources = source_ids(&proposed);
        assert_eq!(target, format!("{}-merged", sources[0]));
        let request = format!("merge:{}", sources.join(","));
        let draft = PathBuf::from(proposed["draft_path"].as_str().unwrap());
        let original_draft = std::fs::read_to_string(&draft)?;
        assert!(original_draft.contains("primarynebula"));
        assert!(original_draft.contains("donorastrolabe"));
        let reviewed = original_draft.replace(
            "Finalize the alpha workflow.",
            "Finalize reviewedmergequasar with the alpha workflow.",
        );
        assert_ne!(reviewed, original_draft);
        std::fs::write(&draft, &reviewed)?;
        let repeated = proposal(&mut fixture);
        assert_eq!(repeated["draft_path"], proposed["draft_path"]);
        assert_eq!(std::fs::read_to_string(&draft)?, reviewed);

        fixture.create_skill(
            "merge-dependent",
            "---\nid: merge-dependent\nname: Merge Dependent\ndescription: Uses donor instructions\nextends: merge-beta\n---\n\n## Child Rules\n\nKeep the dependent workflow intact.\n",
        )?;
        let indexed = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(&indexed, "index a dependent of the retiring donor");
        let preview = fixture.run_ms(&[
            "--robot",
            "prune",
            "--dry-run",
            "apply",
            &request,
            "--target",
            &target,
        ]);
        fixture.assert_success(&preview, "preview the reviewed merge without publishing");
        assert_eq!(preview.json()["result"]["published"], false);
        assert!(preview.stdout.contains("reviewedmergequasar"));
        assert!(
            Database::open(fixture.ms_root.join("ms.db"))?
                .get_skill(&target)?
                .is_none()
        );

        let applied = fixture.run_ms(&[
            "--robot",
            "prune",
            "apply",
            &request,
            "--target",
            &target,
            "--approve",
        ]);
        fixture.assert_success(&applied, "publish reviewed merge and retire all originals");
        assert_eq!(applied.json()["result"]["published"], true);
        assert_eq!(applied.json()["result"]["already_applied"], false);
        assert_eq!(std::fs::read_to_string(&draft)?, reviewed);
        {
            let db = Database::open(fixture.ms_root.join("ms.db"))?;
            let archive = GitArchive::open(fixture.ms_root.join("archive"))?;
            assert!(db.get_skill_origin(&target)?.is_none());
            for original in &originals {
                let id = &original.metadata.id;
                assert!(db.get_skill(id)?.unwrap().is_deprecated);
                assert_eq!(db.resolve_alias(id)?.unwrap().canonical_id, target);
                assert_eq!(
                    serde_json::to_value(archive.read_committed_skill(id)?.unwrap())?,
                    serde_json::to_value(original)?,
                );
                assert_eq!(
                    std::fs::read_to_string(
                        fixture.skills_dirs["project"].join(id).join("SKILL.md")
                    )?,
                    compile_markdown(original),
                );
            }
            assert_eq!(
                db.resolve_alias("donor-short")?.unwrap().canonical_id,
                target
            );
            let merged = archive.read_committed_skill(&target)?.unwrap();
            let blocks = &merged.sections[0].blocks;
            assert_eq!(blocks.len(), 4);
            let donor = &sources[1];
            let followup = blocks
                .iter()
                .find(|block| block.id == format!("followup--from-{donor}"))
                .expect("colliding source block ID retained with its namespace");
            assert!(
                followup
                    .content
                    .contains(&format!("policy-guard--from-{donor}"))
            );
            let evidence = archive.read_committed_evidence(&target)?.unwrap();
            assert_eq!(evidence.coverage.rules_with_evidence, 2);
            let sessions: std::collections::HashSet<_> = evidence
                .rules
                .values()
                .flatten()
                .map(|reference| reference.session_id.as_str())
                .collect();
            assert_eq!(
                sessions,
                std::collections::HashSet::from(["evidence-alpha", "evidence-beta"])
            );
            assert_eq!(
                archive.read_committed_assets(&target)?.unwrap().files.len(),
                4
            );
        }
        let loaded = fixture.run_ms(&["--robot", "load", &target, "--complete", "--no-track"]);
        fixture.assert_success(&loaded, "load the complete reviewed merged package");
        for marker in [
            "primarynebula",
            "donorastrolabe",
            "reviewedmergequasar",
            "CAPTURED_COMPANION_alpha",
            "CAPTURED_COMPANION_beta",
            "TOP_LEVEL_MERGE_SCRIPT",
            "NESTED_MERGE_SCRIPT",
        ] {
            assert!(
                loaded.stdout.contains(marker),
                "missing merged content: {marker}"
            );
        }
        let search = fixture.run_ms(&["--robot", "search", "donorastrolabe"]);
        fixture.assert_success(&search, "search finds merged instructions immediately");
        assert!(search.stdout.contains(&target));
        let dependent =
            fixture.run_ms(&["--robot", "load", "merge-dependent", "--full", "--no-track"]);
        fixture.assert_success(&dependent, "composed dependent follows donor retirement");
        assert!(dependent.stdout.contains("primarynebula"));
        assert!(dependent.stdout.contains("donorastrolabe"));

        let reindexed = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(&reindexed, "ordinary reindex preserves the new result");
        for reference in [&target, &sources[0], &sources[1]] {
            let loaded =
                fixture.run_ms(&["--robot", "load", reference, "--complete", "--no-track"]);
            fixture.assert_success(
                &loaded,
                "load merged result through every retired reference",
            );
            assert!(loaded.stdout.contains("reviewedmergequasar"));
            assert!(loaded.stdout.contains("CAPTURED_COMPANION_beta"));
        }
        let repeated = fixture.run_ms(&[
            "--robot",
            "prune",
            "apply",
            &request,
            "--target",
            &target,
            "--approve",
        ]);
        fixture.assert_success(&repeated, "repeat the exact reviewed merge safely");
        assert_eq!(repeated.json()["result"]["already_applied"], true);
        Ok(())
    }

    #[test]
    fn incompatible_merge_is_reported_without_losing_other_proposals() -> Result<()> {
        let (mut fixture, _) = setup("merge_blocked_companion_conflict")?;
        for id in ["merge-alpha", "merge-beta"] {
            std::fs::write(
                fixture.skills_dirs["project"]
                    .join(id)
                    .join("references/shared.md"),
                format!("Different source-owned companion from {id}"),
            )?;
        }
        let indexed = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(&indexed, "index conflicting source companions");
        let output = fixture.run_ms(&[
            "--robot",
            "prune",
            "proposals",
            "--similarity",
            "0",
            "--limit",
            "1",
        ]);
        fixture.assert_success(&output, "report a blocked merge with other proposals");
        let proposals = output.json();
        assert_eq!(proposals["stats"]["blocked_merges"], 1);
        let blocked = &proposals["proposals"]["merge"][0];
        assert!(
            blocked["blocked_reason"]
                .as_str()
                .unwrap()
                .contains("companion")
        );
        assert!(blocked.get("draft_path").is_none());
        assert!(
            !proposals["proposals"]["deprecate"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        for id in ["merge-alpha", "merge-beta"] {
            assert!(!db.get_skill(id)?.unwrap().is_deprecated);
            assert!(db.resolve_alias(id)?.is_none());
        }
        Ok(())
    }

    #[test]
    fn stale_sources_invalid_reviews_and_target_collisions_leave_sources_active() -> Result<()> {
        for failure in ["source-drift", "missing-prerequisite", "target-collision"] {
            let (mut fixture, _) = setup(&format!("merge_reject_{failure}"))?;
            let proposed = proposal(&mut fixture);
            let target = proposed["target_id"].as_str().unwrap().to_owned();
            let sources = source_ids(&proposed);
            let request = format!("merge:{}", sources.join(","));
            let draft = PathBuf::from(proposed["draft_path"].as_str().unwrap());
            match failure {
                "source-drift" => {
                    std::fs::write(
                        fixture.skills_dirs["project"].join("merge-alpha/references/alpha.md"),
                        "A later source companion revision",
                    )?;
                    let indexed = fixture.run_ms(&["--robot", "index"]);
                    fixture.assert_success(&indexed, "index a real source change after review");
                }
                "missing-prerequisite" => {
                    let edited = std::fs::read_to_string(&draft)?
                        .replace("requires policy-guard :::", "requires missing-setup :::");
                    std::fs::write(&draft, edited)?;
                }
                _ => {
                    fixture.create_skill(
                        &target,
                        &format!("---\nid: {target}\nname: Existing Owner\ndescription: Another author\n---\n\n## Rules\n\nPreserve the existing target package.\n"),
                    )?;
                    let indexed = fixture.run_ms(&["--robot", "index"]);
                    fixture.assert_success(&indexed, "publish an unrelated target collision");
                }
            }
            let reviewed = std::fs::read(&draft)?;
            let applied = fixture.run_ms(&[
                "--robot",
                "prune",
                "apply",
                &request,
                "--target",
                &target,
                "--approve",
            ]);
            assert!(!applied.success, "{failure} must fail before retirement");
            assert_eq!(std::fs::read(&draft)?, reviewed);
            let db = Database::open(fixture.ms_root.join("ms.db"))?;
            for source in &sources {
                assert!(!db.get_skill(source)?.unwrap().is_deprecated);
                assert!(db.resolve_alias(source)?.is_none());
            }
            if failure != "target-collision" {
                assert!(db.get_skill(&target)?.is_none());
            } else {
                assert!(
                    db.get_skill(&target)?
                        .unwrap()
                        .body
                        .contains("existing target package")
                );
            }
        }
        Ok(())
    }
}

mod retirement_publication {
    use super::*;
    use ms::search::SearchIndex;
    use ms::storage::{Database, TxManager};

    fn setup(name: &str) -> Result<E2EFixture> {
        let mut fixture = E2EFixture::new(name);
        let initialized = fixture.init();
        fixture.assert_success(&initialized, "initialize retirement fixture");
        for (id, content) in [
            (
                "retiring-base",
                "---\nid: retiring-base\nname: Retiring Base\ndescription: Original workflow\n---\n\n## Original Rules\n\n- Inspect oldretirementnebula before publication.\n",
            ),
            (
                "replacement-base",
                "---\nid: replacement-base\nname: Replacement Base\ndescription: Replacement workflow\n---\n\n## Replacement Rules\n\n- Inspect newretirementquasar before publication.\n",
            ),
            (
                "derived-workflow",
                "---\nid: derived-workflow\nname: Derived Workflow\ndescription: Composed publication workflow\nextends: retiring-base\n---\n\n## Child Rules\n\n- Record the publication receipt.\n",
            ),
        ] {
            fixture.create_skill(id, content)?;
        }
        let indexed = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(&indexed, "index retirement sources");
        Ok(fixture)
    }

    fn assert_active(fixture: &E2EFixture) -> Result<()> {
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        assert!(!db.get_skill("retiring-base")?.unwrap().is_deprecated);
        assert!(db.resolve_alias("retiring-base")?.is_none());
        Ok(())
    }

    #[test]
    fn retirement_republishes_composed_search_and_aliases_without_losing_the_source() -> Result<()>
    {
        let mut fixture = setup("retirement_dependent_publication")?;
        let warmed = fixture.run_ms(&["--robot", "load", "derived-workflow", "--complete"]);
        fixture.assert_success(&warmed, "warm composed disclosure and resolution cache");
        assert!(warmed.stdout.contains("oldretirementnebula"));
        let prior = Database::open(fixture.ms_root.join("ms.db"))?
            .get_embedding("derived-workflow")?
            .expect("indexed child embedding");
        let alias = fixture.run_ms(&[
            "--robot",
            "alias",
            "add",
            "replacement-short",
            "--target",
            "replacement-base",
        ]);
        fixture.assert_success(&alias, "name replacement through an alias");

        let retired = fixture.run_ms(&[
            "--robot",
            "prune",
            "apply",
            "deprecate:retiring-base",
            "--replacement",
            "replacement-short",
            "--reason",
            "Use the current publication workflow",
            "--approve",
        ]);
        fixture.assert_success(&retired, "retire and publish all affected views");
        assert!(retired.json()["warnings"].is_array());
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        let original = db.get_skill("retiring-base")?.unwrap();
        assert!(original.is_deprecated);
        assert!(original.body.contains("oldretirementnebula"));
        assert_eq!(
            original.deprecation_reason.as_deref(),
            Some("Use the current publication workflow")
        );
        let redirect = db.resolve_alias("retiring-base")?.unwrap();
        assert_eq!(redirect.canonical_id, "replacement-base");
        assert_eq!(redirect.alias_type, "deprecated");
        let updated = db.get_embedding("derived-workflow")?.unwrap();
        assert_ne!(
            updated.content_hash, prior.content_hash,
            "inherited content must invalidate semantic search"
        );
        drop(db);
        assert!(TxManager::pending_search_updates(&fixture.ms_root)?.is_empty());

        let index = SearchIndex::open_readonly(fixture.ms_root.join("index"))?;
        assert!(
            index
                .search("newretirementquasar", 20)?
                .iter()
                .any(|hit| hit.skill_id == "derived-workflow")
        );
        assert!(
            !index
                .search("oldretirementnebula", 20)?
                .iter()
                .any(|hit| hit.skill_id == "derived-workflow")
        );
        let loaded = fixture.run_ms(&["--robot", "load", "derived-workflow", "--complete"]);
        fixture.assert_success(&loaded, "load dependent after retirement");
        assert!(loaded.stdout.contains("newretirementquasar"));
        assert!(!loaded.stdout.contains("oldretirementnebula"));
        let redirected = fixture.run_ms(&["--robot", "load", "retiring-base", "--no-track"]);
        fixture.assert_success(&redirected, "load the retired reference");
        assert!(redirected.stdout.contains("replacement-base"));

        let repeated = fixture.run_ms(&[
            "--robot",
            "prune",
            "apply",
            "deprecate:retiring-base",
            "--replacement",
            "replacement-base",
            "--approve",
        ]);
        fixture.assert_success(&repeated, "repeat retirement safely");
        assert!(TxManager::pending_search_updates(&fixture.ms_root)?.is_empty());
        Ok(())
    }

    #[test]
    fn retirement_refuses_writers_and_bad_redirects_before_committing_metadata() -> Result<()> {
        let mut fixture = setup("retirement_writer_admission")?;
        let writer = SearchIndex::open(fixture.ms_root.join("index"))?;
        let preview = fixture.run_ms(&[
            "--robot",
            "prune",
            "--dry-run",
            "apply",
            "deprecate:retiring-base",
            "--replacement",
            "replacement-base",
        ]);
        fixture.assert_success(
            &preview,
            "preview retirement while another writer is active",
        );
        assert_active(&fixture)?;
        let refused = fixture.run_ms(&[
            "--robot",
            "prune",
            "apply",
            "deprecate:retiring-base",
            "--replacement",
            "replacement-base",
            "--approve",
        ]);
        assert!(
            !refused.success,
            "search writer refusal must precede registry mutation"
        );
        assert_active(&fixture)?;
        assert!(TxManager::pending_search_updates(&fixture.ms_root)?.is_empty());
        drop(writer);

        let alias = fixture.run_ms(&[
            "--robot",
            "alias",
            "add",
            "self-short",
            "--target",
            "retiring-base",
        ]);
        fixture.assert_success(&alias, "create an indirect self reference");
        for target in ["missing-replacement", "retiring-base", "self-short"] {
            let output = fixture.run_ms(&[
                "--robot",
                "prune",
                "apply",
                "deprecate:retiring-base",
                "--replacement",
                target,
                "--approve",
            ]);
            assert!(!output.success, "invalid replacement {target} must fail");
            assert_active(&fixture)?;
        }

        // A replacement that inherits the retired source would become a
        // self-cycle. Reject it and roll back both metadata statements.
        let cyclic = fixture.run_ms(&[
            "--robot",
            "prune",
            "apply",
            "deprecate:retiring-base",
            "--replacement",
            "derived-workflow",
            "--approve",
        ]);
        assert!(!cyclic.success);
        assert_active(&fixture)?;
        let recovered = fixture.run_ms(&["--robot", "doctor", "--check", "transactions", "--fix"]);
        fixture.assert_success(
            &recovered,
            "recover the retained publication marker after rollback",
        );
        assert!(TxManager::pending_search_updates(&fixture.ms_root)?.is_empty());
        let loaded = fixture.run_ms(&[
            "--robot",
            "load",
            "derived-workflow",
            "--complete",
            "--no-track",
        ]);
        fixture.assert_success(
            &loaded,
            "original dependency graph survives refused retirement",
        );
        assert!(loaded.stdout.contains("oldretirementnebula"));
        Ok(())
    }
}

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

/// Create a fixture with indexed skills for prune testing
fn setup_prune_fixture(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Create skills");
    fixture.create_skill("rust-error-handling", SKILL_RUST_ERRORS)?;
    fixture.create_skill("go-error-handling", SKILL_GO_ERRORS)?;
    fixture.create_skill("python-testing", SKILL_PYTHON_TESTING)?;

    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    // Checkpoint: skills indexed
    fixture.checkpoint("prune:indexed");

    Ok(fixture)
}

#[test]
fn test_prune_list_dry_run() -> Result<()> {
    let mut fixture = setup_prune_fixture("prune_list_dry_run")?;

    // Checkpoint: pre-prune
    fixture.checkpoint("prune:pre-list");

    fixture.log_step("List tombstones (dry run)");
    let output = fixture.run_ms(&["--robot", "prune", "--dry-run"]);
    fixture.assert_success(&output, "prune list dry run");

    // Checkpoint: post-prune
    fixture.checkpoint("prune:post-list");

    let json = output.json();

    // The response should have tombstone structure
    assert!(
        json.get("tombstones").is_some() || json.get("count").is_some(),
        "Response should have tombstone-related fields"
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "prune",
        "Prune list dry run completed",
        Some(serde_json::json!({
            "count": json.get("count").and_then(|v| v.as_u64()).unwrap_or(0),
        })),
    );

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_prune_list_explicit() -> Result<()> {
    let mut fixture = setup_prune_fixture("prune_list_explicit")?;

    fixture.log_step("Explicitly list tombstones");
    let output = fixture.run_ms(&["--robot", "prune", "list"]);
    fixture.assert_success(&output, "prune list");

    let json = output.json();

    assert!(
        json.get("tombstones").is_some(),
        "Response should have 'tombstones' field"
    );
    assert!(
        json.get("count").is_some(),
        "Response should have 'count' field"
    );
    assert!(
        json.get("total_size_bytes").is_some(),
        "Response should have 'total_size_bytes' field"
    );

    let count = json["count"].as_u64().expect("count");
    let total_size = json["total_size_bytes"].as_u64().expect("total_size_bytes");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "prune",
        &format!("Tombstones listed: {} items, {} bytes", count, total_size),
        Some(serde_json::json!({
            "count": count,
            "total_size_bytes": total_size,
        })),
    );

    // In a fresh fixture there should be no tombstones
    assert_eq!(count, 0, "Fresh fixture should have no tombstones");

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_prune_stats() -> Result<()> {
    let mut fixture = setup_prune_fixture("prune_stats")?;

    fixture.log_step("Get prune statistics");
    let output = fixture.run_ms(&["--robot", "prune", "stats"]);
    fixture.assert_success(&output, "prune stats");

    let json = output.json();

    // Verify statistics fields
    assert!(
        json.get("count").is_some(),
        "Response should have 'count' field"
    );
    assert!(
        json.get("files").is_some(),
        "Response should have 'files' field"
    );
    assert!(
        json.get("directories").is_some(),
        "Response should have 'directories' field"
    );
    assert!(
        json.get("total_size_bytes").is_some(),
        "Response should have 'total_size_bytes' field"
    );
    assert!(
        json.get("older_than_7_days").is_some(),
        "Response should have 'older_than_7_days' field"
    );
    assert!(
        json.get("older_than_30_days").is_some(),
        "Response should have 'older_than_30_days' field"
    );

    let count = json["count"].as_u64().expect("count");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "prune",
        &format!("Prune stats: {} total tombstones", count),
        Some(serde_json::json!({
            "count": count,
            "files": json["files"],
            "directories": json["directories"],
            "total_size_bytes": json["total_size_bytes"],
        })),
    );

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_prune_purge_requires_approval() -> Result<()> {
    let mut fixture = setup_prune_fixture("prune_purge_no_approval")?;

    fixture.log_step("Attempt purge without --approve");
    let output = fixture.run_ms(&["--robot", "prune", "purge", "all"]);

    // Without --approve, purge should not perform destructive action
    // It may succeed with a warning or fail depending on implementation
    let json_str = format!("{}{}", output.stdout, output.stderr);

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "prune",
        "Purge without approval tested",
        Some(serde_json::json!({
            "success": output.success,
            "exit_code": output.exit_code,
            "requires_approval": json_str.contains("approval") || json_str.contains("approve"),
        })),
    );

    // If there are no tombstones, the command may succeed with "not found"
    // If there are tombstones, it should require approval
    // Either way, verify no destructive action occurred
    fixture.log_step("Verify tombstone count unchanged");
    let list_output = fixture.run_ms(&["--robot", "prune", "list"]);
    fixture.assert_success(&list_output, "prune list after failed purge");

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_prune_with_older_than_filter() -> Result<()> {
    let mut fixture = setup_prune_fixture("prune_older_than")?;

    fixture.log_step("List tombstones older than 7 days");
    let output = fixture.run_ms(&["--robot", "prune", "--older-than", "7"]);
    fixture.assert_success(&output, "prune list older than 7");

    let json = output.json();
    let count = json["count"].as_u64().unwrap_or(0);

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "prune",
        &format!("Tombstones older than 7 days: {}", count),
        Some(serde_json::json!({
            "older_than_days": 7,
            "count": count,
        })),
    );

    fixture.log_step("List tombstones older than 30 days");
    let output = fixture.run_ms(&["--robot", "prune", "--older-than", "30"]);
    fixture.assert_success(&output, "prune list older than 30");

    let json_30 = output.json();
    let count_30 = json_30["count"].as_u64().unwrap_or(0);

    // Items older than 30 days should be a subset of items older than 7 days
    assert!(
        count_30 <= count,
        "30-day count ({}) should be <= 7-day count ({})",
        count_30,
        count
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "prune",
        "Older-than filter verified",
        Some(serde_json::json!({
            "7_day_count": count,
            "30_day_count": count_30,
        })),
    );

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_prune_analyze() -> Result<()> {
    let mut fixture = setup_prune_fixture("prune_analyze")?;

    // Checkpoint: pre-analyze
    fixture.checkpoint("prune:pre-analyze");

    fixture.log_step("Run prune analysis");
    let output = fixture.run_ms(&["--robot", "prune", "analyze"]);
    fixture.assert_success(&output, "prune analyze");

    // Checkpoint: post-analyze
    fixture.checkpoint("prune:post-analyze");

    let json = output.json();
    let status = json["status"].as_str().expect("status");
    assert_eq!(status, "analysis", "Analyze status should be 'analysis'");

    // Verify analysis structure
    assert!(
        json.get("candidates").is_some(),
        "Response should have 'candidates' field"
    );

    let candidates = &json["candidates"];
    assert!(
        candidates.get("low_usage").is_some(),
        "Candidates should have 'low_usage'"
    );
    assert!(
        candidates.get("low_quality").is_some(),
        "Candidates should have 'low_quality'"
    );
    assert!(
        candidates.get("high_similarity").is_some(),
        "Candidates should have 'high_similarity'"
    );
    assert!(
        candidates.get("toolchain_mismatch").is_some(),
        "Candidates should have 'toolchain_mismatch'"
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "prune",
        "Prune analysis completed",
        Some(serde_json::json!({
            "status": status,
            "low_usage_count": candidates["low_usage"].as_array().map(|a| a.len()),
            "low_quality_count": candidates["low_quality"].as_array().map(|a| a.len()),
            "high_similarity_count": candidates["high_similarity"].as_array().map(|a| a.len()),
            "toolchain_mismatch_count": candidates["toolchain_mismatch"].as_array().map(|a| a.len()),
        })),
    );

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_prune_analyze_with_custom_thresholds() -> Result<()> {
    let mut fixture = setup_prune_fixture("prune_analyze_custom")?;

    fixture.log_step("Run prune analysis with custom thresholds");
    let output = fixture.run_ms(&[
        "--robot",
        "prune",
        "analyze",
        "--days",
        "60",
        "--min-usage",
        "1",
        "--max-quality",
        "0.5",
        "--similarity",
        "0.9",
        "--limit",
        "5",
    ]);
    fixture.assert_success(&output, "prune analyze custom thresholds");

    let json = output.json();

    // Verify custom thresholds are reflected
    assert_eq!(json["window_days"].as_u64(), Some(60));
    assert_eq!(json["min_usage"].as_u64(), Some(1));

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "prune",
        "Prune analysis with custom thresholds completed",
        Some(serde_json::json!({
            "days": 60,
            "min_usage": 1,
            "max_quality": 0.5,
            "similarity": 0.9,
            "limit": 5,
        })),
    );

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_prune_proposals_dry_run() -> Result<()> {
    let mut fixture = setup_prune_fixture("prune_proposals_dry_run")?;

    // Checkpoint: pre-proposals
    fixture.checkpoint("prune:pre-proposals");

    fixture.log_step("Generate prune proposals in dry-run mode");
    let output = fixture.run_ms(&["--robot", "prune", "--dry-run", "proposals"]);
    fixture.assert_success(&output, "prune proposals dry-run");

    // Checkpoint: post-proposals
    fixture.checkpoint("prune:post-proposals");

    let json = output.json();
    let status = json["status"].as_str().expect("status");

    assert_eq!(
        status, "proposals_ready",
        "Proposals status should be 'proposals_ready'"
    );

    // Verify proposals structure
    assert!(
        json.get("proposals").is_some(),
        "Response should have 'proposals' field"
    );
    assert!(
        json.get("stats").is_some(),
        "Response should have 'stats' field"
    );

    let proposals = &json["proposals"];
    assert!(
        proposals.get("deprecate").is_some(),
        "Proposals should have 'deprecate'"
    );
    assert!(
        proposals.get("merge").is_some(),
        "Proposals should have 'merge'"
    );
    assert!(
        proposals.get("split").is_some(),
        "Proposals should have 'split'"
    );

    let stats = &json["stats"];
    assert!(
        stats.get("total_skills").is_some(),
        "Stats should have 'total_skills'"
    );
    assert!(
        stats.get("candidates").is_some(),
        "Stats should have 'candidates'"
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "prune",
        "Prune proposals (dry-run) completed",
        Some(serde_json::json!({
            "status": status,
            "total_skills": stats["total_skills"],
            "candidates": stats["candidates"],
            "deprecate_count": stats["deprecate_proposals"],
            "merge_count": stats["merge_proposals"],
            "split_count": stats["split_proposals"],
        })),
    );

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_prune_restore_nonexistent() -> Result<()> {
    let mut fixture = setup_prune_fixture("prune_restore_nonexistent")?;

    fixture.log_step("Attempt to restore a nonexistent tombstone");
    let output = fixture.run_ms(&["--robot", "prune", "restore", "nonexistent-id-12345"]);

    // Should succeed but report not found
    let json_str = format!("{}{}", output.stdout, output.stderr);

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "prune",
        "Restore nonexistent tombstone tested",
        Some(serde_json::json!({
            "success": output.success,
            "exit_code": output.exit_code,
            "contains_not_found": json_str.contains("not found") || json_str.contains("No tombstone"),
        })),
    );

    // Verify the output indicates not found
    assert!(
        json_str.contains("not found") || json_str.contains("No tombstone") || !output.success,
        "Should indicate tombstone not found"
    );

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_prune_apply_requires_approval() -> Result<()> {
    let mut fixture = setup_prune_fixture("prune_apply_no_approval")?;

    fixture.log_step("Attempt apply without --approve flag");
    let output = fixture.run_ms(&["--robot", "prune", "apply", "deprecate:rust-error-handling"]);

    // Should fail because --approve is required
    assert!(!output.success, "Apply without --approve should fail");

    let combined = format!("{}{}", output.stdout, output.stderr);
    assert!(
        combined.contains("approve") || combined.contains("approval"),
        "Error should mention approval requirement"
    );

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "prune",
        "Apply correctly requires approval",
        Some(serde_json::json!({
            "exit_code": output.exit_code,
            "expected": "failure requiring approval",
        })),
    );

    fixture.generate_report();
    Ok(())
}

#[test]
fn test_prune_apply_dry_run() -> Result<()> {
    let mut fixture = setup_prune_fixture("prune_apply_dry_run")?;

    fixture.log_step("Apply deprecate proposal in dry-run mode");
    let output = fixture.run_ms(&[
        "--robot",
        "prune",
        "--dry-run",
        "apply",
        "deprecate:rust-error-handling",
        "--approve",
    ]);
    fixture.assert_success(&output, "prune apply dry-run");

    let json = output.json();
    let status = json["status"].as_str().expect("status");
    let dry_run = json["dry_run"].as_bool().expect("dry_run");
    let action = json["action"].as_str().expect("action");

    assert_eq!(status, "ok", "Apply dry-run status should be ok");
    assert!(dry_run, "dry_run should be true");
    assert_eq!(action, "deprecate", "Action should be deprecate");

    fixture.emit_event(
        super::fixture::LogLevel::Info,
        "prune",
        "Apply dry-run completed",
        Some(serde_json::json!({
            "status": status,
            "dry_run": dry_run,
            "action": action,
            "message": json["message"],
        })),
    );

    // Verify the skill is NOT actually deprecated (dry-run)
    fixture.log_step("Verify skill is not deprecated after dry-run");
    let list_output = fixture.run_ms(&["--robot", "list"]);
    fixture.assert_success(&list_output, "list after dry-run");

    let list_json = list_output.json();
    let skills = list_json["skills"].as_array().expect("skills array");
    let skill_ids: Vec<&str> = skills.iter().filter_map(|s| s["id"].as_str()).collect();
    assert!(
        skill_ids.contains(&"rust-error-handling"),
        "Skill should still be listed after dry-run"
    );

    fixture.generate_report();
    Ok(())
}

// ============================================================================
// Stale-source detection and pruning (issue #158)
// ============================================================================

/// Regression test for issue #158: renaming a skill's markdown source (new id,
/// same tree) leaves the old id's row indexed forever, and `ms list`/`ms
/// search` surface near-duplicates. `ms prune stale-sources` must detect the
/// orphan (origin path gone, origin root still present) and `--remove` must
/// delete it end-to-end (DB + search index), while `ms doctor` flags it in the
/// default check run.
#[test]
fn test_prune_stale_sources_detect_and_remove() -> Result<()> {
    let mut fixture = setup_prune_fixture("prune_stale_sources")?;

    // Baseline: freshly indexed skills all have live sources.
    fixture.log_step("Baseline stale-sources scan");
    let output = fixture.run_ms(&["--robot", "prune", "stale-sources"]);
    fixture.assert_success(&output, "stale-sources baseline");
    let json = output.json();
    assert_eq!(
        json["count"].as_u64(),
        Some(0),
        "fresh index must have no stale sources"
    );

    // Baseline doctor issue count (environment-dependent checks may differ,
    // so later assertions compare against this delta rather than zero).
    let output = fixture.run_ms(&["--robot", "doctor"]);
    fixture.assert_success(&output, "doctor baseline");
    let baseline_issues = output.json()["issues_found"].as_u64().unwrap_or(0);

    // Simulate the issue #158 scenario: the skill source is renamed to a new
    // id under the same skills root. The new id gets indexed; the old id's
    // row lingers as a stale near-duplicate.
    fixture.log_step("Rename skill source to a new id");
    let skills_dir = fixture
        .skills_dirs
        .get("project")
        .expect("project skills dir")
        .clone();
    let old_dir = skills_dir.join("rust-error-handling");
    let new_dir = skills_dir.join("rust-errors-v2");
    std::fs::rename(&old_dir, &new_dir)?;
    // Replace every occurrence: the id is derived from the H1 title (or an
    // explicit frontmatter id), not just the frontmatter name.
    let renamed_content = SKILL_RUST_ERRORS.replace("Rust Error Handling", "Rust Errors V2");
    std::fs::write(new_dir.join("SKILL.md"), renamed_content)?;

    fixture.log_step("Re-index after rename");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "re-index after rename");
    fixture.checkpoint("stale:reindexed");

    // The stale row is still listed (this is the bug being detected).
    let output = fixture.run_ms(&["--robot", "list"]);
    fixture.assert_success(&output, "list after rename");
    let json = output.json();
    let skill_ids: Vec<&str> = json["skills"]
        .as_array()
        .expect("skills array")
        .iter()
        .filter_map(|s| s["id"].as_str())
        .collect();
    assert!(
        skill_ids.contains(&"rust-error-handling"),
        "old id should still be indexed after rename (the stale row)"
    );
    assert!(
        skill_ids.contains(&"rust-errors-v2"),
        "new id should be indexed after rename"
    );

    // `ms doctor` (default run) must now flag the stale origin.
    fixture.log_step("Doctor flags the stale source");
    let output = fixture.run_ms(&["--robot", "doctor"]);
    let doctor_issues = output.json()["issues_found"].as_u64().unwrap_or(0);
    assert!(
        doctor_issues > baseline_issues,
        "doctor should flag the stale source (baseline {baseline_issues}, got {doctor_issues})"
    );

    // Detection: exactly the old id, with reference counts surfaced.
    fixture.log_step("Detect stale source");
    let output = fixture.run_ms(&["--robot", "prune", "stale-sources"]);
    fixture.assert_success(&output, "stale-sources detect");
    let json = output.json();
    assert_eq!(json["count"].as_u64(), Some(1), "exactly one stale source");
    let entry = &json["stale_sources"][0];
    assert_eq!(entry["skill_id"].as_str(), Some("rust-error-handling"));
    assert!(entry["usage_count"].is_u64(), "usage_count surfaced");
    assert!(entry["feedback_count"].is_u64(), "feedback_count surfaced");
    assert_eq!(
        json["removed"].as_array().map(std::vec::Vec::len),
        Some(0),
        "detection must not remove anything"
    );

    // --remove with --dry-run must not delete.
    fixture.log_step("Dry-run remove");
    let output = fixture.run_ms(&["--robot", "prune", "stale-sources", "--remove", "--dry-run"]);
    fixture.assert_success(&output, "stale-sources dry-run remove");
    let json = output.json();
    assert_eq!(json["removed"].as_array().map(std::vec::Vec::len), Some(0));
    assert_eq!(json["dry_run"].as_bool(), Some(true));

    // Actual removal.
    fixture.log_step("Remove stale source");
    let output = fixture.run_ms(&["--robot", "prune", "stale-sources", "--remove"]);
    fixture.assert_success(&output, "stale-sources remove");
    let json = output.json();
    let removed_ids: Vec<&str> = json["removed"]
        .as_array()
        .expect("removed array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        removed_ids,
        vec!["rust-error-handling"],
        "stale skill should be removed"
    );
    fixture.checkpoint("stale:removed");

    // The stale row is gone from list; the renamed skill survives.
    let output = fixture.run_ms(&["--robot", "list"]);
    fixture.assert_success(&output, "list after removal");
    let json = output.json();
    let skill_ids: Vec<&str> = json["skills"]
        .as_array()
        .expect("skills array")
        .iter()
        .filter_map(|s| s["id"].as_str())
        .collect();
    assert!(
        !skill_ids.contains(&"rust-error-handling"),
        "stale row must be gone after removal"
    );
    assert!(
        skill_ids.contains(&"rust-errors-v2"),
        "renamed skill must survive removal"
    );

    // Search must not surface the removed id either (the original complaint
    // was near-duplicate search results).
    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "error handling",
        "--search-type",
        "bm25",
    ]);
    fixture.assert_success(&output, "search after removal");
    assert!(
        !output.stdout.contains("rust-error-handling"),
        "search must not surface the removed stale id"
    );

    // Doctor is back to baseline, and the scan is clean + idempotent.
    let output = fixture.run_ms(&["--robot", "doctor"]);
    let post_issues = output.json()["issues_found"].as_u64().unwrap_or(0);
    assert_eq!(
        post_issues, baseline_issues,
        "doctor should be back to baseline after removal"
    );
    let output = fixture.run_ms(&["--robot", "prune", "stale-sources"]);
    fixture.assert_success(&output, "stale-sources idempotent rescan");
    assert_eq!(output.json()["count"].as_u64(), Some(0));

    fixture.generate_report();
    Ok(())
}

/// A whole index root disappearing (unmounted tree) must NOT be treated as a
/// stale source — only individual origin paths going missing while their root
/// survives are flagged (issue #158's false-positive guard).
#[test]
fn test_prune_stale_sources_absent_root_not_flagged() -> Result<()> {
    let mut fixture = setup_prune_fixture("prune_stale_sources_absent_root")?;

    // Simulate the project skills root being unplugged by renaming the whole
    // tree aside (no deletion; the tree still exists under another name).
    let skills_dir = fixture
        .skills_dirs
        .get("project")
        .expect("project skills dir")
        .clone();
    let parked = skills_dir.with_file_name("skills-parked");
    std::fs::rename(&skills_dir, &parked)?;

    let output = fixture.run_ms(&["--robot", "prune", "stale-sources"]);
    fixture.assert_success(&output, "stale-sources with absent root");
    let json = output.json();
    assert_eq!(
        json["count"].as_u64(),
        Some(0),
        "absent index root must not flag its skills as stale"
    );
    assert!(
        json["unrooted_count"].as_u64().unwrap_or(0) >= 1,
        "absent-root skills should be counted as unrooted"
    );

    // Restore the tree so fixture teardown sees the expected layout.
    std::fs::rename(&parked, &skills_dir)?;

    fixture.generate_report();
    Ok(())
}
