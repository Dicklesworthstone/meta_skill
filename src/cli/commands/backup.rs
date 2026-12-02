//! ms backup - snapshot and restore ms state.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chrono::Utc;
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app::AppContext;
use crate::cli::output::OutputFormat;
use crate::error::{MsError, Result};
use crate::storage::tx::GlobalLock;

#[derive(Args, Debug)]
pub struct BackupArgs {
    #[command(subcommand)]
    pub command: BackupCommand,
}

#[derive(Subcommand, Debug)]
pub enum BackupCommand {
    /// Create a new backup snapshot
    Create(BackupCreateArgs),
    /// List available backups
    List(BackupListArgs),
    /// Restore from a backup snapshot
    Restore(BackupRestoreArgs),
}

#[derive(Args, Debug)]
pub struct BackupCreateArgs {
    /// Backup ID (default: timestamp)
    #[arg(long)]
    pub id: Option<String>,
}

#[derive(Args, Debug)]
pub struct BackupListArgs {
    /// Maximum number of backups to show
    #[arg(long, default_value = "20")]
    pub limit: usize,
}

#[derive(Args, Debug)]
pub struct BackupRestoreArgs {
    /// Backup ID to restore
    pub id: Option<String>,

    /// Restore the most recent backup
    #[arg(long)]
    pub latest: bool,

    /// Apply restore (required)
    #[arg(long)]
    pub approve: bool,
}

#[derive(Serialize, Deserialize)]
struct BackupManifest {
    #[serde(default = "legacy_manifest_version")]
    format_version: u32,
    id: String,
    created_at: String,
    ms_root: String,
    config_path: Option<String>,
    entries: Vec<BackupEntry>,
    total_bytes: u64,
}

#[derive(Serialize, Deserialize)]
struct BackupEntry {
    name: String,
    source_path: String,
    backup_path: String,
    bytes: u64,
    is_dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
}

const fn legacy_manifest_version() -> u32 {
    1
}

struct BackupPaths<'a> {
    ms_root: &'a Path,
    config_path: &'a Path,
    output_format: OutputFormat,
}

// These files participate in publication or learning. Leaving a newer journal
// or cache beside an older database can replay changes after a restore.
const STATE_ENTRIES: &[(&str, bool)] = &[
    ("tx", true),
    ("packs", true),
    ("sync", true),
    ("search-refresh.json", false),
    ("pending-feedback.json", false),
    ("suggestion_tracking.json", false),
    ("bandit.json", false),
    ("contextual_bandit.json", false),
    ("cooldowns.json", false),
];

pub fn run(ctx: &AppContext, args: &BackupArgs) -> Result<()> {
    let paths = BackupPaths {
        ms_root: &ctx.ms_root,
        config_path: &ctx.config_path,
        output_format: ctx.output_format,
    };
    match &args.command {
        BackupCommand::Create(create) => run_create(ctx, create),
        BackupCommand::List(list) => run_list(&paths, list),
        BackupCommand::Restore(_) => Err(MsError::TransactionFailed(
            "cannot restore through an open application context; close its database handles \
             before restoring"
                .to_string(),
        )),
    }
}

/// Restore/list must work without opening the state they are inspecting or
/// replacing. In particular, restoring must not retain its own SQLite handles.
pub fn run_without_context(
    ms_root: &Path,
    config_path: &Path,
    output_format: OutputFormat,
    args: &BackupArgs,
) -> Result<()> {
    let paths = BackupPaths {
        ms_root,
        config_path,
        output_format,
    };
    match &args.command {
        BackupCommand::List(list) => run_list(&paths, list),
        BackupCommand::Restore(restore) => run_restore(&paths, restore),
        BackupCommand::Create(_) => Err(MsError::Config(
            "backup creation requires an open database".to_string(),
        )),
    }
}

/// An interrupted restore must never be opened as an ordinary store. Retain
/// the journal and both generations so recovery can establish which is valid.
pub fn ensure_no_pending_restore(ms_root: &Path) -> Result<()> {
    let path = ms_root.join("restore.pending.json");
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err(MsError::TransactionFailed(format!(
            "an interrupted backup restore requires recovery; retained originals and staged \
             replacements are listed in {}. No store files were opened; preserve this journal \
             and its recovery files before repairing the interrupted restore",
            path.display()
        ))),
    }
}

fn run_create(ctx: &AppContext, args: &BackupCreateArgs) -> Result<()> {
    let _lock = GlobalLock::acquire(&ctx.ms_root)?;
    ensure_no_pending_restore(&ctx.ms_root)?;
    let backup_root = ctx.ms_root.join("backups");
    let backup_id = args.id.clone().unwrap_or_else(timestamp_id);
    validate_backup_id(&backup_id)?;

    let backup_dir = backup_root.join(&backup_id);
    if backup_dir.exists() {
        return Err(MsError::ValidationFailed(format!(
            "backup {backup_id} already exists"
        )));
    }
    std::fs::create_dir_all(&backup_dir)
        .map_err(|err| MsError::Config(format!("create {}: {err}", backup_dir.display())))?;

    let mut entries = Vec::new();
    let mut total_bytes = 0u64;

    // The database engine captures committed WAL contents into one verified
    // image. Raw main/WAL/SHM copies can come from different generations.
    let database_snapshot = backup_dir.join("ms.db");
    ctx.db.snapshot_to(&database_snapshot)?;
    let database_bytes = std::fs::metadata(&database_snapshot)?.len();
    total_bytes += database_bytes;
    entries.push(BackupEntry {
        name: "ms.db".to_string(),
        source_path: ctx.ms_root.join("ms.db").display().to_string(),
        backup_path: database_snapshot.display().to_string(),
        bytes: database_bytes,
        is_dir: false,
        sha256: Some(digest_path(&database_snapshot)?),
    });

    let archive = ctx.ms_root.join("archive");
    if archive.exists() {
        let backup_path = backup_dir.join("archive");
        let bytes = copy_dir_recursive(&archive, &backup_path)?;
        total_bytes += bytes;
        entries.push(BackupEntry {
            name: "archive".to_string(),
            source_path: archive.display().to_string(),
            backup_path: backup_path.display().to_string(),
            bytes,
            is_dir: true,
            sha256: Some(digest_path(&backup_path)?),
        });
    }

    let index = ctx.ms_root.join("index");
    if index.exists() {
        let backup_path = backup_dir.join("index");
        let bytes = copy_dir_recursive(&index, &backup_path)?;
        total_bytes += bytes;
        entries.push(BackupEntry {
            name: "index".to_string(),
            source_path: index.display().to_string(),
            backup_path: backup_path.display().to_string(),
            bytes,
            is_dir: true,
            sha256: Some(digest_path(&backup_path)?),
        });
    }

    let config_path = if ctx.config_path.exists() {
        let backup_path = backup_dir.join("config.toml");
        let bytes = copy_file(&ctx.config_path, &backup_path)?;
        total_bytes += bytes;
        entries.push(BackupEntry {
            name: "config".to_string(),
            source_path: ctx.config_path.display().to_string(),
            backup_path: backup_path.display().to_string(),
            bytes,
            is_dir: false,
            sha256: Some(digest_path(&backup_path)?),
        });
        Some(ctx.config_path.display().to_string())
    } else {
        None
    };

    for &(name, is_dir) in STATE_ENTRIES {
        let source = ctx.ms_root.join(name);
        let destination = backup_dir.join(name);
        if !source.try_exists()? {
            continue;
        }
        if is_dir {
            let bytes = copy_dir_recursive(&source, &destination)?;
            total_bytes += bytes;
            entries.push(BackupEntry {
                name: name.to_string(),
                source_path: source.display().to_string(),
                backup_path: destination.display().to_string(),
                bytes,
                is_dir,
                sha256: Some(digest_path(&destination)?),
            });
        } else {
            push_file_entry(&mut entries, &mut total_bytes, name, &source, &destination)?;
        }
    }

    let manifest = BackupManifest {
        format_version: 2,
        id: backup_id.clone(),
        created_at: Utc::now().to_rfc3339(),
        ms_root: ctx.ms_root.display().to_string(),
        config_path,
        entries,
        total_bytes,
    };
    let manifest_path = backup_dir.join("manifest.json");
    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|err| MsError::Config(format!("serialize manifest: {err}")))?;
    crate::core::recovery::atomic_write(&manifest_path, manifest_json.as_bytes())?;

    if ctx.output_format != OutputFormat::Human {
        return crate::cli::output::emit_json(&manifest);
    }

    println!("Backup created: {backup_id}");
    println!("Path: {}", backup_dir.display());
    println!("Entries: {}", manifest.entries.len());
    println!("Size: {} bytes", manifest.total_bytes);
    Ok(())
}

