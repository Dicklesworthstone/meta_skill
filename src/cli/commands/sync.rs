use std::collections::HashMap;

use clap::Args;
use colored::Colorize;

use crate::app::AppContext;
use crate::cli::output::OutputFormat;
use crate::cli::output::{HumanLayout, emit_human, emit_json};
use crate::error::{MsError, Result};
use crate::sync::{MachineIdentity, SyncConfig, SyncEngine, SyncOptions, SyncReport, SyncState};

use super::index::{IndexArgs, refresh_registry_search, run_into as run_index_into};

#[derive(Args, Debug, Default)]
pub struct SyncArgs {
    /// Specific remote name (default: all enabled)
    #[arg(value_name = "REMOTE")]
    pub remote: Option<String>,

    /// Show sync status without syncing
    #[arg(long)]
    pub status: bool,

    /// Only push local changes
    #[arg(long, conflicts_with = "pull_only")]
    pub push_only: bool,

    /// Only pull remote changes
    #[arg(long, conflicts_with = "push_only")]
    pub pull_only: bool,

    /// Preview sync operations without writing
    #[arg(long)]
    pub dry_run: bool,

    /// Force conflict resolution using configured strategies
    #[arg(long)]
    pub force: bool,
}

pub fn run(ctx: &AppContext, args: &SyncArgs) -> Result<()> {
    run_into(ctx, args, None, None)
}

