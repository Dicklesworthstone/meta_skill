//! Review deferred candidates, gather traceable evidence, and publish accepted skills.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::Utc;
use clap::{Args, Subcommand, ValueEnum};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::app::AppContext;
use crate::cass::mining::{extract_from_session, semantic_pattern_key};
use crate::cass::uncertainty::{EvidenceObservation, UncertaintyPublication};
use crate::cass::{
    CassClient, DefaultQueryGenerator, QueryGenerator, QueryResults, QueryType, Resolution,
    SuggestedQuery, UncertaintyCounts, UncertaintyItem, UncertaintyStatus,
};
use crate::cli::output::OutputFormat;
use crate::core::recovery::atomic_write;
use crate::core::{EvidenceCoverage, EvidenceLevel, EvidenceRef, SkillEvidenceIndex};
use crate::error::{MsError, Result};
use crate::storage::GlobalLock;

use super::build::publication::{self, BuildPackage, PublicationState};

#[derive(Args, Debug)]
pub struct UncertaintiesArgs {
    #[command(subcommand)]
    pub command: UncertaintiesCommand,
}

#[derive(Subcommand, Debug)]
pub enum UncertaintiesCommand {
    /// List deferred candidates and their review status
    List(UncertaintyListArgs),
    /// Show the candidate, source evidence, queries, and decision history
    Show(UncertaintyShowArgs),
    /// Mine supporting evidence, or accept/reject with an explicit reason
    Resolve(UncertaintyResolveArgs),
    /// Preview or publish an accepted candidate as a new skill
    Publish(UncertaintyPublishArgs),
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum QueueStatus {
    Pending,
    InProgress,
    NeedsHuman,
    Resolved,
    Rejected,
    Expired,
}

impl QueueStatus {
    fn matches(self, status: &UncertaintyStatus) -> bool {
        matches!(
            (self, status),
            (Self::Pending, UncertaintyStatus::Pending)
                | (Self::InProgress, UncertaintyStatus::InProgress { .. })
                | (Self::NeedsHuman, UncertaintyStatus::NeedsHuman { .. })
                | (Self::Resolved, UncertaintyStatus::Resolved { .. })
                | (Self::Rejected, UncertaintyStatus::Rejected { .. })
                | (Self::Expired, UncertaintyStatus::Expired { .. })
        )
    }
}

#[derive(Args, Debug)]
pub struct UncertaintyListArgs {
    #[arg(long, value_enum)]
    pub status: Option<QueueStatus>,
}

#[derive(Args, Debug)]
pub struct UncertaintyShowArgs {
    pub id: String,
}

#[derive(Args, Debug)]
#[command(group(clap::ArgGroup::new("action").required(true).args(["mine", "accept", "reject"])))]
pub struct UncertaintyResolveArgs {
    pub id: String,
    /// Search CASS and mine exact occurrences of the candidate
    #[arg(long)]
    pub mine: bool,
    /// Accept after reviewing the candidate and its evidence
    #[arg(long)]
    pub accept: bool,
    /// Reject this candidate
    #[arg(long)]
    pub reject: bool,
    /// Explanation required for an explicit acceptance or rejection
    #[arg(long, conflicts_with = "mine")]
    pub reason: Option<String>,
    /// Run this positive evidence query instead of the generated queries
    #[arg(long, requires = "mine")]
    pub query: Option<String>,
}

#[derive(Args, Debug)]
pub struct UncertaintyPublishArgs {
    pub id: String,
    /// New skill ID; existing skills and aliases cannot be replaced
    #[arg(long)]
    pub name: String,
    /// Source package directory (defaults to ./<name>)
    #[arg(long)]
    pub output: Option<PathBuf>,
    /// Publish the displayed package; without this flag, only preview it
    #[arg(long)]
    pub approve: bool,
}

pub fn run(ctx: &AppContext, args: &UncertaintiesArgs) -> Result<()> {
    match &args.command {
        UncertaintiesCommand::List(args) => run_list(ctx, args.status),
        UncertaintiesCommand::Show(args) => {
            let items = read_queue(ctx)?;
            emit_item(ctx, "uncertainty", item(&items, &args.id)?)
        }
        UncertaintiesCommand::Resolve(args) => {
            let resolved = if args.mine {
                mine_item(ctx, &args.id, args.query.as_deref(), 0.0)?
            } else {
                adjudicate(ctx, &args.id, args.accept, args.reason.as_deref())?
            };
            emit_item(ctx, "resolution_recorded", &resolved)
        }
        UncertaintiesCommand::Publish(args) => run_publish(ctx, args),
    }
}

fn queue_path(ctx: &AppContext) -> PathBuf {
    // Keep the original build queue location so existing deferred work is found.
    ctx.ms_root.join(".ms").join("uncertainties.json")
}

fn invalid(message: impl Into<String>) -> MsError {
    MsError::ValidationFailed(message.into())
}

fn read_queue(ctx: &AppContext) -> Result<Vec<UncertaintyItem>> {
    read_queue_at(&queue_path(ctx))
}

fn read_queue_at(path: &Path) -> Result<Vec<UncertaintyItem>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(invalid(format!(
                "Uncertainty queue {} must be a regular file",
                path.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    }
    let raw = fs::read(path)?;
    let items: Vec<UncertaintyItem> = serde_json::from_slice(&raw).map_err(|error| {
        invalid(format!(
            "Cannot read uncertainty queue {}: {error}; the existing queue was left intact",
            path.display()
        ))
    })?;
    validate_items(&items)?;
    Ok(items)
}

fn validate_items(items: &[UncertaintyItem]) -> Result<()> {
    let mut ids = HashSet::new();
    for item in items {
        if item.id.trim().is_empty() || !ids.insert(&item.id) {
            return Err(invalid(
                "Uncertainty queue contains an empty or duplicate ID",
            ));
        }
        for value in [
            item.confidence,
            item.threshold,
            item.pattern_candidate.confidence,
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(invalid(format!(
                    "Uncertainty '{}' has an invalid confidence",
                    item.id
                )));
            }
        }
        if item.pattern_candidate.id.trim().is_empty() {
            return Err(invalid(format!(
                "Uncertainty '{}' has no pattern identity",
                item.id
            )));
        }
        let mut query_ids = HashSet::new();
        if item
            .suggested_queries
            .iter()
            .any(|query| query.id.trim().is_empty() || !query_ids.insert(query.id.as_str()))
            || item.suggested_queries.iter().any(|query| {
                query.superseded_by.as_ref().is_some_and(|replacement| {
                    replacement == &query.id || !query_ids.contains(replacement.as_str())
                })
            })
        {
            return Err(invalid(format!(
                "Uncertainty '{}' has invalid query identities or replacement links",
                item.id
            )));
        }
        if let Some(assessment) = &item.assessment {
            if !assessment.prior_confidence.is_finite()
                || !(0.0..=1.0).contains(&assessment.prior_confidence)
                || !assessment.prior_alpha.is_finite()
                || assessment.prior_alpha <= 0.0
                || !assessment.prior_beta.is_finite()
                || assessment.prior_beta <= 0.0
            {
                return Err(invalid(format!(
                    "Uncertainty '{}' has an invalid evidence prior",
                    item.id
                )));
            }
            for observation in &assessment.observations {
                if observation.session_id.trim().is_empty()
                    || observation.source_path.trim().is_empty()
                    || observation.source_hash.len() != 64
                    || !observation
                        .source_hash
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit())
                    || observation.evidence.is_empty()
                    || observation.evidence.iter().any(|reference| {
                        reference.session_id != observation.session_id
                            || reference.message_indices.is_empty()
                            || reference
                                .message_indices
                                .iter()
                                .any(|index| u32::try_from(*index).is_err())
                            || !reference.relevance.is_finite()
                            || !(0.0..=1.0).contains(&reference.relevance)
                    })
                {
                    return Err(invalid(format!(
                        "Uncertainty '{}' has invalid captured source evidence",
                        item.id
                    )));
                }
            }
        }
        if let Some(publication) = &item.publication {
            if publication.format_version != 1
                || !publication.output_dir.is_absolute()
                || !matches!(item.status, UncertaintyStatus::Resolved { .. })
            {
                return Err(invalid(format!(
                    "Uncertainty '{}' has an invalid publication receipt",
                    item.id
                )));
            }
            BuildPackage::parse(
                &publication.output_dir.join("SKILL.md"),
                &publication.spec_json,
                &publication.markdown,
                &publication.evidence_json,
                &PublicationState {
                    assets: publication.assets.clone(),
                    started: true,
                },
            )?;
        }
    }
    Ok(())
}

