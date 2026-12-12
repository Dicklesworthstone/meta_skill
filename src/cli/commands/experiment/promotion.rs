//! Materialize the recorded winning variant as an independently usable skill.
//!
//! A durable experiment event carries the complete package before publication.
//! Retrying an interrupted promotion uses that frozen package, even after the
//! donor changes, and never overwrites another skill or a later authoring edit.

use clap::Args;
use serde::{Deserialize, Serialize};

use super::{
    ExperimentVariant, get_experiment, loaded_variant_skill, recorded_winner,
    resolved_variant_spec, scoped_block, substitute_slice, validate_variant_content,
    variants_for_experiment,
};
use crate::app::AppContext;
use crate::cli::output::{HumanLayout, OutputFormat, emit_json};
use crate::core::assets::AssetSnapshot;
use crate::core::skill::{BlockType, SkillEvidenceIndex, SkillSpec};
use crate::core::spec_lens::compile_markdown;
use crate::error::{MsError, Result};
use crate::storage::sqlite::{ExperimentEventRecord, ExperimentRecord};
use crate::storage::{GlobalLock, TxManager};

#[derive(Args, Debug)]
pub struct ExperimentPromoteArgs {
    /// Concluded experiment whose recorded winner will be published
    pub experiment_id: String,

    /// New skill ID for the winning package
    #[arg(long = "as")]
    pub skill_id: String,