fn run_list(ctx: &BackupPaths<'_>, args: &BackupListArgs) -> Result<()> {
    let backup_root = ctx.ms_root.join("backups");
    if !backup_root.exists() {
        if ctx.output_format != OutputFormat::Human {
            return crate::cli::output::emit_json(&serde_json::json!({
                "status": "ok",
                "count": 0,
                "backups": []
            }));
        }
        println!("No backups found.");
        return Ok(());
    }

    let mut backups = Vec::new();
    let mut dirs = std::fs::read_dir(&backup_root)
        .map_err(|err| MsError::Config(format!("read {}: {err}", backup_root.display())))?
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.path().is_dir())
        .collect::<Vec<_>>();
    dirs.sort_by_key(std::fs::DirEntry::file_name);
    dirs.reverse();

    for entry in dirs.into_iter().take(args.limit) {
        let path = entry.path();
        let manifest_path = path.join("manifest.json");
        if let Ok(content) = std::fs::read_to_string(&manifest_path) {
            if let Ok(manifest) = serde_json::from_str::<BackupManifest>(&content) {
                backups.push(manifest);
                continue;
            }
        }
        backups.push(BackupManifest {
            format_version: 1,
            id: entry.file_name().to_string_lossy().to_string(),
            created_at: String::new(),
            ms_root: ctx.ms_root.display().to_string(),
            config_path: None,
            entries: Vec::new(),
            total_bytes: 0,
        });
    }

    if ctx.output_format != OutputFormat::Human {
        return crate::cli::output::emit_json(&serde_json::json!({
            "status": "ok",
            "count": backups.len(),
            "backups": backups,
        }));
    }

    if backups.is_empty() {
        println!("No backups found.");
        return Ok(());
    }

    println!("Backups:");
    for backup in backups {
        let created = if backup.created_at.is_empty() {
            "unknown".to_string()
        } else {
            backup.created_at.clone()
        };
        println!("  {}  {}  {} bytes", backup.id, created, backup.total_bytes);
    }
    Ok(())
}

fn run_restore(ctx: &BackupPaths<'_>, args: &BackupRestoreArgs) -> Result<()> {
    if !args.approve {
        return Err(MsError::ApprovalRequired(
            "backup restore requires --approve".to_string(),
        ));
    }
    let _lock = GlobalLock::acquire(&ctx.ms_root)?;
    ensure_no_pending_restore(ctx.ms_root)?;

    let backup_root = ctx.ms_root.join("backups");
    let backup_id = match (&args.id, args.latest) {
        (Some(id), false) => {
            validate_backup_id(id)?;
            id.clone()
        }
        (None, true) => latest_backup_id(&backup_root)?,
        (Some(_), true) => {
            return Err(MsError::ValidationFailed(
                "cannot use both id and --latest".to_string(),
            ));
        }
        (None, false) => {
            return Err(MsError::ValidationFailed(
                "restore requires backup id or --latest".to_string(),
            ));
        }
    };
    validate_backup_id(&backup_id)?;

    let backup_dir = backup_root.join(&backup_id);
    let manifest_path = backup_dir.join("manifest.json");
    if !manifest_path.exists() {
        return Err(MsError::NotFound(format!(
            "backup {backup_id} missing manifest"
        )));
    }
    let manifest_content = std::fs::read_to_string(&manifest_path)
        .map_err(|err| MsError::Config(format!("read {}: {err}", manifest_path.display())))?;
    let manifest: BackupManifest = serde_json::from_str(&manifest_content)?;

    // Validate the *entire* snapshot before touching any live file. Previously
    // a missing or malformed entry late in the manifest silently produced a
    // partially restored store (potentially mixing incompatible DB and Git
    // archive generations).
    let restore_plan = prepare_restore_plan(
        &manifest,
        &backup_id,
        &backup_dir,
        &ctx.ms_root,
        &ctx.config_path,
    )?;
    let mut staged = stage_restore(ctx, &manifest, &restore_plan)?;
    activate_restore(ctx.ms_root, &mut staged)?;
    let restored = restore_plan.len();
    let skipped: Vec<String> = Vec::new();

    if ctx.output_format != OutputFormat::Human {
        return crate::cli::output::emit_json(&serde_json::json!({
            "status": "ok",
            "restored": manifest.id,
            "entries": manifest.entries.len(),
            "restored_count": restored,
            "skipped": skipped,
            "retained_generation": staged.directory,
        }));
    }

    println!("Restored backup: {}", manifest.id);
    println!("Entries restored: {restored}");
    println!("Previous state retained: {}", staged.directory.display());
    if !skipped.is_empty() {
        println!("Entries skipped: {}", skipped.join(", "));
    }
    Ok(())
}

#[derive(Serialize)]
struct RestoreMove {
    destination: PathBuf,
    replacement: Option<PathBuf>,
    retained: PathBuf,
    had_original: bool,
    is_dir: bool,
    #[serde(skip)]
    original_moved: bool,
    #[serde(skip)]
    replacement_installed: bool,
}

#[derive(Serialize)]
struct StagedRestore {
    backup_id: String,
    directory: PathBuf,
    database: PathBuf,
    moves: Vec<RestoreMove>,
}

