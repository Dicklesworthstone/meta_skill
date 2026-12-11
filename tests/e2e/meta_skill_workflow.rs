//! Meta-skill loads attribute usage and learning to the content actually disclosed.

use std::collections::BTreeMap;
use std::fs;

use super::fixture::{CommandOutput, E2EFixture};
use ms::core::{BlockType, SkillBlock, SkillSection, SkillSpec};
use ms::error::Result;
use ms::meta_skills::{
    MetaDisclosureLevel, MetaSkillDoc, MetaSkillHeader, MetaSkillSliceRef, PinStrategy,
    SliceCondition,
};
use ms::suggestions::bandit::{ContextualBandit, SignalBandit, SkillFeedback};
use ms::suggestions::cooldown::SuggestionCooldownCache;
use ms::suggestions::tracking::FeedbackCollector;
use serde_json::Value;

const KIT: &str = "tracking-kit";
const SOURCES: [&str; 4] = [
    "tracked-alpha",
    "tracked-beta",
    "inactive-source",
    "oversized-source",
];
const LEARNING_FILES: [&str; 5] = [
    "contextual_bandit.json",
    "bandit.json",
    "suggestion_tracking.json",
    "cooldowns.json",
    "pending-feedback.json",
];

#[derive(Clone, Copy, Debug)]
enum LoadEntry {
    Load,
    MetaLoad,
}

impl LoadEntry {
    fn run(self, fixture: &mut E2EFixture, budget: &str, no_track: bool) -> CommandOutput {
        self.run_with_options(fixture, budget, no_track, &[])
    }

    fn run_with_options(
        self,
        fixture: &mut E2EFixture,
        budget: &str,
        no_track: bool,
        options: &[&str],
    ) -> CommandOutput {
        let mut args = match self {
            Self::Load => vec!["--robot", "load", KIT, "--pack", budget],
            Self::MetaLoad => vec!["--robot", "meta", "load", KIT, "--budget", budget],
        };
        args.extend_from_slice(options);
        if no_track {
            args.push("--no-track");
        }
        fixture.run_ms(&args)
    }

    fn data(self, output: &Value) -> &Value {
        match self {
            Self::Load => &output["data"],
            Self::MetaLoad => output,
        }
    }
}

fn source_spec(id: &str, blocks: &[(&str, &str)]) -> SkillSpec {
    let mut spec = SkillSpec::new(id, id);
    spec.metadata.description = format!("Canonical tracking source {id}");
    spec.metadata.version = "1.0.0".into();
    spec.sections.push(SkillSection {
        id: "rules".into(),
        title: "Rules".into(),
        blocks: blocks
            .iter()
            .map(|(id, content)| SkillBlock {
                id: (*id).into(),
                block_type: BlockType::Rule,
                content: (*content).into(),
            })
            .collect(),
    });
    spec
}

fn source_ref(skill_id: &str, ids: &[&str], required: bool) -> MetaSkillSliceRef {
    MetaSkillSliceRef {
        skill_id: skill_id.into(),
        slice_ids: ids.iter().map(|id| (*id).into()).collect(),
        level: Some(MetaDisclosureLevel::Deep),
        priority: if required { 10 } else { 1 },
        required,
        conditions: vec![],
    }
}

fn inactive_ref() -> MetaSkillSliceRef {
    let mut reference = source_ref("inactive-source", &["inactive-rule"], false);
    reference.conditions.push(SliceCondition::FileExists {
        value: "never-enabled.flag".into(),
    });
    reference
}

fn write_meta(fixture: &E2EFixture, slices: Vec<MetaSkillSliceRef>) -> Result<()> {
    let definition = MetaSkillDoc {
        meta_skill: MetaSkillHeader {
            id: KIT.into(),
            name: "Tracking Kit".into(),
            description: "Attribute only the source guidance actually loaded".into(),
            pin_strategy: PinStrategy::LocalInstalled,
            metadata: Default::default(),
            min_context_tokens: 0,
            recommended_context_tokens: 200,
        },
        slices,
    };
    let directory = fixture.ms_root.join("meta-skills");
    fs::create_dir_all(&directory)?;
    fs::write(
        directory.join(format!("{KIT}.toml")),
        toml::to_string_pretty(&definition).expect("serialize tracking kit"),
    )?;
    Ok(())
}

fn setup_tracking_fixture(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    let oversized = "OMITTED_OVERSIZED_GUIDANCE ".repeat(400);
    let specs = [
        source_spec(
            "tracked-alpha",
            &[
                ("alpha-one", "ALPHA_FIRST_GUIDANCE"),
                ("alpha-two", "ALPHA_SECOND_GUIDANCE"),
            ],
        ),
        source_spec("tracked-beta", &[("beta-one", "BETA_GUIDANCE")]),
        source_spec(
            "inactive-source",
            &[("inactive-rule", "OMITTED_INACTIVE_GUIDANCE")],
        ),
        source_spec("oversized-source", &[("appendix", &oversized)]),
    ];
    for spec in &specs {
        fixture.create_skill(
            &spec.metadata.id,
            &ms::core::spec_lens::compile_markdown(spec),
        )?;
        fs::write(
            fixture.skills_dirs["project"]
                .join(&spec.metadata.id)
                .join("skill.spec.json"),
            serde_json::to_string_pretty(spec)?,
        )?;
    }
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index canonical tracking sources");
    assert_eq!(output.json()["status"], "ok");
    write_meta(
        &fixture,
        vec![
            source_ref("tracked-alpha", &["alpha-one"], true),
            source_ref("tracked-alpha", &["alpha-two"], true),
            source_ref("tracked-alpha", &["alpha-one"], false),
            source_ref("tracked-beta", &["beta-one"], true),
            inactive_ref(),
            source_ref("oversized-source", &["appendix"], false),
        ],
    )?;
    Ok(fixture)
}

fn seed_learning(fixture: &E2EFixture) -> Result<()> {
    let ids: Vec<String> = SOURCES.iter().map(|id| (*id).into()).collect();
    let mut contextual = ContextualBandit::default();
    contextual.register_skills(&ids);
    contextual.save(&fixture.ms_root.join("contextual_bandit.json"))?;
    SignalBandit::default().save(&fixture.ms_root.join("bandit.json"))?;
    let mut tracking = FeedbackCollector::with_session_id("meta-tracking-session".into());
    tracking.on_suggestions_shown(&ids, Some(42), None);
    tracking.save(&FeedbackCollector::default_path(&fixture.ms_root))?;
    let mut cooldowns = SuggestionCooldownCache::new();
    cooldowns.record(42, "inactive-source".into(), 3600);
    cooldowns.save(&fixture.ms_root.join("cooldowns.json"))?;
    fs::write(fixture.ms_root.join("pending-feedback.json"), "null\n")?;
    Ok(())
}

#[test]
fn create_meta_skill_from_selected_slices_then_load_it() -> Result<()> {
    let mut fixture = setup_tracking_fixture("meta_create")?;
    let create = [
        "--robot",
        "meta",
        "create",
        "review-kit",
        "--from",
        "tracked-beta",
        "--from",
        "tracked-alpha:alpha-t*,alpha-two",
    ];
    let output = fixture.run_ms(&create);
    fixture.assert_success(&output, "create composed skill");
    let created = output.json();
    assert_eq!(created["slices"][0]["skill_id"], "tracked-beta");
    assert_eq!(
        created["slices"][1]["slice_ids"],
        serde_json::json!(["alpha-two"])
    );

    let output = fixture.run_ms(&["--robot", "load", "review-kit", "--no-track"]);
    fixture.assert_success(&output, "load composed skill by ID");
    let loaded = output.json();
    let content = loaded["data"]["content"].as_str().unwrap();
    assert!(content.contains("BETA_GUIDANCE"));
    assert!(content.contains("ALPHA_SECOND_GUIDANCE"));
    assert!(!content.contains("ALPHA_FIRST_GUIDANCE"));

    let path = fixture.ms_root.join("meta-skills/review-kit.toml");
    let original = fs::read(&path)?;
    assert!(!fixture.run_ms(&create).success);
    assert_eq!(fs::read(&path)?, original);
    for (id, from) in [
        ("bad-kit", "tracked-alpha:alpha-*,typo"),
        ("bad-kit", "missing-source"),
        ("tracked-alpha", "tracked-beta"),
        ("../escape", "tracked-beta"),
        ("C:escape", "tracked-beta"),
    ] {
        let output = fixture.run_ms(&["--robot", "meta", "create", id, "--from", from]);
        assert!(!output.success, "unexpectedly accepted {id} / {from}");
    }
    assert!(!fixture.ms_root.join("meta-skills/bad-kit.toml").exists());
    assert!(!fixture.ms_root.join("escape.toml").exists());
    Ok(())
}

