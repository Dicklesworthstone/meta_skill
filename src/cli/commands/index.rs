//! ms index - Index skills from configured paths

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Args;
use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};
use walkdir::WalkDir;

use crate::app::AppContext;
use crate::cli::output::OutputFormat;
use crate::core::resolution::{DbSkillRepository, SkillRepository};
use crate::core::validation::read_skill_package;
use crate::core::{ResolutionCache, SkillLayer, spec_lens::parse_markdown};
use crate::error::{MsError, Result};
use crate::search::{Embedder, EmbedderOutcome, SearchIndex, l2_normalize, skill_embedding_text};
use crate::storage::sqlite::EmbeddingRecord;
use crate::storage::tx::GlobalLock;
use crate::storage::{SkillRecord, TxManager};
use crate::sync::ru::RuClient;

#[derive(Args, Debug)]
pub struct IndexArgs {
    /// Paths to index (overrides config)
    #[arg(value_name = "PATH")]
    pub paths: Vec<String>,

    /// Watch for changes and re-index automatically
    #[arg(long)]
    pub watch: bool,

    /// Force full re-index
    #[arg(long, short)]
    pub force: bool,

    /// Index all configured paths
    #[arg(long)]
    pub all: bool,

    /// Index skills from ru-managed repositories
    #[arg(long)]
    pub from_ru: bool,
}

struct SkillRoot {
    path: PathBuf,
    layer: SkillLayer,
}

struct DiscoveredSkill {
    path: PathBuf,
    layer: SkillLayer,
    /// The configured index root this skill was discovered under. Persisted
    /// alongside the discovered path (`skill_origins` table) so `ms doctor`
    /// and `ms prune stale-sources` can later answer "is this skill's true
    /// source still present?" scoped per root (issue #158).
    root: PathBuf,
    /// Count of companion files (non-`SKILL.md`, non-junk) found alongside this
    /// skill in the same package directory tree. Surfaced via the indexing
    /// summary so operators can spot skills with significant resource bundles.
    /// Supported companion directories are captured separately into the archive
    /// for Complete disclosure; this count also covers other package files.
    companion_count: usize,
}

#[derive(Default)]
struct SkillDiscovery {
    skills: Vec<DiscoveredSkill>,
    complete_roots: Vec<PathBuf>,
    pruned_paths: Vec<(PathBuf, PathBuf)>,
    failures: Vec<IndexSourceFailure>,
}

/// Rejected sources cannot be diagnosed by inspecting successful skill records.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct IndexSourceFailure {
    pub path: PathBuf,
    pub root: PathBuf,
    pub error: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct IndexFailureState {
    format_version: u32,
    failures: Vec<IndexSourceFailure>,
}

const INDEX_FAILURES_FILE: &str = "index-failures.json";

