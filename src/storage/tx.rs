//! Two-Phase Commit (2PC) for dual persistence to `SQLite` and Git.
//!
//! All writes that touch both stores are wrapped in a lightweight transaction
//! protocol to prevent split-brain states where one store is updated but the
//! other fails.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::core::assets::AssetSnapshot;
use crate::core::recovery::atomic_write;
use crate::core::{SkillLayer, SkillSlicer, SkillSpec, spec_lens::compile_markdown};
use crate::error::{MsError, Result};

use super::git::GitArchive;
use super::sqlite::Database;

// =============================================================================
// FSYNC HELPER
// =============================================================================

/// Write content to a file and fsync to ensure data is persisted to disk.
/// This is critical for crash safety in 2PC - without fsync, data could be
/// lost if the system crashes before the OS flushes buffers.
fn write_and_sync(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = File::create(path)?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

// =============================================================================
// TRANSACTION RECORD
// =============================================================================

/// Transaction phase in the 2PC protocol
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TxPhase {
    /// Intent recorded, changes not yet staged
    Prepare,
    /// `SQLite` write pending, Git not yet committed
    Pending,
    /// Git committed, `SQLite` not yet marked complete
    Committed,
    /// Transaction completed successfully
    Complete,
}

impl std::fmt::Display for TxPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Prepare => write!(f, "prepare"),
            Self::Pending => write!(f, "pending"),
            Self::Committed => write!(f, "committed"),
            Self::Complete => write!(f, "complete"),
        }
    }
}

/// Record of an in-flight transaction
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxRecord {
    /// Unique transaction ID
    pub id: String,
    /// Entity type (e.g., "skill")
    pub entity_type: String,
    /// Entity ID being modified
    pub entity_id: String,
    /// Current phase
    pub phase: TxPhase,
    /// JSON-serialized payload
    pub payload_json: String,
    /// When transaction was created
    pub created_at: DateTime<Utc>,
}

impl TxRecord {
    /// Create a new transaction record in prepare phase
    pub fn prepare<T: Serialize>(entity_type: &str, entity_id: &str, payload: &T) -> Result<Self> {
        let payload_json = serde_json::to_string(payload)
            .map_err(|e| MsError::TransactionFailed(format!("serialize payload: {e}")))?;

        Ok(Self {
            id: Uuid::new_v4().to_string(),
            entity_type: entity_type.to_string(),
            entity_id: entity_id.to_string(),
            phase: TxPhase::Prepare,
            payload_json,
            created_at: Utc::now(),
        })
    }
}

// =============================================================================
// GLOBAL FILE LOCK
// =============================================================================

/// Advisory file lock for coordinating dual-persistence writes
pub struct GlobalLock {
    lock_file: File,
    lock_path: PathBuf,
}

/// Whether an I/O error means "the lock is held by someone else" (contention)
/// rather than a real failure.
///
/// `try_lock_exclusive` reports contention as `EWOULDBLOCK`/`EAGAIN` on Unix
/// (mapped to `ErrorKind::WouldBlock`) but as `ERROR_LOCK_VIOLATION` (os error
/// 33, which maps to `ErrorKind::Uncategorized`) on Windows, so a bare
/// `WouldBlock` check misclassifies Windows contention as a hard error (#150).
/// fs2 exposes the platform's canonical contention error for exactly this.
fn is_lock_contended(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::WouldBlock
        || err.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

impl GlobalLock {
    const LOCK_FILENAME: &'static str = "ms.lock";

    /// Sidecar file carrying the advisory holder info as JSON.
    ///
    /// Holder info is ALSO written through the locked `ms.lock` handle (legacy
    /// location), but readers prefer this sidecar: on Windows the exclusive
    /// `LockFileEx` range lock on `ms.lock` is mandatory, so *other* handles
    /// cannot read the lock file while it is held — which is precisely when
    /// `status()` is most interesting. The sidecar is never locked, so holder
    /// info stays readable on every platform (#150).
    const HOLDER_FILENAME: &'static str = "ms.lock.holder";

    fn holder_path(ms_root: &Path) -> PathBuf {
        ms_root.join(Self::HOLDER_FILENAME)
    }

    /// Acquire exclusive lock (blocking)
    pub fn acquire(ms_root: &Path) -> Result<Self> {
        let lock_path = ms_root.join(Self::LOCK_FILENAME);
        fs::create_dir_all(ms_root)?;

        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| MsError::TransactionFailed(format!("open lock file: {e}")))?;

        // Use fs2's cross-platform exclusive lock (blocking)
        lock_file
            .lock_exclusive()
            .map_err(|e| MsError::TransactionFailed(format!("acquire exclusive lock: {e}")))?;

        // Write lock holder info through the locked file handle
        Self::write_holder_info(&lock_file, ms_root)?;

        debug!("Acquired global lock at {:?}", lock_path);
        Ok(Self {
            lock_file,
            lock_path,
        })
    }

    /// Try to acquire lock without blocking
    pub fn try_acquire(ms_root: &Path) -> Result<Option<Self>> {
        let lock_path = ms_root.join(Self::LOCK_FILENAME);
        fs::create_dir_all(ms_root)?;

        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| MsError::TransactionFailed(format!("open lock file: {e}")))?;

        // Use fs2's cross-platform try_lock (non-blocking)
        match lock_file.try_lock_exclusive() {
            Ok(()) => {
                // Lock acquired
            }
            Err(e) if is_lock_contended(&e) => {
                debug!("Lock held by another process");
                return Ok(None);
            }
            Err(e) => {
                return Err(MsError::TransactionFailed(format!("try acquire lock: {e}")));
            }
        }

        // Write lock holder info through the locked file handle
        Self::write_holder_info(&lock_file, ms_root)?;

        debug!("Acquired global lock (non-blocking) at {:?}", lock_path);
        Ok(Some(Self {
            lock_file,
            lock_path,
        }))
    }

    /// Acquire with timeout (polling)
    pub fn acquire_timeout(ms_root: &Path, timeout: Duration) -> Result<Option<Self>> {
        let start = std::time::Instant::now();
        let poll_interval = Duration::from_millis(50);

        while start.elapsed() < timeout {
            if let Some(lock) = Self::try_acquire(ms_root)? {
                return Ok(Some(lock));
            }
            std::thread::sleep(poll_interval);
        }

        warn!("Timeout waiting for lock after {:?}", start.elapsed());
        Ok(None)
    }

    /// Check lock status without acquiring.
    ///
    /// **Note**: This returns cached holder info from the lock file, which may
    /// be stale. The actual OS-level flock is authoritative - use `is_locked()`
    /// for a definitive check of whether the lock is currently held.
    pub fn status(ms_root: &Path) -> Result<Option<LockHolder>> {
        let lock_path = ms_root.join(Self::LOCK_FILENAME);
        if !lock_path.exists() {
            return Ok(None);
        }

        // Prefer the unlocked sidecar: on Windows the mandatory range lock on
        // ms.lock makes the legacy in-file holder info unreadable while the
        // lock is held. An absent/empty/unreadable sidecar falls back to the
        // legacy location so pre-sidecar holders are still reported.
        let content = match fs::read_to_string(Self::holder_path(ms_root)) {
            Ok(sidecar) if !sidecar.is_empty() => sidecar,
            _ => {
                let legacy = fs::read_to_string(&lock_path)?;
                if legacy.is_empty() {
                    return Ok(None);
                }
                legacy
            }
        };

        let holder: LockHolder = serde_json::from_str(&content)
            .map_err(|e| MsError::TransactionFailed(format!("parse lock holder: {e}")))?;

        // Cheap fast path: check if the recorded process is still alive using
        // /proc on Linux. A dead holder means the lock is stale.
        #[cfg(target_os = "linux")]
        {
            let proc_path = format!("/proc/{}", holder.pid);
            if !std::path::Path::new(&proc_path).exists() {
                // Process no longer exists - lock is stale
                return Ok(None);
            }
        }

        // Cross-platform authoritative check: the holder info in the file is
        // only advisory. On platforms without a /proc liveness probe (macOS,
        // Windows) - and even on Linux when a PID has been recycled - the
        // recorded holder can outlive the actual OS-level flock. If nobody
        // holds the flock right now, the recorded holder is stale and the
        // lock is effectively free.
        if !Self::is_locked(ms_root)? {
            return Ok(None);
        }

        Ok(Some(holder))
    }

    /// Check if the lock is currently held (authoritative check).
    ///
    /// Returns true if another process holds the lock, false if it's available.
    /// This performs an actual flock check rather than reading cached info.
    pub fn is_locked(ms_root: &Path) -> Result<bool> {
        let lock_path = ms_root.join(Self::LOCK_FILENAME);
        if !lock_path.exists() {
            return Ok(false);
        }

        let lock_file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
            Ok(f) => f,
            Err(_) => return Ok(false),
        };

        // Try to acquire lock non-blocking
        match lock_file.try_lock_exclusive() {
            Ok(()) => {
                // We got the lock - it wasn't held. Release it.
                lock_file.unlock().ok();
                Ok(false)
            }
            Err(e) if is_lock_contended(&e) => {
                // Lock is held by another process
                Ok(true)
            }
            Err(_) => {
                // Some other error - assume not locked
                Ok(false)
            }
        }
    }

    /// Break a stale lock.
    ///
    /// # Safety
    ///
    /// This method safely handles stale locks by acquiring the lock first, then
    /// archiving the stale content and truncating the file. It does NOT delete
    /// the lock file, which prevents split-brain race conditions where waiting
    /// processes might acquire a lock on a deleted inode while new processes
    /// create a fresh file.
    pub fn break_lock(ms_root: &Path) -> Result<bool> {
        let lock_path = ms_root.join(Self::LOCK_FILENAME);
        if !lock_path.exists() {
            return Ok(false);
        }

        // Try to acquire the lock to ensure we are the exclusive owner.
        // If this succeeds, it means no other process currently holds the lock.
        // Note: Waiters blocked on `lock()` already have an open FD to this inode.
        // By keeping the file and just truncating it, we ensure they serialize correctly
        // instead of ending up with a lock on a deleted file.
        if let Some(mut lock) = Self::try_acquire(ms_root)? {
            // We successfully acquired the lock.
            // 1. Read stale content for audit
            let mut content = String::new();
            use std::io::{Read, Seek, SeekFrom};
            lock.lock_file
                .seek(SeekFrom::Start(0))
                .map_err(|e| MsError::TransactionFailed(format!("seek lock file: {e}")))?;
            lock.lock_file
                .read_to_string(&mut content)
                .map_err(|e| MsError::TransactionFailed(format!("read lock file: {e}")))?;

            // The sidecar may carry holder info the legacy location lacks
            // (it is the preferred write target since #150's Windows fix).
            if content.is_empty()
                && let Ok(sidecar) = fs::read_to_string(Self::holder_path(ms_root))
            {
                content = sidecar;
            }

            // 2. Tombstone the content if not empty
            if !content.is_empty() {
                let tombstones = ms_root.join("tombstones").join("locks");
                fs::create_dir_all(&tombstones)?;
                let now = chrono::Utc::now();
                let stamp = format!(
                    "{}{:09}",
                    now.format("%Y%m%dT%H%M%S"),
                    now.timestamp_subsec_nanos()
                );
                let dest = tombstones.join(format!("ms.lock_{stamp}.json"));
                fs::write(&dest, &content)?;

                // Parse holder for logging
                if let Ok(holder) = serde_json::from_str::<LockHolder>(&content) {
                    warn!(
                        "Breaking stale lock (holder PID {} since {} appears dead)",
                        holder.pid, holder.acquired_at
                    );
                }
            }

            // 3. Truncate the file (and holder sidecar) to clear them
            lock.lock_file
                .set_len(0)
                .map_err(|e| MsError::TransactionFailed(format!("truncate lock file: {e}")))?;
            let _ = fs::write(Self::holder_path(ms_root), b"");

            info!("Stale lock file cleared (truncated)");
            Ok(true)
        } else {
            warn!(
                "Refusing to break lock - it is currently held by another process. \
                 Wait for the holder to release it or terminate the holder process."
            );
            Ok(false)
        }
    }

    /// Write lock holder info through the given (locked) file handle, and
    /// mirror it to the unlocked sidecar so other processes can read it even
    /// on Windows, where the exclusive lock blocks reads of `ms.lock` itself.
    /// Both writes happen while holding the flock, so they cannot race a
    /// competing holder.
    fn write_holder_info(file: &File, ms_root: &Path) -> Result<()> {
        use std::io::{Seek, SeekFrom, Write};

        let holder = LockHolder {
            pid: std::process::id(),
            acquired_at: Utc::now(),
            hostname: hostname::get()
                .ok()
                .and_then(|h| h.into_string().ok())
                .unwrap_or_else(|| "unknown".to_string()),
        };
        let holder_json = serde_json::to_string(&holder)
            .map_err(|e| MsError::TransactionFailed(format!("serialize holder: {e}")))?;

        // Write through the locked handle (truncate and write)
        let mut file_ref = file;
        file_ref
            .set_len(0)
            .map_err(|e| MsError::TransactionFailed(format!("truncate lock file: {e}")))?;
        file_ref
            .seek(SeekFrom::Start(0))
            .map_err(|e| MsError::TransactionFailed(format!("seek lock file: {e}")))?;
        file_ref
            .write_all(holder_json.as_bytes())
            .map_err(|e| MsError::TransactionFailed(format!("write lock holder: {e}")))?;

        fs::write(Self::holder_path(ms_root), holder_json.as_bytes())
            .map_err(|e| MsError::TransactionFailed(format!("write lock holder sidecar: {e}")))?;

        Ok(())
    }
}

impl Drop for GlobalLock {
    fn drop(&mut self) {
        // Clear the advisory holder info while we still hold the flock so
        // `status()` never reports a stale holder after a clean release.
        // (Waiters keep their own FD to this inode and rewrite holder info
        // after acquiring, so truncation here cannot lose their data.)
        if let Err(e) = self.lock_file.set_len(0) {
            debug!("Failed to clear lock holder info: {}", e);
        }
        // Clear the sidecar too (truncate, never delete: waiters may be about
        // to rewrite it, and a missing file vs empty file is not meaningful).
        if let Some(dir) = self.lock_path.parent()
            && let Err(e) = fs::write(dir.join(Self::HOLDER_FILENAME), b"")
        {
            debug!("Failed to clear lock holder sidecar: {}", e);
        }
        // fs2's unlock is safe and cross-platform
        if let Err(e) = self.lock_file.unlock() {
            // Use debug level in drop - can't use error! without triggering additional allocations
            debug!("Failed to release lock: {}", e);
        }
        debug!("Released global lock");
    }
}

/// Information about the current lock holder
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockHolder {
    /// Process ID holding the lock
    pub pid: u32,
    /// When the lock was acquired
    pub acquired_at: DateTime<Utc>,
    /// Hostname of the lock holder
    pub hostname: String,
}

