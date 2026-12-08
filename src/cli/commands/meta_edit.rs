//! Edit the selection in a meta-skill without regenerating its hand-authored TOML.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use clap::Args;
use toml_edit::{Array, DocumentMut, Item, Table};

use crate::app::AppContext;
use crate::cli::output::OutputFormat;
use crate::error::{MsError, Result};
use crate::meta_skills::types::{PinPolicy, PinStrategy};
use crate::meta_skills::{MetaSkill, MetaSkillManager, MetaSkillParser, MetaSkillRegistry};

#[derive(Args, Debug)]
pub struct EditArgs {
    /// Registered meta-skill ID or explicit TOML file
    pub target: String,

    /// Add matching indexed slices. Repeat for additional sources.
    #[arg(
        long,
        required_unless_present = "remove",
        value_name = "SKILL[:PATTERN,...]"
    )]
    pub add: Vec<String>,

    /// Remove a saved source or matching saved slice IDs, including stale IDs.
    #[arg(
        long,
        required_unless_present = "add",
        value_name = "SOURCE[:PATTERN,...]"
    )]
    pub remove: Vec<String>,

    /// Accept the current source versions/content and pin newly added sources
    #[arg(long)]
    pub refresh_pins: bool,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

pub(super) fn run(ctx: &AppContext, args: &EditArgs) -> Result<()> {
    let (path, original, meta, _lock) = open_definition(ctx, &args.target)?;
    let mut document = original
        .parse::<DocumentMut>()
        .map_err(|err| MsError::InvalidSkill(err.to_string()))?;
    let rows = document
        .get_mut("slices")
        .ok_or_else(|| MsError::InvalidSkill("missing slices".into()))?;
    // Keep the settings and position of an explicit row while this edit replaces
    // its last ID. A saved empty selection already means disclosure by level.
    let mut emptied = vec![false; source_rows(rows).count()];
    for selector in &args.remove {
        remove_selection(rows, selector, &mut emptied)?;
    }
    let manager = MetaSkillManager::new(ctx);
    for selector in &args.add {
        let strategy = if args.refresh_pins {
            &PinStrategy::LocalInstalled
        } else {
            &meta.pin_strategy
        };
        let (source, ids) =
            super::resolve_selection(&manager, selector, strategy).map_err(|error| {
                if matches!(strategy, PinStrategy::Locked { .. }) {
                    MsError::ValidationFailed(format!(
                        "{error}; use --refresh-pins to accept current sources while editing"
                    ))
                } else {
                    error
                }
            })?;
        let mut names: HashSet<_> = ctx.db.get_aliases_for_skill(&source)?.into_iter().collect();
        names.insert(source.clone());
        names.insert(
            selector
                .split(':')
                .next()
                .unwrap_or(selector)
                .trim()
                .to_owned(),
        );
        add_selection(rows, &source, &names, &ids, &mut emptied)?;
    }
    for (i, pending_removal) in emptied.into_iter().enumerate().rev() {
        if pending_removal {
            remove_row(rows, i);
        }
    }

    // Validate the entire edit before publishing, including removal of the last source.
    let updated = MetaSkillParser::parse_str(&document.to_string(), &path)?;
    if args.refresh_pins {
        let PinStrategy::Locked { policy, .. } = &meta.pin_strategy else {
            return Err(MsError::ValidationFailed(
                "this kit has no saved pins; use `ms meta pin <id>` first".into(),
            ));
        };
        let pins = manager.capture_pins(&updated, *policy, &std::env::current_dir()?)?;
        set_pin_strategy(&mut document, &pins)?;
    } else {
        manager.validate_pins(&updated, &std::env::current_dir()?)?;
    }
    publish_definition(ctx, args.json, &path, &original, &document.to_string())
}