fn save_queue(ctx: &AppContext, items: &[UncertaintyItem]) -> Result<()> {
    validate_items(items)?;
    atomic_write(&queue_path(ctx), &serde_json::to_vec_pretty(items)?)
}

/// Merge new deferred work without dropping decisions recorded by another build.
pub(crate) fn merge_deferred(ctx: &AppContext, incoming: Vec<UncertaintyItem>) -> Result<()> {
    if incoming.is_empty() {
        return Ok(());
    }
    let _lock = GlobalLock::acquire(&ctx.ms_root)?;
    merge_deferred_locked(ctx, incoming)
}

/// The caller already holds GlobalLock, for example during guided publication.
pub(crate) fn merge_deferred_locked(
    ctx: &AppContext,
    incoming: Vec<UncertaintyItem>,
) -> Result<()> {
    if incoming.is_empty() {
        return Ok(());
    }
    let mut items = read_queue(ctx)?;
    let mut changed = false;
    for mut candidate in incoming {
        if let Some(existing) = items.iter().find(|item| item.id == candidate.id) {
            if serde_json::to_value(&existing.pattern_candidate)?
                != serde_json::to_value(&candidate.pattern_candidate)?
            {
                return Err(invalid(format!(
                    "Deferred item '{}' conflicts with an existing candidate; the queue was left intact",
                    candidate.id
                )));
            }
            continue;
        }
        if candidate.suggested_queries.is_empty() {
            candidate.suggested_queries =
                DefaultQueryGenerator::default().generate_queries(&candidate, 7);
        }
        items.push(candidate);
        changed = true;
    }
    if changed {
        save_queue(ctx, &items)?;
    }
    Ok(())
}

