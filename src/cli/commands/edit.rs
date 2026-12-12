//! ms edit - Edit a skill (structured round-trip)

use clap::Args;

use crate::core::recovery::write_source_files;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::app::AppContext;
use crate::cli::commands::resolve_skill_markdown;
use crate::core::spec_lens::compile_markdown;
use crate::core::{SkillEvidenceIndex, SkillMetadata, SkillSpec};
use crate::error::{MsError, Result};
use crate::security::SafetyGate;

#[derive(Args, Debug)]
pub struct EditArgs {
    /// Skill ID or name to edit
    pub skill: String,

    /// Editor to use (default: $EDITOR)
    #[arg(long)]
    pub editor: Option<String>,

    /// Edit metadata only
    #[arg(long)]
    pub meta: bool,

    /// Adopt edits already made to a package's SKILL.md into its canonical spec
    #[arg(long, conflicts_with_all = ["editor", "meta"])]
    pub import_markdown: bool,
}

pub fn run(ctx: &AppContext, args: &EditArgs) -> Result<()> {
    let _lock = crate::storage::GlobalLock::acquire(&ctx.ms_root)?;
    let (skill_md, indexed_id) = resolve_edit_source(ctx, &args.skill)?;
    if args.import_markdown {
        return import_markdown(ctx, &skill_md, indexed_id.as_deref());
    }
    let skill_dir = skill_md
        .parent()
        .ok_or_else(|| crate::error::MsError::Config("invalid skill path".to_string()))?;
    let edit_path = edit_spec_path(skill_dir);
    crate::security::path_policy::deny_symlink_escape(&edit_path, skill_dir)?;

    let raw = std::fs::read_to_string(&skill_md).map_err(|err| {
        crate::error::MsError::Config(format!("read {}: {err}", skill_md.display()))
    })?;
    let (spec, evidence) = read_authoring_source(&skill_md, &raw)?;
    check_source_identity(indexed_id.as_deref(), &spec)?;
    let yaml = if args.meta {
        serde_yaml::to_string(&spec.metadata)
            .map_err(|err| crate::error::MsError::Config(format!("serialize metadata: {err}")))?
    } else {
        serde_yaml::to_string(&spec)
            .map_err(|err| crate::error::MsError::Config(format!("serialize spec: {err}")))?
    };

    if let Some(parent) = edit_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| crate::error::MsError::Config(format!("create edit dir: {err}")))?;
    }
    std::fs::write(&edit_path, yaml).map_err(|err| {
        crate::error::MsError::Config(format!("write {}: {err}", edit_path.display()))
    })?;

    let editor = args
        .editor
        .clone()
        .or_else(|| std::env::var("EDITOR").ok())
        .ok_or_else(|| crate::error::MsError::Config("EDITOR not set".to_string()))?;
    let gate = SafetyGate::from_context(ctx);
    run_editor(&gate, &editor, &edit_path)?;

    let updated_yaml = std::fs::read_to_string(&edit_path).map_err(|err| {
        crate::error::MsError::Config(format!("read {}: {err}", edit_path.display()))
    })?;
    let updated_spec = if args.meta {
        let updated_meta: SkillMetadata = serde_yaml::from_str(&updated_yaml).map_err(|err| {
            crate::error::MsError::ValidationFailed(format!("metadata parse: {err}"))
        })?;
        let mut updated = spec.clone();
        updated.metadata = updated_meta;
        updated
    } else {
        serde_yaml::from_str(&updated_yaml)
            .map_err(|err| crate::error::MsError::ValidationFailed(format!("spec parse: {err}")))?
    };
    publish_skill_change(ctx, &skill_md, &spec, &updated_spec, evidence, None)?;
    record_field_history(skill_dir, &spec, &updated_spec, false)?;
    Ok(())
}

