//! Rule-level observations bound to the exact content delivered in a tracked load.
//!
//! Whole-skill outcomes are deliberately independent: a successful task does
//! not establish that every rule was seen, followed, or useful.

use std::collections::{BTreeMap, HashMap, HashSet};

use fsqlite::compat::{OptionalExtension, RowExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app::AppContext;
use crate::core::skill::{SkillSlice, SliceType};
use crate::core::{SkillSlicer, SkillSpec};
use crate::error::{MsError, Result};
use crate::ms_params as params;
use crate::storage::{ConnectionExt, Database};

use super::learning::{FeedbackTarget, LearningGuard};
use super::tracking::resolve_session_id;

/// The identity of a complete rule actually disclosed to an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleExposure {
    pub rule_id: String,
    pub content_hash: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RuleOutcomeResult {
    pub skill_id: String,
    pub rule_id: String,
    pub usage_id: String,
    pub session_id: Option<String>,
    pub content_hash: String,
    pub success: bool,
    pub followed: bool,
    pub replayed: bool,
}

/// Counts remain separate for each content and applicability snapshot.
#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct RuleOutcomeStats {
    pub rule_id: String,
    pub content_hash: String,
    pub successful: u64,
    pub failed: u64,
    pub not_followed: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RuleCalibration {
    pub rule_id: String,
    pub content_hash: String,
    pub strength: f64,
    pub sample_count: u64,
    pub updated_at: String,
}

fn invalid(message: impl Into<String>) -> MsError {
    MsError::ValidationFailed(message.into())
}

fn valid_hash(hash: &str) -> bool {
    hash.strip_prefix("rule-v1:").is_some_and(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

pub(crate) fn validate_exposures(exposures: &[RuleExposure]) -> Result<()> {
    let mut ids = HashSet::new();
    for exposure in exposures {
        if exposure.rule_id.trim().is_empty()
            || !ids.insert(exposure.rule_id.as_str())
            || !valid_hash(&exposure.content_hash)
        {
            return Err(invalid(
                "rule exposure contains an empty or duplicate ID or an invalid content identity",
            ));
        }
    }
    Ok(())
}

/// Hash only semantic material. Packing weights and estimates are derived
/// state and must never change the identity of an observed instruction.
pub(crate) fn exposure_from_slice(spec: &SkillSpec, slice: &SkillSlice) -> Result<RuleExposure> {
    if slice.id.trim().is_empty()
        || !matches!(slice.slice_type, SliceType::Rule | SliceType::Policy)
    {
        return Err(invalid(
            "only complete, identified rule or policy slices can be observed",
        ));
    }
    let identity = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "skill_id": spec.metadata.id,
        "skill_requires": spec.metadata.requires,
        "platforms": spec.metadata.platforms,
        "rule_id": slice.id,
        "type": slice.slice_type,
        "content": slice.content,
        "condition": slice.condition,
        "requires": slice.requires,
        "section_title": slice.section_title,
    }))?;
    Ok(RuleExposure {
        rule_id: slice.id.clone(),
        content_hash: format!("rule-v1:{}", hex::encode(Sha256::digest(identity))),
    })
}

/// Capture only the exact rule IDs retained by disclosure. Unknown, ambiguous,
/// or non-rule IDs are errors; partial summaries cannot become observations.
pub(crate) fn capture_exposures(spec: &SkillSpec, ids: &[String]) -> Result<Vec<RuleExposure>> {
    let mut wanted = HashSet::new();
    for id in ids {
        if id.trim().is_empty() || !wanted.insert(id.as_str()) {
            return Err(invalid("disclosed rule IDs must be nonempty and unique"));
        }
    }
    let mut found = HashMap::new();
    for slice in SkillSlicer::slice(spec).slices {
        if wanted.contains(slice.id.as_str()) {
            let exposure = exposure_from_slice(spec, &slice)?;
            if found.insert(slice.id.clone(), exposure).is_some() {
                return Err(invalid(format!("rule ID '{}' is ambiguous", slice.id)));
            }
        }
    }
    ids.iter()
        .map(|id| {
            found
                .remove(id)
                .ok_or_else(|| invalid(format!("disclosed rule '{id}' is missing from the skill")))
        })
        .collect()
}