fn item<'a>(items: &'a [UncertaintyItem], id: &str) -> Result<&'a UncertaintyItem> {
    items.iter().find(|item| item.id == id).ok_or_else(|| {
        invalid(format!(
            "Unknown uncertainty '{id}'; use ms uncertainties list"
        ))
    })
}

fn counts(items: &[UncertaintyItem]) -> UncertaintyCounts {
    let mut counts = UncertaintyCounts::default();
    for item in items {
        match item.status {
            UncertaintyStatus::Pending => counts.pending += 1,
            UncertaintyStatus::InProgress { .. } => counts.in_progress += 1,
            UncertaintyStatus::Resolved { .. } => counts.resolved += 1,
            UncertaintyStatus::Rejected { .. } => counts.rejected += 1,
            UncertaintyStatus::NeedsHuman { .. } => counts.needs_human += 1,
            UncertaintyStatus::Expired { .. } => counts.expired += 1,
        }
    }
    counts
}

fn counts_json(items: &[UncertaintyItem]) -> serde_json::Value {
    let counts = counts(items);
    let mut value = json!(counts);
    value["total"] = json!(counts.total());
    value["active"] = json!(counts.active());
    value
}

fn run_list(ctx: &AppContext, status: Option<QueueStatus>) -> Result<()> {
    let items = read_queue(ctx)?;
    let selected: Vec<_> = items
        .iter()
        .filter(|item| status.is_none_or(|status| status.matches(&item.status)))
        .collect();
    if ctx.output_format != OutputFormat::Human {
        return crate::cli::output::emit_json(&json!({
            "status": "uncertainty_queue", "path": queue_path(ctx), "counts": counts_json(&items),
            "items": selected.iter().map(|item| json!({
                "id": item.id, "description": item.pattern_candidate.description,
                "confidence": item.confidence, "threshold": item.threshold,
                "status": item.status, "reason": item.reason,
                "supporting_sessions": item.supporting_sessions().len(),
                "publication_started": item.publication.is_some(),
                "published": item.publication.as_ref().is_some_and(|publication| publication.completed_at.is_some()),
            })).collect::<Vec<_>>(),
        }));
    }
    println!(
        "Uncertainty queue: {} items ({} shown)",
        items.len(),
        selected.len()
    );
    for item in selected {
        println!(
            "{}  {:.0}% / {:.0}%  {}",
            item.id,
            item.confidence * 100.0,
            item.threshold * 100.0,
            serde_json::to_string(&item.status)?
        );
        println!(
            "  {}",
            item.pattern_candidate
                .description
                .as_deref()
                .unwrap_or(&item.pattern_candidate.id)
        );
        println!(
            "  {}",
            super::build::format_uncertainty_reason(&item.reason)
        );
    }
    Ok(())
}

fn emit_item(ctx: &AppContext, status: &str, item: &UncertaintyItem) -> Result<()> {
    if ctx.output_format != OutputFormat::Human {
        crate::cli::output::emit_json(&json!({"status":status, "item":item}))
    } else {
        println!("{}", serde_json::to_string_pretty(item)?);
        Ok(())
    }
}

