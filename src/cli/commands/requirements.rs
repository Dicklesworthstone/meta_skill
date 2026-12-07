//! ms requirements - Check environment and canonical skill requirements.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;
use colored::Colorize;
use which::which;

use crate::app::AppContext;
use crate::cli::output::OutputFormat;
use crate::core::requirements::{RequirementCheck as SkillCheck, SkillRequirementReport};
use crate::core::resolution::{
    DbSkillRepository, ResolutionWarning, ResolvedSkillSpec, SkillRepository, resolve_full,
    resolve_skill_reference,
};
use crate::core::skill::SkillMetadata;
use crate::error::{MsError, Result};
use crate::storage::sqlite::SkillRecord;

#[derive(Args, Debug)]
pub struct RequirementsArgs {
    /// Skill to check requirements for (optional, checks specific skill deps)
    pub skill: Option<String>,

    /// Output format: text, json
    #[arg(long, default_value = "text")]
    pub format: String,

    /// Check all indexed skills
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, serde::Serialize)]
struct RequirementCheck {
    name: String,
    bin: String,
    path: Option<PathBuf>,
    version: Option<String>,
    required: bool,
    present: bool,
    error: Option<String>,
}

impl RequirementCheck {
    fn new(name: &str, bin: &str, required: bool) -> Self {
        Self {
            name: name.to_string(),
            bin: bin.to_string(),
            path: None,
            version: None,
            required,
            present: false,
            error: None,
        }
    }

    fn check(&mut self) {
        match which(&self.bin) {
            Ok(path) => {
                self.path = Some(path);
                self.present = true;

                // Try to get version
                if let Ok(output) = Command::new(&self.bin).arg("--version").output() {
                    if output.status.success() {
                        let v = String::from_utf8_lossy(&output.stdout).trim().to_string();
                        let clean_v = if v.to_lowercase().starts_with(&self.bin)
                            || v.to_lowercase().starts_with("git version")
                        {
                            v.split_whitespace().last().unwrap_or(&v).to_string()
                        } else {
                            v
                        };
                        self.version = Some(clean_v);
                    }
                }
            }
            Err(e) => {
                self.present = false;
                self.error = Some(e.to_string());
            }
        }
    }
}

pub fn run(ctx: &AppContext, args: &RequirementsArgs) -> Result<()> {
    if let Some(skill_ref) = &args.skill {
        return run_skill_requirements(ctx, args, skill_ref);
    }

    if args.all {
        return run_all_skill_requirements(ctx, args);
    }

    let mut checks = vec![
        RequirementCheck::new("Git Version Control", "git", true),
        RequirementCheck::new("CASS (Context Aware Semantic Search)", "cass", false),
        RequirementCheck::new("Beads Issue Tracker", "bd", false),
        RequirementCheck::new("Ripgrep", "rg", false),
        RequirementCheck::new("Tar Archiver", "tar", true),
    ];

    for check in &mut checks {
        check.check();
    }

    if ctx.output_format != OutputFormat::Human || args.format == "json" {
        return crate::cli::output::emit_json(&checks);
    }

    println!("{}", "System Requirements Check".bold());
    println!("{}", "─".repeat(60));
    println!();

    let mut all_passed = true;
    for check in &checks {
        let status = if check.present {
            "✓".green()
        } else if check.required {
            all_passed = false;
            "✗".red()
        } else {
            "-".yellow()
        };
        let path_str = check.path.as_ref().map_or_else(
            || "Not found".dimmed().to_string(),
            |p| p.to_string_lossy().to_string(),
        );
        let version_str = check
            .version
            .as_ref()
            .map(|v| format!("(v{v})"))
            .unwrap_or_default();

        println!("{} {} {}", status, check.name.bold(), version_str);
        println!("    Bin:  {}", check.bin.cyan());
        println!("    Path: {path_str}");
        if !check.present && !check.required {
            println!("    Note: Optional dependency");
        }
        println!();
    }

    if all_passed {
        println!("\n{} All required dependencies found.", "Success:".green());
    } else {
        println!("\n{} Missing required dependencies.", "Error:".red());
    }
    Ok(())
}