#[test]
fn self_mining_preview_and_retry_preserve_archive_history() -> Result<()> {
    let mut fixture = setup_tracking_fixture("self_mining_preview")?;
    let load = fixture.run_ms(&["--robot", "load", "tracked-alpha"]);
    fixture.assert_success(&load, "record local usage");
    let cass = fixture.root.join("missing-cass");
    let env = [("MS_CASS_PATH", cass.to_str().unwrap())];
    let archive = fixture.ms_root.join("archive");
    let head = || -> Result<git2::Oid> {
        let repo = git2::Repository::open(&archive)?;
        Ok(repo.head()?.peel_to_commit()?.id())
    };
    let initial_head = head()?;
    let preview = fixture.run_ms_with_env(&["--robot", "meta", "update", "--dry-run"], &env);
    fixture.assert_success(&preview, "preview first self-mining update");
    let proposed = preview.json();
    assert_eq!(proposed["would_create"], true);
    assert_eq!(proposed["would_update"], true);
    assert_eq!(proposed["created"], false);
    assert_eq!(proposed["updated"], false);
    assert_eq!(initial_head, head()?);

    let update = fixture.run_ms_with_env(&["--robot", "meta", "update"], &env);
    fixture.assert_success(&update, "publish bootstrap and observed usage together");
    let published = update.json();
    assert_eq!(published["created"], true);
    assert_eq!(published["updated"], true);
    assert_eq!(published["patterns"], proposed["patterns"]);
    let published_head = head()?;
    assert_ne!(initial_head, published_head);
    let replay = fixture.run_ms_with_env(&["--robot", "meta", "update"], &env);
    fixture.assert_success(&replay, "repeat self-mining update");
    let repeated = replay.json();
    assert_eq!(repeated["would_update"], false);
    assert_eq!(repeated["updated"], false);
    assert_eq!(published_head, head()?);

    let load = fixture.run_ms(&["--robot", "load", "tracked-beta"]);
    fixture.assert_success(&load, "record more usage while CASS is unavailable");
    let partial = fixture.run_ms_with_env(&["--robot", "meta", "update"], &env);
    fixture.assert_success(&partial, "keep existing commands from unavailable sources");
    let deferred = partial.json();
    assert_eq!(deferred["status"], "partial");
    assert_eq!(deferred["deferred"], true);
    assert_eq!(deferred["updated"], false);
    assert_eq!(head()?, published_head);

    fs::write(fixture.ms_root.join("session_marks.json"), "{")?;
    let invalid_marks = fixture.run_ms_with_env(&["--robot", "meta", "update"], &env);
    assert!(
        !invalid_marks.success,
        "enabled session mining must validate marks"
    );
    let local_only =
        fixture.run_ms_with_env(&["--robot", "meta", "update", "--max-sessions", "0"], &env);
    fixture.assert_success(&local_only, "explicitly mine local usage alone");
    let local = local_only.json();
    assert_eq!(local["status"], "ok");
    assert_eq!(local["deferred"], false);
    assert_eq!(local["updated"], true);
    assert_ne!(head()?, published_head);
    Ok(())
}

#[test]
fn edit_meta_skill_repairs_stale_slices_and_preserves_source_settings() -> Result<()> {
    let mut fixture = setup_tracking_fixture("meta_edit")?;
    write_meta(
        &fixture,
        vec![
            source_ref("tracked-alpha", &["alpha-one", "obsolete"], true),
            source_ref("removed-skill", &["old"], false),
        ],
    )?;
    let path = fixture.ms_root.join(format!("meta-skills/{KIT}.toml"));
    let original = fs::read_to_string(&path)?.replacen(
        "[meta_skill]",
        "# Authored by the team\n[meta_skill]\nteam_field = 7",
        1,
    );
    fs::write(&path, original)?;

    let output = fixture.run_ms(&[
        "--robot",
        "meta",
        "edit",
        KIT,
        "--remove",
        "removed-skill",
        "--remove",
        "tracked-alpha:obsolete",
        "--add",
        "tracked-alpha:alpha-two",
        "--add",
        "tracked-beta:beta-*",
    ]);
    fixture.assert_success(&output, "repair and extend kit");
    let report = output.json();
    assert_eq!(report["changed"], true);
    assert_eq!(
        report["slices"][0]["slice_ids"],
        serde_json::json!(["alpha-one", "alpha-two"])
    );
    assert_eq!(report["slices"][0]["required"], true);
    assert_eq!(report["slices"][0]["priority"], 10);
    assert_eq!(report["slices"][1]["skill_id"], "tracked-beta");
    let updated = fs::read_to_string(&path)?;
    assert!(updated.contains("# Authored by the team"));
    assert!(updated.contains("team_field = 7"));
    let load = fixture.run_ms(&["--robot", "load", KIT, "--no-track", "--pack", "600"]);
    fixture.assert_success(&load, "load edited kit");
    let loaded = load.json();
    assert!(
        loaded["data"]["content"]
            .as_str()
            .unwrap()
            .contains("BETA_GUIDANCE")
    );

    let repeat = fixture.run_ms(&[
        "--robot",
        "meta",
        "edit",
        path.to_str().unwrap(),
        "--add",
        "tracked-beta:beta-one",
    ]);
    fixture.assert_success(&repeat, "idempotent add by path");
    assert_eq!(repeat.json()["changed"], false);
    for changes in [
        ["--remove", "tracked-alpha", "--add", "tracked-beta:typo"],
        ["--remove", "tracked-alpha", "--remove", "tracked-beta"],
    ] {
        let mut command = vec!["--robot", "meta", "edit", KIT];
        command.extend(changes);
        assert!(!fixture.run_ms(&command).success);
        assert_eq!(fs::read_to_string(&path)?, updated);
    }
    Ok(())
}

#[test]
fn replacing_a_sources_last_slice_preserves_its_policy() -> Result<()> {
    let mut fixture = setup_tracking_fixture("meta_replace_last_slice")?;
    let source_id = "tracked-alpha";
    let mut policy = source_ref(source_id, &["obsolete"], true);
    policy.conditions.push(SliceCondition::FileExists {
        value: "enable-alpha".into(),
    });
    write_meta(
        &fixture,
        vec![policy, source_ref("tracked-beta", &["beta-one"], false)],
    )?;
    let path = fixture.ms_root.join(format!("meta-skills/{KIT}.toml"));
    let before = fs::read_to_string(&path)?.replacen(
        "[[slices]]",
        "[[slices]] # Keep this source policy",
        1,
    );
    fs::write(&path, before)?;
    let replaced = fixture.run_ms(&[
        "--robot",
        "meta",
        "edit",
        KIT,
        "--remove",
        "tracked-alpha:obsolete",
        "--add",
        "tracked-alpha:alpha-two",
    ]);
    fixture.assert_success(&replaced, "replace the last stale ID in place");
    let saved = fs::read_to_string(&path)?;
    assert!(saved.contains("# Keep this source policy"));
    let parsed = ms::meta_skills::MetaSkillParser::parse_path(&path)?;
    assert_eq!(parsed.slices.len(), 2);
    let first = &parsed.slices[0];
    assert_eq!(first.skill_id, source_id);
    assert_eq!(first.slice_ids, ["alpha-two"]);
    assert!(first.required);
    assert_eq!(first.priority, 10);
    assert_eq!(first.level, Some(MetaDisclosureLevel::Deep));
    assert!(matches!(
        first.conditions.as_slice(),
        [SliceCondition::FileExists { value }] if value == "enable-alpha"
    ));
    Ok(())
}

#[test]
fn diagnose_meta_skill_slice_drift_and_optional_sources() -> Result<()> {
    let mut fixture = setup_tracking_fixture("meta_validate_drift")?;
    write_meta(
        &fixture,
        vec![
            source_ref("tracked-alpha", &["alpha-one", "removed-rule"], false),
            source_ref("missing-optional", &[], false),
        ],
    )?;
    let command = ["--robot", "meta", "doctor", KIT];
    let output = fixture.run_ms(&command);
    assert!(!output.success);
    let report = output.json();
    assert_eq!(report["ok"], false);
    assert!(
        report["issues"][0]
            .as_str()
            .unwrap()
            .contains("tracked-alpha:removed-rule")
    );
    assert!(
        report["warnings"][0]
            .as_str()
            .unwrap()
            .contains("missing-optional")
    );

    let alias = fixture.run_ms(&[
        "--robot",
        "alias",
        "add",
        "alpha",
        "--target",
        "tracked-alpha",
    ]);
    fixture.assert_success(&alias, "add alias for source");
    write_meta(
        &fixture,
        vec![
            source_ref("alpha", &["alpha-one"], true),
            source_ref("missing-optional", &[], false),
        ],
    )?;
    let output = fixture.run_ms(&command);
    fixture.assert_success(&output, "validate repaired reference");
    assert_eq!(output.json()["issues"], serde_json::json!([]));
    assert_eq!(output.json()["warnings"].as_array().unwrap().len(), 1);

    let path = fixture.ms_root.join(format!("meta-skills/{KIT}.toml"));
    let mut doc: MetaSkillDoc = toml::from_str(&fs::read_to_string(&path)?).unwrap();
    doc.meta_skill.pin_strategy = PinStrategy::ExactVersion("0.9.0".into());
    fs::write(path, toml::to_string_pretty(&doc).unwrap())?;
    let output = fixture.run_ms(&command);
    assert!(!output.success);
    assert!(
        output.json()["issues"][0]
            .as_str()
            .unwrap()
            .contains("version mismatch")
    );
    Ok(())
}

