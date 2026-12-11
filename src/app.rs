use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::cli::OutputFormat;
use crate::config::Config;
use crate::error::{MsError, Result};
use crate::search::{CacheLayer, SearchIndex};
use crate::storage::{Database, GitArchive, TxManager};

#[derive(Clone)]
pub struct AppContext {
    pub ms_root: PathBuf,
    pub config_path: PathBuf,
    pub config: Config,
    pub db: Arc<Database>,
    pub git: Arc<GitArchive>,
    pub search: Arc<SearchIndex>,
    pub cache: Arc<CacheLayer>,
    /// Deprecated: use output_format instead
    pub robot_mode: bool,
    pub output_format: OutputFormat,
    pub verbosity: u8,
    /// Whether this context prefers a read-only search index.
    ///
    /// Set for long-running MCP servers and index watchers, which use a
    /// temporary writer only while publishing an indexing pass. Keeping the
    /// Tantivy writer lock for their whole lifetime would block other agents'
    /// updates (issue #193). Remembered so
    /// [`reopen_stores`](Self::reopen_stores) applies the same policy after a rebuild.
    pub search_readonly_preferred: bool,
}

/// Inode-level identity of a single filesystem path (device + inode on Unix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InodeId {
    dev: u64,
    ino: u64,
}

/// Cheap identity of the on-disk backing store.
///
/// Combines the SQLite db file and the search-index directory — used by the
/// long-running MCP server to detect that the state directory was
/// rebuilt/replaced underneath it and reopen before serving (issue #135).
///
/// SQLite and index replacement detect a rebuild. Bundle publication also
/// atomically replaces its registry, so a completed external bundle update
/// refreshes a long-running server's handles even after its recovery journal
/// has been archived. Canonical publications atomically replace the durable
/// search-refresh journal on completion, covering ordinary index/build/promote
/// writes without requiring a database or index directory replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StoreIdentity {
    db: Option<InodeId>,
    index: Option<InodeId>,
    bundle_registry: Option<InodeId>,
    search_publication: Option<PublicationIdentity>,
}

impl StoreIdentity {
    /// Whether the SQLite database is currently present on disk. Used to avoid
    /// reopening onto a half-built store mid-rebuild (e.g. the directory has
    /// been swapped in but the fresh db file has not been created yet).
    #[must_use]
    pub const fn db_present(&self) -> bool {
        self.db.is_some()
    }
}

#[cfg(unix)]
fn inode_of(meta: &std::fs::Metadata) -> InodeId {
    use std::os::unix::fs::MetadataExt;
    InodeId {
        dev: meta.dev(),
        ino: meta.ino(),
    }
}

#[cfg(not(unix))]
fn inode_of(meta: &std::fs::Metadata) -> InodeId {
    // No portable stable inode off-Unix. Approximate a regular file's identity
    // from (len, mtime-nanos); directories get a constant so the index dir does
    // not churn as segment files are written. The rename-under-open-handles bug
    // this guards against is POSIX-specific, so this fallback is best-effort.
    if meta.is_dir() {
        return InodeId { dev: 0, ino: 0 };
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0u64, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    InodeId {
        dev: meta.len(),
        ino: mtime,
    }
}

fn path_inode(path: &Path) -> Option<InodeId> {
    std::fs::metadata(path).ok().map(|m| inode_of(&m))
}

/// Atomic pending/completed replacements can reuse an inode. Include the
/// publication timestamp so a finished external write remains visible to MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PublicationIdentity {
    inode: InodeId,
    modified: Option<std::time::SystemTime>,
}

fn publication_identity(path: &Path) -> Option<PublicationIdentity> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(PublicationIdentity {
        inode: inode_of(&metadata),
        modified: metadata.modified().ok(),
    })
}

