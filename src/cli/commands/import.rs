//! ms import - Import skills from unstructured text
//!
//! Provides a comprehensive import wizard for converting system prompts,
//! documentation, and other unstructured text into well-formed SkillSpec files.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use clap::{Args, ValueEnum};
use console::style;
use glob::{MatchOptions, Pattern};
use serde::Serialize;

use crate::app::AppContext;
use crate::cli::output::OutputFormat;
use crate::cli::output::{HumanLayout, emit_human, emit_json};
use crate::core::spec_lens::compile_markdown;
use crate::error::{MsError, Result};
use crate::import::{
    ContentBlock, ContentBlockType, ContentParser, GeneratedSkill, GeneratorConfig,
    ImportFormatHint, ImportHints, ImportStats, ParseStats, SkillGenerator, Suggestion,
    UnknownHandling, Warning,
};
use crate::lint::rules::all_rules;
use crate::lint::{Diagnostic, ValidationEngine};

// =============================================================================
// ARGUMENT TYPES
// =============================================================================

/// Input format for import
#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum InputFormat {
    /// Auto-detect format from content and extension
    #[default]
    Auto,
    /// Markdown document
    Markdown,
    /// Plain text
    Plaintext,
    /// AGENTS.md style document
    AgentsMd,
    /// LLM system prompt
    SystemPrompt,
}

impl From<InputFormat> for ImportFormatHint {
    fn from(fmt: InputFormat) -> Self {
        match fmt {
            InputFormat::Auto => Self::Auto,
            InputFormat::Markdown => Self::Markdown,
            InputFormat::Plaintext => Self::Plaintext,
            InputFormat::AgentsMd => Self::AgentsMd,
            InputFormat::SystemPrompt => Self::SystemPrompt,
        }
    }
}

/// Output skill format
#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum SkillFormat {
    /// Markdown with YAML frontmatter (default)
    #[default]
    Markdown,
    /// Pure YAML
    Yaml,
    /// TOML
    Toml,
}

#[derive(Args, Debug)]
pub struct ImportArgs {
    /// Path to file or directory to import
    #[arg(value_name = "PATH")]
    pub path: PathBuf,

    /// Import matching files, preserving relative directories and refusing collisions
    #[arg(long)]
    pub batch: bool,

    /// New output path (file or directory); existing files are never replaced
    #[arg(long, short)]
    pub output: Option<PathBuf>,

    /// Input format
    #[arg(long, value_enum, default_value_t = InputFormat::Auto)]
    pub format: InputFormat,

    /// Output skill format
    #[arg(long, value_enum, default_value_t = SkillFormat::Markdown)]
    pub skill_format: SkillFormat,

    /// Skip interactive mode
    #[arg(long)]
    pub non_interactive: bool,

    /// Validate imports before writing; errors block the affected import
    #[arg(long)]
    pub lint: bool,

    /// Auto-fix lint issues
    #[arg(long, requires = "lint")]
    pub fix: bool,

    /// Persist and index the imported skill into the local .ms store
    #[arg(long)]
    pub index: bool,

    /// Minimum confidence for classification (0.0-1.0)
    #[arg(long, default_value = "0.3")]
    pub min_confidence: f32,

    /// Skill ID hint
    #[arg(long, conflicts_with = "batch")]
    pub id: Option<String>,

    /// Skill name hint
    #[arg(long)]
    pub name: Option<String>,

    /// Domain hint (e.g., programming, devops, security)
    #[arg(long)]
    pub domain: Option<String>,

    /// Tags to add (comma-separated)
    #[arg(long, value_delimiter = ',')]
    pub tags: Option<Vec<String>>,

    /// File pattern for batch mode (e.g., "*.md")
    #[arg(long, default_value = "*")]
    pub pattern: String,

    /// Show detailed classification signals
    #[arg(long)]
    pub verbose_signals: bool,

    /// Dry run - parse and classify without writing
    #[arg(long)]
    pub dry_run: bool,
}

// =============================================================================
// MAIN ENTRY POINT
// =============================================================================

pub fn run(ctx: &AppContext, args: &ImportArgs) -> Result<()> {
    if !args.min_confidence.is_finite() || !(0.0..=1.0).contains(&args.min_confidence) {
        return Err(MsError::Config(
            "min-confidence must be a finite number between 0 and 1".to_string(),
        ));
    }
    if args.batch && args.id.is_some() {
        return Err(MsError::Config(
            "--id cannot be used with --batch; give each source its own ID".to_string(),
        ));
    }
    if args.index && !args.dry_run {
        // Refuse a held search writer before creating output files.
        ctx.require_writable_search()?;
    }
    if args.batch {
        run_batch(ctx, args)
    } else {
        run_single(ctx, args)
    }
}

// =============================================================================
// SINGLE FILE IMPORT
// =============================================================================