/// Explicit paths select that copy. Indexed IDs and unique names select the
/// source that won layer precedence on the last index, even outside skill roots.
fn resolve_edit_source(ctx: &AppContext, input: &str) -> Result<(PathBuf, Option<String>)> {
    if !super::expand_path(input).try_exists()? {
        let record = if let Some(exact) = ctx.db.get_skill(input)? {
            Some(exact)
        } else {
            let mut matches = ctx.db.get_skills_by_name(input)?;
            if matches.len() > 1 {
                return Err(MsError::ValidationFailed(format!(
                    "multiple indexed skills are named '{input}'; specify an exact ID or path"
                )));
            }
            matches.pop()
        };
        if let Some(skill) = record {
            let path = indexed_authoring_path(ctx, &skill.id)?;
            return Ok((std::path::absolute(path)?, Some(skill.id)));
        }
    }
    Ok((
        std::path::absolute(resolve_skill_markdown(ctx, input)?)?,
        None,
    ))
}

pub(super) fn indexed_authoring_path(ctx: &AppContext, id: &str) -> Result<PathBuf> {
    if let Some((origin, _)) = ctx.db.get_skill_origin(id)? {
        return Ok(PathBuf::from(origin));
    }
    ctx.git
        .skill_path(id)
        .map(|dir| dir.join("SKILL.md"))
        .ok_or_else(|| MsError::SkillNotFound(id.to_owned()))
}

fn check_source_identity(expected: Option<&str>, spec: &SkillSpec) -> Result<()> {
    if let Some(expected) = expected
        && spec.metadata.id != expected
    {
        return Err(MsError::ValidationFailed(format!(
            "the recorded source for '{expected}' now identifies '{}'; re-index before editing by ID",
            spec.metadata.id
        )));
    }
    Ok(())
}

fn import_markdown(ctx: &AppContext, path: &Path, indexed_id: Option<&str>) -> Result<()> {
    use crate::cli::output::{OutputFormat, emit_json_for_format};
    let dir = path
        .parent()
        .ok_or_else(|| MsError::Config("invalid skill path".into()))?;
    if path.file_name().is_none_or(|name| name != "SKILL.md")
        || !dir.join("skill.spec.json").try_exists()?
    {
        return Err(MsError::ValidationFailed(
            "--import-markdown requires a SKILL.md package with a canonical skill.spec.json".into(),
        ));
    }
    crate::security::path_policy::deny_symlink_escape(path, dir)?;
    crate::security::path_policy::deny_symlink_escape(&dir.join(".ms/field_history.jsonl"), dir)?;
    let raw = std::fs::read_to_string(path)?;
    let (before, evidence) = crate::core::validation::formatting_source(path, &raw)?;
    check_source_identity(indexed_id, &before)?;
    let id = &before.metadata.id;
    let indexed_source = ctx.db.skill_came_from(id, path)?
        || ctx.git.skill_path(id).is_some_and(|archive| archive == dir);
    if indexed_source
        && let Some(committed) = ctx.git.read_committed_skill(id)?
        && serde_json::to_value(&committed)? != serde_json::to_value(&before)?
        && raw.replace("\r\n", "\n").trim_end() != compile_markdown(&before).trim_end()
    {
        return Err(MsError::ValidationFailed(
            "both the canonical spec and SKILL.md have changed since indexing; reconcile the two sources before importing".into(),
        ));
    }

    let updated = crate::core::spec_lens::import_markdown_edits(&before, &raw)?;
    let changed = serde_json::to_value(&before)? != serde_json::to_value(&updated)?;
    // Also publish on a retry after the local source write succeeded and the
    // archive/search update failed.
    publish_skill_change(ctx, path, &before, &updated, evidence, None)?;
    record_field_history(dir, &before, &updated, true)?;
    if ctx.output_format == OutputFormat::Human {
        println!(
            "Imported {} into the canonical spec for {id}.",
            path.display()
        );
        Ok(())
    } else {
        emit_json_for_format(
            &serde_json::json!({
                "status": "ok", "skill_id": id, "source": path, "changed": changed,
            }),
            ctx.output_format,
        )
    }
}