    /// Preview the complete winning skill without publishing it
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PromotionPlan {
    format_version: u32,
    experiment_id: String,
    variant_id: String,
    source_skill_id: String,
    source_content_hash: String,
    scope: String,
    scope_id: Option<String>,
    spec: SkillSpec,
    assets: AssetSnapshot,
    evidence: SkillEvidenceIndex,
}

struct PromotionResult {
    plan: PromotionPlan,
    already_promoted: bool,
    event: Option<ExperimentEventRecord>,
}

pub(super) fn run(ctx: &AppContext, args: &ExperimentPromoteArgs) -> Result<()> {
    let result = promote(ctx, args)?;
    let plan = &result.plan;
    if ctx.output_format != OutputFormat::Human {
        return emit_json(&serde_json::json!({
            "status": "ok",
            "dry_run": args.dry_run,
            "already_promoted": result.already_promoted,
            "experiment_id": plan.experiment_id,
            "winner": plan.variant_id,
            "skill_id": plan.spec.metadata.id,
            "source_skill_id": plan.source_skill_id,
            "source_content_hash": plan.source_content_hash,
            "scope": plan.scope,
            "scope_id": plan.scope_id,
            "spec": plan.spec,
            "assets": plan.assets.metadata(),
            "evidence": plan.evidence,
            "event": result.event,
        }));
    }

    let mut layout = HumanLayout::new();
    layout
        .title(if args.dry_run {
            "Experiment Promotion Preview"
        } else {
            "Experiment Winner Promoted"
        })
        .kv("Experiment", &plan.experiment_id)
        .kv("Winner", &plan.variant_id)
        .kv("New skill", &plan.spec.metadata.id)
        .kv("Source", &plan.source_skill_id)
        .kv("Scope", &plan.scope)
        .kv("Pinned content", &plan.source_content_hash)
        .kv("Companion files", &plan.assets.files.len().to_string());
    if result.already_promoted {
        layout.kv("Publication", "Already published; package verified");
    }
    if args.dry_run {
        layout
            .section("Winning skill")
            .push_line(compile_markdown(&plan.spec));
    } else {
        layout.kv(
            "Load",
            &format!("ms load {} --complete", plan.spec.metadata.id),
        );
    }
    crate::cli::output::emit_human(layout);
    Ok(())
}

fn promote(ctx: &AppContext, args: &ExperimentPromoteArgs) -> Result<PromotionResult> {
    let target = ctx.git.skill_path(&args.skill_id).ok_or_else(|| {
        MsError::ValidationFailed("--as must be a valid new skill ID".to_string())
    })?;
    if !args.dry_run {
        ctx.require_writable_search()?;
    }
    let _lock = GlobalLock::acquire(&ctx.ms_root)?;
    let tx = if args.dry_run {
        None
    } else {
        let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?;
        tx.recover()?;
        Some(tx)
    };
    let record = get_experiment(ctx, &args.experiment_id)?;
    if record.status != "concluded" {
        return Err(MsError::ValidationFailed(format!(
            "experiment {} is {}; conclude it with --winner before promotion",
            record.id, record.status
        )));
    }
    let events = ctx.db.list_skill_experiment_events(&record.id)?;
    let winner = recorded_winner(&events)?.ok_or_else(|| {
        MsError::ValidationFailed(format!(
            "experiment {} has no recorded winner; run experiment conclude --winner first",
            record.id
        ))
    })?;
    let variants = variants_for_experiment(&record)?;
    let variant = variants
        .iter()
        .find(|variant| variant.id == winner)
        .ok_or_else(|| {
            MsError::ValidationFailed(format!(
                "recorded winner '{winner}' is not an experiment variant"
            ))
        })?;
    let saved = saved_plan(&events, &args.skill_id)?;
    let (plan, mut intent_id) = match saved {
        Some((plan, event_id)) => (plan, Some(event_id)),
        None => {
            require_new_target(ctx, &args.skill_id, &target)?;
            (build_plan(ctx, &record, variant, &args.skill_id)?, None)
        }
    };
    validate_plan(ctx, &record, variant, &plan)?;
    let previous = completed_promotion(&events, &plan, intent_id.as_deref())?;

    // An intent grants permission to finish exactly its frozen package. It does
    // not grant permission to replace unrelated content or edits made afterward.
    let exists = ctx.db.get_skill(&args.skill_id)?.is_some();
    if exists {
        if intent_id.is_none()
            || !ctx.git.skill_package_committed(
                &plan.spec,
                Some(&plan.evidence),
                Some(&plan.assets),
            )?
        {
            return Err(MsError::ValidationFailed(format!(
                "promotion target '{}' already exists with different content; choose a new --as ID",
                args.skill_id
            )));
        }
    } else {
        if previous.is_some() {
            return Err(MsError::ValidationFailed(format!(
                "promoted skill '{}' was removed; this retry will not recreate it",
                args.skill_id
            )));
        }
        require_new_target(ctx, &args.skill_id, &target)?;
    }
    if args.dry_run {
        return Ok(PromotionResult {
            plan,
            already_promoted: previous.is_some(),
            event: previous,
        });
    }

    if intent_id.is_none() {
        intent_id = Some(record_intent(ctx, &plan)?.id);
    }
    if !exists {
        tx.as_ref()
            .expect("a publication transaction exists outside dry-run")
            .write_skill_packages(&[(
                &plan.spec,
                crate::core::SkillLayer::Project,
                Some(&plan.evidence),
                Some(&plan.assets),
            )])?;
    }
    // Search and caches derive from the newly committed canonical package.
    // A failure leaves the intent available for an exact, idempotent retry.
    super::super::index::refresh_published_skill(
        ctx,
        std::slice::from_ref(&plan.spec.metadata.id),
    )?;
    let already_promoted = previous.is_some();
    let event = match previous {
        Some(event) => event,
        None => {
            let metrics = serde_json::json!({
                "promotion_id": intent_id,
                "skill_id": plan.spec.metadata.id,
                "source_skill_id": plan.source_skill_id,
                "source_content_hash": plan.source_content_hash,
                "scope": plan.scope,
                "scope_id": plan.scope_id,
            })
            .to_string();
            ctx.db.record_skill_experiment_event(
                &record.id,
                &plan.variant_id,
                "promote",
                Some(&metrics),
                None,
                None,
            )?
        }
    };
    Ok(PromotionResult {
        plan,
        already_promoted,
        event: Some(event),
    })
}

fn require_new_target(ctx: &AppContext, id: &str, path: &std::path::Path) -> Result<()> {
    let occupied = match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if ctx.db.get_skill(id)?.is_some()
        || ctx.db.resolve_alias(id)?.is_some()
        || ctx.git.read_committed_skill(id)?.is_some()
        || occupied
    {
        return Err(MsError::ValidationFailed(format!(
            "promotion target '{id}' already exists; --as must name a new skill"
        )));
    }
    Ok(())
}

fn build_plan(
    ctx: &AppContext,
    record: &ExperimentRecord,
    variant: &ExperimentVariant,
    target: &str,
) -> Result<PromotionPlan> {
    let source_content_hash = variant.content_hash.clone().ok_or_else(|| {
        MsError::ValidationFailed(
            "this historical experiment did not pin its content; create a pinned experiment before promotion"
                .to_string(),
        )
    })?;
    let replacement = validate_variant_content(ctx, record, variant, None)?;
    let materialized_source = loaded_variant_skill(record, variant);
    let mut spec = resolved_variant_spec(ctx, materialized_source)?;
    if let Some(replacement) = &replacement {
        substitute_slice(&mut spec, replacement)?;
    }
    let mut evidence = matching_evidence(ctx, materialized_source, &spec)?;
    if let Some(replacement) = &replacement {
        let source = variant.skill_id.as_deref().unwrap_or(&record.skill_id);
        let mut donor_evidence = matching_evidence(ctx, source, &spec)?;
        if let Some(references) = donor_evidence.rules.remove(&replacement.id) {
            evidence.rules.insert(replacement.id.clone(), references);
        }
    }
    update_coverage(&spec, &mut evidence);
    // Full resolution has already frozen inherited/included sections. Only the
    // identity changes; metadata, block IDs, and applicability stay as tested.
    spec.metadata.id = target.to_string();
    let assets = ctx
        .git
        .read_committed_assets(materialized_source)?
        .unwrap_or_default();
    Ok(PromotionPlan {
        format_version: 1,
        experiment_id: record.id.clone(),
        variant_id: variant.id.clone(),
        source_skill_id: variant
            .skill_id
            .clone()
            .unwrap_or_else(|| record.skill_id.clone()),
        source_content_hash,
        scope: record.scope.clone(),
        scope_id: record.scope_id.clone(),
        spec,
        assets,
        evidence,
    })
}

/// Evidence survives only when its canonical source block is byte-for-byte
/// the instruction being promoted. A slice replacement must not inherit the
/// control block's evidence merely because its stable ID is the same.
fn matching_evidence(
    ctx: &AppContext,
    source: &str,
    promoted: &SkillSpec,
) -> Result<SkillEvidenceIndex> {
    let Some(mut evidence) = ctx.git.read_committed_evidence(source)? else {
        return Ok(SkillEvidenceIndex::default());
    };
    let original = ctx.git.read_committed_skill(source)?.ok_or_else(|| {
        MsError::ValidationFailed(format!("evidence source '{source}' has no committed skill"))
    })?;
    evidence.rules.retain(|id, _| {
        match (scoped_block(&original, id), scoped_block(promoted, id)) {
            (Ok(before), Ok(after)) => {
                before.block_type == after.block_type && before.content == after.content
            }
            _ => false,
        }
    });
    Ok(evidence)
}

fn update_coverage(spec: &SkillSpec, evidence: &mut SkillEvidenceIndex) {
    evidence.coverage.total_rules = spec
        .sections
        .iter()
        .flat_map(|section| &section.blocks)
        .filter(|block| {
            block.block_type == BlockType::Rule || evidence.rules.contains_key(&block.id)
        })
        .count();
    evidence.coverage.rules_with_evidence = evidence
        .rules
        .values()
        .filter(|references| !references.is_empty())
        .count();
    let count = evidence.rules.values().map(Vec::len).sum::<usize>();
    evidence.coverage.avg_confidence = if count == 0 {
        0.0
    } else {
        evidence
            .rules
            .values()
            .flatten()
            .map(|reference| reference.confidence)
            .sum::<f32>()
            / count as f32
    };
}

fn validate_plan(
    ctx: &AppContext,
    record: &ExperimentRecord,
    variant: &ExperimentVariant,
    plan: &PromotionPlan,
) -> Result<()> {
    if plan.format_version != 1
        || plan.experiment_id != record.id
        || plan.variant_id != variant.id
        || plan.source_skill_id != variant.skill_id.as_deref().unwrap_or(&record.skill_id)
        || Some(plan.source_content_hash.as_str()) != variant.content_hash.as_deref()
        || plan.scope != record.scope
        || plan.scope_id != record.scope_id
        || plan.spec.extends.is_some()
        || !plan.spec.includes.is_empty()
    {
        return Err(MsError::ValidationFailed(
            "saved promotion does not match the concluded experiment".to_string(),
        ));
    }
    let path = ctx.git.skill_path(&plan.spec.metadata.id).ok_or_else(|| {
        MsError::ValidationFailed("saved promotion has an invalid skill ID".to_string())
    })?;
    plan.assets.validate()?;
    crate::core::validation::parse_skill_package(
        &path.join("SKILL.md"),
        &compile_markdown(&plan.spec),
        Some(&serde_json::to_string(&plan.spec)?),
        Some(&serde_json::to_string(&plan.evidence)?),
    )?;
    Ok(())
}

fn saved_plan(
    events: &[ExperimentEventRecord],
    target: &str,
) -> Result<Option<(PromotionPlan, String)>> {
    let mut saved = None;
    for event in events
        .iter()
        .filter(|event| event.event_type == "promotion_pending")
    {
        let raw = event.context_json.as_deref().ok_or_else(|| {
            MsError::ValidationFailed("promotion intent has no frozen package".to_string())
        })?;
        let plan: PromotionPlan = serde_json::from_str(raw)?;
        if plan.spec.metadata.id != target {
            continue;
        }
        if saved.is_some()
            || event.variant_id != plan.variant_id
            || event.experiment_id != plan.experiment_id
        {
            return Err(MsError::ValidationFailed(
                "conflicting promotion intents for the requested skill ID".to_string(),
            ));
        }
        saved = Some((plan, event.id.clone()));
    }
    Ok(saved)
}

fn record_intent(ctx: &AppContext, plan: &PromotionPlan) -> Result<ExperimentEventRecord> {
    ctx.db.record_skill_experiment_event(
        &plan.experiment_id,
        &plan.variant_id,
        "promotion_pending",
        Some(&serde_json::json!({ "skill_id": plan.spec.metadata.id }).to_string()),
        Some(&serde_json::to_string(plan)?),
        None,
    )
}

fn completed_promotion(
    events: &[ExperimentEventRecord],
    plan: &PromotionPlan,
    intent_id: Option<&str>,
) -> Result<Option<ExperimentEventRecord>> {
    let mut completed = None;
    for event in events.iter().filter(|event| event.event_type == "promote") {
        let metrics: serde_json::Value =
            serde_json::from_str(event.metrics_json.as_deref().unwrap_or("{}"))?;
        if metrics["skill_id"].as_str() != Some(plan.spec.metadata.id.as_str()) {
            continue;
        }
        if intent_id.is_none()
            || metrics["promotion_id"].as_str() != intent_id
            || event.variant_id != plan.variant_id
            || metrics["source_content_hash"].as_str() != Some(plan.source_content_hash.as_str())
            || completed.is_some()
        {
            return Err(MsError::ValidationFailed(
                "promotion lineage does not match its frozen package".to_string(),
            ));
        }
        completed = Some(event.clone());
    }
    Ok(completed)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{test_context, test_experiment, test_skill, test_slice_experiment};
    use super::super::{ExperimentConcludeArgs, run_conclude};
    use super::*;

    fn conclude(ctx: &AppContext, id: &str, winner: &str) {
        run_conclude(
            ctx,
            &ExperimentConcludeArgs {
                experiment_id: id.to_string(),
                winner: winner.to_string(),
            },
        )
        .unwrap();
    }

    fn args(experiment: &ExperimentRecord, target: &str) -> ExperimentPromoteArgs {
        ExperimentPromoteArgs {
            experiment_id: experiment.id.clone(),
            skill_id: target.to_string(),
            dry_run: false,
        }
    }

    fn companions(root: &std::path::Path, name: &str, content: &str) -> AssetSnapshot {
        let source = root.join(name);
        std::fs::create_dir_all(source.join("references")).unwrap();
        std::fs::write(source.join("SKILL.md"), "# Source\n").unwrap();
        std::fs::write(source.join("references/example.md"), content).unwrap();
        crate::core::assets::discover(&source.join("SKILL.md")).unwrap()
    }

    fn evidence(ids: &[&str], session: &str) -> SkillEvidenceIndex {
        let rules = ids
            .iter()
            .map(|id| {
                (
                    (*id).to_string(),
                    vec![crate::core::EvidenceRef {
                        session_id: session.to_string(),
                        message_range: (1, 2),
                        snippet_hash: "a".repeat(64),
                        source_hash: None,
                        excerpt: None,
                        level: crate::core::EvidenceLevel::Pointer,
                        confidence: 0.8,
                    }],
                )
            })
            .collect();
        SkillEvidenceIndex {
            rules,
            coverage: crate::core::EvidenceCoverage {
                total_rules: ids.len(),
                rules_with_evidence: ids.len(),
                avg_confidence: 0.8,
            },
        }
    }

    #[test]
    fn concluded_winner_materializes_resolved_content_and_committed_companions() {
        let (dir, ctx) = test_context();
        test_skill(&ctx, "control-skill", "CONTROL_GUIDANCE");
        let mut parent = test_skill(&ctx, "parent", "INHERITED_GUIDANCE");
        for block in parent
            .sections
            .iter_mut()
            .flat_map(|section| &mut section.blocks)
        {
            block.id = format!("parent-{}", block.id);
        }
        let mut winner = test_skill(&ctx, "treatment-skill", "WINNING_GUIDANCE");
        winner.extends = Some("parent".to_string());
        let assets = companions(dir.path(), "winner-source", "FROZEN_REFERENCE");
        let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone()).unwrap();
        tx.write_skill(&parent).unwrap();
        tx.write_skill_packages(&[(
            &winner,
            crate::core::SkillLayer::Project,
            None,
            Some(&assets),
        )])
        .unwrap();
        let experiment = test_experiment(&ctx);
        conclude(&ctx, &experiment.id, "treatment");

        let mut request = args(&experiment, "published-winner");
        request.dry_run = true;
        let preview = promote(&ctx, &request).unwrap();
        assert!(ctx.db.get_skill("published-winner").unwrap().is_none());
        assert!(!ctx.git.skill_exists("published-winner"));
        assert!(
            ctx.db
                .list_skill_experiment_events(&experiment.id)
                .unwrap()
                .iter()
                .all(|event| event.event_type != "promotion_pending")
        );
        assert!(preview.plan.spec.extends.is_none());
        assert!(preview.plan.spec.includes.is_empty());
        let rendered = compile_markdown(&preview.plan.spec);
        assert!(rendered.contains("INHERITED_GUIDANCE"));
        assert!(rendered.contains("WINNING_GUIDANCE"));
        assert!(!rendered.contains("CONTROL_GUIDANCE"));
        assert_eq!(preview.plan.assets, assets);

        request.dry_run = false;
        let published = promote(&ctx, &request).unwrap();
        assert!(!published.already_promoted);
        assert!(ctx.db.get_skill("published-winner").unwrap().is_some());
        assert!(
            ctx.db
                .get_skill_origin("published-winner")
                .unwrap()
                .is_none()
        );
        assert!(
            ctx.git
                .skill_package_committed(
                    &published.plan.spec,
                    Some(&published.plan.evidence),
                    Some(&assets),
                )
                .unwrap()
        );
        assert_eq!(
            ctx.git
                .read_committed_skill("treatment-skill")
                .unwrap()
                .unwrap()
                .extends
                .as_deref(),
            Some("parent")
        );
    }