fn adjudicate(
    ctx: &AppContext,
    id: &str,
    accept: bool,
    reason: Option<&str>,
) -> Result<UncertaintyItem> {
    let reason = reason
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .ok_or_else(|| invalid("Explicit acceptance or rejection requires a nonempty --reason"))?;
    let reason = crate::security::secret_scanner::redact_secrets(reason);
    let _lock = GlobalLock::acquire(&ctx.ms_root)?;
    let mut items = read_queue(ctx)?;
    let target = items
        .iter_mut()
        .find(|item| item.id == id)
        .ok_or_else(|| invalid(format!("Unknown uncertainty '{id}'")))?;
    ensure_not_publishing(target)?;
    match &target.status {
        UncertaintyStatus::Resolved {
            resolution: Resolution::HumanClarified { annotation },
            ..
        } => {
            if accept && annotation == &reason {
                return Ok(target.clone());
            }
            return Err(invalid(
                "This candidate already has an explicit acceptance; its recorded decision is preserved",
            ));
        }
        UncertaintyStatus::Rejected {
            reason: previous, ..
        } => {
            if !accept && previous == &reason {
                return Ok(target.clone());
            }
            return Err(invalid(
                "This candidate already has an explicit rejection; its recorded decision is preserved",
            ));
        }
        _ => {}
    }
    let now = Utc::now();
    if matches!(
        target.status,
        UncertaintyStatus::Resolved {
            resolution: Resolution::EvidenceGathered { .. },
            ..
        }
    ) && target.assessment.is_none()
    {
        // Legacy automatic decisions retained only search IDs. An explicit
        // review may accept the candidate, but cannot authenticate that score.
        target.confidence = target.pattern_candidate.confidence;
    }
    target.status = if accept {
        UncertaintyStatus::Resolved {
            new_confidence: target.confidence,
            resolution: Resolution::HumanClarified { annotation: reason },
            resolved_at: now,
        }
    } else {
        UncertaintyStatus::Rejected {
            reason,
            rejected_at: now,
        }
    };
    target.updated_at = now;
    let result = target.clone();
    save_queue(ctx, &items)?;
    Ok(result)
}

fn ensure_not_publishing(item: &UncertaintyItem) -> Result<()> {
    if item.publication.is_some() {
        return Err(invalid(
            "Publication has already been authorized for this candidate; retry its exact publish command to complete it",
        ));
    }
    Ok(())
}

fn mine_item(
    ctx: &AppContext,
    id: &str,
    query: Option<&str>,
    minimum_confidence: f32,
) -> Result<UncertaintyItem> {
    mine_with_client(
        ctx,
        id,
        query,
        minimum_confidence,
        &CassClient::from_context(ctx),
    )
}

fn mine_with_client(
    ctx: &AppContext,
    id: &str,
    query: Option<&str>,
    minimum_confidence: f32,
    client: &CassClient,
) -> Result<UncertaintyItem> {
    let before = item(&read_queue(ctx)?, id)?.clone();
    ensure_not_publishing(&before)?;
    if matches!(
        before.status,
        UncertaintyStatus::Rejected { .. }
            | UncertaintyStatus::Resolved {
                resolution: Resolution::HumanClarified { .. },
                ..
            }
    ) {
        return Err(invalid(
            "This candidate has an explicit decision; mining will not replace it",
        ));
    }
    let mut updated = before.clone();
    let only_query = if let Some(query) = query {
        let query = query.trim();
        if query.is_empty() {
            return Err(invalid("--query must not be empty"));
        }
        let id = format!("manual-{}", hex::encode(Sha256::digest(query.as_bytes())));
        if !updated
            .suggested_queries
            .iter()
            .any(|existing| existing.id == id)
        {
            updated.suggested_queries.push(SuggestedQuery {
                id: id.clone(),
                query_type: QueryType::Positive,
                query: query.to_string(),
                cass_query: None,
                expected_evidence: "User-selected supporting occurrences".into(),
                priority: 1,
                executed: false,
                results: None,
                superseded_by: None,
            });
        }
        Some(id)
    } else {
        if updated.suggested_queries.is_empty() {
            updated.suggested_queries =
                DefaultQueryGenerator::default().generate_queries(&updated, 7);
        }
        crate::cass::uncertainty::upgrade_legacy_queries(&mut updated)?;
        if !updated
            .suggested_queries
            .iter()
            .any(|query| query.superseded_by.is_none())
        {
            return Err(invalid(
                "This candidate has no searchable pattern text; supply an explicit --query or adjudicate with --reason",
            ));
        }
        None
    };
    let marks = super::cross_project::load_session_marks(&ctx.ms_root)?;
    let excluded: HashSet<_> = marks
        .iter()
        .filter(|mark| mark.excludes_positive_evidence())
        .map(|mark| mark.session_id.clone())
        .collect();
    let ignored = marks
        .into_iter()
        .filter(|mark| mark.mark_type == "ignore")
        .map(|mark| mark.session_id)
        .collect();
    let observations = gather_evidence(
        client,
        &mut updated,
        &excluded,
        &ignored,
        only_query.as_deref(),
    )?;
    let executed = updated
        .suggested_queries
        .iter()
        .filter(|query| {
            query.executed
                && query.superseded_by.is_none()
                && only_query.as_ref().is_none_or(|id| id == &query.id)
        })
        .map(|query| query.id.clone())
        .collect();
    updated.incorporate_evidence(observations, executed, minimum_confidence);
    // Mining can take minutes. Re-read under the writer lock and compare just
    // this item, preserving other builds' newly queued candidates and decisions.
    let _lock = GlobalLock::acquire(&ctx.ms_root)?;
    let mut items = read_queue(ctx)?;
    let current = items
        .iter_mut()
        .find(|item| item.id == id)
        .ok_or_else(|| invalid(format!("Uncertainty '{id}' was removed during mining")))?;
    if serde_json::to_value(&*current)? != serde_json::to_value(&before)? {
        return Err(invalid(format!(
            "Uncertainty '{id}' changed during mining; its newer decision was preserved. Review it and retry."
        )));
    }
    *current = updated.clone();
    save_queue(ctx, &items)?;
    Ok(updated)
}