fn run_single(ctx: &AppContext, args: &ImportArgs) -> Result<()> {
    // Read input file
    let content = std::fs::read_to_string(&args.path)
        .map_err(|e| MsError::Config(format!("Failed to read {}: {e}", args.path.display())))?;

    // Parse content into blocks using format hint
    let parser = ContentParser::new();
    let blocks = parser.parse_with_format(&content, args.format.into());

    // Build hints from args
    let hints = build_hints(args);

    // Run classification preview (always shown in human mode)
    if ctx.output_format == OutputFormat::Human {
        show_classification_preview(&blocks, args.verbose_signals);
    }

    // Collect classification signals for robot report if requested
    let signal_summaries = if args.verbose_signals {
        Some(
            blocks
                .iter()
                .map(|b| BlockSignalSummary {
                    block_type: b.block_type.as_str().to_string(),
                    confidence: b.confidence,
                    preview: b.preview(60),
                    signals: b.signals.iter().map(|s| s.name.clone()).collect(),
                })
                .collect(),
        )
    } else {
        None
    };

    // In interactive mode, prompt for review
    if !args.non_interactive && ctx.output_format == OutputFormat::Human {
        eprintln!(
            "{} Interactive mode not available in this environment. Using non-interactive.",
            style("Note:").yellow()
        );
    }

    // Configure generator
    let gen_config = GeneratorConfig {
        min_confidence: args.min_confidence,
        unknown_handling: UnknownHandling::AddToContext,
        infer_metadata: true,
        deduplicate: true,
    };

    // Generate skill
    let generator = SkillGenerator::with_config(gen_config);
    let mut generated = generator.generate(blocks, &hints);

    // Determine output path
    let output_path = match &args.output {
        Some(path) => path.clone(),
        None => import_output_path(
            Path::new(
                args.path
                    .file_name()
                    .ok_or_else(|| MsError::Import("source must have a filename".to_string()))?,
            ),
            args.skill_format,
        )?,
    };
    let output_root = super::build::publication::resolve_output(
        output_path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(".")),
    )?;
    let output_path = validate_destination(
        &output_root,
        Path::new(
            output_path
                .file_name()
                .ok_or_else(|| MsError::Import("output must have a filename".to_string()))?,
        ),
    )?;

    // Show warnings and suggestions
    if ctx.output_format == OutputFormat::Human {
        show_generation_warnings(&generated.warnings);
        show_suggestions(&generated.suggestions);
    }

    let lint = lint_import(args, &mut generated)?;
    let lint_failed = lint.lint_passed == Some(false);
    validate_import_target(ctx, args, &generated.skill.metadata.id, &output_path)?;

    // Write output and optionally index unless dry run
    let mut indexed = false;
    let mut written = false;
    let publication_error = if !args.dry_run && !lint_failed {
        match publish_import(
            ctx,
            args,
            &generated,
            &output_root,
            &output_path,
            &mut written,
        ) {
            Ok(()) => {
                indexed = args.index;
                None
            }
            Err(error) => Some(error.to_string()),
        }
    } else {
        None
    };
    let failed = lint_failed || publication_error.is_some();

    // Output based on mode
    if ctx.output_format != OutputFormat::Human {
        let report = ImportReport {
            status: if failed {
                "error"
            } else if args.dry_run {
                "dry_run"
            } else {
                "ok"
            },
            source: args.path.display().to_string(),
            output: output_path.display().to_string(),
            written,
            stats: generated.stats.clone(),
            metadata: ImportedMetadata {
                id: generated.skill.metadata.id.clone(),
                name: generated.skill.metadata.name.clone(),
                description: generated.skill.metadata.description.clone(),
                domain: args.domain.clone(),
                tags: generated.skill.metadata.tags.clone(),
            },
            warnings: generated
                .warnings
                .iter()
                .map(|w| format_warning(w))
                .collect(),
            suggestions: generated
                .suggestions
                .iter()
                .map(|s| format_suggestion(s))
                .collect(),
            lint,
            indexed: if args.index { Some(indexed) } else { None },
            classification_signals: signal_summaries,
            error: publication_error,
        };
        emit_json(&report)?;
    } else {
        show_generation_stats(&generated.stats);
        show_lint_report(&lint);
        if lint_failed {
            println!("\nImport refused: fix the reported lint errors before writing or indexing.");
        } else if let Some(error) = &publication_error {
            println!("\nImport failed: {error}");
            if written {
                println!("Output was saved to {}.", output_path.display());
            }
        } else if !args.dry_run {
            println!(
                "\n{} Created {}{}",
                style("✓").green(),
                style(output_path.display()).bold(),
                if indexed { " (indexed into store)" } else { "" }
            );
        } else {
            println!("\n{} Dry run - no file written", style("ℹ").blue());
        }
    }

    if failed {
        Err(MsError::ReportedValidationFailed(
            "import did not complete".to_string(),
        ))
    } else {
        Ok(())
    }
}

// =============================================================================
// BATCH IMPORT
// =============================================================================