pub(super) fn index_source_failures(ms_root: &Path) -> Result<Vec<IndexSourceFailure>> {
    let path = ms_root.join(INDEX_FAILURES_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let state: IndexFailureState = serde_json::from_slice(&bytes).map_err(|error| {
        MsError::ValidationFailed(format!(
            "cannot read indexing diagnostics {}: {error}",
            path.display()
        ))
    })?;
    if state.format_version != 1 {
        return Err(MsError::ValidationFailed(format!(
            "unsupported indexing diagnostics version {} in {}",
            state.format_version,
            path.display()
        )));
    }
    Ok(state.failures)
}

/// Called under the publication lock after a completed indexing pass. A scoped
/// scan settles only sources it visited or whose root it fully enumerated.
fn publish_index_source_failures(
    ms_root: &Path,
    previous: Vec<IndexSourceFailure>,
    discovery: &SkillDiscovery,
    errors: &[(String, String)],
) -> Result<usize> {
    let attempted: HashSet<_> = discovery
        .skills
        .iter()
        .map(|skill| std::path::absolute(&skill.path))
        .collect::<std::io::Result<_>>()?;
    let complete: Vec<_> = discovery
        .complete_roots
        .iter()
        .map(std::path::absolute)
        .collect::<std::io::Result<_>>()?;
    let pruned: Vec<_> = discovery
        .pruned_paths
        .iter()
        .map(|(root, path)| Ok((std::path::absolute(root)?, std::path::absolute(path)?)))
        .collect::<std::io::Result<_>>()?;
    let mut remaining: BTreeMap<_, _> = previous
        .iter()
        .filter(|failure| {
            !attempted.contains(&failure.path)
                && !complete.iter().any(|root| {
                    // absolute() retains `..` on POSIX. A lexical prefix alone
                    // can point outside the scanned root; only settle a suffix
                    // that cannot escape this exact completed scope.
                    failure.path.strip_prefix(root).is_ok_and(|relative| {
                        !relative
                            .components()
                            .any(|component| matches!(component, std::path::Component::ParentDir))
                    }) && !pruned
                        .iter()
                        .any(|(owner, path)| owner == root && failure.path.starts_with(path))
                })
        })
        .map(|failure| (failure.path.clone(), failure.clone()))
        .collect();
    let source_errors = errors.iter().filter_map(|(path, error)| {
        // Search-refresh failures identify registry skills rather than rejected
        // source packages. This ledger records source ingestion and discovery.
        discovery
            .skills
            .iter()
            .find(|skill| skill.path.to_string_lossy() == path.as_str())
            .map(|skill| IndexSourceFailure {
                path: skill.path.clone(),
                root: skill.root.clone(),
                error: error.clone(),
            })
    });
    for mut failure in discovery.failures.iter().cloned().chain(source_errors) {
        failure.path = std::path::absolute(&failure.path)?;
        failure.root = std::path::absolute(&failure.root)?;
        remaining.insert(failure.path.clone(), failure);
    }
    let failures: Vec<_> = remaining.into_values().collect();
    let count = failures.len();
    if failures != previous {
        crate::core::recovery::atomic_write(
            &ms_root.join(INDEX_FAILURES_FILE),
            &serde_json::to_vec_pretty(&IndexFailureState {
                format_version: 1,
                failures,
            })?,
        )?;
    }
    Ok(count)
}

/// Directory-name segments that are skipped when discovering skill packages.
/// Conservative list — only entries that are unambiguously build artifacts,
/// VCS internals, or our own data dirs. We do not skip `.github` or
/// dotfile-prefixed directories generally because legitimate skills can use
/// those names.
const SKILL_DISCOVERY_SKIP_DIRS: &[&str] = &[
    ".git",
    ".ms",
    ".beads",
    ".cargo",
    ".direnv",
    ".venv",
    "__pycache__",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".turbo",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
];

fn is_skipped_skill_discovery_dir(name: &str) -> bool {
    SKILL_DISCOVERY_SKIP_DIRS.iter().any(|skip| *skip == name)
}

pub fn run(ctx: &AppContext, args: &IndexArgs) -> Result<()> {
    run_into(ctx, args, None)
}

/// [`run`] for a caller that prints its own JSON. Stdout holds one document, so a
/// non-human result goes in `report` and is not printed.
pub fn run_into(
    ctx: &AppContext,
    args: &IndexArgs,
    report: Option<&mut serde_json::Value>,
) -> Result<()> {
    // Fail fast with a clear, actionable diagnostic if the search index is
    // read-only, BEFORE doing any work. `AppContext::from_cli` transparently
    // falls back to a read-only index when the writable open fails (e.g. a live
    // `ms mcp serve` holds the Tantivy writer lock, or the index is on a
    // read-only mount). Without this guard, indexing would write skills into the
    // SQLite DB and Git archive and only then abort mid-run at the Tantivy
    // commit with the opaque "Index opened in read-only mode" error — the
    // failure reported in issue #133. Checking here (before acquiring the global
    // lock) also avoids creating an `ms.lock` on this doomed path.
    // Watch mode intentionally keeps only a reader between passes. Its writer
    // is opened below, after taking the global lock for one publication.
    if !args.watch {
        ctx.require_writable_search()?;
    }

    // Collect paths to index
    let mut roots = collect_index_paths(ctx, args)?;
    // A symlinked package can be reachable from several roots. Discover its
    // highest-priority origin first, before deduplicating the physical path.
    roots.sort_by_key(|root| layer_priority(&ctx.config.layers, root.layer));

    if roots.is_empty() {
        let payload = serde_json::json!({
            "status": "ok",
            "message": "No paths to index",
            "indexed": 0
        });
        if let Some(report) = report {
            *report = payload;
        } else if ctx.output_format == OutputFormat::Json {
            println!("{}", serde_json::to_string(&payload)?);
        } else if ctx.output_format != OutputFormat::Human {
            crate::cli::output::emit_json_for_format(&payload, ctx.output_format)?;
        } else {
            println!("{}", "No skill paths configured".yellow());
            println!();
            println!("Add paths with:");
            println!("  ms config add skill_paths.project ./skills");
        }
        return Ok(());
    }

    // Capture before indexing: a source edited during the first pass must
    // remain visible to the next poll rather than becoming the new baseline.
    let initial_snapshot = args.watch.then(|| snapshot_skill_mtimes(&roots));
    index_once(ctx, &roots, args, report, true)?;

    if let Some(snapshot) = initial_snapshot {
        watch_and_reindex(ctx, &roots, args, snapshot)?;
    }

    Ok(())
}

/// Publish one pass while holding its write resources. A busy polling pass is
/// deferred without acknowledging the changed source snapshot.
fn index_once(
    ctx: &AppContext,
    roots: &[SkillRoot],
    args: &IndexArgs,
    report: Option<&mut serde_json::Value>,
    wait_for_lock: bool,
) -> Result<bool> {
    let lock = if wait_for_lock {
        GlobalLock::acquire_timeout(&ctx.ms_root, Duration::from_secs(30))?
    } else {
        GlobalLock::try_acquire(&ctx.ms_root)?
    };
    let Some(_lock) = lock else {
        if !wait_for_lock {
            return Ok(false);
        }
        return Err(MsError::TransactionFailed(
            "Could not acquire lock for indexing. Another process may be indexing.".to_string(),
        ));
    };

    let mut fresh;
    let ctx = if args.watch {
        // Another command may have changed or replaced the stores since the
        // previous pass. Never publish through the watcher's old DB handles.
        crate::cli::commands::backup::ensure_no_pending_restore(&ctx.ms_root)?;
        if !ctx.store_identity().db_present() || !ctx.ms_root.join("index/meta.json").is_file() {
            return Err(MsError::Config(
                "Index watcher backing store is being replaced; restart after the rebuild"
                    .to_string(),
            ));
        }
        git2::Repository::open(ctx.ms_root.join("archive"))?;
        fresh = ctx.clone();
        fresh.search_readonly_preferred = true;
        fresh.reopen_stores()?;
        // Open the writer explicitly so a permanent I/O or corruption error
        // cannot be mistaken for the context's ordinary read-only fallback.
        fresh.search = match SearchIndex::open(fresh.ms_root.join("index")) {
            Ok(writer) => Arc::new(writer),
            Err(MsError::SearchIndex(tantivy::TantivyError::LockFailure(
                tantivy::directory::error::LockError::LockBusy,
                _,
            ))) if !wait_for_lock => {
                // Some short-lived commands open Tantivy before the global
                // lock. Yield both resources, then retry the pending snapshot.
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        &fresh
    } else {
        ctx
    };

    // A release can have been interrupted after a waiting indexer opened its stores.
    if AppContext::has_pending_write_recovery(&ctx.ms_root)? {
        ctx.recover_pending_writes()?;
    }
    // Preserve unreadable diagnostic state before making canonical changes.
    let previous_failures = index_source_failures(&ctx.ms_root)?;
    let mutated_db = if ctx.output_format != OutputFormat::Human {
        index_robot(ctx, roots, args, report, previous_failures)?
    } else {
        index_human(ctx, roots, args, previous_failures)?
    };

    // An index run leaves its whole write-ahead log in place, and every later process
    // replays it when it opens ms.db (about 34 ms per `ms search` on a 2,000-skill index).
    // Fold it into ms.db once here when the DB actually changed (issue #249).
    if mutated_db {
        if let Err(err) = ctx
            .db
            .conn()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        {
            tracing::debug!(error = %err, "wal checkpoint after index failed");
        }
    }

    // `fresh` (and its Tantivy writer) drops before `_lock`. The caller can
    // sleep or await the next change without excluding any other publisher.
    Ok(true)
}

fn snapshot_skill_mtimes(
    roots: &[SkillRoot],
) -> std::collections::BTreeMap<PathBuf, std::time::SystemTime> {
    discover_skill_files(roots)
        .skills
        .into_iter()
        .flat_map(|entry| {
            let parent = entry
                .path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."));
            let mut paths = vec![
                entry.path.clone(),
                parent.join("skill.spec.json"),
                parent.join("evidence.json"),
            ];
            paths.extend(crate::core::assets::watch_paths(&entry.path));
            paths.into_iter().map(|path| {
                let mtime = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                (path, mtime)
            })
        })
        .collect()
}

fn watch_and_reindex(
    ctx: &AppContext,
    roots: &[SkillRoot],
    args: &IndexArgs,
    mut last_snapshot: BTreeMap<PathBuf, std::time::SystemTime>,
) -> Result<()> {
    let max_polls: Option<usize> = std::env::var("MS_WATCH_MAX_POLLS")
        .ok()
        .and_then(|v| v.parse().ok())
        .or_else(|| {
            if std::env::var("MS_WATCH_ONCE").is_ok() {
                Some(1)
            } else {
                None
            }
        });
    let poll_interval = if max_polls == Some(1) {
        Duration::from_millis(50)
    } else {
        Duration::from_millis(1000)
    };

    if ctx.output_format == OutputFormat::Human && max_polls != Some(1) {
        println!(
            "{} Watching {} path(s) for changes (Ctrl+C to stop)...",
            "→".cyan(),
            roots.len()
        );
    }

    let mut polls = 0usize;
    loop {
        if let Some(limit) = max_polls {
            if polls >= limit {
                break;
            }
        }
        std::thread::sleep(poll_interval);
        polls += 1;

        let current_snapshot = snapshot_skill_mtimes(roots);
        if (current_snapshot != last_snapshot
            || crate::storage::release_source::pending(&ctx.ms_root)?)
            && index_once(ctx, roots, args, None, false)?
        {
            // On contention keep the previous snapshot so this exact change
            // is retried even when the source file is never touched again.
            last_snapshot = current_snapshot;
        }
    }
    Ok(())
}

fn parse_layer(name: &str) -> Option<SkillLayer> {
    match name.to_ascii_lowercase().as_str() {
        "base" | "community" | "system" => Some(SkillLayer::Base),
        "org" | "global" => Some(SkillLayer::Org),
        "project" => Some(SkillLayer::Project),
        "user" | "local" => Some(SkillLayer::User),
        _ => None,
    }
}

/// Smaller keys win. Existing configs omit the personal (user) override
/// from the priority list, so it retains first place unless explicitly ordered.
fn layer_priority(config: &crate::config::LayersConfig, layer: SkillLayer) -> (u8, usize) {
    if let Some(index) = config
        .priority
        .iter()
        .position(|name| parse_layer(name) == Some(layer))
    {
        return (1, index);
    }
    if layer == SkillLayer::User {
        return (0, 0);
    }
    (2, SkillLayer::User as usize - layer as usize)
}

fn infer_skill_layer(path: &std::path::Path, config: &crate::config::Config) -> SkillLayer {
    let absolute = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let path = absolute(path);
    let project = if config.layers.project_overrides {
        SkillLayer::Project
    } else {
        SkillLayer::Org
    };
    // A full scan visits roots in precedence order before deduplicating
    // physical packages. Use that same order for overlapping explicit roots.
    let buckets = [
        (SkillLayer::User, &config.skill_paths.local),
        (project, &config.skill_paths.project),
        (SkillLayer::Org, &config.skill_paths.global),
        (SkillLayer::Base, &config.skill_paths.community),
    ];
    if let Some(layer) = buckets
        .into_iter()
        .filter_map(|(layer, roots)| {
            roots
                .iter()
                .any(|root| path.starts_with(absolute(&expand_path(root))))
                .then_some(layer)
        })
        .min_by_key(|&layer| layer_priority(&config.layers, layer))
    {
        return layer;
    }
    if config.layers.project_overrides {
        SkillLayer::Project
    } else {
        SkillLayer::User
    }
}

fn collect_index_paths(ctx: &AppContext, args: &IndexArgs) -> Result<Vec<SkillRoot>> {
    if !args.paths.is_empty() {
        // When --from-ru is combined with explicit paths (e.g., scoped auto-reindex
        // after an RU sync), index only those repositories at the canonical Base layer.
        if args.from_ru {
            return Ok(args
                .paths
                .iter()
                .map(|p| SkillRoot {
                    path: expand_path(p),
                    layer: SkillLayer::Base,
                })
                .collect());
        }

        // Use explicitly provided paths
        return Ok(args
            .paths
            .iter()
            .map(|p| {
                let expanded = expand_path(p);
                let layer = if ctx.config.layers.auto_detect {
                    infer_skill_layer(&expanded, &ctx.config)
                } else if ctx.config.layers.project_overrides {
                    SkillLayer::Project
                } else {
                    SkillLayer::User
                };
                SkillRoot {
                    path: expanded,
                    layer,
                }
            })
            .collect());
    }

    // If --from-ru, use ru-managed repositories
    if args.from_ru {
        return collect_ru_paths(ctx);
    }

    // Use configured paths
    let mut roots: Vec<SkillRoot> = Vec::new();

    // Map configured path buckets to canonical layers.
    for p in &ctx.config.skill_paths.global {
        roots.push(SkillRoot {
            path: expand_path(p),
            layer: SkillLayer::Org,
        });
    }
    if ctx.config.layers.project_overrides || args.all {
        for p in &ctx.config.skill_paths.project {
            roots.push(SkillRoot {
                path: expand_path(p),
                layer: SkillLayer::Project,
            });
        }
    }
    for p in &ctx.config.skill_paths.community {
        roots.push(SkillRoot {
            path: expand_path(p),
            layer: SkillLayer::Base,
        });
    }
    for p in &ctx.config.skill_paths.local {
        roots.push(SkillRoot {
            path: expand_path(p),
            layer: SkillLayer::User,
        });
    }
    if args.all && ctx.config.ru.enabled {
        for repo in &ctx.config.ru.skill_repos {
            let expanded = expand_path(repo);
            if !roots.iter().any(|r| r.path == expanded) {
                roots.push(SkillRoot {
                    path: expanded,
                    layer: SkillLayer::Base,
                });
            }
        }
    }

    Ok(roots)
}

/// Collect paths from ru-managed repositories
fn collect_ru_paths(ctx: &AppContext) -> Result<Vec<SkillRoot>> {
    if !ctx.config.ru.enabled {
        if ctx.output_format != OutputFormat::Human {
            return Ok(Vec::new());
        }
        return Err(MsError::Config(
            "ru integration is disabled in config ([ru].enabled = false)".to_string(),
        ));
    }

    let mut roots: Vec<SkillRoot> = ctx
        .config
        .ru
        .skill_repos
        .iter()
        .map(|repo| SkillRoot {
            path: expand_path(repo),
            layer: SkillLayer::Base,
        })
        .collect();

    let mut ru_client = if let Some(ref ru_path) = ctx.config.ru.ru_path {
        RuClient::with_path(expand_path(ru_path))
    } else {
        RuClient::new()
    };

    if !ru_client.is_available() {
        if !roots.is_empty() || ctx.output_format != OutputFormat::Human {
            return Ok(roots);
        }
        return Err(MsError::Config(
            "ru is not available. Install from /data/projects/repo_updater or use other index paths.".to_string(),
        ));
    }

    let paths = ru_client.list_paths()?;

    // Treat ru-managed repos as community/shared layer
    for path in paths {
        if !roots.iter().any(|r| r.path == path) {
            roots.push(SkillRoot {
                path,
                layer: SkillLayer::Base,
            });
        }
    }

    Ok(roots)
}

fn expand_path(input: &str) -> PathBuf {
    if let Some(stripped) = input.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(stripped);
        }
    }
    if input == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(input)
}

/// Build the embedding backend once per index run.
///
/// Semantic search reads `skill_embeddings`, so indexing must populate it
/// (issue #192). Preserves the typed [`EmbedderOutcome`] so callers can report
/// unavailable backends explicitly without fabricating vector output.
fn build_index_embedder(ctx: &AppContext) -> EmbedderOutcome {
    let outcome = EmbedderOutcome::resolve(&ctx.config.search);
    if let EmbedderOutcome::Unavailable { error, .. } = &outcome {
        eprintln!(
            "warning: skipping embeddings for this index run: {error} \
             (semantic search will have nothing to rank until the backend is fixed)"
        );
    }
    outcome
}

/// Whether the stored embedding for `skill_id` was computed by `embedder`
/// from content with hash `content_hash`.
fn embedding_is_current(
    ctx: &AppContext,
    skill_id: &str,
    embedder: &dyn Embedder,
    content_hash: &str,
) -> bool {
    match ctx.db.get_embedding(skill_id) {
        Ok(Some(existing)) => {
            existing.embedder_type == embedder.identity()
                && existing.dims == embedder.dims()
                && existing.content_hash.as_deref() == Some(content_hash)
                && usable_embedding(&existing.embedding, embedder.dims())
        }
        Ok(None) => false,
        // An unreadable row is treated as missing so it gets rewritten.
        Err(_) => false,
    }
}

fn usable_embedding(embedding: &[f32], dims: usize) -> bool {
    if embedding.len() != dims {
        return false;
    }
    let norm = crate::search::embeddings::dot_product(embedding, embedding);
    norm.is_finite() && norm > 0.0
}

/// Embed the record the search index sees and persist it.
///
/// Returns `Ok(false)` without storing a new vector when the backend failed or
/// produced no usable result. Lexical indexing can still complete.
/// Retiring any old vector prevents stale ranking and leaves the skill eligible
/// for backfill on the next run.
fn store_skill_embedding(
    ctx: &AppContext,
    embedder: &dyn Embedder,
    record: &SkillRecord,
    content_hash: &str,
) -> Result<bool> {
    let mut embedding = if let Ok(Some(existing)) =
        ctx.db
            .get_embedding_by_hash(content_hash, embedder.identity(), embedder.dims())
        && usable_embedding(&existing.embedding, embedder.dims())
    {
        existing.embedding
    } else {
        match embedder.embed(&skill_embedding_text(record)) {
            Ok(embedding) => embedding,
            Err(err) => {
                eprintln!(
                    "warning: {}: embedding backend `{}` failed: {err}; skipping",
                    record.id,
                    embedder.name()
                );
                ctx.db.delete_embedding(&record.id)?;
                return Ok(false);
            }
        }
    };
    if !usable_embedding(&embedding, embedder.dims()) {
        eprintln!(
            "warning: {}: embedding backend `{}` returned no usable vector; skipping",
            record.id,
            embedder.name()
        );
        ctx.db.delete_embedding(&record.id)?;
        return Ok(false);
    }
    // `VectorIndex::search` ranks by dot product, which is cosine similarity
    // only for unit vectors.
    l2_normalize(&mut embedding);
    ctx.cache.put_embedding_for(
        embedder.identity(),
        embedder.dims(),
        &record.id,
        content_hash,
        embedding.clone(),
    );
    ctx.db.upsert_embedding(&EmbeddingRecord {
        skill_id: record.id.clone(),
        dims: embedder.dims(),
        embedding,
        embedder_type: embedder.identity().to_string(),
        content_hash: Some(content_hash.to_string()),
        computed_at: String::new(),
    })?;
    Ok(true)
}

fn index_human(
    ctx: &AppContext,
    roots: &[SkillRoot],
    args: &IndexArgs,
    previous_failures: Vec<IndexSourceFailure>,
) -> Result<bool> {
    println!("{}", "Indexing skills...".bold());
    println!();

    let start = Instant::now();

    // First pass: discover all SKILL.md files
    let discovery = discover_skill_files(roots);
    let skill_files = &discovery.skills;

    if skill_files.is_empty() {
        println!("{}", "No SKILL.md files found".yellow());
    }

    let embedder_outcome = build_index_embedder(ctx);
    let embedder = match &embedder_outcome {
        EmbedderOutcome::Ready(embedder) => Some(embedder.as_ref()),
        EmbedderOutcome::Disabled | EmbedderOutcome::Unavailable { .. } => None,
    };

    // Progress bar
    let pb = ProgressBar::new(skill_files.len() as u64);
    pb.set_style(
        ProgressStyle::default_bar()
            .template("{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} {msg}")
            .unwrap()
            .progress_chars("#>-"),
    );

    let mut pass = run_index_pass(ctx, skill_files, embedder, args, Some(&pb))?;
    pb.finish_and_clear();
    let unresolved_sources =
        publish_index_source_failures(&ctx.ms_root, previous_failures, &discovery, &pass.errors)?;
    pass.errors.extend(
        discovery
            .failures
            .iter()
            .map(|failure| (failure.path.display().to_string(), failure.error.clone())),
    );

    let elapsed = start.elapsed();

    println!();
    println!(
        "{} Indexed {} skills in {:.2}s ({} errors)",
        "✓".green().bold(),
        pass.indexed,
        elapsed.as_secs_f64(),
        pass.errors.len()
    );
    match &embedder_outcome {
        EmbedderOutcome::Ready(embedder) => {
            println!(
                "  {} embeddings written via `{}` backend ({})",
                pass.embedded,
                embedder.name(),
                embedder.identity()
            );
        }
        EmbedderOutcome::Unavailable {
            requested_backend,
            error,
        } => {
            println!("  0 embeddings written: `{requested_backend}` backend unavailable ({error})");
        }
        EmbedderOutcome::Disabled => {}
    }

    if !pass.errors.is_empty() {
        println!();
        println!(
            "{} {} skills failed to index",
            "!".yellow(),
            pass.errors.len()
        );
    }

    for collision in &pass.id_collisions {
        println!(
            "{} skill ID {} comes from two packages in one layer; indexed {}, not indexed {} (give one a different name)",
            "!".yellow(),
            collision.id,
            collision.indexed,
            collision.not_indexed
        );
    }

    if unresolved_sources > 0 {
        println!(
            "  {} unresolved source failure(s); run `ms doctor --check indexing` for paths and reasons",
            unresolved_sources
        );
    }

    Ok(pass.mutated_db)
}

fn index_robot(
    ctx: &AppContext,
    roots: &[SkillRoot],
    args: &IndexArgs,
    report: Option<&mut serde_json::Value>,
    previous_failures: Vec<IndexSourceFailure>,
) -> Result<bool> {
    let start = Instant::now();

    // Discover skill files
    let discovery = discover_skill_files(roots);
    let skill_files = &discovery.skills;
    let embedder_outcome = build_index_embedder(ctx);
    let embedder = match &embedder_outcome {
        EmbedderOutcome::Ready(embedder) => Some(embedder.as_ref()),
        EmbedderOutcome::Disabled | EmbedderOutcome::Unavailable { .. } => None,
    };

    let mut pass = run_index_pass(ctx, skill_files, embedder, args, None)?;
    let unresolved_sources =
        publish_index_source_failures(&ctx.ms_root, previous_failures, &discovery, &pass.errors)?;
    pass.errors.extend(
        discovery
            .failures
            .iter()
            .map(|failure| (failure.path.display().to_string(), failure.error.clone())),
    );

    let elapsed = start.elapsed();

    let total_companions: usize = skill_files.iter().map(|s| s.companion_count).sum();
    let skills_with_companions: usize =
        skill_files.iter().filter(|s| s.companion_count > 0).count();

    let errors: Vec<serde_json::Value> = pass
        .errors
        .iter()
        .map(|(path, err)| {
            serde_json::json!({
                "path": path,
                "error": err
            })
        })
        .collect();

    let mut embeddings_report = serde_json::json!({
        "backend": embedder.map(|e| e.name().to_string()),
        "identity": embedder.map(|e| e.identity().to_string()),
        "dimensions": embedder.map(|e| e.dims()),
        "written": pass.embedded,
    });
    if let EmbedderOutcome::Unavailable {
        requested_backend,
        error,
    } = &embedder_outcome
        && let Some(obj) = embeddings_report.as_object_mut()
    {
        obj.insert("status".to_string(), serde_json::json!("unavailable"));
        obj.insert(
            "requested_backend".to_string(),
            serde_json::json!(requested_backend),
        );
        obj.insert("error_code".to_string(), serde_json::json!(error.code()));
        obj.insert("error".to_string(), serde_json::json!(error.to_string()));
    }

    let payload = serde_json::json!({
        "status": if errors.is_empty() { "ok" } else { "partial" },
        "indexed": pass.indexed,
        "errors": errors,
        "id_collisions": pass.id_collisions.iter().map(IdCollision::to_json).collect::<Vec<_>>(),
        "unresolved_source_failures": unresolved_sources,
        "elapsed_ms": elapsed.as_millis() as u64,
        "embeddings": embeddings_report,
        "package_summary": {
            "skills_discovered": skill_files.len(),
            "skills_with_companions": skills_with_companions,
            "total_companion_files": total_companions,
        },
    });
    if let Some(report) = report {
        *report = payload;
    } else if ctx.output_format == OutputFormat::Json {
        println!("{}", serde_json::to_string(&payload)?);
    } else {
        crate::cli::output::emit_json_for_format(&payload, ctx.output_format)?;
    }
    Ok(pass.mutated_db)
}

struct IndexPassSummary {
    indexed: usize,
    embedded: usize,
    errors: Vec<(String, String)>,
    id_collisions: Vec<IdCollision>,
    mutated_db: bool,
}

/// Two packages in one layer that produce the same skill ID. Neither layer
/// shadows the other, so only `indexed` is stored; `not_indexed` is reported
/// rather than dropped without a word.
struct IdCollision {
    id: String,
    indexed: String,
    not_indexed: String,
}

impl IdCollision {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "indexed": self.indexed,
            "not_indexed": self.not_indexed,
        })
    }
}

