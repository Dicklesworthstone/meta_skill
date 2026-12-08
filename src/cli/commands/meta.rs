//! Meta-skill CLI commands.

use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use colored::Colorize;

use crate::app::AppContext;
use crate::cass::mining::TaintLabel;
use crate::cli::output::{OutputFormat, emit_json};
use crate::error::{MsError, Result};
use crate::meta_skills::types::{PinPolicy, PinStrategy};
use crate::meta_skills::{
    ConditionContext, MetaSkillDoc, MetaSkillHeader, MetaSkillManager, MetaSkillQuery,
    MetaSkillRegistry, MetaSkillSliceRef,
};
use crate::security::contains_sensitive_data;
use crate::security::secret_scanner::{contains_secrets, redact_secrets};
use crate::utils::format::truncate_string;

#[path = "meta_edit.rs"]
mod edit;

#[derive(Args, Debug)]
pub struct MetaArgs {
    #[command(subcommand)]
    pub command: MetaCommand,
}

#[derive(Subcommand, Debug)]
pub enum MetaCommand {
    /// Compose a reusable meta-skill from indexed skill slices
    Create(CreateArgs),
    /// Add or remove source slices in an existing meta-skill
    Edit(edit::EditArgs),
    /// Capture, verify, or explicitly refresh reproducible source pins
    Pin(PinArgs),
    /// List available meta-skills
    List(ListArgs),
    /// Show details of a meta-skill
    Show(ShowArgs),
    /// Load a meta-skill (resolve and pack slices)
    Load(LoadArgs),
    /// Search for meta-skills
    Search(SearchArgs),
    /// Bootstrap the self-referential 'ms' skill
    Bootstrap,
    /// Self-mine CASS sessions and usage logs to update the 'ms' meta-skill
    Update(UpdateArgs),
    /// Validate the 'ms' skill and all meta-skill definitions
    #[command(visible_alias = "doctor")]
    Validate(ValidateArgs),
}

#[derive(Args, Debug)]
pub struct CreateArgs {
    /// Unique ID of the new meta-skill
    pub id: String,

    /// Source skill and optional comma-separated slice ID globs. Repeat for more sources.
    #[arg(long, required = true, value_name = "SKILL[:PATTERN,...]")]
    pub from: Vec<String>,

    /// Display name (defaults to the ID)
    #[arg(long)]
    pub name: Option<String>,

    /// Description shown by meta list and search
    #[arg(long)]
    pub description: Option<String>,

    /// Default token budget when loading the composed skill
    #[arg(long, default_value = "4000")]
    pub budget: usize,

    /// Source policy: content hashes, compatible versions, same major, or local floating
    #[arg(long, value_enum, default_value = "content")]
    pub pin: PinMode,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PinMode {
    Content,
    Compatible,
    Major,
    Local,
}

impl PinMode {
    fn policy(self) -> Option<PinPolicy> {
        match self {
            Self::Content => Some(PinPolicy::Content),
            Self::Compatible => Some(PinPolicy::Compatible),
            Self::Major => Some(PinPolicy::Major),
            Self::Local => None,
        }
    }
}

#[derive(Args, Debug)]
pub struct PinArgs {
    /// Registered meta-skill ID or explicit TOML file
    pub target: String,

    /// Policy to author (defaults to existing policy, or content for an unpinned kit)
    #[arg(long, value_enum)]
    pub policy: Option<PinMode>,

    /// Accept current source content and versions as a new baseline after review
    #[arg(long)]
    pub refresh: bool,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    /// Filter by tag
    #[arg(long)]
    pub tag: Option<String>,