/// A loose Markdown file does not own the sidecars in its containing directory.
pub(super) fn read_authoring_source(
    path: &Path,
    markdown: &str,
) -> Result<(SkillSpec, Option<SkillEvidenceIndex>)> {
    if path.file_name().is_some_and(|name| name == "SKILL.md") {
        crate::core::validation::read_skill_package(path, markdown)
    } else {
        crate::core::validation::parse_skill_package(path, markdown, None, None)
    }
}

pub(super) struct Release<'a> {
    pub message: &'a str,
    pub source: Option<&'a crate::storage::release_source::Snapshot>,
}

/// Publish a checked authoring change while the caller holds the global writer lock.
pub(super) fn publish_skill_change(
    ctx: &AppContext,
    skill_md: &Path,
    spec: &SkillSpec,
    updated_spec: &SkillSpec,
    evidence: Option<SkillEvidenceIndex>,
    release: Option<Release<'_>>,
) -> Result<()> {
    let package = skill_md.file_name().is_some_and(|name| name == "SKILL.md");
    let skill_dir = skill_md
        .parent()
        .ok_or_else(|| MsError::Config("invalid skill path".into()))?;
    let existing = ctx.db.get_skill(&spec.metadata.id)?;
    if updated_spec.metadata.id != spec.metadata.id && existing.is_some() {
        return Err(MsError::ValidationFailed(
            "changing the ID of an indexed skill would detach its history".into(),
        ));
    }
    let lens_path = skill_dir.join("spec.lens.json");
    let (formatted, lens_json) = if package && lens_path.try_exists()? {
        crate::security::path_policy::deny_symlink_escape(&lens_path, skill_dir)?;
        let (markdown, lens) = crate::core::spec_lens::compile_with_lens(updated_spec)?;
        (markdown, Some(serde_json::to_string_pretty(&lens)?))
    } else {
        (compile_markdown(updated_spec), None)
    };
    let spec_json = serde_json::to_string_pretty(updated_spec)?;
    let next_evidence = evidence.map(|mut evidence| {
        reconcile_evidence(spec, updated_spec, &mut evidence);
        evidence
    });
    let evidence_json = next_evidence
        .as_ref()
        .map(serde_json::to_string_pretty)
        .transpose()?;
    crate::core::validation::parse_skill_package(
        skill_md,
        &formatted,
        Some(&spec_json),
        evidence_json.as_deref(),
    )?;
    if !package {
        // A standalone Markdown file has no dedicated directory for canonical sidecars.
        crate::core::spec_lens::SpecLens.verify_roundtrip(updated_spec)?;
    }
    if updated_spec.metadata.id != spec.metadata.id
        && ctx.db.get_skill(&updated_spec.metadata.id)?.is_some()
    {
        return Err(MsError::ValidationFailed(
            "edited ID already belongs to an indexed skill".into(),
        ));
    }
    let mut files = vec![(skill_md.to_owned(), formatted.as_bytes())];
    if package {
        files.push((skill_dir.join("skill.spec.json"), spec_json.as_bytes()));
        if let Some(json) = &lens_json {
            files.push((lens_path, json.as_bytes()));
        }
        if let Some(json) = &evidence_json {
            files.push((skill_dir.join("evidence.json"), json.as_bytes()));
        }
    }
    publish_with_source(
        ctx,
        skill_md,
        updated_spec,
        next_evidence.as_ref(),
        release,
        &files,
    )?;
    Ok(())
}

/// Publish an active source through the archive transaction. Returns true when
/// the transaction has also regenerated the caller's Markdown file.
pub(super) fn publish_indexed_skill(
    ctx: &AppContext,
    markdown: &std::path::Path,
    spec: &SkillSpec,
    source_evidence: Option<&SkillEvidenceIndex>,
) -> Result<bool> {
    publish_with_source(ctx, markdown, spec, source_evidence, None, &[])
}