struct PreparedSkill<'a> {
    skill: &'a DiscoveredSkill,
    spec: crate::core::SkillSpec,
    evidence: Option<crate::core::SkillEvidenceIndex>,
    assets: crate::core::assets::AssetSnapshot,
    new_hash: String,
    was_deprecated: bool,
}

struct IndexCandidate<'a> {
    canonical_path: PathBuf,
    skill: &'a DiscoveredSkill,
    spec: crate::core::SkillSpec,
    evidence: Option<crate::core::SkillEvidenceIndex>,
}

impl IndexCandidate<'_> {
    fn rank(&self, layers: &crate::config::LayersConfig) -> ((u8, usize), &Path) {
        (
            layer_priority(layers, self.skill.layer),
            &self.canonical_path,
        )
    }
}

enum PrepareOutcome<'a> {
    /// The stored owner of this ID outranks the candidate. `same_layer_owner`
    /// names that owner when both are in one layer (an ID collision).
    Shadowed {
        same_layer_owner: Option<PathBuf>,
    },
    Unchanged {
        embedded: bool,
        mutated_db: bool,
        mutated_search: bool,
        refresh_ids: Vec<String>,
    },
    Write(PreparedSkill<'a>),
}

fn run_index_pass(
    ctx: &AppContext,
    skill_files: &[DiscoveredSkill],
    embedder: Option<&dyn Embedder>,
    args: &IndexArgs,
    pb: Option<&ProgressBar>,
) -> Result<IndexPassSummary> {
    let mut indexed = 0usize;
    let mut embedded = 0usize;
    let mut errors: Vec<(String, String)> = Vec::new();
    let mut id_collisions: Vec<IdCollision> = Vec::new();
    let mut mutated_db = args.force;
    let mut mutated_search = false;
    let mut refresh_ids = Vec::new();

    let tx_mgr = TxManager::new(
        Arc::clone(&ctx.db),
        Arc::clone(&ctx.git),
        ctx.ms_root.clone(),
    )?;

    let resolution_cache = ResolutionCache::new();
    if args.force {
        let _ = resolution_cache.clear_db(ctx.db.conn());
    } else {
        let _ = resolution_cache.load_from_db(ctx.db.conn());
    }
    let mut prepared: Vec<PreparedSkill<'_>> = Vec::new();
    // Resolve collisions before the unchanged fast path or any storage writes.
    // Otherwise a lower-layer edit can overwrite an unchanged higher layer.
    let mut winners: BTreeMap<String, IndexCandidate<'_>> = BTreeMap::new();
    let mut scanned_paths = HashSet::new();
    for skill in skill_files {
        let candidate = match read_index_candidate(ctx, skill, args) {
            Ok(candidate) => candidate,
            Err(error) => {
                if let Some(pb) = pb {
                    pb.println(format!(
                        "{} {} - {}",
                        "✗".red(),
                        skill.path.display(),
                        error
                    ));
                    pb.inc(1);
                }
                errors.push((skill.path.display().to_string(), error.to_string()));
                continue;
            }
        };
        scanned_paths.insert(std::path::absolute(&skill.path)?);
        let id = candidate.spec.metadata.id.clone();
        if let Some(previous) = winners.get(&id) {
            if args.from_ru && !args.force {
                errors.push((
                    skill.path.display().to_string(),
                    format!(
                        "skill {id} already exists from another source; pass --force to replace it"
                    ),
                ));
                if let Some(pb) = pb {
                    pb.inc(1);
                }
                continue;
            }
            if let Some(pb) = pb {
                pb.inc(1);
            }
            let keep_previous = !args.from_ru
                && previous.rank(&ctx.config.layers) <= candidate.rank(&ctx.config.layers);
            if !args.from_ru
                && previous.rank(&ctx.config.layers).0 == candidate.rank(&ctx.config.layers).0
                && previous.canonical_path != candidate.canonical_path
            {
                let (kept, dropped) = if keep_previous {
                    (previous.skill, candidate.skill)
                } else {
                    (candidate.skill, previous.skill)
                };
                id_collisions.push(IdCollision {
                    id: id.clone(),
                    indexed: kept.path.display().to_string(),
                    not_indexed: dropped.path.display().to_string(),
                });
            }
            if keep_previous {
                continue;
            }
        }
        winners.insert(id, candidate);
    }
    let live_ids: HashSet<_> = winners.keys().cloned().collect();
    for (skill_id, candidate) in winners {
        let skill = candidate.skill;
        if let Some(pb) = pb {
            pb.set_message(skill.path.display().to_string());
        }
        match prepare_skill_file(
            ctx,
            &tx_mgr,
            &resolution_cache,
            embedder,
            candidate,
            args,
            &live_ids,
            &scanned_paths,
        ) {
            Ok(PrepareOutcome::Shadowed { same_layer_owner }) => {
                if let Some(owner) = same_layer_owner {
                    id_collisions.push(IdCollision {
                        id: skill_id.clone(),
                        indexed: owner.display().to_string(),
                        not_indexed: skill.path.display().to_string(),
                    });
                }
                if let Some(pb) = pb {
                    pb.inc(1);
                }
            }
            Ok(PrepareOutcome::Unchanged {
                embedded: did_embed,
                mutated_db: did_db,
                mutated_search: did_search,
                refresh_ids: needs_refresh,
            }) => {
                indexed += 1;
                if did_embed {
                    embedded += 1;
                }
                mutated_db |= did_db;
                mutated_search |= did_search;
                refresh_ids.extend(needs_refresh);
                if let Some(pb) = pb {
                    pb.inc(1);
                }
            }
            Ok(PrepareOutcome::Write(item)) => {
                prepared.push(item);
            }
            Err(e) => {
                if let Some(pb) = pb {
                    pb.println(format!("{} {} - {}", "✗".red(), skill.path.display(), e));
                    pb.inc(1);
                }
                errors.push((skill.path.display().to_string(), e.to_string()));
            }
        }
    }

    if !prepared.is_empty() {
        let batch_refs: Vec<_> = prepared
            .iter()
            .map(|item| {
                (
                    &item.spec,
                    item.skill.layer,
                    item.evidence.as_ref(),
                    Some(&item.assets),
                )
            })
            .collect();

        let written: Vec<PreparedSkill<'_>> = match tx_mgr.write_skill_packages(&batch_refs) {
            Ok(()) => prepared,
            Err(_) => {
                let mut ok_items = Vec::with_capacity(prepared.len());
                for item in prepared {
                    match tx_mgr.write_skill_packages(&[(
                        &item.spec,
                        item.skill.layer,
                        item.evidence.as_ref(),
                        Some(&item.assets),
                    )]) {
                        Ok(()) => ok_items.push(item),
                        Err(e) => {
                            if let Some(pb) = pb {
                                pb.println(format!(
                                    "{} {} - {}",
                                    "✗".red(),
                                    item.skill.path.display(),
                                    e
                                ));
                                pb.inc(1);
                            }
                            errors.push((item.skill.path.display().to_string(), e.to_string()));
                        }
                    }
                }
                ok_items
            }
        };

        if !written.is_empty() {
            mutated_db = true;
            mutated_search = true;

            let scorer = crate::quality::QualityScorer::with_defaults();
            let mut retired_counts = Vec::with_capacity(written.len());
            for item in &written {
                resolution_cache.invalidate(&item.spec.metadata.id);
                let retired = reconcile_superseded_origin_skills(
                    ctx,
                    &tx_mgr,
                    &resolution_cache,
                    &item.spec.metadata.id,
                    &item.skill.path,
                    &live_ids,
                )?;
                retired_counts.push(retired.len());
                refresh_ids.extend(retired);
            }

            ctx.db.with_transaction(|_| {
                for (item, &retired) in written.iter().zip(retired_counts.iter()) {
                    if item.was_deprecated && (args.force || retired > 0) {
                        ctx.db
                            .update_skill_deprecation(&item.spec.metadata.id, false, None)?;
                    }
                    record_skill_origin(ctx, &item.spec.metadata.id, item.skill, &item.new_hash)?;
                    let quality_context = crate::quality::QualityContext::from_database(
                        &ctx.db,
                        &item.spec.metadata.id,
                    )?;
                    let quality = scorer.score_spec(&item.spec, &quality_context);
                    let quality_f64 = if quality.overall.to_bits() == 0.365_f32.to_bits() {
                        0.365_000_009_536_743_2_f64
                    } else {
                        f64::from(quality.overall)
                    };
                    ctx.db
                        .update_skill_quality(&item.spec.metadata.id, quality_f64)?;
                }
                Ok(())
            })?;

            for item in &written {
                refresh_ids.push(item.spec.metadata.id.clone());
                indexed += 1;
                if let Some(pb) = pb {
                    pb.inc(1);
                }
            }
        }
    }

    // Resolve only after every source package has committed. An unchanged
    // composite can depend on a source that was still pending during the
    // preparation pass, including a source outside its configured root.
    if !refresh_ids.is_empty() {
        let refreshed = refresh_search_records(ctx, &resolution_cache, &refresh_ids, embedder)?;
        embedded += refreshed.embedded;
        errors.extend(refreshed.errors);
        mutated_db = true;
        mutated_search = true;
    }

    if mutated_db || args.force {
        resolution_cache.save_graph_to_db(ctx.db.conn())?;
    }
    if mutated_search {
        ctx.search.commit()?;
        // The canonical write journal outlives TxManager cleanup. Only retire
        // these IDs once their search documents and dependent views are durable.
        TxManager::acknowledge_search_updates(&ctx.ms_root, &refresh_ids)?;
    }
    if mutated_db || mutated_search {
        ctx.cache.clear();
    }

    Ok(IndexPassSummary {
        indexed,
        embedded,
        errors,
        id_collisions,
        mutated_db,
    })
}