/// Record an explicit observation against an immutable load receipt. No
/// whole-skill outcome, feedback, or recommendation reward is inferred.
pub(crate) fn record_rule_outcome(
    ctx: &AppContext,
    skill: &str,
    rule_id: &str,
    success: bool,
    followed: bool,
    target: FeedbackTarget<'_>,
) -> Result<RuleOutcomeResult> {
    let usage_id = target
        .usage_id
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| {
            invalid("a rule outcome requires the exact --usage receipt from its load")
        })?;
    if rule_id.trim().is_empty() {
        return Err(invalid("rule ID cannot be empty"));
    }
    let _guard = LearningGuard::acquire(ctx)?;
    let skill_id = super::learning::resolve_skill_id(ctx, skill, Some(usage_id))?;
    let session_id = resolve_session_id(target.session_id)?;
    let receipt = ctx
        .db
        .get_usage_receipt(usage_id)?
        .ok_or_else(|| invalid(format!("usage receipt not found: {usage_id}")))?;
    if receipt.skill_id != skill_id {
        return Err(invalid(format!(
            "usage receipt '{usage_id}' belongs to '{}' instead of '{skill_id}'",
            receipt.skill_id
        )));
    }
    if session_id.is_some() && receipt.session_id != session_id {
        return Err(invalid(format!(
            "usage receipt '{usage_id}' does not belong to the requested session"
        )));
    }
    let raw = receipt.rule_exposures_json.as_deref().ok_or_else(|| {
        invalid("this older usage receipt did not capture rule exposure; load the skill again")
    })?;
    let exposures: Vec<RuleExposure> = serde_json::from_str(raw)
        .map_err(|err| invalid(format!("invalid rule exposure in usage receipt: {err}")))?;
    validate_exposures(&exposures)?;
    let exposure = exposures
        .iter()
        .find(|exposure| exposure.rule_id == rule_id)
        .ok_or_else(|| {
            invalid(format!(
                "rule '{rule_id}' was not completely disclosed in usage '{usage_id}'"
            ))
        })?;
    let outcome_json = serde_json::to_string(&success)?;
    let replayed = ctx.db.with_transaction(|db| {
        let existing: Option<(String, String, i64, String)> = db
            .conn()
            .query_row_map(
                "SELECT skill_id, content_hash, followed, outcome FROM rule_outcomes
                 WHERE usage_receipt_id = ? AND rule_id = ?",
                params![usage_id, rule_id],
                |row| {
                    Ok((
                        row.get_typed(0)?,
                        row.get_typed(1)?,
                        row.get_typed(2)?,
                        row.get_typed(3)?,
                    ))
                },
            )
            .optional()?;
        if let Some((existing_skill, existing_hash, existing_followed, existing_outcome)) = existing {
            if existing_skill != skill_id
                || existing_hash != exposure.content_hash
                || existing_followed != i64::from(followed)
                || existing_outcome != outcome_json
            {
                return Err(invalid(
                    "this rule in this usage already has a different outcome; use a new tracked load for a new observation",
                ));
            }
            return Ok(true);
        }
        db.conn().execute_compat(
            "INSERT INTO rule_outcomes (id, skill_id, rule_id, session_id, followed, outcome,
                created_at, usage_receipt_id, content_hash) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                uuid::Uuid::new_v4().to_string(),
                skill_id,
                rule_id,
                receipt.session_id.as_deref().unwrap_or(""),
                i64::from(followed),
                outcome_json,
                chrono::Utc::now().to_rfc3339(),
                usage_id,
                exposure.content_hash,
            ],
        )?;
        Ok(false)
    })?;
    Ok(RuleOutcomeResult {
        skill_id,
        rule_id: rule_id.to_owned(),
        usage_id: usage_id.to_owned(),
        session_id: receipt.session_id,
        content_hash: exposure.content_hash.clone(),
        success,
        followed,
        replayed,
    })
}