/// A read-only load must not replay unrelated pending learning work either.
fn seed_pending_recovery(fixture: &E2EFixture) -> Result<()> {
    let mut contextual = ContextualBandit::load(&fixture.ms_root.join("contextual_bandit.json"))?;
    contextual.update(
        "inactive-source",
        &Default::default(),
        &SkillFeedback::LoadedOnly,
    );
    let mut tracking =
        FeedbackCollector::load_checked(&FeedbackCollector::default_path(&fixture.ms_root))?;
    tracking.on_skill_load("inactive-source", None);
    fs::write(
        fixture.ms_root.join("pending-feedback.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "observation": "Recommendations",
            "contextual": contextual,
            "signals": null,
            "tracking": tracking,
            "cooldowns": null,
        }))?,
    )?;
    Ok(())
}

fn learning_snapshot(fixture: &E2EFixture) -> Result<BTreeMap<&'static str, Vec<u8>>> {
    LEARNING_FILES
        .into_iter()
        .map(|name| Ok((name, fs::read(fixture.ms_root.join(name))?)))
        .collect()
}

fn usage_counts(fixture: &E2EFixture) -> BTreeMap<String, u64> {
    let connection = rusqlite::Connection::open(fixture.ms_root.join("ms.db")).unwrap();
    let mut statement = connection
        .prepare("SELECT skill_id, COUNT(*) FROM skill_usage GROUP BY skill_id ORDER BY skill_id")
        .unwrap();
    statement
        .query_map([], |row| {
            let count = u64::try_from(row.get::<_, i64>(1)?).expect("nonnegative usage count");
            Ok((row.get(0)?, count))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[derive(Debug, PartialEq, Eq)]
struct StoredUsageReceipt {
    skill_id: String,
    session_id: Option<String>,
    success: Option<i64>,
}

fn stored_usage_receipts(fixture: &E2EFixture) -> BTreeMap<String, StoredUsageReceipt> {
    let connection = rusqlite::Connection::open(fixture.ms_root.join("ms.db")).unwrap();
    let mut statement = connection
        .prepare(
            "SELECT r.id, r.skill_id, r.session_id, u.success_signal \
             FROM skill_usage_receipts r JOIN skill_usage u ON u.id = r.usage_id \
             ORDER BY r.id",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                StoredUsageReceipt {
                    skill_id: row.get(1)?,
                    session_id: row.get(2)?,
                    success: row.get(3)?,
                },
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn assert_disclosed_sources(entry: LoadEntry, output: &CommandOutput) {
    let json = output.json();
    let data = entry.data(&json);
    let content = data["content"].as_str().expect("meta-skill content");
    for expected in [
        "ALPHA_FIRST_GUIDANCE",
        "ALPHA_SECOND_GUIDANCE",
        "BETA_GUIDANCE",
    ] {
        assert!(
            content.contains(expected),
            "{entry:?}: missing {expected}: {content}"
        );
    }
    assert!(!content.contains("OMITTED_INACTIVE_GUIDANCE"));
    assert!(!content.contains("OMITTED_OVERSIZED_GUIDANCE"));
    assert_eq!(
        data["source_skill_ids"],
        serde_json::json!(["tracked-alpha", "tracked-beta"])
    );
    assert_eq!(data["slices_loaded"], 3);
    assert!(data["tokens_used"].as_u64().unwrap() <= 200);
}

#[test]
fn meta_load_records_each_emitted_source_once_in_both_commands() -> Result<()> {
    let mut fixture = setup_tracking_fixture("meta_usage_attribution")?;
    seed_learning(&fixture)?;
    assert!(usage_counts(&fixture).is_empty());

    for (round, entry) in [LoadEntry::Load, LoadEntry::MetaLoad]
        .into_iter()
        .enumerate()
    {
        let output = entry.run(&mut fixture, "200", false);
        fixture.assert_success(&output, "load selected meta-skill sources");
        assert_disclosed_sources(entry, &output);
        assert_eq!(
            usage_counts(&fixture),
            BTreeMap::from([
                ("tracked-alpha".into(), round as u64 + 1),
                ("tracked-beta".into(), round as u64 + 1),
            ]),
            "{entry:?}: one usage per disclosed source, not per slice or kit reference",
        );
        let tracking =
            FeedbackCollector::load_checked(&FeedbackCollector::default_path(&fixture.ms_root))?;
        let mut pending: Vec<_> = tracking
            .suggestions
            .pending_suggestions()
            .into_iter()
            .map(|suggestion| suggestion.skill_id.as_str())
            .collect();
        pending.sort_unstable();
        assert_eq!(pending, vec!["inactive-source", "oversized-source"]);
        for id in ["tracked-alpha", "tracked-beta"] {
            assert!(tracking.session.is_skill_loaded(id));
        }
        for id in [KIT, "inactive-source", "oversized-source"] {
            assert!(!tracking.session.is_skill_loaded(id));
        }
        let contextual = ContextualBandit::load(&fixture.ms_root.join("contextual_bandit.json"))?;
        assert_eq!(contextual.stats().total_updates, 2);
        assert_eq!(contextual.stats().total_pulls, 2);
        assert!(!contextual.has_skill(KIT));
        // Repeating a load records usage again, but cannot reward the same
        // already-selected recommendation a second time.
        let state = serde_json::to_value(&contextual)?;
        assert_eq!(state["arms"]["tracked-alpha"]["pulls"], 1);
        assert_eq!(state["arms"]["tracked-beta"]["pulls"], 1);
        assert_eq!(state["arms"]["inactive-source"]["pulls"], 0);
        assert_eq!(state["arms"]["oversized-source"]["pulls"], 0);
    }
    Ok(())
}

#[test]
fn meta_source_receipts_keep_delayed_outcomes_in_their_original_sessions() -> Result<()> {
    let mut fixture = setup_tracking_fixture("meta_session_receipts")?;
    seed_learning(&fixture)?;
    let unnamed_path = FeedbackCollector::default_path(&fixture.ms_root);
    let unnamed_before = fs::read(&unnamed_path)?;
    let entries = [
        (LoadEntry::Load, "load-agent"),
        (LoadEntry::MetaLoad, "meta-agent"),
    ];
    let mut expected = BTreeMap::new();

    for (entry, session) in entries {
        let output = entry.run_with_options(&mut fixture, "200", false, &["--session", session]);
        fixture.assert_success(&output, "load selected sources into an explicit session");
        assert_disclosed_sources(entry, &output);
        let json = output.json();
        let receipts = entry.data(&json)["usage_receipts"].as_array().unwrap();
        assert_eq!(
            receipts.len(),
            2,
            "{entry:?}: one receipt per emitted source"
        );
        for receipt in receipts {
            let skill_id = receipt["skill_id"].as_str().unwrap();
            assert!(["tracked-alpha", "tracked-beta"].contains(&skill_id));
            assert_eq!(receipt["session_id"], session);
            let usage_id = receipt["usage_id"].as_str().unwrap();
            assert!(!usage_id.is_empty());
            assert!(
                expected
                    .insert(
                        usage_id.to_owned(),
                        StoredUsageReceipt {
                            skill_id: skill_id.to_owned(),
                            session_id: Some(session.to_owned()),
                            success: None,
                        },
                    )
                    .is_none(),
                "each source load must return a distinct immutable receipt"
            );
        }
        let tracking = FeedbackCollector::load_for_session(&fixture.ms_root, Some(session))?;
        for skill in ["tracked-alpha", "tracked-beta"] {
            assert!(tracking.session.is_skill_loaded(skill));
        }
        for omitted in [KIT, "inactive-source", "oversized-source"] {
            assert!(!tracking.session.is_skill_loaded(omitted));
        }
    }
    assert_eq!(stored_usage_receipts(&fixture), expected);
    let counts = BTreeMap::from([("tracked-alpha".into(), 2), ("tracked-beta".into(), 2)]);
    assert_eq!(usage_counts(&fixture), counts);
    assert_eq!(fs::read(&unnamed_path)?, unnamed_before);

    // Both sessions have loaded the same source before either outcome arrives.
    // The first receipt must still target its original row, not the latest load.
    for (_, session) in entries {
        let usage_id = expected
            .iter()
            .find(|(_, receipt)| {
                receipt.skill_id == "tracked-alpha"
                    && receipt.session_id.as_deref() == Some(session)
            })
            .unwrap()
            .0
            .clone();
        let rejected = fixture.run_ms(&[
            "--robot",
            "outcome",
            "tracked-alpha",
            "--success",
            "--usage",
            &usage_id,
            "--session",
            "wrong-agent",
        ]);
        assert!(!rejected.success, "cross-session receipt use was accepted");
        fixture.assert_output_contains(&rejected, "requested session");
        assert_eq!(stored_usage_receipts(&fixture), expected);

        let outcome = fixture.run_ms(&[
            "--robot",
            "outcome",
            "tracked-alpha",
            "--success",
            "--usage",
            &usage_id,
            "--session",
            session,
        ]);
        fixture.assert_success(&outcome, "apply delayed outcome to exact source receipt");
        assert_eq!(outcome.json()["usage_id"], usage_id);
        assert_eq!(outcome.json()["session_id"], session);
        expected.get_mut(&usage_id).unwrap().success = Some(1);
        assert_eq!(stored_usage_receipts(&fixture), expected);
        assert_eq!(usage_counts(&fixture), counts);
    }

    let models_before = learning_snapshot(&fixture)?;
    for (entry, session) in entries {
        let path = FeedbackCollector::path_for_session(&fixture.ms_root, Some(session));
        let tracking_before = fs::read(&path)?;
        let output = entry.run_with_options(&mut fixture, "200", true, &["--session", session]);
        fixture.assert_success(&output, "preview a kit in an existing tracked session");
        assert_eq!(
            entry.data(&output.json())["usage_receipts"],
            serde_json::json!([])
        );
        assert_eq!(usage_counts(&fixture), counts);
        assert_eq!(stored_usage_receipts(&fixture), expected);
        assert_eq!(learning_snapshot(&fixture)?, models_before);
        assert_eq!(fs::read(path)?, tracking_before);
    }
    Ok(())
}

#[test]
fn meta_load_surfaces_receipt_publication_failures_without_claiming_attribution() -> Result<()> {
    let mut fixture = setup_tracking_fixture("meta_receipt_warnings")?;
    seed_learning(&fixture)?;
    fs::write(fixture.ms_root.join("pending-feedback.json"), b"{broken")?;
    let before = learning_snapshot(&fixture)?;
    for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
        let output = entry.run_with_options(&mut fixture, "200", false, &["--session", "agent"]);
        fixture.assert_success(&output, "deliver guidance with explicit tracking warnings");
        assert_disclosed_sources(entry, &output);
        let json = output.json();
        assert_eq!(entry.data(&json)["usage_receipts"], serde_json::json!([]));
        let warnings = json["warnings"].as_array().unwrap();
        for skill in ["tracked-alpha", "tracked-beta"] {
            assert!(warnings.iter().any(|warning| {
                warning.as_str().unwrap().contains(&format!(
                    "Usage attribution for '{skill}' could not be published"
                ))
            }));
        }
        assert!(usage_counts(&fixture).is_empty());
        assert!(stored_usage_receipts(&fixture).is_empty());
        assert_eq!(learning_snapshot(&fixture)?, before);
    }
    Ok(())
}

#[test]
fn meta_no_track_preserves_usage_models_and_pending_recovery() -> Result<()> {
    let mut fixture = setup_tracking_fixture("meta_no_track")?;
    seed_learning(&fixture)?;
    seed_pending_recovery(&fixture)?;
    let before = learning_snapshot(&fixture)?;

    for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
        let output =
            entry.run_with_options(&mut fixture, "200", true, &["--session", "preview-agent"]);
        fixture.assert_success(&output, "load meta-skill without tracking");
        assert_disclosed_sources(entry, &output);
        assert_eq!(
            entry.data(&output.json())["usage_receipts"],
            serde_json::json!([])
        );
        assert!(usage_counts(&fixture).is_empty());
        assert!(stored_usage_receipts(&fixture).is_empty());
        assert!(
            !FeedbackCollector::path_for_session(&fixture.ms_root, Some("preview-agent")).exists()
        );
        assert_eq!(learning_snapshot(&fixture)?, before, "{entry:?}");
    }
    let output = fixture.run_ms(&["--robot", "load", KIT, "--pack", "200", "--dry-run"]);
    fixture.assert_success(&output, "preview meta-skill without tracking");
    assert_disclosed_sources(LoadEntry::Load, &output);
    assert!(usage_counts(&fixture).is_empty());
    assert_eq!(learning_snapshot(&fixture)?, before);
    Ok(())
}

#[test]
fn rejected_or_empty_meta_loads_do_not_record_usage_or_learn() -> Result<()> {
    let mut fixture = setup_tracking_fixture("meta_failed_usage")?;
    seed_learning(&fixture)?;
    seed_pending_recovery(&fixture)?;
    let before = learning_snapshot(&fixture)?;

    for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
        let output = entry.run(&mut fixture, "1", false);
        assert!(!output.success, "{entry:?}: required content cannot fit");
        assert!(!output.stdout.contains("ALPHA_FIRST_GUIDANCE"));
        assert!(usage_counts(&fixture).is_empty());
        assert_eq!(learning_snapshot(&fixture)?, before, "{entry:?}");
    }

    // A valid source resolves first, then another required source fails.
    // No earlier source may be attributed before the whole kit succeeds.
    write_meta(
        &fixture,
        vec![
            source_ref("tracked-alpha", &["alpha-one"], true),
            source_ref("missing-source", &["missing-rule"], true),
        ],
    )?;
    for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
        let output = entry.run(&mut fixture, "200", false);
        assert!(!output.success, "{entry:?}: required source must resolve");
        fixture.assert_output_contains(&output, "missing-source");
        assert!(!output.stdout.contains("ALPHA_FIRST_GUIDANCE"));
        assert!(usage_counts(&fixture).is_empty());
        assert_eq!(learning_snapshot(&fixture)?, before, "{entry:?}");
    }

    write_meta(&fixture, vec![inactive_ref()])?;
    for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
        let output = entry.run(&mut fixture, "200", false);
        fixture.assert_success(&output, "load an inactive optional kit");
        assert_eq!(entry.data(&output.json())["slices_loaded"], 0);
        assert_eq!(
            entry.data(&output.json())["source_skill_ids"],
            serde_json::json!([])
        );
        assert!(usage_counts(&fixture).is_empty());
        assert_eq!(learning_snapshot(&fixture)?, before, "{entry:?}");
    }
    Ok(())
}