/// Open the search index at `index_path` with the mode policy a context wants.
///
/// Writers (`ms index` and friends) try writable first and fall back to
/// read-only when another process holds the Tantivy writer lock, so read-only
/// commands keep working alongside a concurrent writer; `require_writable_search`
/// turns the fallback into a clear error for commands that must write.
///
/// A read-only-preferring context (`ms mcp serve`) never keeps the writer
/// lock. `open_readonly` cannot create an index, so when none exists yet
/// (`ms mcp serve` before any `ms init`/`ms index`) it is created with a
/// writable open that is dropped immediately, and the read-only handle is
/// taken afterwards.
fn open_search_index(index_path: &Path, prefer_readonly: bool) -> Result<SearchIndex> {
    if prefer_readonly {
        match SearchIndex::open_readonly(index_path) {
            Ok(index) => Ok(index),
            Err(_) => {
                drop(SearchIndex::open(index_path)?);
                SearchIndex::open_readonly(index_path)
            }
        }
    } else {
        SearchIndex::open(index_path).or_else(|_| SearchIndex::open_readonly(index_path))
    }
}

impl AppContext {
    /// Inspect durable publication state without opening or changing stores.
    /// A completed SQLite/Git transaction may still need its search views.
    pub(crate) fn has_pending_write_recovery(ms_root: &Path) -> Result<bool> {
        let archive = ms_root.join("archive");
        let bundles = !crate::bundler::publication::pending(&archive)
            .map_err(|error| {
                MsError::TransactionFailed(format!("inspect pending bundle publication: {error}"))
            })?
            .is_empty();
        let canonical = GitArchive::has_pending_publications(&archive)?;
        let transactions = TxManager::has_pending_records(ms_root)?;
        let search = !TxManager::pending_search_updates(ms_root)?.is_empty();
        Ok(bundles
            || canonical
            || transactions
            || search
            || crate::storage::release_source::pending(ms_root)?)
    }

    /// Finish publication and its derived search views under the caller's
    /// global writer lock. The wildcard also journals repairs of legacy
    /// transactions that predate per-skill search invalidation.
    pub(crate) fn recover_pending_writes(&self) -> Result<()> {
        self.require_writable_search()?;
        TxManager::mark_search_pending(&self.ms_root, &["*".to_string()])?;
        TxManager::new(self.db.clone(), self.git.clone(), self.ms_root.clone())?.recover()?;
        crate::cli::commands::bundle::recover_publications(self)?;
        crate::cli::commands::index::refresh_registry_search_locked(self)?;
        Ok(())
    }

    /// Resolve store and configuration paths without opening either one.
    ///
    /// Recovery commands must remain usable when the live configuration or
    /// database is corrupt, and must not hold database handles while replacing
    /// its on-disk generation.
    pub fn paths_from_cli(cli: &crate::cli::Cli) -> Result<(PathBuf, PathBuf)> {
        let ms_root = Self::find_ms_root()?;
        let config_path = cli
            .config
            .clone()
            .or_else(|| std::env::var("MS_CONFIG").ok().map(PathBuf::from))
            .unwrap_or_else(|| default_config_path(&ms_root));
        Ok((ms_root, config_path))
    }

