//! ms backup - snapshot and restore ms state.

use std::path::{Path, PathBuf};

use chrono::Utc;
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};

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
}

pub fn run(ctx: &AppContext, args: &BackupArgs) -> Result<()> {
    match &args.command {
        BackupCommand::Create(create) => run_create(ctx, create),
        BackupCommand::List(list) => run_list(ctx, list),
        BackupCommand::Restore(restore) => run_restore(ctx, restore),
    }
}

fn run_create(ctx: &AppContext, args: &BackupCreateArgs) -> Result<()> {
    let _lock = GlobalLock::acquire(&ctx.ms_root)?;
    let backup_root = backup_root(ctx);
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

    let ms_db = ctx.ms_root.join("ms.db");
    push_file_entry(
        &mut entries,
        &mut total_bytes,
        "ms.db",
        &ms_db,
        &backup_dir.join("ms.db"),
    )?;
    let wal = ctx.ms_root.join("ms.db-wal");
    push_file_entry(
        &mut entries,
        &mut total_bytes,
        "ms.db-wal",
        &wal,
        &backup_dir.join("ms.db-wal"),
    )?;
    let shm = ctx.ms_root.join("ms.db-shm");
    push_file_entry(
        &mut entries,
        &mut total_bytes,
        "ms.db-shm",
        &shm,
        &backup_dir.join("ms.db-shm"),
    )?;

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
        });
        Some(ctx.config_path.display().to_string())
    } else {
        None
    };

    let manifest = BackupManifest {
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
    std::fs::write(&manifest_path, manifest_json)
        .map_err(|err| MsError::Config(format!("write {}: {err}", manifest_path.display())))?;

    if ctx.output_format != OutputFormat::Human {
        return crate::cli::output::emit_json(&manifest);
    }

    println!("Backup created: {backup_id}");
    println!("Path: {}", backup_dir.display());
    println!("Entries: {}", manifest.entries.len());
    println!("Size: {} bytes", manifest.total_bytes);
    Ok(())
}

fn run_list(ctx: &AppContext, args: &BackupListArgs) -> Result<()> {
    let backup_root = backup_root(ctx);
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

fn run_restore(ctx: &AppContext, args: &BackupRestoreArgs) -> Result<()> {
    if !args.approve {
        return Err(MsError::ApprovalRequired(
            "backup restore requires --approve".to_string(),
        ));
    }
    let _lock = GlobalLock::acquire(&ctx.ms_root)?;

    let backup_root = backup_root(ctx);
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
    for (source, dest, is_dir) in &restore_plan {
        if *is_dir {
            // Remove files added after the snapshot, instead of merging two
            // archive/index generations. The destination must not be a symlink.
            if dest.exists() {
                std::fs::remove_dir_all(dest).map_err(|err| {
                    MsError::Config(format!("remove {} before restore: {err}", dest.display()))
                })?;
            }
            let _ = copy_dir_recursive(source, dest)?;
        } else {
            let _ = copy_file(source, dest)?;
        }
    }
    let restored = restore_plan.len();
    let skipped: Vec<String> = Vec::new();

    if ctx.output_format != OutputFormat::Human {
        return crate::cli::output::emit_json(&serde_json::json!({
            "status": "ok",
            "restored": manifest.id,
            "entries": manifest.entries.len(),
            "restored_count": restored,
            "skipped": skipped,
        }));
    }

    println!("Restored backup: {}", manifest.id);
    println!("Entries restored: {restored}");
    if !skipped.is_empty() {
        println!("Entries skipped: {}", skipped.join(", "));
    }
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
                "duplicate backup entry '{}'", entry.name
            )));
        }
        let (source, dest, is_dir) =
            restore_paths_for_entry(ms_root, config_path, backup_dir, &entry.name)
                .ok_or_else(|| MsError::ValidationFailed(format!(
                    "unknown backup entry '{}'", entry.name
                )))?;
        if entry.is_dir != is_dir {
            return Err(MsError::ValidationFailed(format!(
                "backup entry '{}' has incorrect type", entry.name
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
                "backup entry '{}' has an unsafe file type", entry.name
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
        total_bytes = total_bytes.checked_add(actual_bytes).ok_or_else(|| {
            MsError::ValidationFailed("backup payload size overflow".to_string())
        })?;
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
                "backup contains symlink: {}", entry.path().display()
            )));
        }
        let bytes = if metadata.is_dir() {
            checked_tree_bytes(&entry.path())?
        } else if metadata.is_file() {
            metadata.len()
        } else {
            return Err(MsError::ValidationFailed(format!(
                "backup contains unsupported file type: {}", entry.path().display()
            )));
        };
        total = total.checked_add(bytes).ok_or_else(|| {
            MsError::ValidationFailed("backup payload size overflow".to_string())
        })?;
    }
    Ok(total)
}

fn backup_root(ctx: &AppContext) -> PathBuf {
    ctx.ms_root.join("backups")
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
        _ => None,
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
    let mut dirs = std::fs::read_dir(root)
        .map_err(|err| MsError::Config(format!("read {}: {err}", root.display())))?
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.path().is_dir())
        .collect::<Vec<_>>();
    dirs.sort_by_key(std::fs::DirEntry::file_name);
    let latest = dirs
        .pop()
        .ok_or_else(|| MsError::NotFound("no backups found".to_string()))?;
    Ok(latest.file_name().to_string_lossy().to_string())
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
    });
    Ok(())
}

fn copy_file(src: &Path, dst: &Path) -> Result<u64> {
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
    let copied = match std::fs::copy(src, dst) {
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

    let source_permissions = std::fs::metadata(src)
        .map_err(|err| MsError::Config(format!("stat {}: {err}", src.display())))?
        .permissions();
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
                "refusing to copy symlink: {}", src_path.display()
            )));
        }
        if metadata.is_dir() {
            total += copy_dir_recursive(&src_path, &dst_path)?;
        } else if metadata.is_file() {
            total += copy_file(&src_path, &dst_path)?;
        } else {
            return Err(MsError::ValidationFailed(format!(
                "refusing to copy unsupported file type: {}", src_path.display()
            )));
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_manifest(root: &Path, id: &str) -> BackupManifest {
        let dir = root.join("backups").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ms.db"), b"snapshot").unwrap();
        BackupManifest {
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
        });
        assert!(prepare_restore_plan(&manifest, id, &dir, root, &config).is_err());
        manifest.entries.pop();
        symlink(dir.join("ms.db"), root.join("ms.db")).unwrap();
        assert!(prepare_restore_plan(&manifest, id, &dir, root, &config).is_err());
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
    fn latest_backup_id_picks_last_sorted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("20240101010101")).unwrap();
        std::fs::create_dir_all(dir.path().join("20240202020202")).unwrap();

        let latest = latest_backup_id(dir.path()).unwrap();
        assert_eq!(latest, "20240202020202");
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