fn setup_sources(scenario: &str, specs: &[SkillSpec]) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);
    let output = fixture.init();
    fixture.assert_success(&output, "init");
    for spec in specs {
        fixture.create_skill(
            &spec.metadata.id,
            &ms::core::spec_lens::compile_markdown(spec),
        )?;
        fs::write(
            fixture.skills_dirs["project"]
                .join(&spec.metadata.id)
                .join("skill.spec.json"),
            serde_json::to_string_pretty(spec)?,
        )?;
    }
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index canonical dependency sources");
    assert_eq!(output.json()["status"], "ok");
    Ok(fixture)
}

fn reindex_source(fixture: &mut E2EFixture, spec: &SkillSpec) -> Result<()> {
    fixture.create_skill(
        &spec.metadata.id,
        &ms::core::spec_lens::compile_markdown(spec),
    )?;
    fs::write(
        fixture.skills_dirs["project"]
            .join(&spec.metadata.id)
            .join("skill.spec.json"),
        serde_json::to_string_pretty(spec)?,
    )?;
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "publish changed canonical source");
    assert_eq!(output.json()["status"], "ok");
    Ok(())
}

#[test]
fn authored_content_pins_reject_drift_and_refresh_preserves_the_definition() -> Result<()> {
    let mut source = source_spec(
        "pinned-source",
        &[("stable-rule", "ORIGINAL_PINNED_GUIDANCE")],
    );
    source.metadata.version.clear();
    let mut fixture = setup_sources("meta_content_pin", &[source.clone()])?;
    let created = fixture.run_ms(&[
        "--robot",
        "meta",
        "create",
        KIT,
        "--from",
        "pinned-source:stable-rule",
    ]);
    fixture.assert_success(&created, "capture an unversioned source by content");
    assert_eq!(
        created.json()["pin_strategy"]["locked"]["policy"],
        "content"
    );
    let path = fixture.ms_root.join(format!("meta-skills/{KIT}.toml"));
    let authored = fs::read_to_string(&path)?.replacen(
        "[meta_skill]",
        "# Keep the team's explanation\n[meta_skill]\nteam_field = 7",
        1,
    );
    fs::write(&path, &authored)?;
    for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
        let output = entry.run(&mut fixture, "1000", true);
        fixture.assert_success(&output, "load unchanged pinned source");
    }
    source.sections[0].blocks[0].content = "CHANGED_WITH_SAME_SLICE_AND_VERSION".into();
    reindex_source(&mut fixture, &source)?;
    for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
        let output = entry.run(&mut fixture, "1000", true);
        assert!(
            !output.success,
            "{entry:?} silently accepted changed pinned content"
        );
        assert!(format!("{}{}", output.stdout, output.stderr).contains("content drift"));
    }
    let validation = fixture.run_ms(&["--robot", "meta", "validate", KIT]);
    assert!(!validation.success);
    assert!(
        validation.json()["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| {
                issue
                    .as_str()
                    .unwrap()
                    .contains("pinned-source:stable-rule")
            })
    );
    let verify = fixture.run_ms(&["--robot", "meta", "pin", KIT]);
    assert!(!verify.success, "repeating pin must not accept drift");
    assert_eq!(fs::read_to_string(&path)?, authored);
    for policy in ["compatible", "major"] {
        let refused = fixture.run_ms(&[
            "--robot",
            "meta",
            "pin",
            KIT,
            "--policy",
            policy,
            "--refresh",
        ]);
        assert!(!refused.success, "{policy} accepted an unversioned source");
        assert_eq!(fs::read_to_string(&path)?, authored);
    }
    let refreshed = fixture.run_ms(&["--robot", "meta", "pin", KIT, "--refresh"]);
    fixture.assert_success(&refreshed, "explicitly accept reviewed source drift");
    let updated = fs::read_to_string(&path)?;
    assert!(updated.contains("# Keep the team's explanation"));
    assert!(updated.contains("team_field = 7"));
    assert_ne!(updated, authored);
    let verify = fixture.run_ms(&["--robot", "meta", "pin", path.to_str().unwrap()]);
    fixture.assert_success(&verify, "verify refreshed pin by definition path");
    assert_eq!(verify.json()["changed"], false);
    for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
        let output = entry.run(&mut fixture, "1000", true);
        fixture.assert_success(&output, "load explicitly refreshed content");
        assert!(
            entry.data(&output.json())["content"]
                .as_str()
                .unwrap()
                .contains("CHANGED_WITH_SAME_SLICE_AND_VERSION")
        );
    }
    // A hand-edited optional source cannot make a locked kit silently partial.
    let missing = updated.replace(
        "skill_id = \"pinned-source\"",
        "skill_id = \"missing-source\"",
    );
    assert_ne!(missing, updated);
    fs::write(&path, &missing)?;
    assert!(!LoadEntry::Load.run(&mut fixture, "1000", true).success);
    let failed_refresh = fixture.run_ms(&["--robot", "meta", "pin", KIT, "--refresh"]);
    assert!(!failed_refresh.success);
    assert_eq!(fs::read_to_string(&path)?, missing);
    Ok(())
}