    pub fn from_cli(cli: &crate::cli::Cli) -> Result<Self> {
        let (ms_root, config_path) = Self::paths_from_cli(cli)?;
        let doctor = matches!(&cli.command, crate::cli::Commands::Doctor(_));
        // A fresh process has no coherent handles for an interrupted restore.
        // Doctor's in-process guard only inspects contexts opened beforehand.
        crate::cli::commands::backup::ensure_no_pending_restore(&ms_root)?;
        let config = Config::load(cli.config.as_deref(), &ms_root)?;

        let mut output_format = cli.output_format();
        if (cli.robot || crate::cli::Cli::env_robot_enabled())
            && cli.output_format.is_none()
            && !cli.plain
            && !cli.machine
        {
            if let Some(cfg_fmt) = OutputFormat::from_str_loose(&config.robot.format) {
                output_format = cfg_fmt;
            }
        }
        crate::cli::output::set_active_output_format(output_format);
        crate::cli::output::set_robot_include_metadata(config.robot.include_metadata);
        let robot_mode = output_format != OutputFormat::Human;

        if !doctor
            && config.update.auto_check
            && !matches!(cli.command, crate::cli::Commands::Update(_))
            && crate::cli::commands::update::is_update_check_due(&ms_root, &config.update)
        {
            tracing::debug!(
                interval_hours = config.update.check_interval_hours,
                channel = %config.update.channel,
                "Periodic update check interval elapsed"
            );
        }

        // Repair interrupted canonical writes, bundles, and derived search
        // views before a command can observe partially finalized state.
        // Acquire the global lock before opening recovery's writable stores.
        let archive_path = ms_root.join("archive");
        // Doctor validates its requested check before deciding whether to repair.
        // Even --fix must reach that engine without consuming a journal or
        // waiting for another writer during application startup.
        let needs_write_recovery = !doctor && Self::has_pending_write_recovery(&ms_root)?;
        let recovery_lock = if needs_write_recovery {
            Some(crate::storage::GlobalLock::acquire(&ms_root)?)
        } else {
            None
        };

        // Outside recovery, read-only commands avoid writer locks, eager table
        // loads and unnecessary fsyncs (issues #193, #249).
        let load_without_tracking = match &cli.command {
            crate::cli::Commands::Load(args) => (args.no_track || args.dry_run) && !args.auto,
            crate::cli::Commands::Meta(args) => matches!(
                &args.command,
                crate::cli::commands::meta::MetaCommand::Load(load_args) if load_args.no_track
            ),
            _ => false,
        };
        let preview_suggestions = matches!(&cli.command, crate::cli::Commands::Suggest(args) if args.for_ntm || (args.pack.is_some() && !args.load));
        let db_readonly_preferred = doctor
            || load_without_tracking
            || preview_suggestions
            || matches!(&cli.command, crate::cli::Commands::Calibrate(args) if args.dry_run)
            || matches!(&cli.command, crate::cli::Commands::Migrate(args) if args.check)
            || matches!(&cli.command, crate::cli::Commands::Meta(args)
                if matches!(&args.command, crate::cli::commands::meta::MetaCommand::Update(update) if update.dry_run))
            || matches!(
                cli.command,
                crate::cli::Commands::List(_)
                    | crate::cli::Commands::Show(_)
                    | crate::cli::Commands::Deps(_)
                    | crate::cli::Commands::Diff(_)
                    | crate::cli::Commands::Search(_)
            )
            || matches!(
                &cli.command,
                crate::cli::Commands::Version(args)
                    if match &args.command {
                        crate::cli::commands::version::VersionCommand::Restore(args) => !args.approve,
                        crate::cli::commands::version::VersionCommand::Bump(args) => args.dry_run,
                        _ => true,
                    }
            )
            || matches!(
                &cli.command,
                crate::cli::Commands::Uncertainties(args)
                    if !matches!(
                        &args.command,
                        crate::cli::commands::uncertainties::UncertaintiesCommand::Publish(publish)
                            if publish.approve
                    )
            );
        // MCP and watch mode acquire a temporary writer during each indexing
        // pass. Idle services and `ms load` must leave it available to writers.
        let search_readonly_preferred = db_readonly_preferred
            || matches!(
                cli.command,
                crate::cli::Commands::Mcp(_)
                    | crate::cli::Commands::Load(_)
                    | crate::cli::Commands::Browse(_)
            )
            || matches!(
                &cli.command,
                crate::cli::Commands::Meta(args)
                    if matches!(&args.command, crate::cli::commands::meta::MetaCommand::Load(_))
            )
            || matches!(
                &cli.command,
                crate::cli::Commands::Index(args) if args.watch
            );
        let db = if doctor {
            Database::open_existing_readonly(ms_root.join("ms.db"))?
        } else if db_readonly_preferred && !needs_write_recovery {
            Database::open_readonly(ms_root.join("ms.db"))?
        } else {
            Database::open(ms_root.join("ms.db"))?
        };
        let git = if doctor {
            GitArchive::open_existing_readonly(archive_path)?
        } else {
            GitArchive::open(archive_path)?
        };
        let search = if doctor {
            // The general helper creates missing indexes. Diagnostics must
            // preserve missing/corrupt state for an explicit repair command.
            SearchIndex::open_readonly(ms_root.join("index"))?
        } else {
            open_search_index(
                &ms_root.join("index"),
                search_readonly_preferred && !needs_write_recovery,
            )?
        };

        let cache = CacheLayer::configured(
            config.cache.enabled,
            config.cache.max_size_mb,
            config.cache.ttl_seconds,
        );
        let mut context = Self {
            ms_root: ms_root.clone(),
            config_path,
            config,
            db: Arc::new(db),
            git: Arc::new(git),
            search: Arc::new(search),
            cache: Arc::new(cache),
            robot_mode,
            output_format,
            verbosity: cli.verbose,
            search_readonly_preferred,
        };
        if needs_write_recovery {
            // A read-only fallback cannot safely serve this interrupted write.
            context.recover_pending_writes()?;
            if db_readonly_preferred {
                context.db = Arc::new(Database::open_readonly(ms_root.join("ms.db"))?);
            }
            if search_readonly_preferred {
                context.search = Arc::new(SearchIndex::open_readonly(&ms_root.join("index"))?);
            }
        }
        drop(recovery_lock);
        Ok(context)
    }