fn publish_with_source(
    ctx: &AppContext,
    markdown: &Path,
    spec: &SkillSpec,
    source_evidence: Option<&SkillEvidenceIndex>,
    release: Option<Release<'_>>,
    files: &[(PathBuf, &[u8])],
) -> Result<bool> {
    let id = &spec.metadata.id;
    let Some(existing) = ctx.db.get_skill(id)? else {
        if release.is_some() {
            return Err(MsError::ValidationFailed(format!(
                "indexed origin changed for {id}"
            )));
        }
        write_source_files(files)?;
        return Ok(false);
    };
    let editing_archive = ctx
        .git
        .skill_path(id)
        .and_then(|dir| dir.join("SKILL.md").canonicalize().ok())
        == Some(markdown.canonicalize()?);
    if !editing_archive
        && ctx.db.get_skill_origin(id)?.is_some()
        && !ctx.db.skill_came_from(id, markdown)?
    {
        if release.is_some() {
            return Err(MsError::ValidationFailed(format!(
                "indexed origin changed for {id}"
            )));
        }
        write_source_files(files)?;
        return Ok(false);
    }
    ctx.require_writable_search()?;
    let tx_mgr =
        crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?;
    tx_mgr.recover()?;
    let layer = match existing.source_layer.to_ascii_lowercase().as_str() {
        "base" | "system" => crate::core::SkillLayer::Base,
        "org" | "global" => crate::core::SkillLayer::Org,
        "user" | "local" | "session" => crate::core::SkillLayer::User,
        _ => crate::core::SkillLayer::Project,
    };
    let mut archived = None;
    if source_evidence.is_none()
        && let (Some(previous), Some(mut evidence)) = (
            ctx.git.read_committed_skill(id)?,
            ctx.git.read_committed_evidence(id)?,
        )
    {
        reconcile_evidence(&previous, spec, &mut evidence);
        archived = Some(evidence);
    }
    // Publishing an external package captures the same companion generation
    // as indexing. The managed archive already owns its immutable snapshot.
    let assets = if !editing_archive && markdown.file_name().is_some_and(|name| name == "SKILL.md")
    {
        Some(crate::core::assets::discover(markdown)?)
    } else {
        None
    };
    if let Some(release) = &release {
        if editing_archive == release.source.is_some() {
            return Err(MsError::ValidationFailed(format!(
                "authoring source changed for {id}"
            )));
        }
    } else if !editing_archive {
        write_source_files(files)?;
    }
    let publication = tx_mgr
        .write_skill_packages_with_message(
            &[(
                spec,
                layer,
                source_evidence.or(archived.as_ref()),
                assets.as_ref(),
            )],
            release.as_ref().map(|r| r.message),
            || match &release {
                Some(Release {
                    source: Some(snapshot),
                    message,
                }) => snapshot.prepare(&ctx.ms_root, &ctx.db, &ctx.git, spec, message, files),
                _ => Ok(()),
            },
        )
        .and_then(|()| {
            if !editing_archive && release.is_some() {
                crate::storage::release_source::recover(&ctx.ms_root, &ctx.db, &ctx.git)?;
            }
            super::index::refresh_published_skill(ctx, std::slice::from_ref(id))
        });
    if editing_archive {
        publication?;
    } else {
        publication.map_err(|error| {
            let recovery = if release.is_some() {
                format!(
                    "Recovery checks the archive commit before updating {}. Inspect skills/by-id/{id} in {} for the released contents. If the release is absent, retry --to {} with the original release notes.",
                    markdown.display(), ctx.git.root().display(), spec.metadata.version
                )
            } else {
                format!("After correcting the cause, run ms edit on {} and save the source unchanged to retry the archive and search updates.", markdown.display())
            };
            MsError::TransactionFailed(format!("could not finish publishing {id}: {error}. {recovery}"))
        })?;
    }
    Ok(editing_archive)
}