fn run_batch(ctx: &AppContext, args: &ImportArgs) -> Result<()> {
    let sources = prepare_batch_sources(args)?;
    // Finish parsing, validation and identity checks for the entire selection
    // before the first output or registry entry is written.
    let mut entries: Vec<_> = sources
        .files
        .iter()
        .map(|source| prepare_batch_entry(ctx, args, &sources, source))
        .collect();
    reject_batch_collisions(&mut entries);

    for entry in &mut entries {
        if let Some(prepared) = &entry.prepared {
            if !args.dry_run {
                if let Err(error) = publish_import(
                    ctx,
                    args,
                    &prepared.generated,
                    &sources.output_root,
                    &prepared.output_path,
                    &mut entry.report.written,
                ) {
                    entry.report.error = Some(error.to_string());
                } else if args.index {
                    entry.report.indexed = Some(true);
                }
            }
            entry.report.success = entry.report.error.is_none();
        }
        if ctx.output_format == OutputFormat::Human {
            println!("\n{}", style(&entry.report.source).bold());
            show_lint_report(&entry.report.lint);
            if let Some(error) = &entry.report.error {
                println!("  Import failed: {error}");
            } else if let Some(output) = &entry.report.output {
                println!(
                    "  {} → {output}",
                    if args.dry_run {
                        "Would import"
                    } else {
                        "Created"
                    }
                );
            }
        }
    }

    let succeeded = entries.iter().filter(|entry| entry.report.success).count();
    let failed = entries.len() - succeeded;
    let report = BatchReport {
        status: if failed == 0 {
            if args.dry_run { "dry_run" } else { "ok" }
        } else if succeeded == 0 {
            "error"
        } else {
            "partial"
        },
        dry_run: args.dry_run,
        total: entries.len(),
        imported: if args.dry_run { 0 } else { succeeded },
        ready: if args.dry_run { succeeded } else { 0 },
        skipped: failed,
        files: entries.into_iter().map(|entry| entry.report).collect(),
    };
    if ctx.output_format != OutputFormat::Human {
        emit_json(&report)?;
    } else {
        let mut layout = HumanLayout::new();
        layout
            .section("Batch Import Summary")
            .kv("Total files", &report.total.to_string())
            .kv("Imported", &report.imported.to_string())
            .kv("Ready (dry run)", &report.ready.to_string())
            .kv("Failed", &failed.to_string());
        emit_human(layout);
    }
    if failed == 0 {
        Ok(())
    } else {
        Err(MsError::ReportedValidationFailed(format!(
            "{failed} batch imports failed"
        )))
    }
}

struct BatchSources {
    input_root: PathBuf,
    output_root: PathBuf,
    files: Vec<PathBuf>,
}

struct PreparedImport {
    generated: GeneratedSkill,
    output_path: PathBuf,
}

struct BatchEntry {
    report: BatchFileReport,
    prepared: Option<PreparedImport>,
}

fn prepare_batch_sources(args: &ImportArgs) -> Result<BatchSources> {
    if !args.path.is_dir() {
        return Err(MsError::Config(format!(
            "Batch mode requires a directory, got: {}",
            args.path.display()
        )));
    }
    if Path::new(&args.pattern).components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(MsError::Config(
            "batch pattern must stay within the input directory".to_string(),
        ));
    }
    let pattern = Pattern::new(&args.pattern)
        .map_err(|error| MsError::Config(format!("Invalid glob pattern: {error}")))?;
    let input_root = args.path.canonicalize()?;
    let output_root =
        super::build::publication::resolve_output(args.output.as_deref().unwrap_or(&input_root))?;
    let components: Vec<_> = Path::new(&args.pattern)
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let max_depth = if components.iter().any(|component| component == "**") {
        usize::MAX
    } else {
        components.len().max(1)
    };
    let prefix_patterns: Vec<_> = components
        .iter()
        .take_while(|component| component.as_str() != "**")
        .map(|component| {
            Pattern::new(component)
                .map_err(|error| MsError::Config(format!("Invalid glob component: {error}")))
        })
        .collect::<Result<_>>()?;
    let match_options = MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: true,
    };
    let exclude_output = output_root != input_root && output_root.starts_with(&input_root);
    let walker = walkdir::WalkDir::new(&input_root)
        .follow_links(false)
        .min_depth(1)
        .max_depth(max_depth)
        .into_iter()
        .filter_entry(|entry| {
            if exclude_output && entry.path().starts_with(&output_root) {
                return false;
            }
            let Ok(relative) = entry.path().strip_prefix(&input_root) else {
                return false;
            };
            relative
                .components()
                .zip(&prefix_patterns)
                .all(|(component, pattern)| {
                    pattern.matches_with(&component.as_os_str().to_string_lossy(), match_options)
                })
        });
    let mut files = Vec::new();
    for entry in walker {
        let entry =
            entry.map_err(|error| MsError::Import(format!("Cannot enumerate input: {error}")))?;
        if entry.file_type().is_dir() || is_import_output(entry.path()) {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(&input_root)
            .map_err(|_| MsError::Import("batch source escaped the input directory".to_string()))?;
        if pattern.matches_path_with(relative, match_options) {
            files.push(entry.into_path());
        }
    }
    files.sort();
    if files.is_empty() {
        return Err(MsError::Import(format!(
            "No source files matching '{}' in {} (generated .skill files and the output subtree are excluded)",
            args.pattern,
            input_root.display()
        )));
    }
    Ok(BatchSources {
        input_root,
        output_root,
        files,
    })
}

