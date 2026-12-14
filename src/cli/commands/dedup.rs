//! ms dedup - Find and manage duplicate skills
//!
//! Scans skills for near-duplicates using semantic and structural similarity.

use clap::{Args, Subcommand};
use colored::Colorize;
use std::collections::HashSet;

use crate::app::AppContext;
use crate::cli::output::OutputFormat;
use crate::core::assets::AssetSnapshot;
use crate::core::resolution::{
    DbSkillRepository, SkillRepository, collision_replacements, remap_block, resolve_full,
    validate_skill_alias,
};
use crate::core::spec_lens::compile_markdown;
use crate::core::{BlockType, SkillEvidenceIndex, SkillLayer, SkillSpec};
use crate::dedup::{
    DedupConfig, DeduplicationAction, DeduplicationEngine, DeduplicationSummary, DuplicatePair,
};
use crate::error::{MsError, Result};
use crate::search::embeddings::build_embedder;
use crate::storage::{Database, GlobalLock, TxManager};

#[derive(Args, Debug)]
pub struct DedupArgs {
    #[command(subcommand)]
    pub command: DedupCommand,
}

#[derive(Subcommand, Debug)]
pub enum DedupCommand {
    /// Scan all skills for duplicates
    Scan(ScanArgs),
    /// Review a specific duplicate pair
    Review(ReviewArgs),
    /// Merge two skills
    Merge(MergeArgs),
    /// Create an alias for a skill
    Alias(AliasArgs),
}

#[derive(Args, Debug)]
pub struct ScanArgs {
    /// Similarity threshold (0.0-1.0, default: 0.85)
    #[arg(long, short)]
    pub threshold: Option<f32>,

    /// Show only recommendations of specific type
    #[arg(long)]
    pub filter: Option<String>,

    /// Maximum number of results
    #[arg(long, default_value = "50")]
    pub limit: usize,
}

#[derive(Args, Debug)]
pub struct ReviewArgs {
    /// First skill ID
    pub skill_a: String,
    /// Second skill ID
    pub skill_b: String,
}

#[derive(Args, Debug)]
pub struct MergeArgs {
    /// Primary skill (will be kept)
    pub primary: String,
    /// Secondary skill (will be merged into primary)
    pub secondary: String,
    /// Reason for merge
    #[arg(long)]
    pub reason: Option<String>,
}

#[derive(Args, Debug)]
pub struct AliasArgs {
    /// Canonical skill ID
    pub canonical: String,
    /// Alias to create
    pub alias: String,
}

pub fn run(ctx: &AppContext, args: &DedupArgs) -> Result<()> {
    match &args.command {
        DedupCommand::Scan(scan_args) => run_scan(ctx, scan_args),
        DedupCommand::Review(review_args) => run_review(ctx, review_args),
        DedupCommand::Merge(merge_args) => run_merge(ctx, merge_args),
        DedupCommand::Alias(alias_args) => run_alias(ctx, alias_args),
    }
}

fn run_scan(ctx: &AppContext, args: &ScanArgs) -> Result<()> {
    let db = ctx.db.as_ref();
    let embedder = build_embedder(&ctx.config.search)?;

    let mut config = DedupConfig::default();
    if let Some(threshold) = args.threshold {
        config.similarity_threshold = threshold;
    }

    let engine = DeduplicationEngine::new(config, embedder.as_ref());

    if ctx.output_format != OutputFormat::Human {
        run_scan_robot(ctx, args, db, &engine)
    } else {
        run_scan_human(ctx, args, db, &engine)
    }
}