    /// Filter by tech stack
    #[arg(long)]
    pub tech_stack: Option<String>,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ShowArgs {
    /// Meta-skill ID to show
    pub id: String,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct LoadArgs {
    /// Meta-skill ID to load
    pub id: String,

    /// Token budget for packing
    #[arg(long, default_value = "4000")]
    pub budget: usize,

    /// Tech stacks to consider for conditions
    #[arg(long, value_delimiter = ',')]
    pub tech_stacks: Vec<String>,

    /// Do not record usage telemetry or feedback (keeps store read-only)
    #[arg(long)]
    pub no_track: bool,

    /// Session receiving the composed skill (defaults to MS_SESSION_ID)
    #[arg(long)]
    pub session: Option<String>,

    /// Load source prerequisites at overview (auto), full, or not at all (off)
    #[arg(long, value_enum, default_value = "auto")]
    pub deps: super::load::DepsMode,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct SearchArgs {
    /// Search query
    pub query: String,

    /// Filter by tag
    #[arg(long)]
    pub tag: Option<String>,

    /// Filter by tech stack
    #[arg(long)]
    pub tech_stack: Option<String>,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct UpdateArgs {
    /// Maximum number of CASS sessions to mine
    #[arg(long, default_value = "10")]
    pub max_sessions: usize,

    /// Preview updates without writing
    #[arg(long)]
    pub dry_run: bool,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ValidateArgs {
    /// Optional meta-skill ID to validate (defaults to 'ms' and all registered meta-skills)
    pub id: Option<String>,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

pub fn run(ctx: &AppContext, args: &MetaArgs) -> Result<()> {
    match &args.command {
        MetaCommand::Create(create_args) => run_create(ctx, create_args),
        MetaCommand::Edit(edit_args) => edit::run(ctx, edit_args),
        MetaCommand::Pin(pin_args) => edit::pin(ctx, pin_args),
        MetaCommand::List(list_args) => run_list(ctx, list_args),
        MetaCommand::Show(show_args) => run_show(ctx, show_args),
        MetaCommand::Load(load_args) => run_load(ctx, load_args),
        MetaCommand::Search(search_args) => run_search(ctx, search_args),
        MetaCommand::Bootstrap => run_bootstrap(ctx),
        MetaCommand::Update(update_args) => run_update(ctx, update_args),
        MetaCommand::Validate(validate_args) => run_validate(ctx, validate_args),
    }
}

fn run_create(ctx: &AppContext, args: &CreateArgs) -> Result<()> {
    crate::security::validate_path_component(&args.id)?;
    if args.id.contains(':') {
        return Err(MsError::ValidationFailed(
            "meta-skill IDs cannot contain the ':' slice selector separator".to_string(),
        ));
    }
    if args.id == "ms" {
        return Err(MsError::ValidationFailed(
            "the 'ms' skill ID is reserved for ms meta bootstrap".to_string(),
        ));
    }
    let _lock = crate::storage::GlobalLock::acquire(&ctx.ms_root)?;
    let mut registry = MetaSkillRegistry::new();
    registry.load_from_paths(&get_meta_skill_paths(ctx))?;
    if registry.get(&args.id).is_some()
        || crate::core::resolution::resolve_skill_reference(&ctx.db, &args.id)?.is_some()
    {
        return Err(MsError::ValidationFailed(format!(
            "a skill, alias, or meta-skill already uses '{}'",
            args.id
        )));
    }

    let manager = MetaSkillManager::new(ctx);
    let mut slices: Vec<MetaSkillSliceRef> = Vec::new();
    for selector in &args.from {
        let (skill_id, selected) = resolve_selection(&manager, selector, &Default::default())?;
        if let Some(existing) = slices.iter_mut().find(|entry| entry.skill_id == skill_id) {
            for id in selected {
                if !existing.slice_ids.contains(&id) {
                    existing.slice_ids.push(id);
                }
            }
        } else {
            slices.push(MetaSkillSliceRef {
                skill_id,
                slice_ids: selected,
                level: None,
                priority: 0,
                required: false,
                conditions: Vec::new(),
            });
        }
    }

    let mut doc = MetaSkillDoc {
        meta_skill: MetaSkillHeader {
            id: args.id.clone(),
            name: args.name.clone().unwrap_or_else(|| args.id.clone()),
            description: args.description.clone().unwrap_or_else(|| {
                let sources: Vec<_> = slices.iter().map(|entry| entry.skill_id.as_str()).collect();
                format!("Selected slices from {}", sources.join(", "))
            }),
            pin_strategy: PinStrategy::LocalInstalled,
            metadata: Default::default(),
            min_context_tokens: 0,
            recommended_context_tokens: args.budget,
        },
        slices,
    };
    if let Some(policy) = args.pin.policy() {
        doc.meta_skill.pin_strategy = manager.capture_pins(
            &doc.clone().into_meta_skill()?,
            policy,
            &std::env::current_dir()?,
        )?;
    }
    let content =
        toml::to_string_pretty(&doc).map_err(|err| MsError::Serialization(err.to_string()))?;
    let meta = doc.into_meta_skill()?;
    let directory = ctx.ms_root.join("meta-skills");
    std::fs::create_dir_all(&directory)?;
    let path = directory.join(format!("{}.toml", args.id));
    let mut file = tempfile::NamedTempFile::new_in(&directory)?;
    file.write_all(content.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist_noclobber(&path).map_err(|err| err.error)?;

    if args.json || ctx.output_format != OutputFormat::Human {
        return emit_meta_output(
            ctx,
            args.json,
            &serde_json::json!({
                "id": meta.id, "path": path, "slices": meta.slices,
                "pin_strategy": meta.pin_strategy,
            }),
        );
    }
    println!("Created {} at {}", args.id, path.display());
    Ok(())
}

fn resolve_selection(
    manager: &MetaSkillManager<'_>,
    selector: &str,
    pins: &crate::meta_skills::PinStrategy,
) -> Result<(String, Vec<String>)> {
    let (reference, patterns) = selector.split_once(':').unwrap_or((selector, "*"));
    let (id, available) = manager
        .source_slice_ids(reference.trim(), pins)?
        .ok_or_else(|| MsError::SkillNotFound(reference.to_string()))?;
    let selected = select_slice_ids(&id, &available, patterns)?;
    Ok((id, selected))
}

fn select_slice_ids(skill_id: &str, available: &[String], patterns: &str) -> Result<Vec<String>> {
    let mut selected = HashSet::new();
    for pattern in patterns.split(',').map(str::trim) {
        let glob = glob::Pattern::new(pattern).map_err(|err| {
            MsError::ValidationFailed(format!("invalid slice pattern '{pattern}': {err}"))
        })?;
        let mut matched = false;
        for id in available.iter().filter(|id| glob.matches(id)) {
            selected.insert(id.as_str());
            matched = true;
        }
        if !matched {
            return Err(MsError::ValidationFailed(format!(
                "no slices in '{skill_id}' match '{pattern}'. Available: {}",
                available.join(", ")
            )));
        }
    }
    Ok(available
        .iter()
        .filter(|id| selected.remove(id.as_str()))
        .cloned()
        .collect())
}

fn emit_meta_output<T: serde::Serialize>(
    ctx: &AppContext,
    json_flag: bool,
    payload: &T,
) -> Result<()> {
    if ctx.output_format != OutputFormat::Human {
        emit_json(payload)
    } else if json_flag {
        println!("{}", serde_json::to_string_pretty(payload)?);
        Ok(())
    } else {
        Ok(())
    }
}

fn run_list(ctx: &AppContext, args: &ListArgs) -> Result<()> {
    let mut registry = MetaSkillRegistry::new();
    let is_robot = args.json || ctx.output_format != OutputFormat::Human;

    // Load meta-skills from configured paths
    let meta_skill_paths = get_meta_skill_paths(ctx);
    let count = registry.load_from_paths(&meta_skill_paths)?;

    if count == 0 {
        if is_robot {
            let empty: Vec<serde_json::Value> = Vec::new();
            return emit_meta_output(ctx, args.json, &empty);
        }
        println!("No meta-skills found.");
        println!("\nMeta-skills are stored as .toml files in:");
        for path in &meta_skill_paths {
            println!("  - {}", path.display());
        }
        return Ok(());
    }

    // Build query from filters
    let query = MetaSkillQuery {
        text: None,
        tags: args.tag.iter().cloned().collect(),
        tech_stack: args.tech_stack.clone(),
    };

    let results = registry.search(&query);

    if is_robot {
        let json_results: Vec<_> = results
            .iter()
            .map(|ms| {
                serde_json::json!({
                    "id": ms.id,
                    "name": ms.name,
                    "description": ms.description,
                    "slice_count": ms.slices.len(),
                    "tags": ms.metadata.tags,
                    "tech_stacks": ms.metadata.tech_stacks,
                    "version": ms.metadata.version,
                })
            })
            .collect();
        return emit_meta_output(ctx, args.json, &json_results);
    }

    println!(
        "{} meta-skill(s) found:\n",
        results.len().to_string().bold()
    );
    for ms in results {
        println!(
            "  {} {}",
            ms.id.cyan().bold(),
            format!("({})", ms.name).dimmed()
        );
        println!("    {}", truncate(&ms.description, 60).dimmed());
        println!(
            "    Slices: {} | Tags: {}",
            ms.slices.len(),
            ms.metadata.tags.join(", ")
        );
        println!();
    }

    Ok(())
}

fn run_show(ctx: &AppContext, args: &ShowArgs) -> Result<()> {
    let mut registry = MetaSkillRegistry::new();
    let meta_skill_paths = get_meta_skill_paths(ctx);
    registry.load_from_paths(&meta_skill_paths)?;

    let meta_skill = registry
        .get(&args.id)
        .ok_or_else(|| crate::error::MsError::NotFound(format!("meta-skill: {}", args.id)))?;

    if args.json || ctx.output_format != OutputFormat::Human {
        return emit_meta_output(ctx, args.json, meta_skill);
    }

    println!("{}", meta_skill.name.bold().cyan());
    println!("{}\n", "=".repeat(meta_skill.name.len()));
    println!("{}\n", meta_skill.description);

    println!("{}", "Metadata".bold());
    println!("  ID: {}", meta_skill.id);
    println!("  Version: {}", meta_skill.metadata.version);
    if let Some(author) = &meta_skill.metadata.author {
        println!("  Author: {author}");
    }
    println!("  Tags: {}", meta_skill.metadata.tags.join(", "));
    println!(
        "  Tech Stacks: {}",
        meta_skill.metadata.tech_stacks.join(", ")
    );
    println!();

    println!("{}", "Token Requirements".bold());
    println!("  Minimum: {} tokens", meta_skill.min_context_tokens);
    println!(
        "  Recommended: {} tokens",
        meta_skill.recommended_context_tokens
    );
    println!();

    println!("{} ({} total)", "Slices".bold(), meta_skill.slices.len());
    for (i, slice_ref) in meta_skill.slices.iter().enumerate() {
        let required_badge = if slice_ref.required {
            " [REQUIRED]".red().to_string()
        } else {
            String::new()
        };
        println!(
            "  {}. {} (priority: {}){}",
            i + 1,
            slice_ref.skill_id.cyan(),
            slice_ref.priority,
            required_badge
        );
        if !slice_ref.slice_ids.is_empty() {
            println!("     Slices: {}", slice_ref.slice_ids.join(", "));
        }
        if !slice_ref.conditions.is_empty() {
            println!("     Conditions: {} rule(s)", slice_ref.conditions.len());
        }
    }

    Ok(())
}

fn run_load(ctx: &AppContext, args: &LoadArgs) -> Result<()> {
    let session_id = crate::suggestions::tracking::resolve_session_id(args.session.as_deref())?;
    let mut registry = MetaSkillRegistry::new();
    let meta_skill_paths = get_meta_skill_paths(ctx);
    registry.load_from_paths(&meta_skill_paths)?;

    let meta_skill = registry
        .get(&args.id)
        .ok_or_else(|| crate::error::MsError::NotFound(format!("meta-skill: {}", args.id)))?
        .clone();

    let manager = MetaSkillManager::new(ctx);

    let working_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    // Detect tech stacks if not provided
    let tech_stacks = if args.tech_stacks.is_empty() {
        detect_tech_stacks(&working_dir)
    } else {
        args.tech_stacks.clone()
    };

    let condition_ctx = ConditionContext {
        working_dir: &working_dir,
        tech_stacks: &tech_stacks,
        loaded_slices: &HashSet::new(),
    };

    let budget = crate::core::disclosure::TokenBudget {
        tokens: args.budget,
        mode: crate::core::disclosure::PackMode::Balanced,
        max_per_group: usize::MAX,
        contract: None,
    };
    let mut result =
        manager.load_with_dependencies(&meta_skill, &budget, &condition_ctx, args.deps.into())?;
    let source_skill_ids = super::load::meta_source_skill_ids(&result);
    let (usage_receipts, tracking_warnings) = if !args.no_track {
        super::load::record_meta_usage_in_session(
            ctx,
            &result,
            &working_dir,
            true,
            session_id.as_deref(),
        )
    } else {
        (Vec::new(), Vec::new())
    };
    result.warnings.extend(tracking_warnings);

    if args.json || ctx.output_format != OutputFormat::Human {
        let json_output = serde_json::json!({
            "meta_skill_id": result.meta_skill_id,
            "tokens_used": result.tokens_used,
            "budget": args.budget,
            "slices_loaded": result.slices.len(),
            "slices_skipped": result.skipped.len(),
            "source_skill_ids": source_skill_ids,
            "usage_receipts": usage_receipts,
            "rule_exposures": result.rule_exposures,
            "content": result.packed_content,
            "warnings": result.warnings,
        });
        return emit_meta_output(ctx, args.json, &json_output);
    }

    println!(
        "{} Loaded meta-skill: {}\n",
        "SUCCESS".green().bold(),
        result.meta_skill_id.cyan()
    );
    println!(
        "Tokens: {} / {} ({:.1}% of budget)",
        result.tokens_used,
        args.budget,
        (result.tokens_used as f64 / args.budget as f64) * 100.0
    );
    println!("Slices loaded: {}", result.slices.len());
    for warning in &result.warnings {
        eprintln!("warning: {warning}");
    }

    if !result.skipped.is_empty() {
        println!(
            "\n{} ({}):",
            "Skipped slices".yellow(),
            result.skipped.len()
        );
        for skip in &result.skipped {
            let slice_info = skip
                .slice_id
                .as_ref()
                .map(|s| format!(":{s}"))
                .unwrap_or_default();
            println!("  - {}{}: {:?}", skip.skill_id, slice_info, skip.reason);
        }
    }

    println!("\n{}", "---".dimmed());
    println!("{}", result.packed_content);
    for receipt in &usage_receipts {
        println!(
            "Usage receipt: {} (skill: {})",
            receipt.usage_id, receipt.skill_id
        );
        if let Some(session_id) = &receipt.session_id {
            println!("Session: {session_id}");
        }
    }

    Ok(())
}

fn run_search(ctx: &AppContext, args: &SearchArgs) -> Result<()> {
    let mut registry = MetaSkillRegistry::new();
    let meta_skill_paths = get_meta_skill_paths(ctx);
    registry.load_from_paths(&meta_skill_paths)?;

    let query = MetaSkillQuery {
        text: Some(args.query.clone()),
        tags: args.tag.iter().cloned().collect(),
        tech_stack: args.tech_stack.clone(),
    };

    let results = registry.search(&query);

    if args.json || ctx.output_format != OutputFormat::Human {
        let json_results: Vec<_> = results
            .iter()
            .map(|ms| {
                serde_json::json!({
                    "id": ms.id,
                    "name": ms.name,
                    "description": ms.description,
                })
            })
            .collect();
        return emit_meta_output(ctx, args.json, &json_results);
    }
    if results.is_empty() {
        println!("No meta-skills found matching '{}'", args.query);
    } else {
        println!(
            "{} result(s) for '{}':\n",
            results.len().to_string().bold(),
            args.query
        );
        for ms in results {
            println!("  {} - {}", ms.id.cyan(), ms.name);
            println!("    {}", truncate(&ms.description, 60).dimmed());
            println!();
        }
    }

    Ok(())
}

fn run_bootstrap(ctx: &AppContext) -> Result<()> {
    let is_robot = ctx.output_format != OutputFormat::Human;
    let _lock = crate::storage::GlobalLock::acquire(&ctx.ms_root)?;
    if ctx.git.skill_exists("ms") {
        if let Some(record) = ctx.db.get_skill("ms")? {
            let already_indexed = ctx
                .search
                .search("meta_skill", 20)?
                .iter()
                .any(|hit| hit.skill_id == "ms");
            if !already_indexed {
                ctx.search.index_skill(&record)?;
                ctx.search.commit()?;
            }
        }
        if is_robot {
            return emit_json(&serde_json::json!({
                "status": "ok",
                "skill_id": "ms",
                "created": false,
                "message": "Meta skill 'ms' already exists."
            }));
        }
        println!("Meta skill 'ms' already exists.");
        return Ok(());
    }

    let spec = bootstrap_spec()?;
    let score = publish_self_skill(ctx, None, &spec)?;
    if is_robot {
        return emit_json(&serde_json::json!({
            "status": "ok", "skill_id": "ms", "created": true, "quality_score": score,
            "message": "Bootstrapped meta skill 'ms'."
        }));
    }
    println!("Bootstrapped meta skill 'ms'.");
    Ok(())
}

fn bootstrap_spec() -> Result<crate::core::SkillSpec> {
    let content = r#"---
id: ms
name: Using meta_skill (ms)
version: 1.0.0
description: How to effectively use the ms CLI to search, load, suggest, and build skills.
tags: [meta, tool, cli]
requires: []
provides: [ms-cli]
platforms: [any]
author: ms-bootstrap
license: MIT
---

# Skill: Using meta_skill (ms)

## Summary
How to effectively use the ms CLI to search, load, suggest, and build skills.

## Triggers
- command: "ms"
- keyword: "skill", "skills"
- context: ".ms/", "SKILL.md"

## Instructions

### Searching for Skills
Use `ms search` to find relevant skills:
```bash
ms search "error handling rust"
ms search --tag rust --layer project
```

### Loading Skills

Use `ms load` to get skill content with appropriate disclosure:

```bash
ms load rust-error-handling
ms load rust-error-handling --level full
ms load rust-error-handling --budget 500
```

### Getting Suggestions

Use `ms suggest` for context-aware recommendations:

```bash
ms suggest  # Based on current directory
ms suggest --file src/main.rs
ms suggest --pack 800
```

### Building New Skills

Use `ms build` to mine CASS sessions for patterns:

```bash
ms build --from-sessions ./sessions/
ms build --guided
```

## Examples

### Example 1: Quick Skill Lookup

User wants to know how to handle async errors in Rust.

```bash
ms search "async error handling rust"
ms load rust-async-errors
```

### Example 2: Context-Aware Development

Working in a new Rust project, want relevant skills.

```bash
cd /data/projects/my-rust-app
ms suggest --pack 800
```

## Pitfalls

- Don't use `ms load --level full` for simple tasks (wastes tokens)
- Remember to run `ms index` after adding new skills
- Check `ms doctor` if search results seem stale

## Related Skills

- skill-authoring
- cass-mining-patterns
- token-budget-optimization

## Self-Mining Loop

```rust
pub struct MetaSkillMiner {
    cass_client: CassClient,
    skill_builder: SkillBuilder,
}

impl MetaSkillMiner {
    /// Mine ms usage sessions to improve the meta skill
    pub async fn update_meta_skill(&self) -> Result<Skill> {
        // Query for sessions involving ms CLI
        let sessions = self.cass_client.query(
            "ms AND (search OR load OR suggest OR build)"
        ).await?;

        // Extract successful usage patterns
        let patterns = self.extract_patterns(&sessions)?;

        // Update meta skill with new patterns
        self.skill_builder.enhance_skill("meta-ms", &patterns).await
    }
}
```

## Bootstrap Process

1. Initial creation: Hand-write basic meta skill from design docs
2. Dog-fooding: Use ms to develop ms
3. Pattern extraction: Mine development sessions
4. Refinement: Update meta skill with extracted patterns
5. Validation: Test updated skill produces good results
6. Repeat: Continuous improvement loop

## CLI Commands

```bash
# View the meta skill
ms show ms

# Update meta skill from recent sessions
ms meta update

# Check meta skill quality
ms meta validate

# Bootstrap meta skill (first time)
ms meta bootstrap
```
"#;

    crate::core::spec_lens::parse_markdown(content).map_err(|e| {
        crate::error::MsError::ValidationFailed(format!("Failed to parse meta skill: {e}"))
    })
}

/// Publish under the global writer lock, then refresh the derived search views.
fn publish_self_skill(
    ctx: &AppContext,
    previous: Option<&crate::core::SkillSpec>,
    spec: &crate::core::SkillSpec,
) -> Result<f32> {
    ctx.require_writable_search()?;
    let tx_mgr =
        crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?;
    let mut evidence = ctx.git.read_committed_evidence("ms")?;
    if let (Some(before), Some(index)) = (previous, evidence.as_mut()) {
        super::edit::reconcile_evidence(before, spec, index);
    }
    tx_mgr.write_skills_batch_with_evidence(&[(
        spec,
        crate::core::SkillLayer::Base,
        evidence.as_ref(),
    )])?;
    let scorer = crate::quality::QualityScorer::with_defaults();
    let quality = scorer.score_spec(spec, &crate::quality::QualityContext::default());
    ctx.db
        .update_skill_quality("ms", f64::from(quality.overall))?;
    super::index::refresh_published_skill(ctx, std::slice::from_ref(&spec.metadata.id))?;
    Ok(quality.overall)
}

fn run_update(ctx: &AppContext, args: &UpdateArgs) -> Result<()> {
    let mut mined_patterns: Vec<String> = Vec::new();
    let mut sessions_examined = 0usize;
    let mut lines_refused = 0usize;
    let mut cass_error = None;
    let mut session_errors: Vec<String> = Vec::new();
    let client = crate::cass::CassClient::from_context(ctx);
    let use_sessions = client.is_enabled() && args.max_sessions > 0;
    let excluded: HashSet<_> = if use_sessions {
        super::cross_project::load_session_marks(&ctx.ms_root)?
            .into_iter()
            .filter(super::cross_project::SessionMarkRecord::excludes_positive_evidence)
            .map(|mark| mark.session_id)
            .collect()
    } else {
        HashSet::new()
    };
    let mut seen = HashSet::new();

    // 1. Try mining CASS sessions for `ms` CLI usage patterns (honoring config & SafetyGate)
    let sessions = if use_sessions {
        client.search(
            "ms search OR ms load OR ms suggest",
            args.max_sessions.saturating_add(excluded.len()),
        )
    } else {
        Ok(Vec::new())
    };
    match sessions {
        Ok(matches) => {
            let excluded_paths =
                crate::cass::client::marked_source_paths(&matches, |key| excluded.contains(key));
            for m in &matches {
                if sessions_examined >= args.max_sessions {
                    break;
                }
                if excluded_paths.contains(&m.path) || !seen.insert(&m.path) {
                    continue;
                }
                match client.get_session(&m.path) {
                    Ok(session) => {
                        if excluded.contains(&session.id) || excluded.contains(&session.path) {
                            continue;
                        }
                        sessions_examined += 1;
                        match crate::cass::mining::extract_from_session(&session) {
                            Ok(patterns) => {
                                for pat in &patterns {
                                    if let crate::cass::mining::PatternType::CommandPattern {
                                        commands,
                                        ..
                                    } = &pat.pattern_type
                                    {
                                        lines_refused += mine_ms_commands(
                                            commands,
                                            pat.taint_label.as_ref(),
                                            &mut mined_patterns,
                                        );
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    session = %m.path,
                                    error = %err,
                                    "failed to extract patterns from session during meta update"
                                );
                                session_errors.push(format!("{}: {err}", m.path));
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            session = %m.path,
                            error = %err,
                            "failed to load session during meta update"
                        );
                        session_errors.push(format!("{}: {err}", m.path));
                    }
                }
            }
        }
        Err(err) => cass_error = Some(err.to_string()),
    }

    // 2. Also incorporate top frequently loaded skills from local usage telemetry
    let usage = ctx.db.get_skill_usage_stats();
    let usage_error = usage.as_ref().err().map(ToString::to_string);
    if let Ok((_total_loads, per_skill_counts, _last_loaded)) = usage {
        let mut usage_pairs: Vec<(String, u64)> = per_skill_counts
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .collect();
        usage_pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (skill_id, count) in usage_pairs.into_iter().take(3) {
            mined_patterns.push(format!("ms load {skill_id} # loaded {count} time(s)"));
        }
    }

    // Mine first, then base the update on the latest spec under the writer lock.
    let _lock = if args.dry_run {
        None
    } else {
        Some(crate::storage::GlobalLock::acquire(&ctx.ms_root)?)
    };
    let exists = ctx.git.skill_exists("ms");
    let before = if exists {
        ctx.git.read_skill("ms")?
    } else {
        bootstrap_spec()?
    };
    let mut spec = before.clone();
    let inputs_complete =
        cass_error.is_none() && session_errors.is_empty() && usage_error.is_none();
    let proposed_change = apply_mined_commands(&mut spec, &mined_patterns);
    // A partial sample can seed a new block. Replacing a previous one with
    // that sample would silently discard commands from the unavailable source.
    let deferred = proposed_change
        && !inputs_complete
        && before.sections.iter().any(|section| {
            section.id == "mined-usage-patterns"
                && section
                    .blocks
                    .iter()
                    .any(|block| block.id == "mined-commands")
        });
    let changed = proposed_change && !deferred;
    if !args.dry_run && (!exists || changed) {
        publish_self_skill(ctx, exists.then_some(&before), &spec)?;
    }

    let complete = inputs_complete && lines_refused == 0;
    let payload = serde_json::json!({
        "status": if complete { "ok" } else { "partial" },
        "skill_id": "ms",
        "sessions_examined": sessions_examined,
        "patterns_added": mined_patterns.len(),
        "patterns": mined_patterns,
        "lines_refused": lines_refused,
        "cass_error": cass_error,
        "usage_error": usage_error,
        "session_errors": session_errors,
        "deferred": deferred,
        "updated": changed && !args.dry_run,
        "created": !exists && !args.dry_run,
        "would_create": !exists,
        "would_update": changed,
        "dry_run": args.dry_run,
    });

    if args.json || ctx.output_format != OutputFormat::Human {
        return emit_meta_output(ctx, args.json, &payload);
    }

    let action = match (args.dry_run, exists, changed) {
        (true, false, _) => "Would create",
        (true, true, true) => "Would update",
        (false, false, _) => "Created",
        (false, true, true) => "Updated",
        (_, true, false) => "No changes to",
    };
    println!(
        "{action} the 'ms' skill ({sessions_examined} sessions examined, {} patterns).",
        mined_patterns.len()
    );
    if args.dry_run && changed {
        for pattern in &mined_patterns {
            println!("  {pattern}");
        }
    }
    if deferred {
        println!("Kept previously mined commands because some sources could not be read.");
    }
    if lines_refused > 0 {
        println!(
            "{} Refused {lines_refused} command line(s) that may hold sensitive data",
            "!".yellow()
        );
    }
    if let Some(err) = &cass_error {
        println!("{} Mined no sessions: {err}", "!".yellow());
    }
    if let Some(err) = &usage_error {
        println!("{} Could not read skill usage: {err}", "!".yellow());
    }
    for err in &session_errors {
        println!("{} Failed to process session: {err}", "!".yellow());
    }
    Ok(())
}

/// Refresh only the generated block. Authored notes can share its section.
fn apply_mined_commands(spec: &mut crate::core::SkillSpec, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let block = crate::core::SkillBlock {
        id: "mined-commands".into(),
        block_type: crate::core::BlockType::Command,
        content: format!(
            "Observed high-signal `ms` workflow commands:\n```bash\n{}\n```",
            patterns.join("\n")
        ),
    };
    if let Some(section) = spec
        .sections
        .iter_mut()
        .find(|s| s.id == "mined-usage-patterns")
    {
        if let Some(existing) = section.blocks.iter_mut().find(|b| b.id == block.id) {
            if existing.block_type == block.block_type && existing.content == block.content {
                return false;
            }
            *existing = block;
        } else {
            section.blocks.push(block);
        }
    } else {
        spec.sections.push(crate::core::SkillSection {
            id: "mined-usage-patterns".into(),
            title: "Mined Usage Patterns".into(),
            blocks: vec![block],
        });
    }
    true
}

/// Add a session's `ms` commands to `mined` and return how many it refused. The skill is
/// written with no review, so a pattern with sensitive evidence is refused whole: its label
/// came from the message, and the line alone can't show it's clean. Any other line is
/// redacted, and refused if a detector still fires on what's left.
fn mine_ms_commands(
    commands: &[String],
    label: Option<&TaintLabel>,
    mined: &mut Vec<String>,
) -> usize {
    let tainted = label.is_some();
    let mut refused = 0;
    for cmd in commands {
        let line = cmd.lines().next().unwrap_or("").trim();
        if !line.split_whitespace().any(|word| word == "ms") {
            continue;
        }
        let redacted = redact_secrets(line);
        if tainted || contains_secrets(&redacted) || contains_sensitive_data(&redacted) {
            refused += 1;
        } else if mined.len() < 10 && !mined.contains(&redacted) {
            mined.push(redacted);
        }
    }
    refused
}

fn run_validate(ctx: &AppContext, args: &ValidateArgs) -> Result<()> {
    let mut issues: Vec<String> = Vec::new();
    let mut ms_skill_valid = false;
    let mut ms_quality_score = 0.0_f32;
    let mut roundtrip_ok = false;

    // 1. Validate the self-referential 'ms' skill if present (or if specifically requested)
    if args.id.as_deref().unwrap_or("ms") == "ms" {
        if ctx.git.skill_exists("ms") {
            let spec = ctx.git.read_skill("ms")?;
            roundtrip_ok = crate::core::spec_lens::SpecLens
                .verify_roundtrip(&spec)
                .is_ok();
            if !roundtrip_ok {
                issues.push("Meta skill 'ms' failed markdown roundtrip verification".to_string());
            }
            let scorer = crate::quality::QualityScorer::with_defaults();
            let q = scorer.score_spec(&spec, &crate::quality::QualityContext::default());
            ms_quality_score = q.overall;
            ms_skill_valid = roundtrip_ok && !spec.sections.is_empty();
        } else if args.id.as_deref() == Some("ms") {
            return Err(crate::error::MsError::SkillNotFound(
                "Meta skill 'ms' is not bootstrapped yet (run `ms meta bootstrap`)".to_string(),
            ));
        }
    }

    // 2. Validate TOML meta-skills in MetaSkillRegistry
    let mut registry = MetaSkillRegistry::new();
    let meta_skill_paths = get_meta_skill_paths(ctx);
    let loaded_count = registry.load_from_paths(&meta_skill_paths)?;
    let mut validated_toml = Vec::new();
    let mut warnings = Vec::new();
    let manager = MetaSkillManager::new(ctx);

    let mut definitions = registry.all();
    definitions.sort_by(|a, b| a.id.cmp(&b.id));
    for ms in definitions {
        if args.id.as_ref().is_some_and(|target| target != &ms.id) {
            continue;
        }
        let mut slice_errors = Vec::new();
        let mut slice_warnings = Vec::new();
        if let Some(warning) = MetaSkillManager::unanchored_pin_warning(ms) {
            slice_warnings.push(warning);
        }
        if let Err(error) = manager.validate_pins(ms, &std::env::current_dir()?) {
            slice_errors.push(format!("Meta-skill '{}': {error}", ms.id));
        }
        for slice_ref in &ms.slices {
            let source = &slice_ref.skill_id;
            match manager.source_slice_ids(source, &ms.pin_strategy) {
                Ok(Some((id, available))) => {
                    for slice in &slice_ref.slice_ids {
                        if !available.contains(slice) {
                            slice_errors.push(format!(
                                "Meta-skill '{}' references missing slice '{id}:{slice}'",
                                ms.id
                            ));
                        }
                    }
                }
                Ok(None) if slice_ref.required => slice_errors.push(format!(
                    "Meta-skill '{}' references missing required skill '{source}'",
                    ms.id
                )),
                Ok(None) => slice_warnings.push(format!(
                    "Meta-skill '{}' references unavailable optional skill '{source}'",
                    ms.id
                )),
                Err(err) => {
                    slice_errors.push(format!("Meta-skill '{}', source '{source}': {err}", ms.id))
                }
            }
        }
        issues.extend_from_slice(&slice_errors);
        warnings.extend_from_slice(&slice_warnings);
        validated_toml.push(serde_json::json!({
            "id": ms.id,
            "slice_count": ms.slices.len(),
            "valid": slice_errors.is_empty(),
            "errors": slice_errors,
            "warnings": slice_warnings,
        }));
    }

    if let Some(ref target_id) = args.id {
        if target_id != "ms" && validated_toml.is_empty() {
            return Err(crate::error::MsError::SkillNotFound(format!(
                "Meta-skill '{target_id}' not found"
            )));
        }
    } else if !ctx.git.skill_exists("ms") && validated_toml.is_empty() {
        issues.push(
            "No meta-skills found: 'ms' is not bootstrapped (run `ms meta bootstrap`) and no TOML meta-skills are registered"
                .to_string(),
        );
    }

    let ok = issues.is_empty();
    let payload = serde_json::json!({
        "status": if ok { "ok" } else { "invalid" },
        "ok": ok,
        "ms_skill_bootstrapped": ctx.git.skill_exists("ms"),
        "ms_skill_valid": ms_skill_valid,
        "ms_roundtrip_ok": roundtrip_ok,
        "ms_quality_score": ms_quality_score,
        "toml_meta_skills_loaded": loaded_count,
        "toml_meta_skills": validated_toml,
        "issues": issues,
        "warnings": warnings,
    });

    if args.json || ctx.output_format != OutputFormat::Human {
        emit_meta_output(ctx, args.json, &payload)?;
        if !ok {
            return Err(crate::error::MsError::ReportedValidationFailed(format!(
                "meta-skill validation failed with {} issue(s)",
                issues.len()
            )));
        }
        return Ok(());
    }

    for warning in &warnings {
        println!("Warning: {warning}");
    }
    if ok {
        println!(
            "{} Meta-skill validation passed (ms_bootstrapped={}, toml_meta_skills={}, quality={:.2})",
            "✓".green().bold(),
            ctx.git.skill_exists("ms"),
            loaded_count,
            ms_quality_score
        );
        Ok(())
    } else {
        println!(
            "{} Meta-skill validation found issues:",
            "!".yellow().bold()
        );
        for issue in &issues {
            println!("  - {issue}");
        }
        Err(crate::error::MsError::ValidationFailed(format!(
            "meta-skill validation failed with {} issue(s)",
            issues.len()
        )))
    }
}

fn get_meta_skill_paths(ctx: &AppContext) -> Vec<PathBuf> {
    let mut paths = Vec::new();

    // Active ms_root meta-skills directory
    let root_meta = ctx.ms_root.join("meta-skills");
    if root_meta.exists() {
        paths.push(root_meta);
    }

    // Project meta-skills directory
    let working_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_meta = working_dir.join(".ms").join("meta-skills");
    if project_meta.exists() && !paths.contains(&project_meta) {
        paths.push(project_meta);
    }

    // Global meta-skills directory
    if let Some(home) = dirs::home_dir() {
        let global_meta = home.join(".ms").join("meta-skills");
        if global_meta.exists() && !paths.contains(&global_meta) {
            paths.push(global_meta);
        }
    }

    paths
}

fn detect_tech_stacks(working_dir: &std::path::Path) -> Vec<String> {
    let mut stacks = Vec::new();

    // Check for common config files
    let indicators = [
        ("Cargo.toml", "rust"),
        ("package.json", "javascript"),
        ("tsconfig.json", "typescript"),
        ("go.mod", "go"),
        ("requirements.txt", "python"),
        ("pyproject.toml", "python"),
        ("Gemfile", "ruby"),
        ("pom.xml", "java"),
        ("build.gradle", "java"),
        ("composer.json", "php"),
    ];

    for (file, stack) in indicators {
        if working_dir.join(file).exists() {
            stacks.push(stack.to_string());
        }
    }

    stacks
}

fn truncate(s: &str, max_len: usize) -> String {
    truncate_string(s, max_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        cmd: MetaCommand,
    }

    #[test]
    fn self_mining_replaces_only_its_generated_block() {
        let mut spec = bootstrap_spec().unwrap();
        let patterns = vec!["ms suggest".into()];
        assert!(apply_mined_commands(&mut spec, &patterns));
        spec.sections
            .last_mut()
            .unwrap()
            .blocks
            .push(crate::core::SkillBlock {
                id: "team-notes".into(),
                block_type: crate::core::BlockType::Rule,
                content: "Include local conventions".into(),
            });
        assert!(!apply_mined_commands(&mut spec, &patterns));
        assert!(apply_mined_commands(&mut spec, &["ms list".into()]));
        assert!(!apply_mined_commands(&mut spec, &[]));
        let blocks = &spec.sections.last().unwrap().blocks;
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].content.contains("ms list"));
        assert_eq!(blocks[1].content, "Include local conventions");
    }

    #[test]
    fn test_parse_meta_update_and_validate() {
        let u = TestCli::parse_from(["test", "update", "--max-sessions", "5", "--dry-run"]);
        assert!(matches!(
            u.cmd,
            MetaCommand::Update(UpdateArgs {
                max_sessions: 5,
                dry_run: true,
                ..
            })
        ));

        let v = TestCli::parse_from(["test", "validate", "ms", "--json"]);
        if let MetaCommand::Validate(args) = v.cmd {
            assert_eq!(args.id.as_deref(), Some("ms"));
            assert!(args.json);
        } else {
            panic!("Expected Validate subcommand");
        }
    }
}
