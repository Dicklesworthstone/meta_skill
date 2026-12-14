//! E2E Scenario: Suggestions/Bandit Workflow Integration Tests
//!
//! Covers context-aware suggestions, feedback recording,
//! bandit learning updates, state persistence, and cold start behavior.

use super::fixture::E2EFixture;
use ms::error::Result;

fn suggestion_task_kit(id: &str, sources: &[&str]) -> ms::meta_skills::MetaSkillDoc {
    use ms::meta_skills::{
        MetaDisclosureLevel, MetaSkillDoc, MetaSkillHeader, MetaSkillSliceRef, PinStrategy,
    };
    let mut metadata = ms::meta_skills::MetaSkillMetadata::default();
    metadata.tags = vec!["task-kit-fixture".into()];
    MetaSkillDoc {
        meta_skill: MetaSkillHeader {
            id: id.into(),
            name: format!("{id} task kit"),
            description: format!("Complete guidance for {id}"),
            pin_strategy: PinStrategy::LocalInstalled,
            metadata,
            min_context_tokens: 0,
            recommended_context_tokens: 2000,
        },
        slices: sources
            .iter()
            .map(|id| MetaSkillSliceRef {
                skill_id: (*id).into(),
                slice_ids: Vec::new(),
                level: Some(MetaDisclosureLevel::Deep),
                priority: 10,
                required: true,
                conditions: Vec::new(),
            })
            .collect(),
    }
}

fn write_suggestion_task_kit(
    directory: &std::path::Path,
    kit: &ms::meta_skills::MetaSkillDoc,
) -> Result<()> {
    std::fs::create_dir_all(directory)?;
    std::fs::write(
        directory.join(format!("{}.toml", kit.meta_skill.id)),
        toml::to_string_pretty(kit).expect("serialize suggestion task kit"),
    )?;
    Ok(())
}

fn automatic_task_kit_fixture(name: &str) -> Result<E2EFixture> {
    use ms::storage::sqlite::Database;

    let mut fixture = E2EFixture::new(name);
    let init = fixture.init();
    fixture.assert_success(&init, "initialize automatic composition fixture");
    for (id, requires, provides, tag, guidance) in [
        (
            "consumer",
            "shared-runtime",
            "",
            "automatic-consumer",
            "CONSUMER_COMPLETE_GUIDANCE",
        ),
        (
            "a-hidden",
            "",
            "shared-runtime",
            "provider",
            "HIDDEN_PROVIDER_ONLY",
        ),
        (
            "z-usable",
            "",
            "shared-runtime, a-hidden, hidden-alias",
            "provider",
            "VISIBLE_PROVIDER_GUIDANCE",
        ),
        (
            "exact-consumer",
            "a-hidden",
            "",
            "exact-consumer",
            "EXACT_CONSUMER_GUIDANCE",
        ),
        (
            "alias-consumer",
            "hidden-alias",
            "",
            "alias-consumer",
            "ALIAS_CONSUMER_GUIDANCE",
        ),
    ] {
        fixture.create_skill(id, &format!(
            "---\nid: {id}\nname: {id}\ndescription: Runtime selection fixture\nrequires: [{requires}]\nprovides: [{provides}]\ntags: [{tag}]\n---\n\n# {id}\n\n## Rules\n\n- {guidance}.\n"
        ))?;
    }
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index alternate capability providers");
    let alias = fixture.run_ms(&[
        "--robot",
        "alias",
        "add",
        "hidden-alias",
        "--target",
        "a-hidden",
    ]);
    fixture.assert_success(&alias, "alias the excluded canonical source");
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    db.set_user_preference("a-hidden", "hidden")?;
    drop(db);
    let directory = fixture.ms_root.join("meta-skills");
    let mut kit = suggestion_task_kit("automatic-kit", &["consumer", "hidden-alias"]);
    kit.slices[1].required = false;
    write_suggestion_task_kit(&directory, &kit)?;
    for (id, source) in [
        ("exact-kit", "exact-consumer"),
        ("alias-kit", "alias-consumer"),
        ("hidden-kit", "hidden-alias"),
    ] {
        write_suggestion_task_kit(&directory, &suggestion_task_kit(id, &[source]))?;
    }
    Ok(fixture)
}

#[test]
fn task_kit_automatic_resolution_chooses_available_providers_before_packing() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = automatic_task_kit_fixture("automatic_task_kit_providers")?;
    let preview = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "task-kit-fixture",
        "--query",
        "automatic-kit",
        "--no-bandit",
        "--pack",
        "2000",
        "--limit",
        "10",
    ]);
    fixture.assert_success(&preview, "pack a kit using the eligible alternate provider");
    let preview = preview.json();
    let suggestions = preview["suggestions"].as_array().unwrap();
    assert_eq!(suggestions.len(), 1, "{preview}");
    assert_eq!(suggestions[0]["skill_id"], "automatic-kit");
    assert_eq!(
        suggestions[0]["source_skill_ids"],
        serde_json::json!(["consumer", "z-usable"])
    );
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    for id in ["consumer", "a-hidden", "z-usable"] {
        assert_eq!(
            db.count_skill_usage(id)?,
            0,
            "previews must not record loads"
        );
    }
    drop(db);

    let manual = fixture.run_ms(&[
        "--robot",
        "load",
        "automatic-kit",
        "--kind",
        "meta-skill",
        "--pack",
        "2000",
        "--no-track",
    ]);
    fixture.assert_success(
        &manual,
        "explicit compositions retain manual source selection",
    );
    assert!(
        manual.stdout.contains("HIDDEN_PROVIDER_ONLY"),
        "{}",
        manual.stdout
    );
    assert!(
        !manual.stdout.contains("VISIBLE_PROVIDER_GUIDANCE"),
        "{}",
        manual.stdout
    );

    let loaded = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "task-kit-fixture",
        "--query",
        "automatic-kit",
        "--no-bandit",
        "--load",
        "--top",
        "1",
        "--limit",
        "1",
        "--budget",
        "2000",
        "--session",
        "eligible-kit-agent",
    ]);
    fixture.assert_success(&loaded, "automatically load the available kit closure");
    let loaded = loaded.json();
    let roots = loaded["loaded_skills"].as_array().unwrap();
    assert_eq!(roots.len(), 1, "{loaded}");
    let root = &roots[0];
    assert_eq!(root["kind"], "meta_skill");
    assert_eq!(
        root["source_skill_ids"],
        serde_json::json!(["consumer", "z-usable"])
    );
    let content = root["content"].as_str().unwrap();
    assert!(content.contains("CONSUMER_COMPLETE_GUIDANCE"));
    assert!(content.contains("VISIBLE_PROVIDER_GUIDANCE"));
    assert!(!content.contains("HIDDEN_PROVIDER_ONLY"));
    assert_eq!(root["token_count"], suggestions[0]["packed_token_estimate"]);
    let receipts = root["usage_receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    for receipt in receipts {
        assert_ne!(receipt["skill_id"], "a-hidden");
        assert_eq!(receipt["session_id"], "eligible-kit-agent");
        assert!(receipt["usage_id"].is_string());
    }
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("consumer")?, 1);
    assert_eq!(db.count_skill_usage("z-usable")?, 1);
    assert_eq!(db.count_skill_usage("a-hidden")?, 0);
    assert_eq!(db.count_skill_usage("automatic-kit")?, 0);
    Ok(())
}

#[test]
fn task_kit_automatic_resolution_preserves_exact_hidden_references() -> Result<()> {
    let mut fixture = automatic_task_kit_fixture("automatic_task_kit_exact_references")?;
    for id in ["exact-kit", "alias-kit", "hidden-kit"] {
        let preview = fixture.run_ms(&[
            "--robot",
            "suggest",
            "--domain",
            "task-kit-fixture",
            "--query",
            id,
            "--no-bandit",
            "--pack",
            "2000",
            "--limit",
            "10",
        ]);
        fixture.assert_success(
            &preview,
            "excluded exact IDs and aliases remain unavailable",
        );
        let preview = preview.json();
        assert!(
            preview["suggestions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["skill_id"] != id),
            "{preview}"
        );
        let manual = fixture.run_ms(&[
            "--robot",
            "load",
            id,
            "--kind",
            "meta-skill",
            "--pack",
            "2000",
            "--no-track",
        ]);
        fixture.assert_success(
            &manual,
            "explicit requests may still name the hidden source",
        );
        assert!(
            manual.stdout.contains("HIDDEN_PROVIDER_ONLY"),
            "{}",
            manual.stdout
        );
        assert!(
            !manual.stdout.contains("VISIBLE_PROVIDER_GUIDANCE"),
            "{}",
            manual.stdout
        );
    }
    Ok(())
}

#[test]
fn swarm_suggestions_resolve_prerequisites_only_from_eligible_sources() -> Result<()> {
    use ms::storage::sqlite::Database;
    use ms::suggestions::tracking::FeedbackCollector;

    let mut fixture = automatic_task_kit_fixture("swarm_eligible_providers")?;
    let state_paths = [
        FeedbackCollector::default_path(&fixture.ms_root),
        fixture.ms_root.join("cooldowns.json"),
        fixture.ms_root.join("bandit.json"),
        fixture.ms_root.join("contextual_bandit.json"),
    ];
    let snapshot = || {
        state_paths
            .iter()
            .map(|path| std::fs::read(path).ok())
            .collect::<Vec<_>>()
    };
    let before = snapshot();
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--for-ntm",
        "--agents",
        "2",
        "--domain",
        "automatic-consumer",
        "--no-bandit",
        "--ignore-cooldowns",
        "--budget",
        "2000",
        "--max-per-group",
        "8",
    ]);
    fixture.assert_success(
        &output,
        "plan useful agent packs with the eligible alternate",
    );
    let output = output.json();
    assert_eq!(
        output["suggestions"].as_array().unwrap().len(),
        1,
        "{output}"
    );
    let agents = output["swarm_plan"]["agents"].as_array().unwrap();
    assert!(
        agents.iter().any(|agent| agent["content"]
            .as_str()
            .unwrap()
            .contains("CONSUMER_COMPLETE_GUIDANCE")),
        "{output}"
    );
    for agent in agents {
        let content = agent["content"].as_str().unwrap();
        assert!(!content.contains("HIDDEN_PROVIDER_ONLY"), "{agent}");
        if content.contains("CONSUMER_COMPLETE_GUIDANCE") {
            assert!(content.contains("VISIBLE_PROVIDER_GUIDANCE"), "{agent}");
        }
        assert!(
            agent["slices"]
                .as_array()
                .unwrap()
                .iter()
                .all(|slice| slice["skill_id"] != "a-hidden"),
            "{agent}"
        );
    }
    assert_eq!(
        snapshot(),
        before,
        "swarm planning must preserve learning state"
    );
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    for id in ["consumer", "a-hidden", "z-usable"] {
        assert_eq!(db.count_skill_usage(id)?, 0);
    }
    Ok(())
}