pub(super) struct RequirementCatalog {
    reports: BTreeMap<String, SkillRequirementReport>,
    resolution_errors: Vec<serde_json::Value>,
}

impl RequirementCatalog {
    pub(super) fn all_satisfied(&self) -> bool {
        self.reports.values().all(|report| report.satisfied)
    }

    pub(super) fn to_json(&self) -> serde_json::Value {
        let reports: Vec<_> = self.reports.values().collect();
        let status = if !self.resolution_errors.is_empty() {
            "error"
        } else if self.all_satisfied() {
            "ok"
        } else {
            "unsatisfied"
        };
        serde_json::json!({
            "status": status,
            "total_skills": reports.len(),
            "satisfied_skills": reports.iter().filter(|report| report.satisfied).count(),
            "parse_error_count": self.resolution_errors.len(),
            "parse_errors": self.resolution_errors,
            "skills": reports,
        })
    }
}

fn indexed_records(ctx: &AppContext) -> Result<Vec<SkillRecord>> {
    let mut records = Vec::new();
    loop {
        let batch = ctx.db.list_skills(200, records.len())?;
        if batch.is_empty() {
            return Ok(records);
        }
        records.extend(batch);
    }
}

/// Resolve the committed package, preserving diagnostics that disappear after
/// composition has cleared the raw extends/includes declarations.
fn resolve_record(
    ctx: &AppContext,
    repository: &DbSkillRepository<'_>,
    record: &SkillRecord,
) -> Result<ResolvedSkillSpec> {
    // The legacy repository fallback intentionally accepts permissive Markdown.
    // A diagnostic command must retain its stricter parse checks, but stale
    // compiled text must never override a valid committed canonical package.
    if ctx.git.read_committed_skill(&record.id)?.is_none() {
        if let Some(error) = crate::core::spec_lens::frontmatter_error(&record.body) {
            return Err(MsError::ValidationFailed(format!(
                "failed to parse skill '{}' frontmatter: {error}",
                record.id
            )));
        }
        if !record.metadata_json.trim().is_empty() {
            serde_json::from_str::<SkillMetadata>(&record.metadata_json).map_err(|error| {
                MsError::ValidationFailed(format!(
                    "failed to parse skill '{}' metadata: {error}",
                    record.id
                ))
            })?;
        }
    }
    let spec = repository
        .get(&record.id)?
        .ok_or_else(|| MsError::SkillNotFound(record.id.clone()))?;
    let mut resolved = resolve_full(&spec, repository)?;
    let overlay_context = crate::core::overlay::OverlayContext::from_env();
    crate::core::overlay::apply_overlays_from_dir_with_warnings(
        &mut resolved.spec,
        &ctx.ms_root,
        &overlay_context,
    );
    crate::core::validation::validate_conditional_blocks(&resolved.spec)?;
    Ok(resolved)
}

fn unavailable_report(
    record: &SkillRecord,
    category: &str,
    message: String,
) -> SkillRequirementReport {
    SkillRequirementReport {
        skill_id: record.id.clone(),
        skill_name: record.name.clone(),
        satisfied: false,
        checks: vec![SkillCheck {
            name: format!("{category}:{}", record.id),
            category: category.to_string(),
            required: true,
            satisfied: false,
            message: Some(message),
        }],
    }
}