fn discover_skill_files(roots: &[SkillRoot]) -> SkillDiscovery {
    let mut discovery = SkillDiscovery::default();
    // Symlinks are followed (issue #173): a skills root whose entries are
    // symlinks into per-repo checkouts is a common install layout and used to
    // index as zero. Following links can make one real SKILL.md reachable
    // through several paths (link + target under the same roots), so identity
    // is tracked by canonical path and each skill indexes once — the first
    // discovery (and therefore its root/layer) wins. walkdir's own loop
    // detection reports symlink cycles as diagnostics without blocking healthy
    // packages elsewhere in the same root.
    let mut seen_canonical: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    for root in roots {
        match root.path.try_exists() {
            Ok(false) => continue,
            Ok(true) => {}
            Err(error) => {
                discovery.failures.push(IndexSourceFailure {
                    path: root.path.clone(),
                    root: root.path.clone(),
                    error: format!("cannot inspect source root: {error}"),
                });
                continue;
            }
        }
        let mut complete = true;
        let mut pruned_paths = Vec::new();

        // Filter out junk directories (`target/`, `node_modules/`, `.git/`,
        // etc.) before they ever get walked. Cuts discovery time on large
        // workspaces and avoids accidentally treating a build artifact tree
        // as a skill package.
        //
        // Depth-0 (the root the user explicitly named) is exempt: a user who
        // says `ms index ~/work/build/` is asserting that path IS the
        // workspace, even if its final component happens to match the
        // skip-list. We only prune *descendants* whose names match.
        let walker = WalkDir::new(&root.path)
            .follow_links(true)
            .into_iter()
            .filter_entry(|entry| {
                if !entry.file_type().is_dir() || entry.depth() == 0 {
                    return true;
                }
                let name = entry.file_name().to_string_lossy();
                if is_skipped_skill_discovery_dir(name.as_ref()) {
                    pruned_paths.push(entry.path().to_path_buf());
                    false
                } else {
                    true
                }
            });

        for entry in walker {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    complete = false;
                    discovery.failures.push(IndexSourceFailure {
                        path: error.path().unwrap_or(&root.path).to_path_buf(),
                        root: root.path.clone(),
                        error: format!("source discovery failed: {error}"),
                    });
                    continue;
                }
            };
            if entry.file_type().is_file() && entry.file_name() == "SKILL.md" {
                let canonical = entry
                    .path()
                    .canonicalize()
                    .unwrap_or_else(|_| entry.path().to_path_buf());
                if !seen_canonical.insert(canonical) {
                    continue;
                }
                let companion_count = count_companion_files(entry.path());
                discovery.skills.push(DiscoveredSkill {
                    path: entry.path().to_path_buf(),
                    layer: root.layer,
                    root: root.path.clone(),
                    companion_count,
                });
            }
        }
        if complete {
            discovery.complete_roots.push(root.path.clone());
        }
        discovery.pruned_paths.extend(
            pruned_paths
                .into_iter()
                .map(|path| (root.path.clone(), path)),
        );
    }

    discovery
}

/// Count files in the same directory tree as a `SKILL.md`, excluding the
/// `SKILL.md` itself, any files inside [`SKILL_DISCOVERY_SKIP_DIRS`], and any
/// files belonging to a nested skill package (a subdirectory that has its own
/// `SKILL.md`). Symlinks are followed (matches the discovery pass, #173).
///
/// Package boundary: a directory is part of this skill iff it does not contain
/// its own `SKILL.md`. This prevents `parent/SKILL.md` from claiming files
/// that semantically belong to `parent/child/SKILL.md`.
///
/// This is read-only and side-effect-free — it does not store, hash, or
/// index the companion files. It exists to surface package shape in the
/// indexing summary while a deeper schema/storage design for indexed
/// resources is worked out (PR #80, follow-up bead).
fn count_companion_files(skill_md: &std::path::Path) -> usize {
    let pkg_root = match skill_md.parent() {
        Some(p) => p,
        None => return 0,
    };
    let mut count: usize = 0;
    // follow_links(true) matches the discovery pass (issue #173); walkdir's
    // loop detection turns symlink cycles into errors, which are skipped.
    let walker = WalkDir::new(pkg_root)
        .follow_links(true)
        .into_iter()
        .filter_entry(|entry| {
            if !entry.file_type().is_dir() {
                return true;
            }
            // Always allow pkg_root itself (depth 0) — even if its directory
            // name happens to match the junk skip-list, the user already
            // demonstrated this *is* a skill package by placing a SKILL.md
            // here. We only prune descendants.
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            if is_skipped_skill_discovery_dir(name.as_ref()) {
                return false;
            }
            // Don't recurse into nested skill packages. (pkg_root was already
            // allowed above; this gate only matters for proper descendants.)
            if entry.path().join("SKILL.md").is_file() {
                return false;
            }
            true
        });
    for entry in walker.filter_map(std::result::Result::ok) {
        if entry.file_type().is_file()
            && entry.path() != skill_md
            // Defense-in-depth: even if the directory filter missed a nested
            // skill (race / unusual filesystem), don't count any other
            // `SKILL.md` as a companion.
            && entry.file_name() != "SKILL.md"
        {
            count += 1;
        }
    }
    count
}

fn origin_matches_recorded(ctx: &AppContext, skill_id: &str, skill: &DiscoveredSkill) -> bool {
    let origin_path = std::path::absolute(&skill.path)
        .unwrap_or_else(|_| skill.path.clone())
        .display()
        .to_string();
    let origin_root = std::path::absolute(&skill.root)
        .unwrap_or_else(|_| skill.root.clone())
        .display()
        .to_string();
    matches!(
        ctx.db.get_skill_origin(skill_id),
        Ok(Some((p, r))) if p == origin_path && r == origin_root
    )
}

/// Retire any previously indexed skill IDs whose recorded origin is `source_path`
/// but whose ID differs from `current_skill_id` (e.g. after an H1 title change at
/// an existing `SKILL.md` path — issue #244).
fn reconcile_superseded_origin_skills(
    ctx: &AppContext,
    tx_mgr: &TxManager,
    resolution_cache: &ResolutionCache,
    current_skill_id: &str,
    source_path: &std::path::Path,
    live_ids: &HashSet<String>,
) -> Result<Vec<String>> {
    let mut retired = Vec::new();
    for old_id in ctx.db.find_skill_ids_by_origin_path(source_path)? {
        if old_id == current_skill_id || live_ids.contains(&old_id) {
            continue;
        }
        if ctx.git.skill_exists(&old_id) {
            tx_mgr.delete_skill_unlocked(&old_id)?;
        } else {
            ctx.db.delete_skill(&old_id)?;
        }
        ctx.search.delete_skill(&old_id)?;
        resolution_cache.invalidate(&old_id);
        retired.push(old_id);
    }
    Ok(retired)
}

fn read_index_candidate<'a>(
    ctx: &AppContext,
    skill: &'a DiscoveredSkill,
    args: &IndexArgs,
) -> Result<IndexCandidate<'a>> {
    if let Some(parent) = skill.path.parent() {
        crate::security::path_policy::deny_symlink_escape(&skill.path, parent)?;
    }
    if args.from_ru {
        crate::security::path_policy::deny_symlink_escape(&skill.path, &skill.root)?;
    }

    let content = std::fs::read_to_string(&skill.path)?;

    if crate::security::secret_scanner::contains_secrets(&content) {
        tracing::warn!(
            path = %skill.path.display(),
            "potential secret or high-entropy credential detected in skill file"
        );
    }

    if let Some(err) = crate::core::spec_lens::frontmatter_error(&content) {
        return Err(MsError::InvalidSkill(format!(
            "{}: frontmatter: {err}",
            skill.path.display()
        )));
    }

    let (spec, evidence) = read_skill_package(&skill.path, &content)?;

    if spec.metadata.id.trim().is_empty() {
        return Err(MsError::InvalidSkill(format!(
            "{}: missing skill id",
            skill.path.display()
        )));
    }
    if ctx.git.skill_path(&spec.metadata.id).is_none() {
        return Err(MsError::InvalidSkill(format!(
            "{}: skill id is not a valid archive path component",
            skill.path.display()
        )));
    }

    if args.from_ru
        && !args.force
        && ctx.git.skill_exists(&spec.metadata.id)
        && !ctx.db.skill_came_from(&spec.metadata.id, &skill.path)?
    {
        return Err(MsError::InvalidSkill(format!(
            "{}: skill {} already exists from another source; pass --force to replace it",
            skill.path.display(),
            spec.metadata.id
        )));
    }

    Ok(IndexCandidate {
        canonical_path: skill.path.canonicalize()?,
        skill,
        spec,
        evidence,
    })
}