#[test]
fn task_kit_suggestions_find_unindexed_compositions_and_load_source_receipts() -> Result<()> {
    use ms::storage::sqlite::Database;
    use ms::suggestions::tracking::FeedbackCollector;

    let mut fixture = setup_suggest_fixture("suggest_task_kit_receipts")?;
    fixture.create_skill(
        "operational-checks",
        "---\nid: operational-checks\nname: Operational Checks\ndescription: Validate the deployment\nrequires: [git-workflow]\n---\n\n# Operational Checks\n\n## Rules\n\n- VERIFY_OPERATIONAL_RESULT before proceeding.\n",
    )?;
    let index = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&index, "index source with a prerequisite");
    let kit = suggestion_task_kit("launch-protocol", &["operational-checks"]);
    write_suggestion_task_kit(&fixture.ms_root.join("meta-skills"), &kit)?;
    // A malformed unrelated definition cannot suppress a valid composition.
    std::fs::write(
        fixture.ms_root.join("meta-skills/broken.toml"),
        "[meta_skill]\nid = \"broken\"\nname = [\n",
    )?;
    let state_paths = [
        FeedbackCollector::default_path(&fixture.ms_root),
        fixture.ms_root.join("cooldowns.json"),
        fixture.ms_root.join("bandit.json"),
        fixture.ms_root.join("contextual_bandit.json"),
    ];
    let snapshot = || {
        state_paths
            .iter()
            .map(|path| std::fs::read(path).ok())
            .collect::<Vec<_>>()
    };
    let before = snapshot();
    let preview = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--query",
        "launch-protocol",
        "--no-bandit",
        "--explain",
        "--pack",
        "2000",
        "--limit",
        "1",
    ]);
    fixture.assert_success(&preview, "discover a composition by its own metadata");
    let preview = preview.json();
    let item = &preview["suggestions"][0];
    assert_eq!(item["skill_id"], "launch-protocol", "{preview}");
    assert_eq!(item["kind"], "meta_skill");
    assert_eq!(
        item["source_skill_ids"],
        serde_json::json!(["git-workflow", "operational-checks"])
    );
    assert_eq!(item["requirements"]["satisfied"], true);
    assert_eq!(item["breakdown"]["history_pct"], 0.0);
    assert_eq!(item["breakdown"]["exploration_pct"], 0.0);
    assert_eq!(
        snapshot(),
        before,
        "packing must not publish a recommendation round"
    );
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert!(db.get_skill("launch-protocol")?.is_none());
    assert_eq!(db.count_skill_usage("operational-checks")?, 0);
    assert_eq!(db.count_skill_usage("git-workflow")?, 0);
    drop(db);

    let loaded = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--query",
        "launch-protocol",
        "--no-bandit",
        "--load",
        "--top",
        "1",
        "--limit",
        "1",
        "--budget",
        "2000",
        "--session",
        "kit-agent",
    ]);
    fixture.assert_success(&loaded, "load the recommended task kit");
    let loaded = loaded.json();
    let roots = loaded["loaded_skills"].as_array().unwrap();
    assert_eq!(roots.len(), 1, "{loaded}");
    let root = &roots[0];
    assert_eq!(root["kind"], "meta_skill");
    assert_eq!(root["skill_id"], "launch-protocol");
    assert_eq!(root["source_skill_ids"], item["source_skill_ids"]);
    assert_eq!(root["token_count"], item["packed_token_estimate"]);
    assert!(root["token_count"].as_u64().unwrap() <= 2000);
    assert!(
        root["content"]
            .as_str()
            .unwrap()
            .contains("VERIFY_OPERATIONAL_RESULT")
    );
    assert!(
        root["content"]
            .as_str()
            .unwrap()
            .contains("Write clear commit messages")
    );
    assert!(
        root["usage_id"].is_null(),
        "a kit is not a synthetic source load"
    );
    let receipts = root["usage_receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    for receipt in receipts {
        assert!(receipt["usage_id"].is_string());
        assert_eq!(receipt["session_id"], "kit-agent");
    }
    assert!(root["source_rule_exposures"].is_object());
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert!(db.get_skill("launch-protocol")?.is_none());
    assert_eq!(db.count_skill_usage("launch-protocol")?, 0);
    assert_eq!(db.count_skill_usage("operational-checks")?, 1);
    assert_eq!(db.count_skill_usage("git-workflow")?, 1);
    let tracking = FeedbackCollector::load_for_session(&fixture.ms_root, Some("kit-agent"))?;
    assert!(tracking.suggestions.pending_suggestions().is_empty());
    Ok(())
}

#[test]
fn task_kit_suggestions_keep_same_id_skills_distinct_in_cooldowns_and_loading() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = E2EFixture::new("suggest_task_kit_identity");
    let init = fixture.init();
    fixture.assert_success(&init, "initialize");
    fixture.create_skill(
        "shared-root",
        "---\nid: shared-root\nname: Shared Root\ndescription: Ordinary shared-root guidance\ntags: [ordinary-domain]\n---\n\n# Shared Root\n\n## Rules\n\n- ORDINARY_ID_GUIDANCE.\n",
    )?;
    fixture.create_skill(
        "kit-source",
        "---\nid: kit-source\nname: Kit Source\ndescription: Curated instructions\n---\n\n# Kit Source\n\n## Rules\n\n- CURATED_KIT_GUIDANCE.\n",
    )?;
    let index = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&index, "index distinct sources");
    let mut kit = suggestion_task_kit("shared-root", &["kit-source"]);
    kit.meta_skill.metadata.tags = vec!["kit-domain".into()];
    write_suggestion_task_kit(&fixture.ms_root.join("meta-skills"), &kit)?;

    for (domain, kind) in [("ordinary-domain", "skill"), ("kit-domain", "meta_skill")] {
        let output = fixture.run_ms(&[
            "--robot",
            "suggest",
            "--query",
            "shared-root",
            "--domain",
            domain,
            "--no-bandit",
        ]);
        fixture.assert_success(&output, "same-ID recommendations have separate cooldowns");
        let output = output.json();
        assert_eq!(
            output["suggestions"].as_array().unwrap().len(),
            1,
            "{output}"
        );
        assert_eq!(output["suggestions"][0]["kind"], kind, "{output}");
    }
    let cooled = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--query",
        "shared-root",
        "--domain",
        "kit-domain",
        "--no-bandit",
    ]);
    fixture.assert_success(&cooled, "a shown kit receives its own cooldown");
    assert!(cooled.json()["suggestions"].as_array().unwrap().is_empty());

    let loaded = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--query",
        "shared-root",
        "--ignore-cooldowns",
        "--no-bandit",
        "--load",
        "--top",
        "2",
        "--limit",
        "2",
        "--pack",
        "2000",
        "--budget",
        "4000",
    ]);
    fixture.assert_success(&loaded, "load both typed roots in one budget");
    let loaded = loaded.json();
    let roots = loaded["loaded_skills"].as_array().unwrap();
    assert_eq!(roots.len(), 2, "{loaded}");
    for (kind, expected, excluded) in [
        ("skill", "ORDINARY_ID_GUIDANCE", "CURATED_KIT_GUIDANCE"),
        ("meta_skill", "CURATED_KIT_GUIDANCE", "ORDINARY_ID_GUIDANCE"),
    ] {
        let root = roots.iter().find(|root| root["kind"] == kind).unwrap();
        assert_eq!(root["skill_id"], "shared-root");
        let content = root["content"].as_str().unwrap();
        assert!(content.contains(expected), "{root}");
        assert!(!content.contains(excluded), "{root}");
    }
    assert!(
        roots
            .iter()
            .map(|root| root["token_count"].as_u64().unwrap())
            .sum::<u64>()
            <= 4000
    );
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("shared-root")?, 1);
    assert_eq!(db.count_skill_usage("kit-source")?, 1);
    drop(db);

    for format in ["plain", "tsv", "jsonl"] {
        let loaded = fixture.run_ms(&[
            "--format",
            format,
            "suggest",
            "--query",
            "shared-root",
            "--ignore-cooldowns",
            "--no-bandit",
            "--load",
            "--top",
            "2",
            "--limit",
            "2",
            "--pack",
            "2000",
            "--budget",
            "4000",
            "--session",
            "format-agent",
        ]);
        fixture.assert_success(&loaded, "deliver content with every automatic load format");
        let roots: Vec<serde_json::Value> = match format {
            "plain" => {
                for marker in ["ORDINARY_ID_GUIDANCE", "CURATED_KIT_GUIDANCE"] {
                    assert_eq!(
                        loaded.stdout.matches(marker).count(),
                        1,
                        "{}",
                        loaded.stdout
                    );
                }
                loaded
                    .stdout
                    .lines()
                    .filter_map(|line| line.strip_prefix("Load metadata: "))
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect()
            }
            "tsv" => loaded
                .stdout
                .lines()
                .skip(1)
                .map(|line| line.split('\t').collect::<Vec<_>>())
                .filter(|row| row[0] == "loaded_skill")
                .map(|row| {
                    assert_eq!(row.len(), 5);
                    let mut root: serde_json::Value = serde_json::from_str(row[4]).unwrap();
                    root["content"] = serde_json::from_str(row[3]).unwrap();
                    root
                })
                .collect(),
            "jsonl" => loaded
                .stdout
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .filter(|record| record["type"] == "loaded_skill")
                .map(|record| record["loaded_skill"].clone())
                .collect(),
            _ => unreachable!(),
        };
        assert_eq!(roots.len(), 2, "{format}: {}", loaded.stdout);
        for (kind, source, marker) in [
            ("skill", "shared-root", "ORDINARY_ID_GUIDANCE"),
            ("meta_skill", "kit-source", "CURATED_KIT_GUIDANCE"),
        ] {
            let root = roots.iter().find(|root| root["kind"] == kind).unwrap();
            assert_eq!(root["skill_id"], "shared-root");
            assert_eq!(root["session_id"], "format-agent");
            if format != "plain" {
                assert!(root["content"].as_str().unwrap().contains(marker), "{root}");
            }
            let receipt = if kind == "meta_skill" {
                assert!(root.get("usage_id").is_none(), "no synthetic kit receipt");
                assert_eq!(root["source_skill_ids"], serde_json::json!([source]));
                let receipts = root["usage_receipts"].as_array().unwrap();
                assert_eq!(receipts.len(), 1);
                assert_eq!(receipts[0]["skill_id"], source);
                assert_eq!(receipts[0]["session_id"], "format-agent");
                receipts[0]["usage_id"].as_str().unwrap()
            } else {
                root["usage_id"].as_str().unwrap()
            };
            let outcome = fixture.run_ms(&[
                "--robot",
                "outcome",
                source,
                "--usage",
                receipt,
                "--session",
                "format-agent",
                "--success",
            ]);
            fixture.assert_success(&outcome, "returned receipt belongs to the delivered source");
            assert_eq!(outcome.json()["usage_id"], receipt);
        }
    }
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("shared-root")?, 4);
    assert_eq!(db.count_skill_usage("kit-source")?, 4);
    Ok(())
}

#[test]
fn task_kit_suggestions_enforce_scope_conditions_pins_and_automatic_eligibility() -> Result<()> {
    use ms::meta_skills::{PinStrategy, SliceCondition};
    use ms::storage::sqlite::Database;

    let mut fixture = setup_suggest_fixture("suggest_task_kit_availability")?;
    fixture.create_skill(
        "unavailable-tool",
        "---\nid: unavailable-tool\nname: Unavailable Tool\ndescription: Needs an absent tool\nrequires: [bin:meta_skill_test_nonexistent_suggestion_tool_92744]\n---\n\n# Missing Tool\n\n## Rules\n\n- Never load without the required tool.\n",
    )?;
    let index = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&index, "index hard requirement");
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    db.set_user_preference("rust-error-handling", "hidden")?;
    db.update_skill_deprecation("rust-testing-patterns", true, Some("replaced"))?;
    drop(db);
    let directory = fixture.ms_root.join("meta-skills");
    for (id, source) in [
        ("hidden-kit", "rust-error-handling"),
        ("deprecated-kit", "rust-testing-patterns"),
        ("missing-tool-kit", "unavailable-tool"),
        ("missing-source-kit", "unindexed-source"),
    ] {
        write_suggestion_task_kit(&directory, &suggestion_task_kit(id, &[source]))?;
    }
    let mut wrong_pin = suggestion_task_kit("wrong-pin-kit", &["git-workflow"]);
    wrong_pin.meta_skill.pin_strategy = PinStrategy::ExactVersion("9999.0.0".into());
    write_suggestion_task_kit(&directory, &wrong_pin)?;
    let mut inactive = suggestion_task_kit("inactive-kit", &["git-workflow"]);
    inactive.slices[0].conditions = vec![SliceCondition::FileExists {
        value: "absent.flag".into(),
    }];
    write_suggestion_task_kit(&directory, &inactive)?;

    for (project, source) in [("alpha", "git-workflow"), ("beta", "debug-techniques")] {
        let cwd = fixture.root.join(project);
        std::fs::create_dir_all(&cwd)?;
        std::fs::write(cwd.join("project.flag"), project)?;
        let mut kit = suggestion_task_kit("project-kit", &[source]);
        kit.meta_skill.name = format!("{project} project kit");
        kit.slices[0].conditions = vec![SliceCondition::FileExists {
            value: "project.flag".into(),
        }];
        write_suggestion_task_kit(&cwd.join(".ms/meta-skills"), &kit)?;
        let output = fixture.run_ms(&[
            "--robot",
            "suggest",
            "--cwd",
            cwd.to_str().unwrap(),
            "--domain",
            "task-kit-fixture",
            "--no-bandit",
            "--pack",
            "2000",
            "--limit",
            "20",
        ]);
        fixture.assert_success(
            &output,
            "discover only usable kits in the requested project",
        );
        let output = output.json();
        let items = output["suggestions"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{output}");
        assert_eq!(items[0]["skill_id"], "project-kit");
        assert_eq!(items[0]["name"], format!("{project} project kit"));
        assert_eq!(items[0]["source_skill_ids"], serde_json::json!([source]));
    }
    let outside = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "task-kit-fixture",
        "--no-bandit",
        "--pack",
        "2000",
    ]);
    fixture.assert_success(
        &outside,
        "project-local kits do not leak to another context",
    );
    assert!(outside.json()["suggestions"].as_array().unwrap().is_empty());
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    for id in [
        "git-workflow",
        "debug-techniques",
        "rust-error-handling",
        "rust-testing-patterns",
        "unavailable-tool",
    ] {
        assert_eq!(
            db.count_skill_usage(id)?,
            0,
            "previews must remain untracked"
        );
    }
    Ok(())
}