/// Keep source references only for instructions whose stable ID, type and content survived.
pub(super) fn reconcile_evidence(
    before: &SkillSpec,
    after: &SkillSpec,
    evidence: &mut SkillEvidenceIndex,
) {
    let old: std::collections::HashMap<_, _> = before
        .sections
        .iter()
        .flat_map(|s| &s.blocks)
        .map(|block| (&block.id, block))
        .collect();
    let new: std::collections::HashMap<_, _> = after
        .sections
        .iter()
        .flat_map(|s| &s.blocks)
        .map(|block| (&block.id, block))
        .collect();
    if old.len() == new.len()
        && old.iter().all(|(id, block)| {
            new.get(id).is_some_and(|other| {
                block.block_type == other.block_type && block.content == other.content
            })
        })
    {
        return;
    }
    evidence.rules.retain(|id, refs| {
        let Some(block) = new.get(id) else {
            return false;
        };
        if old.get(id).is_none_or(|previous| {
            previous.content != block.content || previous.block_type != block.block_type
        }) {
            refs.clear();
        }
        true
    });
    let supported = evidence
        .rules
        .values()
        .filter(|refs| !refs.is_empty())
        .count();
    let count = evidence.rules.values().map(Vec::len).sum::<usize>();
    evidence.coverage.total_rules = new
        .values()
        .filter(|block| {
            block.block_type == crate::core::BlockType::Rule
                || evidence.rules.contains_key(&block.id)
        })
        .count();
    evidence.coverage.rules_with_evidence = supported;
    evidence.coverage.avg_confidence = if count == 0 {
        0.0
    } else {
        evidence
            .rules
            .values()
            .flatten()
            .map(|r| r.confidence)
            .sum::<f32>()
            / count as f32
    };
}

fn edit_spec_path(skill_dir: &std::path::Path) -> PathBuf {
    skill_dir.join(".ms").join("spec_edit.yaml")
}

fn run_editor(gate: &SafetyGate, editor: &str, path: &PathBuf) -> Result<()> {
    // Parse editor string into command and arguments
    // Handle quoted paths for editors with spaces in path
    let (cmd, args) = parse_editor_string(editor)?;

    // Validate the editor executable exists
    let cmd_path = std::path::Path::new(&cmd);
    if !cmd_path.is_absolute() {
        // For relative paths, use which to find the executable
        if which::which(&cmd).is_err() {
            return Err(crate::error::MsError::Config(format!(
                "editor not found: {cmd}"
            )));
        }
    } else if !cmd_path.exists() {
        return Err(crate::error::MsError::Config(format!(
            "editor not found: {cmd}"
        )));
    }

    // Build the command that will actually be executed for safety check
    // This ensures the safety gate sees exactly what we're going to run
    let mut actual_args = args.clone();
    actual_args.push(path.display().to_string());
    let command_str = std::iter::once(cmd.clone())
        .chain(actual_args.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");
    gate.enforce(&command_str, None)?;

    // Execute the editor
    let mut command = Command::new(&cmd);
    for arg in &args {
        command.arg(arg);
    }
    let status = command
        .arg(path)
        .status()
        .map_err(|err| crate::error::MsError::Config(format!("launch editor: {err}")))?;
    if !status.success() {
        return Err(crate::error::MsError::Config(
            "editor exited with error".to_string(),
        ));
    }
    Ok(())
}

/// Parse an editor string into command and arguments.
/// Handles simple quoting for paths with spaces.
fn parse_editor_string(editor: &str) -> Result<(String, Vec<String>)> {
    let editor = editor.trim();
    if editor.is_empty() {
        return Err(crate::error::MsError::Config(
            "empty editor string".to_string(),
        ));
    }

    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quote = false;
    let mut quote_char = '"';

    for ch in editor.chars() {
        match ch {
            '"' | '\'' if !in_quote => {
                in_quote = true;
                quote_char = ch;
            }
            c if c == quote_char && in_quote => {
                in_quote = false;
            }
            ' ' | '\t' if !in_quote => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
            }
            _ => {
                current.push(ch);
            }
        }
    }

    if !current.is_empty() {
        parts.push(current);
    }

    if in_quote {
        return Err(crate::error::MsError::Config(
            "unclosed quote in editor string".to_string(),
        ));
    }

    if parts.is_empty() {
        return Err(crate::error::MsError::Config(
            "empty editor string".to_string(),
        ));
    }

    let cmd = parts.remove(0);
    Ok((cmd, parts))
}

