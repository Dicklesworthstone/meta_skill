//! Compile a standalone canonical skill without opening an index or archive.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::{Args, ValueEnum};
use serde::Serialize;
use serde_json::json;

use crate::cli::output::{OutputFormat, emit_json_for_format};
use crate::core::SkillSpec;
use crate::core::recovery::write_source_files;
use crate::core::resolution::{SkillRepository, resolve_full};
use crate::core::skill::SpecLensMapping;
use crate::core::slicing::project_sections;
use crate::core::spec_lens::{
    compile_markdown, compile_with_lens, markdown_body, render_with_lens, slugify,
};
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

    /// Additional canonical spec for an extends/include reference (repeatable)
    #[arg(long, value_name = "FILE")]
    pub with_spec: Vec<PathBuf>,

    /// Evaluate conditional blocks for an agent export against this project
    #[arg(long, value_name = "DIR")]
    pub context_dir: Option<PathBuf>,

    /// Write a JSON map from block IDs to byte ranges in the emitted document
    #[arg(long, value_name = "FILE")]
    pub lens: Option<PathBuf>,

    /// Destination file (default: write the document to stdout)
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,
}

pub fn run(format: OutputFormat, args: &CompileArgs) -> Result<()> {
    let spec = input_spec(args)?;
    let (document, mapping) = render(
        &spec,
        args.target,
        args.context_dir.as_deref(),
        args.lens.is_some(),
    )?;
    let lens_json = mapping
        .as_ref()
        .map(serde_json::to_vec_pretty)
        .transpose()?;
    let mut files = Vec::new();
    if let Some(out) = &args.out {
        files.push((std::path::absolute(out)?, document.as_bytes()));
    }
    if let (Some(lens), Some(bytes)) = (&args.lens, &lens_json) {
        files.push((std::path::absolute(lens)?, bytes.as_slice()));
    }
    let mut destinations = std::collections::HashSet::new();
    for (path, _) in &files {
        let destination = if path.try_exists()? {
            path.canonicalize()?
        } else {
            let name = path.file_name().ok_or_else(|| {
                MsError::ValidationFailed(format!("output needs a filename: {}", path.display()))
            })?;
            path.parent()
                .unwrap_or_else(|| Path::new("."))
                .canonicalize()?
                .join(name)
        };
        if !destinations.insert(destination.clone()) {
            return Err(MsError::ValidationFailed(
                "document and lens need distinct destinations".into(),
            ));
        }
        for input in std::iter::once(&args.spec).chain(&args.with_spec) {
            if input.canonicalize()? == destination {
                return Err(MsError::ValidationFailed(format!(
                    "output would overwrite input specification {}",
                    input.display()
                )));
            }
        }
    }
    write_source_files(&files)?;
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
    if let Some(path) = &args.lens {
        report["lens"] = json!(path);
    }
    emit_json_for_format(&report, format)
}

fn read_spec(path: &Path) -> Result<SkillSpec> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| MsError::InvalidSkill(format!("read {}: {err}", path.display())))?;
    parse_canonical_spec(path, &raw)
}

/// Resolve only from the inputs the caller supplied, including the root for cycle detection.
struct InputSpecs(HashMap<String, SkillSpec>);

impl SkillRepository for InputSpecs {
    fn get(&self, id: &str) -> Result<Option<SkillSpec>> {
        let spec = self.0.get(id).ok_or_else(|| {
            MsError::InvalidSkill(format!(
                "missing referenced skill '{id}'; supply its canonical JSON with --with-spec FILE"
            ))
        })?;
        Ok(Some(spec.clone()))
    }
}

fn input_spec(args: &CompileArgs) -> Result<SkillSpec> {
    let root = read_spec(&args.spec)?;
    if args.with_spec.is_empty()
        && (args.target == CompileTarget::GenericMd || (!root.has_parent() && !root.has_includes()))
    {
        return Ok(root);
    }
    let mut inputs = InputSpecs(HashMap::from([(root.metadata.id.clone(), root.clone())]));
    for path in &args.with_spec {
        let spec = read_spec(path)?;
        if inputs.0.insert(spec.metadata.id.clone(), spec).is_some() {
            return Err(MsError::InvalidSkill(format!(
                "duplicate skill ID supplied by {}",
                path.display()
            )));
        }
    }
    Ok(resolve_full(&root, &inputs)?.spec)
}

fn render(
    spec: &SkillSpec,
    target: CompileTarget,
    working_dir: Option<&Path>,
    with_lens: bool,
) -> Result<(String, Option<SpecLensMapping>)> {
    if target == CompileTarget::GenericMd {
        if working_dir.is_some() {
            return Err(MsError::ValidationFailed(
                "--context-dir applies to agent exports; generic-md preserves conditions".into(),
            ));
        }
        return if with_lens {
            compile_with_lens(spec).map(|(markdown, map)| (markdown, Some(map)))
        } else {
            Ok((compile_markdown(spec), None))
        };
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
    if with_lens {
        render_with_lens(output, &exported).map(|(markdown, map)| (markdown, Some(map)))
    } else {
        output.push_str(&markdown_body(&exported));
        Ok((output, None))
    }
}