// =============================================================================
// SKILL DEFINITIONS
// =============================================================================

const SKILL_RUST_ERRORS: &str = r#"---
name: Rust Error Handling
description: Best practices for Rust error handling with thiserror and anyhow
tags: [rust, errors, thiserror]
context:
  project_types: [rust]
  file_patterns: ["*.rs", "Cargo.toml"]
  tools: [cargo, rustc]
---

# Rust Error Handling

Use `thiserror` for library errors and `anyhow` for application errors.

## Rules

- Prefer `Result` over panicking
- Use `?` operator for propagation
- Include context when wrapping errors
"#;

const SKILL_RUST_TESTING: &str = r#"---
name: Rust Testing Patterns
description: Comprehensive testing patterns for Rust projects
tags: [rust, testing, cargo]
context:
  project_types: [rust]
  file_patterns: ["*.rs"]
  tools: [cargo]
---

# Rust Testing Patterns

Use inline `#[cfg(test)]` modules and integration tests in `tests/`.

## Rules

- Test happy path, edge cases, and error conditions
- Use proptest for property-based testing
- Prefer real implementations over mocks
"#;

const SKILL_GIT_WORKFLOW: &str = r#"---
name: Git Workflow
description: Standard git branching and workflow patterns
tags: [git, workflow, vcs]
---

# Git Workflow

Standard git branching model with feature branches.

## Rules

- Use feature branches
- Write clear commit messages
- Squash before merge
"#;

const SKILL_DEBUGGING: &str = r#"---
name: Debug Techniques
description: Systematic debugging approaches for complex issues
tags: [debugging, troubleshooting]
---

# Debug Techniques

Systematic approaches to finding and fixing bugs.

## Rules

- Reproduce before fixing
- Binary search through commits with git bisect
- Use logging and tracing
"#;

const SKILL_PERFORMANCE: &str = r#"---
name: Performance Optimization
description: Performance profiling and optimization patterns
tags: [performance, profiling, optimization]
---

# Performance Optimization

Profile first, optimize second. Measure everything.

## Rules

- Profile before optimizing
- Use flamegraphs for CPU analysis
- Benchmark with criterion
"#;

// =============================================================================
// HELPER: Setup fixture with skills
// =============================================================================

fn setup_suggest_fixture(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Create skills for suggestion testing");
    fixture.create_skill("rust-error-handling", SKILL_RUST_ERRORS)?;
    fixture.create_skill("rust-testing-patterns", SKILL_RUST_TESTING)?;
    fixture.create_skill("git-workflow", SKILL_GIT_WORKFLOW)?;
    fixture.create_skill("debug-techniques", SKILL_DEBUGGING)?;
    fixture.create_skill("performance-optimization", SKILL_PERFORMANCE)?;

    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    // Verify skills are indexed
    fixture.log_step("Verify skills indexed");
    let output = fixture.run_ms(&["--robot", "list"]);
    fixture.assert_success(&output, "list");
    let json = output.json();
    let skills = json["skills"].as_array().expect("skills array");
    assert!(
        skills.len() >= 5,
        "Expected at least 5 skills indexed, got {}",
        skills.len()
    );

    Ok(fixture)
}

// =============================================================================
// TEST: Cold start suggestions with no history
// =============================================================================

#[test]
fn test_suggest_cold_start() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_cold_start")?;

    fixture.log_step("checkpoint:suggest:setup");
    fixture.checkpoint("suggest_setup");

    fixture.log_step("checkpoint:suggest:pre_suggest");

    fixture.log_step("Run suggest with no prior history (cold start)");
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--ignore-cooldowns",
        "--reset-bandit",
        "--reset-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest cold start");

    fixture.log_step("checkpoint:suggest:post_suggest");

    // Verify output structure
    let json = output.json();
    assert!(
        json.get("suggestions").is_some() || json.get("items").is_some(),
        "Suggest output should contain suggestions or items field: {json}"
    );

    // In cold start, we should still get suggestions (exploration mode)
    let suggestions = json
        .get("suggestions")
        .or_else(|| json.get("items"))
        .and_then(|v| v.as_array());

    if let Some(items) = suggestions {
        println!("[VERIFY] Cold start returned {} suggestions", items.len());
        // With 5 skills indexed, should get some suggestions
        assert!(
            !items.is_empty(),
            "Cold start should still generate suggestions via exploration"
        );
    }

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_cold_start_done");

    Ok(())
}

// =============================================================================
// TEST: Context-aware suggestions
// =============================================================================

#[test]
fn test_suggest_context_aware() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_context_aware")?;

    fixture.log_step("Create Rust project context files");
    let cargo_toml = r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"
"#;
    std::fs::write(fixture.root.join("Cargo.toml"), cargo_toml)?;
    std::fs::create_dir_all(fixture.root.join("src"))?;
    std::fs::write(
        fixture.root.join("src/main.rs"),
        "fn main() { println!(\"hello\"); }",
    )?;

    let cwd = fixture.root.display().to_string();
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--cwd",
        &cwd,
        "--no-bandit",
        "--limit",
        "2",
        "--explain",
        "--ignore-cooldowns",
        "--reset-bandit",
        "--reset-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest context-aware");

    let json = output.json();
    let items = json["suggestions"].as_array().expect("suggestions array");
    assert_eq!(items.len(), 2);
    for item in items {
        assert!(
            matches!(
                item["skill_id"].as_str(),
                Some("rust-error-handling" | "rust-testing-patterns")
            ),
            "Cold-start suggestions must favor the Rust context over alphabetically earlier unrelated skills: {json}"
        );
        assert!(item["breakdown"]["context_pct"].as_f64().unwrap() > 0.0);
    }
    assert_eq!(json["context"]["cwd"], cwd);
    Ok(())
}

#[test]
fn active_file_scopes_pattern_ranking_and_cooldowns() -> Result<()> {
    let mut fixture = E2EFixture::new("suggest_active_file");
    let init = fixture.init();
    fixture.assert_success(&init, "init");
    for (id, pattern) in [("db-guide", "db/*.sql"), ("ui-guide", "ui/*.tsx")] {
        fixture.create_skill(
            id,
            &format!("---\nid: {id}\nname: {id}\ndescription: Editing conventions\ncontext:\n  file_patterns: ['{pattern}']\n---\n\n# Editing conventions\n\n## Rules\n\n- Check the result.\n"),
        )?;
    }
    let index = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&index, "index file-specific skills");
    let project = fixture.root.join("workspace");
    std::fs::create_dir_all(project.join("db"))?;
    std::fs::write(project.join("db/current.sql"), "SELECT 1;")?;
    let cwd = project.to_str().unwrap();
    let mut suggest = |file: &str| {
        let output = fixture.run_ms(&[
            "--robot",
            "suggest",
            "--cwd",
            cwd,
            "--file",
            file,
            "--no-bandit",
            "--limit",
            "1",
        ]);
        fixture.assert_success(&output, "suggest for active file");
        output.json()
    };
    // The editor's new file is unsaved. The recently touched SQL file must
    // not overwhelm its file-pattern match, even on a cold start.
    let first = suggest("ui/new.tsx");
    assert_eq!(first["context"]["active_file"], "ui/new.tsx");
    assert_eq!(first["suggestions"][0]["skill_id"], "ui-guide", "{first}");
    let switched = suggest("db/current.sql");
    assert_eq!(
        switched["suggestions"][0]["skill_id"], "db-guide",
        "{switched}"
    );
    assert_ne!(
        first["context"]["fingerprint"],
        switched["context"]["fingerprint"]
    );

    let repeated = suggest(project.join("ui/new.tsx").to_str().unwrap());
    assert_eq!(
        first["context"]["fingerprint"],
        repeated["context"]["fingerprint"]
    );
    assert_ne!(
        repeated["suggestions"][0]["skill_id"], "ui-guide",
        "{repeated}"
    );
    Ok(())
}

#[test]
fn test_suggest_changes_with_project_context_without_history() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_project_context_switch")?;
    // A plain language tag must also be useful before explicit context tags or
    // usage history exist. Its ID sorts after every original fixture skill.
    fixture.create_skill(
        "zz-python",
        "---\nid: zz-python\nname: Python Patterns\ndescription: Python application conventions\ntags: [python]\n---\n\n# Python Patterns\n\n## Rules\n\n- Use context managers for resources.\n",
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index Python skill");
    let python_dir = fixture.root.join("python-project");
    std::fs::create_dir_all(&python_dir)?;
    std::fs::write(
        python_dir.join("pyproject.toml"),
        "[project]\nname = \"example\"\n",
    )?;
    let cwd = python_dir.display().to_string();
    for _ in 0..2 {
        let output = fixture.run_ms(&[
            "--robot",
            "suggest",
            "--cwd",
            &cwd,
            "--no-bandit",
            "--limit",
            "1",
            "--ignore-cooldowns",
            "--reset-bandit",
            "--explain",
        ]);
        fixture.assert_success(&output, "suggest in Python project");
        let json = output.json();
        assert_eq!(json["suggestions"][0]["skill_id"], "zz-python", "{json}");
        assert_eq!(json["context"]["cwd"], cwd);
        assert!(
            json["suggestions"][0]["breakdown"]["context_pct"]
                .as_f64()
                .unwrap()
                > 0.0
        );
    }
    Ok(())
}

#[test]
fn test_suggest_domain_finds_eligible_skill_beyond_first_catalog_page() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = setup_suggest_fixture("suggest_full_catalog_domain")?;
    // Populate the real registry in a single transaction. The wanted skill is
    // older than 1000 unrelated records and sorts last in deterministic ranking.
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    let template = db
        .get_skill("git-workflow")?
        .expect("indexed fixture skill");
    db.with_transaction(|db| {
        for index in 0..1001 {
            let mut skill = template.clone();
            skill.id = format!("a-unrelated-{index:04}");
            skill.name = format!("Unrelated {index}");
            skill.modified_at = "2099-01-01T00:00:00Z".to_string();
            db.upsert_skill(&skill)?;
        }
        let mut wanted = template.clone();
        wanted.id = "zz-wanted".to_string();
        wanted.name = "Specialized topic".to_string();
        wanted.description = "Domain-specific workflow".to_string();
        wanted.metadata_json = r#"{"tags":["needle-domain"]}"#.to_string();
        wanted.modified_at = "2000-01-01T00:00:00Z".to_string();
        db.upsert_skill(&wanted)
    })?;
    drop(db);

    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "needle-domain",
        "--no-bandit",
        "--limit",
        "1",
        "--ignore-cooldowns",
        "--discover",
    ]);
    fixture.assert_success(&output, "suggest beyond first page");
    let json = output.json();
    let suggestions = json["suggestions"].as_array().expect("suggestions array");
    assert_eq!(suggestions.len(), 1, "{json}");
    assert_eq!(suggestions[0]["skill_id"], "zz-wanted", "{json}");
    assert!(
        json["discovery_suggestions"].as_array().unwrap().is_empty(),
        "Discovery must honor the same domain: {json}"
    );
    Ok(())
}