    #[test]
    fn slice_promotion_preserves_base_content_assets_and_matching_evidence() {
        let (dir, ctx) = test_context();
        let base = test_skill(
            &ctx,
            "control-skill",
            "CONTROL_GUIDANCE\n\n## Shared\n\nBASE_SHARED_CONTENT",
        );
        let donor = test_skill(
            &ctx,
            "treatment-skill",
            "WINNING_SLICE\n\n## Private\n\nDONOR_PRIVATE_CONTENT",
        );
        let base_assets = companions(dir.path(), "base-source", "BASE_REFERENCE");
        let donor_assets = companions(dir.path(), "donor-source", "DONOR_REFERENCE");
        let base_evidence = evidence(&["rules-block-1", "shared-block-1"], "base-session");
        let donor_evidence = evidence(&["rules-block-1"], "donor-session");
        let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone()).unwrap();
        tx.write_skill_packages(&[
            (
                &base,
                crate::core::SkillLayer::Project,
                Some(&base_evidence),
                Some(&base_assets),
            ),
            (
                &donor,
                crate::core::SkillLayer::Project,
                Some(&donor_evidence),
                Some(&donor_assets),
            ),
        ])
        .unwrap();
        let experiment = test_slice_experiment(&ctx);
        conclude(&ctx, &experiment.id, "treatment");