#[test]
fn major_pins_float_versions_but_keep_slice_selection_and_provider_closure() -> Result<()> {
    let mut source = source_spec("floating-source", &[("stable-rule", "FIRST_GUIDANCE")]);
    source.metadata.version = "1.2.0".into();
    source.metadata.requires = vec!["preparation".into()];
    let mut provider = source_spec("pin-provider", &[("preflight", "PREREQUISITE_GUIDANCE")]);
    provider.metadata.provides = vec!["preparation".into()];
    let mut fixture = setup_sources("meta_major_pin", &[source.clone(), provider.clone()])?;
    let created = fixture.run_ms(&[
        "--robot",
        "meta",
        "create",
        KIT,
        "--from",
        "floating-source:stable-rule",
        "--pin",
        "major",
    ]);
    fixture.assert_success(&created, "capture root and capability provider baselines");
    let json = created.json();
    let snapshots = json["pin_strategy"]["locked"]["sources"]
        .as_object()
        .unwrap();
    assert!(snapshots.contains_key("floating-source"));
    assert!(snapshots.contains_key("pin-provider"));

    source.metadata.version = "1.8.0".into();
    source.sections[0].blocks[0].content = "NEW_COMPATIBLE_GUIDANCE".into();
    reindex_source(&mut fixture, &source)?;
    for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
        let output = entry.run(&mut fixture, "1000", true);
        fixture.assert_success(&output, "load newer source inside the pinned major");
        assert!(
            entry.data(&output.json())["content"]
                .as_str()
                .unwrap()
                .contains("NEW_COMPATIBLE_GUIDANCE")
        );
    }
    provider.sections[0].blocks[0].content = "REPUBLISHED_PREREQUISITE".into();
    reindex_source(&mut fixture, &provider)?;
    let rejected = LoadEntry::Load.run(&mut fixture, "1000", true);
    assert!(
        !rejected.success,
        "a prerequisite changed without a version bump"
    );
    assert!(format!("{}{}", rejected.stdout, rejected.stderr).contains("pin-provider"));
    provider.metadata.version = "1.1.0".into();
    reindex_source(&mut fixture, &provider)?;
    let output = LoadEntry::MetaLoad.run(&mut fixture, "1000", true);
    fixture.assert_success(&output, "allow a newer pinned prerequisite version");

    for version in ["2.0.0", "1.1.0"] {
        source.metadata.version = version.into();
        reindex_source(&mut fixture, &source)?;
        assert!(
            !LoadEntry::Load.run(&mut fixture, "1000", true).success,
            "accepted {version}"
        );
    }
    source.metadata.version = "1.9.0".into();
    source.sections[0].blocks[0].id = "renamed-rule".into();
    reindex_source(&mut fixture, &source)?;
    assert!(
        !LoadEntry::MetaLoad.run(&mut fixture, "1000", true).success,
        "a floating version erased a selected slice"
    );
    let path = fixture.ms_root.join(format!("meta-skills/{KIT}.toml"));
    let before = fs::read(&path)?;
    assert!(
        !fixture
            .run_ms(&["--robot", "meta", "pin", KIT, "--refresh"])
            .success
    );
    assert_eq!(fs::read(&path)?, before);
    let repaired = fixture.run_ms(&[
        "--robot",
        "meta",
        "edit",
        KIT,
        "--remove",
        "floating-source:stable-rule",
        "--add",
        "floating-source:renamed-rule",
        "--refresh-pins",
    ]);
    fixture.assert_success(
        &repaired,
        "explicitly update selection and baseline together",
    );
    let loaded = LoadEntry::Load.run(&mut fixture, "1000", true);
    fixture.assert_success(&loaded, "load repaired pinned kit");
    Ok(())
}

#[test]
fn content_pins_include_effective_inherited_and_overlaid_guidance() -> Result<()> {
    use ms::core::overlay::{OverlayModification, SkillOverlay};

    let parent = source_spec("pin-parent", &[("inherited-rule", "PARENT_GUIDANCE")]);
    let mut child = source_spec("pin-child", &[("child-rule", "CHILD_GUIDANCE")]);
    child.extends = Some("pin-parent".into());
    let mut fixture = setup_sources("meta_effective_pin", &[parent, child])?;
    let overlays = fixture.ms_root.join("overlays");
    fs::create_dir_all(&overlays)?;
    let mut overlay = SkillOverlay {
        id: "pin-overlay".into(),
        skill_id: "pin-child".into(),
        priority: 1,
        conditions: vec![],
        modifications: vec![OverlayModification::ReplaceBlock {
            block_id: "inherited-rule".into(),
            content: "EFFECTIVE_PINNED_GUIDANCE".into(),
        }],
    };
    fs::write(
        overlays.join("pin.json"),
        serde_json::to_string_pretty(&overlay)?,
    )?;
    let created = fixture.run_ms(&[
        "--robot",
        "meta",
        "create",
        KIT,
        "--from",
        "pin-child:inherited-rule",
    ]);
    fixture.assert_success(&created, "pin inherited slices with current overlays");
    let loaded = LoadEntry::Load.run(&mut fixture, "1000", true);
    fixture.assert_success(&loaded, "load effective pinned content");
    assert!(
        loaded.json()["data"]["content"]
            .as_str()
            .unwrap()
            .contains("EFFECTIVE_PINNED_GUIDANCE")
    );
    overlay.modifications = vec![OverlayModification::ReplaceBlock {
        block_id: "inherited-rule".into(),
        content: "CHANGED_OVERLAY_GUIDANCE".into(),
    }];
    fs::write(
        overlays.join("pin.json"),
        serde_json::to_string_pretty(&overlay)?,
    )?;
    for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
        assert!(
            !entry.run(&mut fixture, "1000", true).success,
            "{entry:?} missed overlay drift"
        );
    }
    let refreshed = fixture.run_ms(&["--robot", "meta", "pin", KIT, "--refresh"]);
    fixture.assert_success(&refreshed, "review and accept the new effective overlay");
    let loaded = LoadEntry::MetaLoad.run(&mut fixture, "1000", true);
    fixture.assert_success(&loaded, "load refreshed inherited overlay");
    assert!(
        loaded.json()["content"]
            .as_str()
            .unwrap()
            .contains("CHANGED_OVERLAY_GUIDANCE")
    );
    Ok(())
}

fn expected_usage(ids: &[&str], count: u64) -> BTreeMap<String, u64> {
    ids.iter().map(|id| ((*id).into(), count)).collect()
}

fn assert_shared_budget(data: &Value, budget: usize) {
    let content = data["content"].as_str().expect("packed content");
    let tokens = data["tokens_used"].as_u64().unwrap() as usize;
    assert_eq!(tokens, content.len().div_ceil(4));
    assert!(
        tokens <= budget,
        "{tokens} tokens exceeds shared budget {budget}"
    );
}