#[test]
fn test_suggest_discovery_respects_filters_and_cooldowns() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = setup_suggest_fixture("suggest_discovery_filters")?;
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    db.set_user_preference("git-workflow", "hidden")?;
    db.update_skill_deprecation("debug-techniques", true, Some("Replaced"))?;
    drop(db);

    let args = [
        "--robot",
        "suggest",
        "--no-bandit",
        "--domain",
        "rust",
        "--limit",
        "1",
        "--discover",
    ];
    let output = fixture.run_ms(&args);
    fixture.assert_success(&output, "first discovery suggestions");
    let first = output.json();
    let main = first["suggestions"].as_array().expect("suggestions array");
    let discovery = first["discovery_suggestions"]
        .as_array()
        .expect("discovery array");
    assert_eq!(main.len(), 1, "{first}");
    assert_eq!(discovery.len(), 1, "{first}");
    assert_ne!(main[0]["skill_id"], discovery[0]["skill_id"]);
    for item in main.iter().chain(discovery.iter()) {
        assert!(
            item["skill_id"].as_str().unwrap().starts_with("rust-"),
            "{first}"
        );
    }

    let output = fixture.run_ms(&args);
    fixture.assert_success(&output, "discovery suggestions on cooldown");
    let second = output.json();
    assert_eq!(
        first["context"]["fingerprint"],
        second["context"]["fingerprint"]
    );
    assert!(
        second["suggestions"].as_array().unwrap().is_empty(),
        "{second}"
    );
    assert!(
        second["discovery_suggestions"]
            .as_array()
            .unwrap()
            .is_empty(),
        "Discovery must not bypass cooldowns: {second}"
    );

    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--no-bandit",
        "--limit",
        "10",
        "--discover",
        "--ignore-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest with hidden and deprecated skills");
    let json = output.json();
    let ids: Vec<_> = json["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .chain(json["discovery_suggestions"].as_array().unwrap())
        .map(|item| item["skill_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 3, "{json}");
    assert!(!ids.contains(&"git-workflow"), "{json}");
    assert!(!ids.contains(&"debug-techniques"), "{json}");
    Ok(())
}

#[test]
fn test_suggest_requirements_downrank_incompatible_skills_and_block_auto_loading() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = E2EFixture::new("suggest_requirement_eligibility");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let other_platform = if std::env::consts::OS == "windows" {
        "linux"
    } else {
        "windows"
    };
    for (id, requirements, platforms) in [
        ("compatible", "", "any"),
        ("missing-env", "env:MS_TEST_REQUIRED_TOKEN_7B2DE71A", "any"),
        (
            "missing-tool",
            "bin:ms-missing-required-tool-7b2de71a",
            "any",
        ),
        ("wrong-platform", "", other_platform),
        ("network-unknown", "network:required", "any"),
    ] {
        fixture.create_skill(id, &format!(
            "---\nid: {id}\nname: {id}\ndescription: A common development procedure\ntags: [eligibility]\nrequires: [{requirements}]\nplatforms: [{platforms}]\ncontext:\n  tools: [ms-optional-missing-tool-7b2de71a]\n---\n\n# {id}\n\n## Rules\n\nVerify the result before completing the task.\n"
        ))?;
    }
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index requirement fixture");
    let output = fixture.run_ms_with_env(
        &[
            "--robot",
            "suggest",
            "--no-bandit",
            "--ignore-cooldowns",
            "--limit",
            "10",
            "--discover",
        ],
        &[("MS_TEST_REQUIRED_TOKEN_7B2DE71A", "")],
    );
    fixture.assert_success(&output, "suggest with unavailable requirements");
    let json = output.json();
    let suggestions = json["suggestions"].as_array().expect("suggestions");
    let item = |id: &str| {
        suggestions
            .iter()
            .find(|item| item["skill_id"] == id)
            .unwrap()
    };
    let compatible_score = item("compatible")["confidence"].as_f64().unwrap();
    assert!(compatible_score > 0.0, "{json}");
    for id in ["missing-env", "missing-tool", "wrong-platform"] {
        let suggestion = item(id);
        assert_eq!(suggestion["requirements"]["satisfied"], false, "{json}");
        assert!(
            (suggestion["confidence"].as_f64().unwrap() - 0.6 * compatible_score).abs() < 1e-5,
            "{json}"
        );
        assert!(
            suggestion["reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "{json}"
        );
    }
    assert_eq!(
        item("compatible")["requirements"]["satisfied"],
        true,
        "{json}"
    );
    assert_eq!(
        item("network-unknown")["requirements"]["satisfied"],
        true,
        "{json}"
    );

    let output = fixture.run_ms_with_env(
        &[
            "--robot",
            "suggest",
            "--no-bandit",
            "--ignore-cooldowns",
            "--limit",
            "10",
            "--load",
            "--top",
            "5",
            "--budget",
            "3000",
        ],
        &[(
            "MS_TEST_REQUIRED_TOKEN_7B2DE71A",
            "present-but-never-disclosed",
        )],
    );
    fixture.assert_success(&output, "auto-load only compatible suggestions");
    let loaded_json = output.json();
    let loaded: Vec<_> = loaded_json["loaded_skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["skill_id"].as_str().unwrap())
        .collect();
    assert!(loaded.contains(&"compatible"), "{loaded_json}");
    assert!(loaded.contains(&"missing-env"), "{loaded_json}");
    assert!(loaded.contains(&"network-unknown"), "{loaded_json}");
    assert!(!loaded.contains(&"missing-tool"), "{loaded_json}");
    assert!(!loaded.contains(&"wrong-platform"), "{loaded_json}");
    assert!(!output.stdout.contains("present-but-never-disclosed"));
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("missing-tool")?, 0);
    assert_eq!(db.count_skill_usage("wrong-platform")?, 0);
    Ok(())
}

#[test]
fn test_automatic_loading_uses_only_eligible_capability_providers() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = E2EFixture::new("automatic_provider_eligibility");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    for (id, tag, requires, provides) in [
        ("task", "consumer", "shared-capability", ""),
        ("transitive-task", "consumer", "broken-capability", ""),
        ("good-provider", "provider", "", "shared-capability"),
        ("hidden-provider", "provider", "", "shared-capability"),
        ("deprecated-provider", "provider", "", "shared-capability"),
        (
            "broken-provider",
            "provider",
            "bin:ms-missing-required-tool-7b2de71a",
            "shared-capability, broken-capability",
        ),
    ] {
        fixture.create_skill(id, &format!(
            "---\nid: {id}\nname: {id}\ndescription: A development procedure\ntags: [{tag}]\nrequires: [{requires}]\nprovides: [{provides}]\n---\n\n# {id}\n\n## Rules\n\nVerify the {id} result.\n"
        ))?;
    }
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index providers");
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    db.set_user_preference("hidden-provider", "hidden")?;
    db.update_skill_deprecation("deprecated-provider", true, Some("Replaced"))?;
    drop(db);

    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "--auto",
        "--dry-run",
        "--threshold",
        "0",
        "--pack",
        "3000",
    ]);
    fixture.assert_success(&output, "automatic eligibility dry run");
    let preview = output.json();
    let ids: Vec<_> = preview["data"]["would_load"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["skill_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2, "{preview}");
    assert!(
        ids.contains(&"task") && ids.contains(&"good-provider"),
        "{preview}"
    );

    // The provider's tag does not match --domain, but the complete catalog must
    // still satisfy and materialize the task's prerequisite.
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "consumer",
        "--no-bandit",
        "--ignore-cooldowns",
        "--limit",
        "10",
        "--load",
        "--top",
        "2",
        "--budget",
        "3000",
    ]);
    fixture.assert_success(&output, "load compatible provider");
    let json = output.json();
    let loaded: Vec<_> = json["loaded_skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["skill_id"].as_str().unwrap())
        .collect();
    assert_eq!(loaded, ["good-provider", "task"], "{json}");
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    for id in [
        "hidden-provider",
        "deprecated-provider",
        "broken-provider",
        "transitive-task",
    ] {
        assert_eq!(
            db.count_skill_usage(id)?,
            0,
            "{id} was tracked despite being ineligible"
        );
    }
    db.set_user_preference("good-provider", "hidden")?;
    drop(db);
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "consumer",
        "--no-bandit",
        "--ignore-cooldowns",
        "--limit",
        "10",
        "--load",
        "--top",
        "2",
    ]);
    fixture.assert_success(&output, "suggest after final provider is hidden");
    let json = output.json();
    assert!(
        json["suggestions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["requirements"]["satisfied"] == false),
        "{json}"
    );
    assert!(json.get("loaded_skills").is_none(), "{json}");

    // A manual request remains possible; hiding only suppresses automation.
    let output = fixture.run_ms(&["--robot", "load", "hidden-provider", "--no-track"]);
    fixture.assert_success(&output, "explicitly load a hidden skill");
    Ok(())
}

#[test]
fn test_automatic_inherited_dependency_does_not_fall_back_to_a_binary() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = E2EFixture::new("automatic_inherited_known_requirement");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    assert!(
        ms::core::skill::resolve_tool("git").is_some(),
        "git must be available for this regression"
    );
    for (id, declarations) in [
        ("git", ""),
        ("parent", "requires: [git]"),
        ("derived", "extends: parent"),
        (
            "tool-only",
            "requires: [bin:git, env:PATH, network:required]",
        ),
    ] {
        fixture.create_skill(id, &format!(
            "---\nid: {id}\nname: {id}\ndescription: A development procedure\n{declarations}\n---\n\n# {id}\n\n## Rules\n\nVerify the {id} result.\n"
        ))?;
    }
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index inherited requirements");
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    db.set_user_preference("git", "hidden")?;
    drop(db);

    // Inherited requirements must be assessed before ranking, and an unavailable
    // catalog skill must never be replaced by the same-named executable.
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--no-bandit",
        "--ignore-cooldowns",
        "--limit",
        "10",
        "--load",
        "--top",
        "1",
        "--budget",
        "3000",
    ]);
    fixture.assert_success(
        &output,
        "load the valid candidate and explain the inherited requirement",
    );
    let suggestions = output.json();
    let derived = suggestions["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["skill_id"] == "derived")
        .expect("incompatible derived skill remains discoverable");
    assert_eq!(derived["requirements"]["satisfied"], false, "{suggestions}");
    assert!(
        derived["reason"].as_str().unwrap().contains("git"),
        "{suggestions}"
    );
    let suggested_loads: Vec<_> = suggestions["loaded_skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["skill_id"].as_str().unwrap())
        .collect();
    assert_eq!(suggested_loads, ["tool-only"], "{suggestions}");

    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "--auto",
        "--threshold",
        "0",
        "--pack",
        "3000",
    ]);
    fixture.assert_success(&output, "automatically load applicable skills");
    let json = output.json();
    let loaded: Vec<_> = json["data"]["loaded"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["skill_id"].as_str().unwrap())
        .collect();
    assert_eq!(loaded, ["tool-only"], "{json}");
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    for id in ["git", "parent", "derived"] {
        assert_eq!(
            db.count_skill_usage(id)?,
            0,
            "{id} was tracked despite its unavailable dependency"
        );
    }
    assert_eq!(db.count_skill_usage("tool-only")?, 2);
    Ok(())
}