/// Each observation includes the actual mined references and a fingerprint of
/// the exported source. A result from a negative query is review material only.
pub(super) fn gather_evidence(
    client: &CassClient,
    item: &mut UncertaintyItem,
    excluded: &HashSet<String>,
    ignored: &HashSet<String>,
    only_query: Option<&str>,
) -> Result<Vec<EvidenceObservation>> {
    let key = semantic_pattern_key(&item.pattern_candidate.pattern_type)?;
    let mut observed = Vec::new();
    let mut observed_types = HashSet::new();
    let mut examined = HashMap::new();
    let mut ignored_paths = HashSet::new();
    let mut negative_paths = HashSet::new();
    let mut batches = Vec::new();
    for query in &mut item.suggested_queries {
        if query.superseded_by.is_some() || only_query.is_some_and(|id| id != query.id) {
            continue;
        }
        let started = Instant::now();
        let hits = client.search(query.cass_query.as_deref().unwrap_or(&query.query), 5)?;
        // Another query may return a marked alias of a path already found.
        // Resolve the policy before exporting any of these transcripts.
        ignored_paths.extend(crate::cass::client::marked_source_paths(&hits, |key| {
            ignored.contains(key)
        }));
        negative_paths.extend(crate::cass::client::marked_source_paths(&hits, |key| {
            excluded.contains(key)
        }));
        batches.push((query, hits, started.elapsed()));
    }
    for (query, mut hits, search_time) in batches {
        let started = Instant::now();
        let mut seen_paths = HashSet::new();
        hits.retain(|hit| {
            !ignored_paths.contains(&hit.path) && seen_paths.insert(hit.path.clone())
        });
        for hit in &hits {
            if !examined.contains_key(&hit.path) {
                let source = client.get_session(&hit.path)?;
                if ignored.contains(&source.id) || ignored.contains(&source.path) {
                    ignored_paths.insert(hit.path.clone());
                    continue;
                }
                let mut evidence = Vec::new();
                let mut tainted = false;
                for pattern in extract_from_session(&source)? {
                    if semantic_pattern_key(&pattern.pattern_type)? == key {
                        tainted |= pattern.taint_label.is_some();
                        evidence.extend(pattern.evidence);
                    }
                }
                examined.insert(hit.path.clone(), (source, evidence, tainted));
            }
            let (source, evidence, tainted) = examined.get(&hit.path).expect("exported source");
            if evidence.is_empty() {
                continue;
            }
            let query_type = if *tainted
                || excluded.contains(&source.id)
                || excluded.contains(&source.path)
                || negative_paths.contains(&hit.path)
            {
                QueryType::Negative
            } else {
                query.query_type
            };
            if !observed_types.insert((hit.path.clone(), query_type)) {
                continue;
            }
            observed.push(EvidenceObservation {
                query_type,
                session_id: source.id.clone(),
                source_path: source.path.clone(),
                source_hash: source.content_hash.clone(),
                evidence: evidence.clone(),
            });
        }
        hits.retain(|hit| !ignored_paths.contains(&hit.path));
        query.executed = true;
        query.results = Some(QueryResults {
            executed_at: Utc::now(),
            sessions_found: hits.len(),
            session_ids: hits.iter().map(|hit| hit.session_id.clone()).collect(),
            relevance_scores: hits.iter().map(|hit| hit.score).collect(),
            execution_time_ms: u64::try_from((search_time + started.elapsed()).as_millis())
                .unwrap_or(u64::MAX),
        });
    }
    Ok(observed)
}