#[derive(serde::Serialize)]
struct FieldHistory {
    field_path: String,
    old_value: Option<serde_json::Value>,
    new_value: serde_json::Value,
    changed_at: String,
    changed_by: String,
}

fn record_field_history(
    skill_dir: &std::path::Path,
    before: &crate::core::SkillSpec,
    after: &crate::core::SkillSpec,
    markdown_import: bool,
) -> Result<()> {
    let mut entries = Vec::new();
    let who = std::env::var("USER").unwrap_or_else(|_| "unknown".to_string());
    let now = chrono::Utc::now().to_rfc3339();

    if markdown_import {
        diff_field(
            &mut entries,
            "markdown_import.spec_hash",
            &crate::storage::tx::compute_content_hash(before)?,
            &crate::storage::tx::compute_content_hash(after)?,
            &now,
            &who,
        );
    }
    diff_field(
        &mut entries,
        "metadata.name",
        &before.metadata.name,
        &after.metadata.name,
        &now,
        &who,
    );
    diff_field(
        &mut entries,
        "metadata.description",
        &before.metadata.description,
        &after.metadata.description,
        &now,
        &who,
    );
    diff_field(
        &mut entries,
        "metadata.version",
        &before.metadata.version,
        &after.metadata.version,
        &now,
        &who,
    );
    if before.metadata.tags != after.metadata.tags {
        entries.push(FieldHistory {
            field_path: "metadata.tags".to_string(),
            old_value: Some(serde_json::Value::from(before.metadata.tags.clone())),
            new_value: serde_json::Value::from(after.metadata.tags.clone()),
            changed_at: now.clone(),
            changed_by: who.clone(),
        });
    }

    let max_sections = before.sections.len().max(after.sections.len());
    for idx in 0..max_sections {
        let path_prefix = format!("sections[{idx}]");
        let before_section = before.sections.get(idx);
        let after_section = after.sections.get(idx);
        match (before_section, after_section) {
            (Some(left), Some(right)) => {
                diff_field(
                    &mut entries,
                    &format!("{path_prefix}.title"),
                    &left.title,
                    &right.title,
                    &now,
                    &who,
                );
                let max_blocks = left.blocks.len().max(right.blocks.len());
                for bidx in 0..max_blocks {
                    let block_path = format!("{path_prefix}.blocks[{bidx}]");
                    let left_block = left.blocks.get(bidx);
                    let right_block = right.blocks.get(bidx);
                    match (left_block, right_block) {
                        (Some(lb), Some(rb)) => {
                            if lb.block_type != rb.block_type {
                                entries.push(FieldHistory {
                                    field_path: format!("{block_path}.type"),
                                    old_value: Some(serde_json::Value::String(format!(
                                        "{:?}",
                                        lb.block_type
                                    ))),
                                    new_value: serde_json::Value::String(format!(
                                        "{:?}",
                                        rb.block_type
                                    )),
                                    changed_at: now.clone(),
                                    changed_by: who.clone(),
                                });
                            }
                            if lb.content != rb.content {
                                entries.push(FieldHistory {
                                    field_path: format!("{block_path}.content"),
                                    old_value: Some(serde_json::Value::String(lb.content.clone())),
                                    new_value: serde_json::Value::String(rb.content.clone()),
                                    changed_at: now.clone(),
                                    changed_by: who.clone(),
                                });
                            }
                        }
                        (Some(lb), None) => entries.push(FieldHistory {
                            field_path: block_path,
                            old_value: Some(serde_json::Value::String(lb.content.clone())),
                            new_value: serde_json::Value::Null,
                            changed_at: now.clone(),
                            changed_by: who.clone(),
                        }),
                        (None, Some(rb)) => entries.push(FieldHistory {
                            field_path: block_path,
                            old_value: None,
                            new_value: serde_json::Value::String(rb.content.clone()),
                            changed_at: now.clone(),
                            changed_by: who.clone(),
                        }),
                        (None, None) => {}
                    }
                }
            }
            (Some(left), None) => entries.push(FieldHistory {
                field_path: path_prefix,
                old_value: Some(serde_json::Value::String(left.title.clone())),
                new_value: serde_json::Value::Null,
                changed_at: now.clone(),
                changed_by: who.clone(),
            }),
            (None, Some(right)) => entries.push(FieldHistory {
                field_path: path_prefix,
                old_value: None,
                new_value: serde_json::Value::String(right.title.clone()),
                changed_at: now.clone(),
                changed_by: who.clone(),
            }),
            (None, None) => {}
        }
    }

    if entries.is_empty() {
        return Ok(());
    }

    let history_path = skill_dir.join(".ms").join("field_history.jsonl");
    if let Some(parent) = history_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| crate::error::MsError::Config(format!("create history dir: {err}")))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&history_path)
        .map_err(|err| crate::error::MsError::Config(format!("open history log: {err}")))?;
    for entry in entries {
        let line = serde_json::to_string(&entry)
            .map_err(|err| crate::error::MsError::Config(format!("serialize history: {err}")))?;
        use std::io::Write;
        writeln!(file, "{line}")
            .map_err(|err| crate::error::MsError::Config(format!("write history: {err}")))?;
    }
    Ok(())
}

