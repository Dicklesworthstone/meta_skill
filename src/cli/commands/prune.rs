//! ms prune - Prune tombstoned/outdated data
//!
//! Tombstones are created when files are "deleted" within ms-managed directories.
//! This command lists, purges, or restores tombstoned items. It also supports
//! skill pruning analysis to surface low-usage, low-quality, and high-similarity
//! candidates (proposal-first; no destructive actions).

mod merge;

use clap::{Args, Subcommand};
use colored::Colorize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::PathBuf;
use which::which;

use crate::app::AppContext;
use crate::beads::{BeadsClient, CreateIssueRequest, IssueType, Priority};
use crate::cli::output::OutputFormat;
use crate::cli::output::{HumanLayout, emit_human};
use crate::core::spec_lens::{compile_markdown, parse_markdown};
use crate::error::{MsError, Result};
use crate::search::embeddings::VectorIndex;
use crate::security::SafetyGate;
use crate::storage::Database;
use crate::storage::TombstoneManager;
use crate::storage::conn::ConnectionExt;
use fsqlite::compat::RowExt;

use crate::ms_params as params;

#[derive(Args, Debug)]
pub struct PruneArgs {
    #[command(subcommand)]
    pub command: Option<PruneCommand>,

    /// Dry run - show what would be pruned (list/apply/review)
    #[arg(long, global = true)]
    pub dry_run: bool,

    /// Older than N days (for list command)
    #[arg(long, global = true)]
    pub older_than: Option<u32>,
}

#[derive(Subcommand, Debug)]
pub enum PruneCommand {
    /// List tombstoned items (default if no subcommand)
    List,

    /// Purge (permanently delete) tombstoned items
    Purge(PurgeArgs),

    /// Restore a tombstoned item
    Restore(RestoreArgs),

    /// Show tombstone statistics
    Stats,

    /// Analyze skills for pruning candidates
    Analyze(AnalyzeArgs),

    /// Propose prune actions (merge/deprecate)
    Proposals(AnalyzeArgs),

    /// Review proposals interactively
    Review(ReviewArgs),

    /// Apply a specific proposal
    Apply(ApplyArgs),

    /// Detect skills whose original source was renamed or removed (issue #158)
    StaleSources(StaleSourcesArgs),
}

#[derive(Args, Debug)]
pub struct AnalyzeArgs {
    /// Usage window in days
    #[arg(long, default_value = "30")]
    pub days: u32,

    /// Minimum usage within window before flagging
    #[arg(long, default_value = "5")]
    pub min_usage: u32,

    /// Maximum quality score before flagging
    #[arg(long, default_value = "0.3")]
    pub max_quality: f64,

    /// Similarity threshold (0-1)
    #[arg(long, default_value = "0.85")]
    pub similarity: f32,

    /// Max results per category
    #[arg(long, default_value = "10")]
    pub limit: usize,

    /// Similarity neighbors per skill
    #[arg(long, default_value = "5")]
    pub per_skill: usize,

    /// Minimum sections before proposing a split
    #[arg(long, default_value = "6")]
    pub split_min_sections: usize,

    /// Maximum child drafts per split proposal
    #[arg(long, default_value = "3")]
    pub split_max_children: usize,

    /// Emit beads issues for proposals
    #[arg(long)]
    pub emit_beads: bool,
}

#[derive(Args, Debug)]
pub struct ReviewArgs {
    #[command(flatten)]
    pub analyze: AnalyzeArgs,

    /// Disable interactive prompts (print only)
    #[arg(long)]
    pub no_prompt: bool,
}

#[derive(Args, Debug)]
pub struct ApplyArgs {
    /// Proposal spec (e.g., merge:a,b or deprecate:skill)
    pub proposal: String,

    /// Confirm apply (required unless --dry-run)
    #[arg(long)]
    pub approve: bool,

    /// Optional replacement target (for deprecate)
    #[arg(long)]
    pub replacement: Option<String>,

    /// New result skill ID for merge (defaults to <first-source>-merged)
    #[arg(long)]
    pub target: Option<String>,

    /// Optional reason override
    #[arg(long)]
    pub reason: Option<String>,
}

#[derive(Args, Debug)]
pub struct PurgeArgs {
    /// Tombstone ID to purge (or "all" for all tombstones)
    pub id: String,

    /// Approve the purge (required for destructive operation)
    #[arg(long)]
    pub approve: bool,

    /// Purge all tombstones older than N days
    #[arg(long)]
    pub older_than: Option<u32>,
}

#[derive(Args, Debug)]
pub struct RestoreArgs {
    /// Tombstone ID to restore
    pub id: String,
}

#[derive(Args, Debug)]
pub struct StaleSourcesArgs {
    /// Remove the stale skills (default is report-only). Deletion goes
    /// through the 2PC transaction manager, so the skill content remains
    /// recoverable from the git archive history.
    #[arg(long)]
    pub remove: bool,
}

pub fn run(ctx: &AppContext, args: &PruneArgs) -> Result<()> {
    let command = args.command.as_ref().unwrap_or(&PruneCommand::List);

    match command {
        PruneCommand::List => run_list(ctx, args),
        PruneCommand::Purge(purge_args) => run_purge(ctx, purge_args),
        PruneCommand::Restore(restore_args) => run_restore(ctx, restore_args),
        PruneCommand::Stats => run_stats(ctx),
        PruneCommand::Analyze(analyze_args) => run_analyze(ctx, analyze_args),
        PruneCommand::Proposals(proposals_args) => run_proposals(ctx, proposals_args, args.dry_run),
        PruneCommand::Review(review_args) => run_review(ctx, review_args, args.dry_run),
        PruneCommand::Apply(apply_args) => run_apply(ctx, apply_args, args.dry_run),
        PruneCommand::StaleSources(stale_args) => run_stale_sources(ctx, stale_args, args.dry_run),
    }
}

/// A skill whose recorded origin path no longer exists while the index root
/// it was discovered under still does — the rename/removal signature.
#[derive(Debug, Clone, serde::Serialize)]
struct StaleSourceEntry {
    skill_id: String,
    name: String,
    origin_path: String,
    origin_root: String,
    usage_count: u64,
    feedback_count: u64,
}