    /// Path of the SQLite database backing this context.
    fn db_path(&self) -> PathBuf {
        self.ms_root.join("ms.db")
    }

    /// Path of the search-index directory backing this context.
    fn index_path(&self) -> PathBuf {
        self.ms_root.join("index")
    }

    /// Cheap snapshot of the on-disk backing store's identity.
    ///
    /// The long-running MCP server records this at startup and re-checks it
    /// before serving each request; a change means the state directory was
    /// rebuilt/replaced and the server must [`reopen_stores`](Self::reopen_stores)
    /// so it stops following the stale (renamed) inodes (issue #135).
    #[must_use]
    pub fn store_identity(&self) -> StoreIdentity {
        StoreIdentity {
            db: path_inode(&self.db_path()),
            index: path_inode(&self.index_path()),
            bundle_registry: path_inode(
                &self.ms_root.join("archive/bundles/installed_bundles.json"),
            ),
            search_publication: publication_identity(&self.ms_root.join("search-refresh.json")),
        }
    }

    /// Reopen the SQLite database, git archive, and search index from
    /// `ms_root`, replacing the handles this context currently holds.
    ///
    /// Called by the long-running MCP server after [`store_identity`](Self::store_identity)
    /// shows the on-disk state directory was rebuilt/replaced, so it stops
    /// serving reads and landing writes on the stale (renamed) inodes. Fresh
    /// handles are built into locals first and only swapped in once all three
    /// succeed, so a failure (e.g. a half-written rebuild) leaves the context
    /// on its current, consistent handles rather than half-reopened. The
    /// previous `Arc`s — and their open file descriptors / Tantivy writer lock
    /// on the now-renamed directory — are released once their last in-flight
    /// reference is dropped.
    pub fn reopen_stores(&mut self) -> Result<()> {
        crate::cli::commands::backup::ensure_no_pending_restore(&self.ms_root)?;
        let index_path = self.index_path();
        let db = Arc::new(Database::open(self.db_path())?);
        let git = Arc::new(GitArchive::open(self.ms_root.join("archive"))?);
        // Match `from_cli`, including the read-only preference: a reopened MCP
        // server must not start holding the writer lock it never held before.
        let search = Arc::new(open_search_index(
            &index_path,
            self.search_readonly_preferred,
        )?);
        self.db = db;
        self.git = git;
        self.search = search;
        self.cache.clear();
        Ok(())
    }

    /// Ensure the search index was opened for writing.
    ///
    /// [`AppContext::from_cli`] transparently falls back to a **read-only**
    /// search index when the writable open fails, so that read-only commands
    /// (`search`, `load`, `list`, …) keep working alongside an active index
    /// writer. Commands that mutate
    /// the index (`index`, and the other re-indexing paths) must call this
    /// first: without it they would perform partial SQLite/Git writes and then
    /// abort mid-run with an opaque Tantivy "read-only mode" error — exactly the
    /// failure reported in issue #133.
    ///
    /// Performs no side effects; on failure returns a clear, actionable error
    /// naming the concrete cause (held writer lock vs. read-only filesystem)
    /// and the index that was selected.
    pub fn require_writable_search(&self) -> Result<()> {
        if self.search.is_readonly() {
            Err(MsError::SearchIndexReadOnly(
                self.readonly_search_diagnostic(),
            ))
        } else {
            Ok(())
        }
    }