fn diff_field(
    entries: &mut Vec<FieldHistory>,
    field_path: &str,
    before: &str,
    after: &str,
    changed_at: &str,
    changed_by: &str,
) {
    if before == after {
        return;
    }
    entries.push(FieldHistory {
        field_path: field_path.to_string(),
        old_value: Some(serde_json::Value::String(before.to_string())),
        new_value: serde_json::Value::String(after.to_string()),
        changed_at: changed_at.to_string(),
        changed_by: changed_by.to_string(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{BlockType, EvidenceLevel, EvidenceRef, SkillBlock, SkillSection};

    #[test]
    fn edit_retires_evidence_for_changed_and_removed_instructions() {
        let mut original = SkillSpec::new("demo", "Demo");
        original.sections.push(SkillSection {
            id: "section".into(),
            title: "Rules".into(),
            blocks: ["keep", "change", "remove"]
                .map(|id| SkillBlock {
                    id: id.into(),
                    block_type: BlockType::Rule,
                    content: id.into(),
                })
                .into(),
        });
        let mut edited = original.clone();
        edited.sections[0].blocks.pop();
        edited.sections[0].blocks[1].content = "Revised instruction".into();
        let mut evidence = SkillEvidenceIndex::default();
        for block in &original.sections[0].blocks {
            evidence.rules.insert(
                block.id.clone(),
                vec![EvidenceRef {
                    session_id: "session".into(),
                    message_range: (0, 1),
                    snippet_hash: "pointer".into(),
                    source_hash: None,
                    excerpt: None,
                    level: EvidenceLevel::Pointer,
                    confidence: 0.75,
                }],
            );
        }
        reconcile_evidence(&original, &edited, &mut evidence);
        assert_eq!(evidence.rules["keep"].len(), 1);
        assert!(evidence.rules["change"].is_empty());
        assert!(!evidence.rules.contains_key("remove"));
        assert_eq!(evidence.coverage.total_rules, 2);
        assert_eq!(evidence.coverage.rules_with_evidence, 1);
        assert!((evidence.coverage.avg_confidence - 0.75).abs() < f32::EPSILON);
    }

    #[test]
    fn source_write_checks_all_destinations_before_replacing_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let markdown = dir.path().join("SKILL.md");
        std::fs::write(&markdown, "original").unwrap();
        let invalid = dir.path().join("missing/skill.spec.json");
        assert!(write_source_files(&[(markdown.clone(), b"updated"), (invalid, b"{}")]).is_err());
        assert_eq!(std::fs::read(markdown).unwrap(), b"original");
    }
}