fn prepare_batch_entry(
    ctx: &AppContext,
    args: &ImportArgs,
    sources: &BatchSources,
    source: &Path,
) -> BatchEntry {
    let mut report = BatchFileReport {
        source: source.display().to_string(),
        success: false,
        written: false,
        indexed: args.index.then_some(false),
        output: None,
        skill_id: None,
        stats: None,
        lint: ImportLintReport::default(),
        error: None,
    };
    let mut prepare = || -> Result<PreparedImport> {
        let relative = source
            .strip_prefix(&sources.input_root)
            .map_err(|_| MsError::Import("batch source escaped the input directory".to_string()))?;
        let output_relative = import_output_path(relative, args.skill_format)?;
        report.output = Some(
            sources
                .output_root
                .join(&output_relative)
                .display()
                .to_string(),
        );
        validate_source(&sources.input_root, relative)?;
        let content = std::fs::read_to_string(source)?;
        let blocks = ContentParser::new().parse_with_format(&content, args.format.into());
        if blocks.is_empty() {
            return Err(MsError::Import("No content blocks found".to_string()));
        }
        let parse_stats = ParseStats::from_blocks(&blocks);
        if parse_stats.avg_confidence < args.min_confidence {
            return Err(MsError::Import(format!(
                "Low average confidence ({:.2})",
                parse_stats.avg_confidence
            )));
        }
        let mut hints = build_hints(args);
        hints.source_filename = Some(
            relative
                .with_extension("")
                .to_str()
                .ok_or_else(|| {
                    MsError::Import(
                        "source filename must be valid UTF-8 to infer a stable skill ID"
                            .to_string(),
                    )
                })?
                .to_string(),
        );
        let generator = SkillGenerator::with_config(GeneratorConfig {
            min_confidence: args.min_confidence,
            unknown_handling: UnknownHandling::AddToContext,
            infer_metadata: true,
            deduplicate: true,
        });
        let mut generated = generator.generate(blocks, &hints);
        report.lint = lint_import(args, &mut generated)?;
        report.skill_id = Some(generated.skill.metadata.id.clone());
        report.stats = Some(generated.stats.clone());
        // Capture the identity even if its output is already occupied, so
        // another member cannot take that ID while this source is refused.
        let output_path = validate_destination(&sources.output_root, &output_relative)?;
        validate_import_target(ctx, args, &generated.skill.metadata.id, &output_path)?;
        if report.lint.lint_passed == Some(false) {
            return Err(MsError::ValidationFailed(
                "import failed lint validation".to_string(),
            ));
        }
        Ok(PreparedImport {
            generated,
            output_path,
        })
    };
    let prepared = match prepare() {
        Ok(prepared) => Some(prepared),
        Err(error) => {
            report.error = Some(error.to_string());
            None
        }
    };
    BatchEntry { report, prepared }
}

fn reject_batch_collisions(entries: &mut [BatchEntry]) {
    let mut outputs: HashMap<String, Vec<usize>> = HashMap::new();
    let mut identities: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(output) = &entry.report.output {
            outputs.entry(output.clone()).or_default().push(index);
        }
        if let Some(id) = &entry.report.skill_id {
            identities.entry(id.clone()).or_default().push(index);
        }
    }
    for (kind, groups) in [("output path", outputs), ("skill ID", identities)] {
        for (value, indexes) in groups {
            if indexes.len() < 2 {
                continue;
            }
            let sources: Vec<_> = indexes
                .iter()
                .map(|index| entries[*index].report.source.clone())
                .collect();
            let error = format!(
                "Conflicting {kind} '{value}' for {}; no member of this collision is imported",
                sources.join(", ")
            );
            for index in indexes {
                let entry = &mut entries[index];
                entry.report.error = Some(match entry.report.error.take() {
                    Some(previous) => format!("{previous}; {error}"),
                    None => error.clone(),
                });
                entry.prepared = None;
            }
        }
    }
}

// =============================================================================
// HELPERS
// =============================================================================

fn import_output_path(source: &Path, format: SkillFormat) -> Result<PathBuf> {
    if source.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(MsError::Import(
            "source must be relative to the import directory".to_string(),
        ));
    }
    let mut filename = source
        .file_stem()
        .ok_or_else(|| MsError::Import("source must have a filename".to_string()))?
        .to_os_string();
    filename.push(match format {
        SkillFormat::Markdown => ".skill.md",
        SkillFormat::Yaml => ".skill.yaml",
        SkillFormat::Toml => ".skill.toml",
    });
    Ok(source.with_file_name(filename))
}

fn is_import_output(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            [".skill.md", ".skill.yaml", ".skill.yml", ".skill.toml"]
                .iter()
                .any(|suffix| name.ends_with(*suffix))
        })
}