fn run_scan_human(
    _ctx: &AppContext,
    args: &ScanArgs,
    db: &Database,
    engine: &DeduplicationEngine,
) -> Result<()> {
    println!("{}", "Scanning for duplicate skills...".bold());
    println!();

    let total_skills = db.list_skills(10000, 0).map_or(0, |s| s.len());
    let pairs = engine.scan_all(db)?;
    let summary = DeduplicationSummary::from_pairs(total_skills, pairs.clone(), args.limit);

    if pairs.is_empty() {
        println!("{}", "No duplicates found.".green());
        return Ok(());
    }

    // Filter by recommendation type if requested
    let filtered: Vec<&DuplicatePair> = if let Some(ref filter) = args.filter {
        let filter_action = match filter.to_lowercase().as_str() {
            "merge" => Some(DeduplicationAction::Merge),
            "alias" => Some(DeduplicationAction::Alias),
            "review" => Some(DeduplicationAction::Review),
            "keep" | "keep_both" => Some(DeduplicationAction::KeepBoth),
            _ => None,
        };

        if let Some(action) = filter_action {
            pairs
                .iter()
                .filter(|p| p.recommendation == action)
                .collect()
        } else {
            pairs.iter().collect()
        }
    } else {
        pairs.iter().collect()
    };

    let display_pairs: Vec<_> = filtered.into_iter().take(args.limit).collect();

    println!(
        "Scanned {} skills — found {} potential duplicate pairs (showing {}):",
        summary.total_skills,
        summary.duplicate_pairs,
        display_pairs.len()
    );
    println!();

    for (i, pair) in display_pairs.iter().enumerate() {
        let sim_color = if pair.similarity >= 0.95 {
            "red"
        } else if pair.similarity >= 0.90 {
            "yellow"
        } else {
            "cyan"
        };

        let action_str = match pair.recommendation {
            DeduplicationAction::Merge => "MERGE".red().bold(),
            DeduplicationAction::Alias => "ALIAS".yellow(),
            DeduplicationAction::Review => "REVIEW".cyan(),
            DeduplicationAction::Deprecate => "DEPRECATE".magenta(),
            DeduplicationAction::KeepBoth => "KEEP".green(),
        };

        println!(
            "{}. {} <-> {}",
            (i + 1).to_string().dimmed(),
            pair.skill_a_name.bold(),
            pair.skill_b_name.bold()
        );
        println!(
            "   Similarity: {} (semantic: {:.2}, structural: {:.2})",
            format!("{:.1}%", pair.similarity * 100.0).color(sim_color),
            pair.semantic_score,
            pair.structural_score
        );
        println!("   Recommendation: {action_str}");

        if pair.structural_details.tag_overlap > 0 {
            println!(
                "   Tag overlap: {}/{} tags in common",
                pair.structural_details.tag_overlap,
                pair.structural_details
                    .primary_tags
                    .max(pair.structural_details.candidate_tags)
            );
        }

        println!();
    }

    println!("{}", "Commands:".bold());
    println!("  ms dedup review <skill_a> <skill_b>  - Review pair details");
    println!("  ms dedup merge <primary> <secondary> - Merge skills");
    println!("  ms dedup alias <canonical> <alias>   - Create alias");

    Ok(())
}