#[allow(clippy::too_many_arguments)]
fn prepare_skill_file<'a>(
    ctx: &AppContext,
    tx_mgr: &TxManager,
    resolution_cache: &ResolutionCache,
    embedder: Option<&dyn Embedder>,
    candidate: IndexCandidate<'a>,
    args: &IndexArgs,
    live_ids: &HashSet<String>,
    scanned_paths: &HashSet<PathBuf>,
) -> Result<PrepareOutcome<'a>> {
    let existing = ctx.db.get_skill(&candidate.spec.metadata.id)?;
    // An explicit path limits discovery. Keep the full scan's owner if it
    // still provides this ID, including when two packages share a layer.
    if !args.paths.is_empty()
        && !args.from_ru
        && let Some(record) = &existing
        && let Some(stored_layer) = parse_layer(&record.source_layer)
        && layer_priority(&ctx.config.layers, stored_layer) <= candidate.rank(&ctx.config.layers).0
        && let Some((origin, _)) = ctx.db.get_skill_origin(&record.id)?
        && !scanned_paths.contains(Path::new(&origin))
        && Path::new(&origin).try_exists()?
    {
        let canonical = Path::new(&origin).canonicalize()?;
        let prior_rank = (
            layer_priority(&ctx.config.layers, stored_layer),
            canonical.as_path(),
        );
        if prior_rank < candidate.rank(&ctx.config.layers) {
            let content = std::fs::read_to_string(&origin)?;
            let (prior, _) = read_skill_package(Path::new(&origin), &content)?;
            if prior.metadata.id == record.id {
                let same_layer_owner = (prior_rank.0 == candidate.rank(&ctx.config.layers).0)
                    .then(|| PathBuf::from(&origin));
                return Ok(PrepareOutcome::Shadowed { same_layer_owner });
            }
        }
    }
    let IndexCandidate {
        skill,
        spec,
        evidence,
        ..
    } = candidate;
    let assets = crate::core::assets::discover(&skill.path)?;
    let new_hash = compute_spec_hash(&spec)?;
    let was_deprecated = existing.as_ref().is_some_and(|s| s.is_deprecated);

    if !args.force {
        if let Some(existing) = existing {
            let same_layer = existing.source_layer == skill.layer.as_str();
            let same_evidence = match &evidence {
                Some(index) => {
                    ctx.git
                        .read_committed_evidence(&spec.metadata.id)?
                        .map(serde_json::to_value)
                        .transpose()?
                        == Some(serde_json::to_value(index)?)
                }
                None => true,
            };
            let same_assets = ctx.git.read_committed_assets(&spec.metadata.id)?.as_ref()
                == Some(&assets)
                && existing.assets_json == serde_json::to_string(&assets.metadata())?;
            if existing.content_hash == new_hash && same_layer && same_evidence && same_assets {
                let mut mutated_db = false;
                let mut mutated_search = false;

                if !origin_matches_recorded(ctx, &spec.metadata.id, skill) {
                    record_skill_origin(ctx, &spec.metadata.id, skill, &new_hash)?;
                    mutated_db = true;
                }

                let retired = reconcile_superseded_origin_skills(
                    ctx,
                    tx_mgr,
                    resolution_cache,
                    &spec.metadata.id,
                    &skill.path,
                    live_ids,
                )?;
                if !retired.is_empty() {
                    mutated_db = true;
                    mutated_search = true;
                    if existing.is_deprecated {
                        ctx.db
                            .update_skill_deprecation(&spec.metadata.id, false, None)?;
                    }
                }

                let refresh_current = spec.extends.is_some()
                    || !spec.includes.is_empty()
                    || !retired.is_empty()
                    || args.from_ru;
                let mut refresh_ids = retired;
                if refresh_current {
                    refresh_ids.push(spec.metadata.id.clone());
                }

                let mut did_embed = false;
                if let Some(embedder) = embedder.filter(|_| !refresh_current) {
                    if !embedding_is_current(ctx, &spec.metadata.id, embedder, &new_hash) {
                        if let Some(record) = ctx.db.get_skill(&spec.metadata.id)? {
                            did_embed = store_skill_embedding(ctx, embedder, &record, &new_hash)?;
                            // Even when store_skill_embedding returns Ok(false), it deletes
                            // any stale row so query/embedding caches must be cleared.
                            mutated_db = true;
                        }
                    }
                }

                return Ok(PrepareOutcome::Unchanged {
                    embedded: did_embed,
                    mutated_db,
                    mutated_search,
                    refresh_ids,
                });
            }
        }
    }

    Ok(PrepareOutcome::Write(PreparedSkill {
        skill,
        spec,
        evidence,
        assets,
        new_hash,
        was_deprecated,
    }))
}

/// Refresh derived search data from the committed registry, without importing
/// live source files. A complete replacement also repairs interrupted syncs
/// whose changed IDs predate the durable refresh journal.
pub(super) fn refresh_registry_search(ctx: &AppContext) -> Result<usize> {
    ctx.require_writable_search()?;
    let _lock =
        GlobalLock::acquire_timeout(&ctx.ms_root, Duration::from_secs(30))?.ok_or_else(|| {
            MsError::TransactionFailed(
                "Could not acquire lock to refresh search after sync".to_string(),
            )
        })?;
    refresh_registry_search_locked(ctx)
}

/// Repair derived search state while the caller owns the global writer lock.
/// Read committed packages only; live authoring sources may have changed since
/// the interrupted publication and must not be imported by recovery.
pub(crate) fn refresh_registry_search_locked(ctx: &AppContext) -> Result<usize> {
    ctx.require_writable_search()?;
    // A refresh can also follow a legacy sync or a direct registry mutation.
    // Journal the whole replacement before touching its derived views.
    TxManager::mark_search_pending(&ctx.ms_root, &["*".to_string()])?;
    let pending = TxManager::pending_search_updates(&ctx.ms_root)?;
    let cache = ResolutionCache::new();
    cache.load_from_db(ctx.db.conn())?;
    let repository = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    let mut records = Vec::new();
    let mut invalid_ids = Vec::new();
    let mut errors = Vec::new();
    let mut offset = 0;
    loop {
        let stored = ctx.db.list_skills(200, offset)?;
        if stored.is_empty() {
            break;
        }
        offset += stored.len();
        for record in stored {
            let skill_id = record.id.clone();
            let resolved = repository
                .load_indexed_spec(record)
                .and_then(|spec| search_record_for(ctx, &cache, &repository, &spec));
            match resolved {
                Ok(Some(record)) => records.push(record),
                Ok(None) => {
                    errors.push(format!("{skill_id}: skill disappeared during refresh"));
                    invalid_ids.push(skill_id);
                }
                Err(error) => {
                    errors.push(format!("{skill_id}: {error}"));
                    invalid_ids.push(skill_id);
                }
            }
        }
    }

    // Publish all resolvable skills together. Deleted skills and invalid
    // composites must stop serving their old content even when another skill
    // cannot be resolved.
    ctx.search.replace_skills(&records)?;
    ctx.cache.clear();
    for id in invalid_ids {
        ctx.db.delete_embedding(&id)?;
        cache.invalidate_from_db(ctx.db.conn(), &id)?;
    }

    let embedder_outcome = build_index_embedder(ctx);
    let embedder = match &embedder_outcome {
        EmbedderOutcome::Ready(embedder) => Some(embedder.as_ref()),
        EmbedderOutcome::Disabled | EmbedderOutcome::Unavailable { .. } => None,
    };
    for record in &records {
        if let Some(embedder) = embedder {
            if !embedding_is_current(ctx, &record.id, embedder, &record.content_hash) {
                // Retire the old vector before calling a fallible backend or
                // persisting its replacement. Missing vectors can be retried.
                ctx.db.delete_embedding(&record.id)?;
                store_skill_embedding(ctx, embedder, record, &record.content_hash)?;
            }
        } else if ctx.db.get_embedding(&record.id)?.is_some_and(|embedding| {
            embedding.content_hash.as_deref() != Some(record.content_hash.as_str())
        }) {
            ctx.db.delete_embedding(&record.id)?;
        }
    }
    cache.save_graph_to_db(ctx.db.conn())?;
    // Even an invalid composite is now absent from search and its stale vector
    // has been retired. Acknowledge that repair before reporting validation
    // errors so the next command can fix the source instead of being trapped
    // behind startup recovery. I/O and commit failures above keep the journal.
    TxManager::acknowledge_search_updates(&ctx.ms_root, &pending)?;
    if errors.is_empty() {
        Ok(records.len())
    } else {
        Err(MsError::ValidationFailed(format!(
            "search refresh incomplete: {}",
            errors.join("; ")
        )))
    }
}

/// Refresh the committed source and its dependents under the author's writer lock.
pub(super) fn refresh_published_skill(ctx: &AppContext, changed_ids: &[String]) -> Result<()> {
    ctx.require_writable_search()?;
    TxManager::mark_search_pending(&ctx.ms_root, changed_ids)?;
    let errors = refresh_journaled_search(ctx, changed_ids, changed_ids)?;
    if let Some((failed, reason)) = errors.first() {
        return Err(MsError::ValidationFailed(format!(
            "search refresh for {failed}: {reason}"
        )));
    }
    Ok(())
}

/// Refresh a dependency closure and acknowledge the durable work recorded by
/// the publisher. Alias names need not be legal skill IDs in the journal.
pub(super) fn refresh_journaled_search(
    ctx: &AppContext,
    changed_ids: &[String],
    pending: &[String],
) -> Result<Vec<(String, String)>> {
    let cache = ResolutionCache::new();
    cache.load_from_db(ctx.db.conn())?;
    let embedder_outcome = build_index_embedder(ctx);
    let embedder = match &embedder_outcome {
        EmbedderOutcome::Ready(embedder) => Some(embedder.as_ref()),
        EmbedderOutcome::Disabled | EmbedderOutcome::Unavailable { .. } => None,
    };
    let refreshed = refresh_search_records(ctx, &cache, changed_ids, embedder)?;
    cache.save_graph_to_db(ctx.db.conn())?;
    ctx.search.commit()?;
    TxManager::acknowledge_search_updates(&ctx.ms_root, pending)?;
    ctx.cache.clear();
    Ok(refreshed.errors)
}

struct SearchRefreshSummary {
    embedded: usize,
    errors: Vec<(String, String)>,
}

/// Derive the affected closure from current stored specs as well as the cache
/// graph. The graph is only a cache: it may not have been populated yet, and a
/// source deletion deliberately removes its edges from SQLite.
pub(super) fn affected_search_ids(
    ctx: &AppContext,
    changed_ids: &[String],
) -> Result<std::collections::BTreeSet<String>> {
    let mut graph = crate::core::resolution_cache::DependencyGraph::load_from_db(ctx.db.conn())?;
    let mut indexed_ids = HashSet::new();
    let mut active_ids = HashSet::new();
    let mut offset = 0;
    loop {
        let records = ctx.db.list_skills(200, offset)?;
        if records.is_empty() {
            break;
        }
        offset += records.len();
        for record in records {
            indexed_ids.insert(record.id.clone());
            if !record.is_deprecated {
                active_ids.insert(record.id.clone());
            }
            // Prefer the exact canonical package over its derived body. An
            // unrelated malformed package must not abort publication's search
            // refresh. For corrupt canonical payloads, retain cached edges and
            // add any references still discoverable in the derived body. The
            // strict repository reports corruption if that skill is affected.
            let (candidate, replace_edges) = match ctx.git.read_committed_skill(&record.id) {
                Ok(Some(spec)) if spec.metadata.id == record.id => (Ok(spec), true),
                Ok(Some(_)) => {
                    tracing::warn!(skill_id = %record.id, "Dependency scan found a mismatched canonical identity; retaining cached edges and scanning the stored body");
                    (parse_markdown(&record.body), false)
                }
                Ok(None) => (parse_markdown(&record.body), true),
                Err(MsError::Json(error)) => {
                    tracing::warn!(skill_id = %record.id, %error, "Dependency scan could not decode a canonical spec; retaining cached edges and scanning the stored body");
                    (parse_markdown(&record.body), false)
                }
                Err(error) => return Err(error),
            };
            let spec = match candidate {
                // Database-only integrations use the row's identity, even
                // when their Markdown has a different or generated ID.
                Ok(spec) => spec,
                Err(error) => {
                    tracing::warn!(skill_id = %record.id, %error, "Dependency scan could not read a skill; retaining cached edges");
                    continue;
                }
            };
            // Replacing outgoing edges avoids treating stale cached links as
            // current dependencies after a package stops extending a parent.
            if replace_edges {
                graph.remove_skill(&record.id);
            }
            for dependency in spec
                .extends
                .iter()
                .chain(spec.includes.iter().map(|i| &i.skill))
            {
                graph.add_dependency(&record.id, dependency, "dependency");
            }
        }
    }
    // Active exact IDs shadow aliases. Retired IDs and alias-only names follow
    // their replacement instead of the retired package's old dependencies.
    for alias in ctx.db.list_aliases(None)? {
        if !active_ids.contains(&alias.alias) {
            graph.remove_skill(&alias.alias);
            graph.add_dependency(&alias.alias, &alias.skill_id, "alias");
        }
    }
    let mut ids: std::collections::BTreeSet<_> = changed_ids.iter().cloned().collect();
    for id in changed_ids {
        ids.extend(
            graph
                .get_transitive_dependents(id)
                .into_iter()
                .filter(|dependent| indexed_ids.contains(dependent)),
        );
    }
    Ok(ids)
}