#[test]
fn meta_dependency_modes_share_budget_usage_and_topological_order() -> Result<()> {
    let mut alpha = source_spec(
        "a-consumer",
        &[
            ("local-check", "LOCAL_PREFLIGHT"),
            ("alpha-step", "::: requires local-check :::\nCONSUMER_ALPHA"),
            ("policy-approval", "CONSUMER_APPROVAL"),
        ],
    );
    alpha.metadata.requires = vec!["shared-preparation".into()];
    let mut beta = source_spec("b-consumer", &[("beta-step", "CONSUMER_BETA")]);
    beta.metadata.requires = vec!["shared-preparation".into(), "z-foundation".into()];
    let mut provider = source_spec(
        "m-provider",
        &[
            ("provider-overview", "PROVIDER_OVERVIEW"),
            ("policy-provider", "PROVIDER_POLICY"),
            ("provider-detail", "PROVIDER_FULL_DETAIL"),
        ],
    );
    provider.sections[0].blocks[0].block_type = BlockType::Text;
    provider.metadata.requires = vec!["foundation-capability".into()];
    provider.metadata.provides = vec!["shared-preparation".into()];
    let mut foundation = source_spec(
        "z-foundation",
        &[
            ("foundation-overview", "FOUNDATION_OVERVIEW"),
            ("policy-foundation", "FOUNDATION_POLICY"),
            ("foundation-detail", "FOUNDATION_FULL_DETAIL"),
        ],
    );
    foundation.sections[0].blocks[0].block_type = BlockType::Text;
    foundation.metadata.provides = vec!["foundation-capability".into()];
    let mut fixture = setup_sources(
        "meta_dependency_modes",
        &[alpha, beta, provider, foundation],
    )?;
    write_meta(
        &fixture,
        vec![
            source_ref("a-consumer", &["alpha-step"], true),
            source_ref("b-consumer", &["beta-step"], true),
        ],
    )?;
    let all_sources = ["a-consumer", "b-consumer", "m-provider", "z-foundation"];

    for (round, entry) in [LoadEntry::Load, LoadEntry::MetaLoad]
        .into_iter()
        .enumerate()
    {
        let output = entry.run_with_options(&mut fixture, "1000", false, &["--deps", "full"]);
        fixture.assert_success(&output, "load complete shared prerequisites");
        let json = output.json();
        let data = entry.data(&json);
        assert_eq!(data["source_skill_ids"], serde_json::json!(all_sources));
        assert_shared_budget(data, 1000);
        let content = data["content"].as_str().unwrap();
        for marker in [
            "FOUNDATION_OVERVIEW",
            "FOUNDATION_POLICY",
            "FOUNDATION_FULL_DETAIL",
            "PROVIDER_OVERVIEW",
            "PROVIDER_POLICY",
            "PROVIDER_FULL_DETAIL",
            "LOCAL_PREFLIGHT",
            "CONSUMER_APPROVAL",
            "CONSUMER_ALPHA",
            "CONSUMER_BETA",
        ] {
            assert_eq!(
                content.matches(marker).count(),
                1,
                "{entry:?}: {marker}: {content}"
            );
        }
        // Lexicographic source order is deliberately the opposite of dependency order.
        assert!(
            content.find("FOUNDATION_OVERVIEW").unwrap()
                < content.find("PROVIDER_OVERVIEW").unwrap()
        );
        for marker in ["CONSUMER_ALPHA", "CONSUMER_BETA"] {
            assert!(content.find("PROVIDER_OVERVIEW").unwrap() < content.find(marker).unwrap());
        }
        assert!(content.find("LOCAL_PREFLIGHT").unwrap() < content.find("CONSUMER_ALPHA").unwrap());
        assert_eq!(
            usage_counts(&fixture),
            expected_usage(&all_sources, round as u64 + 1)
        );
    }
    let tracked = usage_counts(&fixture);

    for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
        let output = entry.run_with_options(&mut fixture, "1000", true, &["--deps", "auto"]);
        fixture.assert_success(&output, "load prerequisite overviews and policies");
        let json = output.json();
        let data = entry.data(&json);
        assert_eq!(data["source_skill_ids"], serde_json::json!(all_sources));
        assert_shared_budget(data, 1000);
        let content = data["content"].as_str().unwrap();
        for marker in [
            "FOUNDATION_OVERVIEW",
            "FOUNDATION_POLICY",
            "PROVIDER_OVERVIEW",
            "PROVIDER_POLICY",
        ] {
            assert!(content.contains(marker), "{entry:?}: {content}");
        }
        assert!(!content.contains("FOUNDATION_FULL_DETAIL"));
        assert!(!content.contains("PROVIDER_FULL_DETAIL"));

        let output = entry.run_with_options(&mut fixture, "1000", true, &["--deps", "off"]);
        fixture.assert_success(
            &output,
            "disable skill dependencies without stripping local safety",
        );
        let json = output.json();
        let data = entry.data(&json);
        assert_eq!(
            data["source_skill_ids"],
            serde_json::json!(["a-consumer", "b-consumer"])
        );
        assert_shared_budget(data, 1000);
        let content = data["content"].as_str().unwrap();
        for marker in [
            "LOCAL_PREFLIGHT",
            "CONSUMER_APPROVAL",
            "CONSUMER_ALPHA",
            "CONSUMER_BETA",
        ] {
            assert!(content.contains(marker), "{entry:?}: {content}");
        }
        assert!(!content.contains("PROVIDER_OVERVIEW"));
        assert!(!content.contains("FOUNDATION_OVERVIEW"));

        // A budget sufficient for both roots alone must not bypass the added
        // prerequisites or attribute a partial failed load to any source.
        let root_only_budget = data["tokens_used"].as_u64().unwrap().to_string();
        let rejected =
            entry.run_with_options(&mut fixture, &root_only_budget, false, &["--deps", "auto"]);
        assert!(
            !rejected.success,
            "{entry:?}: prerequisite content must share the root budget"
        );
        assert!(!rejected.stdout.contains("CONSUMER_ALPHA"));
        assert_eq!(usage_counts(&fixture), tracked);
    }
    Ok(())
}

#[test]
fn optional_meta_dependency_closures_leave_no_orphan_provider_usage() -> Result<()> {
    let mut required = source_spec(
        "required-task",
        &[("required-step", "REQUIRED_TASK_GUIDANCE")],
    );
    required.metadata.requires = vec!["shared-capability".into()];
    let huge = "OPTIONAL_TASK_NEVER_FITS ".repeat(200);
    let mut optional = source_spec("optional-task", &[("optional-step", &huge)]);
    optional.metadata.requires = vec!["shared-capability".into(), "orphan-capability".into()];
    let mut shared = source_spec(
        "shared-provider",
        &[("shared-overview", "SHARED_PROVIDER_STILL_NEEDED")],
    );
    shared.sections[0].blocks[0].block_type = BlockType::Text;
    shared.metadata.provides = vec!["shared-capability".into()];
    let mut orphan = source_spec(
        "orphan-provider",
        &[("orphan-overview", "ORPHAN_PROVIDER_MUST_STAY_OUT")],
    );
    orphan.sections[0].blocks[0].block_type = BlockType::Text;
    orphan.metadata.provides = vec!["orphan-capability".into()];
    let mut fixture = setup_sources(
        "meta_optional_dependency_closure",
        &[required, optional, shared, orphan],
    )?;
    write_meta(
        &fixture,
        vec![
            source_ref("required-task", &["required-step"], true),
            source_ref("optional-task", &["optional-step"], false),
        ],
    )?;

    for (round, entry) in [LoadEntry::Load, LoadEntry::MetaLoad]
        .into_iter()
        .enumerate()
    {
        let output = entry.run_with_options(&mut fixture, "200", false, &["--deps", "full"]);
        fixture.assert_success(
            &output,
            "retain only the complete required dependency closure",
        );
        let json = output.json();
        let data = entry.data(&json);
        assert_shared_budget(data, 200);
        assert_eq!(
            data["source_skill_ids"],
            serde_json::json!(["required-task", "shared-provider"])
        );
        let content = data["content"].as_str().unwrap();
        assert_eq!(content.matches("SHARED_PROVIDER_STILL_NEEDED").count(), 1);
        assert!(content.contains("REQUIRED_TASK_GUIDANCE"));
        assert!(!content.contains("OPTIONAL_TASK_NEVER_FITS"));
        assert!(!content.contains("ORPHAN_PROVIDER_MUST_STAY_OUT"));
        assert!(
            content.find("SHARED_PROVIDER_STILL_NEEDED").unwrap()
                < content.find("REQUIRED_TASK_GUIDANCE").unwrap()
        );
        assert_eq!(
            usage_counts(&fixture),
            expected_usage(&["required-task", "shared-provider"], round as u64 + 1)
        );
    }
    Ok(())
}