#[test]
fn test_automatic_loading_prunes_inherited_provider_failures_before_choosing_alternatives()
-> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = E2EFixture::new("automatic_inherited_provider_alternative");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    for (id, tag, declarations) in [
        (
            "parent",
            "provider",
            "requires: [env:MS_TEST_PROVIDER_TOKEN_7B2DE71A]",
        ),
        (
            "inherited-provider",
            "provider",
            "extends: parent\nprovides: [shared-capability]",
        ),
        (
            "good-provider",
            "provider",
            "requires: [bin:git, env:PATH, network:required]\nprovides: [shared-capability]",
        ),
        ("task", "consumer", "requires: [shared-capability]"),
        ("direct-task", "consumer", "requires: [inherited-provider]"),
    ] {
        fixture.create_skill(id, &format!(
            "---\nid: {id}\nname: {id}\ndescription: A development procedure\ntags: [{tag}]\n{declarations}\n---\n\n# {id}\n\n## Rules\n\nVerify the {id} result.\n"
        ))?;
    }
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index inherited providers");
    let output = fixture.run_ms_with_env(
        &[
            "--robot",
            "suggest",
            "--domain",
            "consumer",
            "--no-bandit",
            "--ignore-cooldowns",
            "--limit",
            "10",
            "--load",
            "--top",
            "2",
            "--budget",
            "3000",
        ],
        &[("MS_TEST_PROVIDER_TOKEN_7B2DE71A", "")],
    );
    fixture.assert_success(&output, "load the viable provider alternative");
    let json = output.json();
    let loaded: Vec<_> = json["loaded_skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["skill_id"].as_str().unwrap())
        .collect();
    assert_eq!(loaded, ["good-provider", "task"], "{json}");
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    for id in ["parent", "inherited-provider", "direct-task"] {
        assert_eq!(
            db.count_skill_usage(id)?,
            0,
            "{id} should fail before usage tracking"
        );
    }
    assert_eq!(db.count_skill_usage("good-provider")?, 1);
    assert_eq!(db.count_skill_usage("task")?, 1);
    Ok(())
}

#[test]
fn test_inherited_capability_with_overridden_requirements_is_eligible_before_selection()
-> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = E2EFixture::new("automatic_inherited_capability_override");
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    for (id, tag, declarations) in [
        (
            "parent",
            "provider",
            "requires: [bin:ms-missing-required-tool-7b2de71a]\nprovides: [shared-capability]",
        ),
        ("child", "provider", "extends: parent\nrequires: [env:PATH]"),
        ("consumer", "consumer", "requires: [shared-capability]"),
    ] {
        fixture.create_skill(id, &format!(
            "---\nid: {id}\nname: {id}\ndescription: A development procedure\ntags: [{tag}]\n{declarations}\n---\n\n# {id}\n\n## Rules\n\nVerify the {id} result.\n"
        ))?;
    }
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index inherited capability override");

    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "consumer",
        "--no-bandit",
        "--ignore-cooldowns",
        "--limit",
        "1",
        "--load",
        "--top",
        "1",
        "--budget",
        "3000",
    ]);
    fixture.assert_success(
        &output,
        "select the consumer using its viable inherited provider",
    );
    let json = output.json();
    assert_eq!(json["suggestions"][0]["skill_id"], "consumer", "{json}");
    assert_eq!(
        json["suggestions"][0]["requirements"]["satisfied"], true,
        "{json}"
    );
    let loaded: Vec<_> = json["loaded_skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["skill_id"].as_str().unwrap())
        .collect();
    assert_eq!(loaded, ["child", "consumer"], "{json}");

    let output = fixture.run_ms(&[
        "--robot",
        "load",
        "--auto",
        "--dry-run",
        "--threshold",
        "0",
        "--max-skills",
        "10",
        "--pack",
        "3000",
    ]);
    fixture.assert_success(&output, "preview effective initial automatic eligibility");
    let preview = output.json();
    let ids: Vec<_> = preview["data"]["would_load"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["skill_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2, "{preview}");
    assert!(
        ids.contains(&"child") && ids.contains(&"consumer"),
        "{preview}"
    );

    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("parent")?, 0);
    assert_eq!(db.count_skill_usage("child")?, 1);
    assert_eq!(db.count_skill_usage("consumer")?, 1);
    Ok(())
}

#[test]
fn test_suggestion_requirements_include_providers_beyond_the_first_catalog_page() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = setup_suggest_fixture("suggest_requirement_provider_pagination")?;
    fixture.create_skill("consumer", "---\nid: consumer\nname: Consumer\ndescription: Domain-specific procedure\ntags: [catalog-consumer]\nrequires: [tail-capability]\n---\n\n# Consumer\n\n## Rules\n\nUse the required procedure.\n")?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index consumer");
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    let template = db.get_skill("git-workflow")?.expect("provider template");
    db.with_transaction(|db| {
        for index in 0..250 {
            let mut skill = template.clone();
            skill.id = format!("noise-{index:04}");
            skill.name = format!("Other candidate {index}");
            skill.modified_at = "2099-01-01T00:00:00Z".to_string();
            db.upsert_skill(&skill)?;
        }
        let mut provider = template.clone();
        provider.id = "zz-required-provider".to_string();
        provider.name = "Required Provider".to_string();
        provider.metadata_json =
            r#"{"tags":["separate-domain"],"provides":["tail-capability"]}"#.to_string();
        provider.modified_at = "2000-01-01T00:00:00Z".to_string();
        db.upsert_skill(&provider)
    })?;
    drop(db);
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "catalog-consumer",
        "--no-bandit",
        "--ignore-cooldowns",
        "--limit",
        "1",
    ]);
    fixture.assert_success(&output, "suggest with provider beyond first page");
    let json = output.json();
    let suggestions = json["suggestions"].as_array().unwrap();
    assert_eq!(suggestions.len(), 1, "{json}");
    assert_eq!(suggestions[0]["skill_id"], "consumer", "{json}");
    assert_eq!(suggestions[0]["requirements"]["satisfied"], true, "{json}");
    Ok(())
}

#[test]
fn test_suggest_zero_and_tiny_budgets_do_not_load_or_track_skills() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = setup_suggest_fixture("suggest_tiny_budget")?;
    for budget in ["0", "1"] {
        let output = fixture.run_ms(&[
            "--robot",
            "suggest",
            "--no-bandit",
            "--ignore-cooldowns",
            "--budget",
            budget,
            "--discover",
        ]);
        fixture.assert_success(&output, "suggest with tiny budget");
        let json = output.json();
        assert!(json["suggestions"].as_array().unwrap().is_empty(), "{json}");
        assert!(
            json["discovery_suggestions"].as_array().unwrap().is_empty(),
            "{json}"
        );

        let output = fixture.run_ms(&[
            "--robot",
            "suggest",
            "--no-bandit",
            "--ignore-cooldowns",
            "--load",
            "--budget",
            budget,
        ]);
        fixture.assert_success(&output, "auto-load with tiny budget");
        let json = output.json();
        assert!(
            json.get("loaded_skills").is_none()
                || json["loaded_skills"].as_array().unwrap().is_empty(),
            "Nothing fits, so no skill may be reported loaded: {json}"
        );
    }
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    for id in [
        "rust-error-handling",
        "rust-testing-patterns",
        "git-workflow",
        "debug-techniques",
        "performance-optimization",
    ] {
        assert_eq!(
            db.count_skill_usage(id)?,
            0,
            "Rejected skill {id} was tracked"
        );
    }
    Ok(())
}

#[test]
fn packed_suggestions_match_disclosure_without_consuming_the_recommendation_round() -> Result<()> {
    use ms::storage::sqlite::Database;
    use ms::suggestions::tracking::FeedbackCollector;

    let mut fixture = setup_suggest_fixture("suggest_pack_preview")?;
    fixture.create_skill(
        "packed-task",
        "---\nname: Packed Task\ndescription: Packing fixture\ntags: [pack-preview]\nrequires: [git-workflow]\n---\n\n# Packed Task\n\n## Rules\n\n- Check the prerequisite.\n\n## Pitfalls\n\n- Avoid dropping prerequisites.\n",
    )?;
    let setup = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&setup, "index dependent skill");
    let prior = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "thiserror",
        "--no-bandit",
        "--limit",
        "1",
    ]);
    fixture.assert_success(&prior, "start a real recommendation round");

    let tracking_files = [
        FeedbackCollector::default_path(&fixture.ms_root),
        fixture.ms_root.join("cooldowns.json"),
        fixture.ms_root.join("bandit.json"),
        fixture.ms_root.join("contextual_bandit.json"),
    ];
    let snapshot = || {
        tracking_files
            .iter()
            .map(|path| std::fs::read(path).ok())
            .collect::<Vec<_>>()
    };
    let prior_state = snapshot();
    assert!(prior_state[0].is_some());
    let load = fixture.run_ms(&[
        "--robot",
        "load",
        "packed-task",
        "--no-track",
        "--pack",
        "800",
        "--mode",
        "pitfall-safe",
        "--max-per-group",
        "1",
    ]);
    fixture.assert_success(&load, "compute reference disclosure");
    let disclosed = &load.json()["data"];

    for _ in 0..2 {
        let preview = fixture.run_ms(&[
            "--robot",
            "suggest",
            "--query",
            "packed-task",
            "--no-bandit",
            "--pack",
            "800",
            "--mode",
            "pitfall_safe",
            "--max-per-group",
            "1",
            "--limit",
            "1",
        ]);
        fixture.assert_success(&preview, "preview dependent skill");
        let json = preview.json();
        let item = &json["suggestions"][0];
        assert_eq!(item["skill_id"], "packed-task", "{json}");
        assert_eq!(item["pack_budget"], 800, "{json}");
        assert_eq!(
            item["packed_token_estimate"], disclosed["token_count"],
            "{json}"
        );
        assert_eq!(item["slice_count"], disclosed["slices_included"], "{json}");
        assert_eq!(item["dependencies"], serde_json::json!(["git-workflow"]));
        assert!(json.get("loaded_skills").is_none());
    }

    let tiny = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "pack-preview",
        "--no-bandit",
        "--ignore-cooldowns",
        "--discover",
        "--pack",
        "800",
        "--budget",
        "1",
    ]);
    fixture.assert_success(&tiny, "reject a preview whose prerequisites do not fit");
    let tiny = tiny.json();
    assert!(tiny["suggestions"].as_array().unwrap().is_empty());
    assert!(tiny["discovery_suggestions"].as_array().unwrap().is_empty());
    assert_eq!(
        snapshot(),
        prior_state,
        "previews must preserve the pending round"
    );
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("git-workflow")?, 0);
    assert_eq!(db.count_skill_usage("packed-task")?, 0);
    Ok(())
}

#[test]
fn suggestion_load_reserves_a_slot_for_a_root_that_fits_with_its_dependencies() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = E2EFixture::new("suggest_feasible_limit");
    let output = fixture.init();
    fixture.assert_success(&output, "initialize");
    // The prerequisite's overview alone exceeds the entire load allowance.
    let mut provider = String::from(
        "---\nid: large-provider\nname: Large Provider\ndescription: Extensive documentation\n---\n\n# Provider\n",
    );
    for index in 0..80 {
        provider.push_str(&format!(
            "\n## Procedure number {index}\n\nCheck procedure {index}.\n"
        ));
    }
    fixture.create_skill("large-provider", &provider)?;
    for (id, requires) in [("expensive", "large-provider"), ("affordable", "")] {
        fixture.create_skill(
            id,
            &format!(
                "---\nid: {id}\nname: {id}\ndescription: Test procedure\ntags: [load-choice]\nrequires: [{requires}]\n---\n\n# {id}\n\n## Rules\n\nVerify the result.\n"
            ),
        )?;
    }
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index root choices");
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    db.set_user_preference("expensive", "favorite")?;
    drop(db);
    let mut args = vec![
        "--robot",
        "suggest",
        "--no-bandit",
        "--ignore-cooldowns",
        "--domain",
        "load-choice",
        "--limit",
        "1",
    ];
    let ordinary = fixture.run_ms(&args);
    fixture.assert_success(&ordinary, "show the highest-ranked favorite");
    assert_eq!(ordinary.json()["suggestions"][0]["skill_id"], "expensive");

    args.extend(["--load", "--top", "1", "--budget", "180"]);
    for expected_count in 1..=2 {
        if expected_count == 2 {
            // The explicit pack cap is larger than the shared allowance.
            args.extend(["--pack", "5000"]);
        }
        let output = fixture.run_ms(&args);
        fixture.assert_success(&output, "backfill from below the display limit");
        let json = output.json();
        assert_eq!(json["suggestions"].as_array().unwrap().len(), 1, "{json}");
        assert_eq!(json["suggestions"][0]["skill_id"], "affordable", "{json}");
        let loaded = json["loaded_skills"].as_array().unwrap();
        assert_eq!(loaded.len(), 1, "{json}");
        assert_eq!(loaded[0]["skill_id"], "affordable", "{json}");
        assert!(loaded[0]["usage_id"].is_string(), "{json}");
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        assert_eq!(db.count_skill_usage("affordable")?, expected_count);
        assert_eq!(db.count_skill_usage("expensive")?, 0);
        assert_eq!(db.count_skill_usage("large-provider")?, 0);
    }
    Ok(())
}