pub(crate) fn outcome_stats(db: &Database, skill_id: &str) -> Result<Vec<RuleOutcomeStats>> {
    let rows: Vec<(String, String, i64, String, i64)> = db.conn().query_map_collect(
        "SELECT rule_id, content_hash, followed, outcome, COUNT(*) FROM rule_outcomes
         WHERE skill_id = ? AND usage_receipt_id IS NOT NULL AND content_hash IS NOT NULL
         GROUP BY rule_id, content_hash, followed, outcome",
        params![skill_id],
        |row| {
            Ok((
                row.get_typed(0)?,
                row.get_typed(1)?,
                row.get_typed(2)?,
                row.get_typed(3)?,
                row.get_typed(4)?,
            ))
        },
    )?;
    let mut totals = BTreeMap::new();
    for (rule_id, content_hash, followed, outcome, count) in rows {
        if rule_id.trim().is_empty() || !valid_hash(&content_hash) || !matches!(followed, 0 | 1) {
            return Err(invalid(
                "stored rule outcome has an invalid identity or followed signal",
            ));
        }
        let success: bool = serde_json::from_str(&outcome)
            .map_err(|error| invalid(format!("invalid stored rule outcome: {error}")))?;
        let count = u64::try_from(count).map_err(|_| invalid("invalid rule observation count"))?;
        let stats = totals
            .entry((rule_id.clone(), content_hash.clone()))
            .or_insert_with(|| RuleOutcomeStats {
                rule_id,
                content_hash,
                ..Default::default()
            });
        if followed == 0 {
            stats.not_followed += count;
        } else if success {
            stats.successful += count;
        } else {
            stats.failed += count;
        }
    }
    Ok(totals.into_values().collect())
}

fn validate_calibration(record: &RuleCalibration) -> Result<()> {
    if record.rule_id.trim().is_empty()
        || !valid_hash(&record.content_hash)
        || !record.strength.is_finite()
        || !(0.0..=1.0).contains(&record.strength)
        || record.sample_count == 0
        || i64::try_from(record.sample_count).is_err()
        || chrono::DateTime::parse_from_rfc3339(&record.updated_at).is_err()
    {
        return Err(invalid(
            "invalid calibrated rule weight or observation count",
        ));
    }
    Ok(())
}

pub(crate) fn calibrations(db: &Database, skill_id: &str) -> Result<Vec<RuleCalibration>> {
    let rows: Vec<(String, String, f64, i64, String)> = db.conn().query_map_collect(
        "SELECT rule_id, content_hash, strength, sample_count, updated_at FROM skill_rules
         WHERE skill_id = ? AND content_hash IS NOT NULL ORDER BY rule_id",
        params![skill_id],
        |row| {
            Ok((
                row.get_typed(0)?,
                row.get_typed(1)?,
                row.get_typed(2)?,
                row.get_typed(3)?,
                row.get_typed(4)?,
            ))
        },
    )?;
    rows.into_iter()
        .map(
            |(rule_id, content_hash, strength, sample_count, updated_at)| {
                let record = RuleCalibration {
                    rule_id,
                    content_hash,
                    strength,
                    sample_count: u64::try_from(sample_count)
                        .map_err(|_| invalid("invalid stored rule calibration count"))?,
                    updated_at,
                };
                validate_calibration(&record)?;
                Ok(record)
            },
        )
        .collect()
}

/// Replace one skill's complete calibration set atomically. Validate the whole
/// collection before removing any previous values. Callers hold LearningGuard
/// while deriving these records from the current rule content and observations.
pub(crate) fn store_calibrations(
    db: &Database,
    skill_id: &str,
    records: &[RuleCalibration],
) -> Result<()> {
    let mut ids = HashSet::new();
    for record in records {
        validate_calibration(record)?;
        if !ids.insert(record.rule_id.as_str()) {
            return Err(invalid("calibrated rule IDs must be unique"));
        }
    }
    db.with_transaction(|db| {
        if db.get_skill(skill_id)?.is_none() {
            return Err(MsError::SkillNotFound(skill_id.to_owned()));
        }
        db.conn().execute_compat(
            "DELETE FROM skill_rules WHERE skill_id = ?",
            params![skill_id],
        )?;
        for record in records {
            db.conn().execute_compat(
                "INSERT INTO skill_rules (skill_id, rule_id, strength, updated_at, content_hash,
                    sample_count) VALUES (?, ?, ?, ?, ?, ?)",
                params![
                    skill_id,
                    record.rule_id,
                    record.strength,
                    record.updated_at,
                    record.content_hash,
                    i64::try_from(record.sample_count)
                        .map_err(|_| invalid("rule observation count is too large"))?,
                ],
            )?;
        }
        Ok(())
    })
}