#[test]
fn meta_dependencies_try_usable_providers_and_fail_before_tracking_invalid_closures() -> Result<()>
{
    let mut consumer = source_spec("cap-consumer", &[("consumer-step", "CAPABILITY_CONSUMER")]);
    consumer.metadata.requires = vec!["review-capability".into()];
    let mut malformed = source_spec(
        "a-malformed-provider",
        &[("provider-step", "MALFORMED_PROVIDER_MUST_STAY_OUT")],
    );
    malformed.metadata.provides = vec!["review-capability".into()];
    let mut unavailable = source_spec(
        "b-unavailable-provider",
        &[("provider-step", "UNAVAILABLE_PROVIDER_MUST_STAY_OUT")],
    );
    unavailable.metadata.provides = vec!["review-capability".into()];
    unavailable.metadata.platforms = vec!["unsupported-meta-test-platform".into()];
    let mut usable = source_spec(
        "z-usable-provider",
        &[("provider-step", "USABLE_PROVIDER_GUIDANCE")],
    );
    usable.metadata.provides = vec!["review-capability".into()];
    let mut missing = source_spec(
        "missing-task",
        &[("missing-step", "MISSING_DEPENDENCY_TASK")],
    );
    missing.metadata.requires = vec!["missing-meta-capability-583104".into()];
    let mut cyclic = source_spec("cycle-task", &[("cycle-step", "CYCLIC_DEPENDENCY_TASK")]);
    cyclic.metadata.requires = vec!["cycle-provider".into()];
    let mut cycle_provider = source_spec("cycle-provider", &[("cycle-step", "CYCLIC_PROVIDER")]);
    cycle_provider.metadata.requires = vec!["cycle-task".into()];
    let mut wrong_platform = source_spec(
        "platform-task",
        &[("platform-step", "UNAVAILABLE_PLATFORM_TASK")],
    );
    wrong_platform.metadata.platforms = vec!["unsupported-meta-test-platform".into()];
    let mut fixture = setup_sources(
        "meta_provider_eligibility",
        &[
            consumer,
            malformed,
            unavailable,
            usable,
            missing,
            cyclic,
            cycle_provider,
            wrong_platform,
        ],
    )?;
    {
        let connection = rusqlite::Connection::open(fixture.ms_root.join("ms.db")).unwrap();
        connection
            .execute(
                "UPDATE skills SET metadata_json = ? WHERE id = ?",
                rusqlite::params!["{broken metadata", "a-malformed-provider"],
            )
            .unwrap();
    }
    write_meta(
        &fixture,
        vec![source_ref("cap-consumer", &["consumer-step"], true)],
    )?;
    seed_learning(&fixture)?;

    for (round, entry) in [LoadEntry::Load, LoadEntry::MetaLoad]
        .into_iter()
        .enumerate()
    {
        let output = entry.run_with_options(&mut fixture, "1000", false, &["--deps", "full"]);
        fixture.assert_success(
            &output,
            "choose a usable provider after invalid alternatives",
        );
        let json = output.json();
        let data = entry.data(&json);
        assert_eq!(
            data["source_skill_ids"],
            serde_json::json!(["cap-consumer", "z-usable-provider"])
        );
        let content = data["content"].as_str().unwrap();
        assert!(content.contains("USABLE_PROVIDER_GUIDANCE"));
        assert!(content.contains("CAPABILITY_CONSUMER"));
        assert!(!content.contains("MALFORMED_PROVIDER_MUST_STAY_OUT"));
        assert!(!content.contains("UNAVAILABLE_PROVIDER_MUST_STAY_OUT"));
        assert!(
            content.find("USABLE_PROVIDER_GUIDANCE").unwrap()
                < content.find("CAPABILITY_CONSUMER").unwrap()
        );
        assert_eq!(
            usage_counts(&fixture),
            expected_usage(&["cap-consumer", "z-usable-provider"], round as u64 + 1)
        );
    }

    seed_pending_recovery(&fixture)?;
    let before = learning_snapshot(&fixture)?;
    let tracked = usage_counts(&fixture);
    for (id, block, diagnostic) in [
        (
            "missing-task",
            "missing-step",
            "missing-meta-capability-583104",
        ),
        ("cycle-task", "cycle-step", "cycle"),
        ("platform-task", "platform-step", "platform"),
    ] {
        write_meta(
            &fixture,
            vec![
                source_ref("cap-consumer", &["consumer-step"], true),
                source_ref(id, &[block], true),
            ],
        )?;
        for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
            let output = entry.run_with_options(&mut fixture, "2000", false, &["--deps", "full"]);
            assert!(
                !output.success,
                "{entry:?}: invalid required closure {id} must fail"
            );
            fixture.assert_output_contains(&output, diagnostic);
            assert!(!output.stdout.contains("CAPABILITY_CONSUMER"));
            assert_eq!(usage_counts(&fixture), tracked, "{entry:?}: {id}");
            assert_eq!(learning_snapshot(&fixture)?, before, "{entry:?}: {id}");
        }
    }
    Ok(())
}

#[test]
fn meta_contract_preserves_dependency_policies_and_the_complete_shared_budget() -> Result<()> {
    let mut shipping = source_spec(
        "a-shipping",
        &[
            ("ship-step", "SHIP_AFTER_PREFLIGHT"),
            ("policy-approval", "SHIPPING_APPROVAL_REQUIRED"),
        ],
    );
    shipping.sections[0].blocks[0].block_type = BlockType::Command;
    shipping.metadata.requires = vec!["shipping-preflight".into()];
    let mut preflight = source_spec(
        "z-preflight",
        &[
            ("preflight-base", "PREFLIGHT_FOUNDATION"),
            (
                "policy-verify",
                "::: requires preflight-base :::\nPREFLIGHT_VERIFICATION_REQUIRED",
            ),
            ("preflight-pitfall", "PREFLIGHT_FAILURE_CAUTION"),
        ],
    );
    preflight.sections[0].blocks[0].block_type = BlockType::Text;
    preflight.sections[0].blocks[2].block_type = BlockType::Pitfall;
    preflight.metadata.provides = vec!["shipping-preflight".into()];
    let mut fixture = setup_sources("meta_contract_dependencies", &[shipping, preflight])?;
    // The contract promotes this optional requested source; its providers must
    // become available to qualified contracts and remain attached to that root.
    write_meta(
        &fixture,
        vec![source_ref("a-shipping", &["ship-step"], false)],
    )?;
    fs::write(
        fixture.ms_root.join("contracts.json"),
        serde_json::to_vec_pretty(&serde_json::json!([{
            "id": "safe-shipping",
            "description": "Ship with prerequisite policies and failure guidance",
            "required_groups": ["pitfalls"],
            "mandatory_slices": ["a-shipping:ship-step", "z-preflight:policy-verify"]
        }]))?,
    )?;
    seed_learning(&fixture)?;
    let options = [
        "--deps",
        "full",
        "--contract-id",
        "safe-shipping",
        "--max-per-group",
        "16",
    ];
    let output = LoadEntry::Load.run_with_options(&mut fixture, "1000", false, &options);
    fixture.assert_success(&output, "satisfy contract with complete provider guidance");
    let json = output.json();
    let data = LoadEntry::Load.data(&json);
    assert_shared_budget(data, 1000);
    assert_eq!(
        data["source_skill_ids"],
        serde_json::json!(["a-shipping", "z-preflight"])
    );
    let content = data["content"].as_str().unwrap();
    for marker in [
        "PREFLIGHT_FOUNDATION",
        "PREFLIGHT_VERIFICATION_REQUIRED",
        "PREFLIGHT_FAILURE_CAUTION",
        "SHIPPING_APPROVAL_REQUIRED",
        "SHIP_AFTER_PREFLIGHT",
    ] {
        assert_eq!(content.matches(marker).count(), 1, "{marker}: {content}");
    }
    assert!(
        content.find("PREFLIGHT_FOUNDATION").unwrap()
            < content.find("PREFLIGHT_VERIFICATION_REQUIRED").unwrap()
    );
    assert!(
        content.find("PREFLIGHT_VERIFICATION_REQUIRED").unwrap()
            < content.find("SHIP_AFTER_PREFLIGHT").unwrap()
    );
    assert_eq!(
        usage_counts(&fixture),
        expected_usage(&["a-shipping", "z-preflight"], 1)
    );
    let before = learning_snapshot(&fixture)?;
    let insufficient = (data["tokens_used"].as_u64().unwrap() - 1).to_string();
    let rejected = LoadEntry::Load.run_with_options(&mut fixture, &insufficient, false, &options);
    assert!(
        !rejected.success,
        "mandatory source and provider content cannot be truncated"
    );
    assert!(!rejected.stdout.contains("SHIP_AFTER_PREFLIGHT"));
    assert_eq!(
        usage_counts(&fixture),
        expected_usage(&["a-shipping", "z-preflight"], 1)
    );
    assert_eq!(learning_snapshot(&fixture)?, before);
    Ok(())
}