#[test]
fn test_suggest_auto_load_includes_prerequisites_in_shared_budget() -> Result<()> {
    use ms::storage::sqlite::Database;

    let mut fixture = setup_suggest_fixture("suggest_dependency_budget")?;
    fixture.create_skill(
        "composed-task",
        "---\nname: Composed Task\ndescription: A task with prerequisites\ntags: [composed]\nrequires: [git-workflow]\n---\n\n# Composed Task\n\n## Rules\n\n- Apply the prerequisite workflow before changing files.\n",
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index dependent skill");

    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "composed",
        "--no-bandit",
        "--ignore-cooldowns",
        "--load",
        "--budget",
        "1000",
    ]);
    fixture.assert_success(&output, "auto-load dependent skill");
    let json = output.json();
    let loaded = json["loaded_skills"].as_array().expect("loaded skills");
    assert_eq!(loaded.len(), 2, "{json}");
    assert_eq!(loaded[0]["skill_id"], "git-workflow", "{json}");
    assert_eq!(loaded[1]["skill_id"], "composed-task", "{json}");
    assert!(
        loaded[0]["content"].as_str().unwrap().contains("## Rules"),
        "The prerequisite overview must accompany the root: {json}"
    );
    let total: u64 = loaded
        .iter()
        .map(|skill| skill["token_count"].as_u64().unwrap())
        .sum();
    assert!(total <= 1000, "{json}");

    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("git-workflow")?, 1);
    assert_eq!(db.count_skill_usage("composed-task")?, 1);
    drop(db);

    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "composed",
        "--no-bandit",
        "--ignore-cooldowns",
        "--load",
        "--budget",
        "1",
    ]);
    fixture.assert_success(&output, "reject dependent skill outside budget");
    let json = output.json();
    assert!(json.get("loaded_skills").is_none(), "{json}");
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    assert_eq!(db.count_skill_usage("git-workflow")?, 1);
    assert_eq!(db.count_skill_usage("composed-task")?, 1);
    Ok(())
}

// =============================================================================
// TEST: Positive feedback recording
// =============================================================================

#[test]
fn test_suggest_feedback_positive() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_feedback_positive")?;

    fixture.log_step("checkpoint:suggest:setup");

    fixture.log_step("Record positive feedback for a skill");
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-error-handling",
        "--positive",
        "--comment",
        "Very helpful for error propagation patterns",
    ]);
    fixture.assert_success(&output, "feedback add positive");

    fixture.log_step("checkpoint:suggest:feedback_record");

    // Verify the feedback was recorded
    let json = output.json();
    let status = json["status"].as_str().unwrap_or("");
    assert_eq!(status, "ok", "Feedback should be recorded successfully");

    // Verify feedback appears in list
    fixture.log_step("List feedback for the skill");
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "list",
        "--skill",
        "rust-error-handling",
    ]);
    fixture.assert_success(&output, "feedback list");

    let json = output.json();
    let records = json
        .get("records")
        .or_else(|| json.get("feedback"))
        .and_then(|v| v.as_array());

    if let Some(items) = records {
        assert!(
            !items.is_empty(),
            "Should have at least one feedback record"
        );
        println!("[VERIFY] Found {} feedback records", items.len());
    }

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_feedback_positive_done");

    Ok(())
}

// =============================================================================
// TEST: Negative feedback recording
// =============================================================================

#[test]
fn test_suggest_feedback_negative() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_feedback_negative")?;

    fixture.log_step("checkpoint:suggest:setup");

    fixture.log_step("Record negative feedback with rating");
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "git-workflow",
        "--negative",
        "--rating",
        "2",
        "--comment",
        "Too generic for our workflow",
    ]);
    fixture.assert_success(&output, "feedback add negative");

    fixture.log_step("checkpoint:suggest:feedback_record");

    let json = output.json();
    let status = json["status"].as_str().unwrap_or("");
    assert_eq!(status, "ok", "Negative feedback should be recorded");

    // Verify feedback appears in list
    fixture.log_step("Verify feedback in list");
    let output = fixture.run_ms(&["--robot", "feedback", "list", "--skill", "git-workflow"]);
    fixture.assert_success(&output, "feedback list");

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_feedback_negative_done");

    Ok(())
}

// =============================================================================
// TEST: Bandit learning updates from feedback
// =============================================================================

#[test]
fn test_suggest_bandit_learning() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_bandit_learning")?;

    fixture.log_step("checkpoint:suggest:setup");

    // First, reset the bandit to a clean state
    fixture.log_step("Reset bandit state");
    let output = fixture.run_ms(&["--robot", "bandit", "reset"]);
    fixture.assert_success(&output, "bandit reset");

    let json = output.json();
    assert_eq!(
        json["status"].as_str().unwrap_or(""),
        "ok",
        "Bandit reset should succeed"
    );

    // Get initial bandit stats
    fixture.log_step("Get initial bandit stats");
    let output = fixture.run_ms(&["--robot", "bandit", "stats"]);
    fixture.assert_success(&output, "bandit stats initial");

    let initial_stats = output.json();
    let initial_selections = initial_stats["total_selections"].as_u64().unwrap_or(999);
    println!("[VERIFY] Initial total_selections: {}", initial_selections);

    // Record positive feedback to update bandit
    fixture.log_step("Record feedback to trigger bandit learning");
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-error-handling",
        "--positive",
        "--rating",
        "5",
    ]);
    fixture.assert_success(&output, "feedback add for bandit");

    fixture.log_step("checkpoint:suggest:feedback_record");

    // Check bandit stats after feedback
    fixture.log_step("checkpoint:suggest:verify_weights");
    let output = fixture.run_ms(&["--robot", "bandit", "stats"]);
    fixture.assert_success(&output, "bandit stats after feedback");

    let after_stats = output.json();
    println!(
        "[VERIFY] After-feedback stats: {}",
        serde_json::to_string_pretty(&after_stats).unwrap_or_default()
    );

    // The bandit should still be functional after feedback
    assert_eq!(
        after_stats["status"].as_str().unwrap_or(""),
        "ok",
        "Bandit stats should be ok after feedback"
    );

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_bandit_learning_done");

    Ok(())
}

// =============================================================================
// TEST: Bandit stats command
// =============================================================================

#[test]
fn test_suggest_bandit_stats() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_bandit_stats")?;

    fixture.log_step("checkpoint:suggest:setup");

    // Reset first for clean state
    fixture.log_step("Reset bandit for clean stats");
    let output = fixture.run_ms(&["--robot", "bandit", "reset"]);
    fixture.assert_success(&output, "bandit reset");

    // Check stats
    fixture.log_step("Get bandit stats");
    let output = fixture.run_ms(&["--robot", "bandit", "stats"]);
    fixture.assert_success(&output, "bandit stats");

    let json = output.json();

    // Verify stats structure
    assert_eq!(
        json["status"].as_str().unwrap_or(""),
        "ok",
        "Stats status should be ok"
    );
    assert!(
        json.get("total_selections").is_some(),
        "Stats should include total_selections"
    );
    assert!(json.get("config").is_some(), "Stats should include config");
    assert!(
        json.get("weights").is_some(),
        "Stats should include weights"
    );
    assert!(json.get("arms").is_some(), "Stats should include arms");

    // Verify config fields
    let config = &json["config"];
    assert!(
        config.get("exploration_factor").is_some(),
        "Config should include exploration_factor"
    );
    assert!(
        config.get("observation_decay").is_some(),
        "Config should include observation_decay"
    );

    // Log the arms
    if let Some(arms) = json["arms"].as_array() {
        println!("[VERIFY] Bandit has {} arms", arms.len());
        for arm in arms {
            let signal = arm["signal"].as_str().unwrap_or("unknown");
            let prob = arm["estimated_prob"].as_f64().unwrap_or(0.0);
            println!("[VERIFY] Arm: {} prob={:.3}", signal, prob);
        }
    }

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_bandit_stats_done");

    Ok(())
}

// =============================================================================
// TEST: Bandit reset clears learning
// =============================================================================

#[test]
fn test_suggest_bandit_reset() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_bandit_reset")?;

    fixture.log_step("checkpoint:suggest:setup");

    // Record some feedback first
    fixture.log_step("Record feedback before reset");
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-error-handling",
        "--positive",
        "--rating",
        "5",
    ]);
    fixture.assert_success(&output, "pre-reset feedback");

    // Reset the bandit
    fixture.log_step("Reset bandit state");
    let output = fixture.run_ms(&["--robot", "bandit", "reset"]);
    fixture.assert_success(&output, "bandit reset");

    let json = output.json();
    assert_eq!(
        json["status"].as_str().unwrap_or(""),
        "ok",
        "Reset should succeed"
    );
    assert_eq!(
        json["reset"].as_bool().unwrap_or(false),
        true,
        "Reset flag should be true"
    );

    // Verify stats are fresh after reset
    fixture.log_step("checkpoint:suggest:verify_weights");
    let output = fixture.run_ms(&["--robot", "bandit", "stats"]);
    fixture.assert_success(&output, "bandit stats after reset");

    let json = output.json();
    let total = json["total_selections"].as_u64().unwrap_or(999);
    assert_eq!(total, 0, "Total selections should be 0 after reset");

    println!(
        "[VERIFY] Bandit successfully reset, total_selections={}",
        total
    );

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_bandit_reset_done");

    Ok(())
}

// =============================================================================
// TEST: Bandit state persistence across runs
// =============================================================================

#[test]
fn test_suggest_bandit_persistence() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_bandit_persistence")?;

    fixture.log_step("checkpoint:suggest:setup");

    // Reset for clean state
    fixture.log_step("Reset bandit");
    let output = fixture.run_ms(&["--robot", "bandit", "reset"]);
    fixture.assert_success(&output, "bandit reset");

    // Run suggest which will create/update bandit state
    fixture.log_step("Run suggest (first invocation)");
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--ignore-cooldowns",
        "--reset-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest first run");

    // Record feedback to modify the state
    fixture.log_step("Record feedback");
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-testing-patterns",
        "--positive",
        "--rating",
        "4",
    ]);
    fixture.assert_success(&output, "feedback add for persistence");

    // Check stats at this point
    fixture.log_step("Get bandit stats after activity");
    let output = fixture.run_ms(&["--robot", "bandit", "stats"]);
    fixture.assert_success(&output, "bandit stats mid-test");
    let mid_stats = output.json();

    // Run suggest again - bandit state should persist
    fixture.log_step("Run suggest (second invocation)");
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--ignore-cooldowns",
        "--reset-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest second run");

    // Stats should show the bandit state is still intact
    fixture.log_step("Verify bandit state persisted");
    let output = fixture.run_ms(&["--robot", "bandit", "stats"]);
    fixture.assert_success(&output, "bandit stats final");
    let final_stats = output.json();

    // State should still be valid (not reset)
    assert_eq!(
        final_stats["status"].as_str().unwrap_or(""),
        "ok",
        "Bandit state should persist"
    );

    println!(
        "[VERIFY] Mid-test total_selections: {}",
        mid_stats["total_selections"]
    );
    println!(
        "[VERIFY] Final total_selections: {}",
        final_stats["total_selections"]
    );

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_bandit_persistence_done");

    Ok(())
}

// =============================================================================
// TEST: Suggestions with explain mode
// =============================================================================