    /// Why the search index could only be opened read-only, for callers that
    /// report the condition (`ms doctor`) rather than fail on it.
    #[must_use]
    pub fn readonly_search_diagnostic(&self) -> String {
        let index_dir = self.ms_root.join("index");
        let writer_lock = index_dir.join(".tantivy-writer.lock");

        let cause = if dir_is_writable(&index_dir) {
            if writer_lock.exists() {
                format!(
                    "another `ms` process is holding the search-index writer lock at {}. \
                     Wait for its indexing operation to finish and retry. \
                     If you are certain no such process is running, the lock is stale \
                     and can be deleted.",
                    writer_lock.display()
                )
            } else {
                format!(
                    "the search index could not be opened for writing: {}",
                    index_dir.display()
                )
            }
        } else {
            format!(
                "the index directory is on a read-only filesystem or you lack \
                 permission to write to it: {}",
                index_dir.display()
            )
        };

        format!(
            "Cannot write to the search index: {cause}\n\
             This index was selected from {} (via $MS_ROOT, the nearest .ms directory \
             above the current working directory, or the global data dir). If that is \
             not the index you meant to write, run the command from the target project \
             or set MS_ROOT explicitly.",
            self.ms_root.display()
        )
    }

    fn find_ms_root() -> Result<PathBuf> {
        if let Ok(root) = std::env::var("MS_ROOT") {
            return Ok(PathBuf::from(root));
        }
        let cwd = std::env::current_dir()?;
        if let Some(found) = find_upwards(&cwd, ".ms")? {
            return Ok(found);
        }

        let data_dir = dirs::data_dir()
            .ok_or_else(|| MsError::MissingConfig("data directory not found".to_string()))?;
        Ok(data_dir.join("ms"))
    }
}