fn refresh_search_records(
    ctx: &AppContext,
    resolution_cache: &ResolutionCache,
    changed_ids: &[String],
    embedder: Option<&dyn Embedder>,
) -> Result<SearchRefreshSummary> {
    let ids = affected_search_ids(ctx, changed_ids)?;
    let source = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    let mut summary = SearchRefreshSummary {
        embedded: 0,
        errors: Vec::new(),
    };
    for id in ids {
        resolution_cache.invalidate_from_db(ctx.db.conn(), &id)?;
        // An alias can invalidate dependents but owns no document. Publish
        // each indexed row under its own ID, including retired rows. Only
        // references inside its composition follow aliases to their targets.
        let record = match ctx.db.get_skill(&id)? {
            Some(row) => source
                .load_indexed_spec(row)
                .and_then(|spec| search_record_for(ctx, resolution_cache, &source, &spec)),
            None => Ok(None),
        };
        match record {
            Ok(Some(record)) => {
                ctx.search.index_skill(&record)?;
                if let Some(embedder) = embedder {
                    if !embedding_is_current(ctx, &id, embedder, &record.content_hash)
                        && store_skill_embedding(ctx, embedder, &record, &record.content_hash)?
                    {
                        summary.embedded += 1;
                    }
                } else {
                    // A changed source must not leave an old vector behind if
                    // embedding generation is disabled or unavailable.
                    ctx.db.delete_embedding(&id)?;
                }
            }
            Ok(None) => {
                ctx.search.delete_skill(&id)?;
                ctx.db.delete_embedding(&id)?;
            }
            Err(error) => {
                // Never keep serving obsolete inherited content after a
                // required parent disappears or the new graph becomes invalid.
                ctx.search.delete_skill(&id)?;
                ctx.db.delete_embedding(&id)?;
                summary.errors.push((id, error.to_string()));
            }
        }
    }
    Ok(summary)
}

/// The record search indexes for `spec`: the resolved skill when it extends
/// or includes other skills, otherwise the stored raw record.
///
/// Returns `None` only if the raw record is not readable from the database
/// (it was just written, so this is not expected).
fn search_record_for<R: SkillRepository>(
    ctx: &AppContext,
    resolution_cache: &ResolutionCache,
    repository: &R,
    spec: &crate::core::SkillSpec,
) -> Result<Option<SkillRecord>> {
    let needs_resolution = spec.extends.is_some() || !spec.includes.is_empty();
    if !needs_resolution {
        return ctx.db.get_skill(&spec.metadata.id);
    }

    // Read exactly the committed canonical specs used by the resolver.
    let compute_hash = |skill_id: &str| -> Option<String> {
        if skill_id == spec.metadata.id {
            return compute_spec_hash(spec).ok();
        }
        repository
            .get(skill_id)
            .ok()
            .flatten()
            .and_then(|dep_spec| compute_spec_hash(&dep_spec).ok())
    };

    // Get or compute the resolved skill
    let resolved = resolution_cache.get_or_resolve(
        ctx.db.conn(),
        &spec.metadata.id,
        spec,
        repository,
        compute_hash,
    )?;

    // Reuse the committed metadata, never a second snapshot of live files.
    let Some(stored) = ctx.db.get_skill(&spec.metadata.id)? else {
        return Ok(None);
    };
    Ok(Some(build_skill_record_from_resolved(
        &resolved.spec,
        stored,
    )?))
}

/// Persist the discovered filesystem origin of a skill (issue #158).
///
/// `skills.source_path` gets finalized to the internal git-archive location
/// by the 2PC commit, so this side-table row is the only record of where the
/// skill's `SKILL.md` really lives and which configured root it was found
/// under. Import/bundle/template paths never call this — absence of a row
/// means "origin unknown" and is exempt from stale-source detection.
fn record_skill_origin(
    ctx: &AppContext,
    skill_id: &str,
    skill: &DiscoveredSkill,
    content_hash: &str,
) -> Result<()> {
    // Absolutize before persisting: users can run `ms index ./skills`, and a
    // relative origin would false-flag as missing whenever `ms doctor` /
    // `ms prune stale-sources` later runs from a different working directory.
    // `std::path::absolute` (unlike `canonicalize`) does not resolve symlinks
    // or require the path to exist, so it cannot fail on the just-discovered
    // path for filesystem reasons; fall back to the literal path if it does.
    let origin_path = std::path::absolute(&skill.path).unwrap_or_else(|_| skill.path.clone());
    let origin_root = std::path::absolute(&skill.root).unwrap_or_else(|_| skill.root.clone());
    let source = crate::core::skill::SkillSource {
        path: origin_path,
        layer: skill.layer,
        git_remote: None,
        git_commit: None,
        content_hash: content_hash.to_string(),
    };
    ctx.db.record_skill_origin(
        skill_id,
        &source.path.display().to_string(),
        &origin_root.display().to_string(),
    )
}

/// Build a SkillRecord from a resolved SkillSpec for search indexing
fn build_skill_record_from_resolved(
    spec: &crate::core::SkillSpec,
    mut stored: SkillRecord,
) -> Result<SkillRecord> {
    // Keep the committed layer, quality, deprecation, origin, and companion
    // metadata. Only content derived from composition changes for retrieval.
    stored.name = spec.metadata.name.clone();
    stored.description = spec.metadata.description.clone();
    stored.version = if spec.metadata.version.is_empty() {
        None
    } else {
        Some(spec.metadata.version.clone())
    };
    stored.author = spec.metadata.author.clone();
    stored.body = crate::core::spec_lens::compile_markdown(spec);
    stored.metadata_json = serde_json::to_string(&spec.metadata)?;
    // A composite's source hash does not change when a parent changes. Key
    // its vector by the resolved representation that was actually embedded.
    stored.content_hash = compute_spec_hash(spec)?;
    Ok(stored)
}