#[test]
fn test_suggest_explain_mode() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_explain_mode")?;

    fixture.log_step("checkpoint:suggest:setup");

    fixture.log_step("Run suggest with --explain flag");
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--explain",
        "--ignore-cooldowns",
        "--reset-bandit",
        "--reset-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest with explain");

    fixture.log_step("checkpoint:suggest:post_suggest");

    let json = output.json();
    let suggestions = json
        .get("suggestions")
        .or_else(|| json.get("items"))
        .and_then(|v| v.as_array());

    if let Some(items) = suggestions {
        println!("[VERIFY] Explain mode returned {} suggestions", items.len());

        // In explain mode, suggestions should have breakdown data
        for (i, item) in items.iter().enumerate() {
            let id = item
                .get("skill_id")
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let has_breakdown = item.get("breakdown").is_some()
                || item.get("score_breakdown").is_some()
                || item.get("percentage_breakdown").is_some();
            println!(
                "[VERIFY] Suggestion {}: id={}, has_breakdown={}",
                i, id, has_breakdown
            );
        }
    }

    fixture.log_step("checkpoint:suggest:teardown");
    fixture.checkpoint("suggest_explain_done");

    Ok(())
}

#[test]
fn test_feedback_preserves_corrupt_models_without_acknowledging_learning() -> Result<()> {
    let mut fixture = setup_suggest_fixture("feedback_preserves_corrupt_model")?;
    let path = fixture.ms_root.join("bandit.json");
    std::fs::write(&path, b"incomplete state")?;

    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-error-handling",
        "--positive",
    ]);
    assert!(
        !output.success,
        "feedback must not acknowledge an unlearned observation"
    );
    assert_eq!(std::fs::read(&path)?, b"incomplete state");
    assert!(!fixture.ms_root.join("pending-feedback.json").exists());

    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "list",
        "--skill",
        "rust-error-handling",
    ]);
    fixture.assert_success(&output, "feedback list after failed preparation");
    assert!(output.json()["records"].as_array().unwrap().is_empty());
    Ok(())
}

#[test]
fn test_concurrent_feedback_preserves_every_observation() -> Result<()> {
    let mut fixture = setup_suggest_fixture("feedback_concurrent_observations")?;
    let mut processes = Vec::new();
    for _ in 0..4 {
        processes.push(
            std::process::Command::new(env!("CARGO_BIN_EXE_ms"))
                .args([
                    "--robot",
                    "feedback",
                    "add",
                    "rust-error-handling",
                    "--positive",
                ])
                .env("HOME", &fixture.root)
                .env("MS_ROOT", &fixture.ms_root)
                .env("MS_CONFIG", &fixture.config_path)
                .current_dir(&fixture.root)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()?,
        );
    }
    for process in processes {
        let output = process.wait_with_output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(
        fixture.ms_root.join("contextual_bandit.json"),
    )?)?;
    assert_eq!(state["total_updates"], 4);
    assert_eq!(state["arms"]["rust-error-handling"]["pulls"], 4);
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "list",
        "--skill",
        "rust-error-handling",
    ]);
    fixture.assert_success(&output, "feedback list after concurrent writes");
    assert_eq!(output.json()["records"].as_array().unwrap().len(), 4);
    let pending: serde_json::Value = serde_json::from_slice(&std::fs::read(
        fixture.ms_root.join("pending-feedback.json"),
    )?)?;
    assert!(pending.is_null());
    Ok(())
}

#[test]
fn test_feedback_learns_the_original_recommendation_context() -> Result<()> {
    use ms::suggestions::bandit::{ContextKey, SignalBandit, SignalType};
    use ms::suggestions::tracking::FeedbackCollector;

    let mut fixture = setup_suggest_fixture("feedback_original_context")?;
    std::fs::write(
        fixture.root.join("pyproject.toml"),
        "[project]\nname = 'feedback'\n",
    )?;
    let rust_project = fixture.root.join("rust-project");
    std::fs::create_dir_all(&rust_project)?;
    std::fs::write(
        rust_project.join("Cargo.toml"),
        "[package]\nname = 'recommendation'\nversion = '0.1.0'\n",
    )?;

    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--cwd",
        rust_project.to_str().unwrap(),
        "--domain",
        "thiserror",
        "--limit",
        "1",
        "--ignore-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest in Rust project");
    let tracking_path = FeedbackCollector::default_path(&fixture.ms_root);
    let tracking = FeedbackCollector::load_checked(&tracking_path)?;
    assert_eq!(
        tracking
            .context_for_skill("rust-error-handling")
            .unwrap()
            .features
            .project_type[0],
        1.0,
    );
    let attributed = tracking
        .signal_attribution_for_skill("rust-error-handling")
        .expect("weighted recommendation must preserve its per-skill scoring evidence");
    let project_key = attributed.context.project_key.as_deref().unwrap();
    assert_eq!(project_key.len(), 64);
    assert_eq!(
        tracking
            .context_for_skill("rust-error-handling")
            .unwrap()
            .features
            .project_key
            .as_deref(),
        Some(project_key),
    );
    assert!(attributed.contributions[&SignalType::ProjectMatch] > 0.0);
    assert!(
        !attributed
            .contributions
            .contains_key(&SignalType::Embedding)
    );

    // This command runs in the Python project, but evaluates the Rust suggestion.
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-error-handling",
        "--positive",
    ]);
    fixture.assert_success(&output, "feedback from another project");
    assert!(
        !output.stderr.contains("Failed to update bandit"),
        "{}",
        output.stderr
    );
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(
        fixture.ms_root.join("contextual_bandit.json"),
    )?)?;
    let arm = &state["arms"]["rust-error-handling"];
    assert_eq!(arm["pulls"], 1);
    assert!(arm["feature_weights"][0].as_f64().unwrap() > 0.0);
    assert_eq!(arm["feature_weights"][2], 0.0);
    assert_eq!(arm["project_rewards"].as_object().unwrap().len(), 1);
    assert_eq!(arm["project_rewards"][project_key]["reward_sum"], 1.0);

    let signals = SignalBandit::load(&fixture.ms_root.join("bandit.json"))?;
    let signal_state = serde_json::to_value(&signals)?;
    let projects = signal_state["project_rewards"].as_object().unwrap();
    assert_eq!(projects.len(), 1);
    assert!(
        projects[project_key]["project_match"]["reward_sum"]
            .as_f64()
            .unwrap()
            > 0.0
    );
    assert!(
        signals
            .context_modifiers
            .contains_key(&ContextKey::TechStack("rust".to_string()))
    );
    assert!(
        !signals
            .context_modifiers
            .contains_key(&ContextKey::TechStack("python".to_string()))
    );
    assert!(signals.arms[&SignalType::ProjectMatch].successes > 0.0);
    for signal in [
        SignalType::Bm25,
        SignalType::Embedding,
        SignalType::Freshness,
    ] {
        assert_eq!(signals.arms[&signal].observations(), 0.0);
    }
    assert!((signals.arms.values().map(|arm| arm.successes).sum::<f64>() - 1.0).abs() < 1e-6);
    let tracking = FeedbackCollector::load_checked(&tracking_path)?;
    assert!(tracking.suggestions.pending_suggestions().is_empty());
    Ok(())
}

#[test]
fn test_feedback_without_signal_weighting_does_not_train_signal_arms() -> Result<()> {
    use ms::suggestions::bandit::{ContextualBandit, SignalBandit};
    use ms::suggestions::tracking::FeedbackCollector;

    let mut fixture = setup_suggest_fixture("feedback_without_signal_weighting")?;
    std::fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = 'recommendation'\nversion = '0.1.0'\n",
    )?;
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "thiserror",
        "--limit",
        "1",
        "--no-bandit",
        "--ignore-cooldowns",
    ]);
    fixture.assert_success(&output, "suggest with signal weighting disabled");
    let tracking =
        FeedbackCollector::load_checked(&FeedbackCollector::default_path(&fixture.ms_root))?;
    assert!(tracking.context_for_skill("rust-error-handling").is_some());
    assert!(
        tracking
            .signal_attribution_for_skill("rust-error-handling")
            .is_none()
    );

    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-error-handling",
        "--negative",
    ]);
    fixture.assert_success(
        &output,
        "learn skill feedback without fabricating signal exposure",
    );
    let signals = SignalBandit::load(&fixture.ms_root.join("bandit.json"))?;
    assert!(signals.arms.values().all(|arm| arm.observations() == 0.0));
    assert!(signals.context_modifiers.is_empty());
    assert_eq!(
        ContextualBandit::load(&fixture.ms_root.join("contextual_bandit.json"))?
            .stats()
            .total_pulls,
        1,
    );
    Ok(())
}

#[test]
fn test_outcome_is_one_observation_and_preserves_other_active_skills() -> Result<()> {
    use ms::suggestions::tracking::FeedbackCollector;

    let mut fixture = setup_suggest_fixture("outcome_scoped_feedback")?;
    std::fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = 'loaded-project'\nversion = '0.1.0'\n",
    )?;
    for skill in ["rust-error-handling", "git-workflow"] {
        let output = fixture.run_ms(&["--robot", "load", skill, "--level", "full"]);
        fixture.assert_success(&output, "load active skill");
    }
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "debugging",
        "--limit",
        "1",
        "--no-bandit",
        "--ignore-cooldowns",
    ]);
    fixture.assert_success(&output, "show another pending suggestion");

    let feedback_project = fixture.root.join("python-project");
    std::fs::create_dir_all(&feedback_project)?;
    std::fs::write(
        feedback_project.join("pyproject.toml"),
        "[project]\nname = 'other'\n",
    )?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ms"))
        .args(["--robot", "outcome", "rust-error-handling", "--success"])
        .env("HOME", &fixture.root)
        .env("MS_ROOT", &fixture.ms_root)
        .env("MS_CONFIG", &fixture.config_path)
        .current_dir(&feedback_project)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("Failed to update bandit"));
    let response: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(response["contextual_reward"], 1.0);
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(
        fixture.ms_root.join("contextual_bandit.json"),
    )?)?;
    assert_eq!(state["total_updates"], 1);
    let arm = &state["arms"]["rust-error-handling"];
    assert_eq!(arm["pulls"], 1);
    assert_eq!(arm["total_reward"], 1.0);
    assert!(arm["feature_weights"][0].as_f64().unwrap() > 0.0);
    assert_eq!(arm["feature_weights"][2], 0.0);

    let tracking_path = FeedbackCollector::default_path(&fixture.ms_root);
    let mut tracking = FeedbackCollector::load_checked(&tracking_path)?;
    assert!(!tracking.session.is_skill_loaded("rust-error-handling"));
    assert!(tracking.session.is_skill_loaded("git-workflow"));
    assert_eq!(tracking.suggestions.pending_suggestions().len(), 1);
    assert_eq!(
        tracking.suggestions.pending_suggestions()[0].skill_id,
        "debug-techniques"
    );
    let remaining = tracking.end_session();
    assert_eq!(remaining.len(), 2);
    assert!(remaining.iter().all(|(id, _)| id != "rust-error-handling"));
    Ok(())
}

#[test]
fn test_ignored_recommendations_keep_their_original_context() -> Result<()> {
    let mut fixture = setup_suggest_fixture("ignored_original_context")?;
    std::fs::write(
        fixture.root.join("pyproject.toml"),
        "[project]\nname = 'next'\n",
    )?;
    let rust_project = fixture.root.join("rust-project");
    std::fs::create_dir_all(&rust_project)?;
    std::fs::write(
        rust_project.join("Cargo.toml"),
        "[package]\nname = 'previous'\nversion = '0.1.0'\n",
    )?;
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--cwd",
        rust_project.to_str().unwrap(),
        "--domain",
        "thiserror",
        "--limit",
        "1",
        "--no-bandit",
        "--ignore-cooldowns",
    ]);
    fixture.assert_success(&output, "initial Rust suggestion");
    let output = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--domain",
        "debugging",
        "--limit",
        "1",
        "--ignore-cooldowns",
    ]);
    fixture.assert_success(&output, "next Python suggestion");
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(
        fixture.ms_root.join("contextual_bandit.json"),
    )?)?;
    let ignored_arm = &state["arms"]["rust-error-handling"];
    assert_eq!(ignored_arm["pulls"], 1);
    assert!(ignored_arm["feature_weights"][0].as_f64().unwrap() < 0.0);
    assert_eq!(ignored_arm["feature_weights"][2], 0.0);
    assert_eq!(state["arms"]["debug-techniques"]["pulls"], 0);
    Ok(())
}

