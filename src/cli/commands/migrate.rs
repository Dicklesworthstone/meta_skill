//! ms migrate - Upgrade `SkillSpec` format versions.

use clap::Args;

use crate::app::AppContext;
use crate::cli::output::OutputFormat;
use crate::cli::output::{HumanLayout, emit_json};
use crate::core::{SkillLayer, migrate_spec};
use crate::error::{MsError, Result};
use crate::storage::{GlobalLock, TxManager};

#[derive(Args, Debug)]
pub struct MigrateArgs {
    /// Skills to migrate (defaults to all in archive)
    pub skills: Vec<String>,

    /// Check for required migrations without writing
    #[arg(long)]
    pub check: bool,
}

#[derive(serde::Serialize)]
struct MigrationItem {
    skill_id: String,
    from_version: String,
    to_version: String,
    changed: bool,
}

pub fn run(ctx: &AppContext, args: &MigrateArgs) -> Result<()> {
    let _lock = (!args.check)
        .then(|| GlobalLock::acquire(&ctx.ms_root))
        .transpose()?;
    let tx = if args.check {
        None
    } else {
        let tx = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?;
        tx.recover()?;
        Some(tx)
    };
    let skill_ids = resolve_targets(ctx, &args.skills)?;

    let mut items = Vec::new();
    let mut changes = Vec::new();

    for skill_id in skill_ids {
        let spec = ctx
            .git
            .read_skill(&skill_id)
            .map_err(|err| MsError::Config(format!("read skill {skill_id} from archive: {err}")))?;
        let from_version = spec.format_version.clone();
        let (migrated, changed) = migrate_spec(spec)?;
        let to_version = migrated.format_version.clone();

        if migrated.metadata.id != skill_id {
            return Err(MsError::ValidationFailed(format!(
                "migrated package '{}' does not match its archived ID '{skill_id}'",
                migrated.metadata.id
            )));
        }
        if changed {
            changes.push((migrated, resolve_layer(ctx, &skill_id)?));
        }

        items.push(MigrationItem {
            skill_id,
            from_version,
            to_version,
            changed,
        });
    }

    let changed_count = changes.len();
    if let Some(tx) = tx.filter(|_| changed_count > 0) {
        ctx.require_writable_search()?;
        let batch: Vec<_> = changes.iter().map(|(spec, layer)| (spec, *layer)).collect();
        let ids: Vec<_> = changes
            .iter()
            .map(|(spec, _)| spec.metadata.id.clone())
            .collect();
        tx.write_skills_batch_with_layers(&batch)?;
        super::index::refresh_published_skill(ctx, &ids)?;
    }

    if ctx.output_format != OutputFormat::Human {
        let payload = serde_json::json!({
            "status": "ok",
            "count": items.len(),
            "changed": changed_count,
            "items": items,
        });
        return emit_json(&payload);
    }

    let mut layout = HumanLayout::new();
    layout.title("Skill Migrations");
    layout.kv("Total", &items.len().to_string());
    layout.kv("Changed", &changed_count.to_string());
    layout.blank();

    for item in items {
        let status = match (item.changed, args.check) {
            (false, _) => "current",
            (true, true) => "migration required",
            (true, false) => "migrated",
        };
        layout
            .section(&item.skill_id)
            .kv("From", &item.from_version)
            .kv("To", &item.to_version)
            .kv("Status", status)
            .blank();
    }

    crate::cli::output::emit_human(layout);
    Ok(())
}

fn resolve_targets(ctx: &AppContext, inputs: &[String]) -> Result<Vec<String>> {
    if inputs.is_empty() {
        return ctx.git.list_skill_ids();
    }

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for input in inputs {
        // Exact IDs include retired packages. An alias-only input follows the
        // same chain used to load a skill and must not swallow a broken link.
        let id = if let Some(skill) = ctx.db.get_skill(input)? {
            skill.id
        } else if let Some(reference) =
            crate::core::resolution::resolve_skill_reference(&ctx.db, input)?
        {
            reference.skill.id
        } else {
            input.clone()
        };
        if seen.insert(id.clone()) {
            out.push(id);
        }
    }
    Ok(out)
}

fn resolve_layer(ctx: &AppContext, skill_id: &str) -> Result<SkillLayer> {
    let Some(skill) = ctx.db.get_skill(skill_id)? else {
        return Ok(SkillLayer::Project);
    };
    match skill.source_layer.to_ascii_lowercase().as_str() {
        "base" | "system" => Ok(SkillLayer::Base),
        "org" | "global" => Ok(SkillLayer::Org),
        "user" | "local" | "session" => Ok(SkillLayer::User),
        "project" => Ok(SkillLayer::Project),
        layer => Err(MsError::ValidationFailed(format!(
            "cannot migrate '{skill_id}' with unknown source layer '{layer}'"
        ))),
    }
}