/// The same publication and search-repair lifecycle serves ordinary sync and
/// an explicitly scoped conflict resolution. Capturing the report avoids
/// emitting a second JSON document from a command that embeds sync results.
pub(super) fn run_into(
    ctx: &AppContext,
    args: &SyncArgs,
    selected_skill: Option<&str>,
    captured: Option<&mut serde_json::Value>,
) -> Result<()> {
    if args.status {
        return status(ctx, args);
    }

    let config = SyncConfig::load()?;
    let machine = MachineIdentity::load_or_generate_with_name(
        config.machine.name.clone(),
        config.machine.description.clone(),
    )?;
    let state = SyncState::load(&ctx.ms_root)?;
    let mut engine = SyncEngine::new(
        config,
        machine,
        state,
        ctx.git.clone(),
        ctx.db.clone(),
        ctx.ms_root.clone(),
        ctx.config.ru.clone(),
    );
    if let Some(skill_id) = selected_skill {
        engine.scope_to_skill(skill_id, args.remote.as_deref())?;
    }
    let config = engine.config();
    let refresh_registry = config.sync.sync_skills
        && !args.dry_run
        && !args.push_only
        && config.remotes.iter().any(|remote| {
            let selected = args
                .remote
                .as_deref()
                .map_or(remote.enabled, |name| remote.name == name);
            selected
                && remote.remote_type != crate::sync::config::RemoteType::Ru
                && remote.direction.allows_pull()
        });
    let may_import_ru = config.sync.sync_skills
        && !args.dry_run
        && !args.push_only
        && ctx.config.ru.enabled
        && ctx.config.ru.auto_index
        && config.remotes.iter().any(|remote| {
            let selected = args
                .remote
                .as_deref()
                .map_or(remote.enabled, |name| remote.name == name);
            selected && remote.remote_type == crate::sync::config::RemoteType::Ru
        });
    if refresh_registry
        || may_import_ru
        || (!args.dry_run && !engine.state().pending_search_updates.is_empty())
    {
        // Check before committing pulled content, so a held writer lock cannot
        // leave an otherwise successful sync with an outdated search index.
        ctx.require_writable_search()?;
    }
    let options = SyncOptions {
        push_only: args.push_only,
        pull_only: args.pull_only,
        dry_run: args.dry_run,
        force: args.force,
    };

    let sync_result = if let Some(remote) = args.remote.as_deref() {
        engine
            .sync_remote(remote, &options)
            .map(|report| vec![report])
    } else {
        engine.sync_all(&options)
    };

    // Refresh even after a partially applied sync fails, and on a no-op pull
    // retry. The journal also covers RU imports and push-only repair attempts.
    // Resolve committed registry contents, never stale source directories.
    let search_indexed = if refresh_registry
        || (!args.dry_run && !engine.state().pending_search_updates.is_empty())
    {
        let refresh = refresh_registry_search(ctx).and_then(|indexed| {
            engine.finish_search_refresh()?;
            Ok(indexed)
        });
        match refresh {
            Ok(indexed) => Some(indexed),
            Err(err) => {
                tracing::warn!(error = %err, "failed to refresh search after sync");
                return Err(MsError::Config(format!(
                    "search refresh is pending; retry ms sync: {err}{}",
                    sync_result
                        .as_ref()
                        .err()
                        .map(|sync_error| format!("; sync also failed: {sync_error}"))
                        .unwrap_or_default()
                )));
            }
        }
    } else {
        None
    };
    let reports = sync_result?;

    // Only auto-reindex RU repositories when an RU remote actually cloned or pulled changes,
    // scoped to the changed repositories rather than every configured RU repo (meta_skill-rqg5).
    let mut changed_ru_paths: Vec<String> = Vec::new();
    for r in &reports {
        if r.is_ru && (!r.cloned.is_empty() || !r.pulled.is_empty()) {
            for p in &r.changed_ru_paths {
                let s = p.to_string_lossy().to_string();
                if !changed_ru_paths.contains(&s) {
                    changed_ru_paths.push(s);
                }
            }
        }
    }
    let should_reindex = !args.dry_run
        && ctx.config.ru.auto_index
        && reports
            .iter()
            .any(|r| r.is_ru && (!r.cloned.is_empty() || !r.pulled.is_empty()));

    let held_back = held_back_error(&reports);

    if captured.is_some() || ctx.output_format != OutputFormat::Human {
        let mut payload = serde_json::json!({
            "status": "ok",
            "reports": reports,
        });
        if let Some(indexed) = search_indexed {
            payload["search_index"] = serde_json::json!({
                "refreshed": true,
                "indexed": indexed,
            });
        }

        // Auto-reindex if configured and an RU remote had changes
        if should_reindex {
            let mut index = serde_json::Value::Null;
            let reindex_result = auto_reindex(ctx, args.force, &changed_ru_paths, Some(&mut index));
            let refused_a_file = index["status"] == "partial";
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "auto_reindex".to_string(),
                    serde_json::json!({
                        "triggered": true,
                        "success": reindex_result.is_ok() && !refused_a_file,
                        "error": reindex_result.err().map(|e| e.to_string()),
                        "index": index,
                    }),
                );
            }
        }

        match held_back {
            Some(err) => Err(err),
            None => {
                if let Some(captured) = captured {
                    *captured = payload;
                    Ok(())
                } else {
                    emit_json(&payload)
                }
            }
        }
    } else {
        let mut layout = HumanLayout::new();
        layout.title("Sync Report");
        for report in &reports {
            layout
                .section(&report.remote)
                .kv("Summary", &report.summary_line())
                .kv("Cloned", &report.cloned.len().to_string())
                .kv("Pulled", &report.pulled.len().to_string())
                .kv("Pushed", &report.pushed.len().to_string())
                .kv("Resolved", &report.resolved.len().to_string())
                .kv("Conflicts", &report.conflicts.len().to_string())
                .kv("Forked", &report.forked.len().to_string())
                .kv("Skipped", &report.skipped.len().to_string());
            if let Some(reason) = &report.skipped_reason {
                layout.kv("Skipped because", reason);
            }
            for error in &report.errors {
                layout.kv("Error", error);
            }
            for deletion in &report.held_deletions {
                layout.kv("Held back", deletion);
            }
            layout
                .kv("Duration (ms)", &report.duration_ms.to_string())
                .blank();
        }
        if let Some(indexed) = search_indexed {
            layout
                .section("Search index")
                .kv("Skills", &indexed.to_string());
        }
        emit_human(layout);

        // Auto-reindex if configured and an RU remote had changes
        if should_reindex {
            println!();
            println!("{}", "Auto-reindexing skills from synced repos...".cyan());
            match auto_reindex(ctx, args.force, &changed_ru_paths, None) {
                Ok(()) => {
                    println!("{} Reindex finished", "✓".green().bold());
                }
                Err(e) => {
                    println!("{} Failed to reindex skills: {}", "✗".red(), e);
                }
            }
        }

        held_back.map_or(Ok(()), Err)
    }
}