/// Compatibility entry point for `ms build --resolve-uncertainties`.
pub(super) fn run_legacy(
    ctx: &AppContext,
    auto: bool,
    minimum_confidence: f32,
    client: &CassClient,
) -> Result<()> {
    if !auto {
        return run_list(ctx, None);
    }
    let before = read_queue(ctx)?;
    let mut pending: Vec<_> = before
        .iter()
        .filter(|item| {
            matches!(
                item.status,
                UncertaintyStatus::Pending | UncertaintyStatus::InProgress { .. }
            )
        })
        .collect();
    let no_pending = pending.is_empty();
    pending.sort_by(|left, right| {
        right
            .expected_information_gain()
            .total_cmp(&left.expected_information_gain())
    });
    let mut resolved = 0usize;
    let mut escalated = 0usize;
    for pending in pending {
        let item = mine_with_client(ctx, &pending.id, None, minimum_confidence, client)?;
        match item.status {
            UncertaintyStatus::Resolved { .. } => resolved += 1,
            UncertaintyStatus::NeedsHuman { .. } => escalated += 1,
            _ => {}
        }
    }
    let after = read_queue(ctx)?;
    if ctx.output_format != OutputFormat::Human {
        crate::cli::output::emit_json(&json!({
            "status":if no_pending { "no_pending" } else { "resolution_complete" },
            "resolved":resolved, "escalated":escalated, "rejected":0,
            "counts":counts_json(&after), "counts_before":counts_json(&before),
            "counts_after":counts_json(&after), "path":queue_path(ctx),
        }))
    } else {
        println!(
            "Evidence review complete: {resolved} resolved, {escalated} require human review."
        );
        println!(
            "Inspect with ms uncertainties show <id>; publish accepted candidates with ms uncertainties publish <id> --name <new-id>."
        );
        Ok(())
    }
}