fn collect_requirement_catalog(ctx: &AppContext, working_dir: &Path) -> Result<RequirementCatalog> {
    let records = indexed_records(ctx)?;
    let repository = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    let mut resolved = HashMap::new();
    let mut blocked = HashSet::new();
    let mut failures = BTreeMap::new();

    for record in &records {
        if record.is_deprecated {
            blocked.insert(record.id.clone());
            failures.insert(
                record.id.clone(),
                unavailable_report(
                    record,
                    "availability",
                    "This indexed skill is deprecated and is not an available provider; check its replacement by ID or alias".into(),
                ),
            );
            continue;
        }
        match resolve_record(ctx, &repository, record) {
            Ok(skill) => {
                let missing: Vec<_> = skill
                    .warnings
                    .iter()
                    .filter_map(|warning| match warning {
                        ResolutionWarning::IncludedSkillNotFound {
                            skill_id,
                            included_by,
                        } => Some(format!(
                            "Included skill '{skill_id}' required by '{included_by}' is missing"
                        )),
                        _ => None,
                    })
                    .collect();
                if !missing.is_empty() {
                    blocked.insert(record.id.clone());
                    failures.insert(
                        record.id.clone(),
                        unavailable_report(record, "composition", missing.join("; ")),
                    );
                }
                resolved.insert(record.id.clone(), skill);
            }
            Err(error) => {
                blocked.insert(record.id.clone());
                failures.insert(
                    record.id.clone(),
                    unavailable_report(record, "resolution", error.to_string()),
                );
            }
        }
    }

    // A permissively parsed legacy parent must not make a child appear valid
    // after the parent's own diagnostic has rejected its package. Propagate
    // unavailable composition sources before computing capability availability.
    loop {
        let mut newly_blocked = Vec::new();
        for record in &records {
            if blocked.contains(&record.id) {
                continue;
            }
            if let Some(skill) = resolved.get(&record.id) {
                let unavailable = skill
                    .inheritance_chain
                    .iter()
                    .chain(&skill.included_from)
                    .find(|source| *source != &record.id && blocked.contains(*source));
                if let Some(source) = unavailable {
                    newly_blocked.push((
                        record.id.clone(),
                        unavailable_report(
                            record,
                            "composition",
                            format!("Composition source '{source}' is unavailable; check its requirements report"),
                        ),
                    ));
                }
            }
        }
        if newly_blocked.is_empty() {
            break;
        }
        for (id, report) in newly_blocked {
            blocked.insert(id.clone());
            failures.insert(id, report);
        }
    }

    // Share the loader's canonical alias ownership, inherited metadata, and
    // fixed-point removal of providers with unmet prerequisites. In particular,
    // an unavailable skill named "git" must not fall back to the git executable.
    let prepared = super::load::prepare_requirement_catalog(ctx, records, &blocked)?;
    let mut reports: BTreeMap<_, _> = prepared.reports.into_iter().collect();
    reports.extend(failures);

    for (id, skill) in resolved {
        if blocked.contains(&id) {
            continue;
        }
        if let Some(report) = reports.get_mut(&id) {
            // Hard requirements above are authoritative. Preserve optional
            // context checks and gated version diagnostics for binaries already
            // recognized as available tools. Catalog-owned names never reach
            // the executable fallback in this diagnostic pass.
            let mut context_spec = skill.spec;
            context_spec.metadata.requires = report
                .checks
                .iter()
                .filter(|check| check.required && check.satisfied && check.category == "tool")
                .map(|check| {
                    format!(
                        "tool:{}",
                        check.name.strip_prefix("tool:").unwrap_or(&check.name)
                    )
                })
                .collect();
            context_spec.metadata.platforms.clear();
            context_spec.extends = None;
            context_spec.includes.clear();
            let context_report = crate::core::requirements::check_skill_requirements_in_dir(
                &context_spec,
                &HashSet::new(),
                working_dir,
            );
            for check in context_report.checks {
                if !check.required {
                    report.checks.push(check);
                } else if let Some(original) = report.checks.iter_mut().find(|original| {
                    original.category == "tool"
                        && original
                            .name
                            .strip_prefix("tool:")
                            .unwrap_or(&original.name)
                            == check.name.strip_prefix("tool:").unwrap_or(&check.name)
                }) {
                    original.message = check.message;
                }
            }
        }
    }

    let resolution_errors = reports
        .values()
        .flat_map(|report| {
            report
                .checks
                .iter()
                .filter(|check| {
                    check.required
                        && !check.satisfied
                        && matches!(check.category.as_str(), "resolution" | "composition")
                })
                .map(|check| {
                    serde_json::json!({
                        "skill_id": report.skill_id,
                        "error": check.message,
                    })
                })
        })
        .collect();
    Ok(RequirementCatalog {
        reports,
        resolution_errors,
    })
}

fn finish_report(satisfied: bool, json_output: bool, message: String) -> Result<()> {
    if satisfied {
        Ok(())
    } else if json_output {
        Err(MsError::ReportedValidationFailed(message))
    } else {
        Err(MsError::ValidationFailed(message))
    }
}