#[test]
fn test_untracked_feedback_does_not_invent_current_project_attribution() -> Result<()> {
    use ms::suggestions::bandit::SignalBandit;

    let mut fixture = setup_suggest_fixture("feedback_unknown_context")?;
    std::fs::write(
        fixture.root.join("Cargo.toml"),
        "[package]\nname = 'unrelated'\nversion = '0.1.0'\n",
    )?;
    let output = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        "rust-error-handling",
        "--negative",
    ]);
    fixture.assert_success(&output, "feedback without a tracked load or suggestion");
    assert!(
        !output.stderr.contains("Failed to update bandit"),
        "{}",
        output.stderr
    );
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(
        fixture.ms_root.join("contextual_bandit.json"),
    )?)?;
    let arm = &state["arms"]["rust-error-handling"];
    assert_eq!(arm["pulls"], 1);
    assert_eq!(arm["total_reward"], 0.0);
    for weight in &arm["feature_weights"].as_array().unwrap()[..18] {
        assert_eq!(weight, &serde_json::json!(0.0));
    }
    let signals = SignalBandit::load(&fixture.ms_root.join("bandit.json"))?;
    assert!(signals.context_modifiers.is_empty());
    assert!(signals.arms.values().all(|arm| arm.observations() == 0.0));
    Ok(())
}

#[test]
fn test_manual_loads_drive_personalization_and_filtered_history() -> Result<()> {
    let mut fixture = setup_suggest_fixture("manual_load_personalization")?;
    let config = fixture.run_ms(&["--robot", "config", "auto_load.bandit_blend", "0"]);
    fixture.assert_success(&config, "use deterministic context and history scoring");
    let suggest_args = [
        "--robot",
        "suggest",
        "--personal",
        "--no-bandit",
        "--ignore-cooldowns",
        "--limit",
        "10",
    ];
    let before = fixture.run_ms(&suggest_args);
    fixture.assert_success(&before, "suggest before any loads");
    let confidence = |json: &serde_json::Value, id: &str| -> f64 {
        json["suggestions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["skill_id"] == id)
            .unwrap()["confidence"]
            .as_f64()
            .unwrap()
    };
    let before_score = confidence(&before.json(), "git-workflow");

    for id in ["git-workflow", "git-workflow", "debug-techniques"] {
        let loaded = fixture.run_ms(&["--robot", "load", id]);
        fixture.assert_success(&loaded, "manual disclosure contributes to personal history");
    }
    let after = fixture.run_ms(&suggest_args);
    fixture.assert_success(&after, "suggest with real manual usage");
    assert!(confidence(&after.json(), "git-workflow") > before_score + 0.3);

    let history = fixture.run_ms(&[
        "--robot",
        "recommend",
        "history",
        "--skill",
        "debug",
        "--limit",
        "1",
    ]);
    fixture.assert_success(&history, "filter history before applying the limit");
    let history = history.json();
    assert_eq!(history["total_loads"], 3);
    assert_eq!(history["records"].as_array().unwrap().len(), 1);
    assert_eq!(history["records"][0]["skill_id"], "debug-techniques");
    assert_eq!(history["records"][0]["load_count"], 1);
    assert!(history["records"][0]["last_load"].is_string());

    for flag in ["--no-track", "--dry-run"] {
        let loaded = fixture.run_ms(&["--robot", "load", "git-workflow", flag]);
        fixture.assert_success(&loaded, "explicit untracked disclosure");
    }
    let missing = fixture.run_ms(&["--robot", "load", "not-an-indexed-skill"]);
    assert!(!missing.success);
    let stats = fixture.run_ms(&["--robot", "recommend", "stats"]);
    fixture.assert_success(&stats, "inspect actual usage after skipped recording");
    let stats = stats.json();
    assert_eq!(stats["user_history"]["total_loads"], 3);
    assert_eq!(stats["user_history"]["unique_skills"], 2);
    assert_eq!(stats["user_history"]["days_since_last_use"], 0);
    assert_eq!(
        stats["user_history"]["path"],
        fixture.ms_root.join("ms.db").to_str().unwrap()
    );
    Ok(())
}

#[test]
fn test_suggestion_loads_populate_the_same_usage_history() -> Result<()> {
    let mut fixture = setup_suggest_fixture("suggest_load_personal_history")?;
    let loaded = fixture.run_ms(&[
        "--robot",
        "suggest",
        "--load",
        "--top",
        "2",
        "--budget",
        "5000",
        "--no-bandit",
        "--ignore-cooldowns",
    ]);
    fixture.assert_success(&loaded, "load recommendations");
    let loaded = loaded.json();
    let loaded_skills = loaded["loaded_skills"].as_array().unwrap();
    assert_eq!(loaded_skills.len(), 2);

    let history = fixture.run_ms(&["--robot", "recommend", "history"]);
    fixture.assert_success(&history, "query history after suggested disclosures");
    let history = history.json();
    assert_eq!(history["total_loads"], 2);
    let records = history["records"].as_array().unwrap();
    assert_eq!(records.len(), 2);
    for skill in loaded_skills {
        let record = records
            .iter()
            .find(|record| record["skill_id"] == skill["skill_id"])
            .expect("every emitted skill must contribute one usage event");
        assert_eq!(record["load_count"], 1);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn test_recommendation_history_and_tuning_do_not_leak_between_stores() -> Result<()> {
    use ms::suggestions::bandit::{ContextualBandit, UserHistory};

    let mut first = setup_suggest_fixture("history_store_first")?;
    let mut second = setup_suggest_fixture("history_store_second")?;
    let shared_data = first.root.join("shared-data");
    let history_path = shared_data.join("ms/user_history.json");
    let legacy_bandit_path = shared_data.join("ms/contextual_bandit.json");
    let mut unrelated_history = UserHistory::default();
    unrelated_history.record_skill_load("other-store-skill");
    unrelated_history.save(&history_path)?;
    ContextualBandit::with_feature_dim(ms::suggestions::bandit::features::FEATURE_DIM)
        .save(&legacy_bandit_path)?;
    let old_history = std::fs::read(&history_path)?;
    let old_bandit = std::fs::read(&legacy_bandit_path)?;
    let env = [("XDG_DATA_HOME", shared_data.to_str().unwrap())];

    let loaded = first.run_ms_with_env(&["--robot", "load", "git-workflow"], &env);
    first.assert_success(&loaded, "record usage in the first store");
    let history = first.run_ms_with_env(&["--robot", "recommend", "history"], &env);
    first.assert_success(&history, "first store history");
    assert_eq!(history.json()["total_loads"], 1);
    assert_eq!(history.json()["records"][0]["skill_id"], "git-workflow");

    let history = second.run_ms_with_env(&["--robot", "recommend", "history"], &env);
    second.assert_success(&history, "second store remains unused");
    assert_eq!(history.json()["total_loads"], 0);
    assert!(history.json()["records"].as_array().unwrap().is_empty());
    let tuned = second.run_ms_with_env(
        &["--robot", "recommend", "tune", "--exploration", "0.2"],
        &env,
    );
    second.assert_success(&tuned, "tune the selected store's own model");
    assert!(second.ms_root.join("contextual_bandit.json").is_file());
    assert_eq!(std::fs::read(&history_path)?, old_history);
    assert_eq!(std::fs::read(&legacy_bandit_path)?, old_bandit);
    Ok(())
}

#[test]
fn test_effectiveness_reports_receipts_legacy_loads_and_actual_ratings() -> Result<()> {
    use ms::storage::Database;

    let mut fixture = setup_suggest_fixture("feedback_effectiveness")?;
    let skill = "rust-error-handling";
    let empty = fixture.run_ms(&["--robot", "feedback", "effectiveness", skill]);
    fixture.assert_success(&empty, "report without tracked uses");
    let empty = empty.json();
    assert!(empty["report"]["outcomes"]["success_rate"].is_null());
    assert!(empty["report"]["outcomes"]["outcome_coverage"].is_null());
    assert!(empty["report"]["feedback"]["average_rating"].is_null());

    // Standalone outcome events and feedback for other skills must not inflate
    // the tracked load count. Legacy loads need no receipt or project.
    let orphan = fixture.run_ms(&["--robot", "outcome", skill, "--success"]);
    fixture.assert_success(&orphan, "record an outcome without a tracked load");
    {
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        db.record_skill_usage(skill, None, 1, None, None, None)?;
        db.record_skill_usage("git-workflow", Some("other"), 2, None, None, None)?;
        db.record_skill_feedback(skill, "negative", None, Some("missed a step"))?;
        db.record_skill_feedback("git-workflow", "rating", Some(5), None)?;
    }

    let mut receipts = Vec::new();
    for session in ["earlier", "later"] {
        let load = fixture.run_ms(&["--robot", "load", skill, "--session", session]);
        fixture.assert_success(&load, "load in a named session");
        receipts.push(
            load.json()["data"]["usage_id"]
                .as_str()
                .expect("load receipt")
                .to_owned(),
        );
    }
    let history = fixture.run_ms(&["--robot", "feedback", "effectiveness", skill]);
    fixture.assert_success(&history, "select an earlier receipt from the report");
    let history = history.json();
    let uses = history["report"]["recent_uses"].as_array().unwrap();
    assert_eq!(uses.len(), 3);
    assert_eq!(uses[0]["usage_id"], receipts[1]);
    assert_eq!(uses[0]["session_id"], "later");
    assert_eq!(uses[1]["usage_id"], receipts[0]);
    assert_eq!(uses[1]["session_id"], "earlier");
    assert!(uses[2]["usage_id"].is_null());
    assert!(uses[2]["session_id"].is_null());

    let earlier = uses[1]["usage_id"].as_str().unwrap();
    for (receipt, outcome) in [(earlier, "--success"), (receipts[1].as_str(), "--failure")] {
        let settled = fixture.run_ms(&["--robot", "outcome", skill, "--usage", receipt, outcome]);
        fixture.assert_success(&settled, "record an outcome against its exact receipt");
    }
    let positive = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        skill,
        "--usage",
        earlier,
        "--positive",
        "--rating",
        "2",
    ]);
    fixture.assert_success(&positive, "positive feedback with a numeric rating");
    let rating = fixture.run_ms(&[
        "--robot",
        "feedback",
        "add",
        skill,
        "--usage",
        &receipts[1],
        "--rating",
        "4",
    ]);
    fixture.assert_success(&rating, "rating with no declared polarity");

    let page = fixture.run_ms(&[
        "--robot",
        "feedback",
        "effectiveness",
        skill,
        "--limit",
        "1",
        "--offset",
        "2",
    ]);
    fixture.assert_success(&page, "page through loads without changing totals");
    let report = &page.json()["report"];
    assert_eq!(report["outcomes"]["tracked_uses"], 3);
    assert_eq!(report["outcomes"]["unknown"], 1);
    assert_eq!(report["outcomes"]["successful"], 1);
    assert_eq!(report["outcomes"]["failed"], 1);
    assert_eq!(report["outcomes"]["success_rate"], 0.5);
    assert!((report["outcomes"]["outcome_coverage"].as_f64().unwrap() - 2.0 / 3.0).abs() < 1e-9);
    assert_eq!(
        report["feedback"],
        serde_json::json!({"records": 3, "positive": 1, "negative": 1, "rated": 2, "average_rating": 3.0})
    );
    assert_eq!(report["projects"].as_array().unwrap().len(), 2);
    assert!(report["projects"][0]["project_path"].is_null());
    assert_eq!(report["projects"][0]["unknown"], 1);
    assert_eq!(report["projects"][1]["successful"], 1);
    assert_eq!(report["projects"][1]["failed"], 1);
    assert_eq!(report["recent_uses"].as_array().unwrap().len(), 1);
    assert_eq!(report["recent_uses"][0]["outcome"], "unknown");
    assert_eq!(report["recent_uses"][0]["disclosure_level"], 1);
    Ok(())
}