fn prepare_publication(
    item: &UncertaintyItem,
    name: &str,
    directory: PathBuf,
) -> Result<UncertaintyPublication> {
    let UncertaintyStatus::Resolved { resolution, .. } = &item.status else {
        return Err(invalid(
            "Only resolved candidates can be published; mine evidence or accept with an explicit reason first",
        ));
    };
    let note = match resolution {
        Resolution::HumanClarified { annotation } => {
            format!("Explicit review of uncertainty {}: {annotation}", item.id)
        }
        Resolution::EvidenceGathered { new_sessions } => {
            let support = item.supporting_sessions();
            if item.assessment.is_none()
                || support.is_empty()
                || new_sessions.iter().collect::<HashSet<_>>()
                    != support.iter().collect::<HashSet<_>>()
            {
                return Err(invalid(
                    "This legacy resolution has no complete captured evidence. Run resolve --mine again, or explicitly accept with --reason after review.",
                ));
            }
            format!(
                "Uncertainty {} resolved from {} independent mined sources. Search matches alone were not counted as evidence.",
                item.id,
                support.len()
            )
        }
        _ => {
            return Err(invalid(
                "This resolution points to another pattern without a captured replacement; explicitly review and accept this candidate before publishing it",
            ));
        }
    };
    let mut pattern = item.pattern_candidate.clone();
    pattern.confidence = item.confidence;
    let description = pattern
        .description
        .clone()
        .unwrap_or_else(|| format!("Reviewed candidate from uncertainty {}", item.id));
    let mut spec = super::build::synthesize_build_spec(
        name,
        name,
        &description,
        &pattern.tags,
        std::slice::from_ref(&pattern),
        Some(&note),
    );
    // Old queues can predate source redaction. Never copy their secrets into a
    // newly published package, even after an explicit acceptance.
    spec.metadata.description =
        crate::security::secret_scanner::redact_secrets(&spec.metadata.description);
    for tag in &mut spec.metadata.tags {
        *tag = crate::security::secret_scanner::redact_secrets(tag);
    }
    for section in &mut spec.sections {
        for block in &mut section.blocks {
            block.content = crate::security::secret_scanner::redact_secrets(&block.content);
        }
    }
    let support = item.supporting_sessions();
    let challenged: HashSet<_> = item
        .assessment
        .iter()
        .flat_map(|assessment| &assessment.observations)
        .filter(|observation| observation.query_type != QueryType::Positive)
        .flat_map(|observation| [&observation.session_id, &observation.source_path])
        .collect();
    let mut raw_references = item
        .pattern_candidate
        .evidence
        .iter()
        .filter(|reference| !challenged.contains(&reference.session_id))
        .collect::<Vec<_>>();
    for observation in item
        .assessment
        .iter()
        .flat_map(|assessment| &assessment.observations)
    {
        if observation.query_type == QueryType::Positive
            && support.contains(&observation.session_id)
        {
            raw_references.extend(&observation.evidence);
        }
    }
    let mut references = Vec::new();
    let mut seen = HashSet::new();
    for reference in raw_references {
        let (Some(first), Some(last)) = (
            reference.message_indices.iter().min(),
            reference.message_indices.iter().max(),
        ) else {
            // Old incomplete pointers are not manufactured into message zero.
            continue;
        };
        if reference.session_id.trim().is_empty() || !reference.relevance.is_finite() {
            return Err(invalid(
                "Candidate contains an invalid original evidence reference",
            ));
        }
        let first =
            u32::try_from(*first).map_err(|_| invalid("Evidence message index is too large"))?;
        let last =
            u32::try_from(*last).map_err(|_| invalid("Evidence message index is too large"))?;
        let excerpt = reference
            .snippet
            .as_deref()
            .map(crate::security::secret_scanner::redact_secrets);
        let pointer = format!("{}:{first}:{last}", reference.session_id);
        let hash = hex::encode(Sha256::digest(
            excerpt.as_deref().unwrap_or(&pointer).as_bytes(),
        ));
        if !seen.insert((reference.session_id.clone(), first, last, hash.clone())) {
            continue;
        }
        references.push(EvidenceRef {
            session_id: reference.session_id.clone(),
            message_range: (first, last),
            snippet_hash: hash,
            source_hash: None,
            level: if excerpt.is_some() {
                EvidenceLevel::Excerpt
            } else {
                EvidenceLevel::Pointer
            },
            excerpt,
            confidence: (item.confidence * reference.relevance).clamp(0.0, 1.0),
        });
    }
    let average = if references.is_empty() {
        0.0
    } else {
        references
            .iter()
            .map(|reference| reference.confidence)
            .sum::<f32>()
            / references.len() as f32
    };
    let supported = usize::from(!references.is_empty());
    let rules = BTreeMap::from([
        (pattern.id, references),
        ("refinement-note".to_string(), Vec::new()),
    ]);
    let evidence = SkillEvidenceIndex {
        coverage: EvidenceCoverage {
            total_rules: rules.len(),
            rules_with_evidence: supported,
            avg_confidence: average,
        },
        rules,
    };
    let state = PublicationState::capture(&directory.join("SKILL.md"))?;
    Ok(UncertaintyPublication {
        format_version: 1,
        output_dir: directory,
        spec_json: serde_json::to_string_pretty(&spec)?,
        markdown: crate::core::spec_lens::compile_markdown(&spec),
        evidence_json: serde_json::to_string_pretty(&evidence)?,
        assets: state.assets,
        approved_at: Utc::now(),
        completed_at: None,
    })
}