/// Build the canonical report without writing stdout or recording a load.
pub(super) fn inspect_skill(
    ctx: &AppContext,
    skill_ref: &str,
    working_dir: &Path,
) -> Result<(SkillRequirementReport, Vec<String>)> {
    let reference = resolve_skill_reference(&ctx.db, skill_ref)?
        .ok_or_else(|| MsError::SkillNotFound(format!("skill not found: {skill_ref}")))?;
    let mut catalog = collect_requirement_catalog(ctx, working_dir)?;
    let report = catalog.reports.remove(&reference.skill.id).ok_or_else(|| {
        MsError::ValidationFailed(format!(
            "requirement report missing for indexed skill '{}'",
            reference.skill.id
        ))
    })?;
    Ok((report, reference.warnings))
}

pub(super) fn inspect_all(ctx: &AppContext, working_dir: &Path) -> Result<RequirementCatalog> {
    let catalog = collect_requirement_catalog(ctx, working_dir)?;
    if catalog.reports.is_empty() {
        return Err(MsError::ValidationFailed(
            "no indexed skills found to check requirements".to_string(),
        ));
    }
    Ok(catalog)
}

fn run_skill_requirements(
    ctx: &AppContext,
    args: &RequirementsArgs,
    skill_ref: &str,
) -> Result<()> {
    let (report, warnings) = inspect_skill(ctx, skill_ref, &std::env::current_dir()?)?;
    let json_output = ctx.output_format != OutputFormat::Human || args.format == "json";
    if json_output {
        crate::cli::output::emit_json(&report)?;
    } else {
        for warning in &warnings {
            eprintln!("Warning: {warning}");
        }
        print_skill_report(&report);
    }
    finish_report(
        report.satisfied,
        json_output,
        format!("requirements are not satisfied for '{}'", report.skill_id),
    )
}

fn run_all_skill_requirements(ctx: &AppContext, args: &RequirementsArgs) -> Result<()> {
    let catalog = inspect_all(ctx, &std::env::current_dir()?)?;
    let all_satisfied = catalog.all_satisfied();
    let json_output = ctx.output_format != OutputFormat::Human || args.format == "json";

    if json_output {
        crate::cli::output::emit_json(&catalog.to_json())?;
    } else {
        println!("{}", "All Indexed Skills Requirements Check".bold());
        println!("{}", "─".repeat(60));
        println!();
        for report in catalog.reports.values() {
            print_skill_report(report);
            println!();
        }
    }
    finish_report(
        all_satisfied,
        json_output,
        "one or more indexed skills have unsatisfied requirements".into(),
    )
}

fn print_skill_report(report: &SkillRequirementReport) {
    let status = if report.satisfied {
        "✓".green()
    } else {
        "✗".red()
    };
    println!(
        "{} {} ({})",
        status,
        report.skill_name.bold(),
        report.skill_id.cyan()
    );
    if report.checks.is_empty() {
        println!("    No explicit requirements declared.");
        return;
    }
    for check in &report.checks {
        let icon = if check.satisfied {
            "✓".green()
        } else if check.required {
            "✗".red()
        } else {
            "-".yellow()
        };
        let msg = check.message.as_deref().unwrap_or("");
        println!("    {icon} [{}] {}: {msg}", check.category, check.name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{Parser, Subcommand};

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        cmd: TestCommand,
    }

    #[derive(Subcommand)]
    enum TestCommand {
        Requirements(RequirementsArgs),
    }

    #[test]
    fn parse_requirements_defaults() {
        let parsed = TestCli::parse_from(["test", "requirements"]);
        let TestCommand::Requirements(args) = parsed.cmd;
        assert!(args.skill.is_none());
        assert_eq!(args.format, "text");
        assert!(!args.all);
    }

    #[test]
    fn unsatisfied_json_report_preserves_nonzero_status_without_a_second_document() {
        assert!(matches!(
            finish_report(false, true, "missing tool".into()),
            Err(MsError::ReportedValidationFailed(_))
        ));
        assert!(matches!(
            finish_report(false, false, "missing tool".into()),
            Err(MsError::ValidationFailed(_))
        ));
        assert!(finish_report(true, true, String::new()).is_ok());
    }
}
