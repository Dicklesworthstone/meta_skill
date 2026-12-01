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
        let mut args = match self {
            Self::Load => vec!["--robot", "load", KIT, "--pack", budget],
            Self::MetaLoad => vec!["--robot", "meta", "load", KIT, "--budget", budget],
        };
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
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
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
fn meta_no_track_preserves_usage_models_and_pending_recovery() -> Result<()> {
    let mut fixture = setup_tracking_fixture("meta_no_track")?;
    seed_learning(&fixture)?;
    seed_pending_recovery(&fixture)?;
    let before = learning_snapshot(&fixture)?;

    for entry in [LoadEntry::Load, LoadEntry::MetaLoad] {
        let output = entry.run(&mut fixture, "200", true);
        fixture.assert_success(&output, "load meta-skill without tracking");
        assert_disclosed_sources(entry, &output);
        assert!(usage_counts(&fixture).is_empty());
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