/// Best-effort writability probe: try to create (and immediately remove) a
/// uniquely named file inside `dir`, or its nearest existing ancestor. Used to
/// distinguish a genuinely read-only filesystem / permission problem from mere
/// writer-lock contention when reporting why the search index is read-only.
fn dir_is_writable(dir: &Path) -> bool {
    // Walk up to the nearest directory that actually exists — the target may be
    // absent if creation itself failed on a read-only mount.
    let mut probe_dir = dir;
    while !probe_dir.exists() {
        match probe_dir.parent() {
            Some(parent) => probe_dir = parent,
            None => return false,
        }
    }
    let probe = probe_dir.join(format!(".ms-writable-probe-{}", std::process::id()));
    match std::fs::File::create(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn default_config_path(ms_root: &Path) -> PathBuf {
    if ms_root.ends_with(".ms") {
        ms_root.join("config.toml")
    } else {
        dirs::config_dir()
            .unwrap_or_else(|| ms_root.to_path_buf())
            .join("ms/config.toml")
    }
}

fn find_upwards(start: &Path, name: &str) -> Result<Option<PathBuf>> {
    let mut current = Some(start);
    while let Some(dir) = current {
        let candidate = dir.join(name);
        if candidate.is_dir() {
            return Ok(Some(candidate));
        }
        current = dir.parent();
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::sqlite::SkillRecord;

    /// A minimal, self-consistent skill row for exercising the `skills` table
    /// (the root table — no foreign keys — so it is safe to insert standalone).
    fn sample_skill(id: &str) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: String::new(),
            version: Some("0.1.0".to_string()),
            author: None,
            source_path: format!("/tmp/{id}/SKILL.md"),
            source_layer: "local".to_string(),
            git_remote: None,
            git_commit: None,
            content_hash: format!("hash-{id}"),
            body: String::new(),
            metadata_json: "{}".to_string(),
            assets_json: "[]".to_string(),
            token_count: 0,
            quality_score: 0.0,
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            modified_at: "2026-01-01T00:00:00Z".to_string(),
            is_deprecated: false,
            deprecation_reason: None,
        }
    }

    /// Build an `AppContext` rooted at `ms_root`, opening the DB, git archive,
    /// and search index there (mirrors the store fields of `from_cli`).
    fn ctx_at(ms_root: &Path) -> AppContext {
        std::fs::create_dir_all(ms_root).unwrap();
        let index_path = ms_root.join("index");
        AppContext {
            ms_root: ms_root.to_path_buf(),
            config_path: ms_root.join("config.toml"),
            config: Config::default(),
            db: Arc::new(Database::open(ms_root.join("ms.db")).unwrap()),
            git: Arc::new(GitArchive::open(ms_root.join("archive")).unwrap()),
            search: Arc::new(
                SearchIndex::open(&index_path)
                    .or_else(|_| SearchIndex::open_readonly(&index_path))
                    .unwrap(),
            ),
            cache: Arc::new(CacheLayer::new()),
            robot_mode: false,
            output_format: OutputFormat::default(),
            verbosity: 0,
            search_readonly_preferred: false,
        }
    }

    /// Issue #135: after the state directory is renamed out from under a
    /// long-lived context and replaced with a fresh one, `reopen_stores` must
    /// switch to the new store — so reads and writes stop landing in the
    /// orphaned (renamed) directory.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "Windows refuses to rename a directory while handles into it are open \
                  (ERROR_ACCESS_DENIED), so the swap-the-state-dir-under-a-live-context \
                  scenario this test simulates cannot be constructed there"
    )]
    fn reopen_stores_follows_rebuilt_state_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");

        // Original store A, with one skill written through it.
        let mut ctx = ctx_at(&state);
        ctx.db.upsert_skill(&sample_skill("skill-a")).unwrap();
        assert_eq!(ctx.db.list_skills(100, 0).unwrap().len(), 1);

        let id_a = ctx.store_identity();
        assert!(id_a.db_present());

        // Simulate a rebuild: rename the live dir to a backup (open FDs keep
        // following it — this is the bug) and write a fresh, empty store in
        // its place. `ctx` still holds handles into the renamed backup.
        let backup = tmp.path().join("state.bak");
        std::fs::rename(&state, &backup).unwrap();
        // Fresh, empty store B at the original path. Building it here also
        // ensures ms.db exists so the reopen does not skip on `db_present`.
        drop(ctx_at(&state));

        // The on-disk identity must now differ from what the context has open.
        let id_b = ctx.store_identity();
        assert!(id_b.db_present());
        assert_ne!(
            id_a, id_b,
            "state dir rename must change the store identity"
        );

        // Before reopening, the context does NOT serve the rebuilt store: the
        // stale handle either still reads the orphaned backup (pre-fsqlite-0.1.18
        // behavior: open FDs follow the rename) or errors outright (fsqlite
        // 0.1.18+ re-resolves the path and refuses the mismatched store). Both
        // manifest the bug that `reopen_stores` exists to fix; what must never
        // happen is the stale handle silently serving the fresh, empty store B.
        match ctx.db.list_skills(100, 0) {
            Ok(rows) => assert_eq!(
                rows.len(),
                1,
                "a stale handle that still answers must serve the pre-rebuild \
                 row, not the rebuilt store"
            ),
            Err(_) => {} // stale handle refusing to answer is also "the bug"
        }

        // Reopen: the context must now serve the fresh, empty store B.
        ctx.reopen_stores().unwrap();
        assert_eq!(
            ctx.db.list_skills(100, 0).unwrap().len(),
            0,
            "after reopen the context must read the rebuilt store, not the backup"
        );

        // A write now lands in the live store, and the orphaned backup is
        // untouched by it.
        ctx.db.upsert_skill(&sample_skill("skill-b")).unwrap();
        assert_eq!(ctx.db.list_skills(100, 0).unwrap().len(), 1);
    }

    /// An unchanged store yields a stable identity, so the server does not
    /// churn through pointless reopens on every request.
    #[test]
    fn store_identity_is_stable_without_rebuild() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let ctx = ctx_at(&state);

        let before = ctx.store_identity();
        // An ordinary write must not change the store identity.
        ctx.db.upsert_skill(&sample_skill("skill-a")).unwrap();
        assert_eq!(before, ctx.store_identity());
    }
    #[test]
    fn recovery_finishes_search_after_the_canonical_transaction_was_cleaned_up() {
        let directory = tempfile::tempdir().unwrap();
        let mut ctx = ctx_at(directory.path());
        ctx.config.search.use_embeddings = false;
        let spec = crate::core::spec_lens::parse_markdown(
            "---\nid: recovered-search\nname: Recovered Search\n\
             description: Durable publication\n---\n\n## Rules\n\nrecoverysearchmarker\n",
        )
        .unwrap();
        let _lock = crate::storage::GlobalLock::acquire(&ctx.ms_root).unwrap();
        let manager = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone()).unwrap();
        manager.write_skill(&spec).unwrap();

        // Simulate a process exit after 2PC cleanup and before Tantivy commit.
        assert!(!TxManager::has_pending_records(&ctx.ms_root).unwrap());
        assert!(AppContext::has_pending_write_recovery(&ctx.ms_root).unwrap());
        assert!(
            ctx.search
                .search("recoverysearchmarker", 5)
                .unwrap()
                .is_empty()
        );
        ctx.recover_pending_writes().unwrap();

        let results = ctx.search.search("recoverysearchmarker", 5).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].skill_id, spec.metadata.id);
        assert!(!AppContext::has_pending_write_recovery(&ctx.ms_root).unwrap());
        assert_eq!(
            ctx.git
                .read_committed_skill(&spec.metadata.id)
                .unwrap()
                .unwrap()
                .metadata
                .id,
            spec.metadata.id
        );
    }

    #[test]
    fn recovery_removes_search_documents_for_committed_deletions() {
        let directory = tempfile::tempdir().unwrap();
        let mut ctx = ctx_at(directory.path());
        ctx.config.search.use_embeddings = false;
        let spec = crate::core::spec_lens::parse_markdown(
            "---\nid: retired-search\nname: Retired Search\n\
             description: Deletion recovery\n---\n\n## Rules\n\nretiredsearchmarker\n",
        )
        .unwrap();
        let _lock = crate::storage::GlobalLock::acquire(&ctx.ms_root).unwrap();
        let manager = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone()).unwrap();
        manager.write_skill(&spec).unwrap();
        ctx.recover_pending_writes().unwrap();
        assert_eq!(
            ctx.search.search("retiredsearchmarker", 5).unwrap().len(),
            1
        );

        manager.delete_skill_unlocked(&spec.metadata.id).unwrap();
        assert!(ctx.db.get_skill(&spec.metadata.id).unwrap().is_none());
        assert_eq!(
            ctx.search.search("retiredsearchmarker", 5).unwrap().len(),
            1
        );
        ctx.recover_pending_writes().unwrap();

        assert!(
            ctx.search
                .search("retiredsearchmarker", 5)
                .unwrap()
                .is_empty()
        );
        assert!(!AppContext::has_pending_write_recovery(&ctx.ms_root).unwrap());
    }

    #[test]
    fn recovery_keeps_search_intent_when_a_writer_is_unavailable() {
        let directory = tempfile::tempdir().unwrap();
        let mut ctx = ctx_at(directory.path());
        let spec = crate::core::SkillSpec::new("pending-search", "Pending Search");
        let _lock = crate::storage::GlobalLock::acquire(&ctx.ms_root).unwrap();
        TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
            .unwrap()
            .write_skill(&spec)
            .unwrap();
        let pending = TxManager::pending_search_updates(&ctx.ms_root).unwrap();
        ctx.search = Arc::new(SearchIndex::open_readonly(&ctx.ms_root.join("index")).unwrap());

        assert!(ctx.recover_pending_writes().is_err());
        assert_eq!(
            TxManager::pending_search_updates(&ctx.ms_root).unwrap(),
            pending
        );
        assert!(AppContext::has_pending_write_recovery(&ctx.ms_root).unwrap());
        assert!(
            ctx.git
                .read_committed_skill(&spec.metadata.id)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn invalid_composite_recovery_does_not_permanently_block_repair_commands() {
        let directory = tempfile::tempdir().unwrap();
        let mut ctx = ctx_at(directory.path());
        ctx.config.search.use_embeddings = false;
        let mut spec = crate::core::SkillSpec::new("broken-composite", "Broken Composite");
        spec.extends = Some("missing-parent".to_string());
        let _lock = crate::storage::GlobalLock::acquire(&ctx.ms_root).unwrap();
        TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
            .unwrap()
            .write_skill(&spec)
            .unwrap();

        let error = ctx.recover_pending_writes().unwrap_err();
        assert!(error.to_string().contains("search refresh incomplete"));
        assert!(ctx.search.search("broken", 5).unwrap().is_empty());
        assert!(!AppContext::has_pending_write_recovery(&ctx.ms_root).unwrap());
        assert!(ctx.db.get_skill(&spec.metadata.id).unwrap().is_some());
    }
}