pub(super) fn pin(ctx: &AppContext, args: &super::PinArgs) -> Result<()> {
    let (path, original, meta, _lock) = open_definition(ctx, &args.target)?;
    let manager = MetaSkillManager::new(ctx);
    let existing = match &meta.pin_strategy {
        PinStrategy::Locked { policy, .. } => Some(*policy),
        _ => None,
    };
    let policy = args
        .policy
        .map(super::PinMode::policy)
        .unwrap_or(Some(existing.unwrap_or(PinPolicy::Content)));
    let mut document = original
        .parse::<DocumentMut>()
        .map_err(|error| MsError::InvalidSkill(error.to_string()))?;
    if let Some(policy) = policy {
        if let Some(existing) = existing
            && !args.refresh
        {
            if policy != existing {
                return Err(MsError::ValidationFailed(
                    "changing a saved pin policy requires --refresh after reviewing current sources"
                        .into(),
                ));
            }
            // Repeating the command verifies the saved baseline. It must not
            // turn content drift into an implicit refresh.
            manager.validate_pins(&meta, &std::env::current_dir()?)?;
            return publish_definition(ctx, args.json, &path, &original, &original);
        }
        let pins = manager.capture_pins(&meta, policy, &std::env::current_dir()?)?;
        set_pin_strategy(&mut document, &pins)?;
    } else {
        set_pin_strategy(&mut document, &PinStrategy::LocalInstalled)?;
    }
    publish_definition(ctx, args.json, &path, &original, &document.to_string())
}

fn set_pin_strategy(document: &mut DocumentMut, pins: &PinStrategy) -> Result<()> {
    let encoded = toml::to_string(&std::collections::BTreeMap::from([("pin_strategy", pins)]))
        .map_err(|error| MsError::Serialization(error.to_string()))?;
    let mut replacement = encoded
        .parse::<DocumentMut>()
        .map_err(|error| MsError::InvalidSkill(error.to_string()))?;
    document["meta_skill"]["pin_strategy"] = replacement
        .remove("pin_strategy")
        .ok_or_else(|| MsError::Serialization("missing serialized pin strategy".into()))?;
    Ok(())
}

fn open_definition(
    ctx: &AppContext,
    target: &str,
) -> Result<(PathBuf, String, MetaSkill, crate::storage::GlobalLock)> {
    let requested = Path::new(target);
    let by_path = requested.is_file() && requested.extension().is_some_and(|ext| ext == "toml");
    let path = if by_path {
        requested.canonicalize()?
    } else {
        let mut registry = MetaSkillRegistry::new();
        registry.load_from_paths(&super::get_meta_skill_paths(ctx))?;
        registry.definition_path(target)?
    };
    let directory = path
        .parent()
        .ok_or_else(|| MsError::Config("invalid definition path".into()))?;
    // Editors of a shared global definition use the same lock across projects.
    let lock_root = directory
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "meta-skills"))
        .and_then(Path::parent)
        .unwrap_or(directory);
    let lock = crate::storage::GlobalLock::acquire(lock_root)?;
    let original = fs::read_to_string(&path)?;
    let meta = MetaSkillParser::parse_str(&original, &path)?;
    if !by_path && meta.id != target {
        return Err(MsError::ValidationFailed(format!(
            "the definition at {} changed during lookup",
            path.display()
        )));
    }
    Ok((path, original, meta, lock))
}

fn publish_definition(
    ctx: &AppContext,
    json: bool,
    path: &Path,
    original: &str,
    content: &str,
) -> Result<()> {
    let updated = MetaSkillParser::parse_str(content, path)?;
    let changed = content != original;
    if changed {
        let directory = path
            .parent()
            .ok_or_else(|| MsError::Config("invalid definition path".into()))?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(content.as_bytes())?;
        file.as_file()
            .set_permissions(fs::metadata(path)?.permissions())?;
        file.as_file().sync_all()?;
        if fs::read_to_string(path)? != original {
            return Err(MsError::ValidationFailed(format!(
                "the definition at {} changed during editing; retry the edit",
                path.display()
            )));
        }
        file.persist(path).map_err(|err| err.error)?;
    }
    if json || ctx.output_format != OutputFormat::Human {
        return super::emit_meta_output(
            ctx,
            json,
            &serde_json::json!({
                "id": updated.id, "path": path, "changed": changed, "slices": updated.slices,
                "pin_strategy": updated.pin_strategy,
            }),
        );
    }
    println!(
        "{} {} at {}",
        if changed {
            "Updated"
        } else {
            "Already current:"
        },
        updated.id,
        path.display()
    );
    Ok(())
}