// =============================================================================
// TRANSACTION MANAGER
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BatchSkillEntry {
    skill: SkillSpec,
    layer: SkillLayer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evidence: Option<crate::core::SkillEvidenceIndex>,
    /// Captured bytes, never source paths. None preserves a legacy/existing snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assets: Option<AssetSnapshot>,
    /// Preserve preexisting indexing metadata if a package update never commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<super::sqlite::SkillRecord>,
    /// Distinguish a database-only preimage from a canonical skill deleted later.
    /// None identifies older journals that did not capture this distinction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_was_canonical: Option<bool>,
}

/// A merge publishes its complete packages and replacement metadata together.
/// Exact alias preimages prevent recovery from overwriting a later edit.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SkillMergePayload {
    entries: Vec<BatchSkillEntry>,
    primary: String,
    secondary: String,
    reason: String,
    aliases: Vec<MergeAlias>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MergeAliasState {
    skill_id: String,
    alias_type: String,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MergeAlias {
    alias: String,
    before: Option<MergeAliasState>,
    after: MergeAliasState,
}

impl SkillMergePayload {
    fn finalize(&self, db: &Database) -> Result<()> {
        let primary = db.get_skill(&self.primary)?.ok_or_else(|| {
            MsError::TransactionFailed("merge target disappeared before finalization".into())
        })?;
        if primary.is_deprecated || db.resolve_alias(&self.primary)?.is_some() {
            return Err(MsError::TransactionFailed(
                "merge target was deprecated or redirected; preserved merge journal".into(),
            ));
        }
        let secondary = db.get_skill(&self.secondary)?.ok_or_else(|| {
            MsError::TransactionFailed("merge source disappeared before finalization".into())
        })?;
        let previous = self
            .entries
            .iter()
            .find(|entry| entry.skill.metadata.id == self.secondary)
            .and_then(|entry| entry.previous.as_ref())
            .ok_or_else(|| MsError::TransactionFailed("merge source preimage is missing".into()))?;
        let original = secondary.is_deprecated == previous.is_deprecated
            && secondary.deprecation_reason == previous.deprecation_reason;
        let already_applied = secondary.is_deprecated
            && secondary.deprecation_reason.as_deref() == Some(self.reason.as_str());
        if !original && !already_applied {
            return Err(MsError::TransactionFailed(
                "merge source deprecation changed; preserved merge journal".into(),
            ));
        }
        let aliases = db.list_aliases(None)?;
        for change in &self.aliases {
            let actual = aliases
                .iter()
                .find(|alias| alias.alias == change.alias)
                .map(|alias| MergeAliasState {
                    skill_id: alias.skill_id.clone(),
                    alias_type: alias.alias_type.clone(),
                    created_at: alias.created_at.clone(),
                });
            if actual != change.before && actual.as_ref() != Some(&change.after) {
                return Err(MsError::TransactionFailed(format!(
                    "alias '{}' changed during merge; preserved merge journal",
                    change.alias
                )));
            }
        }
        db.update_skill_deprecation(&self.secondary, true, Some(&self.reason))?;
        for change in &self.aliases {
            db.upsert_alias(
                &change.alias,
                &change.after.skill_id,
                &change.after.alias_type,
                &change.after.created_at,
            )?;
        }
        Ok(())
    }
}

/// Two-Phase Commit transaction manager for dual persistence
pub struct TxManager {
    db: Arc<Database>,
    git: Arc<GitArchive>,
    tx_dir: PathBuf,
    ms_root: PathBuf,
}

impl TxManager {
    /// Create a new transaction manager
    pub fn new(db: Arc<Database>, git: Arc<GitArchive>, ms_root: PathBuf) -> Result<Self> {
        let tx_dir = ms_root.join("tx");
        fs::create_dir_all(&tx_dir)?;

        Ok(Self {
            db,
            git,
            tx_dir,
            ms_root,
        })
    }

    /// Inspect filesystem intents before opening writable stores. A transaction
    /// whose SQLite insert preceded its intent file is also covered by the
    /// search-refresh marker written before either operation.
    pub fn has_pending_records(ms_root: &Path) -> Result<bool> {
        let directory = ms_root.join("tx");
        match fs::symlink_metadata(&directory) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
            Ok(metadata) if !metadata.is_dir() => {
                return Err(MsError::TransactionFailed(
                    "transaction journal path is not a regular directory".to_string(),
                ));
            }
            Ok(_) => {}
        }
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if entry.path().extension().and_then(|part| part.to_str()) == Some("json") {
                if !entry.file_type()?.is_file() {
                    return Err(MsError::TransactionFailed(
                        "transaction journal is not a regular file".to_string(),
                    ));
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Read durable search work without opening SQLite or taking a writer lock.
    /// A wildcard requests a complete rebuild, including removal of stale IDs.
    pub fn pending_search_updates(ms_root: &Path) -> Result<Vec<String>> {
        let path = ms_root.join("search-refresh.json");
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
            Ok(metadata) if !metadata.is_file() => {
                return Err(MsError::TransactionFailed(
                    "search refresh journal is not a regular file".to_string(),
                ));
            }
            Ok(_) => {}
        }
        let ids: Vec<String> = serde_json::from_slice(&fs::read(&path)?).map_err(|error| {
            MsError::TransactionFailed(format!("invalid search refresh journal: {error}"))
        })?;
        let mut pending = BTreeSet::new();
        for id in ids {
            validate_search_update_id(&id)?;
            pending.insert(id);
        }
        Ok(pending.into_iter().collect())
    }

    /// Record derived search work before making either authoritative store
    /// visible. Callers must hold the global writer lock.
    pub fn mark_search_pending(ms_root: &Path, ids: &[String]) -> Result<()> {
        for id in ids {
            validate_search_update_id(id)?;
        }
        let mut pending: BTreeSet<_> = Self::pending_search_updates(ms_root)?.into_iter().collect();
        let before = pending.len();
        pending.extend(ids.iter().cloned());
        if pending.len() != before {
            atomic_write(
                &ms_root.join("search-refresh.json"),
                &serde_json::to_vec(&pending)?,
            )?;
        }
        Ok(())
    }

    /// Acknowledge only IDs captured by a successfully committed search refresh.
    /// Partial refreshes cannot clear a wildcard. Keep the empty journal so its
    /// replacement inode also notifies already-running readers of completion.
    /// Callers must hold the global writer lock through refresh and acknowledgement.
    pub fn acknowledge_search_updates(ms_root: &Path, ids: &[String]) -> Result<()> {
        for id in ids {
            validate_search_update_id(id)?;
        }
        let mut pending: BTreeSet<_> = Self::pending_search_updates(ms_root)?.into_iter().collect();
        let before = pending.len();
        for id in ids {
            pending.remove(id);
        }
        if pending.len() != before {
            atomic_write(
                &ms_root.join("search-refresh.json"),
                &serde_json::to_vec(&pending)?,
            )?;
        }
        Ok(())
    }

    /// Write a skill with 2PC guarantees (without global lock)
    pub fn write_skill(&self, skill: &SkillSpec) -> Result<()> {
        self.write_skill_with_layer(skill, SkillLayer::Project)
    }

    /// Write a skill with 2PC guarantees and an explicit layer
    pub fn write_skill_with_layer(&self, skill: &SkillSpec, layer: SkillLayer) -> Result<()> {
        self.write_skill_packages(&[(skill, layer, None, None)])
    }

    /// Write a skill with global lock coordination
    pub fn write_skill_locked(&self, skill: &SkillSpec) -> Result<()> {
        let _lock = GlobalLock::acquire_timeout(&self.ms_root, Duration::from_secs(30))?
            .ok_or_else(|| {
                MsError::TransactionFailed("timeout waiting for global lock".to_string())
            })?;

        self.write_skill_with_layer(skill, SkillLayer::Project)
    }

    /// Batch write skills with a single lock acquisition
    pub fn write_skills_batch(&self, skills: &[SkillSpec]) -> Result<()> {
        self.write_skills_batch_with_layer(skills, SkillLayer::Project)
    }

    /// Batch write skills at an explicit `SkillLayer` with a single lock acquisition.
    pub fn write_skills_batch_with_layer(
        &self,
        skills: &[SkillSpec],
        layer: SkillLayer,
    ) -> Result<()> {
        if skills.is_empty() {
            return Ok(());
        }

        let _lock = GlobalLock::acquire(&self.ms_root)?;
        let items: Vec<(&SkillSpec, SkillLayer)> = skills.iter().map(|s| (s, layer)).collect();
        self.write_skills_batch_with_layers(&items)
    }

    /// Batch write multiple skills with explicit layers under a single 2PC
    /// transaction journal, one SQLite pending transaction, one Git commit,
    /// and one SQLite finalize transaction (issue #249).
    ///
    /// Caller must already hold `GlobalLock` when coordinating concurrent writers.
    pub fn write_skills_batch_with_layers(
        &self,
        skills: &[(&SkillSpec, SkillLayer)],
    ) -> Result<()> {
        let items: Vec<_> = skills
            .iter()
            .map(|(spec, layer)| (*spec, *layer, None))
            .collect();
        self.write_skills_batch_with_evidence(&items)
    }

    /// Publish specs and optional provenance through the same recoverable journal.
    /// Caller must already hold the global lock when coordinating concurrent writers.
    pub fn write_skills_batch_with_evidence(
        &self,
        skills: &[(
            &SkillSpec,
            SkillLayer,
            Option<&crate::core::SkillEvidenceIndex>,
        )],
    ) -> Result<()> {
        let packages: Vec<_> = skills
            .iter()
            .map(|(spec, layer, evidence)| (*spec, *layer, *evidence, None))
            .collect();
        self.write_skill_packages(&packages)
    }

    /// Journal and commit complete packages, including captured companion bytes.
    /// None preserves existing companions; Some(empty) explicitly retires them.
    /// Caller must hold the global lock when coordinating concurrent writers.
    pub fn write_skill_packages(
        &self,
        skills: &[(
            &SkillSpec,
            SkillLayer,
            Option<&crate::core::SkillEvidenceIndex>,
            Option<&AssetSnapshot>,
        )],
    ) -> Result<()> {
        self.write_skill_packages_with_message(skills, None, || Ok(()))
    }

    pub(crate) fn write_skill_packages_with_message(
        &self,
        skills: &[(
            &SkillSpec,
            SkillLayer,
            Option<&crate::core::SkillEvidenceIndex>,
            Option<&AssetSnapshot>,
        )],
        message: Option<&str>,
        prepare_source: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if skills.is_empty() {
            return Ok(());
        }
        for (_, _, _, snapshot) in skills {
            if let Some(snapshot) = snapshot {
                snapshot.validate()?;
            }
        }

        // Reconcile older attempts before capturing the exact record that this
        // publication must restore if its Git commit does not complete.
        self.recover()?;
        // Prepare this release only after settling previous publications.
        prepare_source()?;
        let entries: Vec<BatchSkillEntry> = skills
            .iter()
            .map(|(spec, layer, evidence, assets)| {
                Ok(BatchSkillEntry {
                    skill: (*spec).clone(),
                    layer: *layer,
                    evidence: evidence.cloned(),
                    assets: assets.cloned(),
                    previous: self.db.get_skill(&spec.metadata.id)?,
                    previous_was_canonical: Some(self.git.skill_committed(&spec.metadata.id)?),
                })
            })
            .collect::<Result<_>>()?;
        let tx = TxRecord::prepare("skill_batch", &format!("batch:{}", entries.len()), &entries)?;
        debug!(
            "Starting batch 2PC transaction {} for {} skills",
            tx.id,
            entries.len()
        );

        // Phase 1: Prepare - write single batch intent journal
        self.write_tx_record(&tx)?;

        // Phase 2: Pending - write all skills to SQLite in one transaction
        let tx = self.db_write_pending_batch(&tx, &entries)?;

        // Phase 3: Commit - write all skills to Git in one commit
        let tx = self.git_commit_batch(&tx, &entries, message)?;

        // Phase 4: Complete - finalize all skills in SQLite in one transaction
        let tx = self.db_mark_committed_batch(&tx, &entries)?;

        // Cleanup
        self.cleanup_tx(&tx)?;

        info!(
            "Batch 2PC transaction {} completed for {} skills",
            tx.id,
            entries.len()
        );
        Ok(())
    }

    /// Publish a lossless merge and atomically redirect the retired skill's aliases.
    /// Both packages are pinned in the journal; callers must hold the global lock.
    pub fn merge_skill_packages(
        &self,
        primary: (
            &SkillSpec,
            SkillLayer,
            &crate::core::SkillEvidenceIndex,
            &AssetSnapshot,
        ),
        secondary: (
            &SkillSpec,
            SkillLayer,
            &crate::core::SkillEvidenceIndex,
            &AssetSnapshot,
        ),
        reason: &str,
    ) -> Result<()> {
        let primary_id = &primary.0.metadata.id;
        let secondary_id = &secondary.0.metadata.id;
        if primary_id == secondary_id {
            return Err(MsError::ValidationFailed(
                "cannot merge a skill into itself".into(),
            ));
        }
        primary.3.validate()?;
        secondary.3.validate()?;
        self.recover()?;
        if self.db.resolve_alias(primary_id)?.is_some() {
            return Err(MsError::ValidationFailed(
                "merge target must not itself be an alias".into(),
            ));
        }
        let mut entries = Vec::new();
        for (spec, layer, evidence, assets) in [primary, secondary] {
            let previous = self
                .db
                .get_skill(&spec.metadata.id)?
                .ok_or_else(|| MsError::SkillNotFound(spec.metadata.id.clone()))?;
            if previous.is_deprecated {
                return Err(MsError::ValidationFailed(format!(
                    "skill '{}' is already deprecated; choose an active merge source and target",
                    spec.metadata.id
                )));
            }
            entries.push(BatchSkillEntry {
                skill: spec.clone(),
                layer,
                evidence: Some(evidence.clone()),
                assets: Some(assets.clone()),
                previous: Some(previous),
                previous_was_canonical: Some(self.git.skill_committed(&spec.metadata.id)?),
            });
        }
        let stored_aliases = self.db.list_aliases(None)?;
        let mut aliases = Vec::new();
        for alias in &stored_aliases {
            if alias.alias == *secondary_id && alias.skill_id != *primary_id {
                return Err(MsError::ValidationFailed(format!(
                    "merge source '{}' already redirects to '{}'",
                    secondary_id, alias.skill_id
                )));
            }
            if alias.skill_id == *secondary_id || alias.alias == *secondary_id {
                let before = MergeAliasState {
                    skill_id: alias.skill_id.clone(),
                    alias_type: alias.alias_type.clone(),
                    created_at: alias.created_at.clone(),
                };
                let mut after = before.clone();
                after.skill_id = primary_id.clone();
                if alias.alias == *secondary_id {
                    after.alias_type = "deprecated".into();
                }
                aliases.push(MergeAlias {
                    alias: alias.alias.clone(),
                    before: Some(before),
                    after,
                });
            }
        }
        if !aliases.iter().any(|alias| alias.alias == *secondary_id) {
            aliases.push(MergeAlias {
                alias: secondary_id.clone(),
                before: None,
                after: MergeAliasState {
                    skill_id: primary_id.clone(),
                    alias_type: "deprecated".into(),
                    created_at: Utc::now().to_rfc3339(),
                },
            });
        }
        let payload = SkillMergePayload {
            entries,
            primary: primary_id.clone(),
            secondary: secondary_id.clone(),
            reason: reason.to_string(),
            aliases,
        };
        let tx = TxRecord::prepare("skill_merge", primary_id, &payload)?;
        self.write_tx_record(&tx)?;
        let tx = self.db_write_pending_batch(&tx, &payload.entries)?;
        let tx = self.git_commit_batch(&tx, &payload.entries, None)?;
        let tx = self.db_mark_committed_batch(&tx, &payload.entries)?;
        self.cleanup_tx(&tx)
    }

    /// Delete a skill with 2PC guarantees (acquiring the global lock).
    pub fn delete_skill_locked(&self, skill_id: &str) -> Result<()> {
        let _lock = GlobalLock::acquire_timeout(&self.ms_root, Duration::from_secs(30))?
            .ok_or_else(|| {
                MsError::TransactionFailed("timeout waiting for global lock".to_string())
            })?;
        self.delete_skill_unlocked(skill_id)
    }

    /// Delete a skill with 2PC guarantees when the caller already holds `GlobalLock`.
    pub fn delete_skill_unlocked(&self, skill_id: &str) -> Result<()> {
        // A later deletion must not leave an older pending update behind to
        // restore its preimage after the deletion has committed.
        self.recover()?;
        // Create delete transaction record
        let tx = TxRecord {
            id: Uuid::new_v4().to_string(),
            entity_type: "delete_skill".to_string(),
            entity_id: skill_id.to_string(),
            phase: TxPhase::Prepare,
            payload_json: "{}".to_string(), // No payload needed for delete
            created_at: Utc::now(),
        };
        debug!(
            "Starting 2PC delete transaction {} for skill {}",
            tx.id, skill_id
        );

        // Phase 1: Prepare - write intent
        self.write_tx_record(&tx)?;

        // Record a tombstone copy in <ms_root>/tombstones before Git deletion
        let skill_dir = self.git.root().join("skills/by-id").join(skill_id);
        if skill_dir.exists() {
            let rel_path = skill_dir
                .strip_prefix(&self.ms_root)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| format!("archive/skills/by-id/{skill_id}"));
            super::tombstone::TombstoneManager::new(&self.ms_root)
                .record_copy(
                    &skill_dir,
                    Some(&rel_path),
                    Some("delete_skill"),
                    Some("tx"),
                )
                .map_err(|err| {
                    MsError::TransactionFailed(format!(
                        "skill {skill_id} was not deleted, because no tombstone could be \
                         written: {err}"
                    ))
                })?;
        }

        // Phase 2: Commit - delete from Git (creates commit)
        self.git.delete_skill(skill_id)?;
        let mut tx = tx;
        tx.phase = TxPhase::Committed;
        self.db.update_tx_phase(&tx.id, TxPhase::Committed)?;
        let tx_path = self.tx_dir.join(format!("{}.json", tx.id));
        let tx_json = serde_json::to_string_pretty(&tx)
            .map_err(|e| MsError::TransactionFailed(format!("serialize tx: {e}")))?;
        write_and_sync(&tx_path, &tx_json)?;

        // Phase 3: Complete - delete from SQLite
        let res_cache = crate::core::ResolutionCache::new();
        if res_cache.load_from_db(self.db.conn()).is_ok() {
            let _ = res_cache.invalidate_from_db(self.db.conn(), skill_id);
        }
        let _ = self.db.delete_skill_evidence(skill_id);
        self.db.delete_skill(skill_id)?;
        tx.phase = TxPhase::Complete;
        self.db.update_tx_phase(&tx.id, TxPhase::Complete)?;

        // Cleanup
        self.cleanup_tx(&tx)?;

        info!(
            "2PC delete transaction {} completed for skill {}",
            tx.id, skill_id
        );
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Internal transaction phases
    // -------------------------------------------------------------------------

    /// Write transaction record to `tx_log` and filesystem
    fn write_tx_record(&self, tx: &TxRecord) -> Result<()> {
        debug!("Phase: prepare (tx={})", tx.id);

        // Keep derived search work durable even when the process stops after
        // SQLite accepts the intent but before its filesystem journal exists.
        let ids: Vec<String> = match tx.entity_type.as_str() {
            "skill_batch" => {
                let entries: Vec<BatchSkillEntry> = serde_json::from_str(&tx.payload_json)?;
                entries
                    .into_iter()
                    .map(|entry| entry.skill.metadata.id)
                    .collect()
            }
            "skill_merge" => {
                let merge: SkillMergePayload = serde_json::from_str(&tx.payload_json)?;
                merge
                    .entries
                    .into_iter()
                    .map(|entry| entry.skill.metadata.id)
                    .collect()
            }
            "skill" | "delete_skill" => vec![tx.entity_id.clone()],
            other => {
                return Err(MsError::TransactionFailed(format!(
                    "unsupported transaction entity: {other}"
                )));
            }
        };
        if ids.iter().any(|id| id == "*") {
            return Err(MsError::ValidationFailed(
                "a skill ID cannot be the search refresh wildcard".to_string(),
            ));
        }
        Self::mark_search_pending(&self.ms_root, &ids)?;

        // Write to SQLite tx_log
        self.db.insert_tx_record(tx)?;

        // Write to filesystem for crash recovery (with fsync for durability)
        let tx_path = self.tx_dir.join(format!("{}.json", tx.id));
        let tx_json = serde_json::to_string_pretty(tx)
            .map_err(|e| MsError::TransactionFailed(format!("serialize tx: {e}")))?;
        write_and_sync(&tx_path, &tx_json)?;

        Ok(())
    }

    /// Mark `SQLite` record as committed with final values
    fn db_mark_committed(&self, tx: &TxRecord) -> Result<TxRecord> {
        use sha2::{Digest, Sha256};

        debug!("Phase: complete (tx={})", tx.id);

        let skill: SkillSpec = serde_json::from_str(&tx.payload_json)
            .map_err(|e| MsError::TransactionFailed(format!("deserialize skill: {e}")))?;

        // Update skill with final values
        let git_path = self
            .git
            .root()
            .join("skills/by-id")
            .join(&skill.metadata.id);
        let git_path_str = git_path.to_string_lossy();
        let content_hash = compute_content_hash(&skill)?;

        // Compile skill to markdown for FTS-searchable body
        let body = compile_markdown(&skill);

        self.db
            .finalize_skill_commit(&skill.metadata.id, &git_path_str, &content_hash, &body)?;

        // Invalidate any cached resolved specs that depend on this skill
        let res_cache = crate::core::ResolutionCache::new();
        if res_cache.load_from_db(self.db.conn()).is_ok() {
            let _ = res_cache.invalidate_from_db(self.db.conn(), &skill.metadata.id);
        }

        // Pre-sliced content blocks go to the runtime skillpack file below, not to SQLite.
        // A search process reads every table that references `skills` in full, so a copy
        // of every skill's slices in `skill_slices` cost each `ms search` about 100 ms on a
        // 2,000-skill index. `ms show` counts slices from the pack file instead.
        let slice_index = SkillSlicer::slice(&skill);

        let slices_json = serde_json::to_string(&slice_index)
            .map_err(|e| MsError::TransactionFailed(format!("serialize slices: {e}")))?;
        let slices_hash = hex::encode(Sha256::digest(slices_json.as_bytes()));
        let predicates: Vec<_> = slice_index
            .slices
            .iter()
            .map(|s| s.condition.as_ref())
            .collect();
        let predicate_json = serde_json::to_string(&predicates).unwrap_or_default();
        let predicate_index_hash = hex::encode(Sha256::digest(predicate_json.as_bytes()));
        let embedding_hash = hex::encode(Sha256::digest(body.as_bytes()));

        let packs_dir = self.ms_root.join("packs");
        let pack_error = |err: std::io::Error| {
            MsError::TransactionFailed(format!("write pack for {}: {err}", skill.metadata.id))
        };
        fs::create_dir_all(&packs_dir).map_err(pack_error)?;
        let pack_file = packs_dir.join(format!("{}.pack.json", skill.metadata.id));
        let skill_pack = crate::core::skill::SkillPack {
            skill_id: skill.metadata.id.clone(),
            pack_path: pack_file,
            spec_hash: content_hash.clone(),
            slices_hash,
            embedding_hash,
        };
        let pack_payload = serde_json::json!({
            "skill_id": skill_pack.skill_id,
            "spec_hash": skill_pack.spec_hash,
            "slices_hash": skill_pack.slices_hash,
            "embedding_hash": skill_pack.embedding_hash,
            "predicate_index_hash": predicate_index_hash,
            "slices": slice_index,
        });
        let pack_str = serde_json::to_string_pretty(&pack_payload)
            .map_err(|e| MsError::TransactionFailed(format!("serialize pack: {e}")))?;
        fs::write(&skill_pack.pack_path, pack_str).map_err(pack_error)?;
        self.db.upsert_skill_pack(
            &skill_pack.skill_id,
            &skill_pack.pack_path.to_string_lossy(),
            &skill_pack.spec_hash,
            &skill_pack.slices_hash,
            &skill_pack.embedding_hash,
            &predicate_index_hash,
        )?;

        // Sync provenance evidence from Git archive into SQLite skill_evidence table
        let evidence_path = git_path.join("evidence.json");
        if let Ok(raw_ev) = fs::read_to_string(&evidence_path) {
            if let Ok(ev_index) = serde_json::from_str::<crate::core::SkillEvidenceIndex>(&raw_ev) {
                for (rule_id, refs) in &ev_index.rules {
                    let _ = self.db.upsert_evidence(
                        &skill.metadata.id,
                        rule_id,
                        refs,
                        &ev_index.coverage,
                    );
                }
            }
        }

        // Update phase
        let mut tx = tx.clone();
        tx.phase = TxPhase::Complete;
        self.db.update_tx_phase(&tx.id, TxPhase::Complete)?;

        Ok(tx)
    }

    fn db_write_pending_batch(
        &self,
        tx: &TxRecord,
        entries: &[BatchSkillEntry],
    ) -> Result<TxRecord> {
        debug!(
            "Phase: pending batch (tx={}, count={})",
            tx.id,
            entries.len()
        );

        let mut tx = tx.clone();
        tx.phase = TxPhase::Pending;

        self.db.with_transaction(|db| {
            for entry in entries {
                let token_count = SkillSlicer::estimate_total_tokens(&entry.skill) as i64;
                db.upsert_skill_pending(&entry.skill, entry.layer, token_count)?;
            }
            db.update_tx_phase(&tx.id, TxPhase::Pending)?;
            Ok(())
        })?;

        let tx_path = self.tx_dir.join(format!("{}.json", tx.id));
        let tx_json = serde_json::to_string_pretty(&tx)
            .map_err(|e| MsError::TransactionFailed(format!("serialize tx: {e}")))?;
        write_and_sync(&tx_path, &tx_json)?;

        Ok(tx)
    }

    fn git_commit_batch(
        &self,
        tx: &TxRecord,
        entries: &[BatchSkillEntry],
        message: Option<&str>,
    ) -> Result<TxRecord> {
        debug!(
            "Phase: committed batch (tx={}, count={})",
            tx.id,
            entries.len()
        );

        let items: Vec<_> = entries
            .iter()
            .map(|entry| (&entry.skill, entry.evidence.as_ref(), entry.assets.as_ref()))
            .collect();
        self.git
            .write_skill_packages_with_message(&items, message)?;

        let mut tx = tx.clone();
        tx.phase = TxPhase::Committed;
        self.db.update_tx_phase(&tx.id, TxPhase::Committed)?;

        let tx_path = self.tx_dir.join(format!("{}.json", tx.id));
        let tx_json = serde_json::to_string_pretty(&tx)
            .map_err(|e| MsError::TransactionFailed(format!("serialize tx: {e}")))?;
        write_and_sync(&tx_path, &tx_json)?;

        Ok(tx)
    }

    fn db_mark_committed_batch(
        &self,
        tx: &TxRecord,
        entries: &[BatchSkillEntry],
    ) -> Result<TxRecord> {
        use sha2::{Digest, Sha256};

        let merge = (tx.entity_type == "skill_merge")
            .then(|| serde_json::from_str::<SkillMergePayload>(&tx.payload_json))
            .transpose()?;

        debug!(
            "Phase: complete batch (tx={}, count={})",
            tx.id,
            entries.len()
        );

        let packs_dir = self.ms_root.join("packs");
        fs::create_dir_all(&packs_dir)
            .map_err(|err| MsError::TransactionFailed(format!("create packs dir: {err}")))?;

        struct FinalizedItem {
            skill_id: String,
            git_path_str: String,
            content_hash: String,
            body: String,
            pack_path_str: String,
            slices_hash: String,
            embedding_hash: String,
            predicate_index_hash: String,
            evidence: Option<crate::core::SkillEvidenceIndex>,
            assets: Option<crate::core::skill::SkillAssets>,
        }

        let mut prepared = Vec::with_capacity(entries.len());
        for entry in entries {
            let skill = &entry.skill;
            let committed_assets = self.git.read_committed_assets(&skill.metadata.id)?;
            if entry
                .assets
                .as_ref()
                .is_some_and(|expected| committed_assets.as_ref() != Some(expected))
            {
                return Err(MsError::TransactionFailed(format!(
                    "committed companions do not match the journal for {}",
                    skill.metadata.id
                )));
            }
            let assets = committed_assets.as_ref().map(AssetSnapshot::metadata);
            let git_path = self
                .git
                .root()
                .join("skills/by-id")
                .join(&skill.metadata.id);
            let git_path_str = git_path.to_string_lossy().to_string();
            let content_hash = compute_content_hash(skill)?;
            let body = compile_markdown(skill);
            let slice_index = SkillSlicer::slice(skill);

            let slices_json = serde_json::to_string(&slice_index)
                .map_err(|e| MsError::TransactionFailed(format!("serialize slices: {e}")))?;
            let slices_hash = hex::encode(Sha256::digest(slices_json.as_bytes()));
            let predicates: Vec<_> = slice_index
                .slices
                .iter()
                .map(|s| s.condition.as_ref())
                .collect();
            let predicate_json = serde_json::to_string(&predicates).unwrap_or_default();
            let predicate_index_hash = hex::encode(Sha256::digest(predicate_json.as_bytes()));
            let embedding_hash = hex::encode(Sha256::digest(body.as_bytes()));

            let pack_file = packs_dir.join(format!("{}.pack.json", skill.metadata.id));
            let pack_payload = serde_json::json!({
                "skill_id": skill.metadata.id,
                "spec_hash": content_hash,
                "slices_hash": slices_hash,
                "embedding_hash": embedding_hash,
                "predicate_index_hash": predicate_index_hash,
                "slices": slice_index,
            });
            let pack_str = serde_json::to_string_pretty(&pack_payload)
                .map_err(|e| MsError::TransactionFailed(format!("serialize pack: {e}")))?;
            fs::write(&pack_file, pack_str).map_err(|err| {
                MsError::TransactionFailed(format!("write pack for {}: {err}", skill.metadata.id))
            })?;

            let evidence = Some(
                self.git
                    .read_committed_evidence(&skill.metadata.id)?
                    .ok_or_else(|| {
                        MsError::TransactionFailed(format!(
                            "missing committed evidence for {}",
                            skill.metadata.id
                        ))
                    })?,
            );

            prepared.push(FinalizedItem {
                skill_id: skill.metadata.id.clone(),
                git_path_str,
                content_hash,
                body,
                pack_path_str: pack_file.to_string_lossy().to_string(),
                slices_hash,
                embedding_hash,
                predicate_index_hash,
                evidence,
                assets,
            });
        }

        let mut tx = tx.clone();
        tx.phase = TxPhase::Complete;

        let res_cache = crate::core::ResolutionCache::new();
        let res_cache_loaded = res_cache.load_from_db(self.db.conn()).is_ok();

        self.db.with_transaction(|db| {
            for item in &prepared {
                db.finalize_skill_commit(
                    &item.skill_id,
                    &item.git_path_str,
                    &item.content_hash,
                    &item.body,
                )?;
                if res_cache_loaded {
                    let _ = res_cache.invalidate_from_db(db.conn(), &item.skill_id);
                }
                db.upsert_skill_pack(
                    &item.skill_id,
                    &item.pack_path_str,
                    &item.content_hash,
                    &item.slices_hash,
                    &item.embedding_hash,
                    &item.predicate_index_hash,
                )?;
                if let Some(ref assets) = item.assets {
                    db.update_skill_assets(&item.skill_id, assets)?;
                }
                if let Some(ref ev_index) = item.evidence {
                    db.delete_skill_evidence(&item.skill_id)?;
                    for (rule_id, refs) in &ev_index.rules {
                        db.upsert_evidence(&item.skill_id, rule_id, refs, &ev_index.coverage)?;
                    }
                }
            }
            if let Some(merge) = &merge {
                merge.finalize(db)?;
            }
            db.update_tx_phase(&tx.id, TxPhase::Complete)?;
            Ok(())
        })?;

        Ok(tx)
    }

    /// Clean up completed transaction
    fn cleanup_tx(&self, tx: &TxRecord) -> Result<()> {
        debug!("Cleanup tx={}", tx.id);

        // Remove from tx_log table
        self.db.delete_tx_record(&tx.id)?;

        // Tombstone tx file instead of deleting
        let tx_path = self.tx_dir.join(format!("{}.json", tx.id));
        let _ = tombstone_file(&self.ms_root, &tx_path, "tx");

        Ok(())
    }

    // -------------------------------------------------------------------------
    // Recovery
    // -------------------------------------------------------------------------

    /// Recover from incomplete transactions on startup
    pub fn recover(&self) -> Result<RecoveryReport> {
        info!("Starting transaction recovery");
        let mut report = RecoveryReport::default();

        // A corrupt derived-state journal must not be replaced by a new intent.
        // Repair canonical directories before deciding which SQLite phase won.
        drop(Self::pending_search_updates(&self.ms_root)?);
        if GitArchive::has_pending_publications(self.git.root())? {
            Self::mark_search_pending(&self.ms_root, &["*".to_string()])?;
        }
        let canonical_publications = self.git.recover_publications()?;

        // Find incomplete transactions in tx_log. Recovery can also invalidate
        // dependent skills, so its search pass always reconciles the registry.
        let txs = self.db.list_incomplete_transactions()?;
        if !txs.is_empty() {
            Self::mark_search_pending(&self.ms_root, &["*".to_string()])?;
        }

        for tx in txs {
            // Handle delete_skill transactions differently from write transactions
            if tx.entity_type == "delete_skill" {
                self.recover_delete_tx(&tx, &mut report)?;
            } else if matches!(tx.entity_type.as_str(), "skill_batch" | "skill_merge") {
                self.recover_batch_write_tx(&tx, &mut report)?;
            } else {
                self.recover_write_tx(&tx, &mut report)?;
            }
        }

        // Also check tx_dir for orphaned tx files
        if self.tx_dir.exists() {
            for entry in fs::read_dir(&self.tx_dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) == Some("json") {
                    let tx_json = fs::read_to_string(&path)?;
                    let tx: TxRecord = match serde_json::from_str(&tx_json) {
                        Ok(tx) => tx,
                        Err(e) => {
                            warn!("Invalid tx file {:?}: {}", path, e);
                            tombstone_file(&self.ms_root, &path, "tx")?;
                            report.orphaned_files += 1;
                            continue;
                        }
                    };

                    // SQLite may have reached Complete before cleanup began,
                    // while the filesystem journal still says Committed.
                    // Such rows are absent from list_incomplete_transactions.
                    if self.db.tx_completed(&tx.id)? {
                        Self::mark_search_pending(&self.ms_root, &["*".to_string()])?;
                        self.cleanup_tx(&tx)?;
                        report.completed += 1;
                    } else if !self.db.tx_exists(&tx.id)? {
                        warn!("Orphaned tx file: {}", tx.id);
                        tombstone_file(&self.ms_root, &path, "tx")?;
                        report.orphaned_files += 1;
                    }
                }
            }
        }

        crate::storage::release_source::recover(&self.ms_root, &self.db, &self.git)?;
        if report.had_work() || canonical_publications > 0 {
            info!(
                "Recovery complete: {} rolled back, {} completed, {} orphaned files cleaned, {} canonical publications recovered",
                report.rolled_back, report.completed, report.orphaned_files, canonical_publications
            );
        } else {
            debug!("Recovery complete: no incomplete transactions found");
        }

        Ok(report)
    }

    /// Recover a batch write transaction (`entity_type` = "skill_batch")
    fn recover_batch_write_tx(&self, tx: &TxRecord, report: &mut RecoveryReport) -> Result<()> {
        let entries: Vec<BatchSkillEntry> = if tx.entity_type == "skill_merge" {
            serde_json::from_str::<SkillMergePayload>(&tx.payload_json)?.entries
        } else {
            serde_json::from_str(&tx.payload_json)
                .map_err(|e| MsError::TransactionFailed(format!("deserialize batch tx: {e}")))?
        };
        match tx.phase {
            TxPhase::Prepare => {
                info!("Rolling back prepare-only batch tx: {}", tx.id);
                self.db.delete_tx_record(&tx.id)?;
                let tx_path = self.tx_dir.join(format!("{}.json", tx.id));
                let _ = tombstone_file(&self.ms_root, &tx_path, "tx");
                report.rolled_back += 1;
            }
            TxPhase::Pending => {
                let mut all_committed = !entries.is_empty();
                for entry in &entries {
                    if !self.git.skill_package_committed(
                        &entry.skill,
                        entry.evidence.as_ref(),
                        entry.assets.as_ref(),
                    )? {
                        all_committed = false;
                        break;
                    }
                }
                if all_committed {
                    info!(
                        "Completing pending batch tx with committed Git data: {}",
                        tx.id
                    );
                    let tx = self.db_mark_committed_batch(tx, &entries)?;
                    self.cleanup_tx(&tx)?;
                    report.completed += 1;
                } else {
                    info!("Rolling back pending batch tx (not committed): {}", tx.id);
                    self.restore_pending_batch(tx, &entries)?;
                    let tx_path = self.tx_dir.join(format!("{}.json", tx.id));
                    let _ = tombstone_file(&self.ms_root, &tx_path, "tx");
                    report.rolled_back += 1;
                }
            }
            TxPhase::Committed => {
                for entry in &entries {
                    if !self.git.skill_package_committed(
                        &entry.skill,
                        entry.evidence.as_ref(),
                        entry.assets.as_ref(),
                    )? {
                        return Err(MsError::TransactionFailed(format!(
                            "committed batch {} no longer matches Git for {}; preserved the transaction",
                            tx.id, entry.skill.metadata.id
                        )));
                    }
                }
                info!("Completing committed batch tx: {}", tx.id);
                let tx = self.db_mark_committed_batch(tx, &entries)?;
                self.cleanup_tx(&tx)?;
                report.completed += 1;
            }
            TxPhase::Complete => {
                warn!("Found complete batch tx in incomplete list: {}", tx.id);
                self.cleanup_tx(tx)?;
            }
        }
        Ok(())
    }

    /// Restore a failed package update from HEAD without leaving pending metadata
    /// over the last committed body. Later committed updates take precedence over
    /// the journal's old record, so recovery cannot roll back successful retries.
    fn restore_pending_batch(&self, tx: &TxRecord, entries: &[BatchSkillEntry]) -> Result<()> {
        let mut restored = Vec::with_capacity(entries.len());
        for entry in entries {
            let id = &entry.skill.metadata.id;
            if entry
                .previous
                .as_ref()
                .is_some_and(|record| record.id != *id)
            {
                return Err(MsError::TransactionFailed(format!(
                    "previous record identity does not match rollback target {id}"
                )));
            }
            let Some(committed) = self.git.read_committed_skill(id)? else {
                let Some(mut current) = self.db.get_skill(id)? else {
                    // A pending upsert leaves a row behind. If both stores
                    // lack the skill, a later deletion already won; replaying
                    // an older journal must never recreate its captured row.
                    continue;
                };
                if entry.previous_was_canonical == Some(true)
                    || (entry.previous_was_canonical.is_none()
                        && (entry.previous.is_some() || current.source_path != "pending"))
                {
                    return Err(MsError::TransactionFailed(format!(
                        "rollback of {id} has no committed Git skill and cannot prove its current row is database-only; preserved the record and journal"
                    )));
                }
                if !Self::matches_pending_record(entry, &current)? {
                    // A later database-only integration can replace this row
                    // without publishing Git content. It also takes priority
                    // over the abandoned attempt's preimage.
                    continue;
                }
                if let Some(previous) = &entry.previous {
                    // Undo only columns changed by upsert_skill_pending. Keep
                    // independent quality/deprecation changes made meanwhile.
                    current.name.clone_from(&previous.name);
                    current.description.clone_from(&previous.description);
                    current.version.clone_from(&previous.version);
                    current.author.clone_from(&previous.author);
                    current.source_layer.clone_from(&previous.source_layer);
                    current.metadata_json.clone_from(&previous.metadata_json);
                    current.token_count = previous.token_count;
                    current.modified_at.clone_from(&previous.modified_at);
                    restored.push((id.clone(), Some(current)));
                } else {
                    // Newly inserted attempts carry the pending source marker;
                    // the guarded deletion below cannot remove a finalized row.
                    restored.push((id.clone(), None));
                }
                continue;
            };
            if committed.metadata.id != *id {
                return Err(MsError::TransactionFailed(format!(
                    "committed skill identity does not match rollback target {id}"
                )));
            }
            crate::core::validation::validate(&committed)?;
            let committed_assets_json = self
                .git
                .read_committed_assets(id)?
                .map(|assets| serde_json::to_string(&assets.metadata()))
                .transpose()?;
            let previous = match &entry.previous {
                Some(record)
                    if committed_hash_matches(&committed, &record.content_hash)?
                        && committed_assets_json
                            .as_ref()
                            .is_none_or(|assets| *assets == record.assets_json) =>
                {
                    Some(record.clone())
                }
                _ => None,
            };
            let mut record = self
                .db
                .get_skill(id)?
                .or_else(|| previous.clone())
                .ok_or_else(|| {
                    MsError::TransactionFailed(format!(
                        "missing indexed record during rollback of {id}"
                    ))
                })?;
            // Pending writes own source_layer, but not independent quality,
            // deprecation, remote, or indexing metadata. Preserve those from
            // the current row when restoring the committed instruction body.
            if let Some(previous) = previous {
                record.source_layer = previous.source_layer;
            }
            record.name = committed.metadata.name.clone();
            record.description = committed.metadata.description.clone();
            record.version = Some(committed.metadata.version.clone());
            record.author = committed.metadata.author.clone();
            record.source_path = self
                .git
                .skill_path(id)
                .ok_or_else(|| MsError::ValidationFailed("invalid rollback skill ID".to_string()))?
                .to_string_lossy()
                .into_owned();
            record.content_hash = compute_content_hash(&committed)?;
            record.body = compile_markdown(&committed);
            record.metadata_json = serde_json::to_string(&committed.metadata)?;
            record.token_count = SkillSlicer::estimate_total_tokens(&committed) as i64;
            if let Some(assets_json) = committed_assets_json {
                record.assets_json = assets_json;
            }
            restored.push((id.clone(), Some(record)));
        }
        self.db.with_transaction(|db| {
            for (id, record) in &restored {
                if let Some(record) = record {
                    db.upsert_skill(record)?;
                } else {
                    db.delete_pending_skill(id)?;
                }
            }
            db.delete_tx_record(&tx.id)?;
            Ok(())
        })
    }

    /// Identify the metadata and unchanged base columns written by this attempt
    /// before rolling back a database-only integration without a Git revision.
    fn matches_pending_record(
        entry: &BatchSkillEntry,
        record: &super::sqlite::SkillRecord,
    ) -> Result<bool> {
        let metadata = &entry.skill.metadata;
        let metadata_matches = record.name == metadata.name
            && record.description == metadata.description
            && record.version.as_deref() == Some(metadata.version.as_str())
            && record.author == metadata.author
            && (entry.previous_was_canonical.is_none()
                || record.source_layer == entry.layer.as_str())
            && record.metadata_json == serde_json::to_string(metadata)?
            && record.token_count == SkillSlicer::estimate_total_tokens(&entry.skill) as i64;
        let base_matches = match &entry.previous {
            Some(previous) => {
                record.source_path == previous.source_path
                    && record.content_hash == previous.content_hash
                    && record.body == previous.body
                    && record.assets_json == previous.assets_json
            }
            None => record.source_path == "pending" && record.content_hash == "pending",
        };
        Ok(metadata_matches && base_matches)
    }

    /// Recover a write transaction (`entity_type` = "skill")
    fn recover_write_tx(&self, tx: &TxRecord, report: &mut RecoveryReport) -> Result<()> {
        match tx.phase {
            TxPhase::Prepare => {
                // Transaction never started - roll back
                info!("Rolling back prepare-only tx: {}", tx.id);
                self.rollback_tx(tx)?;
                report.rolled_back += 1;
            }
            TxPhase::Pending => {
                // SQLite written but phase still pending - need to check Git state.
                // We must check if the COMMIT actually happened.
                // Checking self.git.skill_exists() only checks the filesystem, which
                // might have files even if commit failed.
                let skill: SkillSpec = serde_json::from_str(&tx.payload_json)?;
                if self.git.skill_payload_committed(&skill, None)? {
                    info!("Completing pending tx with committed Git data: {}", tx.id);
                    let tx = self.db_mark_committed(tx)?;
                    self.cleanup_tx(&tx)?;
                    report.completed += 1;
                } else {
                    info!("Rolling back pending tx (not committed): {}", tx.id);
                    self.rollback_tx(tx)?;
                    report.rolled_back += 1;
                }
            }
            TxPhase::Committed => {
                let skill: SkillSpec = serde_json::from_str(&tx.payload_json)?;
                if !self.git.skill_payload_committed(&skill, None)? {
                    return Err(MsError::TransactionFailed(format!(
                        "committed transaction {} no longer matches Git; preserved the transaction",
                        tx.id
                    )));
                }
                info!("Completing committed tx: {}", tx.id);
                let tx = self.db_mark_committed(tx)?;
                self.cleanup_tx(&tx)?;
                report.completed += 1;
            }
            TxPhase::Complete => {
                // Should not be in incomplete list, but cleanup if found
                warn!("Found complete tx in incomplete list: {}", tx.id);
                self.cleanup_tx(tx)?;
            }
        }
        Ok(())
    }

    /// Recover a delete transaction from committed Git membership. Moving the
    /// working directory into tombstones alone does not commit a deletion.
    fn recover_delete_tx(&self, tx: &TxRecord, report: &mut RecoveryReport) -> Result<()> {
        if tx.phase == TxPhase::Complete {
            self.cleanup_tx(tx)?;
            return Ok(());
        }

        if self.git.skill_committed(&tx.entity_id)? {
            if tx.phase == TxPhase::Committed {
                return Err(MsError::TransactionFailed(format!(
                    "delete transaction {} no longer matches Git for {}; preserved the skill and journal",
                    tx.id, tx.entity_id
                )));
            }
            if !self.git.skill_exists(&tx.entity_id) {
                // Older delete intents did not record their directory-rename
                // destination. Guessing one could discard later local edits.
                return Err(MsError::TransactionFailed(format!(
                    "delete transaction {} moved {} before its Git commit; preserved SQLite and the journal. Restore the original canonical directory from {} before retrying recovery",
                    tx.id,
                    tx.entity_id,
                    self.git.root().join("tombstones").display()
                )));
            }
            info!("Rolling back uncommitted delete tx: {}", tx.id);
            self.cleanup_tx(tx)?;
            report.rolled_back += 1;
            return Ok(());
        }

        info!("Completing committed deletion: {}", tx.id);
        // A database error must keep the intent retryable; clearing it would
        // strand a stale searchable record after a durable Git deletion.
        self.db.delete_skill(&tx.entity_id)?;
        self.cleanup_tx(tx)?;
        report.completed += 1;
        Ok(())
    }

    /// Roll back a transaction
    fn rollback_tx(&self, tx: &TxRecord) -> Result<()> {
        debug!("Rolling back tx={}", tx.id);

        // Older single-skill journals did not capture the previous row and
        // could stop between changing its metadata and recording Pending.
        // Rebuild the committed record for both Prepare and Pending instead of
        // leaving new metadata attached to an older canonical payload.
        let skill: SkillSpec = serde_json::from_str(&tx.payload_json)?;
        if skill.metadata.id != tx.entity_id {
            return Err(MsError::TransactionFailed(
                "transaction payload does not match its rollback target".to_string(),
            ));
        }
        self.restore_pending_batch(
            tx,
            &[BatchSkillEntry {
                skill,
                layer: SkillLayer::Project,
                evidence: None,
                assets: None,
                previous: None,
                previous_was_canonical: None,
            }],
        )?;

        // Tombstone tx file instead of deleting
        let tx_path = self.tx_dir.join(format!("{}.json", tx.id));
        let _ = tombstone_file(&self.ms_root, &tx_path, "tx");

        Ok(())
    }
}

/// Report of recovery actions taken
#[derive(Debug, Default)]
pub struct RecoveryReport {
    /// Number of transactions rolled back
    pub rolled_back: usize,
    /// Number of transactions completed
    pub completed: usize,
    /// Number of orphaned tx files cleaned
    pub orphaned_files: usize,
}

impl RecoveryReport {
    /// Check if any recovery actions were needed
    #[must_use]
    pub const fn had_work(&self) -> bool {
        self.rolled_back > 0 || self.completed > 0 || self.orphaned_files > 0
    }
}

// =============================================================================
// HELPERS
// =============================================================================

fn validate_search_update_id(id: &str) -> Result<()> {
    if id != "*"
        && (id.is_empty()
            || id == "."
            || id.contains("..")
            || !id.chars().all(|character| {
                character.is_alphanumeric() || matches!(character, '-' | '_' | '.')
            }))
    {
        return Err(MsError::ValidationFailed(format!(
            "invalid skill ID in search refresh journal: {id:?}"
        )));
    }
    Ok(())
}

/// Hash the complete canonical representation, including block classifications.
/// Versioning distinguishes this identity from older markdown-normalized hashes.
pub(crate) fn compute_content_hash(skill: &SkillSpec) -> Result<String> {
    let json = serde_json::to_string(skill)
        .map_err(|e| MsError::TransactionFailed(format!("serialize skill for hash: {e}")))?;
    use sha2::{Digest, Sha256};
    Ok(format!(
        "v2:{}",
        hex::encode(Sha256::digest(json.as_bytes()))
    ))
}

/// Legacy hashes are accepted only when verifying an already committed archive.
pub(crate) fn committed_hash_matches(skill: &SkillSpec, stored: &str) -> Result<bool> {
    if stored.starts_with("v2:") {
        return Ok(compute_content_hash(skill)? == stored);
    }
    use sha2::{Digest, Sha256};

    let mut normalized = skill.clone();
    for section in &mut normalized.sections {
        for block in &mut section.blocks {
            block.block_type = if block.content.trim_start().starts_with("```") {
                crate::core::BlockType::Code
            } else {
                crate::core::BlockType::Text
            };
        }
    }

    let json = serde_json::to_string(&normalized)
        .map_err(|e| MsError::TransactionFailed(format!("serialize skill for hash: {e}")))?;

    let mut hasher = Sha256::new();
    hasher.update(json.as_bytes());
    let result = hasher.finalize();

    Ok(hex::encode(result) == stored)
}

fn tombstone_file(ms_root: &Path, path: &Path, bucket: &str) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let tombstones = ms_root.join("tombstones").join(bucket);
    fs::create_dir_all(&tombstones)?;
    let name = path
        .file_name()
        .ok_or_else(|| MsError::ValidationFailed("invalid file name".to_string()))?;
    let now = chrono::Utc::now();
    let stamp = format!(
        "{}{:09}",
        now.format("%Y%m%dT%H%M%S"),
        now.timestamp_subsec_nanos()
    );
    let dest = tombstones.join(format!("{}_{}", name.to_string_lossy(), stamp));
    fs::rename(path, &dest)?;
    Ok(())
}