#[test]
fn meta_aliases_use_complete_replacements_and_reject_unavailable_retired_sources() -> Result<()> {
    let mut consumer = source_spec(
        "a-alias-consumer",
        &[
            ("consumer-step", "ALIAS_CONSUMER_AFTER_PREREQUISITE"),
            ("conditioned-step", "ALIAS_CONDITION_GUIDANCE"),
        ],
    );
    consumer.metadata.requires = vec!["legacy-provider-shortcut".into()];
    let mut replacement = source_spec(
        "z-canonical-provider",
        &[("provider-step", "CANONICAL_REPLACEMENT_GUIDANCE")],
    );
    replacement.metadata.requires = vec!["replacement-foundation".into()];
    let mut retired = source_spec(
        "m-retired-provider",
        &[("legacy-step", "MERGED_LEGACY_GUIDANCE")],
    );
    retired.metadata.provides = vec!["replacement-capability".into()];
    let foundation = source_spec(
        "replacement-foundation",
        &[("foundation-step", "REPLACEMENT_REQUIRED_FOUNDATION")],
    );
    let mut competitor = source_spec(
        "a-competing-provider",
        &[("competitor-step", "COMPETING_CAPABILITY_MUST_STAY_OUT")],
    );
    competitor.metadata.provides = vec![
        "legacy-provider-shortcut".into(),
        "broken-meta-alias".into(),
        "cyclic-meta-alias".into(),
    ];
    let mut retired_alternative = source_spec(
        "a-retired-alternative",
        &[("alternative-step", "RETIRED_ALTERNATIVE_MUST_STAY_OUT")],
    );
    retired_alternative.metadata.provides = vec!["available-capability".into()];
    let mut active_alternative = source_spec(
        "z-active-alternative",
        &[("alternative-step", "ACTIVE_ALTERNATIVE_GUIDANCE")],
    );
    active_alternative.metadata.provides = vec!["available-capability".into()];
    let mut available_consumer = source_spec(
        "available-consumer",
        &[("available-step", "AVAILABLE_CONSUMER_GUIDANCE")],
    );
    available_consumer.metadata.requires = vec!["available-capability".into()];
    let mut broken_consumer = source_spec(
        "broken-alias-consumer",
        &[("broken-step", "BROKEN_ALIAS_CONSUMER_MUST_STAY_OUT")],
    );
    broken_consumer.metadata.requires = vec!["broken-meta-alias".into()];
    let mut cyclic_consumer = source_spec(
        "cyclic-alias-consumer",
        &[("cyclic-step", "CYCLIC_ALIAS_CONSUMER_MUST_STAY_OUT")],
    );
    cyclic_consumer.metadata.requires = vec!["cyclic-meta-alias".into()];
    let mut retired_consumer = source_spec(
        "retired-provider-consumer",
        &[("retired-step", "RETIRED_PROVIDER_CONSUMER_MUST_STAY_OUT")],
    );
    retired_consumer.metadata.requires = vec!["a-retired-alternative".into()];
    let mut fixture = setup_sources(
        "meta_canonical_aliases",
        &[
            consumer,
            replacement,
            retired,
            foundation,
            competitor,
            retired_alternative,
            active_alternative,
            available_consumer,
            broken_consumer,
            cyclic_consumer,
            retired_consumer,
        ],
    )?;
    let output = fixture.run_ms(&[
        "--robot",
        "alias",
        "add",
        "legacy-provider-shortcut",
        "--target",
        "m-retired-provider",
    ]);
    fixture.assert_success(&output, "create the reference before retirement");
    let output = fixture.run_ms(&[
        "--robot",
        "dedup",
        "merge",
        "z-canonical-provider",
        "m-retired-provider",
    ]);
    fixture.assert_success(&output, "publish the complete replacement package");
    {
        let connection = rusqlite::Connection::open(fixture.ms_root.join("ms.db")).unwrap();
        connection
            .execute(
                "UPDATE skills SET is_deprecated = 1, deprecation_reason = ? WHERE id = ?",
                rusqlite::params!["Retired without replacement", "a-retired-alternative"],
            )
            .unwrap();
        // Current alias commands prevent these states. Simulate legacy registry
        // records to verify that loading refuses them before any usage is recorded.
        connection
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .unwrap();
        for (alias, target) in [
            ("broken-meta-alias", "missing-meta-alias-target"),
            ("cyclic-meta-alias", "cyclic-meta-alias-next"),
            ("cyclic-meta-alias-next", "cyclic-meta-alias"),
        ] {
            connection
                .execute(
                    "INSERT INTO skill_aliases (alias, skill_id, alias_type, created_at) VALUES (?, ?, ?, ?)",
                    rusqlite::params![alias, target, "legacy", "2026-01-01T00:00:00Z"],
                )
                .unwrap();
        }
    }
    let mut inactive_broken = source_ref("broken-meta-alias", &["missing-step"], true);
    inactive_broken.conditions.push(SliceCondition::FileExists {
        value: "never-enable-broken-meta-alias.flag".into(),
    });
    let mut alias_conditioned = source_ref("a-alias-consumer", &["conditioned-step"], true);
    alias_conditioned
        .conditions
        .push(SliceCondition::DependsOn {
            skill_id: "legacy-provider-shortcut".into(),
            slice_id: "provider-step".into(),
        });
    write_meta(
        &fixture,
        vec![
            source_ref("a-alias-consumer", &["consumer-step"], true),
            source_ref("available-consumer", &["available-step"], true),
            source_ref("m-retired-provider", &["provider-step"], true),
            source_ref("legacy-provider-shortcut", &["provider-step"], true),
            source_ref("z-canonical-provider", &["provider-step"], true),
            source_ref("a-retired-alternative", &["alternative-step"], false),
            alias_conditioned,
            inactive_broken,
        ],
    )?;
    seed_learning(&fixture)?;
    let canonical_ids = [
        "a-alias-consumer",
        "available-consumer",
        "replacement-foundation",
        "z-active-alternative",
        "z-canonical-provider",
    ];
    for (round, entry) in [LoadEntry::Load, LoadEntry::MetaLoad]
        .into_iter()
        .enumerate()
    {
        let output = entry.run_with_options(&mut fixture, "2000", false, &["--deps", "full"]);
        fixture.assert_success(
            &output,
            "load one canonical replacement through all references",
        );
        let json = output.json();
        let data = entry.data(&json);
        assert_shared_budget(data, 2000);
        assert_eq!(data["source_skill_ids"], serde_json::json!(canonical_ids));
        let content = data["content"].as_str().unwrap();
        for marker in [
            "REPLACEMENT_REQUIRED_FOUNDATION",
            "CANONICAL_REPLACEMENT_GUIDANCE",
            "MERGED_LEGACY_GUIDANCE",
            "ALIAS_CONSUMER_AFTER_PREREQUISITE",
            "ALIAS_CONDITION_GUIDANCE",
            "ACTIVE_ALTERNATIVE_GUIDANCE",
            "AVAILABLE_CONSUMER_GUIDANCE",
        ] {
            assert_eq!(content.matches(marker).count(), 1, "{marker}: {content}");
        }
        assert!(!content.contains("COMPETING_CAPABILITY_MUST_STAY_OUT"));
        assert!(!content.contains("RETIRED_ALTERNATIVE_MUST_STAY_OUT"));
        assert!(
            content.find("REPLACEMENT_REQUIRED_FOUNDATION").unwrap()
                < content.find("CANONICAL_REPLACEMENT_GUIDANCE").unwrap()
        );
        assert!(
            content.find("CANONICAL_REPLACEMENT_GUIDANCE").unwrap()
                < content.find("ALIAS_CONSUMER_AFTER_PREREQUISITE").unwrap()
        );
        assert!(
            content.find("ACTIVE_ALTERNATIVE_GUIDANCE").unwrap()
                < content.find("AVAILABLE_CONSUMER_GUIDANCE").unwrap()
        );
        assert!(json["warnings"].as_array().unwrap().iter().any(|warning| {
            warning.as_str().is_some_and(|warning| {
                warning.contains("deprecated")
                    && warning.contains("m-retired-provider")
                    && warning.contains("z-canonical-provider")
            })
        }));
        assert_eq!(
            usage_counts(&fixture),
            expected_usage(&canonical_ids, round as u64 + 1)
        );
    }

    seed_pending_recovery(&fixture)?;
    let before = learning_snapshot(&fixture)?;
    let tracked = usage_counts(&fixture);
    fs::write(
        fixture.ms_root.join("contracts.json"),
        serde_json::to_vec_pretty(&serde_json::json!([{
            "id": "legacy-contract",
            "description": "Preserve saved contract references after merging a provider",
            "required_groups": [],
            "mandatory_slices": [
                "legacy-provider-shortcut:provider-step",
                "m-retired-provider:legacy-step"
            ]
        }]))?,
    )?;
    let output = LoadEntry::Load.run_with_options(
        &mut fixture,
        "2000",
        true,
        &[
            "--deps",
            "full",
            "--contract-id",
            "legacy-contract",
            "--max-per-group",
            "16",
        ],
    );
    fixture.assert_success(
        &output,
        "normalize saved contract source references after a merge",
    );
    let json = output.json();
    let data = LoadEntry::Load.data(&json);
    assert_eq!(data["source_skill_ids"], serde_json::json!(canonical_ids));
    assert_shared_budget(data, 2000);
    let content = data["content"].as_str().unwrap();
    for marker in [
        "CANONICAL_REPLACEMENT_GUIDANCE",
        "MERGED_LEGACY_GUIDANCE",
        "REPLACEMENT_REQUIRED_FOUNDATION",
    ] {
        assert_eq!(content.matches(marker).count(), 1, "{marker}: {content}");
    }
    assert_eq!(usage_counts(&fixture), tracked);
    assert_eq!(learning_snapshot(&fixture)?, before);
    for (source, block) in [
        ("a-retired-alternative", "alternative-step"),
        ("broken-meta-alias", "missing-step"),
        ("cyclic-meta-alias", "missing-step"),
        ("broken-alias-consumer", "broken-step"),
        ("cyclic-alias-consumer", "cyclic-step"),
        ("retired-provider-consumer", "retired-step"),
    ] {
        write_meta(
            &fixture,
            vec![
                source_ref("a-alias-consumer", &["consumer-step"], true),
                source_ref(source, &[block], true),
            ],
        )?;
        for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
            let output = entry.run_with_options(&mut fixture, "2000", false, &["--deps", "full"]);
            assert!(
                !output.success,
                "{entry:?}: unavailable required reference {source} must fail"
            );
            assert!(!output.stdout.contains("ALIAS_CONSUMER_AFTER_PREREQUISITE"));
            assert!(!output.stdout.contains("COMPETING_CAPABILITY_MUST_STAY_OUT"));
            assert_eq!(usage_counts(&fixture), tracked, "{entry:?}: {source}");
            assert_eq!(learning_snapshot(&fixture)?, before, "{entry:?}: {source}");
        }
    }
    Ok(())
}