/// Both [[slices]] and inline arrays expose their entries through Item::get.
fn source_rows<'a>(rows: &'a Item) -> impl Iterator<Item = (usize, &'a str)> {
    (0..).map_while(|index| Some((index, rows.get(index)?.get("skill_id")?.as_str()?)))
}

fn add_selection(
    rows: &mut Item,
    source: &str,
    names: &HashSet<String>,
    ids: &[String],
    emptied: &mut Vec<bool>,
) -> Result<()> {
    let matches: Vec<_> = source_rows(rows)
        .filter(|(_, name)| names.contains(*name))
        .map(|(i, _)| i)
        .collect();
    match matches.as_slice() {
        [] => {
            let mut table = Table::new();
            table.insert("skill_id", toml_edit::value(source));
            table.insert(
                "slice_ids",
                toml_edit::value(ids.iter().map(String::as_str).collect::<Array>()),
            );
            if let Some(tables) = rows.as_array_of_tables_mut() {
                tables.push(table);
            } else if let Some(array) = rows.as_array_mut() {
                array.push(table.into_inline_table());
            }
            emptied.push(false);
        }
        [index] => {
            let selected = rows[*index].get_mut("slice_ids").and_then(Item::as_array_mut)
                .filter(|array| emptied[*index] || !array.is_empty())
                .ok_or_else(|| MsError::ValidationFailed(format!(
                    "'{source}' uses a disclosure level; remove its source entry before replacing it with explicit slices"
                )))?;
            for id in ids {
                if !selected
                    .iter()
                    .any(|value| value.as_str() == Some(id.as_str()))
                {
                    selected.push(id.as_str());
                }
            }
            emptied[*index] = false;
        }
        _ => {
            return Err(MsError::ValidationFailed(format!(
                "'{source}' has several entries with separate settings; edit its TOML to choose an entry"
            )));
        }
    }
    Ok(())
}

fn remove_selection(rows: &mut Item, selector: &str, emptied: &mut Vec<bool>) -> Result<()> {
    let (source, patterns) = selector.split_once(':').unwrap_or((selector, "*"));
    let source = source.trim();
    let remove_source = patterns.trim() == "*";
    let indices: Vec<_> = source_rows(rows)
        .filter(|(i, name)| *name == source && (remove_source || !emptied[*i]))
        .map(|(i, _)| i)
        .collect();
    if indices.is_empty() {
        return Err(MsError::ValidationFailed(format!(
            "no saved reference to '{source}'"
        )));
    }
    let mut removed = HashSet::new();
    if !remove_source {
        let mut available = Vec::new();
        for &i in &indices {
            let ids = rows[i].get("slice_ids").and_then(Item::as_array).filter(|array| !array.is_empty())
                .ok_or_else(|| MsError::ValidationFailed(format!("'{source}' selects by disclosure level; use --remove {source} to remove that source")))?;
            available.extend(ids.iter().filter_map(|v| v.as_str().map(str::to_owned)));
        }
        removed.extend(super::select_slice_ids(source, &available, patterns)?);
    }
    for i in indices.into_iter().rev() {
        if remove_source {
            remove_row(rows, i);
            emptied.remove(i);
        } else if let Some(ids) = rows[i].get_mut("slice_ids").and_then(Item::as_array_mut) {
            ids.retain(|value| value.as_str().is_none_or(|id| !removed.contains(id)));
            emptied[i] = ids.is_empty();
        }
    }
    Ok(())
}

fn remove_row(rows: &mut Item, i: usize) {
    if let Some(tables) = rows.as_array_of_tables_mut() {
        tables.remove(i);
    } else if let Some(array) = rows.as_array_mut() {
        array.remove(i);
    }
}