/// Return multipliers only when the current effective rule still matches its
/// calibration. Stale versions and unrelated stored IDs cannot affect packing.
pub(crate) fn calibrated_weights(db: &Database, spec: &SkillSpec) -> Result<HashMap<String, f32>> {
    let records = calibrations(db, &spec.metadata.id)?;
    if records.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<_> = SkillSlicer::slice(spec)
        .slices
        .into_iter()
        .filter(|slice| matches!(slice.slice_type, SliceType::Rule | SliceType::Policy))
        .map(|slice| slice.id)
        .collect();
    let current: HashMap<_, _> = capture_exposures(spec, &ids)?
        .into_iter()
        .map(|exposure| (exposure.rule_id, exposure.content_hash))
        .collect();
    Ok(records
        .into_iter()
        .filter(|record| current.get(&record.rule_id) == Some(&record.content_hash))
        .map(|record| (record.rule_id, (0.5 + record.strength) as f32))
        .collect())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::cli::OutputFormat;
    use crate::core::{BlockType, SkillBlock, SkillSection};
    use crate::storage::sqlite::{SkillLoadRecord, SkillRecord};
    use crate::suggestions::learning::{LoadObservation, UsageReceipt, record_load};

    fn specification() -> SkillSpec {
        let mut spec = SkillSpec::new("subject", "Observed rules");
        spec.metadata.description = "Rule-level feedback fixture".into();
        spec.sections.push(SkillSection {
            id: "instructions".into(),
            title: "Instructions".into(),
            blocks: vec![
                SkillBlock {
                    id: "check-tests".into(),
                    block_type: BlockType::Rule,
                    content: "Run the relevant tests before publishing changes.".into(),
                },
                SkillBlock {
                    id: "policy-preserve".into(),
                    block_type: BlockType::Rule,
                    content: "Preserve unrelated work.".into(),
                },
                SkillBlock {
                    id: "context".into(),
                    block_type: BlockType::Text,
                    content: "These instructions apply to local development.".into(),
                },
            ],
        });
        spec
    }

    fn fixture() -> (tempfile::TempDir, AppContext, SkillSpec) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ctx = AppContext {
            ms_root: root.to_path_buf(),
            config_path: root.join("config.toml"),
            config: crate::config::Config::default(),
            db: Arc::new(Database::open(root.join("ms.db")).unwrap()),
            git: Arc::new(crate::storage::GitArchive::open(root.join("archive")).unwrap()),
            search: Arc::new(crate::search::SearchIndex::open_in_memory().unwrap()),
            cache: Arc::new(crate::search::CacheLayer::new()),
            robot_mode: true,
            output_format: OutputFormat::Json,
            verbosity: 0,
            search_readonly_preferred: false,
        };
        let spec = specification();
        let now = chrono::Utc::now().to_rfc3339();
        ctx.db
            .upsert_skill(&SkillRecord {
                id: spec.metadata.id.clone(),
                name: spec.metadata.name.clone(),
                description: spec.metadata.description.clone(),
                version: Some(spec.metadata.version.clone()),
                author: None,
                source_path: "subject/SKILL.md".into(),
                source_layer: "project".into(),
                git_remote: None,
                git_commit: None,
                content_hash: crate::storage::tx::compute_content_hash(&spec).unwrap(),
                body: crate::core::spec_lens::compile_markdown(&spec),
                metadata_json: serde_json::to_string(&spec.metadata).unwrap(),
                assets_json: "{}".into(),
                token_count: 40,
                quality_score: 0.5,
                indexed_at: now.clone(),
                modified_at: now,
                is_deprecated: false,
                deprecation_reason: None,
            })
            .unwrap();
        (dir, ctx, spec)
    }

    fn receipt(ctx: &AppContext, spec: &SkillSpec, ids: &[&str]) -> UsageReceipt {
        let ids = ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        let exposures = capture_exposures(spec, &ids).unwrap();
        record_load(
            ctx,
            LoadObservation {
                skill_id: &spec.metadata.id,
                project_path: Some("/project"),
                disclosure_level: 3,
                experiment_id: None,
                variant_id: None,
                context: None,
                session_id: Some("test-agent"),
                learn_from_selection: false,
                rule_exposures: &exposures,
                disclosure_key: None,
                assignment: None,
            },
        )
        .unwrap()
    }

    fn target(receipt: &UsageReceipt) -> FeedbackTarget<'_> {
        FeedbackTarget {
            session_id: Some("test-agent"),
            usage_id: Some(&receipt.usage_id),
        }
    }

    fn calibration(exposure: &RuleExposure) -> RuleCalibration {
        RuleCalibration {
            rule_id: exposure.rule_id.clone(),
            content_hash: exposure.content_hash.clone(),
            strength: 6.0 / 7.0,
            sample_count: 5,
            updated_at: chrono::Utc::now().to_rfc3339(),
        }
    }

    #[test]
    fn identities_follow_instruction_and_applicability_but_not_packing_weights() {
        let spec = specification();
        let mut slice = SkillSlicer::slice(&spec).slices.remove(0);
        let original = exposure_from_slice(&spec, &slice).unwrap();
        slice.utility_score = 0.1;
        slice.token_estimate = 999;
        assert_eq!(exposure_from_slice(&spec, &slice).unwrap(), original);

        slice.content.push_str(" Also inspect failures.");
        assert_ne!(exposure_from_slice(&spec, &slice).unwrap(), original);
        let slice = SkillSlicer::slice(&spec).slices.remove(0);
        let mut changed_scope = spec.clone();
        changed_scope.metadata.platforms.push("linux".into());
        assert_ne!(
            exposure_from_slice(&changed_scope, &slice).unwrap(),
            original
        );
        let mut changed_requires = spec.clone();
        changed_requires.metadata.requires.push("setup".into());
        assert_ne!(
            exposure_from_slice(&changed_requires, &slice).unwrap(),
            original
        );
        let mut changed_slice = slice.clone();
        changed_slice.requires.push("prerequisite-rule".into());
        assert_ne!(
            exposure_from_slice(&spec, &changed_slice).unwrap(),
            original
        );
    }

    #[test]
    fn capture_requires_exact_unique_rule_ids_and_supports_policies() {
        let mut spec = specification();
        let ids = vec!["check-tests".into(), "policy-preserve".into()];
        let exposures = capture_exposures(&spec, &ids).unwrap();
        assert_eq!(exposures.len(), 2);
        assert_eq!(exposures[0].rule_id, "check-tests");
        assert_eq!(exposures[1].rule_id, "policy-preserve");
        assert!(capture_exposures(&spec, &[]).unwrap().is_empty());
        for ids in [
            vec!["check-tests".into(), "check-tests".into()],
            vec!["missing".into()],
            vec!["context".into()],
        ] {
            assert!(capture_exposures(&spec, &ids).is_err());
        }
        let duplicate = spec.sections[0].blocks[0].clone();
        spec.sections[0].blocks.push(duplicate);
        assert!(capture_exposures(&spec, &["check-tests".into()]).is_err());
    }

    #[test]
    fn exact_rule_outcomes_replay_once_without_changing_skill_feedback() {
        let (_dir, ctx, spec) = fixture();
        let receipt = receipt(&ctx, &spec, &["check-tests"]);
        let first =
            record_rule_outcome(&ctx, "subject", "check-tests", true, true, target(&receipt))
                .unwrap();
        assert!(!first.replayed);
        let replay =
            record_rule_outcome(&ctx, "subject", "check-tests", true, true, target(&receipt))
                .unwrap();
        assert!(replay.replayed);
        assert_eq!(replay.content_hash, first.content_hash);
        assert!(
            record_rule_outcome(
                &ctx,
                "subject",
                "check-tests",
                false,
                true,
                target(&receipt),
            )
            .is_err()
        );
        assert!(
            record_rule_outcome(
                &ctx,
                "subject",
                "policy-preserve",
                true,
                true,
                target(&receipt),
            )
            .is_err()
        );

        let stats = outcome_stats(&ctx.db, "subject").unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(
            (stats[0].successful, stats[0].failed, stats[0].not_followed),
            (1, 0, 0)
        );
        let stored = ctx
            .db
            .get_usage_receipt(&receipt.usage_id)
            .unwrap()
            .unwrap();
        assert!(stored.success.is_none());
        assert!(stored.outcome_id.is_none());
        assert!(stored.feedback_id.is_none());
        assert_eq!(ctx.db.count_skill_feedback("subject").unwrap(), 0);
        assert!(!ctx.ms_root.join("contextual_bandit.json").exists());
        assert!(!ctx.ms_root.join("bandit.json").exists());
    }

    #[test]
    fn observations_require_the_receipt_owner_session_and_recorded_exposure() {
        let (_dir, ctx, spec) = fixture();
        let receipt = receipt(&ctx, &spec, &["check-tests"]);
        assert!(
            record_rule_outcome(
                &ctx,
                "subject",
                "check-tests",
                true,
                true,
                FeedbackTarget::default(),
            )
            .is_err()
        );
        let wrong_session = FeedbackTarget {
            session_id: Some("other-agent"),
            usage_id: Some(&receipt.usage_id),
        };
        assert!(
            record_rule_outcome(&ctx, "subject", "check-tests", true, true, wrong_session,)
                .is_err()
        );
        let mut other = ctx.db.get_skill("subject").unwrap().unwrap();
        other.id = "other".into();
        ctx.db.upsert_skill(&other).unwrap();
        assert!(
            record_rule_outcome(&ctx, "other", "check-tests", true, true, target(&receipt),)
                .is_err()
        );

        let legacy = SkillLoadRecord {
            id: "old-load".into(),
            skill_id: "subject".into(),
            session_id: Some("test-agent".into()),
            project_path: None,
            used_at: chrono::Utc::now().to_rfc3339(),
            disclosure_level: 4,
            experiment_id: None,
            variant_id: None,
            context_json: None,
            signal_attribution_json: None,
            rule_exposures_json: None,
            disclosure_key: None,
            assignment: None,
        };
        ctx.db.store_skill_load(&legacy).unwrap();
        let error = record_rule_outcome(
            &ctx,
            "subject",
            "check-tests",
            true,
            true,
            FeedbackTarget {
                session_id: Some("test-agent"),
                usage_id: Some("old-load"),
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("older usage receipt"));
        assert!(outcome_stats(&ctx.db, "subject").unwrap().is_empty());
    }

    #[test]
    fn not_followed_is_not_a_rule_success_or_failure_and_versions_stay_separate() {
        let (_dir, ctx, mut spec) = fixture();
        let original = receipt(&ctx, &spec, &["check-tests"]);
        record_rule_outcome(
            &ctx,
            "subject",
            "check-tests",
            false,
            false,
            target(&original),
        )
        .unwrap();
        let first = outcome_stats(&ctx.db, "subject").unwrap().remove(0);
        assert_eq!(
            (first.successful, first.failed, first.not_followed),
            (0, 0, 1)
        );

        spec.sections[0].blocks[0].content =
            "Run targeted tests and inspect their failures.".into();
        let revised = receipt(&ctx, &spec, &["check-tests"]);
        record_rule_outcome(&ctx, "subject", "check-tests", true, true, target(&revised)).unwrap();
        let stats = outcome_stats(&ctx.db, "subject").unwrap();
        assert_eq!(stats.len(), 2);
        assert_eq!(stats.iter().map(|stat| stat.successful).sum::<u64>(), 1);
        assert_eq!(stats.iter().map(|stat| stat.not_followed).sum::<u64>(), 1);
        assert_ne!(stats[0].content_hash, stats[1].content_hash);
    }

    #[test]
    fn calibration_is_atomic_and_only_changes_matching_current_rules() {
        let (_dir, ctx, mut spec) = fixture();
        let exposure = capture_exposures(&spec, &["check-tests".into()])
            .unwrap()
            .remove(0);
        let record = calibration(&exposure);
        store_calibrations(&ctx.db, "subject", &[record.clone()]).unwrap();
        let weights = calibrated_weights(&ctx.db, &spec).unwrap();
        assert!((weights["check-tests"] - (0.5 + 6.0 / 7.0)).abs() < 0.00001);
        assert!(!weights.contains_key("policy-preserve"));

        let mut invalid = record.clone();
        invalid.rule_id = "policy-preserve".into();
        invalid.strength = f64::NAN;
        assert!(store_calibrations(&ctx.db, "subject", &[record.clone(), invalid]).is_err());
        assert_eq!(
            calibrations(&ctx.db, "subject").unwrap(),
            vec![record.clone()]
        );
        assert!(store_calibrations(&ctx.db, "subject", &[record.clone(), record]).is_err());

        spec.sections[0].blocks[0]
            .content
            .push_str(" Recheck after any fix.");
        assert!(calibrated_weights(&ctx.db, &spec).unwrap().is_empty());
        assert_eq!(calibrations(&ctx.db, "subject").unwrap().len(), 1);
        store_calibrations(&ctx.db, "subject", &[]).unwrap();
        assert!(calibrations(&ctx.db, "subject").unwrap().is_empty());
    }

    #[test]
    fn deleting_a_skill_clears_rule_judgments_before_their_usage_receipts() {
        let (_dir, ctx, spec) = fixture();
        let receipt = receipt(&ctx, &spec, &["check-tests"]);
        record_rule_outcome(&ctx, "subject", "check-tests", true, true, target(&receipt)).unwrap();
        ctx.db.delete_skill("subject").unwrap();
        assert!(
            ctx.db
                .get_usage_receipt(&receipt.usage_id)
                .unwrap()
                .is_none()
        );
        assert!(outcome_stats(&ctx.db, "subject").unwrap().is_empty());
    }
}