/// Materialize and verify every replacement before the first live rename.
/// Config is staged next to its destination so a separately mounted config
/// directory never turns activation into a cross-filesystem rename.
fn stage_restore(
    ctx: &BackupPaths<'_>,
    manifest: &BackupManifest,
    plan: &[(PathBuf, PathBuf, bool)],
) -> Result<StagedRestore> {
    validate_restore_destinations(ctx, plan)?;
    let root = ctx.ms_root.canonicalize()?;
    let restore_root = root.join("restores");
    if let Ok(metadata) = std::fs::symlink_metadata(&restore_root) {
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(MsError::ValidationFailed(
                "restore retention path is not a regular directory".to_string(),
            ));
        }
    }
    std::fs::create_dir_all(&restore_root)?;
    let restore_id = uuid::Uuid::new_v4().to_string();
    let directory = restore_root.join(&restore_id);
    std::fs::create_dir(&directory)?;
    let incoming = directory.join("incoming");
    let previous = directory.join("previous");
    std::fs::create_dir(&incoming)?;
    std::fs::create_dir(&previous)?;
    let mut moves = Vec::new();

    for (entry, (source, destination, is_dir)) in manifest.entries.iter().zip(plan) {
        let expected_digest = entry
            .sha256
            .clone()
            .map_or_else(|| digest_path(source), Ok)?;
        let (replacement, retained) = if entry.name == "config" {
            config_staging_paths(destination, &restore_id)?
        } else if entry.name == "ms.db-shm" {
            // Validate legacy SHM bytes but never let a new engine trust a
            // copied process-shared index from the original database.
            (
                directory.join("legacy-ms.db-shm"),
                previous.join("ms.db-shm"),
            )
        } else {
            (incoming.join(&entry.name), previous.join(&entry.name))
        };
        let bytes = if *is_dir {
            copy_dir_recursive(source, &replacement)?
        } else {
            copy_file(source, &replacement)?
        };
        if bytes != entry.bytes || digest_path(&replacement)? != expected_digest {
            return Err(MsError::ValidationFailed(format!(
                "backup entry '{}' changed during staging; live state was not modified",
                entry.name
            )));
        }
        // Legacy WAL is read only by the staged database; SHM is derived and
        // must never be installed into a different database generation.
        if entry.name != "ms.db-wal" && entry.name != "ms.db-shm" {
            moves.push(restore_move(
                destination,
                Some(replacement),
                retained,
                *is_dir,
            )?);
        }
    }

    // Validate the copied database and consolidate legacy WAL-bearing backups
    // into a standalone image. This operates only on disposable staged copies.
    let database = directory.join("ready.db");
    {
        use fsqlite::compat::RowExt;
        let staged_db = crate::storage::Database::open(incoming.join("ms.db"))?;
        let check: String = staged_db
            .conn()
            .query_row("PRAGMA quick_check")?
            .get_typed(0)?;
        if check != "ok" {
            return Err(MsError::ValidationFailed(format!(
                "backup database integrity check failed: {check}"
            )));
        }
        staged_db.snapshot_to(&database)?;
    }
    let database_move = moves
        .iter_mut()
        .find(|entry| entry.destination == ctx.ms_root.join("ms.db"))
        .ok_or_else(|| MsError::ValidationFailed("backup has no database replacement".into()))?;
    database_move.replacement = Some(database.clone());

    // A snapshot's missing state means absent, not "keep newer state". In
    // particular, replaying newer 2PC/feedback intents against the restored DB
    // would undo the restore on the next command.
    for (name, is_dir) in [("archive", true), ("index", true)]
        .into_iter()
        .chain(STATE_ENTRIES.iter().copied())
    {
        let destination = ctx.ms_root.join(name);
        if !moves.iter().any(|entry| entry.destination == destination) {
            moves.push(restore_move(
                &destination,
                None,
                previous.join(name),
                is_dir,
            )?);
        }
    }
    if !moves
        .iter()
        .any(|entry| entry.destination == ctx.config_path)
    {
        let (_, retained) = config_staging_paths(ctx.config_path, &restore_id)?;
        moves.push(restore_move(ctx.config_path, None, retained, false)?);
    }

    // Database sidecars belong to the displaced generation. Keep namespace
    // lock files in place: renaming those would split the lock domain.
    append_database_sidecars(ctx.ms_root, &previous, &mut moves)?;
    sync_directory(&incoming)?;
    sync_directory(&previous)?;
    sync_directory(&directory)?;
    sync_directory(&restore_root)?;
    Ok(StagedRestore {
        backup_id: manifest.id.clone(),
        directory,
        database,
        moves,
    })
}

fn config_staging_paths(destination: &Path, id: &str) -> Result<(PathBuf, PathBuf)> {
    let destination = absolute_destination(destination)?;
    let parent = destination.parent().ok_or_else(|| {
        MsError::ValidationFailed("config path has no parent directory".to_string())
    })?;
    std::fs::create_dir_all(parent)?;
    let parent = parent.canonicalize()?;
    Ok((
        parent.join(format!(".ms-restore-{id}-config.new")),
        parent.join(format!(".ms-restore-{id}-config.previous")),
    ))
}