/// Detect (and optionally remove) skills whose true source is gone.
///
/// Detection is based on the `skill_origins` provenance table written by
/// `ms index` — NOT on `skills.source_path`, which the 2PC commit points at
/// ms's own archive location (a path that always exists and therefore can
/// never go stale). Scoping the check to "origin path gone, origin root still
/// present" distinguishes a renamed/removed skill source from a whole tree
/// being unplugged, which is what made naive external-root checks flood with
/// false positives (issue #158). Skills without a recorded origin
/// (pre-migration rows, imports, bundles) are exempt.
fn run_stale_sources(ctx: &AppContext, args: &StaleSourcesArgs, dry_run: bool) -> Result<()> {
    let origins = ctx.db.list_skill_origins()?;

    let mut stale: Vec<StaleSourceEntry> = Vec::new();
    let mut unrooted: usize = 0;
    for origin in origins {
        if std::path::Path::new(&origin.origin_path).exists() {
            continue;
        }
        if !std::path::Path::new(&origin.origin_root).exists() {
            // The whole configured root is absent (unmounted / removed tree).
            // Likely intentional — never auto-flag, and never auto-remove.
            unrooted += 1;
            continue;
        }
        stale.push(StaleSourceEntry {
            usage_count: ctx.db.count_skill_usage(&origin.skill_id)?,
            feedback_count: ctx.db.count_skill_feedback(&origin.skill_id)?,
            skill_id: origin.skill_id,
            name: origin.skill_name,
            origin_path: origin.origin_path,
            origin_root: origin.origin_root,
        });
    }

    let remove = args.remove && !dry_run;
    let mut removed: Vec<String> = Vec::new();
    if remove && !stale.is_empty() {
        // Removal touches the Tantivy index as well as the DB/archive, so
        // fail fast if the search index is read-only (e.g. a live
        // `ms mcp serve` holds the writer lock).
        ctx.require_writable_search()?;
        let tx_mgr =
            crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?;
        for entry in &stale {
            // 2PC delete: git archive commit + SQLite row (which also drops
            // the origin + embedding side rows). Content stays recoverable
            // from the archive's git history.
            tx_mgr.delete_skill_locked(&entry.skill_id)?;
            ctx.search.delete_skill(&entry.skill_id)?;
            removed.push(entry.skill_id.clone());
        }
        ctx.search.commit()?;
    }

    if ctx.output_format != OutputFormat::Human {
        let output = json!({
            "stale_sources": stale,
            "count": stale.len(),
            "unrooted_count": unrooted,
            "removed": removed,
            "dry_run": dry_run,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if stale.is_empty() {
        println!("No stale skill sources found.");
        if unrooted > 0 {
            println!(
                "  ({unrooted} skill(s) come from index roots that are currently absent — \
                 not flagged)"
            );
        }
        return Ok(());
    }

    println!("{}", "Stale Skill Sources".bold());
    println!("{}", "─".repeat(60));
    println!();
    for entry in &stale {
        println!("{}  ({})", entry.skill_id.cyan(), entry.name.dimmed());
        println!("    source gone: {}", entry.origin_path);
        println!("    index root:  {}", entry.origin_root.dimmed());
        println!(
            "    references:  {} usage, {} feedback",
            entry.usage_count, entry.feedback_count
        );
        if removed.iter().any(|id| id == &entry.skill_id) {
            println!("    {}", "removed".red());
        }
        println!();
    }
    println!(
        "Total: {} stale skill(s){}",
        stale.len().to_string().cyan(),
        if unrooted > 0 {
            format!(" ({unrooted} skipped: index root absent)")
        } else {
            String::new()
        }
    );
    if remove {
        println!(
            "Removed {} skill(s). Content remains recoverable from the archive git history.",
            removed.len()
        );
    } else if args.remove && dry_run {
        println!("  (dry run - no changes made)");
    } else {
        println!("Run 'ms prune stale-sources --remove' to delete these rows.");
    }

    Ok(())
}

#[derive(Debug, Clone, serde::Serialize)]
struct UsageCandidate {
    skill_id: String,
    name: String,
    uses: u64,
    window_days: u32,
}

#[derive(Debug, Clone, serde::Serialize)]
struct QualityCandidate {
    skill_id: String,
    name: String,
    quality_score: f64,
}

#[derive(Debug, Clone, serde::Serialize)]
struct SimilarityCandidate {
    skill_a: String,
    skill_b: String,
    name_a: String,
    name_b: String,
    similarity: f32,
}

#[derive(Debug, Clone, serde::Serialize)]
struct ToolchainCandidate {
    skill_id: String,
    name: String,
    expected_tools: Vec<String>,
    missing_tools: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct DeprecateProposal {
    skill_id: String,
    name: String,
    rationale: String,
}

#[derive(Debug, Clone, serde::Serialize)]
struct MergeProposal {
    sources: Vec<String>,
    target_id: String,
    target_name: String,
    similarity: f32,
    rationale: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    blocked_reason: Option<String>,
}

#[derive(Debug, Clone)]
struct ProposalSet {
    deprecate: Vec<DeprecateProposal>,
    merge: Vec<MergeProposal>,
    split: Vec<SplitProposal>,
    candidate_count: usize,
    total_skills: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
struct SplitProposal {
    skill_id: String,
    name: String,
    rationale: String,
    children: Vec<SplitChildDraft>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    draft_paths: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct SplitChildDraft {
    id: String,
    name: String,
    sections: Vec<String>,
}

fn run_analyze(ctx: &AppContext, args: &AnalyzeArgs) -> Result<()> {
    let analysis = analyze_candidates(ctx, args)?;
    let low_usage = analysis.low_usage;
    let low_quality = analysis.low_quality;
    let similarity_pairs = analysis.similarity_pairs;
    let toolchain_mismatch = analysis.toolchain_mismatch;

    if ctx.output_format != OutputFormat::Human {
        let output = json!({
            "status": "analysis",
            "window_days": args.days,
            "min_usage": args.min_usage,
            "max_quality": args.max_quality,
            "similarity_threshold": args.similarity,
            "candidates": {
                "low_usage": low_usage,
                "low_quality": low_quality,
                "high_similarity": similarity_pairs,
                "toolchain_mismatch": toolchain_mismatch,
            },
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    let mut layout = HumanLayout::new();
    layout.title("Prune Analysis");
    layout
        .kv("Usage window", &format!("{} days", args.days))
        .kv("Min usage", &args.min_usage.to_string())
        .kv("Max quality", &format!("{:.2}", args.max_quality))
        .kv("Similarity", &format!("{:.2}", args.similarity))
        .blank();

    layout.section("Low Usage");
    if low_usage.is_empty() {
        layout.bullet("None");
    } else {
        for candidate in &low_usage {
            layout.bullet(&format!(
                "{} ({}) - {} uses",
                candidate.name, candidate.skill_id, candidate.uses
            ));
        }
    }

    layout.section("Low Quality");
    if low_quality.is_empty() {
        layout.bullet("None");
    } else {
        for candidate in &low_quality {
            layout.bullet(&format!(
                "{} ({}) - score {:.2}",
                candidate.name, candidate.skill_id, candidate.quality_score
            ));
        }
    }

    layout.section("High Similarity");
    if similarity_pairs.is_empty() {
        layout.bullet("None");
    } else {
        for pair in &similarity_pairs {
            layout.bullet(&format!(
                "{} ↔ {} ({} ↔ {}) score {:.2}",
                pair.name_a, pair.name_b, pair.skill_a, pair.skill_b, pair.similarity
            ));
        }
    }

    layout.section("Toolchain Mismatch");
    if toolchain_mismatch.is_empty() {
        layout.bullet("None");
    } else {
        for candidate in &toolchain_mismatch {
            layout.bullet(&format!(
                "{} ({}) missing {}",
                candidate.name,
                candidate.skill_id,
                candidate.missing_tools.join(", ")
            ));
        }
    }

    emit_human(layout);
    Ok(())
}

fn merge_proposal_blocker(error: &MsError) -> bool {
    matches!(
        error,
        MsError::ValidationFailed(_)
            | MsError::InvalidSkill(_)
            | MsError::SkillNotFound(_)
            | MsError::CyclicInheritance { .. }
            | MsError::ParentSkillNotFound { .. }
    )
}

fn build_proposals(ctx: &AppContext, args: &AnalyzeArgs, dry_run: bool) -> Result<ProposalSet> {
    let analysis = analyze_candidates(ctx, args)?;
    let mut rationale_map: HashMap<String, Vec<String>> = HashMap::new();
    let mut candidate_ids: HashSet<String> = HashSet::new();

    for candidate in &analysis.low_usage {
        rationale_map
            .entry(candidate.skill_id.clone())
            .or_default()
            .push(format!(
                "usage {} in last {}d",
                candidate.uses, candidate.window_days
            ));
        candidate_ids.insert(candidate.skill_id.clone());
    }
    for candidate in &analysis.low_quality {
        rationale_map
            .entry(candidate.skill_id.clone())
            .or_default()
            .push(format!(
                "quality {:.2} < {:.2}",
                candidate.quality_score, args.max_quality
            ));
        candidate_ids.insert(candidate.skill_id.clone());
    }
    for candidate in &analysis.toolchain_mismatch {
        rationale_map
            .entry(candidate.skill_id.clone())
            .or_default()
            .push(format!(
                "missing tools: {}",
                candidate.missing_tools.join(", ")
            ));
        candidate_ids.insert(candidate.skill_id.clone());
    }

    let mut deprecate = Vec::new();
    for skill in &analysis.skills {
        let Some(rationales) = rationale_map.get(&skill.id) else {
            continue;
        };
        let rationale = rationales.join("; ");
        deprecate.push(DeprecateProposal {
            skill_id: skill.id.clone(),
            name: skill.name.clone(),
            rationale,
        });
    }

    deprecate.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
    if deprecate.len() > args.limit {
        deprecate.truncate(args.limit);
    }

    let mut merge = Vec::new();
    for pair in &analysis.similarity_pairs {
        let (preferred_id, target_name) = pick_merge_target(
            pair,
            &analysis.usage_map,
            &analysis.quality_map,
            &analysis.name_map,
        );
        let other_id = if preferred_id == pair.skill_a {
            &pair.skill_b
        } else {
            &pair.skill_a
        };
        merge.push(MergeProposal {
            sources: vec![preferred_id.clone(), other_id.clone()],
            target_id: format!("{preferred_id}-merged"),
            target_name,
            similarity: pair.similarity,
            rationale: format!(
                "similarity {:.2} >= {:.2}",
                pair.similarity, args.similarity
            ),
            draft_path: None,
            blocked_reason: None,
        });
        candidate_ids.insert(pair.skill_a.clone());
        candidate_ids.insert(pair.skill_b.clone());
    }
    merge.sort_by(|a, b| {
        b.similarity
            .partial_cmp(&a.similarity)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if merge.len() > args.limit {
        merge.truncate(args.limit);
    }
    for proposal in &mut merge {
        match merge::prepare(
            ctx,
            &proposal.sources,
            &proposal.target_id,
            Some(&proposal.rationale),
            dry_run,
        ) {
            Ok(path) => proposal.draft_path = Some(path.display().to_string()),
            Err(error) if merge_proposal_blocker(&error) => {
                proposal.blocked_reason = Some(error.to_string());
            }
            Err(error) => return Err(error),
        }
    }

    let mut split = analysis.split_proposals.clone();
    split.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
    if split.len() > args.limit {
        split.truncate(args.limit);
    }
    for proposal in &mut split {
        let draft_paths =
            split_draft_paths(&ctx.ms_root, &proposal.skill_id, proposal.children.len());
        proposal.draft_paths = draft_paths
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        if !dry_run {
            let Some(skill) = ctx.db.get_skill(&proposal.skill_id)? else {
                return Err(MsError::SkillNotFound(format!(
                    "skill not found: {}",
                    proposal.skill_id
                )));
            };
            let specs =
                split_specs_from_skill(&skill, proposal.children.len(), Some(&proposal.rationale))?;
            for (idx, spec) in specs.into_iter().enumerate() {
                let draft = compile_markdown(&spec);
                if let Some(path) = draft_paths.get(idx) {
                    write_draft(path, &draft)?;
                }
            }
        }
    }
    for proposal in &split {
        candidate_ids.insert(proposal.skill_id.clone());
    }

    Ok(ProposalSet {
        deprecate,
        merge,
        split,
        candidate_count: candidate_ids.len(),
        total_skills: analysis.skills.len(),
    })
}

fn run_proposals(ctx: &AppContext, args: &AnalyzeArgs, dry_run: bool) -> Result<()> {
    let proposals = build_proposals(ctx, args, dry_run)?;
    let mut created_beads = Vec::new();

    if args.emit_beads {
        created_beads = emit_beads(
            ctx,
            &proposals.deprecate,
            &proposals.merge,
            &proposals.split,
        )?;
    }

    if ctx.output_format != OutputFormat::Human {
        let mut output = json!({
            "status": "proposals_ready",
            "window_days": args.days,
            "min_usage": args.min_usage,
            "max_quality": args.max_quality,
            "similarity_threshold": args.similarity,
            "proposals": {
                "deprecate": proposals.deprecate,
                "merge": proposals.merge,
                "split": proposals.split,
            },
            "stats": {
                "total_skills": proposals.total_skills,
                "candidates": proposals.candidate_count,
                "merge_proposals": proposals.merge.len(),
                "blocked_merges": proposals
                    .merge
                    .iter()
                    .filter(|proposal| proposal.blocked_reason.is_some())
                    .count(),
                "deprecate_proposals": proposals.deprecate.len(),
                "split_proposals": proposals.split.len(),
            },
        });
        if args.emit_beads {
            let beads_summary: Vec<_> = created_beads
                .iter()
                .map(|issue| json!({"id": issue.id, "title": issue.title}))
                .collect();
            if let Some(obj) = output.as_object_mut() {
                obj.insert(
                    "beads".to_string(),
                    json!({
                        "emitted": true,
                        "created": beads_summary,
                    }),
                );
            }
        }
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    let mut layout = HumanLayout::new();
    layout.title("Prune Proposals");
    layout
        .kv("Usage window", &format!("{} days", args.days))
        .kv("Min usage", &args.min_usage.to_string())
        .kv("Max quality", &format!("{:.2}", args.max_quality))
        .kv("Similarity", &format!("{:.2}", args.similarity))
        .kv("Candidates", &proposals.candidate_count.to_string())
        .kv(
            "Deprecate proposals",
            &proposals.deprecate.len().to_string(),
        )
        .kv("Merge proposals", &proposals.merge.len().to_string())
        .kv("Split proposals", &proposals.split.len().to_string())
        .blank();

    layout.section("Deprecate");
    if proposals.deprecate.is_empty() {
        layout.bullet("None");
    } else {
        for proposal in &proposals.deprecate {
            layout.bullet(&format!(
                "{} ({}) - {}",
                proposal.name, proposal.skill_id, proposal.rationale
            ));
        }
    }

    layout.section("Merge");
    if proposals.merge.is_empty() {
        layout.bullet("None");
    } else {
        for proposal in &proposals.merge {
            let mut line = format!(
                "{} + {} -> {} ({}) score {:.2}",
                proposal.sources[0],
                proposal.sources[1],
                proposal.target_id,
                proposal.target_name,
                proposal.similarity
            );
            if let Some(path) = &proposal.draft_path {
                line.push_str(&format!(" (draft: {path})"));
            }
            if let Some(reason) = &proposal.blocked_reason {
                line.push_str(&format!(" (blocked: {reason})"));
            }
            layout.bullet(&line);
        }
    }

    layout.section("Split");
    if proposals.split.is_empty() {
        layout.bullet("None");
    } else {
        for proposal in &proposals.split {
            let mut line = format!(
                "{} ({}) - {} ({} children)",
                proposal.name,
                proposal.skill_id,
                proposal.rationale,
                proposal.children.len()
            );
            if let Some(path) = proposal.draft_paths.first() {
                line.push_str(&format!(" (draft: {path})"));
            }
            layout.bullet(&line);
        }
    }

    if args.emit_beads {
        layout.section("Beads");
        if created_beads.is_empty() {
            layout.bullet("No proposals emitted");
        } else {
            for issue in &created_beads {
                layout.bullet(&format!("{} ({})", issue.title, issue.id));
            }
        }
    }

    emit_human(layout);
    Ok(())
}

fn review_source_is_active(ctx: &AppContext, id: &str) -> Result<bool> {
    Ok(ctx
        .db
        .get_skill(id)?
        .is_some_and(|skill| !skill.is_deprecated)
        && ctx.db.resolve_alias(id)?.is_none())
}

fn run_review(ctx: &AppContext, args: &ReviewArgs, dry_run: bool) -> Result<()> {
    if ctx.output_format != OutputFormat::Human || args.no_prompt {
        return run_proposals(ctx, &args.analyze, true);
    }

    let proposals = build_proposals(ctx, &args.analyze, dry_run)?;
    if proposals.deprecate.is_empty() && proposals.merge.is_empty() && proposals.split.is_empty() {
        println!("No proposals to review.");
        return Ok(());
    }

    println!(
        "Reviewing prune proposals{}",
        if dry_run { " (dry-run)" } else { "" }
    );

    for proposal in &proposals.merge {
        if let Some(reason) = &proposal.blocked_reason {
            println!("\nMerge {}: blocked: {reason}", proposal.sources.join(", "));
            continue;
        }
        let mut unavailable = Vec::new();
        for source in &proposal.sources {
            if !review_source_is_active(ctx, source)? {
                unavailable.push(source.as_str());
            }
        }
        if !unavailable.is_empty() {
            println!(
                "\nSkipping merge {}: sources already retired or redirected: {}",
                proposal.sources.join(", "),
                unavailable.join(", ")
            );
            continue;
        }
        println!(
            "\nMerge: {} + {} -> {} ({})\n  Rationale: {}",
            proposal.sources[0],
            proposal.sources[1],
            proposal.target_id,
            proposal.target_name,
            proposal.rationale
        );
        let preview = match apply_merge(
            ctx,
            &proposal.sources,
            Some(&proposal.target_id),
            None,
            false,
            true,
        ) {
            Ok(preview) => preview,
            Err(error) if merge_proposal_blocker(&error) => {
                println!("  Blocked: {error}");
                continue;
            }
            Err(error) => return Err(error),
        };
        print_apply_outcome(&preview);
        if prompt_yes_no("Apply merge? [y/N] ")? {
            let outcome = apply_merge(
                ctx,
                &proposal.sources,
                Some(&proposal.target_id),
                None,
                true,
                dry_run,
            )?;
            print_apply_outcome(&outcome);
        }
    }

    // Accepted merges already retired their sources. Do not prompt for a
    // second, contradictory operation on those same packages.
    for proposal in &proposals.deprecate {
        if !review_source_is_active(ctx, &proposal.skill_id)? {
            continue;
        }
        println!(
            "\nDeprecate: {} ({})\n  Rationale: {}",
            proposal.name, proposal.skill_id, proposal.rationale
        );
        if prompt_yes_no("Apply deprecate? [y/N] ")? {
            let replacement = prompt_optional("Replacement skill id (optional): ")?;
            let reason = Some(proposal.rationale.clone());
            let outcome = apply_deprecate(
                ctx,
                &proposal.skill_id,
                replacement.as_deref(),
                reason.as_deref(),
                true,
                dry_run,
            )?;
            print_apply_outcome(&outcome);
        }
    }

    for proposal in &proposals.split {
        if !review_source_is_active(ctx, &proposal.skill_id)? {
            continue;
        }
        println!(
            "\nSplit: {} ({})\n  Rationale: {}",
            proposal.name, proposal.skill_id, proposal.rationale
        );
        println!("  Children: {}", proposal.children.len());
        if prompt_yes_no("Apply split? [y/N] ")? {
            let outcome = apply_split(
                ctx,
                &proposal.skill_id,
                Some(proposal.children.len()),
                Some(proposal.rationale.as_str()),
                true,
                dry_run,
            )?;
            print_apply_outcome(&outcome);
        }
    }

    Ok(())
}

fn run_apply(ctx: &AppContext, args: &ApplyArgs, dry_run: bool) -> Result<()> {
    if !dry_run && !args.approve {
        return Err(MsError::ApprovalRequired(
            "apply requires --approve (or use --dry-run)".to_string(),
        ));
    }

    let spec = parse_proposal_spec(&args.proposal)?;
    let outcome = match spec {
        ProposalSpec::Merge { sources } => apply_merge(
            ctx,
            &sources,
            args.target.as_deref(),
            args.reason.as_deref(),
            args.approve,
            dry_run,
        )?,
        ProposalSpec::Deprecate { skill_id } => apply_deprecate(
            ctx,
            &skill_id,
            args.replacement.as_deref(),
            args.reason.as_deref(),
            args.approve,
            dry_run,
        )?,
        ProposalSpec::Split { skill_id } => apply_split(
            ctx,
            &skill_id,
            None,
            args.reason.as_deref(),
            args.approve,
            dry_run,
        )?,
    };

    if ctx.output_format != OutputFormat::Human {
        let payload = json!({
            "status": "ok",
            "action": outcome.action,
            "dry_run": outcome.dry_run,
            "message": outcome.message,
            "warnings": outcome.warnings,
            "result": outcome.details,
            "drafts": outcome
                .drafts
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        print_apply_outcome(&outcome);
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct ApplyOutcome {
    action: String,
    dry_run: bool,
    message: String,
    drafts: Vec<PathBuf>,
    warnings: Vec<String>,
    details: Option<Value>,
}

#[derive(Debug, Clone)]
enum ProposalSpec {
    Merge { sources: Vec<String> },
    Deprecate { skill_id: String },
    Split { skill_id: String },
}

fn parse_proposal_spec(input: &str) -> Result<ProposalSpec> {
    let input = input.trim();
    let (kind, rest) = input
        .split_once(':')
        .ok_or_else(|| MsError::ValidationFailed("proposal must be type:id".to_string()))?;
    match kind.trim().to_lowercase().as_str() {
        "merge" => {
            let sources: Vec<String> = rest
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if sources.len() < 2 {
                return Err(MsError::ValidationFailed(
                    "merge requires at least two sources".to_string(),
                ));
            }
            Ok(ProposalSpec::Merge { sources })
        }
        "deprecate" => {
            let skill_id = rest.trim();
            if skill_id.is_empty() {
                return Err(MsError::ValidationFailed(
                    "deprecate requires a skill id".to_string(),
                ));
            }
            Ok(ProposalSpec::Deprecate {
                skill_id: skill_id.to_string(),
            })
        }
        "split" => {
            let skill_id = rest.trim();
            if skill_id.is_empty() {
                return Err(MsError::ValidationFailed(
                    "split requires a skill id".to_string(),
                ));
            }
            Ok(ProposalSpec::Split {
                skill_id: skill_id.to_string(),
            })
        }
        other => Err(MsError::ValidationFailed(format!(
            "unknown proposal type: {other}"
        ))),
    }
}

fn split_specs_from_skill(
    skill: &crate::storage::sqlite::SkillRecord,
    child_count: usize,
    reason: Option<&str>,
) -> Result<Vec<crate::core::SkillSpec>> {
    let spec = parse_markdown(&skill.body)
        .map_err(|e| MsError::ValidationFailed(format!("failed to parse {}: {}", skill.id, e)))?;
    if spec.sections.len() < 2 {
        return Err(MsError::ValidationFailed(
            "not enough sections to split".to_string(),
        ));
    }

    let child_count = child_count.max(2).min(spec.sections.len());
    let chunk_size = spec.sections.len().div_ceil(child_count);
    let mut specs = Vec::new();
    for (idx, chunk) in spec.sections.chunks(chunk_size).enumerate() {
        let mut child_spec = spec.clone();
        child_spec.sections = chunk.to_vec();
        child_spec.metadata.id = format!("{}-part-{}", skill.id, idx + 1);
        child_spec.metadata.name = format!("{} (Part {})", skill.name, idx + 1);
        let mut description = format!("Split from {}", skill.id);
        if let Some(note) = reason {
            let note = note.trim();
            if !note.is_empty() {
                description = format!("{description}. {note}");
            }
        }
        child_spec.metadata.description = description;
        specs.push(child_spec);
    }
    Ok(specs)
}

fn apply_deprecate(
    ctx: &AppContext,
    skill_id: &str,
    replacement: Option<&str>,
    reason: Option<&str>,
    _approve: bool,
    dry_run: bool,
) -> Result<ApplyOutcome> {
    // Retirement changes how every alias and composed dependent resolves.
    // Admit the writer before changing either the retirement flag or mapping.
    let _lock = if dry_run {
        None
    } else {
        Some(super::alias::alias_write_lock(ctx)?)
    };
    let Some(skill) = ctx.db.get_skill(skill_id)? else {
        return Err(MsError::SkillNotFound(format!(
            "skill not found: {skill_id}"
        )));
    };
    let mut warnings = Vec::new();
    let replacement = replacement
        .map(|target| {
            let resolved = crate::core::resolution::resolve_skill_reference(&ctx.db, target)?
                .ok_or_else(|| {
                    MsError::SkillNotFound(format!("replacement skill not found: {target}"))
                })?;
            if resolved.skill.id == skill.id || resolved.chain.iter().any(|id| id == &skill.id) {
                return Err(MsError::ValidationFailed(
                    "a deprecated skill cannot be its own replacement, including through aliases"
                        .into(),
                ));
            }
            if resolved.skill.is_deprecated {
                return Err(MsError::ValidationFailed(format!(
                    "replacement '{}' is deprecated without an active replacement",
                    resolved.skill.id
                )));
            }
            warnings.extend(resolved.warnings);
            Ok(resolved.skill.id)
        })
        .transpose()?;

    let reason = reason
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| match replacement.as_deref() {
            Some(target) => format!("Deprecated; use {target}"),
            None => "Deprecated via prune".to_string(),
        });

    if !dry_run {
        warnings.extend(super::alias::publish_alias_change(ctx, &skill.id, || {
            ctx.db.update_skill_deprecation(&skill.id, true, Some(&reason))?;
            if let Some(target) = replacement.as_deref() {
                let created_at = chrono::Utc::now().to_rfc3339();
                ctx.db.upsert_alias(&skill.id, target, "deprecated", &created_at)?;
                // Validate using the proposed redirect while the SQLite change
                // is still reversible. A replacement cannot depend on itself
                // through the skill it is retiring.
                let inspection = super::deps::inspect(ctx, target)?;
                if !inspection.plan.is_ok() {
                    return Err(MsError::ValidationFailed(format!(
                        "replacement '{target}' would have unresolved prerequisites after retirement: {}",
                        inspection.to_json(true)["data"]
                    )));
                }
            }
            Ok(())
        })?);
    }

    Ok(ApplyOutcome {
        action: "deprecate".to_string(),
        dry_run,
        message: format!(
            "{} {}",
            if dry_run {
                "Would deprecate"
            } else {
                "Deprecated"
            },
            skill_id
        ),
        drafts: Vec::new(),
        warnings,
        details: None,
    })
}

fn apply_merge(
    ctx: &AppContext,
    sources: &[String],
    target_override: Option<&str>,
    reason: Option<&str>,
    _approve: bool,
    dry_run: bool,
) -> Result<ApplyOutcome> {
    let first = sources.first().ok_or_else(|| {
        MsError::ValidationFailed("merge requires at least two distinct sources".into())
    })?;
    let target = target_override
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{first}-merged"));
    merge::apply(ctx, sources, &target, reason, dry_run)
}

fn apply_split(
    ctx: &AppContext,
    skill_id: &str,
    child_count_override: Option<usize>,
    reason: Option<&str>,
    _approve: bool,
    dry_run: bool,
) -> Result<ApplyOutcome> {
    let Some(skill) = ctx.db.get_skill(skill_id)? else {
        return Err(MsError::SkillNotFound(format!(
            "skill not found: {skill_id}"
        )));
    };
    let mut drafts = Vec::new();
    let section_count = parse_markdown(&skill.body)
        .map_err(|e| MsError::ValidationFailed(format!("failed to parse {skill_id}: {e}")))?
        .sections
        .len();
    let child_count = child_count_override
        .filter(|c| *c >= 2)
        .unwrap_or_else(|| split_child_count(section_count, 3));
    let child_specs = split_specs_from_skill(&skill, child_count, reason)?;
    let draft_paths = split_draft_paths(&ctx.ms_root, skill_id, child_specs.len());
    for (idx, child_spec) in child_specs.into_iter().enumerate() {
        let draft = compile_markdown(&child_spec);
        if let Some(path) = draft_paths.get(idx) {
            if !dry_run {
                write_draft(path, &draft)?;
            }
            drafts.push(path.clone());
        }
    }

    Ok(ApplyOutcome {
        action: "split".to_string(),
        dry_run,
        message: if dry_run {
            format!("Would create {} split drafts", drafts.len())
        } else {
            format!("Created {} split drafts", drafts.len())
        },
        drafts,
        warnings: Vec::new(),
        details: Some(json!({"published": false, "draft_only": true})),
    })
}

fn proposals_dir(ms_root: &PathBuf) -> PathBuf {
    ms_root.join("proposals")
}

fn merge_draft_path(ms_root: &PathBuf, target_id: &str, sources: &[String]) -> PathBuf {
    let draft_name = format!(
        "merge-{}-{}.md",
        safe_filename(target_id),
        safe_filename(&sources.join("-"))
    );
    proposals_dir(ms_root).join(draft_name)
}

fn split_draft_paths(ms_root: &PathBuf, skill_id: &str, count: usize) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for idx in 0..count {
        let draft_name = format!("split-{}-part-{}.md", safe_filename(skill_id), idx + 1);
        paths.push(proposals_dir(ms_root).join(draft_name));
    }
    paths
}

fn write_draft(path: &PathBuf, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            MsError::Config(format!("create proposals dir {}: {err}", parent.display()))
        })?;
    }
    std::fs::write(path, content)
        .map_err(|err| MsError::Config(format!("write proposal {}: {err}", path.display())))?;
    Ok(())
}

fn safe_filename(input: &str) -> String {
    input
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' {
                ch
            } else {
                '-'
            }
        })
        .collect()
}

fn prompt_yes_no(prompt: &str) -> Result<bool> {
    print!("{prompt}");
    io::stdout()
        .flush()
        .map_err(|err| MsError::Config(format!("prompt flush: {err}")))?;
    let mut input = String::new();
    io::stdin()
        .read_line(&mut input)
        .map_err(|err| MsError::Config(format!("prompt read: {err}")))?;
    let normalized = input.trim().to_lowercase();
    Ok(matches!(normalized.as_str(), "y" | "yes"))
}

fn prompt_optional(prompt: &str) -> Result<Option<String>> {
    print!("{prompt}");
    io::stdout()
        .flush()
        .map_err(|err| MsError::Config(format!("prompt flush: {err}")))?;
    let mut input = String::new();
    io::stdin()
        .read_line(&mut input)
        .map_err(|err| MsError::Config(format!("prompt read: {err}")))?;
    let trimmed = input.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

fn print_apply_outcome(outcome: &ApplyOutcome) {
    println!("{}", outcome.message);
    if outcome.dry_run
        && let Some(content) = outcome
            .details
            .as_ref()
            .and_then(|details| details.get("content"))
            .and_then(Value::as_str)
    {
        println!("\n{content}");
    }
    for warning in &outcome.warnings {
        println!("  Warning: {warning}");
    }
    if !outcome.drafts.is_empty() {
        for path in &outcome.drafts {
            println!("  Draft: {}", path.display());
        }
    }
}

struct PruneAnalysis {
    skills: Vec<crate::storage::sqlite::SkillRecord>,
    name_map: HashMap<String, String>,
    usage_map: HashMap<String, u64>,
    quality_map: HashMap<String, f64>,
    low_usage: Vec<UsageCandidate>,
    low_quality: Vec<QualityCandidate>,
    similarity_pairs: Vec<SimilarityCandidate>,
    toolchain_mismatch: Vec<ToolchainCandidate>,
    split_proposals: Vec<SplitProposal>,
}

fn analyze_candidates(ctx: &AppContext, args: &AnalyzeArgs) -> Result<PruneAnalysis> {
    let skills = load_all_skills(ctx.db.as_ref())?;
    let mut name_map = HashMap::new();
    let mut usage_map = HashMap::new();
    let mut quality_map = HashMap::new();
    for skill in &skills {
        name_map.insert(skill.id.clone(), skill.name.clone());
        quality_map.insert(skill.id.clone(), skill.quality_score);
    }

    let cutoff = (chrono::Utc::now() - chrono::Duration::days(i64::from(args.days))).to_rfc3339();

    let mut low_usage = Vec::new();
    let mut low_quality = Vec::new();
    let mut toolchain_mismatch = Vec::new();

    for skill in &skills {
        let uses = usage_since(ctx.db.as_ref(), &skill.id, &cutoff)?;
        usage_map.insert(skill.id.clone(), uses);
        if uses < u64::from(args.min_usage) {
            low_usage.push(UsageCandidate {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                uses,
                window_days: args.days,
            });
        }

        if skill.quality_score < args.max_quality {
            low_quality.push(QualityCandidate {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                quality_score: skill.quality_score,
            });
        }

        let expected_tools = parse_toolchain_tools(&skill.metadata_json);
        if !expected_tools.is_empty() {
            let mut missing_tools = Vec::new();
            for tool in &expected_tools {
                if which(tool).is_err() {
                    missing_tools.push(tool.clone());
                }
            }
            if !missing_tools.is_empty() {
                toolchain_mismatch.push(ToolchainCandidate {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    expected_tools,
                    missing_tools,
                });
            }
        }
    }

    low_usage.sort_by_key(|c| c.uses);
    low_usage.truncate(args.limit);
    low_quality.sort_by(|a, b| {
        a.quality_score
            .partial_cmp(&b.quality_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    low_quality.truncate(args.limit);

    let similarity_pairs = analyze_similarity(ctx, &name_map, args)?;
    let split_proposals = analyze_splits(ctx, &skills, args)?;
    toolchain_mismatch.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
    toolchain_mismatch.truncate(args.limit);

    Ok(PruneAnalysis {
        skills,
        name_map,
        usage_map,
        quality_map,
        low_usage,
        low_quality,
        similarity_pairs,
        toolchain_mismatch,
        split_proposals,
    })
}

fn load_all_skills(db: &Database) -> Result<Vec<crate::storage::sqlite::SkillRecord>> {
    let mut results = Vec::new();
    let mut offset = 0usize;
    let limit = 200usize;
    loop {
        let batch = db.list_skills(limit, offset)?;
        if batch.is_empty() {
            break;
        }
        results.extend(batch.into_iter().filter(|skill| !skill.is_deprecated));
        offset += limit;
    }
    Ok(results)
}

fn usage_since(db: &Database, skill_id: &str, cutoff: &str) -> Result<u64> {
    let count: i64 = db.conn().query_row_map(
        "SELECT COUNT(*) FROM skill_usage WHERE skill_id = ? AND used_at >= ?",
        params![skill_id, cutoff],
        |row| row.get_typed::<i64>(0),
    )?;
    Ok(count.max(0) as u64)
}

fn analyze_similarity(
    ctx: &AppContext,
    name_map: &HashMap<String, String>,
    args: &AnalyzeArgs,
) -> Result<Vec<SimilarityCandidate>> {
    let embeddings: Vec<_> = ctx
        .db
        .get_all_embeddings()?
        .into_iter()
        .filter(|(id, _)| name_map.contains_key(id))
        .collect();
    if embeddings.len() < 2 {
        return Ok(Vec::new());
    }
    let dims = embeddings[0].1.len();
    let mut index = VectorIndex::new(dims);
    for (id, embedding) in &embeddings {
        index.insert(id.clone(), embedding.clone());
    }

    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut pairs = Vec::new();
    for (id, embedding) in &embeddings {
        let matches = index.search(embedding, args.per_skill + 1);
        for (other_id, score) in matches {
            if other_id == *id {
                continue;
            }
            if score < args.similarity {
                continue;
            }
            let (a, b) = if id < &other_id {
                (id.clone(), other_id.clone())
            } else {
                (other_id.clone(), id.clone())
            };
            if !seen.insert((a.clone(), b.clone())) {
                continue;
            }
            pairs.push(SimilarityCandidate {
                skill_a: a.clone(),
                skill_b: b.clone(),
                name_a: name_map.get(&a).cloned().unwrap_or_else(|| a.clone()),
                name_b: name_map.get(&b).cloned().unwrap_or_else(|| b.clone()),
                similarity: score,
            });
        }
    }

    pairs.sort_by(|a, b| {
        b.similarity
            .partial_cmp(&a.similarity)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    pairs.truncate(args.limit);
    Ok(pairs)
}

fn analyze_splits(
    _ctx: &AppContext,
    skills: &[crate::storage::sqlite::SkillRecord],
    args: &AnalyzeArgs,
) -> Result<Vec<SplitProposal>> {
    let mut proposals = Vec::new();
    for skill in skills {
        let Ok(spec) = parse_markdown(&skill.body) else {
            continue;
        };
        let section_count = spec.sections.len();
        if section_count < args.split_min_sections {
            continue;
        }
        let child_count = split_child_count(section_count, args.split_max_children);
        if child_count < 2 {
            continue;
        }
        let children = build_split_children(&spec, &skill.id, &skill.name, child_count);
        let rationale = format!(
            "{} sections >= {}, consider splitting into focused children",
            section_count, args.split_min_sections
        );
        proposals.push(SplitProposal {
            skill_id: skill.id.clone(),
            name: skill.name.clone(),
            rationale,
            children,
            draft_paths: Vec::new(),
        });
    }
    Ok(proposals)
}

fn split_child_count(section_count: usize, max_children: usize) -> usize {
    if section_count < 2 {
        return 0;
    }
    let max_children = max_children.max(2);
    let desired = section_count.div_ceil(4).max(2);
    desired.min(max_children).min(section_count)
}

fn build_split_children(
    spec: &crate::core::SkillSpec,
    skill_id: &str,
    skill_name: &str,
    child_count: usize,
) -> Vec<SplitChildDraft> {
    if child_count == 0 {
        return Vec::new();
    }
    let chunk_size = spec.sections.len().div_ceil(child_count);
    let mut children = Vec::new();
    for (idx, chunk) in spec.sections.chunks(chunk_size).enumerate() {
        let child_id = format!("{}-part-{}", skill_id, idx + 1);
        let child_name = format!("{} (Part {})", skill_name, idx + 1);
        let sections = chunk.iter().map(|s| s.title.clone()).collect();
        children.push(SplitChildDraft {
            id: child_id,
            name: child_name,
            sections,
        });
    }
    children
}

fn parse_toolchain_tools(metadata_json: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<Value>(metadata_json) else {
        return Vec::new();
    };
    let mut tools = Vec::new();
    let mut seen = HashSet::new();
    for key in [
        "tools",
        "toolchain",
        "toolchain_tools",
        "requires_tools",
        "requires-tools",
    ] {
        collect_tools(value.get(key), &mut tools, &mut seen);
    }
    tools
}

fn collect_tools(value: Option<&Value>, tools: &mut Vec<String>, seen: &mut HashSet<String>) {
    let Some(value) = value else {
        return;
    };
    match value {
        Value::Array(items) => {
            for item in items {
                if let Some(tool) = item.as_str() {
                    let tool = tool.trim();
                    if tool.is_empty() {
                        continue;
                    }
                    if seen.insert(tool.to_string()) {
                        tools.push(tool.to_string());
                    }
                }
            }
        }
        Value::String(text) => {
            for tool in text.split(',') {
                let tool = tool.trim();
                if tool.is_empty() {
                    continue;
                }
                if seen.insert(tool.to_string()) {
                    tools.push(tool.to_string());
                }
            }
        }
        _ => {}
    }
}

fn pick_merge_target(
    pair: &SimilarityCandidate,
    usage_map: &HashMap<String, u64>,
    quality_map: &HashMap<String, f64>,
    name_map: &HashMap<String, String>,
) -> (String, String) {
    let usage_a = usage_map.get(&pair.skill_a).copied().unwrap_or(0);
    let usage_b = usage_map.get(&pair.skill_b).copied().unwrap_or(0);
    let quality_a = quality_map.get(&pair.skill_a).copied().unwrap_or(0.0);
    let quality_b = quality_map.get(&pair.skill_b).copied().unwrap_or(0.0);

    let target = if usage_a == usage_b {
        if quality_a >= quality_b {
            pair.skill_a.clone()
        } else {
            pair.skill_b.clone()
        }
    } else if usage_a > usage_b {
        pair.skill_a.clone()
    } else {
        pair.skill_b.clone()
    };

    let target_name = name_map
        .get(&target)
        .cloned()
        .unwrap_or_else(|| target.clone());
    (target, target_name)
}

fn emit_beads(
    ctx: &AppContext,
    deprecate: &[DeprecateProposal],
    merge: &[MergeProposal],
    split: &[SplitProposal],
) -> Result<Vec<crate::beads::Issue>> {
    let work_dir = beads_work_dir(&ctx.ms_root);
    let client = BeadsClient::new().with_work_dir(work_dir);
    if !client.is_available() {
        return Err(MsError::BeadsUnavailable(
            "beads (br/bd) not available (install beads_rust or configure PATH)".to_string(),
        ));
    }

    let mut created = Vec::new();
    let mut index = 1usize;

    for proposal in merge {
        if proposal.blocked_reason.is_some() {
            continue;
        }
        let title = format!(
            "ms-prune-{:03}: Merge {} + {}",
            index, proposal.sources[0], proposal.sources[1]
        );
        let description = format!(
            "Type: merge\nSources: {} + {}\nTarget: {} ({})\nSimilarity: {:.2}\nRationale: {}",
            proposal.sources[0],
            proposal.sources[1],
            proposal.target_id,
            proposal.target_name,
            proposal.similarity,
            proposal.rationale
        );
        let req = CreateIssueRequest::new(title)
            .with_type(IssueType::Task)
            .with_priority(2 as Priority)
            .with_description(description)
            .with_label("prune")
            .with_label("proposal")
            .with_label("merge");
        created.push(client.create(&req)?);
        index += 1;
    }

    for proposal in split {
        let title = format!("ms-prune-{:03}: Split {}", index, proposal.skill_id);
        let description = format!(
            "Type: split\nSkill: {} ({})\nRationale: {}\nChildren: {}",
            proposal.skill_id,
            proposal.name,
            proposal.rationale,
            proposal.children.len()
        );
        let req = CreateIssueRequest::new(title)
            .with_type(IssueType::Task)
            .with_priority(2 as Priority)
            .with_description(description)
            .with_label("prune")
            .with_label("proposal")
            .with_label("split");
        created.push(client.create(&req)?);
        index += 1;
    }

    for proposal in deprecate {
        let title = format!("ms-prune-{:03}: Deprecate {}", index, proposal.skill_id);
        let description = format!(
            "Type: deprecate\nSkill: {} ({})\nRationale: {}",
            proposal.skill_id, proposal.name, proposal.rationale
        );
        let req = CreateIssueRequest::new(title)
            .with_type(IssueType::Task)
            .with_priority(3 as Priority)
            .with_description(description)
            .with_label("prune")
            .with_label("proposal")
            .with_label("deprecate");
        created.push(client.create(&req)?);
        index += 1;
    }

    Ok(created)
}

fn beads_work_dir(ms_root: &PathBuf) -> PathBuf {
    let mut candidates = Vec::new();
    candidates.push(ms_root.clone());
    if let Some(parent) = ms_root.parent() {
        candidates.push(parent.to_path_buf());
    }
    for candidate in &candidates {
        if candidate.join(".beads").is_dir() {
            return candidate.clone();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| ms_root.clone())
}

fn run_list(ctx: &AppContext, args: &PruneArgs) -> Result<()> {
    let manager = TombstoneManager::new(&ctx.ms_root);

    let records = if let Some(days) = args.older_than {
        manager.list_older_than(days)?
    } else {
        manager.list()?
    };

    if ctx.output_format != OutputFormat::Human {
        let output = json!({
            "tombstones": records,
            "count": records.len(),
            "total_size_bytes": records.iter().map(|r| r.size_bytes).sum::<u64>(),
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        if records.is_empty() {
            println!("No tombstones found.");
            return Ok(());
        }

        println!("{}", "Tombstoned Items".bold());
        println!("{}", "─".repeat(60));
        println!();

        for record in &records {
            let type_icon = if record.is_directory { "📁" } else { "📄" };
            let size = format_size(record.size_bytes);

            println!(
                "{} {} ({}) - {}",
                type_icon,
                record.original_path.cyan(),
                size.dimmed(),
                record
                    .tombstoned_at
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
                    .dimmed()
            );
            println!("    ID: {}", record.id.dimmed());
            if let Some(reason) = &record.reason {
                println!("    Reason: {reason}");
            }
            println!();
        }

        let total_size = records.iter().map(|r| r.size_bytes).sum::<u64>();
        println!(
            "Total: {} items, {}",
            records.len().to_string().cyan(),
            format_size(total_size).yellow()
        );

        if args.dry_run {
            println!();
            println!("  (dry run - no changes made)");
        }
    }

    Ok(())
}

fn run_purge(ctx: &AppContext, args: &PurgeArgs) -> Result<()> {
    let manager = TombstoneManager::new(&ctx.ms_root);
    let gate = SafetyGate::from_context(ctx);

    // Get the list of tombstones to purge
    let to_purge: Vec<_> = if args.id == "all" {
        if let Some(days) = args.older_than {
            manager.list_older_than(days)?
        } else {
            manager.list()?
        }
    } else {
        let all = manager.list()?;
        all.into_iter()
            .filter(|r| r.id == args.id || r.id.starts_with(&args.id))
            .collect()
    };

    if to_purge.is_empty() {
        if ctx.output_format != OutputFormat::Human {
            let output = json!({
                "error": true,
                "code": "not_found",
                "message": "No matching tombstones found",
            });
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            println!("No matching tombstones found.");
        }
        return Ok(());
    }

    // Require approval for purge
    if !args.approve {
        if ctx.output_format != OutputFormat::Human {
            let output = json!({
                "error": true,
                "code": "approval_required",
                "message": "Purge requires --approve flag",
                "items_to_purge": to_purge.len(),
                "total_bytes": to_purge.iter().map(|r| r.size_bytes).sum::<u64>(),
            });
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            println!("{}", "Approval Required".yellow().bold());
            println!();
            println!(
                "The following {} items will be permanently deleted:",
                to_purge.len()
            );
            for record in &to_purge {
                println!(
                    "  - {} ({})",
                    record.original_path,
                    format_size(record.size_bytes)
                );
            }
            println!();
            println!(
                "Total: {}",
                format_size(to_purge.iter().map(|r| r.size_bytes).sum::<u64>()).yellow()
            );
            println!();
            println!("Run with {} to confirm deletion.", "--approve".cyan());
        }
        return Ok(());
    }

    // Check with safety gate
    for record in &to_purge {
        let command = format!("ms prune purge {}", record.id);
        gate.enforce(&command, None)?;
    }

    // Perform the purge
    let mut results = Vec::new();
    let mut total_freed = 0u64;

    for record in &to_purge {
        match manager.purge(&record.id) {
            Ok(result) => {
                total_freed += result.bytes_freed;
                results.push(result);
            }
            Err(e) => {
                if ctx.output_format == OutputFormat::Human {
                    println!("{} Failed to purge {}: {}", "✗".red(), record.id, e);
                }
            }
        }
    }

    if ctx.output_format != OutputFormat::Human {
        let output = json!({
            "purged": results,
            "count": results.len(),
            "bytes_freed": total_freed,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("{} Purged {} items", "✓".green(), results.len());
        println!("  Freed: {}", format_size(total_freed).yellow());
    }

    Ok(())
}

fn run_restore(ctx: &AppContext, args: &RestoreArgs) -> Result<()> {
    let manager = TombstoneManager::new(&ctx.ms_root);

    // Find matching tombstone
    let all = manager.list()?;
    let matching: Vec<_> = all
        .iter()
        .filter(|r| r.id == args.id || r.id.starts_with(&args.id))
        .collect();

    if matching.is_empty() {
        if ctx.output_format != OutputFormat::Human {
            let output = json!({
                "error": true,
                "code": "not_found",
                "message": format!("No tombstone found matching: {}", args.id),
            });
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            println!("No tombstone found matching: {}", args.id);
        }
        return Ok(());
    }

    if matching.len() > 1 {
        if ctx.output_format != OutputFormat::Human {
            let output = json!({
                "error": true,
                "code": "ambiguous",
                "message": "Multiple tombstones match. Please use a more specific ID.",
                "matches": matching.iter().map(|r| &r.id).collect::<Vec<_>>(),
            });
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            println!("Multiple tombstones match. Please use a more specific ID:");
            for record in matching {
                println!("  - {} ({})", record.id, record.original_path);
            }
        }
        return Ok(());
    }

    let record = matching[0];
    let result = manager.restore(&record.id)?;

    if ctx.output_format != OutputFormat::Human {
        let output = json!({
            "restored": result,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!(
            "{} Restored {} to {}",
            "✓".green(),
            record.id.dimmed(),
            result.restored_path.cyan()
        );
    }

    Ok(())
}

fn run_stats(ctx: &AppContext) -> Result<()> {
    let manager = TombstoneManager::new(&ctx.ms_root);
    let records = manager.list()?;

    let total_size = records.iter().map(|r| r.size_bytes).sum::<u64>();
    let file_count = records.iter().filter(|r| !r.is_directory).count();
    let dir_count = records.iter().filter(|r| r.is_directory).count();

    // Age statistics
    let now = chrono::Utc::now();
    let older_than_7d = records
        .iter()
        .filter(|r| (now - r.tombstoned_at).num_days() > 7)
        .count();
    let older_than_30d = records
        .iter()
        .filter(|r| (now - r.tombstoned_at).num_days() > 30)
        .count();

    if ctx.output_format != OutputFormat::Human {
        let output = json!({
            "count": records.len(),
            "files": file_count,
            "directories": dir_count,
            "total_size_bytes": total_size,
            "older_than_7_days": older_than_7d,
            "older_than_30_days": older_than_30d,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("{}", "Tombstone Statistics".bold());
        println!("{}", "─".repeat(30));
        println!();
        println!("  Total items:     {}", records.len().to_string().cyan());
        println!("  Files:           {file_count}");
        println!("  Directories:     {dir_count}");
        println!("  Total size:      {}", format_size(total_size).yellow());
        println!();
        println!("  Older than 7d:   {older_than_7d}");
        println!("  Older than 30d:  {older_than_30d}");

        if older_than_30d > 0 {
            println!();
            println!(
                "  {} Consider running: {} ",
                "!".yellow(),
                "ms prune purge all --older-than 30 --approve".cyan()
            );
        }
    }

    Ok(())
}

fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    // =========================================================================
    // Argument parsing tests
    // =========================================================================

    #[derive(Parser, Debug)]
    #[command(name = "test")]
    struct TestCli {
        #[command(flatten)]
        prune: PruneArgs,
    }

    #[test]
    fn parse_prune_defaults() {
        let cli = TestCli::try_parse_from(["test"]).unwrap();
        assert!(cli.prune.command.is_none());
        assert!(!cli.prune.dry_run);
        assert!(cli.prune.older_than.is_none());
    }

    #[test]
    fn parse_prune_dry_run() {
        let cli = TestCli::try_parse_from(["test", "--dry-run"]).unwrap();
        assert!(cli.prune.dry_run);
    }

    #[test]
    fn parse_prune_older_than() {
        let cli = TestCli::try_parse_from(["test", "--older-than", "30"]).unwrap();
        assert_eq!(cli.prune.older_than, Some(30));
    }

    #[test]
    fn parse_prune_list_subcommand() {
        let cli = TestCli::try_parse_from(["test", "list"]).unwrap();
        assert!(matches!(cli.prune.command, Some(PruneCommand::List)));
    }

    #[test]
    fn parse_prune_list_with_flags() {
        let cli =
            TestCli::try_parse_from(["test", "list", "--dry-run", "--older-than", "7"]).unwrap();
        assert!(matches!(cli.prune.command, Some(PruneCommand::List)));
        assert!(cli.prune.dry_run);
        assert_eq!(cli.prune.older_than, Some(7));
    }

    #[test]
    fn parse_prune_stats_subcommand() {
        let cli = TestCli::try_parse_from(["test", "stats"]).unwrap();
        assert!(matches!(cli.prune.command, Some(PruneCommand::Stats)));
    }

    #[test]
    fn parse_prune_stale_sources_defaults() {
        let cli = TestCli::try_parse_from(["test", "stale-sources"]).unwrap();
        match cli.prune.command {
            Some(PruneCommand::StaleSources(args)) => assert!(!args.remove),
            other => panic!("expected StaleSources, got {other:?}"),
        }
    }

    #[test]
    fn parse_prune_stale_sources_remove() {
        let cli = TestCli::try_parse_from(["test", "stale-sources", "--remove"]).unwrap();
        match cli.prune.command {
            Some(PruneCommand::StaleSources(args)) => assert!(args.remove),
            other => panic!("expected StaleSources, got {other:?}"),
        }
    }

    #[test]
    fn parse_prune_stale_sources_remove_dry_run() {
        let cli =
            TestCli::try_parse_from(["test", "stale-sources", "--remove", "--dry-run"]).unwrap();
        assert!(cli.prune.dry_run);
        match cli.prune.command {
            Some(PruneCommand::StaleSources(args)) => assert!(args.remove),
            other => panic!("expected StaleSources, got {other:?}"),
        }
    }

    #[test]
    fn parse_prune_analyze_defaults() {
        let cli = TestCli::try_parse_from(["test", "analyze"]).unwrap();
        match cli.prune.command {
            Some(PruneCommand::Analyze(args)) => {
                assert_eq!(args.days, 30);
                assert_eq!(args.min_usage, 5);
                assert!((args.max_quality - 0.3).abs() < f64::EPSILON);
                assert!((args.similarity - 0.85).abs() < f32::EPSILON);
                assert_eq!(args.limit, 10);
                assert_eq!(args.per_skill, 5);
                assert_eq!(args.split_min_sections, 6);
                assert_eq!(args.split_max_children, 3);
                assert!(!args.emit_beads);
            }
            _ => panic!("Expected Analyze subcommand"),
        }
    }

    #[test]
    fn parse_prune_analyze_overrides() {
        let cli = TestCli::try_parse_from([
            "test",
            "analyze",
            "--days",
            "60",
            "--min-usage",
            "2",
            "--max-quality",
            "0.5",
            "--similarity",
            "0.9",
            "--limit",
            "12",
            "--per-skill",
            "8",
            "--split-min-sections",
            "5",
            "--split-max-children",
            "4",
        ])
        .unwrap();
        match cli.prune.command {
            Some(PruneCommand::Analyze(args)) => {
                assert_eq!(args.days, 60);
                assert_eq!(args.min_usage, 2);
                assert!((args.max_quality - 0.5).abs() < f64::EPSILON);
                assert!((args.similarity - 0.9).abs() < f32::EPSILON);
                assert_eq!(args.limit, 12);
                assert_eq!(args.per_skill, 8);
                assert_eq!(args.split_min_sections, 5);
                assert_eq!(args.split_max_children, 4);
            }
            _ => panic!("Expected Analyze subcommand"),
        }
    }

    #[test]
    fn parse_prune_proposals_defaults() {
        let cli = TestCli::try_parse_from(["test", "proposals"]).unwrap();
        match cli.prune.command {
            Some(PruneCommand::Proposals(args)) => {
                assert_eq!(args.days, 30);
                assert_eq!(args.min_usage, 5);
                assert!((args.max_quality - 0.3).abs() < f64::EPSILON);
                assert!((args.similarity - 0.85).abs() < f32::EPSILON);
                assert_eq!(args.limit, 10);
                assert_eq!(args.per_skill, 5);
                assert_eq!(args.split_min_sections, 6);
                assert_eq!(args.split_max_children, 3);
                assert!(!args.emit_beads);
            }
            _ => panic!("Expected Proposals subcommand"),
        }
    }

    #[test]
    fn parse_prune_proposals_overrides() {
        let cli = TestCli::try_parse_from([
            "test",
            "proposals",
            "--days",
            "14",
            "--min-usage",
            "1",
            "--max-quality",
            "0.2",
            "--similarity",
            "0.88",
            "--limit",
            "3",
            "--per-skill",
            "4",
            "--split-min-sections",
            "7",
            "--split-max-children",
            "2",
        ])
        .unwrap();
        match cli.prune.command {
            Some(PruneCommand::Proposals(args)) => {
                assert_eq!(args.days, 14);
                assert_eq!(args.min_usage, 1);
                assert!((args.max_quality - 0.2).abs() < f64::EPSILON);
                assert!((args.similarity - 0.88).abs() < f32::EPSILON);
                assert_eq!(args.limit, 3);
                assert_eq!(args.per_skill, 4);
                assert_eq!(args.split_min_sections, 7);
                assert_eq!(args.split_max_children, 2);
                assert!(!args.emit_beads);
            }
            _ => panic!("Expected Proposals subcommand"),
        }
    }

    #[test]
    fn parse_prune_proposals_emit_beads() {
        let cli = TestCli::try_parse_from(["test", "proposals", "--emit-beads"]).unwrap();
        match cli.prune.command {
            Some(PruneCommand::Proposals(args)) => {
                assert!(args.emit_beads);
            }
            _ => panic!("Expected Proposals subcommand"),
        }
    }

    #[test]
    fn parse_prune_review_defaults() {
        let cli = TestCli::try_parse_from(["test", "review"]).unwrap();
        match cli.prune.command {
            Some(PruneCommand::Review(args)) => {
                assert!(!args.no_prompt);
                assert_eq!(args.analyze.days, 30);
                assert_eq!(args.analyze.split_min_sections, 6);
            }
            _ => panic!("Expected Review subcommand"),
        }
    }

    #[test]
    fn parse_prune_apply_merge() {
        let cli = TestCli::try_parse_from(["test", "apply", "merge:a,b", "--approve"]).unwrap();
        match cli.prune.command {
            Some(PruneCommand::Apply(args)) => {
                assert_eq!(args.proposal, "merge:a,b");
                assert!(args.approve);
            }
            _ => panic!("Expected Apply subcommand"),
        }
    }

    #[test]
    fn parse_toolchain_tools_dedupes_and_trims() {
        let metadata = r#"{"tools":["git","rg",""],"toolchain":"cargo, git "}"#;
        let tools = parse_toolchain_tools(metadata);
        assert_eq!(tools, vec!["git", "rg", "cargo"]);
    }

    #[test]
    fn pick_merge_target_prefers_usage() {
        let pair = SimilarityCandidate {
            skill_a: "a".to_string(),
            skill_b: "b".to_string(),
            name_a: "Skill A".to_string(),
            name_b: "Skill B".to_string(),
            similarity: 0.9,
        };
        let mut usage_map = HashMap::new();
        usage_map.insert("a".to_string(), 10);
        usage_map.insert("b".to_string(), 3);
        let mut quality_map = HashMap::new();
        quality_map.insert("a".to_string(), 0.2);
        quality_map.insert("b".to_string(), 0.9);
        let mut name_map = HashMap::new();
        name_map.insert("a".to_string(), "Alpha".to_string());
        name_map.insert("b".to_string(), "Beta".to_string());

        let (target, target_name) = pick_merge_target(&pair, &usage_map, &quality_map, &name_map);
        assert_eq!(target, "a");
        assert_eq!(target_name, "Alpha");
    }

    #[test]
    fn pick_merge_target_breaks_usage_tie_by_quality() {
        let pair = SimilarityCandidate {
            skill_a: "a".to_string(),
            skill_b: "b".to_string(),
            name_a: "Skill A".to_string(),
            name_b: "Skill B".to_string(),
            similarity: 0.9,
        };
        let mut usage_map = HashMap::new();
        usage_map.insert("a".to_string(), 5);
        usage_map.insert("b".to_string(), 5);
        let mut quality_map = HashMap::new();
        quality_map.insert("a".to_string(), 0.2);
        quality_map.insert("b".to_string(), 0.9);
        let mut name_map = HashMap::new();
        name_map.insert("a".to_string(), "Alpha".to_string());
        name_map.insert("b".to_string(), "Beta".to_string());

        let (target, target_name) = pick_merge_target(&pair, &usage_map, &quality_map, &name_map);
        assert_eq!(target, "b");
        assert_eq!(target_name, "Beta");
    }

    #[test]
    fn parse_prune_purge_with_id() {
        let cli = TestCli::try_parse_from(["test", "purge", "abc123"]).unwrap();
        match cli.prune.command {
            Some(PruneCommand::Purge(args)) => {
                assert_eq!(args.id, "abc123");
                assert!(!args.approve);
                assert!(args.older_than.is_none());
            }
            _ => panic!("Expected Purge subcommand"),
        }
    }

    #[test]
    fn parse_prune_purge_with_approve() {
        let cli = TestCli::try_parse_from(["test", "purge", "abc123", "--approve"]).unwrap();
        match cli.prune.command {
            Some(PruneCommand::Purge(args)) => {
                assert_eq!(args.id, "abc123");
                assert!(args.approve);
            }
            _ => panic!("Expected Purge subcommand"),
        }
    }

    #[test]
    fn parse_prune_purge_all_with_older_than() {
        let cli =
            TestCli::try_parse_from(["test", "purge", "all", "--older-than", "30", "--approve"])
                .unwrap();
        match cli.prune.command {
            Some(PruneCommand::Purge(args)) => {
                assert_eq!(args.id, "all");
                assert!(args.approve);
                assert_eq!(args.older_than, Some(30));
            }
            _ => panic!("Expected Purge subcommand"),
        }
    }

    #[test]
    fn parse_prune_restore_with_id() {
        let cli = TestCli::try_parse_from(["test", "restore", "xyz789"]).unwrap();
        match cli.prune.command {
            Some(PruneCommand::Restore(args)) => {
                assert_eq!(args.id, "xyz789");
            }
            _ => panic!("Expected Restore subcommand"),
        }
    }

    #[test]
    fn parse_prune_purge_requires_id() {
        let result = TestCli::try_parse_from(["test", "purge"]);
        assert!(result.is_err());
    }

    #[test]
    fn parse_prune_restore_requires_id() {
        let result = TestCli::try_parse_from(["test", "restore"]);
        assert!(result.is_err());
    }

    #[test]
    fn parse_prune_invalid_older_than() {
        let result = TestCli::try_parse_from(["test", "--older-than", "not-a-number"]);
        assert!(result.is_err());
    }

    // =========================================================================
    // format_size tests
    // =========================================================================

    #[test]
    fn format_size_zero_bytes() {
        assert_eq!(format_size(0), "0 B");
    }

    #[test]
    fn format_size_small_bytes() {
        assert_eq!(format_size(512), "512 B");
    }

    #[test]
    fn format_size_one_byte() {
        assert_eq!(format_size(1), "1 B");
    }

    #[test]
    fn format_size_max_bytes() {
        // Just under 1 KB
        assert_eq!(format_size(1023), "1023 B");
    }

    #[test]
    fn format_size_exactly_one_kb() {
        assert_eq!(format_size(1024), "1.00 KB");
    }

    #[test]
    fn format_size_kilobytes() {
        assert_eq!(format_size(2048), "2.00 KB");
    }

    #[test]
    fn format_size_kilobytes_fractional() {
        assert_eq!(format_size(1536), "1.50 KB");
    }

    #[test]
    fn format_size_max_kilobytes() {
        // Just under 1 MB (1024 * 1024 - 1)
        let result = format_size(1024 * 1024 - 1);
        assert!(result.ends_with(" KB"));
    }

    #[test]
    fn format_size_exactly_one_mb() {
        assert_eq!(format_size(1024 * 1024), "1.00 MB");
    }

    #[test]
    fn format_size_megabytes() {
        assert_eq!(format_size(5 * 1024 * 1024), "5.00 MB");
    }

    #[test]
    fn format_size_megabytes_fractional() {
        // 1.5 MB
        assert_eq!(format_size(1024 * 1024 + 512 * 1024), "1.50 MB");
    }

    #[test]
    fn format_size_max_megabytes() {
        // Just under 1 GB
        let result = format_size(1024 * 1024 * 1024 - 1);
        assert!(result.ends_with(" MB"));
    }

    #[test]
    fn format_size_exactly_one_gb() {
        assert_eq!(format_size(1024 * 1024 * 1024), "1.00 GB");
    }

    #[test]
    fn format_size_gigabytes() {
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn format_size_gigabytes_fractional() {
        // 1.5 GB
        let gb: u64 = 1024 * 1024 * 1024;
        assert_eq!(format_size(gb + gb / 2), "1.50 GB");
    }

    #[test]
    fn format_size_large_gigabytes() {
        // 100 GB
        let gb: u64 = 1024 * 1024 * 1024;
        assert_eq!(format_size(100 * gb), "100.00 GB");
    }
}