        let result = promote(&ctx, &args(&experiment, "winning-slice")).unwrap();
        let rendered = compile_markdown(&result.plan.spec);
        assert!(rendered.contains("WINNING_SLICE"));
        assert!(rendered.contains("BASE_SHARED_CONTENT"));
        assert!(!rendered.contains("CONTROL_GUIDANCE"));
        assert!(!rendered.contains("DONOR_PRIVATE_CONTENT"));
        assert_eq!(result.plan.spec.metadata.name, base.metadata.name);
        assert_eq!(result.plan.assets, base_assets);
        assert_ne!(result.plan.assets, donor_assets);
        assert_eq!(
            result.plan.evidence.rules["rules-block-1"][0].session_id,
            "donor-session"
        );
        assert_eq!(
            result.plan.evidence.rules["shared-block-1"][0].session_id,
            "base-session"
        );
        assert_eq!(result.plan.evidence.coverage.rules_with_evidence, 2);
        let unchanged = ctx
            .git
            .read_committed_skill("control-skill")
            .unwrap()
            .unwrap();
        assert!(compile_markdown(&unchanged).contains("CONTROL_GUIDANCE"));
    }

    #[test]
    fn retries_reuse_frozen_intent_after_source_drift_without_duplicate_lineage() {
        let (_dir, ctx) = test_context();
        test_skill(&ctx, "control-skill", "CONTROL_GUIDANCE");
        test_skill(&ctx, "treatment-skill", "WINNING_GUIDANCE");
        let experiment = test_experiment(&ctx);
        conclude(&ctx, &experiment.id, "treatment");
        let record = get_experiment(&ctx, &experiment.id).unwrap();
        let variant = variants_for_experiment(&record)
            .unwrap()
            .into_iter()
            .find(|variant| variant.id == "treatment")
            .unwrap();
        let plan = build_plan(&ctx, &record, &variant, "recovered-winner").unwrap();
        let intent = record_intent(&ctx, &plan).unwrap();

        // Simulate interruption after the canonical transaction but before
        // search refresh and the final lineage event.
        let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone()).unwrap();
        tx.write_skill_packages(&[(
            &plan.spec,
            crate::core::SkillLayer::Project,
            Some(&plan.evidence),
            Some(&plan.assets),
        )])
        .unwrap();
        test_skill(&ctx, "treatment-skill", "LATER_DONOR_REVISION");
        let request = args(&experiment, "recovered-winner");
        let recovered = promote(&ctx, &request).unwrap();
        assert!(compile_markdown(&recovered.plan.spec).contains("WINNING_GUIDANCE"));
        let event = recovered.event.unwrap();
        let metrics: serde_json::Value =
            serde_json::from_str(event.metrics_json.as_deref().unwrap()).unwrap();
        assert_eq!(metrics["promotion_id"], intent.id);
        assert!(!recovered.already_promoted);
        assert!(promote(&ctx, &request).unwrap().already_promoted);
        let events = ctx.db.list_skill_experiment_events(&experiment.id).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "promotion_pending")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "promote")
                .count(),
            1
        );

        test_skill(&ctx, "recovered-winner", "LATER_AUTHOR_EDIT");
        let error = match promote(&ctx, &request) {
            Ok(_) => panic!("a promotion retry must not replace a later edit"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("different content"));
        let current = ctx
            .git
            .read_committed_skill("recovered-winner")
            .unwrap()
            .unwrap();
        assert!(compile_markdown(&current).contains("LATER_AUTHOR_EDIT"));
    }

    #[test]
    fn prepared_package_survives_source_changes_before_publication() {
        let (_dir, ctx) = test_context();
        test_skill(&ctx, "control-skill", "CONTROL_GUIDANCE");
        test_skill(&ctx, "treatment-skill", "ORIGINAL_WINNER");
        let experiment = test_experiment(&ctx);
        conclude(&ctx, &experiment.id, "treatment");
        let record = get_experiment(&ctx, &experiment.id).unwrap();
        let variant = variants_for_experiment(&record)
            .unwrap()
            .into_iter()
            .find(|variant| variant.id == "treatment")
            .unwrap();
        let plan = build_plan(&ctx, &record, &variant, "prepared-winner").unwrap();
        record_intent(&ctx, &plan).unwrap();
        test_skill(&ctx, "treatment-skill", "CHANGED_AFTER_PREPARATION");

        let result = promote(&ctx, &args(&experiment, "prepared-winner")).unwrap();
        assert!(compile_markdown(&result.plan.spec).contains("ORIGINAL_WINNER"));
        assert!(
            ctx.git
                .skill_package_committed(&plan.spec, Some(&plan.evidence), Some(&plan.assets),)
                .unwrap()
        );
    }

    #[test]
    fn promotion_rejects_running_trials_drift_and_target_collisions_before_intent() {
        let (_dir, ctx) = test_context();
        test_skill(&ctx, "control-skill", "CONTROL_GUIDANCE");
        test_skill(&ctx, "treatment-skill", "WINNING_GUIDANCE");
        let experiment = test_experiment(&ctx);
        let request = args(&experiment, "unpublished-winner");
        assert!(promote(&ctx, &request).is_err());
        conclude(&ctx, &experiment.id, "treatment");

        assert!(promote(&ctx, &args(&experiment, "../outside")).is_err());
        assert!(promote(&ctx, &args(&experiment, "control-skill")).is_err());
        test_skill(&ctx, "treatment-skill", "CHANGED_BEFORE_PROMOTION");
        let error = match promote(&ctx, &request) {
            Ok(_) => panic!("changed content cannot be promoted as the tested winner"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("changed since creation"));
        assert!(ctx.db.get_skill("unpublished-winner").unwrap().is_none());
        assert!(
            ctx.db
                .list_skill_experiment_events(&experiment.id)
                .unwrap()
                .iter()
                .all(|event| event.event_type != "promotion_pending")
        );
    }

    #[test]
    fn historical_unpinned_trials_cannot_publish_unverified_content() {
        let (_dir, ctx) = test_context();
        test_skill(&ctx, "control-skill", "CONTROL_GUIDANCE");
        let experiment = ctx
            .db
            .create_skill_experiment(
                "control-skill",
                "skill",
                None,
                r#"[{"id":"control"}]"#,
                r#"{"strategy":"uniform"}"#,
                "running",
            )
            .unwrap();
        conclude(&ctx, &experiment.id, "control");
        let error = match promote(&ctx, &args(&experiment, "unverified-winner")) {
            Ok(_) => panic!("un-pinned historical content cannot be verified"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("did not pin"));
        assert!(ctx.db.get_skill("unverified-winner").unwrap().is_none());
    }

    #[test]
    fn conclusion_is_idempotent_and_cannot_change_the_recorded_winner() {
        let (_dir, ctx) = test_context();
        test_skill(&ctx, "control-skill", "CONTROL_GUIDANCE");
        test_skill(&ctx, "treatment-skill", "WINNING_GUIDANCE");
        let experiment = test_experiment(&ctx);
        conclude(&ctx, &experiment.id, "treatment");
        conclude(&ctx, &experiment.id, "treatment");
        assert!(
            run_conclude(
                &ctx,
                &ExperimentConcludeArgs {
                    experiment_id: experiment.id.clone(),
                    winner: "control".to_string(),
                }
            )
            .is_err()
        );
        let events = ctx.db.list_skill_experiment_events(&experiment.id).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "conclude")
                .count(),
            1
        );
        assert_eq!(
            recorded_winner(&events).unwrap().as_deref(),
            Some("treatment")
        );
    }
}