/// Roots are resolved once during planning. Recheck their identity and every
/// descendant before publication, so a symlink cannot redirect an import.
fn checked_import_path(root: &Path, relative: &Path) -> Result<PathBuf> {
    if super::build::publication::resolve_output(root)? != root {
        return Err(MsError::Import(format!(
            "import directory changed or was replaced by a symlink: {}",
            root.display()
        )));
    }
    match std::fs::symlink_metadata(root) {
        Ok(metadata) if !metadata.is_dir() || metadata.is_symlink() => {
            return Err(MsError::Import(format!(
                "not an ordinary directory: {}",
                root.display()
            )));
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let mut current = root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        match component {
            Component::CurDir => continue,
            Component::Normal(name) => current.push(name),
            _ => {
                return Err(MsError::Import(
                    "import path escapes its directory".to_string(),
                ));
            }
        }
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_symlink() => {
                return Err(MsError::Import(format!(
                    "refusing symlink in import path: {}",
                    current.display()
                )));
            }
            Ok(metadata) if components.peek().is_some() && !metadata.is_dir() => {
                return Err(MsError::Import(format!(
                    "not a directory: {}",
                    current.display()
                )));
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }
    if current == root {
        return Err(MsError::Import("import requires a filename".to_string()));
    }
    Ok(current)
}

fn validate_destination(root: &Path, relative: &Path) -> Result<PathBuf> {
    let destination = checked_import_path(root, relative)?;
    match std::fs::symlink_metadata(&destination) {
        Ok(_) => Err(MsError::Import(format!(
            "output already exists: {}; choose a new --output path, existing files are never replaced",
            destination.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(destination),
        Err(error) => Err(error.into()),
    }
}

fn validate_source(root: &Path, relative: &Path) -> Result<()> {
    let source = checked_import_path(root, relative)?;
    if !std::fs::metadata(&source)?.is_file() {
        return Err(MsError::Import(format!(
            "source is not an ordinary file: {}",
            source.display()
        )));
    }
    Ok(())
}

fn validate_import_target(
    ctx: &AppContext,
    args: &ImportArgs,
    id: &str,
    output: &Path,
) -> Result<()> {
    let archive = ctx.git.root().canonicalize()?;
    if super::build::publication::resolve_output(output)?.starts_with(archive) {
        return Err(MsError::Import(
            "import output cannot be inside the managed archive; choose an external --output and use --index".to_string(),
        ));
    }
    let package = ctx
        .git
        .skill_path(id)
        .ok_or_else(|| MsError::Import(format!("invalid imported skill ID: {id}")))?;
    if args.index {
        let package_exists = match std::fs::symlink_metadata(package) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        if package_exists || ctx.db.get_skill(id)?.is_some() {
            return Err(MsError::Import(format!(
                "skill ID '{id}' already exists; use a new ID or edit the existing skill instead of replacing it with an import"
            )));
        }
    }
    Ok(())
}

fn lint_import(args: &ImportArgs, generated: &mut GeneratedSkill) -> Result<ImportLintReport> {
    if !args.lint {
        return Ok(ImportLintReport::default());
    }
    let mut engine = ValidationEngine::with_defaults();
    for rule in all_rules() {
        engine.register(rule);
    }
    // Fix warning-level diagnostics too; a passed validation can still have
    // useful fixes such as trailing whitespace or a missing language tag.
    let fixes = if args.fix {
        Some(engine.auto_fix(&mut generated.skill)?)
    } else {
        None
    };
    let result = engine.validate(&generated.skill);
    Ok(ImportLintReport {
        lint_passed: Some(result.passed),
        lint_errors: Some(result.error_count()),
        lint_warnings: Some(result.warning_count()),
        lint_fixes_applied: fixes.as_ref().map(|result| result.fixed_count()),
        lint_all_fixes_succeeded: fixes.as_ref().map(|result| result.all_succeeded()),
        lint_diagnostics: Some(result.diagnostics),
    })
}

fn show_lint_report(report: &ImportLintReport) {
    if let Some(diagnostics) = &report.lint_diagnostics {
        for diagnostic in diagnostics {
            println!(
                "  {} [{}]: {}",
                diagnostic.severity, diagnostic.rule_id, diagnostic.message
            );
        }
    }
    if let Some(count) = report.lint_fixes_applied {
        println!("  Applied {count} lint fixes");
    }
}

/// Publish a complete file without ever replacing a competing writer's output.
fn write_new_output(root: &Path, path: &Path, contents: &[u8], written: &mut bool) -> Result<()> {
    use std::io::Write;
    *written = false;
    let relative = path
        .strip_prefix(root)
        .map_err(|_| MsError::Import("output escaped its planned directory".to_string()))?;
    validate_destination(root, relative)?;
    let parent = path
        .parent()
        .ok_or_else(|| MsError::Import("output has no parent".to_string()))?;
    std::fs::create_dir_all(parent)?;
    validate_destination(root, relative)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(contents)?;
    temporary.as_file().sync_all()?;
    validate_destination(root, relative)?;
    temporary.persist_noclobber(path).map_err(|error| {
        MsError::Import(format!(
            "Could not publish new output {} without replacing an existing file: {}",
            path.display(),
            error.error
        ))
    })?;
    *written = true;
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// Publish one import and all derived views under the same writer lock.
/// Batch mode remains per-file: a failed file does not roll back earlier imports.
fn publish_import(
    ctx: &AppContext,
    args: &ImportArgs,
    generated: &GeneratedSkill,
    output_root: &Path,
    output_path: &Path,
    written: &mut bool,
) -> Result<()> {
    let _lock = if args.index {
        ctx.require_writable_search()?;
        Some(crate::storage::GlobalLock::acquire(&ctx.ms_root)?)
    } else {
        None
    };
    let transaction = if args.index {
        let transaction =
            crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?;
        transaction.recover()?;
        Some(transaction)
    } else {
        None
    };
    validate_import_target(ctx, args, &generated.skill.metadata.id, output_path)?;
    let output_content = format_skill(generated, args.skill_format)?;
    write_new_output(output_root, output_path, output_content.as_bytes(), written)?;
    if let Some(transaction) = transaction {
        let index_result = transaction
            .write_skill_with_layer(&generated.skill, crate::core::SkillLayer::Project)
            .and_then(|()| {
                // Refresh embeddings and resolution caches and acknowledge the
                // durable search-recovery journal after canonical publication.
                super::index::refresh_published_skill(
                    ctx,
                    std::slice::from_ref(&generated.skill.metadata.id),
                )
            });
        if let Err(error) = index_result {
            return Err(MsError::Import(format!(
                "output was saved to {}, but registry/search publication failed: {error}",
                output_path.display()
            )));
        }
    }
    Ok(())
}

fn build_hints(args: &ImportArgs) -> ImportHints {
    ImportHints {
        suggested_id: args.id.clone(),
        suggested_name: args.name.clone(),
        source_filename: args
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(String::from),
        domain: args.domain.clone(),
        tags: args.tags.clone().unwrap_or_default(),
    }
}

fn show_classification_preview(blocks: &[ContentBlock], verbose_signals: bool) {
    let mut layout = HumanLayout::new();
    layout.title("Classification Preview");

    let parse_stats = ParseStats::from_blocks(blocks);
    layout.kv(
        "High-Confidence Blocks",
        &format!(
            "{}/{} (avg {:.2})",
            parse_stats.high_confidence_count, parse_stats.total_blocks, parse_stats.avg_confidence
        ),
    );

    // Group by type
    let mut by_type: HashMap<ContentBlockType, Vec<&ContentBlock>> = HashMap::new();
    for block in blocks {
        by_type.entry(block.block_type).or_default().push(block);
    }

    // Display counts
    let type_order = [
        (ContentBlockType::Rule, "📋 Rules"),
        (ContentBlockType::Example, "💡 Examples"),
        (ContentBlockType::Pitfall, "⚠️  Pitfalls"),
        (ContentBlockType::Checklist, "✓  Checklist"),
        (ContentBlockType::Context, "📝 Context"),
        (ContentBlockType::Metadata, "🏷️  Metadata"),
        (ContentBlockType::Unknown, "❓ Unknown"),
    ];

    for (block_type, label) in type_order {
        if let Some(type_blocks) = by_type.get(&block_type) {
            let avg_conf: f32 =
                type_blocks.iter().map(|b| b.confidence).sum::<f32>() / type_blocks.len() as f32;
            layout.kv(
                label,
                &format!(
                    "{} blocks (avg confidence: {:.2})",
                    type_blocks.len(),
                    avg_conf
                ),
            );
            if verbose_signals {
                for b in type_blocks {
                    let sigs: Vec<_> = b
                        .signals
                        .iter()
                        .map(|s| format!("{} ({:.2})", s.name, s.weight))
                        .collect();
                    layout.bullet(&format!(
                        "[conf {:.2}] \"{}\" -> signals: [{}]",
                        b.confidence,
                        b.preview(45),
                        sigs.join(", ")
                    ));
                }
            }
        }
    }

    emit_human(layout);
}

fn show_generation_warnings(warnings: &[Warning]) {
    if warnings.is_empty() {
        return;
    }

    let mut layout = HumanLayout::new();
    layout.section("Warnings");

    for warning in warnings {
        layout.bullet(&format_warning(warning));
    }

    emit_human(layout);
}

fn show_suggestions(suggestions: &[Suggestion]) {
    if suggestions.is_empty() {
        return;
    }

    let mut layout = HumanLayout::new();
    layout.section("Suggestions");

    for suggestion in suggestions {
        layout.bullet(&format_suggestion(suggestion));
    }

    emit_human(layout);
}

fn show_generation_stats(stats: &ImportStats) {
    let mut layout = HumanLayout::new();
    layout.section("Generation Statistics");
    layout.kv("Total blocks", &stats.total_blocks.to_string());
    layout.kv("Rules", &stats.rules_count.to_string());
    layout.kv("Examples", &stats.examples_count.to_string());
    layout.kv("Pitfalls", &stats.pitfalls_count.to_string());
    layout.kv("Checklist", &stats.checklist_count.to_string());
    layout.kv("Context", &stats.context_count.to_string());
    layout.kv("Unknown", &stats.unknown_count.to_string());
    layout.kv("Avg confidence", &format!("{:.2}", stats.avg_confidence));
    if stats.low_confidence_skipped > 0 {
        layout.kv(
            "Skipped (low conf)",
            &stats.low_confidence_skipped.to_string(),
        );
    }
    if stats.duplicates_skipped > 0 {
        layout.kv("Skipped (dupes)", &stats.duplicates_skipped.to_string());
    }
    emit_human(layout);
}

fn format_warning(warning: &Warning) -> String {
    match warning {
        Warning::LowConfidence {
            content_preview,
            confidence,
        } => {
            format!(
                "Low confidence ({:.2}): \"{}\"",
                confidence, content_preview
            )
        }
        Warning::Discarded {
            content_preview,
            reason,
        } => {
            format!("Discarded: \"{}\" - {}", content_preview, reason)
        }
        Warning::Duplicate { content_preview } => {
            format!("Duplicate: \"{}\"", content_preview)
        }
        Warning::MissingContent { expected } => {
            format!("Missing: {}", expected)
        }
    }
}

fn format_suggestion(suggestion: &Suggestion) -> String {
    match suggestion {
        Suggestion::ClassifyBlock {
            content_preview,
            likely_types,
        } => {
            let types: Vec<_> = likely_types.iter().map(|t| t.as_str()).collect();
            format!(
                "Review classification for \"{}\": likely {}",
                content_preview,
                types.join(" or ")
            )
        }
        Suggestion::ReviewMetadata {
            field,
            inferred_value,
        } => {
            format!("Review inferred {}: \"{}\"", field, inferred_value)
        }
    }
}

fn format_skill(generated: &GeneratedSkill, format: SkillFormat) -> Result<String> {
    match format {
        SkillFormat::Markdown => Ok(compile_markdown(&generated.skill)),
        SkillFormat::Yaml => Ok(serde_yaml::to_string(&generated.skill)?),
        SkillFormat::Toml => toml::to_string_pretty(&generated.skill).map_err(|error| {
            MsError::Serialization(format!("Cannot serialize imported skill as TOML: {error}"))
        }),
    }
}

// =============================================================================
// JSON OUTPUT TYPES
// =============================================================================

#[derive(Serialize)]
struct BlockSignalSummary {
    block_type: String,
    confidence: f32,
    preview: String,
    signals: Vec<String>,
}

#[derive(Serialize)]
struct ImportReport {
    status: &'static str,
    source: String,
    output: String,
    written: bool,
    stats: ImportStats,
    metadata: ImportedMetadata,
    warnings: Vec<String>,
    suggestions: Vec<String>,
    #[serde(flatten)]
    lint: ImportLintReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    indexed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    classification_signals: Option<Vec<BlockSignalSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Default, Serialize)]
struct ImportLintReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    lint_passed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lint_errors: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lint_warnings: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lint_fixes_applied: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lint_all_fixes_succeeded: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lint_diagnostics: Option<Vec<Diagnostic>>,
}

#[derive(Serialize)]
struct ImportedMetadata {
    id: String,
    name: String,
    description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    domain: Option<String>,
    tags: Vec<String>,
}

#[derive(Serialize)]
struct BatchReport {
    status: &'static str,
    dry_run: bool,
    total: usize,
    imported: usize,
    ready: usize,
    skipped: usize,
    files: Vec<BatchFileReport>,
}

#[derive(Serialize)]
struct BatchFileReport {
    source: String,
    success: bool,
    written: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    indexed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skill_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stats: Option<ImportStats>,
    #[serde(flatten)]
    lint: ImportLintReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

// =============================================================================
// TESTS
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn batch_args(path: &Path) -> ImportArgs {
        ImportArgs {
            path: path.to_path_buf(),
            batch: true,
            output: None,
            format: InputFormat::Plaintext,
            skill_format: SkillFormat::Markdown,
            non_interactive: true,
            lint: false,
            fix: false,
            index: false,
            min_confidence: 0.0,
            id: None,
            name: None,
            domain: None,
            tags: None,
            pattern: "**/*.txt".to_string(),
            verbose_signals: false,
            dry_run: false,
        }
    }

    #[test]
    fn import_paths_preserve_relative_directories_and_selected_format() {
        for (format, expected) in [
            (SkillFormat::Markdown, "nested/日本語.skill.md"),
            (SkillFormat::Yaml, "nested/日本語.skill.yaml"),
            (SkillFormat::Toml, "nested/日本語.skill.toml"),
        ] {
            assert_eq!(
                import_output_path(Path::new("nested/日本語.txt"), format).unwrap(),
                PathBuf::from(expected)
            );
        }
        assert!(import_output_path(Path::new("../escape.txt"), SkillFormat::Markdown).is_err());
        assert!(import_output_path(Path::new("/absolute.txt"), SkillFormat::Markdown).is_err());
    }

    #[test]
    fn batch_discovery_excludes_generated_files_and_nested_output_without_writing() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::create_dir_all(root.join("generated")).unwrap();
        std::fs::write(root.join("root.txt"), "Always keep the root source.").unwrap();
        std::fs::write(
            root.join("nested/source.txt"),
            "Always keep nested sources.",
        )
        .unwrap();
        std::fs::write(root.join("nested/source.skill.md"), "Already generated.").unwrap();
        std::fs::write(
            root.join("generated/unrelated.txt"),
            "Do not reimport outputs.",
        )
        .unwrap();
        let mut args = batch_args(&root);
        args.pattern = "**/*".to_string();
        args.output = Some(root.join("generated"));
        let sources = prepare_batch_sources(&args).unwrap();
        assert_eq!(
            sources.files,
            vec![root.join("nested/source.txt"), root.join("root.txt")]
        );
        args.output = Some(root.join("new-output"));
        let _ = prepare_batch_sources(&args).unwrap();
        assert!(
            !root.join("new-output").exists(),
            "planning must not create outputs"
        );
        args.pattern = "../*.txt".to_string();
        assert!(prepare_batch_sources(&args).is_err());
    }

    #[test]
    fn import_publication_refuses_existing_files_and_competing_writers() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let output = validate_destination(&root, Path::new("nested/output.skill.md")).unwrap();
        let mut written = false;
        write_new_output(&root, &output, b"first complete import", &mut written).unwrap();
        assert!(written);
        assert_eq!(std::fs::read(&output).unwrap(), b"first complete import");
        assert!(write_new_output(&root, &output, b"replacement", &mut written).is_err());
        assert!(!written);
        assert_eq!(std::fs::read(&output).unwrap(), b"first complete import");

        let raced = validate_destination(&root, Path::new("raced.skill.md")).unwrap();
        std::fs::write(&raced, "another writer").unwrap();
        assert!(write_new_output(&root, &raced, b"lost update", &mut written).is_err());
        assert!(!written);
        assert_eq!(std::fs::read(&raced).unwrap(), b"another writer");
        assert!(validate_destination(&root, Path::new("../outside.skill.md")).is_err());
        assert!(validate_destination(&root, Path::new("raced.skill.md/child")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn import_refuses_symlink_sources_destinations_and_redirected_directories() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("source.txt"), "must remain intact").unwrap();
        symlink(outside.path().join("source.txt"), root.join("linked.txt")).unwrap();
        assert!(validate_source(&root, Path::new("linked.txt")).is_err());
        assert!(validate_destination(&root, Path::new("linked.txt")).is_err());
        symlink(outside.path(), root.join("nested")).unwrap();
        assert!(validate_destination(&root, Path::new("nested/new.skill.md")).is_err());
        assert!(!outside.path().join("new.skill.md").exists());
        assert_eq!(
            std::fs::read(outside.path().join("source.txt")).unwrap(),
            b"must remain intact"
        );

        let args = batch_args(&root);
        let sources = prepare_batch_sources(&args).unwrap();
        assert_eq!(
            sources.files,
            vec![root.join("linked.txt")],
            "do not traverse linked directories"
        );
    }

    fn collision_entry(source: &str, output: &str, id: &str) -> BatchEntry {
        BatchEntry {
            report: BatchFileReport {
                source: source.to_string(),
                success: false,
                written: false,
                indexed: Some(false),
                output: Some(output.to_string()),
                skill_id: Some(id.to_string()),
                stats: None,
                lint: ImportLintReport::default(),
                error: None,
            },
            prepared: None,
        }
    }

    #[test]
    fn batch_collision_checks_refuse_every_contender_and_preserve_unrelated_files() {
        let mut entries = vec![
            collision_entry("a.md", "a.skill.md", "one"),
            collision_entry("a.txt", "a.skill.md", "two"),
            collision_entry("nested/b.txt", "nested/b.skill.md", "two"),
            collision_entry("c.txt", "c.skill.md", "three"),
        ];
        reject_batch_collisions(&mut entries);
        assert!(
            entries[0]
                .report
                .error
                .as_ref()
                .unwrap()
                .contains("output path")
        );
        let shared = entries[1].report.error.as_ref().unwrap();
        assert!(shared.contains("output path") && shared.contains("skill ID"));
        assert!(
            entries[2]
                .report
                .error
                .as_ref()
                .unwrap()
                .contains("skill ID")
        );
        assert!(entries[3].report.error.is_none());
    }

    #[test]
    fn import_lint_preserves_blocking_errors_while_fixing_warnings() {
        let mut args = batch_args(Path::new("."));
        args.lint = true;
        let blocks = ContentParser::new().parse_with_format(
            "Always validate changes before publication.",
            ImportFormatHint::Plaintext,
        );
        let mut generated = SkillGenerator::new().generate(
            blocks,
            &ImportHints {
                suggested_id: Some("lint-import".to_string()),
                suggested_name: Some("Lint import".to_string()),
                ..Default::default()
            },
        );
        generated.skill.metadata.id.clear();
        generated.skill.metadata.description.clear();
        let failed = lint_import(&args, &mut generated).unwrap();
        assert_eq!(failed.lint_passed, Some(false));
        assert!(failed.lint_errors.unwrap() > 0);
        assert!(
            failed
                .lint_diagnostics
                .unwrap()
                .iter()
                .any(|diagnostic| { diagnostic.severity == crate::lint::Severity::Error })
        );
        args.fix = true;
        let fixed = lint_import(&args, &mut generated).unwrap();
        assert!(fixed.lint_fixes_applied.unwrap() > 0);
        assert!(!generated.skill.metadata.description.is_empty());
        assert_eq!(
            fixed.lint_passed,
            Some(false),
            "fixes must not hide an unfixable missing ID"
        );
        generated.skill.metadata.id = "lint-import".to_string();
        generated.skill.metadata.description.clear();
        args.fix = false;
        let warnings = lint_import(&args, &mut generated).unwrap();
        assert_eq!(warnings.lint_passed, Some(true));
        assert!(warnings.lint_warnings.unwrap() > 0);
        args.fix = true;
        let fixed = lint_import(&args, &mut generated).unwrap();
        assert_eq!(fixed.lint_passed, Some(true));
        assert!(
            fixed.lint_fixes_applied.unwrap() > 0,
            "fix warnings even when validation already passed"
        );
        let document = format_skill(&generated, SkillFormat::Yaml).unwrap();
        let recovered: crate::core::SkillSpec = serde_yaml::from_str(&document).unwrap();
        assert_eq!(
            recovered.metadata.description,
            generated.skill.metadata.description
        );
    }

    #[test]
    fn test_format_warning_low_confidence() {
        let warning = Warning::LowConfidence {
            content_preview: "test content".to_string(),
            confidence: 0.25,
        };
        let formatted = format_warning(&warning);
        assert!(formatted.contains("0.25"));
        assert!(formatted.contains("test content"));
    }

    #[test]
    fn test_format_warning_duplicate() {
        let warning = Warning::Duplicate {
            content_preview: "duplicate text".to_string(),
        };
        let formatted = format_warning(&warning);
        assert!(formatted.contains("Duplicate"));
        assert!(formatted.contains("duplicate text"));
    }

    #[test]
    fn test_format_suggestion_classify() {
        let suggestion = Suggestion::ClassifyBlock {
            content_preview: "ambiguous content".to_string(),
            likely_types: vec![ContentBlockType::Rule, ContentBlockType::Context],
        };
        let formatted = format_suggestion(&suggestion);
        assert!(formatted.contains("ambiguous content"));
        assert!(formatted.contains("rule"));
        assert!(formatted.contains("context"));
    }

    #[test]
    fn test_build_hints() {
        let args = ImportArgs {
            path: PathBuf::from("test.md"),
            batch: false,
            output: None,
            format: InputFormat::Auto,
            skill_format: SkillFormat::Markdown,
            non_interactive: true,
            lint: false,
            fix: false,
            index: false,
            min_confidence: 0.3,
            id: Some("my-skill".to_string()),
            name: Some("My Skill".to_string()),
            domain: Some("programming".to_string()),
            tags: Some(vec!["rust".to_string(), "testing".to_string()]),
            pattern: "*".to_string(),
            verbose_signals: false,
            dry_run: false,
        };

        let hints = build_hints(&args);
        assert_eq!(hints.suggested_id, Some("my-skill".to_string()));
        assert_eq!(hints.suggested_name, Some("My Skill".to_string()));
        assert_eq!(hints.domain, Some("programming".to_string()));
        assert!(hints.tags.contains(&"rust".to_string()));
    }
}
