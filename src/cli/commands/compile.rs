//! Compile a standalone canonical skill without opening an index or archive.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::{Args, ValueEnum};
use serde::Serialize;
use serde_json::json;

use crate::cli::output::{OutputFormat, emit_json_for_format};
use crate::core::SkillSpec;
use crate::core::recovery::write_source_files;
use crate::core::slicing::project_sections;
use crate::core::spec_lens::{compile_markdown, markdown_body, slugify};
use crate::core::validation::parse_canonical_spec;
use crate::error::{MsError, Result};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompileTarget {
    /// Canonical meta_skill Markdown with full package metadata
    #[default]
    GenericMd,
    /// Claude Code SKILL.md
    Claude,
    /// OpenAI Codex SKILL.md
    Openai,
    /// Cursor project rule (.mdc)
    Cursor,
}

#[derive(Args, Debug)]
pub struct CompileArgs {
    /// Path to skill.spec.json
    pub spec: PathBuf,

    /// Document format
    #[arg(long, value_enum, default_value = "generic-md")]
    pub target: CompileTarget,

    /// Evaluate conditional blocks for an agent export against this project
    #[arg(long, value_name = "DIR")]
    pub context_dir: Option<PathBuf>,

    /// Destination file (default: write the document to stdout)
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,
}

pub fn run(format: OutputFormat, args: &CompileArgs) -> Result<()> {
    let raw = std::fs::read_to_string(&args.spec)
        .map_err(|err| MsError::InvalidSkill(format!("read {}: {err}", args.spec.display())))?;
    let spec = parse_canonical_spec(&args.spec, &raw)?;
    let document = render(&spec, args.target, args.context_dir.as_deref())?;
    if let Some(out) = &args.out {
        if out.try_exists()? && out.canonicalize()? == args.spec.canonicalize()? {
            return Err(MsError::ValidationFailed(
                "output would overwrite the input specification".into(),
            ));
        }
        write_source_files(&[(std::path::absolute(out)?, document.as_bytes())])?;
    }
    if matches!(format, OutputFormat::Human | OutputFormat::Plain) {
        if args.out.is_none() {
            io::stdout().lock().write_all(document.as_bytes())?;
        }
        return Ok(());
    }
    let mut report = json!({
        "status": "ok",
        "skill_id": spec.metadata.id,
        "target": args.target,
        "bytes": document.len()
    });
    if let Some(path) = &args.out {
        report["output"] = json!(path);
    } else {
        report["markdown"] = json!(document);
    }
    emit_json_for_format(&report, format)
}

fn render(spec: &SkillSpec, target: CompileTarget, working_dir: Option<&Path>) -> Result<String> {
    if target == CompileTarget::GenericMd {
        if working_dir.is_some() {
            return Err(MsError::ValidationFailed(
                "--context-dir applies to agent exports; generic-md preserves conditions".into(),
            ));
        }
        return Ok(compile_markdown(spec));
    }
    if spec.has_parent() || spec.has_includes() {
        return Err(MsError::ValidationFailed(
            "resolve inherited and included skills before exporting a standalone agent document"
                .into(),
        ));
    }
    if let Some(dir) = working_dir
        && !dir.is_dir()
    {
        return Err(MsError::ValidationFailed(format!(
            "context directory does not exist: {}",
            dir.display()
        )));
    }
    let description = spec.metadata.description.trim();
    if description.is_empty() {
        return Err(MsError::ValidationFailed(
            "agent exports require a description".into(),
        ));
    }
    let header = if target == CompileTarget::Cursor {
        serde_json::json!({ "description": description, "alwaysApply": false })
    } else {
        let name = slugify(&spec.metadata.id);
        if name.is_empty() || name.len() > 64 || description.chars().count() > 1024 {
            return Err(MsError::ValidationFailed(
                "agent skills require an ID that renders to 1–64 lowercase letters, digits or hyphens and a description of at most 1024 characters".into(),
            ));
        }
        let mut header = json!({ "name": name, "description": description });
        if let Some(license) = &spec.metadata.license {
            header["license"] = json!(license);
        }
        header
    };
    let mut needed_context = false;
    let sections = project_sections(&spec.sections, |predicate| {
        if let Some(dir) = working_dir {
            predicate.evaluate(dir)
        } else {
            needed_context = true;
            false
        }
    });
    if needed_context {
        return Err(MsError::ValidationFailed(
            "conditional blocks in an agent export require --context-dir DIR".into(),
        ));
    }
    let yaml = serde_yaml::to_string(&header)
        .map_err(|err| MsError::ValidationFailed(format!("serialize agent frontmatter: {err}")))?;
    let mut output = format!("---\n{}\n---\n\n", yaml.trim_end());
    if !spec.metadata.platforms.is_empty() {
        output.push_str(&format!(
            "Supported platforms: {}\n\n",
            spec.metadata.platforms.join(", ")
        ));
    }
    if !spec.metadata.requires.is_empty() {
        output.push_str(&format!(
            "Required capabilities: {}\n\n",
            spec.metadata.requires.join(", ")
        ));
    }
    let exported = SkillSpec {
        sections,
        ..spec.clone()
    };
    output.push_str(&markdown_body(&exported));
    Ok(output)
}