fn checked_publication(
    ctx: &AppContext,
    item: &UncertaintyItem,
    args: &UncertaintyPublishArgs,
) -> Result<(UncertaintyPublication, BuildPackage)> {
    if ctx.git.skill_path(&args.name).is_none() {
        return Err(invalid(format!("Invalid new skill ID '{}'", args.name)));
    }
    let directory = match &args.output {
        Some(path) => publication::resolve_output(path)?,
        None if item.publication.is_some() => item
            .publication
            .as_ref()
            .expect("existing receipt")
            .output_dir
            .clone(),
        None => publication::resolve_output(&std::env::current_dir()?.join(&args.name))?,
    };
    let publication = if let Some(saved) = &item.publication {
        if saved.output_dir != directory {
            return Err(invalid(
                "This candidate already has a frozen publication directory; retry that same --output",
            ));
        }
        saved.clone()
    } else {
        prepare_publication(item, &args.name, directory)?
    };
    if publication::resolve_output(&publication.output_dir)? != publication.output_dir {
        return Err(invalid(
            "The publication directory now resolves to a different location; its frozen package was preserved",
        ));
    }
    let skill_path = publication.output_dir.join("SKILL.md");
    let package = BuildPackage::parse(
        &skill_path,
        &publication.spec_json,
        &publication.markdown,
        &publication.evidence_json,
        &PublicationState {
            assets: publication.assets.clone(),
            started: item.publication.is_some(),
        },
    )?;
    if package.spec.metadata.id != args.name {
        return Err(invalid(
            "This candidate already has a frozen skill ID; retry the same --name",
        ));
    }
    package.check_target(ctx, &skill_path, None, item.publication.is_some())?;
    for (filename, expected) in [
        ("SKILL.md", &publication.markdown),
        ("skill.spec.json", &publication.spec_json),
        ("evidence.json", &publication.evidence_json),
    ] {
        let path = publication.output_dir.join(filename);
        match fs::symlink_metadata(&path) {
            Ok(metadata)
                if metadata.file_type().is_file() && fs::read(&path)? == expected.as_bytes() => {}
            Ok(_) => {
                return Err(invalid(format!(
                    "Publication would replace existing data at {}; choose an empty output directory or restore the exact authorized file",
                    path.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let current_assets = PublicationState::capture(&skill_path)?.assets;
    if current_assets != publication.assets {
        return Err(invalid(
            "Companion files changed after publication was authorized; the frozen package and current files were preserved",
        ));
    }
    Ok((publication, package))
}

fn run_publish(ctx: &AppContext, args: &UncertaintyPublishArgs) -> Result<()> {
    if !args.approve {
        let items = read_queue(ctx)?;
        let candidate = item(&items, &args.id)?;
        let (publication, package) = checked_publication(ctx, candidate, args)?;
        return emit_publication(ctx, "preview", candidate, &publication, &package);
    }
    let _lock = publication::lock(ctx)?;
    let mut items = read_queue(ctx)?;
    let position = items
        .iter()
        .position(|item| item.id == args.id)
        .ok_or_else(|| invalid(format!("Unknown uncertainty '{}'", args.id)))?;
    let (mut publication, package) = checked_publication(ctx, &items[position], args)?;
    let already_published = publication.completed_at.is_some();
    if items[position].publication.is_none() {
        items[position].publication = Some(publication.clone());
        items[position].updated_at = Utc::now();
        save_queue(ctx, &items)?;
    }
    // Authorization is durable before any source or canonical package is written.
    for (filename, bytes) in [
        ("SKILL.md", &publication.markdown),
        ("skill.spec.json", &publication.spec_json),
        ("evidence.json", &publication.evidence_json),
    ] {
        atomic_write(&publication.output_dir.join(filename), bytes.as_bytes())?;
    }
    package.publish(ctx, &publication.output_dir.join("SKILL.md"))?;
    // Even a completed receipt must reconcile missing database/search/source
    // projections before reporting success. Exact replay does not add a Git
    // revision, and an existing completion timestamp remains the original one.
    if !already_published {
        publication.completed_at = Some(Utc::now());
        items[position].publication = Some(publication.clone());
        items[position].updated_at = Utc::now();
        save_queue(ctx, &items)?;
    }
    emit_publication(
        ctx,
        if already_published {
            "already_published"
        } else {
            "published"
        },
        &items[position],
        &publication,
        &package,
    )
}

fn emit_publication(
    ctx: &AppContext,
    status: &str,
    item: &UncertaintyItem,
    publication: &UncertaintyPublication,
    package: &BuildPackage,
) -> Result<()> {
    let evidence: SkillEvidenceIndex = serde_json::from_str(&publication.evidence_json)?;
    if ctx.output_format != OutputFormat::Human {
        crate::cli::output::emit_json(&json!({
            "status":status, "uncertainty_id":item.id, "skill_id":package.spec.metadata.id,
            "output_dir":publication.output_dir, "spec":package.spec, "evidence":evidence,
            "assets":publication.assets.metadata(), "resolution":item.status,
            "published":publication.completed_at.is_some(), "requires_approval":status == "preview",
        }))
    } else {
        println!(
            "{status}: {} from uncertainty {}",
            package.spec.metadata.id, item.id
        );
        println!("Output: {}", publication.output_dir.display());
        println!(
            "Evidence: {} of {} blocks have source references",
            evidence.coverage.rules_with_evidence, evidence.coverage.total_rules
        );
        if status == "preview" {
            println!("\n{}", publication.markdown);
            println!("Run the same command with --approve to publish this new skill.");
        } else {
            println!("Load with: ms load {}", package.spec.metadata.id);
        }
        Ok(())
    }
}