// =============================================================================
// TESTS
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{SkillMetadata, SkillSection};
    use tempfile::tempdir;

    fn sample_skill(id: &str) -> SkillSpec {
        SkillSpec {
            format_version: SkillSpec::FORMAT_VERSION.to_string(),
            metadata: SkillMetadata {
                id: id.to_string(),
                name: format!("Test Skill {}", id),
                version: "1.0.0".to_string(),
                description: "A test skill".to_string(),
                ..Default::default()
            },
            sections: vec![SkillSection {
                id: "intro".to_string(),
                title: "Introduction".to_string(),
                blocks: vec![],
            }],
            ..Default::default()
        }
    }

    fn captured_assets(source: &Path, content: &str) -> AssetSnapshot {
        fs::create_dir_all(source.join("scripts/nested")).unwrap();
        fs::write(source.join("SKILL.md"), "# Source\n").unwrap();
        fs::write(source.join("scripts/nested/check.sh"), content).unwrap();
        crate::core::assets::discover(&source.join("SKILL.md")).unwrap()
    }

    fn merge_recovery_payload(
        manager: &TxManager,
        primary: &SkillSpec,
        secondary: &SkillSpec,
    ) -> SkillMergePayload {
        SkillMergePayload {
            entries: [primary, secondary]
                .into_iter()
                .map(|skill| BatchSkillEntry {
                    skill: skill.clone(),
                    layer: SkillLayer::Project,
                    evidence: Some(crate::core::SkillEvidenceIndex::default()),
                    assets: Some(AssetSnapshot::default()),
                    previous: manager.db.get_skill(&skill.metadata.id).unwrap(),
                    previous_was_canonical: Some(true),
                })
                .collect(),
            primary: primary.metadata.id.clone(),
            secondary: secondary.metadata.id.clone(),
            reason: "merged into primary".into(),
            aliases: vec![MergeAlias {
                alias: secondary.metadata.id.clone(),
                before: None,
                after: MergeAliasState {
                    skill_id: primary.metadata.id.clone(),
                    alias_type: "deprecated".into(),
                    created_at: "2026-01-01T00:00:00Z".into(),
                },
            }],
        }
    }

    #[test]
    fn merge_publishes_assets_evidence_deprecation_and_existing_aliases_together() {
        use crate::core::{BlockType, EvidenceLevel, EvidenceRef, SkillBlock, SkillEvidenceIndex};
        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let mut primary = sample_skill("merge-primary");
        let secondary = sample_skill("merge-secondary");
        manager.write_skill(&primary).unwrap();
        manager.write_skill(&secondary).unwrap();
        db.upsert_alias(
            "shortcut",
            &secondary.metadata.id,
            "dedup_alias",
            "2026-01-01",
        )
        .unwrap();
        let empty_evidence = SkillEvidenceIndex::default();
        let empty_assets = AssetSnapshot::default();
        assert!(
            manager
                .merge_skill_packages(
                    (
                        &primary,
                        SkillLayer::Project,
                        &empty_evidence,
                        &empty_assets
                    ),
                    (
                        &primary,
                        SkillLayer::Project,
                        &empty_evidence,
                        &empty_assets
                    ),
                    "invalid self merge",
                )
                .is_err()
        );
        assert!(db.resolve_alias(&primary.metadata.id).unwrap().is_none());
        primary.sections[0].blocks.push(SkillBlock {
            id: "retained-rule".into(),
            block_type: BlockType::Rule,
            content: "Retain the merged package.".into(),
        });
        let assets = captured_assets(&dir.path().join("source"), "#!/bin/sh\necho retained\n");
        let mut evidence = SkillEvidenceIndex::default();
        evidence.rules.insert(
            "retained-rule".into(),
            vec![EvidenceRef {
                session_id: "merge-session".into(),
                message_range: (1, 2),
                snippet_hash: "pointer".into(),
                source_hash: None,
                excerpt: None,
                level: EvidenceLevel::Pointer,
                confidence: 0.9,
            }],
        );
        evidence.coverage.total_rules = 1;
        evidence.coverage.rules_with_evidence = 1;
        evidence.coverage.avg_confidence = 0.9;
        manager
            .merge_skill_packages(
                (&primary, SkillLayer::Project, &evidence, &assets),
                (
                    &secondary,
                    SkillLayer::Project,
                    &empty_evidence,
                    &empty_assets,
                ),
                "merged into primary",
            )
            .unwrap();
        assert!(
            git.skill_package_committed(&primary, Some(&evidence), Some(&assets))
                .unwrap()
        );
        assert!(
            git.skill_package_committed(&secondary, Some(&empty_evidence), Some(&empty_assets))
                .unwrap()
        );
        assert_eq!(
            db.get_evidence(&primary.metadata.id).unwrap().rules["retained-rule"][0].session_id,
            "merge-session"
        );
        let retired = db.get_skill(&secondary.metadata.id).unwrap().unwrap();
        assert!(retired.is_deprecated);
        assert_eq!(
            retired.deprecation_reason.as_deref(),
            Some("merged into primary")
        );
        for alias in [secondary.metadata.id.as_str(), "shortcut"] {
            assert_eq!(
                db.resolve_alias(alias).unwrap().unwrap().canonical_id,
                primary.metadata.id
            );
        }
        assert!(db.list_incomplete_transactions().unwrap().is_empty());
        assert!(!TxManager::has_pending_records(dir.path()).unwrap());
        assert!(!manager.recover().unwrap().had_work());
    }

    #[test]
    fn interrupted_merge_recovers_only_after_both_packages_commit() {
        for commit_git in [false, true] {
            let dir = tempdir().unwrap();
            let original = sample_skill("merge-recovery-primary");
            let secondary = sample_skill("merge-recovery-secondary");
            let mut merged = original.clone();
            merged.metadata.description = "Merged canonical content".into();
            {
                let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
                let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
                let manager = TxManager::new(db.clone(), git, dir.path().to_path_buf()).unwrap();
                manager.write_skill(&original).unwrap();
                manager.write_skill(&secondary).unwrap();
                let payload = merge_recovery_payload(&manager, &merged, &secondary);
                let tx = TxRecord::prepare("skill_merge", &merged.metadata.id, &payload).unwrap();
                manager.write_tx_record(&tx).unwrap();
                let pending = manager
                    .db_write_pending_batch(&tx, &payload.entries)
                    .unwrap();
                if commit_git {
                    manager
                        .git_commit_batch(&pending, &payload.entries, None)
                        .unwrap();
                }
                assert!(
                    !db.get_skill(&secondary.metadata.id)
                        .unwrap()
                        .unwrap()
                        .is_deprecated
                );
                assert!(db.resolve_alias(&secondary.metadata.id).unwrap().is_none());
            }
            let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
            let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
            let manager =
                TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
            let report = manager.recover().unwrap();
            let retired = db.get_skill(&secondary.metadata.id).unwrap().unwrap();
            if commit_git {
                assert_eq!(report.completed, 1);
                assert!(retired.is_deprecated);
                assert_eq!(
                    retired.deprecation_reason.as_deref(),
                    Some("merged into primary")
                );
                assert_eq!(
                    db.resolve_alias(&secondary.metadata.id)
                        .unwrap()
                        .unwrap()
                        .canonical_id,
                    merged.metadata.id
                );
                assert_eq!(
                    git.read_committed_skill(&merged.metadata.id)
                        .unwrap()
                        .unwrap()
                        .metadata
                        .description,
                    merged.metadata.description
                );
            } else {
                assert_eq!(report.rolled_back, 1);
                assert!(!retired.is_deprecated);
                assert!(db.resolve_alias(&secondary.metadata.id).unwrap().is_none());
                assert_eq!(
                    git.read_committed_skill(&original.metadata.id)
                        .unwrap()
                        .unwrap()
                        .metadata
                        .description,
                    original.metadata.description
                );
                assert_eq!(
                    db.get_skill(&original.metadata.id)
                        .unwrap()
                        .unwrap()
                        .description,
                    original.metadata.description
                );
            }
            assert!(db.list_incomplete_transactions().unwrap().is_empty());
            assert!(!TxManager::has_pending_records(dir.path()).unwrap());
            assert!(!manager.recover().unwrap().had_work());
        }
    }

    #[test]
    fn merge_recovery_preserves_later_alias_edits_and_retains_its_journal() {
        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let mut primary = sample_skill("merge-alias-primary");
        let secondary = sample_skill("merge-alias-secondary");
        let unrelated = sample_skill("merge-alias-unrelated");
        for skill in [&primary, &secondary, &unrelated] {
            manager.write_skill(skill).unwrap();
        }
        primary.metadata.description = "Committed merged version".into();
        let mut payload = merge_recovery_payload(&manager, &primary, &secondary);
        db.upsert_alias(
            "existing-shortcut",
            &secondary.metadata.id,
            "dedup_alias",
            "before",
        )
        .unwrap();
        payload.aliases.push(MergeAlias {
            alias: "existing-shortcut".into(),
            before: Some(MergeAliasState {
                skill_id: secondary.metadata.id.clone(),
                alias_type: "dedup_alias".into(),
                created_at: "before".into(),
            }),
            after: MergeAliasState {
                skill_id: primary.metadata.id.clone(),
                alias_type: "dedup_alias".into(),
                created_at: "before".into(),
            },
        });
        let tx = TxRecord::prepare("skill_merge", &primary.metadata.id, &payload).unwrap();
        manager.write_tx_record(&tx).unwrap();
        let pending = manager
            .db_write_pending_batch(&tx, &payload.entries)
            .unwrap();
        manager
            .git_commit_batch(&pending, &payload.entries, None)
            .unwrap();
        db.upsert_alias(
            "existing-shortcut",
            &unrelated.metadata.id,
            "manual",
            "later",
        )
        .unwrap();
        for _ in 0..2 {
            let error = manager.recover().unwrap_err().to_string();
            assert!(
                error.contains("existing-shortcut") && error.contains("changed"),
                "{error}"
            );
            assert_eq!(
                db.resolve_alias("existing-shortcut")
                    .unwrap()
                    .unwrap()
                    .canonical_id,
                unrelated.metadata.id
            );
            assert!(db.resolve_alias(&secondary.metadata.id).unwrap().is_none());
            assert!(
                !db.get_skill(&secondary.metadata.id)
                    .unwrap()
                    .unwrap()
                    .is_deprecated
            );
            assert!(db.tx_exists(&tx.id).unwrap());
            assert!(TxManager::has_pending_records(dir.path()).unwrap());
            assert_eq!(
                git.read_committed_skill(&primary.metadata.id)
                    .unwrap()
                    .unwrap()
                    .metadata
                    .description,
                primary.metadata.description
            );
        }
    }

    #[test]
    fn merge_rejects_an_alias_target_before_recording_intent() {
        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let primary = sample_skill("merge-cycle-primary");
        let secondary = sample_skill("merge-cycle-secondary");
        manager.write_skill(&primary).unwrap();
        manager.write_skill(&secondary).unwrap();
        db.upsert_alias(
            &primary.metadata.id,
            &secondary.metadata.id,
            "manual",
            "before",
        )
        .unwrap();
        let evidence = crate::core::SkillEvidenceIndex::default();
        let assets = AssetSnapshot::default();
        assert!(
            manager
                .merge_skill_packages(
                    (&primary, SkillLayer::Project, &evidence, &assets),
                    (&secondary, SkillLayer::Project, &evidence, &assets),
                    "would introduce a cycle",
                )
                .is_err()
        );
        assert!(
            !db.get_skill(&secondary.metadata.id)
                .unwrap()
                .unwrap()
                .is_deprecated
        );
        assert!(db.resolve_alias(&secondary.metadata.id).unwrap().is_none());
        assert!(db.list_incomplete_transactions().unwrap().is_empty());
        assert!(!TxManager::has_pending_records(dir.path()).unwrap());
    }

    #[test]
    fn search_refresh_work_survives_partial_acknowledgement_and_completed_transactions() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        TxManager::mark_search_pending(root, &["z".into(), "a".into(), "z".into()]).unwrap();
        assert_eq!(
            TxManager::pending_search_updates(root).unwrap(),
            vec!["a", "z"]
        );
        let first_refresh = TxManager::pending_search_updates(root).unwrap();
        TxManager::mark_search_pending(root, &["later".into(), "*".into()]).unwrap();
        TxManager::acknowledge_search_updates(root, &first_refresh).unwrap();
        assert_eq!(
            TxManager::pending_search_updates(root).unwrap(),
            vec!["*", "later"]
        );
        let full_refresh = TxManager::pending_search_updates(root).unwrap();
        TxManager::acknowledge_search_updates(root, &full_refresh).unwrap();
        assert_eq!(fs::read(root.join("search-refresh.json")).unwrap(), b"[]");

        let db = Arc::new(Database::open(root.join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(root.join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), root.to_path_buf()).unwrap();
        manager
            .write_skill(&sample_skill("search-after-commit"))
            .unwrap();
        assert!(db.list_incomplete_transactions().unwrap().is_empty());
        assert!(!TxManager::has_pending_records(root).unwrap());
        assert!(git.skill_committed("search-after-commit").unwrap());
        assert_eq!(
            TxManager::pending_search_updates(root).unwrap(),
            vec!["search-after-commit"]
        );
    }

    #[test]
    fn corrupt_search_journal_blocks_publication_before_either_store_changes() {
        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let path = dir.path().join("search-refresh.json");
        let corrupt = b"[\"unfinished";
        fs::write(&path, corrupt).unwrap();
        assert!(
            manager
                .write_skill(&sample_skill("never-published"))
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), corrupt);
        assert!(db.get_skill("never-published").unwrap().is_none());
        assert!(db.list_incomplete_transactions().unwrap().is_empty());
        assert!(!git.skill_committed("never-published").unwrap());
        assert!(!TxManager::has_pending_records(dir.path()).unwrap());

        fs::write(&path, b"[\"kept\"]").unwrap();
        for invalid in ["", ".", "../outside", "nested/skill", "with space"] {
            assert!(TxManager::mark_search_pending(dir.path(), &[invalid.into()]).is_err());
            assert_eq!(fs::read(&path).unwrap(), b"[\"kept\"]");
        }
        fs::write(&path, b"[\"kept\", 42]").unwrap();
        assert!(TxManager::acknowledge_search_updates(dir.path(), &["kept".into()]).is_err());
        assert_eq!(fs::read(path).unwrap(), b"[\"kept\", 42]");
    }

    #[test]
    fn completed_database_transaction_does_not_leave_a_permanent_recovery_intent() {
        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let skill = sample_skill("completed-before-cleanup");
        let entries = vec![BatchSkillEntry {
            skill: skill.clone(),
            layer: SkillLayer::Project,
            evidence: None,
            assets: Some(AssetSnapshot::default()),
            previous: None,
            previous_was_canonical: Some(false),
        }];
        let tx = TxRecord::prepare("skill_batch", "batch:1", &entries).unwrap();
        manager.write_tx_record(&tx).unwrap();
        let pending = manager.db_write_pending_batch(&tx, &entries).unwrap();
        let committed = manager.git_commit_batch(&pending, &entries, None).unwrap();
        manager
            .db_mark_committed_batch(&committed, &entries)
            .unwrap();

        // Stop between the SQLite Complete phase and filesystem cleanup. The
        // stale filesystem phase is not authoritative for recovery decisions.
        let saved: TxRecord = serde_json::from_slice(
            &fs::read(manager.tx_dir.join(format!("{}.json", tx.id))).unwrap(),
        )
        .unwrap();
        assert_eq!(saved.phase, TxPhase::Committed);
        assert!(db.list_incomplete_transactions().unwrap().is_empty());
        assert!(db.tx_completed(&tx.id).unwrap());
        assert!(TxManager::has_pending_records(dir.path()).unwrap());

        assert_eq!(manager.recover().unwrap().completed, 1);
        assert!(!db.tx_exists(&tx.id).unwrap());
        assert!(!TxManager::has_pending_records(dir.path()).unwrap());
        assert!(git.skill_committed(&skill.metadata.id).unwrap());
        assert!(db.get_skill(&skill.metadata.id).unwrap().is_some());
        assert!(
            !TxManager::pending_search_updates(dir.path())
                .unwrap()
                .is_empty()
        );
        assert!(!manager.recover().unwrap().had_work());
    }

    #[test]
    fn filesystem_intent_probe_detects_saved_records_without_opening_sqlite() {
        let dir = tempdir().unwrap();
        assert!(!TxManager::has_pending_records(dir.path()).unwrap());
        let transactions = dir.path().join("tx");
        fs::create_dir(&transactions).unwrap();
        fs::write(transactions.join("unfinished.json.tmp"), b"partial").unwrap();
        assert!(!TxManager::has_pending_records(dir.path()).unwrap());
        fs::write(transactions.join("saved.json"), b"{}").unwrap();
        assert!(TxManager::has_pending_records(dir.path()).unwrap());
    }

    #[test]
    fn failed_single_write_journals_and_restores_a_database_only_previous_record() {
        use crate::core::resolution::{DbSkillRepository, SkillRepository};

        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let original = sample_skill("external-record");
        db.upsert_skill_pending(&original, SkillLayer::User, 7)
            .unwrap();
        db.finalize_skill_commit(
            &original.metadata.id,
            "external/SKILL.md",
            &compute_content_hash(&original).unwrap(),
            &compile_markdown(&original),
        )
        .unwrap();
        db.update_skill_quality(&original.metadata.id, 0.91)
            .unwrap();
        let previous = db.get_skill(&original.metadata.id).unwrap().unwrap();

        // A regular file cannot be replaced by a canonical package directory.
        // The publication fails after SQLite accepted the pending metadata.
        let occupied = git.skill_path(&original.metadata.id).unwrap();
        fs::write(&occupied, b"preserve this local file").unwrap();
        let mut changed = original.clone();
        changed.metadata.description = "An uncommitted replacement".into();
        assert!(
            manager
                .write_skill_with_layer(&changed, SkillLayer::Project)
                .is_err()
        );
        let transactions = db.list_incomplete_transactions().unwrap();
        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].entity_type, "skill_batch");
        let saved: Vec<BatchSkillEntry> =
            serde_json::from_str(&transactions[0].payload_json).unwrap();
        assert_eq!(
            saved[0].previous.as_ref().unwrap().metadata_json,
            previous.metadata_json
        );
        assert_eq!(saved[0].previous_was_canonical, Some(false));

        let report = manager.recover().unwrap();
        assert_eq!(report.rolled_back, 1);
        let restored = db.get_skill(&original.metadata.id).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&restored).unwrap(),
            serde_json::to_value(&previous).unwrap()
        );
        assert_eq!(fs::read(occupied).unwrap(), b"preserve this local file");
        assert_eq!(
            DbSkillRepository::with_archive(&db, &git)
                .get(&original.metadata.id)
                .unwrap()
                .unwrap()
                .metadata
                .description,
            original.metadata.description
        );
    }

    #[test]
    fn legacy_single_recovery_repairs_metadata_at_both_pending_phase_boundaries() {
        use crate::core::resolution::{DbSkillRepository, SkillRepository};

        for phase in [TxPhase::Prepare, TxPhase::Pending] {
            let dir = tempdir().unwrap();
            let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
            let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
            let manager =
                TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
            let original = sample_skill("legacy-metadata");
            manager.write_skill(&original).unwrap();
            let mut changed = original.clone();
            changed.metadata.name = "Uncommitted name".into();
            changed.metadata.version = "9.0.0".into();
            changed.metadata.description = "Uncommitted description".into();
            let tx = TxRecord::prepare("skill", &changed.metadata.id, &changed).unwrap();
            manager.write_tx_record(&tx).unwrap();
            db.upsert_skill_pending(&changed, SkillLayer::Project, 100)
                .unwrap();
            if phase == TxPhase::Pending {
                db.update_tx_phase(&tx.id, phase).unwrap();
            }

            // Older single writes performed these two DB operations separately.
            let report = manager.recover().unwrap();
            assert_eq!(report.rolled_back, 1);
            let restored = DbSkillRepository::with_archive(&db, &git)
                .get(&original.metadata.id)
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::to_value(&restored.metadata).unwrap(),
                serde_json::to_value(&original.metadata).unwrap()
            );
            assert!(!db.tx_exists(&tx.id).unwrap());
        }
    }

    #[test]
    fn stale_pending_journal_cannot_resurrect_a_later_committed_deletion() {
        for prior_canonical in [Some(true), None] {
            let dir = tempdir().unwrap();
            let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
            let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
            let manager =
                TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
            let original = sample_skill("deleted-after-failure");
            manager.write_skill(&original).unwrap();
            let mut changed = original.clone();
            changed.metadata.description = "Abandoned update".into();
            let entries = vec![BatchSkillEntry {
                skill: changed,
                layer: SkillLayer::User,
                evidence: None,
                assets: None,
                previous: db.get_skill(&original.metadata.id).unwrap(),
                previous_was_canonical: prior_canonical,
            }];
            let tx = TxRecord::prepare("skill_batch", "batch:1", &entries).unwrap();
            manager.write_tx_record(&tx).unwrap();
            let pending = manager.db_write_pending_batch(&tx, &entries).unwrap();

            // Deletion first reconciles the abandoned update. Replaying a saved
            // copy of its old journal must also respect the completed deletion.
            manager
                .delete_skill_unlocked(&original.metadata.id)
                .unwrap();
            assert!(!db.tx_exists(&tx.id).unwrap());
            assert!(db.get_skill(&original.metadata.id).unwrap().is_none());
            assert!(!git.skill_committed(&original.metadata.id).unwrap());
            manager.write_tx_record(&pending).unwrap();
            assert_eq!(manager.recover().unwrap().rolled_back, 1);
            assert!(db.get_skill(&original.metadata.id).unwrap().is_none());
            assert!(!git.skill_committed(&original.metadata.id).unwrap());
            assert!(!db.tx_exists(&tx.id).unwrap());
        }
    }

    #[test]
    fn database_only_rollback_preserves_a_later_external_edit() {
        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let original = sample_skill("external-edit");
        db.upsert_skill_pending(&original, SkillLayer::User, 7)
            .unwrap();
        db.finalize_skill_commit(
            &original.metadata.id,
            "external/SKILL.md",
            &compute_content_hash(&original).unwrap(),
            &compile_markdown(&original),
        )
        .unwrap();
        let mut abandoned = original.clone();
        abandoned.metadata.description = "Abandoned publication".into();
        let entries = vec![BatchSkillEntry {
            skill: abandoned,
            layer: SkillLayer::Project,
            evidence: None,
            assets: None,
            previous: db.get_skill(&original.metadata.id).unwrap(),
            previous_was_canonical: Some(false),
        }];
        let tx = TxRecord::prepare("skill_batch", "batch:1", &entries).unwrap();
        manager.write_tx_record(&tx).unwrap();
        manager.db_write_pending_batch(&tx, &entries).unwrap();

        let mut later = original.clone();
        later.metadata.description = "Later external integration".into();
        db.upsert_skill_pending(&later, SkillLayer::Org, 11)
            .unwrap();
        db.finalize_skill_commit(
            &later.metadata.id,
            "external/later/SKILL.md",
            &compute_content_hash(&later).unwrap(),
            &compile_markdown(&later),
        )
        .unwrap();
        db.update_skill_quality(&later.metadata.id, 0.93).unwrap();
        let latest = db.get_skill(&later.metadata.id).unwrap().unwrap();

        assert_eq!(manager.recover().unwrap().rolled_back, 1);
        assert_eq!(db.get_skill(&later.metadata.id).unwrap(), Some(latest));
        assert!(!git.skill_committed(&later.metadata.id).unwrap());
        assert!(!db.tx_exists(&tx.id).unwrap());
    }

    #[test]
    fn failed_new_publications_remove_only_their_pending_row() {
        for legacy in [false, true] {
            let dir = tempdir().unwrap();
            let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
            let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
            let manager =
                TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
            let skill = sample_skill("unpublished-create");
            let tx = if legacy {
                let tx = TxRecord::prepare("skill", &skill.metadata.id, &skill).unwrap();
                manager.write_tx_record(&tx).unwrap();
                db.upsert_skill_pending(
                    &skill,
                    SkillLayer::User,
                    SkillSlicer::estimate_total_tokens(&skill) as i64,
                )
                .unwrap();
                db.update_tx_phase(&tx.id, TxPhase::Pending).unwrap();
                tx
            } else {
                let entries = vec![BatchSkillEntry {
                    skill: skill.clone(),
                    layer: SkillLayer::User,
                    evidence: None,
                    assets: None,
                    previous: None,
                    previous_was_canonical: Some(false),
                }];
                let tx = TxRecord::prepare("skill_batch", "batch:1", &entries).unwrap();
                manager.write_tx_record(&tx).unwrap();
                manager.db_write_pending_batch(&tx, &entries).unwrap();
                tx
            };
            assert_eq!(manager.recover().unwrap().rolled_back, 1);
            assert!(db.get_skill(&skill.metadata.id).unwrap().is_none());
            assert!(!db.tx_exists(&tx.id).unwrap());
        }
    }

    #[test]
    fn missing_canonical_history_preserves_ambiguous_existing_rows_and_journals() {
        for prior_canonical in [Some(true), None] {
            let dir = tempdir().unwrap();
            let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
            let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
            let manager =
                TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
            let original = sample_skill("external-git-deletion");
            manager.write_skill(&original).unwrap();
            let mut changed = original.clone();
            changed.metadata.description = "Pending description".into();
            let entries = vec![BatchSkillEntry {
                skill: changed,
                layer: SkillLayer::User,
                evidence: None,
                assets: None,
                previous: db.get_skill(&original.metadata.id).unwrap(),
                previous_was_canonical: prior_canonical,
            }];
            let tx = TxRecord::prepare("skill_batch", "batch:1", &entries).unwrap();
            manager.write_tx_record(&tx).unwrap();
            manager.db_write_pending_batch(&tx, &entries).unwrap();
            git.delete_skill(&original.metadata.id).unwrap();
            let before = db.get_skill(&original.metadata.id).unwrap();

            let error = manager.recover().unwrap_err();
            assert!(error.to_string().contains("cannot prove"));
            assert_eq!(db.get_skill(&original.metadata.id).unwrap(), before);
            assert!(db.tx_exists(&tx.id).unwrap());
        }
    }

    #[test]
    fn uncommitted_delete_keeps_database_and_intent_until_original_directory_is_restored() {
        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let skill = sample_skill("interrupted-delete");
        manager.write_skill(&skill).unwrap();
        let tx =
            TxRecord::prepare("delete_skill", &skill.metadata.id, &serde_json::json!({})).unwrap();
        manager.write_tx_record(&tx).unwrap();
        let canonical = git.skill_path(&skill.metadata.id).unwrap();
        let tombstone = git.root().join("tombstones/original-interrupted-delete");
        fs::create_dir_all(tombstone.parent().unwrap()).unwrap();
        fs::rename(&canonical, &tombstone).unwrap();

        assert!(manager.recover().is_err());
        assert!(git.skill_committed(&skill.metadata.id).unwrap());
        assert!(db.get_skill(&skill.metadata.id).unwrap().is_some());
        assert!(db.tx_exists(&tx.id).unwrap());
        assert!(tombstone.join("skill.spec.json").is_file());

        fs::rename(&tombstone, canonical).unwrap();
        assert_eq!(manager.recover().unwrap().rolled_back, 1);
        assert!(db.get_skill(&skill.metadata.id).unwrap().is_some());
        assert!(!db.tx_exists(&tx.id).unwrap());
    }

    #[test]
    fn test_package_single_write_persists_and_retires_companions_atomically() {
        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let skill = sample_skill("package-assets");
        let assets = captured_assets(&dir.path().join("source"), "echo first\n");
        manager
            .write_skill_packages(&[(&skill, SkillLayer::Project, None, Some(&assets))])
            .unwrap();
        assert_eq!(
            git.read_committed_assets(&skill.metadata.id).unwrap(),
            Some(assets.clone())
        );
        let record = db.get_skill(&skill.metadata.id).unwrap().unwrap();
        let metadata: crate::core::skill::SkillAssets =
            serde_json::from_str(&record.assets_json).unwrap();
        assert_eq!(metadata.files.len(), 1);
        assert!(metadata.files[0].content.is_none());
        assert_eq!(metadata.files[0].sha256, assets.files[0].sha256);
        assert!(db.list_incomplete_transactions().unwrap().is_empty());

        let empty = AssetSnapshot::default();
        manager
            .write_skill_packages(&[(&skill, SkillLayer::Project, None, Some(&empty))])
            .unwrap();
        let record = db.get_skill(&skill.metadata.id).unwrap().unwrap();
        let metadata: crate::core::skill::SkillAssets =
            serde_json::from_str(&record.assets_json).unwrap();
        assert!(metadata.files.is_empty() && metadata.scripts.is_empty());
        assert_eq!(
            git.read_committed_assets(&skill.metadata.id).unwrap(),
            Some(empty)
        );
    }

    #[test]
    fn test_pending_package_recovery_uses_captured_committed_bytes() {
        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let skill = sample_skill("recovered-assets");
        let source = dir.path().join("source");
        let assets = captured_assets(&source, "echo committed\n");
        let entries = vec![BatchSkillEntry {
            skill: skill.clone(),
            layer: SkillLayer::Project,
            evidence: None,
            assets: Some(assets.clone()),
            previous: None,
            previous_was_canonical: Some(false),
        }];
        let tx = TxRecord::prepare("skill_batch", "batch:1", &entries).unwrap();
        manager.write_tx_record(&tx).unwrap();
        manager.db_write_pending_batch(&tx, &entries).unwrap();
        git.write_skill_packages(&[(&skill, None, Some(&assets))])
            .unwrap();
        // Recovery cannot depend on the source still existing or being unchanged.
        fs::rename(&source, dir.path().join("moved-source")).unwrap();
        let report = manager.recover().unwrap();
        assert_eq!(report.completed, 1);
        let record = db.get_skill(&skill.metadata.id).unwrap().unwrap();
        let metadata: crate::core::skill::SkillAssets =
            serde_json::from_str(&record.assets_json).unwrap();
        assert_eq!(metadata.files[0].sha256, assets.files[0].sha256);
        assert!(metadata.files[0].content.is_none());
        assert_eq!(
            git.read_committed_assets(&skill.metadata.id).unwrap(),
            Some(assets)
        );
        assert!(db.list_incomplete_transactions().unwrap().is_empty());
    }

    #[test]
    fn test_pending_asset_only_update_cannot_match_older_snapshot_or_corrupt_prior_record() {
        use crate::core::resolution::{DbSkillRepository, SkillRepository};

        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let skill = sample_skill("rollback-assets");
        let source = dir.path().join("source");
        let old_assets = captured_assets(&source, "echo previous\n");
        manager
            .write_skill_packages(&[(&skill, SkillLayer::Project, None, Some(&old_assets))])
            .unwrap();
        let previous = db.get_skill(&skill.metadata.id).unwrap().unwrap();
        let new_assets = captured_assets(&source, "echo pending\n");
        let entries = vec![BatchSkillEntry {
            skill: skill.clone(),
            layer: SkillLayer::User,
            evidence: None,
            assets: Some(new_assets),
            previous: Some(previous.clone()),
            previous_was_canonical: Some(true),
        }];
        let tx = TxRecord::prepare("skill_batch", "batch:1", &entries).unwrap();
        manager.write_tx_record(&tx).unwrap();
        manager.db_write_pending_batch(&tx, &entries).unwrap();
        // Same canonical spec is already committed, but these companions are not.
        let report = manager.recover().unwrap();
        assert_eq!(report.completed, 0);
        assert_eq!(report.rolled_back, 1);
        let restored = db.get_skill(&skill.metadata.id).unwrap().unwrap();
        assert_eq!(restored.source_layer, previous.source_layer);
        assert_eq!(restored.metadata_json, previous.metadata_json);
        assert_eq!(restored.assets_json, previous.assets_json);
        assert_eq!(restored.content_hash, previous.content_hash);
        assert_eq!(restored.body, previous.body);
        assert!(
            DbSkillRepository::with_archive(&db, &git)
                .get(&skill.metadata.id)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            git.read_committed_assets(&skill.metadata.id).unwrap(),
            Some(old_assets)
        );
        assert!(db.list_incomplete_transactions().unwrap().is_empty());
    }

    #[test]
    fn test_older_failed_transaction_preserves_later_asset_update_metadata() {
        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let skill = sample_skill("newer-assets");
        let source = dir.path().join("source");
        let original = captured_assets(&source, "echo original\n");
        manager
            .write_skill_packages(&[(&skill, SkillLayer::Project, None, Some(&original))])
            .unwrap();
        let previous = db.get_skill(&skill.metadata.id).unwrap().unwrap();
        let abandoned = captured_assets(&source, "echo abandoned\n");
        let entries = vec![BatchSkillEntry {
            skill: skill.clone(),
            layer: SkillLayer::Project,
            evidence: None,
            assets: Some(abandoned),
            previous: Some(previous),
            previous_was_canonical: Some(true),
        }];
        let tx = TxRecord::prepare("skill_batch", "batch:1", &entries).unwrap();
        manager.write_tx_record(&tx).unwrap();
        let pending = manager.db_write_pending_batch(&tx, &entries).unwrap();

        // A retry reconciles the old attempt before publishing newer data.
        // Restoring a saved old journal must still preserve that newer release.
        let newer = captured_assets(&source, "echo newer committed\n");
        manager
            .write_skill_packages(&[(&skill, SkillLayer::User, None, Some(&newer))])
            .unwrap();
        db.update_skill_quality(&skill.metadata.id, 0.91).unwrap();
        let latest = db.get_skill(&skill.metadata.id).unwrap().unwrap();
        manager.write_tx_record(&pending).unwrap();
        let report = manager.recover().unwrap();
        assert_eq!(report.rolled_back, 1);
        let recovered = db.get_skill(&skill.metadata.id).unwrap().unwrap();
        assert_eq!(recovered.source_layer, latest.source_layer);
        assert_eq!(recovered.quality_score, latest.quality_score);
        assert_eq!(recovered.assets_json, latest.assets_json);
        assert_eq!(
            git.read_committed_assets(&skill.metadata.id).unwrap(),
            Some(newer)
        );
    }

    #[test]
    fn test_pending_failed_spec_update_restores_committed_metadata() {
        use crate::core::resolution::{DbSkillRepository, SkillRepository};

        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let skill = sample_skill("rollback-spec");
        let empty = AssetSnapshot::default();
        manager
            .write_skill_packages(&[(&skill, SkillLayer::Project, None, Some(&empty))])
            .unwrap();
        let previous = db.get_skill(&skill.metadata.id).unwrap().unwrap();
        let mut changed = skill.clone();
        changed.metadata.description = "A pending description that never committed".to_string();
        let entries = vec![BatchSkillEntry {
            skill: changed,
            layer: SkillLayer::User,
            evidence: None,
            assets: Some(empty),
            previous: Some(previous.clone()),
            previous_was_canonical: Some(true),
        }];
        let tx = TxRecord::prepare("skill_batch", "batch:1", &entries).unwrap();
        manager.write_tx_record(&tx).unwrap();
        manager.db_write_pending_batch(&tx, &entries).unwrap();
        assert_ne!(
            db.get_skill(&skill.metadata.id)
                .unwrap()
                .unwrap()
                .metadata_json,
            previous.metadata_json
        );
        db.update_skill_quality(&skill.metadata.id, 0.94).unwrap();
        db.update_skill_deprecation(&skill.metadata.id, true, Some("later review"))
            .unwrap();
        let report = manager.recover().unwrap();
        assert_eq!(report.rolled_back, 1);
        let restored = db.get_skill(&skill.metadata.id).unwrap().unwrap();
        assert_eq!(restored.description, previous.description);
        assert_eq!(restored.metadata_json, previous.metadata_json);
        assert_eq!(restored.source_layer, previous.source_layer);
        assert_eq!(restored.quality_score, 0.94);
        assert!(restored.is_deprecated);
        assert_eq!(restored.deprecation_reason.as_deref(), Some("later review"));
        let canonical = DbSkillRepository::with_archive(&db, &git)
            .get(&skill.metadata.id)
            .unwrap()
            .unwrap();
        assert_eq!(canonical.metadata.description, skill.metadata.description);
    }

    #[test]
    fn test_2pc_recovers_canonical_spec_and_evidence_together() {
        use crate::core::{
            BlockType, EvidenceCoverage, EvidenceLevel, EvidenceRef, SkillBlock, SkillEvidenceIndex,
        };
        use sha2::{Digest, Sha256};

        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let mut skill = sample_skill("recovered-evidence");
        let excerpt = "cargo test --workspace";
        skill.sections[0].blocks.push(SkillBlock {
            id: "mined-command".to_string(),
            block_type: BlockType::Command,
            content: excerpt.to_string(),
        });
        let evidence = SkillEvidenceIndex {
            rules: std::collections::BTreeMap::from([(
                "mined-command".to_string(),
                vec![EvidenceRef {
                    session_id: "cass-session".to_string(),
                    message_range: (4, 6),
                    snippet_hash: hex::encode(Sha256::digest(excerpt.as_bytes())),
                    source_hash: None,
                    excerpt: Some(excerpt.to_string()),
                    level: EvidenceLevel::Excerpt,
                    confidence: 0.9,
                }],
            )]),
            coverage: EvidenceCoverage {
                total_rules: 1,
                rules_with_evidence: 1,
                avg_confidence: 0.9,
            },
        };
        let entries = vec![BatchSkillEntry {
            skill: skill.clone(),
            layer: SkillLayer::Project,
            evidence: Some(evidence.clone()),
            assets: None,
            previous: None,
            previous_was_canonical: Some(false),
        }];
        let tx = TxRecord::prepare("skill_batch", "batch:1", &entries).unwrap();
        manager.write_tx_record(&tx).unwrap();
        manager.db_write_pending_batch(&tx, &entries).unwrap();
        // Stop between the Git commit and the transaction phase marker.
        git.write_skills_batch_with_evidence(&[(&skill, Some(&evidence))])
            .unwrap();
        assert!(
            db.get_rule_evidence("recovered-evidence", "mined-command")
                .unwrap()
                .is_empty()
        );
        drop(manager);

        let recovered = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let report = recovered.recover().unwrap();
        assert_eq!(report.completed, 1);
        assert_eq!(
            serde_json::to_value(
                db.get_rule_evidence("recovered-evidence", "mined-command")
                    .unwrap()
            )
            .unwrap(),
            serde_json::to_value(&evidence.rules["mined-command"]).unwrap(),
        );
        assert!(
            git.skill_payload_committed(&skill, Some(&evidence))
                .unwrap()
        );
        let mut changed_evidence = evidence;
        changed_evidence.rules.get_mut("mined-command").unwrap()[0].session_id =
            "another-session".to_string();
        assert!(
            !git.skill_payload_committed(&skill, Some(&changed_evidence))
                .unwrap(),
            "an older evidence payload cannot complete a new transaction"
        );
        assert!(db.list_incomplete_transactions().unwrap().is_empty());
    }

    #[test]
    fn test_canonical_repository_reads_committed_matching_payloads() {
        use crate::core::resolution::{DbSkillRepository, SkillRepository};
        use sha2::{Digest, Sha256};

        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path().join("test.db")).unwrap());
        let git = Arc::new(GitArchive::open(dir.path().join("archive")).unwrap());
        let manager = TxManager::new(db.clone(), git.clone(), dir.path().to_path_buf()).unwrap();
        let mut skill = sample_skill("canonical-source");
        skill.sections[0].blocks.push(crate::core::SkillBlock {
            id: "source-block-42".to_string(),
            block_type: crate::core::BlockType::Text,
            content: "Validate the deployment destination.".to_string(),
        });
        manager.write_skill(&skill).unwrap();
        let repository = DbSkillRepository::with_archive(&db, &git);
        let mut changed = skill.clone();
        changed.sections[0].blocks[0].block_type = crate::core::BlockType::Rule;
        assert_ne!(
            compute_content_hash(&skill).unwrap(),
            compute_content_hash(&changed).unwrap()
        );

        // Text blocks are already in the old hash's normalized form.
        let legacy_hash = hex::encode(Sha256::digest(
            serde_json::to_string(&skill).unwrap().as_bytes(),
        ));
        assert!(committed_hash_matches(&skill, &legacy_hash).unwrap());
        assert!(compute_content_hash(&skill).unwrap().starts_with("v2:"));

        let path = git
            .skill_path("canonical-source")
            .unwrap()
            .join("skill.spec.json");
        fs::write(&path, serde_json::to_string(&changed).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(repository.get("canonical-source").unwrap().unwrap()).unwrap(),
            serde_json::to_value(&skill).unwrap(),
            "uncommitted working-tree changes must not become loadable instructions",
        );

        git.write_skill(&changed).unwrap();
        assert!(
            repository.get("canonical-source").is_err(),
            "new HEAD without matching SQLite finalization must fail closed"
        );
        manager.write_skill(&changed).unwrap();
        assert_eq!(
            repository
                .get("canonical-source")
                .unwrap()
                .unwrap()
                .sections[0]
                .blocks[0]
                .block_type,
            crate::core::BlockType::Rule
        );
    }

    #[test]
    fn test_tx_record_prepare() {
        let skill = sample_skill("test-1");
        let tx = TxRecord::prepare("skill", &skill.metadata.id, &skill).unwrap();

        assert!(!tx.id.is_empty());
        assert_eq!(tx.entity_type, "skill");
        assert_eq!(tx.entity_id, "test-1");
        assert_eq!(tx.phase, TxPhase::Prepare);
        assert!(tx.payload_json.contains("test-1"));
    }

    #[test]
    fn test_lock_acquisition_and_release() {
        let dir = tempdir().unwrap();
        let ms_root = dir.path().to_path_buf();

        // First lock should succeed
        let lock1 = GlobalLock::acquire(&ms_root).unwrap();

        // Second lock with try_acquire should fail
        let lock2 = GlobalLock::try_acquire(&ms_root).unwrap();
        assert!(lock2.is_none(), "Should not acquire lock while held");

        // Release first lock
        drop(lock1);

        // Now should succeed
        let lock3 = GlobalLock::try_acquire(&ms_root).unwrap();
        assert!(lock3.is_some(), "Should acquire lock after release");
    }

    /// The holder-info sidecar (`ms.lock.holder`) is the read path that keeps
    /// `status()` working on Windows, where the mandatory exclusive lock makes
    /// `ms.lock` itself unreadable while held (#150). Its lifecycle must hold
    /// on every platform: populated with the holder JSON while the lock is
    /// held, truncated (not deleted) on clean release.
    #[test]
    fn test_holder_sidecar_lifecycle() {
        let dir = tempdir().unwrap();
        let ms_root = dir.path().to_path_buf();
        let sidecar = ms_root.join("ms.lock.holder");

        let lock = GlobalLock::acquire(&ms_root).unwrap();
        let content = fs::read_to_string(&sidecar).unwrap();
        let holder: LockHolder = serde_json::from_str(&content).unwrap();
        assert_eq!(holder.pid, std::process::id());

        drop(lock);
        assert!(sidecar.exists(), "sidecar is truncated, never deleted");
        assert!(
            fs::read_to_string(&sidecar).unwrap().is_empty(),
            "sidecar must be cleared on clean release"
        );
    }

    #[test]
    fn test_lock_timeout() {
        let dir = tempdir().unwrap();
        let ms_root = dir.path().to_path_buf();

        // Acquire lock
        let _lock = GlobalLock::acquire(&ms_root).unwrap();

        // Timeout should return None quickly
        let start = std::time::Instant::now();
        let result = GlobalLock::acquire_timeout(&ms_root, Duration::from_millis(100)).unwrap();
        let elapsed = start.elapsed();

        assert!(result.is_none());
        assert!(elapsed >= Duration::from_millis(100));
        assert!(elapsed < Duration::from_millis(500)); // Reasonable upper bound (allow slack for busy systems)
    }

    #[test]
    fn test_lock_status_and_break() {
        let dir = tempdir().unwrap();
        let ms_root = dir.path().to_path_buf();

        // No lock initially
        let status = GlobalLock::status(&ms_root).unwrap();
        assert!(status.is_none());

        // Acquire lock
        let lock = GlobalLock::acquire(&ms_root).unwrap();

        // Status should show current process
        let status = GlobalLock::status(&ms_root).unwrap();
        assert!(status.is_some());
        let holder = status.unwrap();
        assert_eq!(holder.pid, std::process::id());

        // Release lock
        drop(lock);
    }

    /// After a clean release, `status` must report no lock even on platforms
    /// without a /proc liveness probe (macOS, Windows): the Drop impl clears
    /// the advisory holder info while still holding the flock.
    #[test]
    fn test_lock_status_none_after_clean_release() {
        let dir = tempdir().unwrap();
        let ms_root = dir.path().to_path_buf();

        let lock = GlobalLock::acquire(&ms_root).unwrap();
        assert!(GlobalLock::status(&ms_root).unwrap().is_some());
        drop(lock);

        // Lock file still exists (never deleted, to avoid split-brain), but
        // holder info is cleared and the flock is free.
        assert!(ms_root.join("ms.lock").exists());
        assert!(
            GlobalLock::status(&ms_root).unwrap().is_none(),
            "status must not report a stale holder after clean release"
        );
        assert!(!GlobalLock::is_locked(&ms_root).unwrap());
    }

    /// Holder info left behind without an actual OS-level flock (e.g. written
    /// by a process that crashed after unlock, or a PID that was recycled)
    /// must be treated as stale on every platform.
    #[test]
    fn test_lock_status_stale_holder_without_flock() {
        let dir = tempdir().unwrap();
        let ms_root = dir.path().to_path_buf();
        std::fs::create_dir_all(&ms_root).unwrap();

        // Use our own (live) PID so the Linux /proc fast path cannot short-
        // circuit the test; the authoritative flock probe must catch it.
        let holder = LockHolder {
            pid: std::process::id(),
            acquired_at: Utc::now(),
            hostname: "stale-host".to_string(),
        };
        std::fs::write(
            ms_root.join("ms.lock"),
            serde_json::to_string(&holder).unwrap(),
        )
        .unwrap();

        assert!(
            GlobalLock::status(&ms_root).unwrap().is_none(),
            "holder info without a held flock must be reported as no lock"
        );
    }

    #[test]
    fn test_successful_2pc() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let archive_path = dir.path().join("archive");
        let ms_root = dir.path().to_path_buf();

        let db = Arc::new(Database::open(&db_path).unwrap());
        let git = Arc::new(GitArchive::open(&archive_path).unwrap());
        let tx_mgr = TxManager::new(db.clone(), git.clone(), ms_root).unwrap();

        let skill = sample_skill("2pc-test");
        tx_mgr.write_skill(&skill).unwrap();

        // Verify skill exists in Git
        let git_skill = git.read_skill("2pc-test").unwrap();
        assert_eq!(git_skill.metadata.id, "2pc-test");

        // Verify skill exists in SQLite
        let db_skill = db.get_skill("2pc-test").unwrap();
        assert!(db_skill.is_some());

        // Verify no incomplete transactions
        let incomplete = db.list_incomplete_transactions().unwrap();
        assert!(incomplete.is_empty());

        // Verify no tx files remain
        assert!(
            !dir.path().join("tx").exists()
                || fs::read_dir(dir.path().join("tx")).unwrap().count() == 0
        );
    }

    #[test]
    fn test_recovery_empty() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let archive_path = dir.path().join("archive");
        let ms_root = dir.path().to_path_buf();

        let db = Arc::new(Database::open(&db_path).unwrap());
        let git = Arc::new(GitArchive::open(&archive_path).unwrap());
        let tx_mgr = TxManager::new(db, git, ms_root).unwrap();

        let report = tx_mgr.recover().unwrap();
        assert!(!report.had_work());
    }

    #[test]
    fn test_compute_content_hash() {
        let skill1 = sample_skill("hash-test-1");
        let skill2 = sample_skill("hash-test-2");
        let skill1_copy = sample_skill("hash-test-1");

        let hash1 = compute_content_hash(&skill1).unwrap();
        let hash2 = compute_content_hash(&skill2).unwrap();
        let hash1_copy = compute_content_hash(&skill1_copy).unwrap();

        // Different skills should have different hashes
        assert_ne!(hash1, hash2);

        // Same skill should have same hash
        assert_eq!(hash1, hash1_copy);

        // The version prefix precedes the 64-character canonical SHA256 digest.
        assert_eq!(hash1.strip_prefix("v2:").unwrap().len(), 64);
    }

    #[test]
    fn test_is_locked() {
        let dir = tempdir().unwrap();
        let ms_root = dir.path().to_path_buf();

        // No lock file - should return false
        assert!(!GlobalLock::is_locked(&ms_root).unwrap());

        // Acquire lock
        let lock = GlobalLock::acquire(&ms_root).unwrap();

        // Should now be locked
        assert!(GlobalLock::is_locked(&ms_root).unwrap());

        // Release lock
        drop(lock);

        // Should no longer be locked
        assert!(!GlobalLock::is_locked(&ms_root).unwrap());
    }

    #[test]
    fn test_break_lock_refuses_held_lock() {
        let dir = tempdir().unwrap();
        let ms_root = dir.path().to_path_buf();

        // Acquire lock
        let _lock = GlobalLock::acquire(&ms_root).unwrap();

        // break_lock should refuse to break a held lock
        let result = GlobalLock::break_lock(&ms_root).unwrap();
        assert!(!result, "break_lock should refuse when lock is held");

        // Lock file should still exist
        assert!(ms_root.join("ms.lock").exists());
    }

    #[test]
    fn test_break_lock_removes_stale_lock() {
        let dir = tempdir().unwrap();
        let ms_root = dir.path().to_path_buf();

        // Create a lock file manually (simulating a stale lock from a dead process)
        let lock_path = ms_root.join("ms.lock");
        fs::create_dir_all(&ms_root).unwrap();
        fs::write(
            &lock_path,
            r#"{"pid":999999,"acquired_at":"2020-01-01T00:00:00Z","hostname":"test"}"#,
        )
        .unwrap();

        // break_lock should clear it (no flock is held)
        let result = GlobalLock::break_lock(&ms_root).unwrap();
        assert!(result, "break_lock should clear stale lock");

        // Lock file should still exist but be empty (truncated)
        assert!(lock_path.exists());
        assert_eq!(fs::metadata(&lock_path).unwrap().len(), 0);
    }

    #[test]
    fn test_2pc_populates_slices_packs_and_delete_creates_tombstone() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let archive_path = dir.path().join("archive");
        let ms_root = dir.path().to_path_buf();

        let db = Arc::new(Database::open(&db_path).unwrap());
        let git = Arc::new(GitArchive::open(&archive_path).unwrap());
        let tx_mgr = TxManager::new(db.clone(), git.clone(), ms_root.clone()).unwrap();

        let mut skill = sample_skill("2pc-full-artifacts");
        // One content block, so the slicer has something to slice.
        skill.sections[0].blocks.push(crate::core::SkillBlock {
            id: "run-tests".to_string(),
            block_type: crate::core::BlockType::Rule,
            content: "Run the full test suite before committing.".to_string(),
        });
        tx_mgr.write_skill(&skill).unwrap();

        // 1. Verify GitArchive artifacts are non-placeholder JSON
        let skill_dir = archive_path.join("skills/by-id/2pc-full-artifacts");
        let lens_str = fs::read_to_string(skill_dir.join("spec.lens.json")).unwrap();
        let slices_str = fs::read_to_string(skill_dir.join("slices.json")).unwrap();
        let evidence_str = fs::read_to_string(skill_dir.join("evidence.json")).unwrap();
        assert_ne!(lens_str.trim(), "{}");
        assert_ne!(slices_str.trim(), "[]");
        assert_ne!(evidence_str.trim(), "{}");

        // 2. Verify the slices live in packs/<id>.pack.json, not in the skill_slices table
        let db_slices = db.get_skill_slices("2pc-full-artifacts").unwrap();
        assert!(db_slices.is_none(), "skill_slices must not be written");
        let pack_raw =
            fs::read_to_string(ms_root.join("packs/2pc-full-artifacts.pack.json")).unwrap();
        let pack: serde_json::Value = serde_json::from_str(&pack_raw).unwrap();
        let pack_slices = pack
            .pointer("/slices/slices")
            .and_then(|s| s.as_array())
            .expect("pack file holds the slice index");
        let expected = SkillSlicer::slice(&skill).slices.len();
        assert!(
            expected > 0,
            "the test skill must produce at least one slice"
        );
        assert_eq!(pack_slices.len(), expected);

        // 3. Delete skill and verify TombstoneManager lists it
        tx_mgr.delete_skill_locked("2pc-full-artifacts").unwrap();
        assert!(db.get_skill("2pc-full-artifacts").unwrap().is_none());
        let tombstones = super::super::tombstone::TombstoneManager::new(&ms_root)
            .list()
            .unwrap();
        assert_eq!(tombstones.len(), 1);
        assert!(tombstones[0].original_path.contains("2pc-full-artifacts"));
    }
}