/// Unreadable archive packages make a sync incomplete even without pending deletions.
fn held_back_error(reports: &[SyncReport]) -> Option<MsError> {
    let held: Vec<&str> = reports
        .iter()
        .flat_map(|report| &report.held_deletions)
        .map(String::as_str)
        .collect();
    let errors: Vec<&str> = reports
        .iter()
        .flat_map(|report| &report.errors)
        .map(String::as_str)
        .collect();
    if held.is_empty() {
        // RU imports expose per-file refusal in their partial index report.
        return reports
            .iter()
            .any(|report| !report.is_ru && !report.errors.is_empty())
            .then(|| MsError::Config(format!("sync incomplete: {}", errors.join("; "))));
    }
    Some(MsError::Config(format!(
        "sync held back {} deletion(s) because not every skill could be read: {}. Read errors: {}",
        held.len(),
        held.join(", "),
        errors.join("; ")
    )))
}

/// Trigger auto-reindex of skills from the changed ru-managed repositories
fn auto_reindex(
    ctx: &AppContext,
    force: bool,
    changed_paths: &[String],
    report: Option<&mut serde_json::Value>,
) -> Result<()> {
    let index_args = IndexArgs {
        paths: changed_paths.to_vec(),
        watch: false,
        force,
        all: false,
        from_ru: true,
    };
    run_index_into(ctx, &index_args, report)
}

fn status(ctx: &AppContext, _args: &SyncArgs) -> Result<()> {
    let config = SyncConfig::load()?;
    let machine = MachineIdentity::load_or_generate_with_name(
        config.machine.name.clone(),
        config.machine.description.clone(),
    )?;
    let state = SyncState::load(&ctx.ms_root)?;

    let mut status_counts = HashMap::new();
    for entry in state.skill_states.values() {
        *status_counts
            .entry(format!("{:?}", entry.status))
            .or_insert(0usize) += 1;
    }

    if ctx.output_format != OutputFormat::Human {
        let payload = serde_json::json!({
            "status": "ok",
            "machine": {
                "id": machine.machine_id,
                "name": machine.machine_name,
                "last_syncs": machine.sync_timestamps,
            },
            "remotes": config.remotes,
            "last_full_sync": state.last_full_sync,
            "status_counts": status_counts,
        });
        emit_json(&payload)
    } else {
        let mut layout = HumanLayout::new();
        layout
            .title("Sync Status")
            .section("Machine")
            .kv("Name", &machine.machine_name)
            .kv("ID", &machine.machine_id);

        if !machine.sync_timestamps.is_empty() {
            layout.blank().section("Last Syncs");
            let mut syncs: Vec<_> = machine.sync_timestamps.iter().collect();
            syncs.sort_by(|a, b| a.0.cmp(b.0));
            for (remote, ts) in syncs {
                layout.kv(remote, &ts.to_rfc3339());
            }
        }

        layout.blank().section("Remotes");
        for remote in &config.remotes {
            layout.kv(
                &remote.name,
                &format!("{} ({:?})", remote.url, remote.remote_type),
            );
        }

        if !state.last_full_sync.is_empty() {
            layout.blank().section("Last Full Sync");
            let mut last_syncs: Vec<_> = state.last_full_sync.iter().collect();
            last_syncs.sort_by(|a, b| a.0.cmp(b.0));
            for (remote, ts) in last_syncs {
                layout.kv(remote, &ts.to_rfc3339());
            }
        }

        if !status_counts.is_empty() {
            layout.blank().section("Status Counts");
            let mut counts: Vec<_> = status_counts.iter().collect();
            counts.sort_by(|a, b| a.0.cmp(b.0));
            for (status, count) in counts {
                layout.kv(status, &count.to_string());
            }
        }

        emit_human(layout);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    #[test]
    fn unreadable_archive_package_fails_without_pending_deletions() {
        let report = super::SyncReport {
            errors: vec!["Failed to read skill portable: invalid companion hash".to_string()],
            ..Default::default()
        };
        let error = super::held_back_error(&[report]).unwrap().to_string();
        assert!(error.contains("sync incomplete") && error.contains("portable"));
    }

    #[test]
    fn parse_sync_args_status() {
        let args = crate::cli::Cli::parse_from(["ms", "sync", "--status"]);
        if let crate::cli::Commands::Sync(sync) = args.command {
            assert!(sync.status);
        } else {
            panic!("expected sync command");
        }
    }

    #[test]
    fn parse_sync_args_remote() {
        let args = crate::cli::Cli::parse_from(["ms", "sync", "origin", "--dry-run"]);
        if let crate::cli::Commands::Sync(sync) = args.command {
            assert_eq!(sync.remote, Some("origin".to_string()));
            assert!(sync.dry_run);
        } else {
            panic!("expected sync command");
        }
    }
}