fn absolute_destination(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    // Resolve the nearest existing ancestor, including aliases followed by
    // not-yet-created directories (link/new/config.toml). Falling back to the
    // lexical spelling would let that path alias a replaced archive directory.
    // Preserve `..` until canonicalization: link/.. follows the link's target,
    // not the lexical parent of the link itself.
    let mut ancestor = absolute.as_path();
    let mut suffix = Vec::new();
    loop {
        match ancestor.canonicalize() {
            Ok(mut resolved) => {
                for component in suffix.iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = ancestor.file_name().ok_or_else(|| {
                    MsError::ValidationFailed("restore destination has no existing ancestor".into())
                })?;
                suffix.push(name.to_os_string());
                ancestor = ancestor.parent().ok_or_else(|| {
                    MsError::ValidationFailed("restore destination has no parent".into())
                })?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn validate_restore_destinations(
    ctx: &BackupPaths<'_>,
    plan: &[(PathBuf, PathBuf, bool)],
) -> Result<()> {
    let root = ctx.ms_root.canonicalize()?;
    let config = absolute_destination(ctx.config_path)?;
    // A --config override must never target a store component, lock, retained
    // generation or backup. It is a separate file in the restore transaction.
    for name in [
        "ms.db",
        "archive",
        "index",
        "backups",
        "restores",
        "ms.lock",
        "ms.lock.holder",
    ]
    .into_iter()
    .chain(STATE_ENTRIES.iter().map(|(name, _)| *name))
    {
        let reserved = root.join(name);
        if config.starts_with(&reserved) || reserved.starts_with(&config) {
            return Err(MsError::ValidationFailed(format!(
                "config restore destination overlaps store component {}",
                reserved.display()
            )));
        }
    }
    if config.parent() == Some(root.as_path())
        && config.file_name().is_some_and(|name| {
            name.to_string_lossy().starts_with("ms.db-")
                || name == "ms.db.fsqlite-shm"
                || name == "ms.wal-fec.tmp"
                || name == "restore.pending.json"
        })
    {
        return Err(MsError::ValidationFailed(
            "config restore destination overlaps database recovery state".to_string(),
        ));
    }
    let destinations = plan
        .iter()
        .map(|(_, destination, _)| absolute_destination(destination))
        .collect::<Result<Vec<_>>>()?;
    for (index, destination) in destinations.iter().enumerate() {
        for other in &destinations[index + 1..] {
            if destination.starts_with(other) || other.starts_with(destination) {
                return Err(MsError::ValidationFailed(
                    "backup restore destinations overlap".to_string(),
                ));
            }
        }
    }
    Ok(())
}

fn restore_move(
    destination: &Path,
    replacement: Option<PathBuf>,
    retained: PathBuf,
    is_dir: bool,
) -> Result<RestoreMove> {
    let had_original = match std::fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink()
                || (is_dir && !metadata.is_dir())
                || (!is_dir && !metadata.is_file())
            {
                return Err(MsError::ValidationFailed(format!(
                    "unsafe restore destination: {}",
                    destination.display()
                )));
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    Ok(RestoreMove {
        destination: destination.to_path_buf(),
        replacement,
        retained,
        had_original,
        is_dir,
        original_moved: false,
        replacement_installed: false,
    })
}

fn append_database_sidecars(
    ms_root: &Path,
    previous: &Path,
    moves: &mut Vec<RestoreMove>,
) -> Result<()> {
    for entry in std::fs::read_dir(ms_root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let destination = entry.path();
        if (matches!(
            name.as_ref(),
            "ms.db-wal"
                | "ms.db-shm"
                | "ms.db-journal"
                | "ms.db-wal-fec"
                | "ms.db.fsqlite-shm"
                | "ms.wal-fec.tmp"
        ) || name.starts_with("ms.db-wal-seg-"))
            && !moves.iter().any(|item| item.destination == destination)
        {
            moves.push(restore_move(
                &destination,
                None,
                previous.join(entry.file_name()),
                false,
            )?);
        }
    }
    Ok(())
}

#[cfg(any(unix, windows))]
fn activate_restore(ms_root: &Path, staged: &mut StagedRestore) -> Result<()> {
    let live_database = ms_root.join("ms.db");
    if !live_database.try_exists()? {
        return Err(MsError::TransactionFailed(format!(
            "cannot safely restore a missing live database at {}; its namespace identity \
             cannot be inferred. Preserve the backup and namespace files for offline recovery. \
             Live state was not modified",
            live_database.display()
        )));
    }
    let database = live_database.canonicalize()?;
    let original_file = std::fs::File::open(&database)?;
    let replacement_file = std::fs::File::open(&staged.database)?;
    let original_identity = fsqlite::FileIdentity::from_file(&original_file)?.ok_or_else(|| {
        MsError::TransactionFailed("database file identity is unavailable".into())
    })?;
    let replacement_identity =
        fsqlite::FileIdentity::from_file(&replacement_file)?.ok_or_else(|| {
            MsError::TransactionFailed("replacement database identity is unavailable".into())
        })?;

    let journal = ms_root.join("restore.pending.json");
    let mut journal_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&journal)?;
    journal_file.write_all(&serde_json::to_vec_pretty(staged)?)?;
    journal_file.sync_all()?;
    drop(journal_file);
    sync_directory(ms_root)?;

    // Unlike the app's writer lock, this namespace lease excludes every live
    // FrankenSQLite connection across processes, including read-only clients.
    let mut transition =
        match fsqlite::begin_database_namespace_generation_transition(&database, original_identity)
        {
            Ok(transition) => transition,
            Err(fsqlite_error::FrankenError::Busy) => {
                archive_restore_journal(ms_root, &staged.directory, "refused.json")?;
                return Err(MsError::TransactionFailed(
                    "cannot restore while another database connection is open; close other ms \
                 commands and MCP servers, then retry. Live state was not modified"
                        .into(),
                ));
            }
            Err(error) => return Err(error.into()),
        };

    let activation: Result<()> = (|| {
        // A peer could have completed a SQLite-only write while staging was
        // in progress. Reinspect the complete family after acquiring exclusion.
        append_database_sidecars(
            ms_root,
            &staged.directory.join("previous"),
            &mut staged.moves,
        )?;
        for entry in &mut staged.moves {
            let checked = restore_move(
                &entry.destination,
                entry.replacement.clone(),
                entry.retained.clone(),
                entry.is_dir,
            )?;
            entry.had_original = checked.had_original;
        }
        crate::core::recovery::atomic_write(&journal, &serde_json::to_vec_pretty(&staged)?)?;
        activate_moves(&mut staged.moves)?;
        sync_restore_parents(&staged.moves)?;
        transition.publish_replacement(replacement_identity)?;
        Ok(())
    })();
    if let Err(error) = activation {
        // Keep the fail-closed marker if rollback or namespace publication
        // cannot complete. Never report success for a mixed generation.
        rollback_moves(&mut staged.moves).map_err(|rollback| {
            MsError::TransactionFailed(format!(
                "restore failed ({error}); rollback needs recovery ({rollback}); see {}",
                journal.display()
            ))
        })?;
        sync_restore_parents(&staged.moves)?;
        transition.publish_replacement(original_identity)?;
        transition.finish()?;
        archive_restore_journal(ms_root, &staged.directory, "rolled-back.json")?;
        return Err(error);
    }
    transition.finish()?;
    archive_restore_journal(ms_root, &staged.directory, "completed.json")?;
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn activate_restore(_ms_root: &Path, _staged: &mut StagedRestore) -> Result<()> {
    Err(MsError::NotImplemented(
        "safe backup restore requires native database namespace locking".into(),
    ))
}

fn activate_moves(moves: &mut [RestoreMove]) -> Result<()> {
    for entry in moves {
        if entry.had_original {
            std::fs::rename(&entry.destination, &entry.retained)?;
            entry.original_moved = true;
        }
        if let Some(replacement) = &entry.replacement {
            std::fs::rename(replacement, &entry.destination)?;
            entry.replacement_installed = true;
        }
    }
    Ok(())
}

fn rollback_moves(moves: &mut [RestoreMove]) -> Result<()> {
    for entry in moves.iter_mut().rev() {
        if entry.replacement_installed {
            let replacement = entry.replacement.as_ref().ok_or_else(|| {
                MsError::TransactionFailed("missing staged replacement path".into())
            })?;
            std::fs::rename(&entry.destination, replacement)?;
            entry.replacement_installed = false;
        }
        if entry.original_moved {
            std::fs::rename(&entry.retained, &entry.destination)?;
            entry.original_moved = false;
        }
    }
    Ok(())
}

fn sync_restore_parents(moves: &[RestoreMove]) -> Result<()> {
    let mut parents = std::collections::BTreeSet::new();
    for entry in moves {
        for path in [&entry.destination, &entry.retained]
            .into_iter()
            .chain(entry.replacement.iter())
        {
            if let Some(parent) = path.parent() {
                parents.insert(parent);
            }
        }
    }
    for parent in parents {
        sync_directory(parent)?;
    }
    Ok(())
}

fn archive_restore_journal(ms_root: &Path, directory: &Path, name: &str) -> Result<()> {
    std::fs::rename(ms_root.join("restore.pending.json"), directory.join(name))?;
    sync_directory(ms_root)?;
    sync_directory(directory)
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    std::fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// A manifest is untrusted input even when it lives under our backup root.
/// Preflight every payload to avoid partial writes on ordinary missing/corrupt
/// snapshots, and reject aliases, symlinks, duplicates and unexpected entries.
fn prepare_restore_plan(
    manifest: &BackupManifest,
    requested_id: &str,
    backup_dir: &Path,
    ms_root: &Path,
    config_path: &Path,
) -> Result<Vec<(PathBuf, PathBuf, bool)>> {
    use std::collections::HashSet;

    if !(1..=2).contains(&manifest.format_version) {
        return Err(MsError::ValidationFailed(format!(
            "unsupported backup format version {}",
            manifest.format_version
        )));
    }
    let backup_meta = std::fs::symlink_metadata(backup_dir)?;
    if !backup_meta.is_dir() || backup_meta.file_type().is_symlink() {
        return Err(MsError::ValidationFailed(
            "backup directory must be a regular directory".to_string(),
        ));
    }
    if manifest.id != requested_id {
        return Err(MsError::ValidationFailed(format!(
            "backup manifest ID '{}' does not match requested ID '{requested_id}'",
            manifest.id
        )));
    }
    let mut seen = HashSet::new();
    let mut plan = Vec::with_capacity(manifest.entries.len());
    let mut total_bytes = 0u64;
    for entry in &manifest.entries {
        if !seen.insert(entry.name.as_str()) {
            return Err(MsError::ValidationFailed(format!(
                "duplicate backup entry '{}'",
                entry.name
            )));
        }
        let (source, dest, is_dir) =
            restore_paths_for_entry(ms_root, config_path, backup_dir, &entry.name).ok_or_else(
                || MsError::ValidationFailed(format!("unknown backup entry '{}'", entry.name)),
            )?;
        if entry.is_dir != is_dir {
            return Err(MsError::ValidationFailed(format!(
                "backup entry '{}' has incorrect type",
                entry.name
            )));
        }
        validate_restore_paths(
            source.to_string_lossy().as_ref(),
            dest.to_string_lossy().as_ref(),
            backup_dir,
            ms_root,
            config_path,
        )?;
        // Never follow symlinks in either a backup or the live restore target.
        // In particular, a symlink nested in an archive could overwrite paths
        // outside the store when recursively copied.
        let source_meta = std::fs::symlink_metadata(&source).map_err(|err| {
            MsError::ValidationFailed(format!(
                "backup entry '{}' is missing or inaccessible: {err}",
                entry.name
            ))
        })?;
        if source_meta.file_type().is_symlink()
            || (is_dir && !source_meta.is_dir())
            || (!is_dir && !source_meta.is_file())
        {
            return Err(MsError::ValidationFailed(format!(
                "backup entry '{}' has an unsafe file type",
                entry.name
            )));
        }
        let actual_bytes = if is_dir {
            checked_tree_bytes(&source)?
        } else {
            source_meta.len()
        };
        if actual_bytes != entry.bytes {
            return Err(MsError::ValidationFailed(format!(
                "backup entry '{}' size mismatch: expected {}, got {}",
                entry.name, entry.bytes, actual_bytes
            )));
        }
        if let Some(expected) = &entry.sha256 {
            if digest_path(&source)? != *expected {
                return Err(MsError::ValidationFailed(format!(
                    "backup entry '{}' checksum mismatch",
                    entry.name
                )));
            }
        } else if manifest.format_version >= 2 {
            return Err(MsError::ValidationFailed(format!(
                "backup entry '{}' is missing its checksum",
                entry.name
            )));
        }
        if let Ok(dest_meta) = std::fs::symlink_metadata(&dest) {
            if dest_meta.file_type().is_symlink()
                || (is_dir && !dest_meta.is_dir())
                || (!is_dir && !dest_meta.is_file())
            {
                return Err(MsError::ValidationFailed(format!(
                    "restore destination '{}' has an unsafe file type",
                    dest.display()
                )));
            }
        }
        total_bytes = total_bytes
            .checked_add(actual_bytes)
            .ok_or_else(|| MsError::ValidationFailed("backup payload size overflow".to_string()))?;
        plan.push((source, dest, is_dir));
    }
    if total_bytes != manifest.total_bytes {
        return Err(MsError::ValidationFailed(format!(
            "backup total size mismatch: expected {}, got {}",
            manifest.total_bytes, total_bytes
        )));
    }
    // The database is mandatory: restoring just an archive or index is not
    // a coherent state restore. Older backups contain optional WAL/SHM files.
    if !seen.contains("ms.db") {
        return Err(MsError::ValidationFailed(
            "backup manifest does not contain ms.db".to_string(),
        ));
    }
    Ok(plan)
}

fn checked_tree_bytes(path: &Path) -> Result<u64> {
    let mut total = 0u64;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let metadata = std::fs::symlink_metadata(entry.path())?;
        if metadata.file_type().is_symlink() {
            return Err(MsError::ValidationFailed(format!(
                "backup contains symlink: {}",
                entry.path().display()
            )));
        }
        let bytes = if metadata.is_dir() {
            checked_tree_bytes(&entry.path())?
        } else if metadata.is_file() {
            metadata.len()
        } else {
            return Err(MsError::ValidationFailed(format!(
                "backup contains unsupported file type: {}",
                entry.path().display()
            )));
        };
        total = total
            .checked_add(bytes)
            .ok_or_else(|| MsError::ValidationFailed("backup payload size overflow".to_string()))?;
    }
    Ok(total)
}

fn timestamp_id() -> String {
    Utc::now().format("%Y%m%d%H%M%S").to_string()
}

fn validate_backup_id(id: &str) -> Result<()> {
    crate::security::path_policy::validate_path_component(id)?;
    if id.contains("..") {
        return Err(MsError::ValidationFailed(
            "backup id contains invalid path characters".to_string(),
        ));
    }
    Ok(())
}

/// Validate that restore paths are safe (no path traversal attacks).
///
/// - `backup_path` must be within `backup_dir`
/// - `dest_path` must be within `ms_root` or be the `config_path`
fn validate_restore_paths(
    backup_path: &str,
    dest_path: &str,
    backup_dir: &Path,
    ms_root: &Path,
    config_path: &Path,
) -> Result<()> {
    // Check for null bytes (path injection attack)
    if backup_path.contains('\0') || dest_path.contains('\0') {
        return Err(MsError::ValidationFailed(
            "restore path contains null byte".to_string(),
        ));
    }

    let backup_path = PathBuf::from(backup_path);
    let dest_path = PathBuf::from(dest_path);

    // Validate backup source is within backup_dir
    // Use lexical normalization first, then check prefix
    let normalized_backup = normalize_path(&backup_path);
    let normalized_backup_dir = normalize_path(backup_dir);
    if !normalized_backup.starts_with(&normalized_backup_dir) {
        return Err(MsError::ValidationFailed(format!(
            "backup path escapes backup directory: {}",
            backup_path.display()
        )));
    }

    // Validate destination is within ms_root or is config_path
    let normalized_dest = normalize_path(&dest_path);
    let normalized_ms_root = normalize_path(ms_root);
    let normalized_config = normalize_path(config_path);

    let dest_in_ms_root = normalized_dest.starts_with(&normalized_ms_root);
    let dest_is_config =
        normalized_dest == normalized_config || normalized_dest.starts_with(&normalized_config);

    if !dest_in_ms_root && !dest_is_config {
        return Err(MsError::ValidationFailed(format!(
            "restore destination outside allowed paths: {}",
            dest_path.display()
        )));
    }

    Ok(())
}

fn restore_paths_for_entry(
    ms_root: &Path,
    config_path: &Path,
    backup_dir: &Path,
    entry_name: &str,
) -> Option<(PathBuf, PathBuf, bool)> {
    match entry_name {
        "ms.db" => Some((backup_dir.join("ms.db"), ms_root.join("ms.db"), false)),
        "ms.db-wal" => Some((
            backup_dir.join("ms.db-wal"),
            ms_root.join("ms.db-wal"),
            false,
        )),
        "ms.db-shm" => Some((
            backup_dir.join("ms.db-shm"),
            ms_root.join("ms.db-shm"),
            false,
        )),
        "archive" => Some((backup_dir.join("archive"), ms_root.join("archive"), true)),
        "index" => Some((backup_dir.join("index"), ms_root.join("index"), true)),
        "config" => Some((
            backup_dir.join("config.toml"),
            config_path.to_path_buf(),
            false,
        )),
        _ => STATE_ENTRIES
            .iter()
            .find(|(name, _)| *name == entry_name)
            .map(|(_, is_dir)| {
                (
                    backup_dir.join(entry_name),
                    ms_root.join(entry_name),
                    *is_dir,
                )
            }),
    }
}

/// Normalize a path by resolving `.` and `..` components lexically.
/// This doesn't access the filesystem, so it works on non-existent paths.
fn normalize_path(path: &Path) -> PathBuf {
    crate::security::path_policy::normalize_path(path)
}

fn latest_backup_id(root: &Path) -> Result<String> {
    if !root.exists() {
        return Err(MsError::NotFound("no backups found".to_string()));
    }
    let mut latest = None;
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let manifest_path = entry.path().join("manifest.json");
        let Ok(bytes) = std::fs::read(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<BackupManifest>(&bytes) else {
            continue;
        };
        if manifest.id != entry.file_name().to_string_lossy()
            || validate_backup_id(&manifest.id).is_err()
            || !(1..=2).contains(&manifest.format_version)
            || !manifest.entries.iter().any(|item| item.name == "ms.db")
        {
            continue;
        }
        let Ok(created_at) = chrono::DateTime::parse_from_rfc3339(&manifest.created_at) else {
            continue;
        };
        let candidate = (created_at, manifest.id);
        if latest.as_ref().is_none_or(|current| &candidate > current) {
            latest = Some(candidate);
        }
    }
    latest.map(|(_, id)| id).ok_or_else(|| {
        MsError::NotFound("no completed backups with valid timestamps found".to_string())
    })
}

fn push_file_entry(
    entries: &mut Vec<BackupEntry>,
    total_bytes: &mut u64,
    name: &str,
    src: &Path,
    dst: &Path,
) -> Result<()> {
    if !src.exists() {
        return Ok(());
    }
    let bytes = copy_file(src, dst)?;
    *total_bytes += bytes;
    entries.push(BackupEntry {
        name: name.to_string(),
        source_path: src.display().to_string(),
        backup_path: dst.display().to_string(),
        bytes,
        is_dir: false,
        sha256: Some(digest_path(dst)?),
    });
    Ok(())
}

fn copy_file(src: &Path, dst: &Path) -> Result<u64> {
    let source_metadata = std::fs::symlink_metadata(src)?;
    if !source_metadata.is_file() || source_metadata.file_type().is_symlink() {
        return Err(MsError::ValidationFailed(format!(
            "refusing to copy non-regular file: {}",
            src.display()
        )));
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| MsError::Config(format!("create {}: {err}", parent.display())))?;
    }

    // Git object files are intentionally read-only. A restore overlays an
    // existing archive, so opening one of those destination files for
    // truncation fails unless the owner-write bit is enabled first. Preserve
    // the old permissions if the copy fails; on success, mirror the source
    // permissions so restored Git objects remain read-only.
    let previous_permissions = make_destination_writable(dst)?;
    let copied = match (|| -> std::io::Result<u64> {
        let mut source = std::fs::File::open(src)?;
        let mut destination = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(dst)?;
        let bytes = std::io::copy(&mut source, &mut destination)?;
        // Flush before applying a read-only Git object's source permissions.
        // This also works on Windows, where a read-only handle cannot flush.
        destination.sync_all()?;
        Ok(bytes)
    })() {
        Ok(bytes) => bytes,
        Err(err) => {
            if let Some(permissions) = previous_permissions {
                let _ = std::fs::set_permissions(dst, permissions);
            }
            return Err(MsError::Config(format!(
                "copy {} to {}: {err}",
                src.display(),
                dst.display()
            )));
        }
    };

    let source_permissions = source_metadata.permissions();
    std::fs::set_permissions(dst, source_permissions)
        .map_err(|err| MsError::Config(format!("set permissions on {}: {err}", dst.display())))?;
    Ok(copied)
}

fn make_destination_writable(dst: &Path) -> Result<Option<std::fs::Permissions>> {
    let metadata = match std::fs::metadata(dst) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(MsError::Config(format!(
                "stat destination {}: {err}",
                dst.display()
            )));
        }
    };
    let original = metadata.permissions();
    if !original.readonly() {
        return Ok(None);
    }

    let mut writable = original.clone();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        writable.set_mode(writable.mode() | 0o200);
    }
    #[cfg(not(unix))]
    writable.set_readonly(false);

    std::fs::set_permissions(dst, writable).map_err(|err| {
        MsError::Config(format!(
            "make destination writable {}: {err}",
            dst.display()
        ))
    })?;
    Ok(Some(original))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<u64> {
    let source_metadata = std::fs::symlink_metadata(src)?;
    if !source_metadata.is_dir() || source_metadata.file_type().is_symlink() {
        return Err(MsError::ValidationFailed(format!(
            "refusing to copy non-regular directory: {}",
            src.display()
        )));
    }
    let mut total = 0u64;
    std::fs::create_dir_all(dst)
        .map_err(|err| MsError::Config(format!("create {}: {err}", dst.display())))?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let metadata = std::fs::symlink_metadata(&src_path)?;
        if metadata.file_type().is_symlink() {
            return Err(MsError::ValidationFailed(format!(
                "refusing to copy symlink: {}",
                src_path.display()
            )));
        }
        if metadata.is_dir() {
            total += copy_dir_recursive(&src_path, &dst_path)?;
        } else if metadata.is_file() {
            total += copy_file(&src_path, &dst_path)?;
        } else {
            return Err(MsError::ValidationFailed(format!(
                "refusing to copy unsupported file type: {}",
                src_path.display()
            )));
        }
    }
    sync_directory(dst)?;
    Ok(total)
}

/// Hash names, kinds, lengths and file contents in a stable tree order. This
/// catches same-size corruption and renamed files that byte counts miss.
fn digest_path(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    hash_tree(path, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

fn hash_tree(path: &Path, hasher: &mut Sha256) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Err(MsError::ValidationFailed(format!(
            "backup contains symlink: {}",
            path.display()
        )));
    }
    if metadata.is_file() {
        hasher.update(b"file\0");
        hasher.update(metadata.len().to_le_bytes());
        let mut file = std::fs::File::open(path)?;
        let mut buffer = [0u8; 64 * 1024];
        let mut bytes = 0u64;
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            bytes += read as u64;
        }
        if bytes != metadata.len() {
            return Err(MsError::ValidationFailed(format!(
                "backup file changed while hashing: {}",
                path.display()
            )));
        }
    } else if metadata.is_dir() {
        hasher.update(b"directory\0");
        let mut entries = std::fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            hasher.update((name.len() as u64).to_le_bytes());
            hasher.update(name);
            hash_tree(&entry.path(), hasher)?;
        }
        hasher.update(b"end\0");
    } else {
        return Err(MsError::ValidationFailed(format!(
            "backup contains unsupported file type: {}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_manifest(root: &Path, id: &str) -> BackupManifest {
        let dir = root.join("backups").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ms.db"), b"snapshot").unwrap();
        BackupManifest {
            format_version: 1,
            id: id.to_string(),
            created_at: String::new(),
            ms_root: root.display().to_string(),
            config_path: None,
            entries: vec![BackupEntry {
                name: "ms.db".to_string(),
                source_path: root.join("ms.db").display().to_string(),
                backup_path: dir.join("ms.db").display().to_string(),
                bytes: 8,
                is_dir: false,
                sha256: None,
            }],
            total_bytes: 8,
        }
    }

    #[test]
    fn restore_preflight_rejects_missing_and_corrupt_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let id = "snapshot";
        let dir = root.join("backups").join(id);
        let config = root.join("config.toml");
        let mut manifest = fixture_manifest(root, id);
        assert_eq!(
            prepare_restore_plan(&manifest, id, &dir, root, &config)
                .unwrap()
                .len(),
            1
        );

        manifest.entries.push(BackupEntry {
            name: "archive".into(),
            source_path: String::new(),
            backup_path: String::new(),
            bytes: 4,
            is_dir: true,
            sha256: None,
        });
        assert!(prepare_restore_plan(&manifest, id, &dir, root, &config).is_err());
        manifest.entries.pop();
        std::fs::write(dir.join("ms.db"), b"truncated").unwrap();
        assert!(prepare_restore_plan(&manifest, id, &dir, root, &config).is_err());
        std::fs::write(dir.join("ms.db"), b"snapshot").unwrap();

        manifest.entries[0].name = "unknown".into();
        assert!(prepare_restore_plan(&manifest, id, &dir, root, &config).is_err());
        manifest.entries[0].name = "ms.db".into();
        manifest.entries.push(BackupEntry {
            name: "ms.db".into(),
            source_path: String::new(),
            backup_path: String::new(),
            bytes: 8,
            is_dir: false,
            sha256: None,
        });
        assert!(prepare_restore_plan(&manifest, id, &dir, root, &config).is_err());
        manifest.entries.pop();
        assert!(prepare_restore_plan(&manifest, "different", &dir, root, &config).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn restore_preflight_rejects_symlinks_in_payload_and_destination() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let id = "snapshot";
        let dir = root.join("backups").join(id);
        let config = root.join("config.toml");
        let mut manifest = fixture_manifest(root, id);
        std::fs::create_dir_all(dir.join("archive")).unwrap();
        symlink(root.join("missing"), dir.join("archive").join("outside")).unwrap();
        manifest.entries.push(BackupEntry {
            name: "archive".into(),
            source_path: String::new(),
            backup_path: String::new(),
            bytes: 0,
            is_dir: true,
            sha256: None,
        });
        assert!(prepare_restore_plan(&manifest, id, &dir, root, &config).is_err());
        manifest.entries.pop();
        symlink(dir.join("ms.db"), root.join("ms.db")).unwrap();
        assert!(prepare_restore_plan(&manifest, id, &dir, root, &config).is_err());
    }

    #[test]
    fn restore_preflight_detects_same_size_corruption_and_missing_v2_checksum() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("backups/snapshot");
        let config = root.join("config.toml");
        let mut manifest = fixture_manifest(root, "snapshot");
        manifest.format_version = 2;
        assert!(prepare_restore_plan(&manifest, "snapshot", &dir, root, &config).is_err());
        manifest.entries[0].sha256 = Some(digest_path(&dir.join("ms.db")).unwrap());
        assert!(prepare_restore_plan(&manifest, "snapshot", &dir, root, &config).is_ok());
        std::fs::write(dir.join("ms.db"), b"tampered").unwrap();
        assert!(prepare_restore_plan(&manifest, "snapshot", &dir, root, &config).is_err());
    }

    #[test]
    fn restore_rejects_payload_changes_between_preflight_and_staging() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("backups/snapshot");
        let config = root.join("config.toml");
        let mut manifest = fixture_manifest(root, "snapshot");
        manifest.format_version = 2;
        manifest.entries[0].sha256 = Some(digest_path(&dir.join("ms.db")).unwrap());
        let plan = prepare_restore_plan(&manifest, "snapshot", &dir, root, &config).unwrap();
        std::fs::write(root.join("ms.db"), b"live-state").unwrap();
        std::fs::write(dir.join("ms.db"), b"tampered").unwrap();
        let paths = BackupPaths {
            ms_root: root,
            config_path: &config,
            output_format: OutputFormat::Json,
        };
        assert!(stage_restore(&paths, &manifest, &plan).is_err());
        assert_eq!(std::fs::read(root.join("ms.db")).unwrap(), b"live-state");
        assert!(ensure_no_pending_restore(root).is_ok());
    }

    #[test]
    fn restore_rejects_config_aliases_of_store_components() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for config in [
            root.join("ms.db"),
            root.join("archive/config.toml"),
            root.join("backups/config.toml"),
            root.join("tx/../ms.db-wal"),
            root.join("ms.wal-fec.tmp"),
            root.join("restore.pending.json"),
        ] {
            let paths = BackupPaths {
                ms_root: root,
                config_path: &config,
                output_format: OutputFormat::Json,
            };
            assert!(validate_restore_destinations(&paths, &[]).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn restore_rejects_config_alias_with_missing_descendants() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("archive")).unwrap();
        std::os::unix::fs::symlink(root.join("archive"), root.join("alias")).unwrap();
        let config = root.join("alias/new/config.toml");
        let paths = BackupPaths {
            ms_root: root,
            config_path: &config,
            output_format: OutputFormat::Json,
        };
        assert!(validate_restore_destinations(&paths, &[]).is_err());
        assert!(!root.join("archive/new").exists());
    }

    #[cfg(unix)]
    #[test]
    fn restore_rejects_config_parent_traversal_through_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("archive/subdir")).unwrap();
        std::os::unix::fs::symlink(root.join("archive/subdir"), root.join("alias")).unwrap();
        let config = root.join("alias/../config.toml");
        let paths = BackupPaths {
            ms_root: root,
            config_path: &config,
            output_format: OutputFormat::Json,
        };
        assert_eq!(
            absolute_destination(&config).unwrap(),
            root.canonicalize().unwrap().join("archive/config.toml")
        );
        assert!(validate_restore_destinations(&paths, &[]).is_err());
        assert!(!root.join("archive/config.toml").exists());
    }

    #[test]
    fn failed_activation_rolls_back_earlier_files_without_deleting_either_version() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let first = root.join("first");
        let second = root.join("second");
        let first_new = root.join("first.new");
        let second_new = root.join("second.new");
        std::fs::write(&first, b"first original").unwrap();
        std::fs::write(&second, b"second original").unwrap();
        std::fs::write(&first_new, b"first replacement").unwrap();
        std::fs::write(&second_new, b"second replacement").unwrap();
        let mut moves = vec![
            restore_move(
                &first,
                Some(first_new.clone()),
                root.join("first.old"),
                false,
            )
            .unwrap(),
            restore_move(
                &second,
                Some(second_new.clone()),
                root.join("missing/second.old"),
                false,
            )
            .unwrap(),
        ];
        assert!(activate_moves(&mut moves).is_err());
        rollback_moves(&mut moves).unwrap();
        assert_eq!(std::fs::read(first).unwrap(), b"first original");
        assert_eq!(std::fs::read(second).unwrap(), b"second original");
        assert_eq!(std::fs::read(first_new).unwrap(), b"first replacement");
        assert_eq!(std::fs::read(second_new).unwrap(), b"second replacement");
    }

    #[test]
    fn interrupted_restore_marker_blocks_store_open_until_explicit_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(ensure_no_pending_restore(tmp.path()).is_ok());
        std::fs::write(tmp.path().join("restore.pending.json"), b"partial journal").unwrap();
        let error = ensure_no_pending_restore(tmp.path()).unwrap_err();
        assert!(error.to_string().contains("requires recovery"));
        assert!(tmp.path().join("restore.pending.json").exists());
    }

    #[test]
    fn validate_backup_id_rejects_paths() {
        assert!(validate_backup_id("ok-id").is_ok());
        assert!(validate_backup_id("").is_err());
        assert!(validate_backup_id("../bad").is_err());
        assert!(validate_backup_id("bad/seg").is_err());
        assert!(validate_backup_id("bad\\seg").is_err());
    }

    #[test]
    fn validate_backup_id_rejects_null_bytes() {
        assert!(validate_backup_id("bad\0id").is_err());
        assert!(validate_backup_id("\0").is_err());
    }

    #[test]
    fn latest_backup_uses_manifest_chronology_and_ignores_incomplete_directories() {
        let dir = tempfile::tempdir().unwrap();
        for (id, created_at) in [
            ("z-old", "2024-01-01T00:00:00Z"),
            ("a-new", "2024-02-01T00:00:00Z"),
        ] {
            let mut manifest = fixture_manifest(dir.path(), id);
            manifest.created_at = created_at.into();
            std::fs::write(
                dir.path().join("backups").join(id).join("manifest.json"),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
        }
        let backup_root = dir.path().join("backups");
        std::fs::create_dir(backup_root.join("zzzz-incomplete")).unwrap();
        assert_eq!(latest_backup_id(&backup_root).unwrap(), "a-new");
    }

    #[test]
    fn latest_backup_rejects_invalid_timestamps_and_mismatched_ids() {
        let dir = tempfile::tempdir().unwrap();
        let mut manifest = fixture_manifest(dir.path(), "invalid");
        let path = dir.path().join("backups/invalid/manifest.json");
        std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(latest_backup_id(&dir.path().join("backups")).is_err());
        manifest.created_at = "2024-02-01T00:00:00Z".into();
        manifest.id = "elsewhere".into();
        std::fs::write(path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(latest_backup_id(&dir.path().join("backups")).is_err());
    }

    #[test]
    fn copy_file_overwrites_readonly_destination_and_restores_source_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let destination = dir.path().join("destination");
        std::fs::write(&source, "restored").unwrap();
        std::fs::write(&destination, "stale").unwrap();

        let mut readonly = std::fs::metadata(&destination).unwrap().permissions();
        readonly.set_readonly(true);
        std::fs::set_permissions(&destination, readonly).unwrap();

        copy_file(&source, &destination).unwrap();

        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "restored");
        assert_eq!(
            std::fs::metadata(&destination)
                .unwrap()
                .permissions()
                .readonly(),
            std::fs::metadata(&source).unwrap().permissions().readonly()
        );
    }

    #[test]
    fn validate_restore_paths_accepts_valid_paths() {
        let backup_dir = Path::new("/backups/20240101");
        let ms_root = Path::new("/home/user/.ms");
        let config_path = Path::new("/home/user/.ms/config.toml");

        // Valid: backup path in backup_dir, dest in ms_root
        assert!(
            validate_restore_paths(
                "/backups/20240101/ms.db",
                "/home/user/.ms/ms.db",
                backup_dir,
                ms_root,
                config_path,
            )
            .is_ok()
        );

        // Valid: dest is config_path
        assert!(
            validate_restore_paths(
                "/backups/20240101/config.toml",
                "/home/user/.ms/config.toml",
                backup_dir,
                ms_root,
                config_path,
            )
            .is_ok()
        );
    }

    #[test]
    fn validate_restore_paths_rejects_path_traversal() {
        let backup_dir = Path::new("/backups/20240101");
        let ms_root = Path::new("/home/user/.ms");
        let config_path = Path::new("/home/user/.ms/config.toml");

        // Reject: backup path escapes backup_dir
        assert!(
            validate_restore_paths(
                "/backups/20240101/../20230101/ms.db",
                "/home/user/.ms/ms.db",
                backup_dir,
                ms_root,
                config_path,
            )
            .is_err()
        );

        // Reject: dest escapes ms_root
        assert!(
            validate_restore_paths(
                "/backups/20240101/ms.db",
                "/home/user/.ms/../.bashrc",
                backup_dir,
                ms_root,
                config_path,
            )
            .is_err()
        );

        // Reject: dest to arbitrary location
        assert!(
            validate_restore_paths(
                "/backups/20240101/evil",
                "/etc/passwd",
                backup_dir,
                ms_root,
                config_path,
            )
            .is_err()
        );
    }

    #[test]
    fn validate_restore_paths_rejects_null_bytes() {
        let backup_dir = Path::new("/backups/20240101");
        let ms_root = Path::new("/home/user/.ms");
        let config_path = Path::new("/home/user/.ms/config.toml");

        // Reject: null byte in backup path
        assert!(
            validate_restore_paths(
                "/backups/20240101/ms\0.db",
                "/home/user/.ms/ms.db",
                backup_dir,
                ms_root,
                config_path,
            )
            .is_err()
        );

        // Reject: null byte in dest path
        assert!(
            validate_restore_paths(
                "/backups/20240101/ms.db",
                "/home/user/.ms/ms\0.db",
                backup_dir,
                ms_root,
                config_path,
            )
            .is_err()
        );
    }

    #[test]
    fn normalize_path_handles_parent_dir() {
        assert_eq!(
            normalize_path(Path::new("/a/b/../c")),
            PathBuf::from("/a/c")
        );
        assert_eq!(
            normalize_path(Path::new("/a/b/./c")),
            PathBuf::from("/a/b/c")
        );
        assert_eq!(
            normalize_path(Path::new("/a/b/../../c")),
            PathBuf::from("/c")
        );
    }

    #[test]
    fn restore_paths_for_entry_maps_known_paths() {
        let ms_root = Path::new("/tmp/ms-root");
        let config_path = Path::new("/tmp/ms-config/config.toml");
        let backup_dir = Path::new("/tmp/ms-backups/20240101010101");

        let (src, dst, is_dir) =
            restore_paths_for_entry(ms_root, config_path, backup_dir, "archive").unwrap();
        assert_eq!(src, backup_dir.join("archive"));
        assert_eq!(dst, ms_root.join("archive"));
        assert!(is_dir);

        let (src, dst, is_dir) =
            restore_paths_for_entry(ms_root, config_path, backup_dir, "config").unwrap();
        assert_eq!(src, backup_dir.join("config.toml"));
        assert_eq!(dst, config_path);
        assert!(!is_dir);
    }
}