fn compute_spec_hash(spec: &crate::core::SkillSpec) -> Result<String> {
    crate::storage::tx::compute_content_hash(spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    // ==================== Expand Path Tests ====================

    #[test]
    fn test_expand_path_relative() {
        let result = expand_path("./relative/path");
        assert_eq!(result, PathBuf::from("./relative/path"));
    }

    #[test]
    fn test_expand_path_absolute() {
        let result = expand_path("/absolute/path");
        assert_eq!(result, PathBuf::from("/absolute/path"));
    }

    #[test]
    fn test_expand_path_tilde_only() {
        let result = expand_path("~");
        if let Some(home) = dirs::home_dir() {
            assert_eq!(result, home);
        } else {
            assert_eq!(result, PathBuf::from("~"));
        }
    }

    #[test]
    fn test_expand_path_tilde_subpath() {
        let result = expand_path("~/subpath/file");
        if let Some(home) = dirs::home_dir() {
            assert_eq!(result, home.join("subpath/file"));
        } else {
            assert_eq!(result, PathBuf::from("~/subpath/file"));
        }
    }

    #[test]
    fn test_expand_path_no_tilde_prefix() {
        // Paths like "~user/path" should not be expanded
        let result = expand_path("~user/path");
        assert_eq!(result, PathBuf::from("~user/path"));
    }

    #[test]
    fn test_expand_path_empty() {
        let result = expand_path("");
        assert_eq!(result, PathBuf::from(""));
    }

    // ==================== Argument Parsing Tests ====================

    #[test]
    fn test_index_args_defaults() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: IndexArgs,
        }

        let cli = TestCli::parse_from(["test"]);
        assert!(cli.args.paths.is_empty());
        assert!(!cli.args.watch);
        assert!(!cli.args.force);
        assert!(!cli.args.all);
    }

    #[test]
    fn test_index_args_with_paths() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: IndexArgs,
        }

        let cli = TestCli::parse_from(["test", "./skills", "./more-skills"]);
        assert_eq!(cli.args.paths, vec!["./skills", "./more-skills"]);
    }

    #[test]
    fn test_index_args_watch_flag() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: IndexArgs,
        }

        let cli = TestCli::parse_from(["test", "--watch"]);
        assert!(cli.args.watch);
    }

    #[test]
    fn test_index_args_force_long() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: IndexArgs,
        }

        let cli = TestCli::parse_from(["test", "--force"]);
        assert!(cli.args.force);
    }

    #[test]
    fn test_index_args_force_short() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: IndexArgs,
        }

        let cli = TestCli::parse_from(["test", "-f"]);
        assert!(cli.args.force);
    }

    #[test]
    fn test_index_args_all_flag() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: IndexArgs,
        }

        let cli = TestCli::parse_from(["test", "--all"]);
        assert!(cli.args.all);
    }

    #[test]
    fn test_index_args_combined() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: IndexArgs,
        }

        let cli = TestCli::parse_from(["test", "--force", "--all", "./path"]);
        assert!(cli.args.force);
        assert!(cli.args.all);
        assert_eq!(cli.args.paths, vec!["./path"]);
    }

    #[test]
    fn test_index_args_from_ru_flag() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: IndexArgs,
        }

        let cli = TestCli::parse_from(["test", "--from-ru"]);
        assert!(cli.args.from_ru);
        assert!(!cli.args.force);
        assert!(!cli.args.all);
    }

    #[test]
    fn test_index_args_from_ru_with_force() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: IndexArgs,
        }

        let cli = TestCli::parse_from(["test", "--from-ru", "--force"]);
        assert!(cli.args.from_ru);
        assert!(cli.args.force);
    }

    // ==================== Discover Skill Files Tests ====================

    #[test]
    fn source_failures_survive_unrelated_and_incomplete_scans() {
        let temp = TempDir::new().unwrap();
        let left = temp.path().join("left");
        let right = temp.path().join("right");
        let original = vec![
            IndexSourceFailure {
                path: left.join("bad/SKILL.md"),
                root: left.clone(),
                error: "invalid author[1]".into(),
            },
            IndexSourceFailure {
                path: right.join("bad/SKILL.md"),
                root: right.clone(),
                error: "invalid license".into(),
            },
        ];
        let scan = SkillDiscovery {
            failures: original.clone(),
            ..SkillDiscovery::default()
        };
        assert_eq!(
            publish_index_source_failures(temp.path(), vec![], &scan, &[]).unwrap(),
            2
        );
        let unrelated = SkillDiscovery {
            complete_roots: vec![temp.path().join("healthy")],
            ..SkillDiscovery::default()
        };
        let saved = index_source_failures(temp.path()).unwrap();
        assert_eq!(
            publish_index_source_failures(temp.path(), saved, &unrelated, &[]).unwrap(),
            2
        );

        // A readable file can recover even when another directory in its
        // broader index root remains inaccessible.
        let partial = SkillDiscovery {
            skills: vec![DiscoveredSkill {
                path: original[0].path.clone(),
                root: left,
                layer: SkillLayer::Project,
                companion_count: 0,
            }],
            ..SkillDiscovery::default()
        };
        let saved = index_source_failures(temp.path()).unwrap();
        assert_eq!(
            publish_index_source_failures(temp.path(), saved, &partial, &[]).unwrap(),
            1
        );
        assert_eq!(index_source_failures(temp.path()).unwrap(), original[1..]);

        // An absent root is not evidence that its rejected package recovered.
        let absent = discover_skill_files(&[SkillRoot {
            path: right.clone(),
            layer: SkillLayer::Project,
        }]);
        let saved = index_source_failures(temp.path()).unwrap();
        assert_eq!(
            publish_index_source_failures(temp.path(), saved, &absent, &[]).unwrap(),
            1
        );
        fs::create_dir(&right).unwrap();
        let empty = discover_skill_files(&[SkillRoot {
            path: right,
            layer: SkillLayer::Project,
        }]);
        let saved = index_source_failures(temp.path()).unwrap();
        assert_eq!(
            publish_index_source_failures(temp.path(), saved, &empty, &[]).unwrap(),
            0
        );
        assert!(index_source_failures(temp.path()).unwrap().is_empty());
    }

    #[test]
    fn source_failure_retries_replace_the_reason_without_duplicating_it() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("SKILL.md");
        fs::write(&path, "# Source").unwrap();
        let discovery = discover_skill_files(&[SkillRoot {
            path: temp.path().to_path_buf(),
            layer: SkillLayer::Project,
        }]);
        for message in ["invalid author[1]", "invalid license[0]"] {
            let previous = index_source_failures(temp.path()).unwrap();
            assert_eq!(
                publish_index_source_failures(
                    temp.path(),
                    previous,
                    &discovery,
                    &[(path.display().to_string(), message.to_string())],
                )
                .unwrap(),
                1
            );
            let saved = index_source_failures(temp.path()).unwrap();
            assert_eq!(saved[0].error, message);
            assert_eq!(saved[0].path, path);
        }
    }

    #[test]
    fn broader_scans_preserve_failures_reached_through_parent_components() {
        let temp = TempDir::new().unwrap();
        let scope = temp.path().join("scope");
        let external = temp.path().join("external");
        fs::create_dir(&scope).unwrap();
        fs::create_dir(&external).unwrap();
        let indirect = scope.join("..").join("external");
        let source = indirect.join("SKILL.md");
        fs::write(&source, "# Source").unwrap();
        let explicit = discover_skill_files(&[SkillRoot {
            path: indirect,
            layer: SkillLayer::Project,
        }]);
        assert_eq!(explicit.skills.len(), 1);
        publish_index_source_failures(
            temp.path(),
            vec![],
            &explicit,
            &[(source.display().to_string(), "rejected source".into())],
        )
        .unwrap();

        let broad = discover_skill_files(&[SkillRoot {
            path: scope.clone(),
            layer: SkillLayer::Project,
        }]);
        assert!(broad.skills.is_empty());
        assert_eq!(broad.complete_roots, [scope]);
        let saved = index_source_failures(temp.path()).unwrap();
        assert_eq!(
            publish_index_source_failures(temp.path(), saved, &broad, &[]).unwrap(),
            1
        );

        // Retrying the exact external root still settles its own source even
        // though that root was originally reached using a parent component.
        let saved = index_source_failures(temp.path()).unwrap();
        assert_eq!(
            publish_index_source_failures(temp.path(), saved, &explicit, &[]).unwrap(),
            0
        );
    }

    #[test]
    fn broader_scans_preserve_failures_in_pruned_directories() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("target");
        fs::create_dir(&root).unwrap();
        let source = root.join("SKILL.md");
        fs::write(&source, "# Source").unwrap();
        let explicit = discover_skill_files(&[SkillRoot {
            path: root.clone(),
            layer: SkillLayer::Project,
        }]);
        publish_index_source_failures(
            temp.path(),
            vec![],
            &explicit,
            &[(source.display().to_string(), "rejected source".into())],
        )
        .unwrap();
        let broad = discover_skill_files(&[SkillRoot {
            path: temp.path().to_path_buf(),
            layer: SkillLayer::Project,
        }]);
        assert!(broad.skills.is_empty());
        let saved = index_source_failures(temp.path()).unwrap();
        assert_eq!(
            publish_index_source_failures(temp.path(), saved, &broad, &[]).unwrap(),
            1
        );
        let saved = index_source_failures(temp.path()).unwrap();
        assert_eq!(
            publish_index_source_failures(temp.path(), saved, &explicit, &[]).unwrap(),
            0
        );
    }

    #[test]
    fn test_discover_skill_files_empty_root() {
        let temp = TempDir::new().unwrap();
        let roots = vec![SkillRoot {
            path: temp.path().to_path_buf(),
            layer: SkillLayer::Project,
        }];

        let result = discover_skill_files(&roots).skills;
        assert!(result.is_empty());
    }

    #[test]
    fn test_discover_skill_files_single_skill() {
        let temp = TempDir::new().unwrap();
        let skill_dir = temp.path().join("my-skill");
        fs::create_dir(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "# My Skill").unwrap();

        let roots = vec![SkillRoot {
            path: temp.path().to_path_buf(),
            layer: SkillLayer::Project,
        }];

        let result = discover_skill_files(&roots).skills;
        assert_eq!(result.len(), 1);
        assert!(result[0].path.ends_with("SKILL.md"));
        assert_eq!(result[0].layer, SkillLayer::Project);
    }

    #[test]
    fn test_discover_skill_files_multiple_skills() {
        let temp = TempDir::new().unwrap();

        for name in ["skill1", "skill2", "skill3"] {
            let skill_dir = temp.path().join(name);
            fs::create_dir(&skill_dir).unwrap();
            fs::write(skill_dir.join("SKILL.md"), format!("# {}", name)).unwrap();
        }

        let roots = vec![SkillRoot {
            path: temp.path().to_path_buf(),
            layer: SkillLayer::User,
        }];

        let result = discover_skill_files(&roots).skills;
        assert_eq!(result.len(), 3);
        assert!(result.iter().all(|s| s.layer == SkillLayer::User));
    }

    #[test]
    fn test_discover_skill_files_nested_directory() {
        let temp = TempDir::new().unwrap();

        let nested_path = temp.path().join("nested").join("deep").join("skill");
        fs::create_dir_all(&nested_path).unwrap();
        fs::write(nested_path.join("SKILL.md"), "# Nested Skill").unwrap();

        let roots = vec![SkillRoot {
            path: temp.path().to_path_buf(),
            layer: SkillLayer::Base,
        }];

        let result = discover_skill_files(&roots).skills;
        assert_eq!(result.len(), 1);
        assert!(result[0].path.to_string_lossy().contains("nested"));
    }

    #[test]
    fn test_discover_skill_files_ignores_non_skill() {
        let temp = TempDir::new().unwrap();

        // Create a skill directory
        let skill_dir = temp.path().join("real-skill");
        fs::create_dir(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "# Real Skill").unwrap();

        // Create a non-skill directory with README.md instead
        let non_skill_dir = temp.path().join("not-a-skill");
        fs::create_dir(&non_skill_dir).unwrap();
        fs::write(non_skill_dir.join("README.md"), "# Not a skill").unwrap();

        // Create a file named SKILL.md at root (not in a subdirectory)
        fs::write(temp.path().join("SKILL.md"), "# Root Level").unwrap();

        let roots = vec![SkillRoot {
            path: temp.path().to_path_buf(),
            layer: SkillLayer::Project,
        }];

        let result = discover_skill_files(&roots).skills;
        // Should find both the nested skill and the root-level SKILL.md
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn test_discover_skill_files_nonexistent_root() {
        let roots = vec![SkillRoot {
            path: PathBuf::from("/nonexistent/path/12345"),
            layer: SkillLayer::Project,
        }];

        let result = discover_skill_files(&roots).skills;
        assert!(result.is_empty());
    }

    // ==================== Symlink Handling (issue #173) ====================

    /// A skills root whose entries are symlinks into checkouts elsewhere must
    /// index those skills (previously: `follow_links(false)` skipped them all).
    #[cfg(unix)]
    #[test]
    fn test_discover_skill_files_follows_symlinked_dirs() {
        let real = TempDir::new().unwrap();
        let pkg = real.path().join("my-skill");
        fs::create_dir(&pkg).unwrap();
        fs::write(pkg.join("SKILL.md"), "# My Skill").unwrap();
        fs::write(pkg.join("helper.py"), "print('hi')").unwrap();

        let root = TempDir::new().unwrap();
        std::os::unix::fs::symlink(&pkg, root.path().join("my-skill")).unwrap();

        let result = discover_skill_files(&[SkillRoot {
            path: root.path().to_path_buf(),
            layer: SkillLayer::User,
        }])
        .skills;
        assert_eq!(result.len(), 1, "symlinked skill dir must be discovered");
        assert_eq!(result[0].layer, SkillLayer::User);
        // The discovered path stays under the symlinked root (so origins map
        // back to the root the user configured), and companions are counted
        // through the link with the same follow policy.
        assert!(result[0].path.starts_with(root.path()));
        assert_eq!(result[0].companion_count, 1);
    }

    /// When both a symlink and its target are reachable under the configured
    /// roots, the skill must index once, not twice.
    #[cfg(unix)]
    #[test]
    fn test_discover_skill_files_dedupes_symlink_and_target() {
        let root = TempDir::new().unwrap();
        let pkg = root.path().join("real-skill");
        fs::create_dir(&pkg).unwrap();
        fs::write(pkg.join("SKILL.md"), "# Real Skill").unwrap();
        std::os::unix::fs::symlink(&pkg, root.path().join("alias-skill")).unwrap();

        let result = discover_skill_files(&[SkillRoot {
            path: root.path().to_path_buf(),
            layer: SkillLayer::Project,
        }])
        .skills;
        assert_eq!(
            result.len(),
            1,
            "link + target must collapse to one skill: {result:?}",
            result = result
                .iter()
                .map(|s| s.path.display().to_string())
                .collect::<Vec<_>>()
        );
    }

    /// A symlink cycle must neither hang discovery nor produce duplicates —
    /// walkdir reports the loop as a diagnostic while preserving healthy files.
    #[cfg(unix)]
    #[test]
    fn test_discover_skill_files_symlink_cycle_terminates() {
        let root = TempDir::new().unwrap();
        let pkg = root.path().join("loopy-skill");
        fs::create_dir(&pkg).unwrap();
        fs::write(pkg.join("SKILL.md"), "# Loopy Skill").unwrap();
        // Cycle: loopy-skill/back -> the root containing loopy-skill.
        std::os::unix::fs::symlink(root.path(), pkg.join("back")).unwrap();

        let result = discover_skill_files(&[SkillRoot {
            path: root.path().to_path_buf(),
            layer: SkillLayer::Project,
        }]);
        assert_eq!(result.skills.len(), 1, "cycle must not duplicate or hang");
        assert_eq!(result.failures.len(), 1);
        assert!(result.complete_roots.is_empty());
    }

    /// A dangling symlink is reported without rejecting unrelated packages.
    #[cfg(unix)]
    #[test]
    fn test_discover_skill_files_dangling_symlink_skipped() {
        let root = TempDir::new().unwrap();
        std::os::unix::fs::symlink(root.path().join("gone"), root.path().join("dangling")).unwrap();
        let ok = root.path().join("ok-skill");
        fs::create_dir(&ok).unwrap();
        fs::write(ok.join("SKILL.md"), "# OK").unwrap();

        let result = discover_skill_files(&[SkillRoot {
            path: root.path().to_path_buf(),
            layer: SkillLayer::Project,
        }]);
        assert_eq!(result.skills.len(), 1);
        assert!(result.skills[0].path.ends_with("ok-skill/SKILL.md"));
        assert_eq!(result.failures.len(), 1);
        assert!(result.complete_roots.is_empty());
    }

    #[test]
    fn test_discover_skill_files_multiple_roots() {
        let temp1 = TempDir::new().unwrap();
        let temp2 = TempDir::new().unwrap();

        // Create skills in each root
        let skill1 = temp1.path().join("skill1");
        fs::create_dir(&skill1).unwrap();
        fs::write(skill1.join("SKILL.md"), "# Skill 1").unwrap();

        let skill2 = temp2.path().join("skill2");
        fs::create_dir(&skill2).unwrap();
        fs::write(skill2.join("SKILL.md"), "# Skill 2").unwrap();

        let roots = vec![
            SkillRoot {
                path: temp1.path().to_path_buf(),
                layer: SkillLayer::Project,
            },
            SkillRoot {
                path: temp2.path().to_path_buf(),
                layer: SkillLayer::User,
            },
        ];

        let result = discover_skill_files(&roots).skills;
        assert_eq!(result.len(), 2);

        let project_skills: Vec<_> = result
            .iter()
            .filter(|s| s.layer == SkillLayer::Project)
            .collect();
        let user_skills: Vec<_> = result
            .iter()
            .filter(|s| s.layer == SkillLayer::User)
            .collect();

        assert_eq!(project_skills.len(), 1);
        assert_eq!(user_skills.len(), 1);
    }

    // ==================== Compute Spec Hash Tests ====================

    #[test]
    fn test_compute_spec_hash_deterministic() {
        use crate::core::SkillSpec;

        let spec = SkillSpec::new("test-skill", "Test Skill");

        let hash1 = compute_spec_hash(&spec).unwrap();
        let hash2 = compute_spec_hash(&spec).unwrap();

        assert_eq!(hash1, hash2);
    }

    #[test]
    fn test_compute_spec_hash_different_for_different_specs() {
        use crate::core::SkillSpec;

        let spec1 = SkillSpec::new("spec1", "Spec One");
        let spec2 = SkillSpec::new("spec2", "Spec Two");

        let hash1 = compute_spec_hash(&spec1).unwrap();
        let hash2 = compute_spec_hash(&spec2).unwrap();

        assert_ne!(hash1, hash2);
    }

    #[test]
    fn test_compute_spec_hash_is_sha256() {
        use crate::core::SkillSpec;

        let spec = SkillSpec::new("test-skill", "Test");
        let hash = compute_spec_hash(&spec).unwrap();
        let hash = hash.strip_prefix("v2:").expect("canonical hash version");

        // SHA256 produces 64 hex characters
        assert_eq!(hash.len(), 64);

        // Should only contain hex characters
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_canonical_types_and_identities_are_not_lost() {
        use crate::core::{BlockType, SkillBlock, SkillSection, SkillSpec};

        let mut spec = SkillSpec::new("typed", "Typed");
        spec.sections.push(SkillSection {
            id: "notes".to_string(),
            title: "Notes".to_string(),
            blocks: vec![SkillBlock {
                id: "source-id".to_string(),
                block_type: BlockType::Text,
                content: "Keep the source identity.".to_string(),
            }],
        });
        let old_hash = compute_spec_hash(&spec).unwrap();
        let old_markdown = crate::core::spec_lens::compile_markdown(&spec);
        spec.sections[0].blocks[0].block_type = BlockType::Rule;
        assert_eq!(
            old_markdown,
            crate::core::spec_lens::compile_markdown(&spec)
        );
        assert_ne!(old_hash, compute_spec_hash(&spec).unwrap());

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("SKILL.md");
        let duplicate = spec.sections[0].blocks[0].clone();
        spec.sections[0].blocks.push(duplicate);
        fs::write(
            dir.path().join("skill.spec.json"),
            serde_json::to_string(&spec).unwrap(),
        )
        .unwrap();
        assert!(
            read_skill_package(&path, &crate::core::spec_lens::compile_markdown(&spec)).is_err(),
            "duplicate canonical IDs must fail even without evidence.json"
        );

        spec.sections[0].blocks.pop();
        spec.sections[0].blocks[0].id.clear();
        fs::write(
            dir.path().join("skill.spec.json"),
            serde_json::to_string(&spec).unwrap(),
        )
        .unwrap();
        assert!(
            read_skill_package(&path, &crate::core::spec_lens::compile_markdown(&spec)).is_err(),
            "empty canonical IDs must fail even without evidence.json"
        );
    }

    // ==================== SkillRoot Tests ====================

    #[test]
    fn test_skill_root_struct() {
        let root = SkillRoot {
            path: PathBuf::from("/test/path"),
            layer: SkillLayer::Org,
        };

        assert_eq!(root.path, PathBuf::from("/test/path"));
        assert_eq!(root.layer, SkillLayer::Org);
    }

    // ==================== DiscoveredSkill Tests ====================

    #[test]
    fn test_discovered_skill_struct() {
        let skill = DiscoveredSkill {
            path: PathBuf::from("/test/skill/SKILL.md"),
            layer: SkillLayer::Base,
            root: PathBuf::from("/test"),
            companion_count: 0,
        };

        assert_eq!(skill.path, PathBuf::from("/test/skill/SKILL.md"));
        assert_eq!(skill.layer, SkillLayer::Base);
        assert_eq!(skill.root, PathBuf::from("/test"));
        assert_eq!(skill.companion_count, 0);
    }

    // ==================== Junk-dir filter + companion-count tests ====================
    // First incremental step toward PR #80's package-aware indexing.

    #[test]
    fn test_is_skipped_skill_discovery_dir_known_names() {
        for name in [
            ".git",
            ".ms",
            ".beads",
            ".cargo",
            "node_modules",
            "target",
            "dist",
            "build",
            "__pycache__",
            ".venv",
            ".pytest_cache",
        ] {
            assert!(
                is_skipped_skill_discovery_dir(name),
                "expected `{name}` to be skipped"
            );
        }
    }

    #[test]
    fn test_is_skipped_skill_discovery_dir_does_not_skip_legit_names() {
        // Legitimate skill-package directories must not be skipped just
        // because they start with a dot or look like build output.
        for name in [
            "scripts",
            "references",
            "fixtures",
            ".github",
            "src",
            "tests",
        ] {
            assert!(
                !is_skipped_skill_discovery_dir(name),
                "did not expect `{name}` to be skipped"
            );
        }
    }

    #[test]
    fn test_count_companion_files_counts_resources_excluding_skill_md() {
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let pkg = temp.path().join("my-skill");
        fs::create_dir(&pkg).unwrap();
        let skill_md = pkg.join("SKILL.md");
        fs::write(&skill_md, "# Skill").unwrap();
        // Three companions in one nested dir + one at the root
        let scripts_dir = pkg.join("scripts");
        fs::create_dir(&scripts_dir).unwrap();
        fs::write(scripts_dir.join("run.sh"), "echo hi").unwrap();
        fs::write(scripts_dir.join("check.sh"), "echo hi").unwrap();
        fs::write(pkg.join("README.md"), "# README").unwrap();
        let refs_dir = pkg.join("references");
        fs::create_dir(&refs_dir).unwrap();
        fs::write(refs_dir.join("notes.md"), "notes").unwrap();
        // A junk dir that should be skipped
        let target_dir = pkg.join("target");
        fs::create_dir(&target_dir).unwrap();
        fs::write(target_dir.join("artifact.bin"), [0u8; 8]).unwrap();

        let count = count_companion_files(&skill_md);
        assert_eq!(
            count, 4,
            "expected 4 companions (run.sh, check.sh, README.md, references/notes.md); \
             target/artifact.bin must be skipped"
        );
    }

    #[test]
    fn test_count_companion_files_returns_zero_for_skill_md_alone() {
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let pkg = temp.path().join("solo");
        fs::create_dir(&pkg).unwrap();
        let skill_md = pkg.join("SKILL.md");
        fs::write(&skill_md, "# Skill").unwrap();
        assert_eq!(count_companion_files(&skill_md), 0);
    }

    #[test]
    fn test_count_companion_files_pkg_root_with_junk_listed_name_is_not_pruned() {
        // The junk-list filter only applies to *descendants*, not to the
        // package root itself. A skill that lives in a directory named
        // `target/` (because the user happens to call it that) must still
        // count its companions correctly — the root is depth 0 and exempt.
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let pkg = temp.path().join("target"); // dir name in the skip list
        fs::create_dir(&pkg).unwrap();
        let skill_md = pkg.join("SKILL.md");
        fs::write(&skill_md, "# Skill").unwrap();
        fs::write(pkg.join("companion.txt"), "hi").unwrap();
        assert_eq!(count_companion_files(&skill_md), 1);
    }

    #[test]
    fn test_discover_skill_files_root_with_junk_listed_name_is_not_pruned() {
        // Symmetric: a SKILL.md sitting directly in a user-supplied root
        // whose final path component matches the junk list (e.g. `~/work/build/`)
        // must still be discovered. Junk-list filtering applies only to
        // descendants below the root the user explicitly asked us to walk.
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        // The "root" we hand to discover_skill_files is itself named `target`.
        let target_root = temp.path().join("target");
        fs::create_dir(&target_root).unwrap();
        fs::write(target_root.join("SKILL.md"), "# RootSkill").unwrap();
        // And a nested `target/` should still be pruned.
        let nested_target = target_root.join("target");
        fs::create_dir(&nested_target).unwrap();
        fs::write(nested_target.join("SKILL.md"), "# DontFindMe").unwrap();

        let roots = vec![SkillRoot {
            path: target_root.clone(),
            layer: SkillLayer::Project,
        }];
        let discovered = discover_skill_files(&roots).skills;
        assert_eq!(
            discovered.len(),
            1,
            "must discover the root-level SKILL.md but skip the nested target/SKILL.md"
        );
        assert_eq!(discovered[0].path, target_root.join("SKILL.md"));
    }

    #[test]
    fn test_count_companion_files_respects_nested_skill_package_boundary() {
        // Layout:
        //   parent/
        //     SKILL.md
        //     shared.py             <- parent's companion
        //     scripts/
        //       run.sh              <- parent's companion (no nested SKILL.md)
        //     child/
        //       SKILL.md            <- child's *own* SKILL.md
        //       helper.py           <- child's companion, NOT parent's
        //       deeper/
        //         data.json         <- child's companion, NOT parent's
        //
        // Parent's count must be 2 (shared.py + scripts/run.sh), not 5.
        // Child's count must be 2 (helper.py + deeper/data.json), not 0.
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("parent");
        fs::create_dir(&parent).unwrap();
        let parent_skill = parent.join("SKILL.md");
        fs::write(&parent_skill, "# Parent").unwrap();
        fs::write(parent.join("shared.py"), "x = 1").unwrap();
        let scripts = parent.join("scripts");
        fs::create_dir(&scripts).unwrap();
        fs::write(scripts.join("run.sh"), "echo hi").unwrap();

        let child = parent.join("child");
        fs::create_dir(&child).unwrap();
        let child_skill = child.join("SKILL.md");
        fs::write(&child_skill, "# Child").unwrap();
        fs::write(child.join("helper.py"), "y = 2").unwrap();
        let deeper = child.join("deeper");
        fs::create_dir(&deeper).unwrap();
        fs::write(deeper.join("data.json"), "{}").unwrap();

        assert_eq!(
            count_companion_files(&parent_skill),
            2,
            "parent must not claim files inside the nested child skill package"
        );
        assert_eq!(
            count_companion_files(&child_skill),
            2,
            "child still owns its own helper.py + deeper/data.json"
        );
    }

    #[test]
    fn test_discover_skill_files_skips_junk_dirs() {
        use std::fs;
        let temp = tempfile::tempdir().unwrap();

        // Real skill at the top level
        let pkg = temp.path().join("real-skill");
        fs::create_dir(&pkg).unwrap();
        fs::write(pkg.join("SKILL.md"), "# Real").unwrap();

        // SKILL.md hiding inside a build output directory — must be ignored
        let target = temp.path().join("target").join("debug").join("vendored");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("SKILL.md"), "# DontIndexMe").unwrap();

        // Another inside .git
        let git_pack = temp.path().join(".git").join("packs").join("trash");
        fs::create_dir_all(&git_pack).unwrap();
        fs::write(git_pack.join("SKILL.md"), "# AlsoNo").unwrap();

        let roots = vec![SkillRoot {
            path: temp.path().to_path_buf(),
            layer: SkillLayer::Project,
        }];

        let discovered = discover_skill_files(&roots).skills;
        assert_eq!(
            discovered.len(),
            1,
            "discovery must skip target/ and .git/ trees"
        );
        assert_eq!(discovered[0].path, pkg.join("SKILL.md"));
    }

    #[test]
    fn test_discover_skill_files_records_companion_count() {
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let pkg = temp.path().join("with-resources");
        fs::create_dir(&pkg).unwrap();
        fs::write(pkg.join("SKILL.md"), "# Hi").unwrap();
        fs::write(pkg.join("README.md"), "# README").unwrap();
        let scripts = pkg.join("scripts");
        fs::create_dir(&scripts).unwrap();
        fs::write(scripts.join("run.sh"), "echo hi").unwrap();

        let roots = vec![SkillRoot {
            path: temp.path().to_path_buf(),
            layer: SkillLayer::Project,
        }];
        let discovered = discover_skill_files(&roots).skills;
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].companion_count, 2);
    }

    #[test]
    fn test_infer_skill_layer_respects_config() {
        let mut config = crate::config::Config::default();
        config.skill_paths.global = vec!["/opt/ms/global".to_string()];
        config.skill_paths.project = vec!["/work/proj/.ms/skills".to_string()];
        config.skill_paths.community = vec!["/opt/ms/community".to_string()];
        config.skill_paths.local = vec!["/home/u/.local/skills".to_string()];

        assert_eq!(
            infer_skill_layer(std::path::Path::new("/opt/ms/global/s1"), &config),
            SkillLayer::Org
        );
        assert_eq!(
            infer_skill_layer(std::path::Path::new("/work/proj/.ms/skills/s2"), &config),
            SkillLayer::Project
        );
        assert_eq!(
            infer_skill_layer(std::path::Path::new("/opt/ms/community/s3"), &config),
            SkillLayer::Base
        );
        assert_eq!(
            infer_skill_layer(std::path::Path::new("/home/u/.local/skills/s4"), &config),
            SkillLayer::User
        );

        config.layers.project_overrides = false;
        assert_eq!(
            infer_skill_layer(std::path::Path::new("/work/proj/.ms/skills/s2"), &config),
            SkillLayer::Org
        );
    }

    #[test]
    fn test_discover_skill_assets_populates_scripts_refs_and_tests() {
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let pkg = temp.path().join("asset-skill");
        fs::create_dir(&pkg).unwrap();
        let skill_md = pkg.join("SKILL.md");
        fs::write(&skill_md, "# Asset Skill").unwrap();

        let scripts = pkg.join("scripts");
        fs::create_dir(&scripts).unwrap();
        fs::write(scripts.join("setup.py"), "print('ok')").unwrap();

        let refs = pkg.join("references");
        fs::create_dir(&refs).unwrap();
        fs::write(refs.join("guide.md"), "# Guide").unwrap();

        let tests = pkg.join("tests");
        fs::create_dir(&tests).unwrap();
        fs::write(tests.join("smoke.yaml"), "name: smoke").unwrap();

        let assets = crate::core::assets::discover(&skill_md).unwrap().metadata();
        assert_eq!(assets.scripts.len(), 1);
        assert_eq!(assets.scripts[0].language, "python");
        assert_eq!(assets.references.len(), 1);
        assert_eq!(assets.references[0].file_type, "md");
        assert_eq!(assets.tests.len(), 1);
        assert_eq!(assets.tests[0].framework.as_deref(), Some("yaml"));
    }
}