fn run_scan_robot(
    _ctx: &AppContext,
    args: &ScanArgs,
    db: &Database,
    engine: &DeduplicationEngine,
) -> Result<()> {
    let total_skills = db.list_skills(10000, 0).map_or(0, |s| s.len());
    let pairs = engine.scan_all(db)?;
    let summary = DeduplicationSummary::from_pairs(total_skills, pairs.clone(), args.limit);

    // Filter by recommendation type if requested
    let filtered: Vec<&DuplicatePair> = if let Some(ref filter) = args.filter {
        let filter_action = match filter.to_lowercase().as_str() {
            "merge" => Some(DeduplicationAction::Merge),
            "alias" => Some(DeduplicationAction::Alias),
            "review" => Some(DeduplicationAction::Review),
            "keep" | "keep_both" => Some(DeduplicationAction::KeepBoth),
            _ => None,
        };

        if let Some(action) = filter_action {
            pairs
                .iter()
                .filter(|p| p.recommendation == action)
                .collect()
        } else {
            pairs.iter().collect()
        }
    } else {
        pairs.iter().collect()
    };

    let display_pairs: Vec<_> = filtered.into_iter().take(args.limit).collect();

    let output = serde_json::json!({
        "status": "ok",
        "total_pairs": pairs.len(),
        "displayed_pairs": display_pairs.len(),
        "summary": summary,
        "pairs": display_pairs,
    });

    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn run_review(ctx: &AppContext, args: &ReviewArgs) -> Result<()> {
    let db = ctx.db.as_ref();

    let skill_a = db.get_skill(&args.skill_a)?;
    let skill_b = db.get_skill(&args.skill_b)?;

    let skill_a = skill_a.ok_or_else(|| {
        crate::error::MsError::SkillNotFound(format!("skill not found: {}", args.skill_a))
    })?;
    let skill_b = skill_b.ok_or_else(|| {
        crate::error::MsError::SkillNotFound(format!("skill not found: {}", args.skill_b))
    })?;

    let embedder = build_embedder(&ctx.config.search)?;
    let engine = DeduplicationEngine::new(DedupConfig::default(), embedder.as_ref());
    let pair = engine.compare_pair(&skill_a, &skill_b)?;
    let related_a = engine.find_duplicates(db, &skill_a)?;

    if ctx.output_format != OutputFormat::Human {
        let output = serde_json::json!({
            "status": "ok",
            "skill_a": {
                "id": skill_a.id,
                "name": skill_a.name,
                "description": skill_a.description,
                "version": skill_a.version,
                "source_path": skill_a.source_path,
            },
            "skill_b": {
                "id": skill_b.id,
                "name": skill_b.name,
                "description": skill_b.description,
                "version": skill_b.version,
                "source_path": skill_b.source_path,
            },
            "similarity": pair.similarity,
            "semantic_score": pair.semantic_score,
            "structural_score": pair.structural_score,
            "structural_details": pair.structural_details,
            "recommendation": pair.recommendation,
            "related_duplicates": related_a,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("{}", "Skill Comparison".bold());
        println!();

        println!("{}", "Skill A:".bold().cyan());
        println!("  ID: {}", skill_a.id);
        println!("  Name: {}", skill_a.name);
        println!("  Description: {}", skill_a.description);
        println!("  Version: {}", skill_a.version.as_deref().unwrap_or("N/A"));
        println!("  Path: {}", skill_a.source_path);
        println!();

        println!("{}", "Skill B:".bold().cyan());
        println!("  ID: {}", skill_b.id);
        println!("  Name: {}", skill_b.name);
        println!("  Description: {}", skill_b.description);
        println!("  Version: {}", skill_b.version.as_deref().unwrap_or("N/A"));
        println!("  Path: {}", skill_b.source_path);
        println!();

        println!("{}", "Similarity Analysis:".bold().cyan());
        println!(
            "  Overall Similarity: {:.1}% (semantic: {:.2}, structural: {:.2})",
            pair.similarity * 100.0,
            pair.semantic_score,
            pair.structural_score
        );
        println!(
            "  Tag Overlap: {}/{} (Jaccard {:.2})",
            pair.structural_details.tag_overlap,
            pair.structural_details
                .primary_tags
                .max(pair.structural_details.candidate_tags),
            pair.structural_details.tag_jaccard
        );
        println!("  Recommendation: {:?}", pair.recommendation);
        println!();

        println!("{}", "Actions:".bold());
        println!(
            "  ms dedup merge {} {} - Merge B into A",
            skill_a.id, skill_b.id
        );
        println!(
            "  ms dedup alias {} {} - Make B an alias of A",
            skill_a.id, skill_b.id
        );
    }

    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct MergePackage {
    pub(super) spec: SkillSpec,
    pub(super) evidence: SkillEvidenceIndex,
    pub(super) assets: AssetSnapshot,
}

#[derive(Default)]
pub(super) struct MergeSummary {
    sections: usize,
    blocks: usize,
    tags: usize,
}

fn validate_merge_markdown(markdown: &str) -> Result<()> {
    if let Some(error) = crate::core::spec_lens::frontmatter_error(markdown) {
        return Err(MsError::ValidationFailed(format!(
            "invalid YAML frontmatter in merge source: {error}"
        )));
    }
    Ok(())
}

pub(super) fn load_package_for_merge(
    ctx: &AppContext,
    record: &crate::storage::sqlite::SkillRecord,
) -> Result<MergePackage> {
    // Reject broken index metadata even on the legacy Markdown-only path.
    let _: crate::core::SkillMetadata = serde_json::from_str(&record.metadata_json)?;
    validate_merge_markdown(&record.body)?;
    ctx.git.require_clean_skill_package(&record.id)?;
    let repository = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    // A resumed merge must inspect the preserved donor, even after its ID
    // became a retirement alias for the result.
    let spec = repository.load_indexed_spec(record.clone())?;
    let evidence = match ctx.git.read_committed_evidence(&record.id)? {
        Some(evidence) => evidence,
        None => ctx.db.get_evidence(&record.id)?,
    };
    let assets = match ctx.git.read_committed_assets(&record.id)? {
        Some(assets) => assets,
        None => {
            let metadata: crate::core::skill::SkillAssets =
                serde_json::from_str(&record.assets_json)?;
            if !metadata.files.is_empty()
                || !metadata.scripts.is_empty()
                || !metadata.references.is_empty()
                || !metadata.tests.is_empty()
            {
                return Err(MsError::ValidationFailed(format!(
                    "skill '{}' has uncaptured companions; re-index its source before merging",
                    record.id
                )));
            }
            AssetSnapshot::default()
        }
    };
    let package = MergePackage {
        spec,
        evidence,
        assets,
    };
    validate_merge_package(&package)?;
    Ok(package)
}

pub(super) fn validate_merge_package(package: &MergePackage) -> Result<()> {
    package.assets.validate()?;
    let spec_json = serde_json::to_string(&package.spec)?;
    let evidence_json = serde_json::to_string(&package.evidence)?;
    crate::core::validation::parse_skill_package(
        std::path::Path::new(&package.spec.metadata.id),
        &compile_markdown(&package.spec),
        Some(&spec_json),
        Some(&evidence_json),
    )?;
    let mut section_ids = HashSet::new();
    for section in &package.spec.sections {
        if section.id.trim().is_empty() || !section_ids.insert(&section.id) {
            return Err(MsError::ValidationFailed(format!(
                "skill '{}' has an empty or duplicate section ID",
                package.spec.metadata.id
            )));
        }
    }
    Ok(())
}

fn append_distinct(target: &mut Vec<String>, source: &[String]) {
    for value in source {
        if !target.contains(value) {
            target.push(value.clone());
        }
    }
}

/// Keep the primary identity while retaining requirements, capabilities,
/// composition edges and context signals. Incompatible inheritance or platform
/// constraints need an author's decision, never an implicit lossy conversion.
fn merge_metadata(primary: &mut SkillSpec, secondary: &SkillSpec) -> Result<usize> {
    if primary.extends != secondary.extends
        || primary.replace_rules != secondary.replace_rules
        || primary.replace_examples != secondary.replace_examples
        || primary.replace_pitfalls != secondary.replace_pitfalls
        || primary.replace_checklist != secondary.replace_checklist
    {
        return Err(MsError::ValidationFailed(
            "merge sources have incompatible inheritance; reconcile their extends/replace settings first"
                .into(),
        ));
    }
    for spec in [&*primary, secondary] {
        if spec
            .extends
            .iter()
            .chain(spec.includes.iter().map(|include| &include.skill))
            .chain(&spec.metadata.requires)
            .any(|id| id == &primary.metadata.id || id == &secondary.metadata.id)
        {
            return Err(MsError::ValidationFailed(
                "merge sources depend on one another; reconcile those dependencies before merging"
                    .into(),
            ));
        }
    }
    if let (Some(first), Some(second)) = (&primary.metadata.license, &secondary.metadata.license)
        && first != second
    {
        return Err(MsError::ValidationFailed(
            "merge sources have different licenses".into(),
        ));
    }
    if primary.metadata.license.is_none() {
        primary
            .metadata
            .license
            .clone_from(&secondary.metadata.license);
    }
    if !secondary.metadata.platforms.is_empty() {
        if primary.metadata.platforms.is_empty() {
            primary
                .metadata
                .platforms
                .clone_from(&secondary.metadata.platforms);
        } else {
            primary.metadata.platforms.retain(|platform| {
                secondary
                    .metadata
                    .platforms
                    .iter()
                    .any(|other| platform.eq_ignore_ascii_case(other))
            });
            if primary.metadata.platforms.is_empty() {
                return Err(MsError::ValidationFailed(
                    "merge sources have no supported platform in common".into(),
                ));
            }
        }
    }
    if let Some(author) = &secondary.metadata.author {
        match &mut primary.metadata.author {
            Some(existing) if existing != author => *existing = format!("{existing}; {author}"),
            None => primary.metadata.author = Some(author.clone()),
            _ => {}
        }
    }
    if !secondary.metadata.description.trim().is_empty()
        && primary.metadata.description.trim() != secondary.metadata.description.trim()
    {
        primary.metadata.description = format!(
            "{}\n\n{}: {}",
            primary.metadata.description.trim_end(),
            secondary.metadata.name,
            secondary.metadata.description
        )
        .trim()
        .to_string();
    }
    let tags_before = primary.metadata.tags.len();
    for tag in &secondary.metadata.tags {
        if !primary
            .metadata
            .tags
            .iter()
            .any(|current| current.eq_ignore_ascii_case(tag))
        {
            primary.metadata.tags.push(tag.clone());
        }
    }
    append_distinct(&mut primary.metadata.requires, &secondary.metadata.requires);
    append_distinct(&mut primary.metadata.provides, &secondary.metadata.provides);
    // Existing dependents may require the retired ID rather than a capability.
    append_distinct(
        &mut primary.metadata.provides,
        std::slice::from_ref(&secondary.metadata.id),
    );
    append_distinct(
        &mut primary.metadata.context.project_types,
        &secondary.metadata.context.project_types,
    );
    append_distinct(
        &mut primary.metadata.context.file_patterns,
        &secondary.metadata.context.file_patterns,
    );
    append_distinct(
        &mut primary.metadata.context.tools,
        &secondary.metadata.context.tools,
    );
    for signal in &secondary.metadata.context.signals {
        let value = serde_json::to_value(signal)?;
        if !primary
            .metadata
            .context
            .signals
            .iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<Vec<_>, _>>()?
            .contains(&value)
        {
            primary.metadata.context.signals.push(signal.clone());
        }
    }
    for include in &secondary.includes {
        let value = serde_json::to_value(include)?;
        if !primary
            .includes
            .iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<Vec<_>, _>>()?
            .contains(&value)
        {
            primary.includes.push(include.clone());
        }
    }
    Ok(primary.metadata.tags.len() - tags_before)
}

pub(super) fn merge_packages(
    mut primary: MergePackage,
    secondary: &MergePackage,
) -> Result<(MergePackage, MergeSummary)> {
    validate_merge_package(&primary)?;
    validate_merge_package(secondary)?;
    if primary.spec.metadata.id == secondary.spec.metadata.id {
        return Err(MsError::ValidationFailed(
            "cannot merge a skill into itself".into(),
        ));
    }
    let mut summary = MergeSummary {
        tags: merge_metadata(&mut primary.spec, &secondary.spec)?,
        ..Default::default()
    };
    let occupied: HashSet<String> = primary
        .spec
        .sections
        .iter()
        .flat_map(|section| &section.blocks)
        .map(|block| block.id.clone())
        .collect();
    let mut replacements = collision_replacements(
        secondary
            .spec
            .sections
            .iter()
            .flat_map(|section| &section.blocks),
        &occupied,
        &secondary.spec.metadata.id,
    );
    let mut duplicates = HashSet::new();
    // Equal-looking dependent text can refer to distinct source rules. Coalesce
    // only exact blocks without prerequisites, preserving mandatory policy IDs.
    for section in &secondary.spec.sections {
        if let Some(target) = primary
            .spec
            .sections
            .iter()
            .find(|target| target.title.eq_ignore_ascii_case(&section.title))
        {
            for block in &section.blocks {
                let (_, _, requires) =
                    crate::core::slicing::extract_block_directives(&block.content);
                if requires.is_empty()
                    && let Some(existing) = target.blocks.iter().find(|existing| {
                        existing.block_type == block.block_type
                            && existing.content == block.content
                            && (existing.id.to_ascii_lowercase().starts_with("policy")
                                || existing.id.to_ascii_lowercase().starts_with("invariant"))
                                == (block.id.to_ascii_lowercase().starts_with("policy")
                                    || block.id.to_ascii_lowercase().starts_with("invariant"))
                    })
                {
                    replacements.insert(block.id.clone(), existing.id.clone());
                    duplicates.insert(block.id.clone());
                }
            }
        }
    }
    let mut section_ids: HashSet<String> = primary
        .spec
        .sections
        .iter()
        .chain(&secondary.spec.sections)
        .map(|section| section.id.clone())
        .collect();
    for section in &secondary.spec.sections {
        let mut blocks = Vec::new();
        for source in &section.blocks {
            if !duplicates.contains(&source.id) {
                let mut block = source.clone();
                remap_block(&mut block, &replacements);
                blocks.push(block);
                summary.blocks += 1;
            }
        }
        if let Some(target) = primary
            .spec
            .sections
            .iter_mut()
            .find(|target| target.title.eq_ignore_ascii_case(&section.title))
        {
            target.blocks.extend(blocks);
        } else {
            let mut added = section.clone();
            added.blocks = blocks;
            if primary
                .spec
                .sections
                .iter()
                .any(|target| target.id == added.id)
            {
                let base = format!("{}--from-{}", section.id, secondary.spec.metadata.id);
                added.id.clone_from(&base);
                let mut suffix = 2;
                while !section_ids.insert(added.id.clone()) {
                    added.id = format!("{base}-{suffix}");
                    suffix += 1;
                }
            }
            primary.spec.sections.push(added);
            summary.sections += 1;
        }
    }
    for (id, refs) in &secondary.evidence.rules {
        let target_id = replacements.get(id).unwrap_or(id);
        let target = primary.evidence.rules.entry(target_id.clone()).or_default();
        for reference in refs {
            let value = serde_json::to_value(reference)?;
            if !target
                .iter()
                .map(serde_json::to_value)
                .collect::<std::result::Result<Vec<_>, _>>()?
                .contains(&value)
            {
                target.push(reference.clone());
            }
        }
    }
    let refs: Vec<_> = primary.evidence.rules.values().flatten().collect();
    let rule_ids: HashSet<_> = primary
        .spec
        .sections
        .iter()
        .flat_map(|section| &section.blocks)
        .filter(|block| block.block_type == BlockType::Rule)
        .map(|block| block.id.as_str())
        .chain(primary.evidence.rules.keys().map(String::as_str))
        .collect();
    primary.evidence.coverage.total_rules = rule_ids.len();
    primary.evidence.coverage.rules_with_evidence = primary
        .evidence
        .rules
        .values()
        .filter(|refs| !refs.is_empty())
        .count();
    primary.evidence.coverage.avg_confidence = if refs.is_empty() {
        0.0
    } else {
        refs.iter()
            .map(|reference| reference.confidence)
            .sum::<f32>()
            / refs.len() as f32
    };
    for file in &secondary.assets.files {
        if let Some(existing) = primary
            .assets
            .files
            .iter()
            .find(|existing| existing.path == file.path)
        {
            if existing != file {
                return Err(MsError::ValidationFailed(format!(
                    "companion '{}' differs between merge sources; reconcile it before merging",
                    file.path.display()
                )));
            }
        } else {
            primary.assets.files.push(file.clone());
        }
    }
    primary.assets.files.sort_by(|first, second| {
        first
            .path
            .to_string_lossy()
            .cmp(&second.path.to_string_lossy())
    });
    validate_merge_package(&primary)?;
    Ok((primary, summary))
}

struct MergeRepository<'a> {
    merged: &'a SkillSpec,
    existing: DbSkillRepository<'a>,
}

impl SkillRepository for MergeRepository<'_> {
    fn get(&self, id: &str) -> Result<Option<SkillSpec>> {
        if id == self.merged.metadata.id {
            Ok(Some(self.merged.clone()))
        } else {
            self.existing.get(id)
        }
    }
}

pub(super) fn merge_layer(record: &crate::storage::sqlite::SkillRecord) -> Result<SkillLayer> {
    match record.source_layer.to_ascii_lowercase().as_str() {
        "base" | "system" => Ok(SkillLayer::Base),
        "org" | "global" => Ok(SkillLayer::Org),
        "user" | "local" | "session" => Ok(SkillLayer::User),
        "project" => Ok(SkillLayer::Project),
        other => Err(MsError::ValidationFailed(format!(
            "unknown skill layer: {other}"
        ))),
    }
}

fn run_merge(ctx: &AppContext, args: &MergeArgs) -> Result<()> {
    if args.primary == args.secondary {
        return Err(MsError::ValidationFailed(
            "cannot merge a skill into itself".into(),
        ));
    }
    ctx.require_writable_search()?;
    let _lock = GlobalLock::acquire(&ctx.ms_root)?;
    let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?;
    tx.recover()?;
    let primary = ctx
        .db
        .get_skill(&args.primary)?
        .ok_or_else(|| MsError::SkillNotFound(args.primary.clone()))?;
    let secondary = ctx
        .db
        .get_skill(&args.secondary)?
        .ok_or_else(|| MsError::SkillNotFound(args.secondary.clone()))?;
    let primary_package = load_package_for_merge(ctx, &primary)?;
    let secondary_package = load_package_for_merge(ctx, &secondary)?;
    let (merged, summary) = merge_packages(primary_package, &secondary_package)?;
    resolve_full(
        &merged.spec,
        &MergeRepository {
            merged: &merged.spec,
            existing: DbSkillRepository::with_archive(&ctx.db, &ctx.git),
        },
    )?;
    let reason = args
        .reason
        .clone()
        .unwrap_or_else(|| format!("Merged into {} ({})", primary.name, primary.id));
    tx.merge_skill_packages(
        (
            &merged.spec,
            merge_layer(&primary)?,
            &merged.evidence,
            &merged.assets,
        ),
        (
            &secondary_package.spec,
            merge_layer(&secondary)?,
            &secondary_package.evidence,
            &secondary_package.assets,
        ),
        &reason,
    )?;
    super::index::refresh_published_skill(ctx, &[primary.id.clone(), secondary.id.clone()])?;
    let sections_merged = summary.sections;
    let blocks_merged = summary.blocks;
    let tags_merged = summary.tags;

    if ctx.output_format != OutputFormat::Human {
        let output = serde_json::json!({
            "status": "ok",
            "action": "merge",
            "primary": {
                "id": primary.id,
                "name": primary.name,
                "sections_merged": sections_merged,
                "blocks_merged": blocks_merged,
                "tags_merged": tags_merged,
            },
            "secondary": {
                "id": secondary.id,
                "name": secondary.name,
                "deprecated": true,
                "reason": reason,
            },
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("{}", "Merge completed:".bold().green());
        println!(
            "  Primary: {} ({}) [+{sections_merged} sections, +{blocks_merged} blocks, +{tags_merged} tags]",
            primary.name, primary.id
        );
        println!(
            "  Secondary: {} ({}) - {}",
            secondary.name,
            secondary.id,
            "deprecated".red()
        );
        println!("  Alias created: {} -> {}", secondary.id, primary.id);
    }

    Ok(())
}

fn run_alias(ctx: &AppContext, args: &AliasArgs) -> Result<()> {
    let _lock = GlobalLock::acquire(&ctx.ms_root)?;
    let db = ctx.db.as_ref();
    let resolved = validate_skill_alias(db, &args.alias, &args.canonical)?;
    let canonical = resolved.skill;
    let kind = if db
        .get_skill(&args.alias)?
        .is_some_and(|skill| skill.is_deprecated)
    {
        "deprecated"
    } else {
        "dedup_alias"
    };

    // Create alias
    let created_at = chrono::Utc::now().to_rfc3339();
    db.upsert_alias(&args.alias, &canonical.id, kind, &created_at)?;

    if ctx.output_format != OutputFormat::Human {
        let output = serde_json::json!({
            "status": "ok",
            "action": "alias",
            "canonical": {
                "id": canonical.id,
                "name": canonical.name,
            },
            "alias": args.alias,
            "warnings": resolved.warnings,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("{}", "Alias created:".bold().green());
        println!("  {} -> {} ({})", args.alias, canonical.name, canonical.id);
        for warning in &resolved.warnings {
            eprintln!("warning: {warning}");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: DedupCommand,
    }

    #[test]
    fn test_scan_args_parse() {
        let cli = TestCli::parse_from(["test", "scan"]);
        assert!(matches!(cli.command, DedupCommand::Scan(_)));
    }

    #[test]
    fn test_scan_with_threshold() {
        let cli = TestCli::parse_from(["test", "scan", "--threshold", "0.9"]);
        if let DedupCommand::Scan(args) = cli.command {
            assert_eq!(args.threshold, Some(0.9));
        } else {
            panic!("Expected Scan command");
        }
    }

    #[test]
    fn test_review_args_parse() {
        let cli = TestCli::parse_from(["test", "review", "skill-a", "skill-b"]);
        if let DedupCommand::Review(args) = cli.command {
            assert_eq!(args.skill_a, "skill-a");
            assert_eq!(args.skill_b, "skill-b");
        } else {
            panic!("Expected Review command");
        }
    }

    #[test]
    fn test_merge_args_parse() {
        let cli = TestCli::parse_from(["test", "merge", "primary", "secondary"]);
        if let DedupCommand::Merge(args) = cli.command {
            assert_eq!(args.primary, "primary");
            assert_eq!(args.secondary, "secondary");
        } else {
            panic!("Expected Merge command");
        }
    }

    fn merge_test_package(id: &str, content: &str) -> MergePackage {
        use crate::core::{EvidenceLevel, EvidenceRef, SkillBlock, SkillSection};
        let mut spec = SkillSpec::new(id, id);
        spec.sections.push(SkillSection {
            id: "rules".into(),
            title: "Rules".into(),
            blocks: vec![SkillBlock {
                id: "policy-guard".into(),
                block_type: BlockType::Rule,
                content: content.into(),
            }],
        });
        let mut evidence = SkillEvidenceIndex::default();
        evidence.rules.insert(
            "policy-guard".into(),
            vec![EvidenceRef {
                session_id: format!("session-{id}"),
                message_range: (1, 2),
                snippet_hash: "pointer-hash".into(),
                source_hash: None,
                excerpt: None,
                level: EvidenceLevel::Pointer,
                confidence: 0.8,
            }],
        );
        evidence.coverage.total_rules = 1;
        evidence.coverage.rules_with_evidence = 1;
        evidence.coverage.avg_confidence = 0.8;
        MergePackage {
            spec,
            evidence,
            assets: AssetSnapshot::default(),
        }
    }

    fn merge_test_file(path: &str, content: &str) -> crate::core::skill::CompanionFile {
        use crate::core::skill::{AssetEncoding, CompanionFile, CompanionKind};
        use sha2::{Digest, Sha256};
        CompanionFile {
            path: path.into(),
            kind: CompanionKind::Reference,
            encoding: AssetEncoding::Utf8,
            size_bytes: content.len() as u64,
            sha256: hex::encode(Sha256::digest(content.as_bytes())),
            executable: false,
            content: Some(content.into()),
        }
    }

    #[test]
    fn merge_preserves_packages_and_remaps_prerequisites_and_evidence() {
        use crate::core::skill::{IncludeTarget, SkillInclude};
        use crate::core::{SkillBlock, SkillSlicer};
        let mut primary = merge_test_package("primary", "Always verify the primary policy.");
        let mut secondary = merge_test_package("secondary", "Always verify the secondary policy.");
        primary.spec.extends = Some("common-parent".into());
        secondary.spec.extends = primary.spec.extends.clone();
        primary.spec.metadata.requires.push("git".into());
        secondary.spec.metadata.requires.push("cargo".into());
        secondary
            .spec
            .metadata
            .provides
            .push("rust-workflow".into());
        secondary.spec.metadata.context.tools.push("cargo".into());
        primary.spec.metadata.platforms = vec!["linux".into(), "macos".into()];
        secondary.spec.metadata.platforms = vec!["linux".into()];
        secondary.spec.includes.push(SkillInclude {
            skill: "extra-checks".into(),
            id_namespace: None,
            into: IncludeTarget::Checklist,
            prefix: Some("Check: ".into()),
            sections: None,
            position: Default::default(),
        });
        secondary.spec.sections[0].blocks.push(SkillBlock {
            id: "dependent".into(),
            block_type: BlockType::Rule,
            content: "::: requires policy-guard :::\n::: if file:Cargo.toml :::\nRun the checks.\n```text\n::: requires policy-guard :::\n```\n::: endif :::".into(),
        });
        secondary.evidence.coverage.total_rules = 2;
        primary
            .assets
            .files
            .push(merge_test_file("references/primary.md", "Primary context"));
        secondary.assets.files.push(merge_test_file(
            "references/secondary.md",
            "Secondary context",
        ));
        let expected_assets = vec![
            primary.assets.files[0].clone(),
            secondary.assets.files[0].clone(),
        ];
        let (merged, summary) = merge_packages(primary, &secondary).unwrap();
        assert_eq!(summary.blocks, 2);
        assert_eq!(merged.assets.files, expected_assets);
        assert_eq!(merged.spec.extends.as_deref(), Some("common-parent"));
        assert_eq!(merged.spec.metadata.requires, vec!["git", "cargo"]);
        assert_eq!(
            merged.spec.metadata.provides,
            vec!["rust-workflow", "secondary"]
        );
        assert_eq!(merged.spec.metadata.context.tools, vec!["cargo"]);
        assert_eq!(merged.spec.metadata.platforms, vec!["linux"]);
        assert_eq!(
            serde_json::to_value(&merged.spec.includes).unwrap(),
            serde_json::to_value(&secondary.spec.includes).unwrap()
        );
        let remapped = merged.spec.sections[0]
            .blocks
            .iter()
            .find(|block| block.content == "Always verify the secondary policy.")
            .unwrap();
        assert_ne!(remapped.id, "policy-guard");
        assert!(remapped.id.starts_with("policy"));
        assert_eq!(
            merged.evidence.rules[&remapped.id][0].session_id,
            "session-secondary"
        );
        assert_eq!(
            merged.evidence.rules["policy-guard"][0].session_id,
            "session-primary"
        );
        assert_eq!(merged.evidence.coverage.total_rules, 3);
        assert_eq!(merged.evidence.coverage.rules_with_evidence, 2);
        let index = SkillSlicer::slice(&merged.spec);
        let dependent = index
            .slices
            .iter()
            .find(|slice| slice.id == "dependent")
            .unwrap();
        assert_eq!(dependent.requires, vec![remapped.id.clone()]);
        assert_eq!(
            dependent.condition.as_ref().unwrap().expr,
            "file:Cargo.toml"
        );
        assert!(
            dependent
                .content
                .contains("```text\n::: requires policy-guard :::\n```")
        );
    }

    #[test]
    fn merge_coalesces_identical_rules_without_losing_provenance() {
        let primary = merge_test_package("primary", "Always verify.");
        let secondary = merge_test_package("secondary", "Always verify.");
        let (merged, summary) = merge_packages(primary, &secondary).unwrap();
        assert_eq!(summary.blocks, 0);
        assert_eq!(merged.spec.sections[0].blocks.len(), 1);
        assert_eq!(merged.evidence.rules["policy-guard"].len(), 2);
        assert_eq!(merged.evidence.coverage.total_rules, 1);
        assert_eq!(merged.evidence.coverage.rules_with_evidence, 1);
    }

    #[test]
    fn merge_rejects_conflicting_assets_composition_platforms_and_self_merge() {
        let mut primary = merge_test_package("primary", "Primary");
        let mut secondary = merge_test_package("secondary", "Secondary");
        primary
            .assets
            .files
            .push(merge_test_file("references/shared.md", "one"));
        secondary
            .assets
            .files
            .push(merge_test_file("references/shared.md", "two"));
        assert!(
            merge_packages(primary, &secondary)
                .err()
                .unwrap()
                .to_string()
                .contains("differs")
        );
        let mut primary = merge_test_package("primary", "Primary");
        primary.spec.extends = Some("different-parent".into());
        assert!(merge_packages(primary, &secondary).is_err());
        let mut primary = merge_test_package("primary", "Primary");
        primary.spec.metadata.platforms.push("linux".into());
        secondary.spec.metadata.platforms.push("windows".into());
        assert!(merge_packages(primary, &secondary).is_err());
        let same = merge_test_package("secondary", "Same");
        assert!(merge_packages(same, &secondary).is_err());
    }

    #[test]
    fn merge_rejects_invalid_source_evidence_and_legacy_frontmatter() {
        let primary = merge_test_package("primary", "Primary");
        let mut secondary = merge_test_package("secondary", "Secondary");
        let refs = secondary.evidence.rules.remove("policy-guard").unwrap();
        secondary
            .evidence
            .rules
            .insert("missing-block".into(), refs);
        assert!(merge_packages(primary, &secondary).is_err());
        assert!(validate_merge_markdown("---\nextends: [broken\n---\n# Legacy skill").is_err());
        assert!(
            validate_merge_markdown("---\nname: Legacy\nextends: parent\n---\n# Legacy skill")
                .is_ok()
        );
    }
}
