use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use git2::{Cred, RemoteCallbacks, Repository};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::config::RuConfig;
use crate::core::assets::AssetSnapshot;
use crate::core::{BlockType, SkillEvidenceIndex, SkillLayer, SkillSpec};
use crate::error::{MsError, Result};
use crate::security::secret_scanner::contains_secrets;
use crate::storage::{Database, GitArchive, GlobalLock, TxManager};

use super::SyncConfig;
use super::config::{
    ConflictStrategy, RemoteAuth, RemoteConfig, RemoteType, SkillFilter, validate_remote_name,
};
use super::jfp::{
    JfpChangeType, JfpCloudClient, JfpCloudState, JfpDeviceInfo, JfpPendingChange, JfpPushItem,
    JfpPushStatus, JfpRemoteIdentity, JfpSkillPayload, JfpSkillTombstone, create_push_item,
    payload_to_skill_spec,
};

/// Type alias for the tuple used in push operations.
/// The package digest belongs to the exact snapshot used to construct the item.
type PushItemTuple = (
    String,
    JfpPushItem,
    JfpChangeType,
    Option<i64>,
    bool,
    Option<String>,
);
use super::machine::MachineIdentity;
use super::ru::{RuClient, RuExitCode, RuSyncOptions};
use super::state::{SkillSyncState, SkillSyncStatus, SyncState};

#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    pub push_only: bool,
    pub pull_only: bool,
    pub dry_run: bool,
    pub force: bool,
}

/// What indexing ru repositories did. One bad file never stops the rest.
#[derive(Debug, Clone, Default)]
pub struct RuIndexReport {
    pub indexed: Vec<String>,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncReport {
    pub remote: String,
    pub cloned: Vec<String>,
    pub pushed: Vec<String>,
    pub pulled: Vec<String>,
    pub resolved: Vec<String>,
    pub conflicts: Vec<String>,
    pub forked: Vec<String>,
    pub skipped: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    pub errors: Vec<String>,
    /// Deletions this sync did not make because it could not read every skill.
    pub held_deletions: Vec<String>,
    pub duration_ms: u128,
    /// True when this report came from an RU remote.
    #[serde(skip)]
    pub is_ru: bool,
    /// Local repository paths that changed during an RU sync (scoped reindex targets).
    #[serde(skip)]
    pub changed_ru_paths: Vec<PathBuf>,
    /// Canonical IDs actually changed locally, including tombstoned skills.
    /// Report strings may carry display suffixes and are not identifiers.
    #[serde(skip)]
    pub changed_skill_ids: Vec<String>,
}

impl SyncReport {
    #[must_use]
    pub fn summary_line(&self) -> String {
        format!(
            "{}: ↓{} +{} ↑{} ⚠{} ↯{}",
            self.remote,
            self.pulled.len(),
            self.cloned.len(),
            self.pushed.len(),
            self.conflicts.len(),
            self.forked.len()
        )
    }
}

#[derive(Debug, Clone)]
struct SkillSnapshot {
    hash: String,
    id: String,
    modified: DateTime<Utc>,
}

/// Portable content; derived caches and machine-local usage do not sync.
/// Absent legacy companions mean empty, never "keep the destination's files".
#[derive(Clone, Serialize)]
struct SkillPackage {
    spec: SkillSpec,
    evidence: SkillEvidenceIndex,
    assets: AssetSnapshot,
}

impl SkillPackage {
    fn read(archive: &GitArchive, id: &str) -> Result<Self> {
        let head = archive.repo().head().ok().and_then(|head| head.target());
        let spec = archive.read_skill(id)?;
        if spec.metadata.id != id {
            return Err(MsError::ValidationFailed(format!(
                "skill archive ID {id} does not match spec ID {}",
                spec.metadata.id
            )));
        }
        let committed = archive.read_committed_skill(id)?.ok_or_else(|| {
            MsError::ValidationFailed(format!(
                "skill {id} has no committed specification; publish it before syncing"
            ))
        })?;
        if serde_json::to_value(&spec)? != serde_json::to_value(&committed)? {
            return Err(MsError::ValidationFailed(format!(
                "skill {id} has an uncommitted specification; recover or publish it before syncing"
            )));
        }
        let evidence = archive.read_committed_evidence(id)?.unwrap_or_else(|| {
            let mut evidence = SkillEvidenceIndex::default();
            evidence.coverage.total_rules = spec
                .sections
                .iter()
                .flat_map(|section| &section.blocks)
                .filter(|block| block.block_type == BlockType::Rule)
                .count();
            evidence
        });
        let assets = archive.read_committed_assets(id)?.unwrap_or_default();
        if archive.repo().head().ok().and_then(|head| head.target()) != head {
            return Err(MsError::TransactionFailed(format!(
                "archive changed while reading skill {id}; retry with a fresh snapshot"
            )));
        }
        Ok(Self {
            spec,
            evidence,
            assets,
        })
    }

    fn hash(&self) -> Result<String> {
        // Value canonicalizes nested map ordering, including user metadata maps.
        let bytes = serde_json::to_vec(&serde_json::to_value(self)?)?;
        Ok(format!("package-v1:{}", hex::encode(Sha256::digest(bytes))))
    }

    fn read_snapshot(archive: &GitArchive, snapshot: &SkillSnapshot) -> Result<Self> {
        let package = Self::read(archive, &snapshot.id)?;
        if package.hash()? != snapshot.hash {
            return Err(MsError::TransactionFailed(format!(
                "skill {} changed during sync; retry with a fresh snapshot",
                snapshot.id
            )));
        }
        Ok(package)
    }

    fn write_archive(&self, archive: &GitArchive) -> Result<()> {
        archive.write_skill_packages(&[(&self.spec, Some(&self.evidence), Some(&self.assets))])?;
        Ok(())
    }

    fn check_destination(
        archive: &GitArchive,
        id: &str,
        expected: Option<&SkillSnapshot>,
    ) -> Result<()> {
        if let Some(snapshot) = expected {
            Self::read_snapshot(archive, snapshot)?;
        } else if archive.skill_path(id).is_some_and(|path| path.exists()) {
            return Err(MsError::TransactionFailed(format!(
                "skill {id} appeared during sync; retry with a fresh snapshot"
            )));
        }
        Ok(())
    }
}

pub struct SyncEngine {
    config: SyncConfig,
    machine: MachineIdentity,
    state: SyncState,
    git: Arc<GitArchive>,
    db: Arc<Database>,
    ms_root: PathBuf,
    ru_config: RuConfig,
    /// An operation scope, never a persisted remote configuration change.
    selected_skill: Option<String>,
}

impl SyncEngine {
    pub const fn new(
        config: SyncConfig,
        machine: MachineIdentity,
        state: SyncState,
        git: Arc<GitArchive>,
        db: Arc<Database>,
        ms_root: PathBuf,
        ru_config: RuConfig,
    ) -> Self {
        Self {
            config,
            machine,
            state,
            git,
            db,
            ms_root,
            ru_config,
            selected_skill: None,
        }
    }

    #[must_use]
    pub const fn config(&self) -> &SyncConfig {
        &self.config
    }

    #[must_use]
    pub const fn state(&self) -> &SyncState {
        &self.state
    }

    #[must_use]
    pub const fn machine(&self) -> &MachineIdentity {
        &self.machine
    }

    /// Restrict this engine to an exact skill while respecting each remote's
    /// configured selection. Disabled and excluded remotes remain untouched.
    pub fn scope_to_skill(&mut self, skill_id: &str, remote_name: Option<&str>) -> Result<()> {
        self.git.skill_path(skill_id).ok_or_else(|| {
            MsError::ValidationFailed(format!("invalid archived skill ID: {skill_id}"))
        })?;
        if !self.config.sync.sync_skills {
            return Err(MsError::Config("skill sync is disabled".to_string()));
        }
        if let Some(name) = remote_name {
            validate_remote_name(name)?;
            if !self.config.remotes.iter().any(|remote| remote.name == name) {
                return Err(MsError::Config(format!("remote not found: {name}")));
            }
        }
        let mut scoped = self.config.clone();
        let mut selected = 0;
        for remote in &mut scoped.remotes {
            let requested = remote_name.map_or(remote.enabled, |name| remote.name == name);
            remote.enabled = false;
            if !requested {
                continue;
            }
            if remote.remote_type == RemoteType::Ru {
                if remote_name.is_some() {
                    return Err(MsError::Config(format!(
                        "remote {} synchronizes whole repositories and cannot resolve a single skill",
                        remote.name
                    )));
                }
                continue;
            }
            if !remote.skill_filter()?.matches(skill_id) {
                if remote_name.is_some() {
                    return Err(MsError::Config(format!(
                        "skill {skill_id} is excluded by remote {}'s configured selection",
                        remote.name
                    )));
                }
                continue;
            }
            // Valid archive IDs contain no glob metacharacters. This narrows
            // the existing allowlist; it does not override an exclusion.
            remote.include_patterns = vec![skill_id.to_string()];
            remote.enabled = true;
            selected += 1;
        }
        if selected == 0 {
            return Err(MsError::Config(format!(
                "no enabled skill-sync remote selects {skill_id}"
            )));
        }
        self.git.require_clean_skill_package(skill_id)?;
        if self.git.skill_exists(skill_id) {
            SkillPackage::read(&self.git, skill_id)?;
        }
        self.config = scoped;
        self.selected_skill = Some(skill_id.to_string());
        Ok(())
    }

    /// Write ahead of local mutations: a transaction may commit its source
    /// before a later derived-artifact or cleanup step returns an error.
    fn queue_search_refresh(&mut self, ids: impl IntoIterator<Item = String>) -> Result<()> {
        self.state.pending_search_updates.extend(ids);
        self.state.pending_search_updates.sort();
        self.state.pending_search_updates.dedup();
        self.state.save(&self.ms_root)
    }

    /// Acknowledge derived search data only after its refresh has committed.
    pub fn finish_search_refresh(&mut self) -> Result<()> {
        let mut refreshed = self.state.clone();
        refreshed.pending_search_updates.clear();
        refreshed.save(&self.ms_root)?;
        self.state = refreshed;
        Ok(())
    }

    pub fn sync_all(&mut self, options: &SyncOptions) -> Result<Vec<SyncReport>> {
        // Fail before the first remote is touched if any selection is invalid.
        self.config.validate_skill_patterns()?;
        let mut reports = Vec::new();
        for remote in self.config.remotes.clone() {
            if !remote.enabled {
                continue;
            }
            reports.push(self.sync_remote(&remote.name, options)?);
        }
        Ok(reports)
    }

    pub fn sync_remote(&mut self, remote_name: &str, options: &SyncOptions) -> Result<SyncReport> {
        validate_remote_name(remote_name)?;
        let Some(remote) = self
            .config
            .remotes
            .iter()
            .find(|r| r.name == remote_name)
            .cloned()
        else {
            return Err(MsError::Config(format!("remote not found: {remote_name}")));
        };

        if self.selected_skill.is_some() && !remote.enabled {
            return Err(MsError::Config(format!(
                "remote {remote_name} is outside the selected skill's sync scope"
            )));
        }

        let start = Instant::now();
        let mut report = SyncReport {
            remote: remote_name.to_string(),
            ..Default::default()
        };

        remote.validate_skill_patterns()?;
        if !self.config.sync.sync_skills {
            report.skipped_reason = Some("sync.sync_skills is disabled".to_string());
            return Ok(report);
        }

        let result = match remote.remote_type {
            RemoteType::FileSystem => self.sync_filesystem(&remote, options, &mut report),
            RemoteType::Git => self.sync_git(&remote, options, &mut report),
            RemoteType::Ru => self.sync_ru(&remote, options, &mut report),
            RemoteType::JfpCloud => self.sync_jfp_cloud(&remote, options, &mut report),
        };

        if !options.dry_run {
            self.state
                .pending_search_updates
                .extend(report.changed_skill_ids.iter().cloned());
            self.state.pending_search_updates.sort();
            self.state.pending_search_updates.dedup();
            if result.is_ok() {
                if self.selected_skill.is_none() {
                    self.state
                        .last_full_sync
                        .insert(remote.name.clone(), Utc::now());
                }
                self.machine.record_sync(&remote.name);
            }
            // Even a partially failed pull may have committed earlier skills.
            // Persist those IDs before propagating the error to the caller.
            self.state.save(&self.ms_root)?;
            if result.is_ok() {
                self.machine.save()?;
            }
        }
        result?;

        report.duration_ms = start.elapsed().as_millis();
        Ok(report)
    }

    fn sync_filesystem(
        &mut self,
        remote: &RemoteConfig,
        options: &SyncOptions,
        report: &mut SyncReport,
    ) -> Result<()> {
        let remote_root = resolve_archive_root(Path::new(&remote.url))?;
        let remote_git = GitArchive::open(&remote_root)?;
        self.sync_with_archive(remote, options, report, &remote_git)
    }

    fn sync_ru(
        &mut self,
        _remote: &RemoteConfig,
        options: &SyncOptions,
        report: &mut SyncReport,
    ) -> Result<()> {
        if options.push_only {
            return Err(MsError::Config(
                "ru sync does not support push-only mode".to_string(),
            ));
        }
        if !self.ru_config.enabled {
            return Err(MsError::Config(
                "ru integration is disabled; set [ru].enabled=true".to_string(),
            ));
        }

        let mut client = if let Some(path) = &self.ru_config.ru_path {
            RuClient::with_path(PathBuf::from(path))
        } else {
            RuClient::new()
        };

        let mut ru_options = RuSyncOptions::default();
        ru_options.dry_run = options.dry_run;
        if self.ru_config.parallel > 0 {
            ru_options.parallel = Some(self.ru_config.parallel);
        }

        let result = client.sync(&ru_options)?;
        report.cloned.extend(result.cloned.clone());
        report.pulled.extend(result.pulled.clone());
        report
            .conflicts
            .extend(result.conflicts.iter().map(|c| c.repo.clone()));
        report.errors.extend(
            result
                .errors
                .iter()
                .map(|e| format!("{}: {}", e.repo, e.error)),
        );
        report.skipped.extend(result.skipped.clone());

        report.is_ru = true;
        match RuExitCode::from_code(result.exit_code) {
            RuExitCode::Ok | RuExitCode::Partial | RuExitCode::Conflicts => {
                if !options.dry_run
                    && self.ru_config.auto_index
                    && (!result.cloned.is_empty() || !result.pulled.is_empty())
                {
                    let mut changed_repos: HashSet<String> = HashSet::new();
                    changed_repos.extend(result.cloned.iter().cloned());
                    changed_repos.extend(result.pulled.iter().cloned());

                    let matches_changed = |p: &Path| {
                        p.file_name()
                            .map(|n| changed_repos.contains(&n.to_string_lossy().to_string()))
                            .unwrap_or(false)
                            || changed_repos.contains(&p.to_string_lossy().to_string())
                    };

                    let mut target_paths: Vec<PathBuf> = Vec::new();
                    for repo in &changed_repos {
                        let p = PathBuf::from(repo);
                        if p.is_dir() && !target_paths.contains(&p) {
                            target_paths.push(p);
                        }
                    }
                    for repo in &self.ru_config.skill_repos {
                        let p = PathBuf::from(repo);
                        if matches_changed(&p) && p.is_dir() && !target_paths.contains(&p) {
                            target_paths.push(p);
                        }
                    }
                    if let Ok(paths) = client.list_paths() {
                        for p in paths {
                            if matches_changed(&p) && p.is_dir() && !target_paths.contains(&p) {
                                target_paths.push(p);
                            }
                        }
                    }
                    report.changed_ru_paths = target_paths.clone();
                    if !target_paths.is_empty() {
                        match self.index_ru_repo_paths(&target_paths, options.force) {
                            Ok(index) if index.problems.is_empty() => {}
                            Ok(index) => {
                                report.errors.push(format!(
                                    "ru auto_index: {} problem(s) in SKILL.md files",
                                    index.problems.len()
                                ));
                                report.errors.extend(index.problems);
                            }
                            Err(err) => {
                                report.errors.push(format!("ru auto_index failed: {err}"));
                            }
                        }
                    }
                }
                Ok(())
            }
            RuExitCode::Interrupted => Err(MsError::Config(
                "ru sync interrupted; re-run with --resume".to_string(),
            )),
            RuExitCode::SystemError | RuExitCode::BadArgs => Err(MsError::Config(
                "ru sync failed; check ru output for details".to_string(),
            )),
        }
    }

    /// Discover and index complete skill packages under the given RU repository paths.
    /// Invalid packages and replacements of another source are reported and left out.
    /// Force permits a replacement but never bypasses package validation.
    pub fn index_ru_repo_paths(
        &mut self,
        repo_paths: &[PathBuf],
        force: bool,
    ) -> Result<RuIndexReport> {
        // Keep source ownership checks, publication, and origin recording under
        // the same lock; write_skill_packages expects its caller to hold it.
        let _lock = GlobalLock::acquire(&self.ms_root)?;
        let tx_mgr = TxManager::new(self.db.clone(), self.git.clone(), self.ms_root.clone())?;
        let mut report = RuIndexReport::default();
        let mut found: Vec<(SkillPackage, &Path, PathBuf)> = Vec::new();
        for root in repo_paths {
            if !root.exists() {
                continue;
            }
            for entry in walkdir::WalkDir::new(root).max_depth(5) {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(err) => {
                        report.problems.push(format!("{}: {err}", root.display()));
                        continue;
                    }
                };
                let path = entry.path();
                if !path.is_file()
                    || !path
                        .file_name()
                        .is_some_and(|n| n.eq_ignore_ascii_case("SKILL.md"))
                {
                    continue;
                }
                let package =
                    self.read_ru_skill(path, root, force, &mut report.problems)
                        .and_then(|package| {
                            if found.iter().any(|(other, ..)| {
                                other.spec.metadata.id == package.spec.metadata.id
                            }) {
                                return Err(MsError::ValidationFailed(format!(
                                    "another SKILL.md in this sync also has id {}",
                                    package.spec.metadata.id
                                )));
                            }
                            Ok(package)
                        });
                match package {
                    Ok(package) => found.push((package, root.as_path(), path.to_path_buf())),
                    Err(err) => report.problems.push(format!("{}: {err}", path.display())),
                }
            }
        }

        self.queue_search_refresh(
            found
                .iter()
                .map(|(package, ..)| package.spec.metadata.id.clone()),
        )?;
        {
            let packages: Vec<_> = found
                .iter()
                .map(|(package, ..)| {
                    (
                        &package.spec,
                        SkillLayer::Base,
                        Some(&package.evidence),
                        Some(&package.assets),
                    )
                })
                .collect();
            tx_mgr.write_skill_packages(&packages)?;
        }
        for (package, root, path) in found {
            self.db.record_skill_origin(
                &package.spec.metadata.id,
                &path.to_string_lossy(),
                &root.to_string_lossy(),
            )?;
            report.indexed.push(package.spec.metadata.id);
        }
        Ok(report)
    }

    fn read_ru_skill(
        &self,
        path: &Path,
        root: &Path,
        force: bool,
        problems: &mut Vec<String>,
    ) -> Result<SkillPackage> {
        crate::security::path_policy::deny_symlink_escape(path, root)?;
        let raw = std::fs::read_to_string(path)?;
        if contains_secrets(&raw) {
            warn!(path = %path.display(), "potential secret or high-entropy credential in a ru skill");
            problems.push(format!(
                "{}: potential secret or credential, indexed anyway",
                path.display()
            ));
        }

        // A malformed or stale sidecar must fail here, before the RU prepass
        // can replace a previously valid package with a markdown-only version.
        let (mut spec, evidence) = crate::core::validation::read_skill_package(path, &raw)?;
        if spec.metadata.id.is_empty() {
            if let Some(dir_name) = path.parent().and_then(|p| p.file_name()) {
                spec.metadata.id = dir_name.to_string_lossy().to_string();
            }
        }
        let id = &spec.metadata.id;
        if id.is_empty() {
            return Err(MsError::ValidationFailed(
                "no skill id in the file or its directory name".to_string(),
            ));
        }
        if self.git.skill_path(id).is_none() {
            return Err(MsError::ValidationFailed(format!(
                "skill {id} is not a valid archive path component"
            )));
        }
        if !force && self.git.skill_exists(id) && !self.db.skill_came_from(id, path)? {
            return Err(MsError::ValidationFailed(format!(
                "skill {id} already exists from another source; pass --force to replace it"
            )));
        }

        let assets = crate::core::assets::discover(path)?;
        let evidence = evidence.unwrap_or_else(|| {
            let mut index = SkillEvidenceIndex::default();
            index.coverage.total_rules = spec
                .sections
                .iter()
                .flat_map(|section| &section.blocks)
                .filter(|block| block.block_type == BlockType::Rule)
                .count();
            index
        });
        Ok(SkillPackage {
            spec,
            evidence,
            assets,
        })
    }

    fn sync_jfp_cloud(
        &mut self,
        remote: &RemoteConfig,
        options: &SyncOptions,
        report: &mut SyncReport,
    ) -> Result<()> {
        let allow_push = remote.direction.allows_push() && !options.pull_only;
        let allow_pull = remote.direction.allows_pull() && !options.push_only;
        let stored = load_remote_jfp_state(&self.ms_root, &self.config, remote)?;
        if !options.dry_run {
            if let Some((path, legacy)) = &stored.legacy_to_bind {
                // Claim the legacy checkpoint before transport or scoped-state
                // publication. A crash can then only leave a recoverable,
                // owner-bound checkpoint, never a queue another remote can adopt.
                save_jfp_cloud_state(path, legacy)?;
            }
        }
        let mut cloud_state = stored.state;

        // A one-skill resolution must inspect that skill even if an earlier
        // incremental pull passed its conflict, but must not advance or reset
        // the checkpoint belonging to the remote's full configured selection.
        let pull_checkpoint = if allow_pull && self.selected_skill.is_some() {
            Some((
                cloud_state.last_cursor.take(),
                cloud_state.last_etag.take(),
                cloud_state.selection_fingerprint.take(),
                cloud_state.last_server_time.take(),
            ))
        } else {
            None
        };

        // Get token from environment or stored JFP credentials
        let token_env = match &remote.auth {
            Some(RemoteAuth::Token { token_env, .. }) => token_env.clone(),
            _ => "JFP_CLOUD_TOKEN".to_string(),
        };
        let token = match std::env::var(&token_env) {
            Ok(t) => t,
            Err(_) if remote.auth.is_none() => crate::auth::JfpAuthClient::new()
                .and_then(|c| c.get_valid_credentials())
                .map(|creds| creds.access_token)
                .map_err(|_| {
                    MsError::Config(format!(
                        "JFP Cloud requires auth token; set {} env var or run 'ms auth login'",
                        token_env
                    ))
                })?,
            Err(_) => {
                return Err(MsError::Config(format!(
                    "JFP Cloud requires auth token; set {} env var",
                    token_env
                )));
            }
        };

        // Create device info from machine identity
        let device =
            JfpDeviceInfo::from_system(&self.machine.machine_id, &self.machine.machine_name);

        // Create client
        let base_url = if remote.url.is_empty() {
            None
        } else {
            Some(remote.url.as_str())
        };
        let mut client = JfpCloudClient::new(base_url, &token, device)?;

        // Perform handshake
        let handshake = client.handshake()?;
        info!(
            server_time = %handshake.server_time,
            protocol = %handshake.protocol_version,
            "JFP Cloud handshake successful"
        );

        // Pull changes if allowed
        if allow_pull {
            self.jfp_pull_changes(
                &mut client,
                remote,
                &mut cloud_state,
                options,
                report,
                allow_push,
            )?;
        }

        let resurrections = self.resolve_jfp_tombstones(
            remote,
            &mut cloud_state,
            options,
            report,
            allow_pull,
            allow_push,
        )?;

        // Push changes if allowed
        if allow_push && !options.pull_only {
            self.jfp_push_changes(
                &mut client,
                remote,
                &mut cloud_state,
                options,
                report,
                &resurrections,
            )?;
        }

        self.observe_scoped_jfp_result(remote, report)?;

        if let Some((cursor, etag, selection, server_time)) = pull_checkpoint {
            cloud_state.last_cursor = cursor;
            cloud_state.last_etag = etag;
            cloud_state.selection_fingerprint = selection;
            cloud_state.last_server_time = server_time;
        }

        // Save cloud state
        if !options.dry_run {
            save_jfp_cloud_state(&stored.path, &cloud_state)?;
        }

        Ok(())
    }

    fn jfp_pull_changes(
        &mut self,
        client: &mut JfpCloudClient,
        remote: &RemoteConfig,
        cloud_state: &mut JfpCloudState,
        options: &SyncOptions,
        report: &mut SyncReport,
        allow_push: bool,
    ) -> Result<()> {
        let filter = remote.skill_filter()?;
        let tx_mgr = TxManager::new(self.db.clone(), self.git.clone(), self.ms_root.clone())?;
        prepare_jfp_selection(remote, cloud_state)?;
        let mut cursor = cloud_state.last_cursor.clone();
        let mut total_pulled = 0;

        loop {
            let pull_response = client.pull_changes(
                cursor.as_deref(),
                Some(100), // Page size
                cloud_state.last_etag.as_deref(),
            )?;

            // Process skills
            for payload in &pull_response.skills {
                let skill_id = &payload.ms_skill_id;
                if !filter.matches(skill_id) {
                    report.skipped.push(skill_id.clone());
                    continue;
                }
                if let Some(deletion) = cloud_state.pending_tombstones.get(skill_id) {
                    let live_time = Self::parse_remote_updated_at(payload);
                    let deleted_at = DateTime::parse_from_rfc3339(&deletion.deleted_at)
                        .ok()
                        .map(|time| time.with_timezone(&Utc));
                    match (live_time, deleted_at) {
                        (Some(live), Some(deleted)) if live < deleted => {
                            // A scoped history replay must not forget a newer
                            // deletion just because it also returns the old base.
                            report.skipped.push(skill_id.clone());
                            continue;
                        }
                        (Some(live), Some(deleted)) if live > deleted => {}
                        _ => {
                            return Err(MsError::Config(format!(
                                "cannot order the live cloud version and held deletion of {skill_id}; both need distinct valid timestamps before either can be applied"
                            )));
                        }
                    }
                }
                // Only a demonstrably later live version supersedes a held
                // deletion. Newly received tombstones are handled after all pages.
                cloud_state.pending_tombstones.remove(skill_id);
                let local_exists = self.git.skill_exists(skill_id);

                let base_hash = self
                    .state
                    .skill_states
                    .get(skill_id)
                    .and_then(|state| state.remote_hashes.get(&remote.name))
                    .cloned();

                let local_hash = if local_exists {
                    match self.git.read_skill(skill_id) {
                        Ok(spec) => match hash_skill_spec(&spec) {
                            Ok(hash) => Some(hash),
                            Err(e) => {
                                report
                                    .errors
                                    .push(format!("Failed to hash skill {}: {}", skill_id, e));
                                None
                            }
                        },
                        Err(e) => {
                            report
                                .errors
                                .push(format!("Failed to read skill {}: {}", skill_id, e));
                            None
                        }
                    }
                } else {
                    None
                };

                if local_exists && local_hash.is_none() {
                    self.record_jfp_conflict(
                        remote,
                        skill_id,
                        None,
                        Self::parse_remote_updated_at(payload),
                    );
                    report.conflicts.push(skill_id.clone());
                    continue;
                }

                if let Some(local_hash) = &local_hash {
                    if local_hash == &payload.content_hash {
                        self.record_jfp_payload_state(remote, payload, options);
                        report.skipped.push(skill_id.clone());
                        continue;
                    }
                }

                // A full replay may include the unchanged common ancestor.
                // Preserve local edits and deletions; the push phase handles
                // those when its direction permits, rather than pulling the
                // old base over them.
                if base_hash.as_ref() == Some(&payload.content_hash) {
                    report.skipped.push(skill_id.clone());
                    continue;
                }

                let has_conflict = match base_hash.as_ref() {
                    Some(base) => {
                        // Absence after a known common version is a local
                        // deletion, and conflicts with a changed remote version.
                        local_hash.as_deref() != Some(base.as_str())
                            && payload.content_hash != *base
                    }
                    None => local_exists,
                };

                if has_conflict {
                    self.record_jfp_conflict(
                        remote,
                        skill_id,
                        local_hash.clone(),
                        Self::parse_remote_updated_at(payload),
                    );
                    if !options.force {
                        report.conflicts.push(skill_id.clone());
                        continue;
                    }

                    let mut strategy = self
                        .config
                        .conflict_strategies
                        .get(skill_id)
                        .copied()
                        .unwrap_or(self.config.sync.default_conflict_strategy);

                    if matches!(strategy, ConflictStrategy::PreferNewest) {
                        let local_time = self.local_skill_modified_at(skill_id);
                        let remote_time = Self::parse_remote_updated_at(payload);
                        strategy = if local_time >= remote_time {
                            ConflictStrategy::PreferLocal
                        } else {
                            ConflictStrategy::PreferRemote
                        };
                    }

                    match strategy {
                        ConflictStrategy::PreferLocal => {
                            if allow_push {
                                report.resolved.push(skill_id.clone());
                            } else {
                                report.conflicts.push(skill_id.clone());
                            }
                            continue;
                        }
                        ConflictStrategy::PreferRemote => {
                            self.apply_jfp_payload(
                                remote,
                                payload,
                                cloud_state,
                                options,
                                &tx_mgr,
                                report,
                            )?;
                            report.resolved.push(skill_id.clone());
                            total_pulled += 1;
                            continue;
                        }
                        ConflictStrategy::KeepBoth => {
                            let mut spec = match payload_to_skill_spec(payload) {
                                Ok(spec) => spec,
                                Err(e) => {
                                    report.errors.push(format!(
                                        "Failed to process skill {}: {}",
                                        skill_id, e
                                    ));
                                    continue;
                                }
                            };
                            let fork_id = unique_fork_id(&self.git, skill_id)?;
                            spec.metadata.id = fork_id.clone();
                            spec.metadata.name = format!("{} (cloud)", spec.metadata.name);
                            if !options.dry_run {
                                self.queue_search_refresh([fork_id.clone()])?;
                                tx_mgr.write_skill_locked(&spec)?;
                                report.changed_skill_ids.push(fork_id.clone());
                            }
                            report.forked.push(fork_id.clone());
                            report.resolved.push(skill_id.clone());

                            let fork_state = SkillSyncState {
                                skill_id: fork_id.clone(),
                                local_hash: Some(payload.content_hash.clone()),
                                remote_hashes: HashMap::new(),
                                local_modified: None,
                                remote_modified: HashMap::new(),
                                status: SkillSyncStatus::LocalOnly,
                                last_modified_by: None,
                            };
                            self.state.skill_states.insert(fork_id, fork_state);
                            continue;
                        }
                        ConflictStrategy::PreferNewest => {}
                    }
                }

                self.apply_jfp_payload(remote, payload, cloud_state, options, &tx_mgr, report)?;
                total_pulled += 1;
            }

            // Retain the deletion itself before advancing the cursor. Applying
            // it after all pages also allows a newer live payload to supersede
            // an older pending deletion.
            for tombstone in &pull_response.tombstones {
                let skill_id = &tombstone.ms_skill_id;
                if !filter.matches(skill_id) {
                    report.skipped.push(skill_id.clone());
                    continue;
                }
                cloud_state
                    .pending_tombstones
                    .insert(skill_id.clone(), tombstone.clone());
            }

            // Update cursor
            if let Some(next) = &pull_response.next_cursor {
                cursor = Some(next.value.clone());
            } else {
                cursor = None;
            }

            // Save cursor and etag
            cloud_state.last_cursor = cursor.clone();
            if let Some(etag) = &pull_response.etag {
                cloud_state.last_etag = Some(etag.clone());
            }
            cloud_state.last_server_time = Some(pull_response.server_time.clone());

            if !pull_response.has_more {
                break;
            }
        }

        info!(pulled = total_pulled, "JFP Cloud pull completed");
        Ok(())
    }

    /// Resolve remote deletions against the last common cloud version. A held
    /// tombstone also blocks ordinary uploads, including queued offline edits:
    /// otherwise the push phase could silently undo the conflict decision.
    fn resolve_jfp_tombstones(
        &mut self,
        remote: &RemoteConfig,
        cloud_state: &mut JfpCloudState,
        options: &SyncOptions,
        report: &mut SyncReport,
        allow_pull: bool,
        allow_push: bool,
    ) -> Result<HashMap<String, i64>> {
        let filter = remote.skill_filter()?;
        let mut pending: Vec<_> = cloud_state.pending_tombstones.values().cloned().collect();
        pending.sort_by(|left, right| left.ms_skill_id.cmp(&right.ms_skill_id));
        let mut resurrections = HashMap::new();
        if pending.is_empty() {
            return Ok(resurrections);
        }

        // The comparison and deletion share the writer lock. A concurrent local
        // edit must not land after the comparison and then be deleted by it.
        let _lock = if options.dry_run {
            None
        } else {
            Some(
                GlobalLock::acquire_timeout(&self.ms_root, Duration::from_secs(30))?.ok_or_else(
                    || MsError::TransactionFailed("timeout waiting for global lock".to_string()),
                )?,
            )
        };
        let tx_mgr = TxManager::new(self.db.clone(), self.git.clone(), self.ms_root.clone())?;
        if !options.dry_run {
            tx_mgr.recover()?;
        }

        for tombstone in pending {
            let id = &tombstone.ms_skill_id;
            if !filter.matches(id) {
                report.skipped.push(id.clone());
                continue;
            }

            let local = (|| -> Result<Option<(String, String, Option<DateTime<Utc>>)>> {
                self.git.require_clean_skill_package(id)?;
                if !self.git.skill_exists(id) {
                    if self.db.get_skill(id)?.is_some() {
                        return Err(MsError::ValidationFailed(format!(
                            "skill {id} is indexed but its archived specification is missing"
                        )));
                    }
                    return Ok(None);
                }
                let package = SkillPackage::read(&self.git, id)?;
                Ok(Some((
                    hash_skill_spec(&package.spec)?,
                    package.hash()?,
                    self.local_skill_modified_at(id),
                )))
            })();
            let local = match local {
                Ok(local) => local,
                Err(error) => {
                    self.record_jfp_delete_conflict(remote, &tombstone, None);
                    report.conflicts.push(id.clone());
                    report.held_deletions.push(format!("{id} (local copy)"));
                    report.errors.push(format!(
                        "cloud deletion of {id} is held because its local package cannot be read safely: {error}"
                    ));
                    continue;
                }
            };
            let Some((local_hash, local_package_hash, local_modified)) = local else {
                self.accept_jfp_deletion(remote, cloud_state, id);
                report.skipped.push(id.clone());
                continue;
            };

            let base_hash = self
                .state
                .skill_states
                .get(id)
                .and_then(|state| state.remote_hashes.get(&remote.name));
            // A spec-only cloud base cannot authorize deleting local companion
            // or evidence edits. Older checkpoints without a package baseline
            // also require an explicit resolution before losing that content.
            let conflict = base_hash != Some(&local_hash)
                || cloud_state.local_package_hashes.get(id) != Some(&local_package_hash);
            let mut take_remote = !conflict && allow_pull;
            if conflict {
                self.record_jfp_delete_conflict(remote, &tombstone, Some(local_hash));
                if options.force {
                    let strategy = self
                        .config
                        .conflict_strategies
                        .get(id)
                        .copied()
                        .unwrap_or(self.config.sync.default_conflict_strategy);
                    let prefer_remote = match strategy {
                        ConflictStrategy::PreferRemote => Some(true),
                        ConflictStrategy::PreferLocal | ConflictStrategy::KeepBoth => Some(false),
                        ConflictStrategy::PreferNewest => {
                            let deleted_at = DateTime::parse_from_rfc3339(&tombstone.deleted_at)
                                .ok()
                                .map(|time| time.with_timezone(&Utc));
                            match (local_modified, deleted_at) {
                                (Some(local), Some(remote)) => Some(remote > local),
                                _ => {
                                    report.errors.push(format!(
                                        "cannot choose the newest version of {id}: local modification or cloud deletion time is unavailable"
                                    ));
                                    None
                                }
                            }
                        }
                    };
                    if prefer_remote == Some(true) {
                        take_remote = allow_pull;
                    } else if prefer_remote == Some(false)
                        && allow_push
                        && (strategy != ConflictStrategy::KeepBoth || allow_pull)
                    {
                        if let Some(revision) = tombstone.revision_id {
                            // Keep the tombstone until the server acknowledges
                            // a compare-and-swap against this deletion revision.
                            resurrections.insert(id.clone(), revision);
                        } else {
                            report.errors.push(format!(
                                "cannot restore {id} to cloud: its deletion has no revision ID for a safe conditional push"
                            ));
                        }
                    }
                }
            }

            if take_remote {
                if !options.dry_run {
                    self.queue_search_refresh([id.clone()])?;
                    tx_mgr.delete_skill_unlocked(id)?;
                    report.changed_skill_ids.push(id.clone());
                }
                self.accept_jfp_deletion(remote, cloud_state, id);
                report.pulled.push(format!("{id} (deleted)"));
                if conflict {
                    report.resolved.push(id.clone());
                }
            } else if conflict && !resurrections.contains_key(id) {
                report.conflicts.push(id.clone());
            } else if !conflict {
                report.skipped.push(id.clone());
            }
        }
        Ok(resurrections)
    }

    fn record_jfp_delete_conflict(
        &mut self,
        remote: &RemoteConfig,
        tombstone: &JfpSkillTombstone,
        local_hash: Option<String>,
    ) {
        self.record_jfp_conflict(
            remote,
            &tombstone.ms_skill_id,
            local_hash,
            DateTime::parse_from_rfc3339(&tombstone.deleted_at)
                .ok()
                .map(|time| time.with_timezone(&Utc)),
        );
    }

    fn record_jfp_conflict(
        &mut self,
        remote: &RemoteConfig,
        skill_id: &str,
        local_hash: Option<String>,
        remote_modified: Option<DateTime<Utc>>,
    ) {
        let local_modified = self.local_skill_modified_at(skill_id);
        let entry = self
            .state
            .skill_states
            .entry(skill_id.to_string())
            .or_insert_with(|| SkillSyncState {
                skill_id: skill_id.to_string(),
                local_hash: None,
                remote_hashes: HashMap::new(),
                local_modified: None,
                remote_modified: HashMap::new(),
                status: SkillSyncStatus::Conflict,
                last_modified_by: None,
            });
        entry.local_hash = local_hash;
        entry.local_modified = local_modified;
        if let Some(remote_modified) = remote_modified {
            entry
                .remote_modified
                .insert(remote.name.clone(), remote_modified);
        }
        entry.status = SkillSyncStatus::Conflict;
    }

    fn accept_jfp_deletion(
        &mut self,
        remote: &RemoteConfig,
        cloud_state: &mut JfpCloudState,
        id: &str,
    ) {
        cloud_state.pending_tombstones.remove(id);
        cloud_state.skill_revisions.remove(id);
        cloud_state.local_package_hashes.remove(id);
        cloud_state
            .pending_queue
            .retain(|change| change.skill_id != id);
        if let Some(mut entry) = self.state.skill_states.remove(id) {
            entry.remote_hashes.remove(&remote.name);
            entry.remote_modified.remove(&remote.name);
            entry.local_hash = None;
            entry.local_modified = None;
            // Other remotes still need to observe this local deletion.
            if !entry.remote_hashes.is_empty() {
                entry.status = SkillSyncStatus::LocalAhead;
                self.state.skill_states.insert(id.to_string(), entry);
            }
        }
    }

    fn jfp_push_changes(
        &mut self,
        client: &mut JfpCloudClient,
        remote: &RemoteConfig,
        cloud_state: &mut JfpCloudState,
        options: &SyncOptions,
        report: &mut SyncReport,
        resurrections: &HashMap<String, i64>,
    ) -> Result<()> {
        let filter = remote.skill_filter()?;
        // Collect skills that need pushing (including queued offline changes)
        let mut push_items: Vec<PushItemTuple> = Vec::new();
        let mut next_pending: Vec<JfpPendingChange> = Vec::new();
        let mut queued_deletions = Vec::new();
        let mut hold_deletions = !report.errors.is_empty();

        let queued = if options.dry_run {
            cloud_state.pending_queue.clone()
        } else {
            std::mem::take(&mut cloud_state.pending_queue)
        };
        let mut queued_ids = HashSet::new();

        for mut pending in queued {
            queued_ids.insert(pending.skill_id.clone());
            if !filter.matches(&pending.skill_id) {
                // Excluding a skill pauses its queued work; it does not discard
                // edits or send a queued deletion behind the user's back.
                report.skipped.push(pending.skill_id.clone());
                next_pending.push(pending);
                continue;
            }
            if report.conflicts.contains(&pending.skill_id) {
                report.skipped.push(pending.skill_id.clone());
                next_pending.push(pending);
                continue;
            }
            if cloud_state
                .pending_tombstones
                .contains_key(&pending.skill_id)
            {
                if let Some(revision) = resurrections.get(&pending.skill_id) {
                    pending.change_type = JfpChangeType::Update;
                    pending.base_revision_id = Some(*revision);
                } else {
                    report.skipped.push(pending.skill_id.clone());
                    next_pending.push(pending);
                    continue;
                }
            }

            let (item, package_hash) = match pending.change_type {
                JfpChangeType::Delete => {
                    // Other selected inputs may still fail to read. Defer all
                    // deletions until that safety decision is known.
                    queued_deletions.push(pending);
                    continue;
                }
                JfpChangeType::Create | JfpChangeType::Update => {
                    let package = match self
                        .git
                        .require_clean_skill_package(&pending.skill_id)
                        .and_then(|()| SkillPackage::read(&self.git, &pending.skill_id))
                    {
                        Ok(package) => package,
                        Err(e) => {
                            report.errors.push(format!(
                                "Failed to read queued skill {}: {}",
                                pending.skill_id, e
                            ));
                            hold_deletions = true;
                            next_pending.push(pending);
                            continue;
                        }
                    };
                    match create_push_item(&package.spec, pending.base_revision_id, false) {
                        Ok(item) => (item, package.hash()?),
                        Err(e) => {
                            report.errors.push(format!(
                                "Failed to create queued push item for {}: {}",
                                pending.skill_id, e
                            ));
                            hold_deletions = true;
                            next_pending.push(pending);
                            continue;
                        }
                    }
                }
            };

            push_items.push((
                pending.skill_id.clone(),
                item,
                pending.change_type,
                pending.base_revision_id,
                true,
                Some(package_hash),
            ));
        }

        let skill_ids: Vec<_> = self
            .git
            .list_skill_ids()?
            .into_iter()
            .filter(|id| filter.matches(id))
            .collect();
        let skill_ids_set: HashSet<String> = skill_ids.iter().cloned().collect();

        for skill_id in &skill_ids {
            if queued_ids.contains(skill_id) {
                continue;
            }
            if report.conflicts.contains(skill_id) {
                report.skipped.push(skill_id.clone());
                continue;
            }
            if cloud_state.pending_tombstones.contains_key(skill_id)
                && !resurrections.contains_key(skill_id)
            {
                report.skipped.push(skill_id.clone());
                continue;
            }

            // Check if skill has changed since last sync
            let local_state = self.state.skill_states.get(skill_id);
            let base_revision = resurrections
                .get(skill_id)
                .or_else(|| cloud_state.skill_revisions.get(skill_id))
                .copied();

            // Keep the complete committed snapshot used for this request. A
            // later edit must not become acknowledged just because it lands
            // before the HTTP response returns.
            let package = match self
                .git
                .require_clean_skill_package(skill_id)
                .and_then(|()| SkillPackage::read(&self.git, skill_id))
            {
                Ok(package) => package,
                Err(e) => {
                    report
                        .errors
                        .push(format!("Failed to read skill {}: {}", skill_id, e));
                    hold_deletions = true;
                    continue;
                }
            };
            // Create hash and check if changed
            let current_hash = hash_skill_spec(&package.spec)?;

            // Check against remote hash in state
            let remote_hash = local_state
                .and_then(|s| s.remote_hashes.get(&remote.name))
                .map(|h| h.as_str());

            if remote_hash == Some(&current_hash) && !resurrections.contains_key(skill_id) {
                // Already synced
                report.skipped.push(skill_id.clone());
                continue;
            }

            // Create push item
            match create_push_item(&package.spec, base_revision, false) {
                Ok(item) => push_items.push((
                    skill_id.clone(),
                    item,
                    if base_revision.is_some() {
                        JfpChangeType::Update
                    } else {
                        JfpChangeType::Create
                    },
                    base_revision,
                    false,
                    Some(package.hash()?),
                )),
                Err(e) => {
                    report.errors.push(format!(
                        "Failed to create push item for {}: {}",
                        skill_id, e
                    ));
                    hold_deletions = true;
                }
            }
        }

        for pending in queued_deletions {
            if hold_deletions {
                report
                    .held_deletions
                    .push(format!("{} (remote copy)", pending.skill_id));
                next_pending.push(pending);
                continue;
            }
            let item = JfpPushItem {
                ms_skill_id: pending.skill_id.clone(),
                content_hash: pending.content_hash,
                base_revision_id: pending.base_revision_id,
                spec: None,
                skill_md: None,
                deleted: Some(true),
            };
            push_items.push((
                pending.skill_id,
                item,
                JfpChangeType::Delete,
                pending.base_revision_id,
                true,
                None,
            ));
        }

        // Detect locally deleted skills that were previously synced with this JFP Cloud remote
        let mut previously_synced_ids: HashSet<String> =
            cloud_state.skill_revisions.keys().cloned().collect();
        for (id, st) in &self.state.skill_states {
            if st.remote_hashes.contains_key(&remote.name) {
                previously_synced_ids.insert(id.clone());
            }
        }

        let mut deleted_ids: Vec<String> = previously_synced_ids
            .into_iter()
            .filter(|id| {
                filter.matches(id)
                    && !skill_ids_set.contains(id)
                    && !queued_ids.contains(id)
                    && !report.conflicts.contains(id)
            })
            .collect();
        deleted_ids.sort();

        if hold_deletions {
            report.held_deletions.extend(
                std::mem::take(&mut deleted_ids)
                    .into_iter()
                    .map(|id| format!("{id} (remote copy)")),
            );
        }
        if skill_ids.is_empty() && !deleted_ids.is_empty() && !options.force {
            return Err(MsError::Config(format!(
                "the local archive is empty, so this sync would delete {} skill(s) from remote \
                 {}; check the archive, or pass --force to delete them",
                deleted_ids.len(),
                remote.name
            )));
        }

        for skill_id in deleted_ids {
            let base_revision = cloud_state.skill_revisions.get(&skill_id).copied();
            let content_hash = self
                .state
                .skill_states
                .get(&skill_id)
                .and_then(|s| {
                    s.remote_hashes
                        .get(&remote.name)
                        .cloned()
                        .or_else(|| s.local_hash.clone())
                })
                .unwrap_or_default();
            let item = JfpPushItem {
                ms_skill_id: skill_id.clone(),
                content_hash,
                base_revision_id: base_revision,
                spec: None,
                skill_md: None,
                deleted: Some(true),
            };
            push_items.push((
                skill_id,
                item,
                JfpChangeType::Delete,
                base_revision,
                false,
                None,
            ));
        }

        if push_items.is_empty() {
            if !options.dry_run {
                cloud_state.pending_queue = next_pending;
            }
            return Ok(());
        }

        // Push in batches of 50
        const BATCH_SIZE: usize = 50;
        for chunk in push_items.chunks(BATCH_SIZE) {
            let items: Vec<JfpPushItem> = chunk
                .iter()
                .map(|(_, item, _, _, _, _): &PushItemTuple| item.clone())
                .collect();
            let push_results = match client.push_changes(items, options.dry_run).and_then(|response| {
                let result_count = response.results.len();
                let results: HashMap<_, _> = response
                    .results
                    .into_iter()
                    .map(|result| (result.ms_skill_id.clone(), result))
                    .collect();
                let submitted_ids: HashSet<_> =
                    chunk.iter().map(|entry| entry.0.as_str()).collect();
                if result_count != chunk.len()
                    || results.len() != chunk.len()
                    || submitted_ids.len() != chunk.len()
                    || chunk.iter().any(|(id, item, _, _, _, _)| {
                        results.get(id).is_none_or(|result| {
                            matches!(result.status, JfpPushStatus::Applied | JfpPushStatus::Skipped)
                                && result
                                    .content_hash
                                    .as_deref()
                                    .is_some_and(|hash| hash != item.content_hash.as_str())
                        })
                    })
                {
                    return Err(MsError::Config(
                        "JFP Cloud returned incomplete, duplicate, or mismatched push acknowledgments".to_string(),
                    ));
                }
                Ok(results)
            }) {
                Ok(results) => results,
                Err(err) => {
                    report
                        .errors
                        .push(format!("JFP Cloud push failed: {}", err));
                    if !options.dry_run {
                        for entry in chunk {
                            let (skill_id, item, change_type, base_revision_id, _, _):
                                &PushItemTuple = entry;
                            next_pending.push(JfpPendingChange {
                                skill_id: skill_id.clone(),
                                change_type: *change_type,
                                content_hash: item.content_hash.clone(),
                                queued_at: Utc::now().to_rfc3339(),
                                base_revision_id: *base_revision_id,
                            });
                        }
                    }
                    continue;
                }
            };

            // Only a complete, validated response can acknowledge package
            // snapshots. Correlate by ID because response order may differ.
            for entry in chunk {
                let (skill_id, item, change_type, base_revision_id, _from_queue, package_hash):
                    &PushItemTuple = entry;
                let result = push_results.get(skill_id).ok_or_else(|| {
                    MsError::Config(format!(
                        "missing validated cloud acknowledgment for {skill_id}"
                    ))
                })?;
                match result.status {
                    JfpPushStatus::Applied => {
                        if *change_type == JfpChangeType::Delete {
                            report.pushed.push(format!("{} (deleted)", skill_id));
                            cloud_state.skill_revisions.remove(skill_id);
                            cloud_state.local_package_hashes.remove(skill_id);
                            if let Some(mut state_entry) = self.state.skill_states.remove(skill_id)
                            {
                                state_entry.remote_hashes.remove(&remote.name);
                                state_entry.local_hash = None;
                                if !state_entry.remote_hashes.is_empty() {
                                    self.state
                                        .skill_states
                                        .insert(skill_id.clone(), state_entry);
                                }
                            }
                        } else {
                            report.pushed.push(skill_id.clone());
                            if !options.dry_run {
                                if let Some(package_hash) = package_hash {
                                    cloud_state
                                        .local_package_hashes
                                        .insert(skill_id.clone(), package_hash.clone());
                                } else {
                                    cloud_state.local_package_hashes.remove(skill_id);
                                }
                            }

                            if resurrections.contains_key(skill_id) {
                                cloud_state.pending_tombstones.remove(skill_id);
                                // The prior revision names the deleted content,
                                // not the just-accepted resurrection.
                                cloud_state.skill_revisions.remove(skill_id);
                                report.resolved.push(skill_id.clone());
                            }

                            // Update revision tracking
                            if let Some(rev) = result.revision_id {
                                cloud_state.skill_revisions.insert(skill_id.clone(), rev);
                            }

                            let mut state_entry = self
                                .state
                                .skill_states
                                .get(skill_id)
                                .cloned()
                                .unwrap_or_else(|| SkillSyncState {
                                    skill_id: skill_id.clone(),
                                    local_hash: None,
                                    remote_hashes: HashMap::new(),
                                    local_modified: None,
                                    remote_modified: HashMap::new(),
                                    status: SkillSyncStatus::Synced,
                                    last_modified_by: None,
                                });

                            state_entry.local_hash = Some(item.content_hash.clone());
                            state_entry
                                .remote_hashes
                                .insert(remote.name.clone(), item.content_hash.clone());
                            state_entry.status = SkillSyncStatus::Synced;
                            self.state
                                .skill_states
                                .insert(skill_id.clone(), state_entry);
                        }
                    }
                    JfpPushStatus::Skipped => {
                        report.skipped.push(skill_id.clone());
                        if resurrections.contains_key(skill_id) {
                            // A skipped upload is not an acknowledgement that
                            // this deletion was replaced by our local version.
                            report.conflicts.push(skill_id.clone());
                        }
                    }
                    JfpPushStatus::Conflict => {
                        report.conflicts.push(skill_id.clone());
                        if let Some(conflict) = &result.conflict {
                            let reason_label = match conflict.reason {
                                crate::sync::jfp::JfpConflictReason::BaseRevisionMismatch => {
                                    "base_revision_mismatch"
                                }
                                crate::sync::jfp::JfpConflictReason::ContentConflict => {
                                    "content_conflict"
                                }
                            };
                            warn!(
                                skill_id = %skill_id,
                                reason = reason_label,
                                "Push conflict detected"
                            );
                        }
                    }
                    JfpPushStatus::Rejected => {
                        let error_msg = result.error.as_deref().unwrap_or("Unknown error");
                        report.errors.push(format!("{}: {}", skill_id, error_msg));
                    }
                }

                if matches!(
                    result.status,
                    JfpPushStatus::Conflict | JfpPushStatus::Rejected
                ) && !options.dry_run
                {
                    // Do not requeue conflicts or rejected items.
                    continue;
                }

                if matches!(result.status, JfpPushStatus::Skipped) && !options.dry_run {
                    // Treat skipped items as synced; no requeue.
                    let _ = (change_type, base_revision_id);
                }
            }
        }

        if !options.dry_run {
            cloud_state.pending_queue = next_pending;
        }

        Ok(())
    }

    fn apply_jfp_payload(
        &mut self,
        remote: &RemoteConfig,
        payload: &JfpSkillPayload,
        cloud_state: &mut JfpCloudState,
        options: &SyncOptions,
        tx_mgr: &TxManager,
        report: &mut SyncReport,
    ) -> Result<()> {
        let skill_id = &payload.ms_skill_id;
        let spec = payload_to_skill_spec(payload)?;

        if !options.dry_run {
            // Bind the checkpoint to the exact published package while the
            // writer lock excludes a subsequent companion or evidence edit.
            let _lock = GlobalLock::acquire_timeout(&self.ms_root, Duration::from_secs(30))?
                .ok_or_else(|| {
                    MsError::TransactionFailed("timeout waiting for global lock".to_string())
                })?;
            tx_mgr.recover()?;
            self.git.require_clean_skill_package(skill_id)?;
            self.queue_search_refresh([spec.metadata.id.clone()])?;
            tx_mgr.write_skill_with_layer(&spec, SkillLayer::Project)?;
            report.changed_skill_ids.push(skill_id.clone());
            cloud_state.local_package_hashes.insert(
                skill_id.clone(),
                SkillPackage::read(&self.git, skill_id)?.hash()?,
            );
        }
        report.pulled.push(skill_id.clone());

        self.record_jfp_payload_state(remote, payload, options);
        Ok(())
    }

    fn record_jfp_payload_state(
        &mut self,
        remote: &RemoteConfig,
        payload: &JfpSkillPayload,
        options: &SyncOptions,
    ) {
        // Equal/history replay can establish the spec relationship, but cannot
        // acknowledge local companions or initialize a missing package base.
        let skill_id = &payload.ms_skill_id;
        let remote_time = Self::parse_remote_updated_at(payload);

        let mut state_entry = self
            .state
            .skill_states
            .get(skill_id)
            .cloned()
            .unwrap_or_else(|| SkillSyncState {
                skill_id: skill_id.clone(),
                local_hash: None,
                remote_hashes: HashMap::new(),
                local_modified: None,
                remote_modified: HashMap::new(),
                status: SkillSyncStatus::Synced,
                last_modified_by: None,
            });
        state_entry.local_hash = Some(payload.content_hash.clone());
        state_entry
            .remote_hashes
            .insert(remote.name.clone(), payload.content_hash.clone());
        if let Some(remote_time) = remote_time {
            state_entry
                .remote_modified
                .insert(remote.name.clone(), remote_time);
        }
        if !options.dry_run {
            state_entry.local_modified = self.local_skill_modified_at(skill_id);
        }
        state_entry.status = SkillSyncStatus::Synced;
        self.state
            .skill_states
            .insert(skill_id.clone(), state_entry);
    }

    /// A scoped pull may return no events. Distinguish a known unchanged target
    /// from local work that its direction or the server did not let us apply.
    fn observe_scoped_jfp_result(
        &mut self,
        remote: &RemoteConfig,
        report: &mut SyncReport,
    ) -> Result<()> {
        let Some(id) = self.selected_skill.clone() else {
            return Ok(());
        };
        let deleted = format!("{id} (deleted)");
        if report.conflicts.contains(&id)
            || report.pulled.contains(&id)
            || report.pulled.contains(&deleted)
            || report.pushed.contains(&id)
            || report.pushed.contains(&deleted)
        {
            return Ok(());
        }
        // A configured choice alone is not an acknowledgement from the server.
        report.resolved.retain(|resolved| resolved != &id);
        self.git.require_clean_skill_package(&id)?;
        let local_hash = if self.git.skill_exists(&id) {
            Some(hash_skill_spec(&SkillPackage::read(&self.git, &id)?.spec)?)
        } else {
            None
        };
        let base_hash = self
            .state
            .skill_states
            .get(&id)
            .and_then(|state| state.remote_hashes.get(&remote.name))
            .cloned();
        if local_hash.is_none() && base_hash.is_none() {
            // A missing target stays unobserved unless the tombstone path
            // already reported that both sides accepted its absence.
            return Ok(());
        }
        if local_hash.is_some() && local_hash == base_hash {
            if !report.skipped.contains(&id) {
                report.skipped.push(id);
            }
            return Ok(());
        }

        self.record_jfp_conflict(remote, &id, local_hash, None);
        report.conflicts.push(id);
        Ok(())
    }

    fn local_skill_modified_at(&self, skill_id: &str) -> Option<DateTime<Utc>> {
        let skill_path = self.git.skill_path(skill_id)?;
        let spec_path = skill_path.join("skill.spec.json");
        let metadata = std::fs::metadata(&spec_path).ok()?;
        let modified = metadata.modified().ok()?;
        Some(DateTime::<Utc>::from(modified))
    }

    fn parse_remote_updated_at(payload: &JfpSkillPayload) -> Option<DateTime<Utc>> {
        payload
            .updated_at
            .as_ref()
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            .map(|dt| dt.with_timezone(&Utc))
    }

    fn sync_with_archive(
        &mut self,
        remote: &RemoteConfig,
        options: &SyncOptions,
        report: &mut SyncReport,
        remote_git: &GitArchive,
    ) -> Result<()> {
        let filter = remote.skill_filter()?;
        let allow_push = remote.direction.allows_push() && !options.pull_only;
        let allow_pull = remote.direction.allows_pull() && !options.push_only;
        let git_auth = if remote.remote_type == RemoteType::Git {
            Some(resolve_auth(remote)?)
        } else {
            None
        };
        let mut needs_git_push = false;
        // A Git working copy is a proposal until the upstream accepts its
        // branch update. queue_search_refresh can save state during this loop;
        // it must never persist a base that has not been pushed successfully.
        let mut git_state_updates = HashMap::new();

        let (local_map, local_errors) = self.snapshot_archive(self.git.as_ref(), &filter)?;
        let (remote_map, remote_errors) = self.snapshot_archive(remote_git, &filter)?;

        // A skill that could not be read is missing from its snapshot, which looks exactly
        // like a deletion, so a sync with any read error deletes nothing.
        let hold_deletions = !local_errors.is_empty() || !remote_errors.is_empty();
        report.errors.extend(local_errors.values().cloned());
        report.errors.extend(remote_errors.values().cloned());

        let mut all_ids = HashSet::new();
        all_ids.extend(local_map.keys().cloned());
        all_ids.extend(remote_map.keys().cloned());
        for (id, st) in &self.state.skill_states {
            if filter.matches(id) && st.remote_hashes.contains_key(&remote.name) {
                all_ids.insert(id.clone());
            }
        }

        if !hold_deletions && !options.force {
            let mut local_deletes = 0;
            let mut remote_deletes = 0;
            for id in &all_ids {
                let (local, remote_snap) = (local_map.get(id), remote_map.get(id));
                let base_hash = self.state.skill_states.get(id).and_then(|state| {
                    state
                        .remote_hashes
                        .get(&remote.name)
                        .map(std::string::String::as_str)
                });
                let status = determine_sync_status(local, remote_snap, base_hash);
                if local.is_some() != remote_snap.is_some()
                    && deletes_missing_side(&status, allow_push, allow_pull, options)
                {
                    if local.is_some() {
                        local_deletes += 1;
                    } else {
                        remote_deletes += 1;
                    }
                }
            }
            if remote_map.is_empty() && local_deletes > 0 {
                return Err(MsError::Config(format!(
                    "remote {} is empty, so this sync would delete {local_deletes} local \
                     skill(s) synced with it; check the remote, or pass --force to delete them",
                    remote.name
                )));
            }
            if local_map.is_empty() && remote_deletes > 0 {
                return Err(MsError::Config(format!(
                    "the local archive is empty, so this sync would delete {remote_deletes} \
                     skill(s) from remote {}; check the archive, or pass --force to delete them",
                    remote.name
                )));
            }
        }

        let tx_mgr = TxManager::new(self.db.clone(), self.git.clone(), self.ms_root.clone())?;

        for id in all_ids {
            let local = local_map.get(&id);
            let remote_snap = remote_map.get(&id);

            let base_hash = self.state.skill_states.get(&id).and_then(|state| {
                state
                    .remote_hashes
                    .get(&remote.name)
                    .map(std::string::String::as_str)
            });

            let status = determine_sync_status(local, remote_snap, base_hash);

            if hold_deletions
                && local.is_some() != remote_snap.is_some()
                && deletes_missing_side(&status, allow_push, allow_pull, options)
            {
                // Leave the sync state alone, so a clean sync can still decide this one.
                let copy = if local.is_some() { "local" } else { "remote" };
                report.held_deletions.push(format!("{id} ({copy} copy)"));
                continue;
            }

            // An unreadable package is not absent. Never overwrite its remaining data.
            if local_errors.contains_key(&id) || remote_errors.contains_key(&id) {
                report.skipped.push(id);
                continue;
            }

            let mut final_status = status.clone();
            let mut effective_local_hash = local.map(|s| s.hash.clone());
            let mut effective_remote_hash = remote_snap.map(|s| s.hash.clone());

            match status {
                SkillSyncStatus::Synced => {
                    report.skipped.push(id.clone());
                }
                SkillSyncStatus::LocalAhead | SkillSyncStatus::LocalOnly => {
                    if allow_push {
                        if let Some(l) = local {
                            if !options.dry_run {
                                let package = SkillPackage::read_snapshot(&self.git, l)?;
                                SkillPackage::check_destination(remote_git, &id, remote_snap)?;
                                package.write_archive(remote_git)?;
                                if remote.remote_type == RemoteType::Git {
                                    needs_git_push = true;
                                }
                            }
                            effective_remote_hash = Some(l.hash.clone());
                            report.pushed.push(id.clone());
                        } else {
                            // Local deletion propagating to remote
                            if !options.dry_run && remote_snap.is_some() {
                                remote_git.delete_skill(&id)?;
                                if remote.remote_type == RemoteType::Git {
                                    needs_git_push = true;
                                }
                            }
                            effective_remote_hash = None;
                            report.pushed.push(format!("{id} (deleted)"));
                        }
                        final_status = SkillSyncStatus::Synced;
                    } else {
                        report.skipped.push(id.clone());
                    }
                }
                SkillSyncStatus::RemoteAhead | SkillSyncStatus::RemoteOnly => {
                    if allow_pull {
                        if let Some(r) = remote_snap {
                            if !options.dry_run {
                                let package = SkillPackage::read_snapshot(remote_git, r)?;
                                self.write_local_package(&package, local, &tx_mgr)?;
                                report.changed_skill_ids.push(id.clone());
                            }
                            effective_local_hash = Some(r.hash.clone());
                            report.pulled.push(id.clone());
                        } else {
                            // Remote deletion propagating to local
                            if !options.dry_run && local.is_some() {
                                self.queue_search_refresh([id.clone()])?;
                                tx_mgr.delete_skill_locked(&id)?;
                                report.changed_skill_ids.push(id.clone());
                            }
                            effective_local_hash = None;
                            report.pulled.push(format!("{id} (deleted)"));
                        }
                        final_status = SkillSyncStatus::Synced;
                    } else {
                        report.skipped.push(id.clone());
                    }
                }
                SkillSyncStatus::Diverged | SkillSyncStatus::Conflict => {
                    if options.force {
                        let strategy = self
                            .config
                            .conflict_strategies
                            .get(&id)
                            .copied()
                            .unwrap_or(self.config.sync.default_conflict_strategy);
                        final_status = self.apply_conflict_strategy(
                            &id,
                            local,
                            remote_snap,
                            remote_git,
                            allow_push,
                            allow_pull,
                            options,
                            &tx_mgr,
                            report,
                            strategy,
                            remote.remote_type == RemoteType::Git,
                            &mut needs_git_push,
                        )?;
                        if final_status == SkillSyncStatus::Synced {
                            match strategy {
                                ConflictStrategy::PreferLocal => {
                                    effective_remote_hash = effective_local_hash.clone();
                                }
                                ConflictStrategy::PreferRemote => {
                                    effective_local_hash = effective_remote_hash.clone();
                                }
                                ConflictStrategy::PreferNewest => {
                                    if local.map(|s| s.modified) >= remote_snap.map(|s| s.modified)
                                    {
                                        effective_remote_hash = effective_local_hash.clone();
                                    } else {
                                        effective_local_hash = effective_remote_hash.clone();
                                    }
                                }
                                ConflictStrategy::KeepBoth => {
                                    effective_remote_hash = effective_local_hash.clone();
                                }
                            }
                            report.resolved.push(id.clone());
                        }
                    } else {
                        report.conflicts.push(id.clone());
                        final_status = SkillSyncStatus::Conflict;
                    }
                }
            }

            if options.dry_run {
                continue;
            }
            let changes_remote = effective_remote_hash.as_deref()
                != remote_snap.map(|snapshot| snapshot.hash.as_str());
            let existing = self.state.skill_states.get(&id);
            let mut remote_hashes = existing
                .map(|entry| entry.remote_hashes.clone())
                .unwrap_or_default();
            let mut remote_modified = existing
                .map(|entry| entry.remote_modified.clone())
                .unwrap_or_default();

            // Only update the base hash if we are fully synchronized.
            // Otherwise, we must preserve the last known common ancestor to correctly
            // detect future conflicts/directions.
            if final_status == SkillSyncStatus::Synced {
                if let Some(ref r_hash) = effective_remote_hash {
                    remote_hashes.insert(remote.name.clone(), r_hash.clone());
                } else {
                    remote_hashes.remove(&remote.name);
                }
            }

            // Always update modification times for info/display
            if let Some(snap) = remote_snap {
                remote_modified.insert(remote.name.clone(), snap.modified);
            } else {
                remote_modified.remove(&remote.name);
            }

            let state_entry = if effective_local_hash.is_none() && remote_hashes.is_empty() {
                None
            } else {
                let canonical_id = local.map_or_else(
                    || remote_snap.map_or_else(|| id.clone(), |s| s.id.clone()),
                    |s| s.id.clone(),
                );
                Some(SkillSyncState {
                    skill_id: canonical_id,
                    local_hash: effective_local_hash,
                    remote_hashes,
                    local_modified: local.map(|s| s.modified),
                    remote_modified,
                    status: final_status,
                    last_modified_by: existing.and_then(|entry| entry.last_modified_by.clone()),
                })
            };
            if remote.remote_type == RemoteType::Git && changes_remote {
                git_state_updates.insert(id, state_entry);
            } else if let Some(state_entry) = state_entry {
                // Completed pulls and observations of equal packages already
                // have a real upstream base, even if another upload fails.
                self.state.skill_states.insert(id, state_entry);
            } else {
                self.state.skill_states.remove(&id);
            }
        }

        if needs_git_push && !options.dry_run {
            if let Some(auth) = git_auth.as_ref() {
                push_git_repo(
                    remote_git.repo(),
                    &remote.url,
                    remote.branch.as_deref(),
                    auth,
                )?;
            }
        }

        if !options.dry_run {
            for (id, state_entry) in git_state_updates {
                if let Some(state_entry) = state_entry {
                    self.state.skill_states.insert(id, state_entry);
                } else {
                    self.state.skill_states.remove(&id);
                }
            }
        }

        Ok(())
    }

    fn sync_git(
        &mut self,
        remote: &RemoteConfig,
        options: &SyncOptions,
        report: &mut SyncReport,
    ) -> Result<()> {
        let (remote_git, staging) = open_git_remote(remote, &self.ms_root)?;
        let result = self.sync_with_archive(remote, options, report, &remote_git);
        drop(remote_git);
        drop(staging);
        result
    }

    fn write_local_package(
        &mut self,
        package: &SkillPackage,
        expected: Option<&SkillSnapshot>,
        tx_mgr: &TxManager,
    ) -> Result<()> {
        let _lock = GlobalLock::acquire_timeout(&self.ms_root, Duration::from_secs(30))?
            .ok_or_else(|| {
                MsError::TransactionFailed("timeout waiting for global lock".to_string())
            })?;
        SkillPackage::check_destination(&self.git, &package.spec.metadata.id, expected)?;
        let layer = self
            .db
            .get_skill(&package.spec.metadata.id)?
            .map(|record| match record.source_layer.as_str() {
                "base" => SkillLayer::Base,
                "org" => SkillLayer::Org,
                "user" => SkillLayer::User,
                _ => SkillLayer::Project,
            })
            .unwrap_or(SkillLayer::Project);
        self.queue_search_refresh([package.spec.metadata.id.clone()])?;
        tx_mgr.write_skill_packages(&[(
            &package.spec,
            layer,
            Some(&package.evidence),
            Some(&package.assets),
        )])
    }

    fn apply_conflict_strategy(
        &mut self,
        id: &str,
        local: Option<&SkillSnapshot>,
        remote_snap: Option<&SkillSnapshot>,
        remote_git: &GitArchive,
        allow_push: bool,
        allow_pull: bool,
        options: &SyncOptions,
        tx_mgr: &TxManager,
        report: &mut SyncReport,
        strategy: ConflictStrategy,
        remote_is_git: bool,
        needs_git_push: &mut bool,
    ) -> Result<SkillSyncStatus> {
        match strategy {
            ConflictStrategy::PreferLocal => {
                if allow_push {
                    if let Some(snapshot) = local {
                        if !options.dry_run {
                            let package = SkillPackage::read_snapshot(&self.git, snapshot)?;
                            SkillPackage::check_destination(remote_git, id, remote_snap)?;
                            package.write_archive(remote_git)?;
                            if remote_is_git {
                                *needs_git_push = true;
                            }
                        }
                        report.pushed.push(id.to_string());
                    } else {
                        if !options.dry_run && remote_snap.is_some() {
                            remote_git.delete_skill(id)?;
                            if remote_is_git {
                                *needs_git_push = true;
                            }
                        }
                        report.pushed.push(format!("{id} (deleted)"));
                    }
                    Ok(SkillSyncStatus::Synced)
                } else {
                    report.conflicts.push(id.to_string());
                    Ok(SkillSyncStatus::Conflict)
                }
            }
            ConflictStrategy::PreferRemote => {
                if allow_pull {
                    if let Some(snapshot) = remote_snap {
                        if !options.dry_run {
                            let package = SkillPackage::read_snapshot(remote_git, snapshot)?;
                            self.write_local_package(&package, local, tx_mgr)?;
                            report.changed_skill_ids.push(id.to_string());
                        }
                        report.pulled.push(id.to_string());
                    } else {
                        if !options.dry_run && local.is_some() {
                            self.queue_search_refresh([id.to_string()])?;
                            tx_mgr.delete_skill_locked(id)?;
                            report.changed_skill_ids.push(id.to_string());
                        }
                        report.pulled.push(format!("{id} (deleted)"));
                    }
                    Ok(SkillSyncStatus::Synced)
                } else {
                    report.conflicts.push(id.to_string());
                    Ok(SkillSyncStatus::Conflict)
                }
            }
            ConflictStrategy::PreferNewest => {
                let local_time = local.map(|s| s.modified);
                let remote_time = remote_snap.map(|s| s.modified);
                if local_time >= remote_time {
                    self.apply_conflict_strategy(
                        id,
                        local,
                        remote_snap,
                        remote_git,
                        allow_push,
                        allow_pull,
                        options,
                        tx_mgr,
                        report,
                        ConflictStrategy::PreferLocal,
                        remote_is_git,
                        needs_git_push,
                    )
                } else {
                    self.apply_conflict_strategy(
                        id,
                        local,
                        remote_snap,
                        remote_git,
                        allow_push,
                        allow_pull,
                        options,
                        tx_mgr,
                        report,
                        ConflictStrategy::PreferRemote,
                        remote_is_git,
                        needs_git_push,
                    )
                }
            }
            ConflictStrategy::KeepBoth => {
                if !allow_pull {
                    report.conflicts.push(id.to_string());
                    return Ok(SkillSyncStatus::Conflict);
                }

                if let Some(snapshot) = remote_snap {
                    let fork_id = unique_fork_id(&self.git, id)?;
                    if !options.dry_run {
                        let mut package = SkillPackage::read_snapshot(remote_git, snapshot)?;
                        package.spec.metadata.id = fork_id.clone();
                        package.spec.metadata.name =
                            format!("{} (remote)", package.spec.metadata.name);
                        self.write_local_package(&package, None, tx_mgr)?;
                        report.changed_skill_ids.push(fork_id.clone());
                    }
                    report.forked.push(fork_id);
                }

                if allow_push {
                    if let Some(snapshot) = local {
                        if !options.dry_run {
                            let package = SkillPackage::read_snapshot(&self.git, snapshot)?;
                            SkillPackage::check_destination(remote_git, id, remote_snap)?;
                            package.write_archive(remote_git)?;
                            if remote_is_git {
                                *needs_git_push = true;
                            }
                        }
                        report.pushed.push(id.to_string());
                    } else if remote_snap.is_some() {
                        // The remote version is safe in the local fork. Honor
                        // the original local deletion before acknowledging it.
                        if !options.dry_run {
                            remote_git.delete_skill(id)?;
                            if remote_is_git {
                                *needs_git_push = true;
                            }
                        }
                        report.pushed.push(format!("{id} (deleted)"));
                    }
                    Ok(SkillSyncStatus::Synced)
                } else {
                    report.conflicts.push(id.to_string());
                    Ok(SkillSyncStatus::Conflict)
                }
            }
        }
    }

    fn snapshot_archive(
        &self,
        archive: &GitArchive,
        filter: &SkillFilter,
    ) -> Result<(HashMap<String, SkillSnapshot>, HashMap<String, String>)> {
        let ids: Vec<_> = archive
            .list_skill_ids()?
            .into_iter()
            .filter(|id| filter.matches(id))
            .collect();
        let mut id_to_paths = HashMap::new();
        let mut paths = Vec::new();

        for id in &ids {
            if let Some(skill_path) = archive.skill_path(id) {
                if let Ok(relative) = skill_path.strip_prefix(archive.root()) {
                    let package_paths: Vec<_> = ["skill.spec.json", "evidence.json", "assets.json"]
                        .into_iter()
                        .map(|name| relative.join(name))
                        .collect();
                    paths.extend(package_paths.iter().cloned());
                    id_to_paths.insert(id.clone(), package_paths);
                }
            }
        }

        // Bulk fetch modification times (O(1) history walk)
        let modified_times = archive.get_bulk_last_modified(&paths).unwrap_or_default();

        let mut map = HashMap::new();
        let mut errors = HashMap::new();

        for id in ids {
            let package = match SkillPackage::read(archive, &id) {
                Ok(package) => package,
                Err(e) => {
                    errors.insert(id.clone(), format!("Failed to read skill {id}: {e}"));
                    continue;
                }
            };

            let hash = match package.hash() {
                Ok(h) => h,
                Err(e) => {
                    errors.insert(id.clone(), format!("Failed to hash skill {id}: {e}"));
                    continue;
                }
            };

            // Companion-only and evidence-only commits are real modifications too.
            let modified = id_to_paths
                .get(&id)
                .and_then(|package_paths| {
                    package_paths
                        .iter()
                        .filter_map(|path| modified_times.get(path).copied())
                        .max()
                        .or_else(|| {
                            package_paths
                                .iter()
                                .filter_map(|path| {
                                    std::fs::metadata(archive.root().join(path))
                                        .ok()?
                                        .modified()
                                        .ok()
                                        .map(DateTime::<Utc>::from)
                                })
                                .max()
                        })
                })
                .unwrap_or_else(Utc::now);

            map.insert(id.clone(), SkillSnapshot { hash, id, modified });
        }
        Ok((map, errors))
    }
}

/// Whether syncing a skill that only one side has would delete the side that has it.
fn deletes_missing_side(
    status: &SkillSyncStatus,
    allow_push: bool,
    allow_pull: bool,
    options: &SyncOptions,
) -> bool {
    match status {
        SkillSyncStatus::LocalAhead => allow_push,
        SkillSyncStatus::RemoteAhead => allow_pull,
        SkillSyncStatus::Diverged | SkillSyncStatus::Conflict => options.force,
        _ => false,
    }
}

fn unique_fork_id(archive: &GitArchive, id: &str) -> Result<String> {
    let base = format!("{id}-remote");
    if !archive.skill_exists(&base) {
        return Ok(base);
    }
    for suffix in 2..=1000 {
        let candidate = format!("{id}-remote-{suffix}");
        if !archive.skill_exists(&candidate) {
            return Ok(candidate);
        }
    }
    Err(MsError::Config(format!(
        "unable to allocate fork id for {id}"
    )))
}

fn resolve_archive_root(path: &Path) -> Result<PathBuf> {
    if path.join("skills").join("by-id").exists() {
        return Ok(path.to_path_buf());
    }
    let candidate = path.join("archive");
    if candidate.join("skills").join("by-id").exists() {
        return Ok(candidate);
    }
    Err(MsError::Config(format!(
        "remote path {} does not look like an ms archive (expected skills/by-id)",
        path.display()
    )))
}

fn hash_skill_spec(spec: &SkillSpec) -> Result<String> {
    // Compare the same canonical JSON that the cloud push payload hashes.
    // Serializing the struct directly uses a different key order and makes
    // unchanged skills look modified after every successful push.
    super::jfp::hash_spec_json(&serde_json::to_value(spec)?)
}

/// A cache is an object source, never evidence that a push reached upstream.
/// Build every proposal from the fetched branch in its own checkout. Keeping
/// the directory alive until publication also keeps the archive handle valid.
fn open_git_remote(
    remote: &RemoteConfig,
    ms_root: &Path,
) -> Result<(GitArchive, tempfile::TempDir)> {
    let (checkout, staging) = prepare_git_checkout(remote, ms_root)?;
    let archive_root = resolve_archive_root(&checkout)?;
    let archive = GitArchive::open(archive_root)?;
    Ok((archive, staging))
}

fn prepare_git_checkout(
    remote: &RemoteConfig,
    ms_root: &Path,
) -> Result<(PathBuf, tempfile::TempDir)> {
    validate_remote_name(&remote.name)?;
    let cache_root = ms_root.join("sync").join("remotes").join(&remote.name);
    let auth = resolve_auth(remote)?;
    if !cache_root.exists() {
        if let Some(parent) = cache_root.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| MsError::Config(format!("create git cache dir: {err}")))?;
        }
        clone_remote(remote, &cache_root, &auth)?;
    }

    let repo = Repository::open(&cache_root).map_err(MsError::Git)?;
    ensure_origin_url(&repo, &remote.url)?;
    let (branch, target) = fetch_git_snapshot(&repo, &remote.url, remote.branch.as_deref(), &auth)?;

    // Older versions may have left unpublished commits on the cache's HEAD.
    // Preserve them, but never read or push them as the remote's current state.
    // A temporary ref lets libgit2 clone the fetched snapshot locally (sharing
    // its object store) without resetting or overwriting the cache worktree.
    let staging = tempfile::Builder::new()
        .prefix("git-sync-")
        .tempdir_in(ms_root.join("sync"))?;
    let checkout = staging.path().join("checkout");
    let source = cache_root
        .to_str()
        .ok_or_else(|| MsError::Config("Git sync cache path is not valid UTF-8".to_string()))?;
    let snapshot_branch = staging
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| MsError::Config("invalid Git sync staging directory name".to_string()))?;
    // Never overwrite a branch, even if a remote deliberately uses our prefix.
    let mut snapshot_ref = repo.reference(
        &format!("refs/heads/{snapshot_branch}"),
        target,
        false,
        "record fetched ms sync snapshot",
    )?;
    let cloned = git2::build::RepoBuilder::new()
        .branch(snapshot_branch)
        .clone(source, &checkout);
    snapshot_ref.delete()?;
    let staged_repo = cloned?;
    let local_ref = format!("refs/heads/{branch}");
    staged_repo.reference(&local_ref, target, true, "prepare ms sync proposal")?;
    staged_repo.set_head(&local_ref)?;
    ensure_origin_url(&staged_repo, &remote.url)?;

    Ok((checkout, staging))
}

fn clone_remote(remote: &RemoteConfig, path: &Path, auth: &ResolvedAuth) -> Result<()> {
    let callbacks = build_callbacks(auth)?;
    let mut fetch = git2::FetchOptions::new();
    fetch.remote_callbacks(callbacks);

    let mut builder = git2::build::RepoBuilder::new();
    builder.fetch_options(fetch);
    if let Some(branch) = remote.branch.as_deref() {
        builder.branch(branch);
    }
    builder.clone(&remote.url, path).map_err(MsError::Git)?;
    Ok(())
}

fn fetch_git_snapshot(
    repo: &Repository,
    remote_url: &str,
    branch_override: Option<&str>,
    auth: &ResolvedAuth,
) -> Result<(String, git2::Oid)> {
    let callbacks = build_callbacks(auth)?;
    let mut remote = repo
        .find_remote("origin")
        .or_else(|_| repo.remote_anonymous(remote_url))
        .map_err(MsError::Git)?;

    let mut fetch = git2::FetchOptions::new();
    fetch.remote_callbacks(callbacks);
    fetch.prune(git2::FetchPrune::On);

    remote
        .fetch(
            &["refs/heads/*:refs/remotes/origin/*"],
            Some(&mut fetch),
            None,
        )
        .map_err(MsError::Git)?;

    let branch = resolve_branch_name(repo, branch_override)?;
    let remote_ref = format!("refs/remotes/origin/{branch}");
    let remote_ref = repo
        .find_reference(&remote_ref)
        .map_err(|_| MsError::Config(format!("remote branch not found: {branch}")))?;
    let Some(target) = remote_ref.target() else {
        return Err(MsError::Config(format!(
            "remote branch has no target: {branch}"
        )));
    };

    Ok((branch, target))
}

fn push_git_repo(
    repo: &Repository,
    remote_url: &str,
    branch_override: Option<&str>,
    auth: &ResolvedAuth,
) -> Result<()> {
    let mut callbacks = build_callbacks(auth)?;
    let mut remote = repo
        .find_remote("origin")
        .or_else(|_| repo.remote_anonymous(remote_url))
        .map_err(MsError::Git)?;

    let branch = resolve_branch_name(repo, branch_override)?;
    let expected_ref = format!("refs/heads/{branch}");
    let refspec = format!("{expected_ref}:{expected_ref}");
    let accepted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let acknowledged = accepted.clone();
    callbacks.push_update_reference(move |reference, rejection| {
        if reference != expected_ref {
            return Err(git2::Error::from_str(
                "Git remote acknowledged an unexpected branch",
            ));
        }
        if let Some(reason) = rejection {
            return Err(git2::Error::from_str(&format!(
                "Git remote rejected {reference}: {reason}"
            )));
        }
        acknowledged.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    });

    let mut push_options = git2::PushOptions::new();
    push_options.remote_callbacks(callbacks);

    remote
        .push(&[refspec], Some(&mut push_options))
        .map_err(MsError::Git)?;
    if !accepted.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(MsError::Config(format!(
            "Git remote did not acknowledge branch {branch}; sync state was not advanced"
        )));
    }
    Ok(())
}

fn ensure_origin_url(repo: &Repository, url: &str) -> Result<()> {
    match repo.find_remote("origin") {
        Ok(remote) => {
            // git2 0.21: `url()` returns `Result<&str, Error>` (errors on
            // non-UTF8). Treat a missing/non-UTF8 URL as "needs updating".
            if remote.url().ok() != Some(url) {
                repo.remote_set_url("origin", url).map_err(MsError::Git)?;
            }
        }
        Err(_) => {
            repo.remote("origin", url).map_err(MsError::Git)?;
        }
    }
    Ok(())
}

fn resolve_branch_name(repo: &Repository, branch_override: Option<&str>) -> Result<String> {
    if let Some(branch) = branch_override {
        return Ok(branch.to_string());
    }
    let head = repo.head().map_err(MsError::Git)?;
    Ok(head.shorthand().unwrap_or("main").to_string())
}

#[derive(Debug, Clone)]
enum ResolvedAuth {
    Default,
    Token {
        token: String,
        username: Option<String>,
    },
    SshKey {
        key_path: PathBuf,
        public_key: Option<PathBuf>,
        passphrase: Option<String>,
        username: Option<String>,
    },
}

fn resolve_auth(remote: &RemoteConfig) -> Result<ResolvedAuth> {
    match remote.auth.as_ref() {
        None => Ok(ResolvedAuth::Default),
        Some(RemoteAuth::Token {
            token_env,
            username,
        }) => {
            let token = std::env::var(token_env)
                .map_err(|_| MsError::Config(format!("missing token env var: {token_env}")))?;
            Ok(ResolvedAuth::Token {
                token,
                username: username.clone(),
            })
        }
        Some(RemoteAuth::SshKey {
            key_path,
            public_key,
            passphrase_env,
        }) => {
            let passphrase =
                match passphrase_env {
                    Some(env) => Some(std::env::var(env).map_err(|_| {
                        MsError::Config(format!("missing passphrase env var: {env}"))
                    })?),
                    None => None,
                };
            Ok(ResolvedAuth::SshKey {
                key_path: key_path.clone(),
                public_key: public_key.clone(),
                passphrase,
                username: None,
            })
        }
    }
}

fn build_callbacks(auth: &ResolvedAuth) -> Result<RemoteCallbacks<'static>> {
    let auth = auth.clone();
    let mut callbacks = RemoteCallbacks::new();
    callbacks.credentials(move |_url, username_from_url, _allowed| match &auth {
        ResolvedAuth::Default => Cred::default(),
        ResolvedAuth::Token { token, username } => {
            let user = username
                .as_deref()
                .or(username_from_url)
                .unwrap_or("x-access-token");
            Cred::userpass_plaintext(user, token)
        }
        ResolvedAuth::SshKey {
            key_path,
            public_key,
            passphrase,
            username,
        } => {
            let user = username.as_deref().or(username_from_url).unwrap_or("git");
            Cred::ssh_key(
                user,
                public_key.as_deref(),
                key_path.as_path(),
                passphrase.as_deref(),
            )
        }
    });
    Ok(callbacks)
}

fn determine_sync_status(
    local: Option<&SkillSnapshot>,
    remote: Option<&SkillSnapshot>,
    base_hash: Option<&str>,
) -> SkillSyncStatus {
    match (local, remote) {
        (Some(l), Some(r)) => {
            if l.hash == r.hash {
                return SkillSyncStatus::Synced;
            }

            if let Some(base) = base_hash {
                let local_changed = l.hash != base;
                let remote_changed = r.hash != base;

                if local_changed && remote_changed {
                    SkillSyncStatus::Conflict
                } else if local_changed {
                    SkillSyncStatus::LocalAhead
                } else if remote_changed {
                    SkillSyncStatus::RemoteAhead
                } else {
                    // Theoretically unreachable if l != r and both == base
                    SkillSyncStatus::Synced
                }
            } else {
                // No base state, but contents differ -> Conflict
                SkillSyncStatus::Conflict
            }
        }
        (Some(l), None) => {
            if let Some(base) = base_hash {
                // Previously synced with remote, now missing on remote -> deleted on remote
                if l.hash == base {
                    SkillSyncStatus::RemoteAhead
                } else {
                    SkillSyncStatus::Conflict
                }
            } else {
                SkillSyncStatus::LocalOnly
            }
        }
        (None, Some(r)) => {
            if let Some(base) = base_hash {
                // Previously synced with remote, now missing locally -> deleted locally
                if r.hash == base {
                    SkillSyncStatus::LocalAhead
                } else {
                    SkillSyncStatus::Conflict
                }
            } else {
                SkillSyncStatus::RemoteOnly
            }
        }
        (None, None) => SkillSyncStatus::Synced,
    }
}

/// A broader selection must replay changes previously skipped by the cursor.
fn prepare_jfp_selection(remote: &RemoteConfig, state: &mut JfpCloudState) -> Result<()> {
    let mut include = remote.include_patterns.clone();
    let mut exclude = remote.exclude_patterns.clone();
    include.sort();
    include.dedup();
    exclude.sort();
    exclude.dedup();
    let selection = serde_json::to_vec(&(&remote.name, &remote.url, include, exclude))?;
    let fingerprint = format!("selection-v1:{}", hex::encode(Sha256::digest(selection)));
    if state.selection_fingerprint.as_ref() != Some(&fingerprint) {
        state.last_cursor = None;
        state.last_etag = None;
        state.selection_fingerprint = Some(fingerprint);
    }
    Ok(())
}

struct RemoteCloudState {
    path: PathBuf,
    state: JfpCloudState,
    legacy_to_bind: Option<(PathBuf, JfpCloudState)>,
}

fn load_remote_jfp_state(
    ms_root: &Path,
    config: &SyncConfig,
    remote: &RemoteConfig,
) -> Result<RemoteCloudState> {
    validate_remote_name(&remote.name)?;
    let path = ms_root
        .join("sync/jfp-cloud")
        .join(format!("{}.json", remote.name));
    let identity = JfpRemoteIdentity {
        name: remote.name.clone(),
        url: remote.url.clone(),
    };
    let mut legacy_to_bind = None;
    let mut state = if path.exists() {
        let state = load_jfp_cloud_state(&path)?;
        if state.remote.as_ref() != Some(&identity) {
            return Err(MsError::Config(format!(
                "cloud state {} belongs to a different remote name or URL; use a new remote \
                 name for a new destination so queued edits and revision IDs stay with their owner",
                path.display()
            )));
        }
        state
    } else {
        let legacy_path = ms_root.join("sync/jfp-cloud-state.json");
        let mut legacy = load_jfp_cloud_state(&legacy_path)?;
        match legacy.remote.as_ref() {
            Some(owner) if owner == &identity => legacy,
            Some(owner) if owner.name == identity.name => {
                return Err(MsError::Config(format!(
                    "legacy cloud state {} belongs to a different URL for remote {}; \
                     use a new remote name for a new destination",
                    legacy_path.display(),
                    remote.name
                )));
            }
            Some(_) => JfpCloudState::default(),
            None if legacy_path.exists() => {
                if config
                    .remotes
                    .iter()
                    .filter(|r| r.remote_type == RemoteType::JfpCloud)
                    .count()
                    != 1
                {
                    return Err(MsError::Config(format!(
                        "legacy cloud state {} has no remote owner and multiple cloud remotes are \
                         configured; migrate it with only its original cloud remote configured \
                         before adding another destination",
                        legacy_path.display()
                    )));
                }
                legacy.remote = Some(identity.clone());
                legacy_to_bind = Some((legacy_path, legacy.clone()));
                legacy
            }
            None => JfpCloudState::default(),
        }
    };
    state.remote = Some(identity);
    Ok(RemoteCloudState {
        path,
        state,
        legacy_to_bind,
    })
}

/// Malformed state must not silently discard queued edits or revision ownership.
fn load_jfp_cloud_state(path: &Path) -> Result<JfpCloudState> {
    if path.exists() {
        let contents = std::fs::read_to_string(path).map_err(|error| {
            MsError::Config(format!("read cloud state {}: {error}", path.display()))
        })?;
        serde_json::from_str(&contents).map_err(|error| {
            MsError::Config(format!("parse cloud state {}: {error}", path.display()))
        })
    } else {
        Ok(JfpCloudState::default())
    }
}

/// Save JFP Cloud state to disk.
fn save_jfp_cloud_state(path: &Path, state: &JfpCloudState) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| MsError::Config(format!("create jfp state dir: {e}")))?;
    }
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| MsError::Config(format!("serialize jfp state: {e}")))?;
    crate::core::recovery::atomic_write(path, json.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{EvidenceCoverage, EvidenceLevel, EvidenceRef};
    use std::fs;
    use tempfile::{TempDir, tempdir};

    fn git_transport_fixture() -> (TempDir, RemoteConfig, Repository) {
        let dir = tempdir().unwrap();
        let upstream = Repository::init_bare(dir.path().join("upstream.git")).unwrap();
        upstream.set_head("refs/heads/main").unwrap();
        git_transport_commit(&upstream, "baseline.txt", b"base");
        let remote =
            RemoteConfig::new("shared", RemoteType::Git, upstream.path().to_string_lossy());
        (dir, remote, upstream)
    }

    fn git_transport_commit(repo: &Repository, name: &str, bytes: &[u8]) -> git2::Oid {
        let parent = repo.head().ok().map(|head| head.peel_to_commit().unwrap());
        let tree = parent.as_ref().map(|commit| commit.tree().unwrap());
        let mut builder = repo.treebuilder(tree.as_ref()).unwrap();
        let blob = repo.blob(bytes).unwrap();
        builder.insert(name, blob, 0o100_644).unwrap();
        let tree = repo.find_tree(builder.write().unwrap()).unwrap();
        let signature = git2::Signature::now("sync-test", "sync-test@example.invalid").unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "update transport fixture",
            &tree,
            &parent.iter().collect::<Vec<_>>(),
        )
        .unwrap()
    }

    #[test]
    fn git_checkout_uses_upstream_and_preserves_unpublished_cache_history() {
        let (dir, remote, upstream) = git_transport_fixture();
        let root = dir.path().join("local");
        let (_first, _first_directory) = prepare_git_checkout(&remote, &root).unwrap();
        let cache = Repository::open(root.join("sync/remotes/shared")).unwrap();
        let unpublished = git_transport_commit(&cache, "private.txt", b"never uploaded");
        fs::write(cache.workdir().unwrap().join("local-note.txt"), "keep me").unwrap();
        let advanced = git_transport_commit(&upstream, "team.txt", b"team update");

        let (checkout, _directory) = prepare_git_checkout(&remote, &root).unwrap();
        let proposal = Repository::open(checkout).unwrap();
        assert_eq!(proposal.head().unwrap().target(), Some(advanced));
        assert_eq!(proposal.head().unwrap().shorthand().unwrap(), "main");
        assert_eq!(cache.head().unwrap().target(), Some(unpublished));
        assert_eq!(
            fs::read_to_string(cache.workdir().unwrap().join("local-note.txt")).unwrap(),
            "keep me"
        );
        let tree = proposal.head().unwrap().peel_to_tree().unwrap();
        assert!(tree.get_path(Path::new("team.txt")).is_ok());
        assert!(tree.get_path(Path::new("private.txt")).is_err());

        let published = git_transport_commit(&proposal, "selected.txt", b"selected content");
        push_git_repo(&proposal, &remote.url, None, &ResolvedAuth::Default).unwrap();
        assert_eq!(upstream.head().unwrap().target(), Some(published));
        let mut history = upstream.revwalk().unwrap();
        history.push_head().unwrap();
        for oid in history {
            let commit = upstream.find_commit(oid.unwrap()).unwrap();
            assert!(
                commit
                    .tree()
                    .unwrap()
                    .get_path(Path::new("private.txt"))
                    .is_err()
            );
        }
    }

    #[test]
    fn git_push_failure_retries_from_current_upstream_without_old_proposal() {
        let (dir, remote, upstream) = git_transport_fixture();
        let root = dir.path().join("local");
        let (checkout, _directory) = prepare_git_checkout(&remote, &root).unwrap();
        let proposal = Repository::open(checkout).unwrap();
        git_transport_commit(&proposal, "abandoned.txt", b"stale local proposal");
        let advanced = git_transport_commit(&upstream, "concurrent.txt", b"remote changes");
        assert!(push_git_repo(&proposal, &remote.url, None, &ResolvedAuth::Default).is_err());
        assert_eq!(upstream.head().unwrap().target(), Some(advanced));

        let (retry_path, _retry_directory) = prepare_git_checkout(&remote, &root).unwrap();
        let retry = Repository::open(retry_path).unwrap();
        assert_eq!(retry.head().unwrap().target(), Some(advanced));
        let published = git_transport_commit(&retry, "latest.txt", b"current selected content");
        push_git_repo(&retry, &remote.url, None, &ResolvedAuth::Default).unwrap();
        assert_eq!(upstream.head().unwrap().target(), Some(published));
        let tree = upstream.head().unwrap().peel_to_tree().unwrap();
        assert!(tree.get_path(Path::new("concurrent.txt")).is_ok());
        assert!(tree.get_path(Path::new("latest.txt")).is_ok());
        assert!(tree.get_path(Path::new("abandoned.txt")).is_err());
    }

    #[test]
    fn git_checkout_does_not_replace_a_similarly_named_cache_branch() {
        let (dir, mut remote, upstream) = git_transport_fixture();
        let baseline = upstream.head().unwrap().target().unwrap();
        let name = "ms-upstream-snapshot";
        upstream
            .reference(
                &format!("refs/heads/{name}"),
                baseline,
                false,
                "named branch",
            )
            .unwrap();
        remote.branch = Some(name.into());
        let root = dir.path().join("local");
        let (_first, _first_directory) = prepare_git_checkout(&remote, &root).unwrap();
        let cache = Repository::open(root.join("sync/remotes/shared")).unwrap();
        let unpublished = git_transport_commit(&cache, "keep.txt", b"unpublished history");

        let (checkout, _directory) = prepare_git_checkout(&remote, &root).unwrap();
        let proposal = Repository::open(checkout).unwrap();
        assert_eq!(proposal.head().unwrap().target(), Some(baseline));
        assert_eq!(proposal.head().unwrap().shorthand().unwrap(), name);
        assert_eq!(cache.head().unwrap().target(), Some(unpublished));
    }

    #[test]
    fn git_checkout_rejects_a_deleted_upstream_branch() {
        let (dir, mut remote, upstream) = git_transport_fixture();
        remote.branch = Some("main".into());
        let root = dir.path().join("local");
        let (_checkout, _directory) = prepare_git_checkout(&remote, &root).unwrap();
        let target = upstream.head().unwrap().target().unwrap();
        upstream
            .reference("refs/heads/other", target, false, "move default")
            .unwrap();
        upstream.set_head("refs/heads/other").unwrap();
        upstream
            .find_reference("refs/heads/main")
            .unwrap()
            .delete()
            .unwrap();

        let error = prepare_git_checkout(&remote, &root).unwrap_err();
        assert!(error.to_string().contains("remote branch not found: main"));
    }

    fn package_fixture() -> (TempDir, SyncEngine, GitArchive, RemoteConfig) {
        let dir = tempdir().unwrap();
        let root = dir.path().join("local");
        fs::create_dir_all(&root).unwrap();
        let db = Arc::new(Database::open(root.join("ms.db")).unwrap());
        let git = Arc::new(GitArchive::open(root.join("archive")).unwrap());
        let remote_git = GitArchive::open(dir.path().join("remote")).unwrap();
        let remote = RemoteConfig::new(
            "shared",
            RemoteType::FileSystem,
            remote_git.root().to_string_lossy(),
        );
        let engine = SyncEngine::new(
            SyncConfig::default(),
            MachineIdentity::generate("package-test".to_string(), None),
            SyncState::default(),
            git,
            db,
            root,
            RuConfig::default(),
        );
        (dir, engine, remote_git, remote)
    }

    fn test_package(root: &Path, label: &str) -> SkillPackage {
        let source = root.join(label);
        for name in ["scripts", "references", "tests", "assets"] {
            fs::create_dir_all(source.join(name)).unwrap();
        }
        fs::write(source.join("SKILL.md"), "# Portable\n").unwrap();
        fs::write(source.join("scripts/run.sh"), format!("echo {label}\n")).unwrap();
        fs::write(source.join("references/guide.md"), label).unwrap();
        fs::write(source.join("tests/check.txt"), "expected output\n").unwrap();
        fs::write(source.join("assets/example.bin"), [0, 255, 1, 128]).unwrap();
        let spec = crate::core::spec_lens::parse_markdown(
            "---\nid: portable\nname: Portable\ndescription: Portable package\n---\n\n## Rules\n\n- Run the captured script.\n",
        ).unwrap();
        SkillPackage {
            spec,
            evidence: SkillEvidenceIndex {
                rules: std::collections::BTreeMap::from([(
                    "run-script".to_string(),
                    vec![EvidenceRef {
                        session_id: label.to_string(),
                        message_range: (1, 3),
                        snippet_hash: "original-session-hash".to_string(),
                        source_hash: None,
                        excerpt: Some(format!("Verified {label}")),
                        level: EvidenceLevel::Excerpt,
                        confidence: 0.9,
                    }],
                )]),
                coverage: EvidenceCoverage {
                    total_rules: 1,
                    rules_with_evidence: 1,
                    avg_confidence: 0.9,
                },
            },
            assets: crate::core::assets::discover(&source.join("SKILL.md")).unwrap(),
        }
    }

    fn sync_packages(
        engine: &mut SyncEngine,
        remote_git: &GitArchive,
        remote: &RemoteConfig,
        options: &SyncOptions,
    ) -> SyncReport {
        let mut report = SyncReport::default();
        engine
            .sync_with_archive(remote, options, &mut report, remote_git)
            .unwrap();
        report
    }

    #[test]
    fn selective_sync_copies_only_included_skills_in_both_directions() {
        let (dir, mut engine, remote_git, mut remote) = package_fixture();
        let original = test_package(dir.path(), "selected");
        for (archive, ids) in [
            (&*engine.git, ["rust-local", "private-local", "rust-secret"]),
            (
                &remote_git,
                ["rust-remote", "private-remote", "rust-remote-secret"],
            ),
        ] {
            for id in ids {
                let mut package = original.clone();
                package.spec.metadata.id = id.to_string();
                package.write_archive(archive).unwrap();
            }
        }
        remote.include_patterns = vec!["rust-*".to_string()];
        remote.exclude_patterns = vec!["*-secret".to_string()];
        let report = sync_packages(&mut engine, &remote_git, &remote, &SyncOptions::default());
        assert_eq!(report.pushed, ["rust-local"]);
        assert_eq!(report.pulled, ["rust-remote"]);
        assert!(report.errors.is_empty());
        assert!(!remote_git.skill_exists("private-local"));
        assert!(!remote_git.skill_exists("rust-secret"));
        assert!(!engine.git.skill_exists("private-remote"));
        assert!(!engine.git.skill_exists("rust-remote-secret"));
        assert_eq!(engine.state.skill_states.len(), 2);
    }

    #[test]
    fn selective_git_sync_does_not_publish_excluded_local_history() {
        let (dir, mut engine, remote_git, mut remote) = package_fixture();
        let original = test_package(dir.path(), "git-filter");
        for id in ["private-local", "public-local", "public-private"] {
            let mut package = original.clone();
            package.spec.metadata.id = id.to_string();
            package.write_archive(&engine.git).unwrap();
        }
        let mut seed = original;
        seed.spec.metadata.id = "public-remote".to_string();
        seed.write_archive(&remote_git).unwrap();
        let upstream_path = dir.path().join("upstream.git");
        let upstream = git2::build::RepoBuilder::new()
            .bare(true)
            .clone(remote_git.root().to_str().unwrap(), &upstream_path)
            .unwrap();
        remote.remote_type = RemoteType::Git;
        remote.url = upstream_path.to_string_lossy().into_owned();
        remote.include_patterns = vec!["public-*".to_string()];
        remote.exclude_patterns = vec!["*-private".to_string()];
        let mut report = SyncReport::default();
        engine
            .sync_git(&remote, &SyncOptions::default(), &mut report)
            .unwrap();
        assert_eq!(report.pushed, ["public-local"]);
        assert_eq!(report.pulled, ["public-remote"]);
        let tree = upstream.head().unwrap().peel_to_tree().unwrap();
        assert!(
            tree.get_path(Path::new("skills/by-id/public-local/skill.spec.json"))
                .is_ok()
        );
        let mut history = upstream.revwalk().unwrap();
        history.push_head().unwrap();
        for oid in history {
            let tree = upstream.find_commit(oid.unwrap()).unwrap().tree().unwrap();
            for id in ["private-local", "public-private"] {
                assert!(tree.get_path(&Path::new("skills/by-id").join(id)).is_err());
            }
        }
    }

    #[test]
    fn failed_git_push_keeps_common_base_and_preserves_completed_pulls() {
        let (dir, mut engine, remote_git, mut remote) = package_fixture();
        remote_git.repo().set_head("refs/heads/main").unwrap();
        let original = test_package(dir.path(), "git-retry");
        original.write_archive(&remote_git).unwrap();
        let upstream_path = dir.path().join("upstream.git");
        let upstream = git2::build::RepoBuilder::new()
            .bare(true)
            .clone(remote_git.root().to_str().unwrap(), &upstream_path)
            .unwrap();
        remote.remote_type = RemoteType::Git;
        remote.url = upstream_path.to_string_lossy().into_owned();
        engine
            .sync_git(&remote, &SyncOptions::default(), &mut SyncReport::default())
            .unwrap();
        engine.state.save(&engine.ms_root).unwrap();
        let base = engine.state.skill_states["portable"].remote_hashes["shared"].clone();

        let mut local = original.clone();
        local.spec.metadata.description = "first local edit".into();
        local.write_archive(&engine.git).unwrap();
        let mut incoming = original.clone();
        incoming.spec.metadata.id = "incoming".into();
        incoming.write_archive(&remote_git).unwrap();
        push_git_repo(remote_git.repo(), &remote.url, None, &ResolvedAuth::Default).unwrap();
        let (proposal, _proposal_directory) = open_git_remote(&remote, &engine.ms_root).unwrap();

        // A second upstream change races the proposal's non-fast-forward push.
        let mut concurrent = original.clone();
        concurrent.spec.metadata.id = "concurrent".into();
        concurrent.write_archive(&remote_git).unwrap();
        push_git_repo(remote_git.repo(), &remote.url, None, &ResolvedAuth::Default).unwrap();
        let remote_head = upstream.head().unwrap().target();
        let mut failed = SyncReport::default();
        assert!(
            engine
                .sync_with_archive(&remote, &SyncOptions::default(), &mut failed, &proposal)
                .is_err()
        );
        assert_eq!(upstream.head().unwrap().target(), remote_head);
        assert_eq!(
            engine.state.skill_states["portable"].remote_hashes["shared"],
            base
        );
        assert!(engine.git.skill_exists("incoming"));
        assert!(
            engine
                .state
                .pending_search_updates
                .contains(&"incoming".to_string())
        );
        // This is the state the outer sync_remote persists on a partial error.
        engine.state.save(&engine.ms_root).unwrap();
        let saved = SyncState::load(&engine.ms_root).unwrap();
        assert_eq!(saved.skill_states["portable"].remote_hashes["shared"], base);
        assert_eq!(
            saved.skill_states["incoming"].remote_hashes["shared"],
            incoming.hash().unwrap()
        );

        local.spec.metadata.description = "latest local edit".into();
        local.write_archive(&engine.git).unwrap();
        incoming.spec.metadata.description = "edited after the completed pull".into();
        incoming.write_archive(&engine.git).unwrap();
        let mut retried = SyncReport::default();
        engine
            .sync_git(&remote, &SyncOptions::default(), &mut retried)
            .unwrap();
        retried.pushed.sort();
        assert_eq!(retried.pushed, ["incoming", "portable"]);
        assert!(retried.pulled.contains(&"concurrent".to_string()));
        assert!(retried.conflicts.is_empty());
        assert_eq!(
            engine
                .git
                .read_skill("portable")
                .unwrap()
                .metadata
                .description,
            "latest local edit"
        );
        let (observed, _observed_directory) = open_git_remote(&remote, &engine.ms_root).unwrap();
        assert_eq!(
            observed
                .read_skill("portable")
                .unwrap()
                .metadata
                .description,
            "latest local edit"
        );
        assert!(observed.skill_exists("incoming") && observed.skill_exists("concurrent"));
        assert_eq!(
            observed
                .read_skill("incoming")
                .unwrap()
                .metadata
                .description,
            "edited after the completed pull"
        );
    }

    #[test]
    fn keep_both_preserves_remote_modifications_before_acknowledging_local_deletion() {
        let (dir, mut engine, remote_git, remote) = package_fixture();
        let mut package = test_package(dir.path(), "delete-modify");
        package.write_archive(&engine.git).unwrap();
        sync_packages(&mut engine, &remote_git, &remote, &SyncOptions::default());
        engine.git.delete_skill("portable").unwrap();
        package.spec.metadata.description = "remote changes to preserve".into();
        package.write_archive(&remote_git).unwrap();
        engine.config.sync.default_conflict_strategy = ConflictStrategy::KeepBoth;

        let before = serde_json::to_value(&engine.state).unwrap();
        let preview = sync_packages(
            &mut engine,
            &remote_git,
            &remote,
            &SyncOptions {
                force: true,
                dry_run: true,
                ..Default::default()
            },
        );
        assert_eq!(preview.pushed, ["portable (deleted)"]);
        assert_eq!(serde_json::to_value(&engine.state).unwrap(), before);
        assert!(remote_git.skill_exists("portable"));

        let report = sync_packages(
            &mut engine,
            &remote_git,
            &remote,
            &SyncOptions {
                force: true,
                ..Default::default()
            },
        );
        assert_eq!(report.pushed, ["portable (deleted)"]);
        assert_eq!(report.forked.len(), 1);
        assert!(!remote_git.skill_exists("portable"));
        assert!(!engine.git.skill_exists("portable"));
        assert!(!engine.state.skill_states.contains_key("portable"));
        assert_eq!(
            engine
                .git
                .read_skill(&report.forked[0])
                .unwrap()
                .metadata
                .description,
            "remote changes to preserve"
        );
    }

    #[test]
    fn selective_sync_preserves_excluded_state_and_does_not_propagate_deletions() {
        let (dir, mut engine, remote_git, mut remote) = package_fixture();
        let original = test_package(dir.path(), "before-filtering");
        for id in ["public", "private-local", "private-remote"] {
            let mut package = original.clone();
            package.spec.metadata.id = id.to_string();
            package.write_archive(&engine.git).unwrap();
        }
        sync_packages(&mut engine, &remote_git, &remote, &SyncOptions::default());
        engine.git.delete_skill("private-local").unwrap();
        remote_git.delete_skill("private-remote").unwrap();
        let previous = serde_json::to_value(&engine.state).unwrap();
        remote.exclude_patterns = vec!["private-*".to_string()];
        let report = sync_packages(
            &mut engine,
            &remote_git,
            &remote,
            &SyncOptions {
                force: true,
                ..Default::default()
            },
        );
        assert!(report.pushed.is_empty() && report.pulled.is_empty());
        assert!(remote_git.skill_exists("private-local"));
        assert!(engine.git.skill_exists("private-remote"));
        assert!(!engine.git.skill_exists("private-local"));
        assert!(!remote_git.skill_exists("private-remote"));
        let current = serde_json::to_value(&engine.state).unwrap();
        for id in ["private-local", "private-remote"] {
            assert_eq!(current["skill_states"][id], previous["skill_states"][id]);
        }
        remote.exclude_patterns.clear();
        let report = sync_packages(&mut engine, &remote_git, &remote, &SyncOptions::default());
        assert_eq!(report.pushed, ["private-local (deleted)"]);
        assert_eq!(report.pulled, ["private-remote (deleted)"]);
    }

    #[test]
    fn disabled_or_invalid_selection_never_opens_the_remote() {
        let (dir, mut engine, _, mut remote) = package_fixture();
        let absent = dir.path().join("remote-must-not-be-opened");
        remote.url = absent.to_string_lossy().into_owned();
        engine.config.remotes = vec![remote.clone()];
        engine.config.sync.sync_skills = false;
        let report = engine
            .sync_remote(&remote.name, &SyncOptions::default())
            .unwrap();
        assert_eq!(
            report.skipped_reason.as_deref(),
            Some("sync.sync_skills is disabled")
        );
        assert!(!absent.exists());
        assert!(engine.state.last_full_sync.is_empty());
        assert!(!engine.ms_root.join("sync").exists());

        engine.config.sync.sync_skills = true;
        engine.config.remotes[0].include_patterns = vec!["[".to_string()];
        let error = engine
            .sync_remote(&remote.name, &SyncOptions::default())
            .unwrap_err();
        assert!(error.to_string().contains("include_patterns"));
        assert!(!absent.exists());
    }

    #[test]
    fn changing_cloud_selection_replays_changes_without_discarding_revisions() {
        let mut remote = RemoteConfig::new("cloud", RemoteType::JfpCloud, "https://example.com");
        let mut state = JfpCloudState::default();
        prepare_jfp_selection(&remote, &mut state).unwrap();
        state.last_cursor = Some("previous-page".to_string());
        state.last_etag = Some("previous-etag".to_string());
        state.skill_revisions.insert("private".to_string(), 17);
        prepare_jfp_selection(&remote, &mut state).unwrap();
        assert_eq!(state.last_cursor.as_deref(), Some("previous-page"));

        remote.include_patterns = vec!["public-*".to_string(), "shared-*".to_string()];
        prepare_jfp_selection(&remote, &mut state).unwrap();
        assert!(state.last_cursor.is_none() && state.last_etag.is_none());
        assert_eq!(state.skill_revisions["private"], 17);
        state.last_cursor = Some("selected-page".to_string());
        remote.include_patterns.reverse();
        prepare_jfp_selection(&remote, &mut state).unwrap();
        assert_eq!(state.last_cursor.as_deref(), Some("selected-page"));
        remote.include_patterns.clear();
        prepare_jfp_selection(&remote, &mut state).unwrap();
        assert!(state.last_cursor.is_none());
    }

    #[test]
    fn cloud_state_migration_binds_legacy_queue_to_one_remote() {
        let dir = tempdir().unwrap();
        let first = RemoteConfig::new(
            "personal",
            RemoteType::JfpCloud,
            "https://example.com/personal",
        );
        let second = RemoteConfig::new("work", RemoteType::JfpCloud, "https://example.com/work");
        let mut config = SyncConfig::default();
        config.remotes = vec![first.clone()];
        let legacy_path = dir.path().join("sync/jfp-cloud-state.json");
        let mut legacy = JfpCloudState::default();
        legacy
            .skill_revisions
            .insert("private-skill".to_string(), 42);
        legacy.pending_queue.push(JfpPendingChange {
            skill_id: "private-skill".to_string(),
            change_type: JfpChangeType::Update,
            content_hash: "private-hash".to_string(),
            queued_at: "2026-10-31T00:00:00Z".to_string(),
            base_revision_id: Some(42),
        });
        save_jfp_cloud_state(&legacy_path, &legacy).unwrap();
        let loaded = load_remote_jfp_state(dir.path(), &config, &first).unwrap();
        assert_eq!(loaded.state.pending_queue[0].skill_id, "private-skill");
        assert_eq!(loaded.state.skill_revisions["private-skill"], 42);
        assert!(
            !loaded.path.exists(),
            "loading and dry runs do not migrate state"
        );
        let (path, bound_legacy) = loaded.legacy_to_bind.unwrap();
        save_jfp_cloud_state(&path, &bound_legacy).unwrap();
        save_jfp_cloud_state(&loaded.path, &loaded.state).unwrap();

        config.remotes.push(second.clone());
        let other = load_remote_jfp_state(dir.path(), &config, &second).unwrap();
        assert!(other.state.pending_queue.is_empty());
        assert!(other.state.skill_revisions.is_empty());
        assert_ne!(other.path, loaded.path);
        let mut changed_destination = first;
        changed_destination.url = "https://example.com/another-account".to_string();
        let error = load_remote_jfp_state(dir.path(), &config, &changed_destination)
            .err()
            .expect("a new endpoint must not reuse revision state");
        assert!(error.to_string().contains("different remote name or URL"));
        assert_eq!(
            load_jfp_cloud_state(&loaded.path)
                .unwrap()
                .pending_queue
                .len(),
            1
        );
    }

    #[test]
    fn legacy_cloud_owner_is_bound_before_authentication_or_scoped_state() {
        let (_dir, mut engine, _, _) = package_fixture();
        let mut remote = RemoteConfig::new(
            "original",
            RemoteType::JfpCloud,
            "https://example.com/original",
        );
        remote.auth = Some(RemoteAuth::Token {
            token_env: format!("MS_MISSING_CLOUD_TOKEN_{}", uuid::Uuid::new_v4().simple()),
            username: None,
        });
        engine.config.remotes = vec![remote.clone()];
        let legacy_path = engine.ms_root.join("sync/jfp-cloud-state.json");
        let mut legacy = JfpCloudState::default();
        legacy.pending_queue.push(JfpPendingChange {
            skill_id: "private-edit".to_string(),
            change_type: JfpChangeType::Update,
            content_hash: "private-hash".to_string(),
            queued_at: "2026-10-31T00:00:00Z".to_string(),
            base_revision_id: Some(7),
        });
        save_jfp_cloud_state(&legacy_path, &legacy).unwrap();
        let before = fs::read(&legacy_path).unwrap();
        let scoped_path = engine.ms_root.join("sync/jfp-cloud/original.json");

        let error = engine
            .sync_remote(
                &remote.name,
                &SyncOptions {
                    dry_run: true,
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("requires auth token"));
        assert_eq!(fs::read(&legacy_path).unwrap(), before);
        assert!(!scoped_path.exists());

        let error = engine
            .sync_remote(&remote.name, &SyncOptions::default())
            .unwrap_err();
        assert!(error.to_string().contains("requires auth token"));
        assert!(
            !scoped_path.exists(),
            "failure must occur before scoped publication"
        );
        let bound = load_jfp_cloud_state(&legacy_path).unwrap();
        assert_eq!(bound.remote.unwrap().name, "original");
        assert_eq!(bound.pending_queue[0].skill_id, "private-edit");

        let mut retargeted = remote.clone();
        retargeted.url = "https://example.com/other".to_string();
        let error = load_remote_jfp_state(&engine.ms_root, &engine.config, &retargeted)
            .err()
            .expect("an interrupted migration must not allow URL retargeting");
        assert!(error.to_string().contains("different URL"));

        // Simulate changing configuration after that interrupted first sync.
        let other = RemoteConfig::new("other", RemoteType::JfpCloud, "https://example.com/other");
        engine.config.remotes = vec![other.clone()];
        let other_state = load_remote_jfp_state(&engine.ms_root, &engine.config, &other).unwrap();
        assert!(other_state.state.pending_queue.is_empty());
        engine.config.remotes = vec![remote.clone()];
        let retry = load_remote_jfp_state(&engine.ms_root, &engine.config, &remote).unwrap();
        assert_eq!(retry.state.pending_queue[0].skill_id, "private-edit");
    }

    #[test]
    fn ambiguous_or_corrupt_cloud_state_is_not_silently_discarded() {
        let dir = tempdir().unwrap();
        let first = RemoteConfig::new("personal", RemoteType::JfpCloud, "https://example.com");
        let second = RemoteConfig::new("work", RemoteType::JfpCloud, "https://example.com");
        let mut config = SyncConfig::default();
        config.remotes = vec![first.clone(), second];
        let path = dir.path().join("sync/jfp-cloud-state.json");
        save_jfp_cloud_state(&path, &JfpCloudState::default()).unwrap();
        let before = fs::read(&path).unwrap();
        let error = load_remote_jfp_state(dir.path(), &config, &first)
            .err()
            .unwrap();
        assert!(error.to_string().contains("multiple cloud remotes"));
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::write(&path, "{ corrupted queue").unwrap();
        let error = load_remote_jfp_state(dir.path(), &config, &first)
            .err()
            .unwrap();
        assert!(error.to_string().contains("parse cloud state"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ corrupted queue");
    }

    #[test]
    fn packages_round_trip_companions_and_evidence_without_spec_changes() {
        let (dir, mut engine, remote_git, remote) = package_fixture();
        let original = test_package(dir.path(), "original");
        original.write_archive(&engine.git).unwrap();
        let report = sync_packages(&mut engine, &remote_git, &remote, &SyncOptions::default());
        assert_eq!(report.pushed, ["portable"]);
        assert_eq!(
            remote_git.read_committed_assets("portable").unwrap(),
            Some(original.assets.clone())
        );
        assert_eq!(
            SkillPackage::read(&remote_git, "portable")
                .unwrap()
                .hash()
                .unwrap(),
            original.hash().unwrap()
        );

        let changed = test_package(dir.path(), "changed");
        assert_eq!(
            serde_json::to_value(&original.spec).unwrap(),
            serde_json::to_value(&changed.spec).unwrap()
        );
        changed.write_archive(&remote_git).unwrap();
        let report = sync_packages(&mut engine, &remote_git, &remote, &SyncOptions::default());
        assert_eq!(report.pulled, ["portable"]);
        assert_eq!(
            engine.git.read_committed_assets("portable").unwrap(),
            Some(changed.assets.clone())
        );
        let record = engine.db.get_skill("portable").unwrap().unwrap();
        let metadata: crate::core::skill::SkillAssets =
            serde_json::from_str(&record.assets_json).unwrap();
        assert_eq!(metadata.files, changed.assets.metadata().files);
        assert_eq!(
            engine
                .db
                .get_rule_evidence("portable", "run-script")
                .unwrap()[0]
                .session_id,
            "changed"
        );
        assert!(engine.db.list_incomplete_transactions().unwrap().is_empty());

        let mut evidence_only = changed.clone();
        evidence_only.evidence.rules.get_mut("run-script").unwrap()[0].session_id =
            "additional-verification".to_string();
        evidence_only.write_archive(&remote_git).unwrap();
        let report = sync_packages(&mut engine, &remote_git, &remote, &SyncOptions::default());
        assert_eq!(report.pulled, ["portable"]);
        assert_eq!(
            engine
                .db
                .get_rule_evidence("portable", "run-script")
                .unwrap()[0]
                .session_id,
            "additional-verification"
        );
        let mut asset_only = evidence_only;
        asset_only.assets = test_package(dir.path(), "asset-only").assets;
        asset_only.write_archive(&remote_git).unwrap();
        let report = sync_packages(&mut engine, &remote_git, &remote, &SyncOptions::default());
        assert_eq!(report.pulled, ["portable"]);
        assert_eq!(
            engine.git.read_committed_assets("portable").unwrap(),
            Some(asset_only.assets)
        );

        let empty = SkillPackage {
            spec: changed.spec,
            evidence: SkillEvidenceIndex::default(),
            assets: AssetSnapshot::default(),
        };
        empty.write_archive(&remote_git).unwrap();
        let report = sync_packages(&mut engine, &remote_git, &remote, &SyncOptions::default());
        assert_eq!(report.pulled, ["portable"]);
        assert_eq!(
            engine.git.read_committed_assets("portable").unwrap(),
            Some(AssetSnapshot::default())
        );
        assert!(
            engine
                .db
                .get_rule_evidence("portable", "run-script")
                .unwrap()
                .is_empty()
        );
        let record = engine.db.get_skill("portable").unwrap().unwrap();
        let metadata: crate::core::skill::SkillAssets =
            serde_json::from_str(&record.assets_json).unwrap();
        assert!(metadata.files.is_empty());
        let report = sync_packages(&mut engine, &remote_git, &remote, &SyncOptions::default());
        assert_eq!(report.skipped, ["portable"]);
        assert!(report.pushed.is_empty() && report.pulled.is_empty());
    }

    #[test]
    fn package_conflicts_keep_both_complete_versions() {
        let (dir, mut engine, remote_git, remote) = package_fixture();
        test_package(dir.path(), "base")
            .write_archive(&engine.git)
            .unwrap();
        sync_packages(&mut engine, &remote_git, &remote, &SyncOptions::default());
        let local = test_package(dir.path(), "local-edit");
        let remote_package = test_package(dir.path(), "remote-edit");
        local.write_archive(&engine.git).unwrap();
        remote_package.write_archive(&remote_git).unwrap();
        let report = sync_packages(&mut engine, &remote_git, &remote, &SyncOptions::default());
        assert_eq!(report.conflicts, ["portable"]);
        engine.config.sync.default_conflict_strategy = ConflictStrategy::KeepBoth;
        let report = sync_packages(
            &mut engine,
            &remote_git,
            &remote,
            &SyncOptions {
                force: true,
                ..Default::default()
            },
        );
        assert_eq!(report.forked, ["portable-remote"]);
        assert_eq!(report.resolved, ["portable"]);
        assert_eq!(
            engine.git.read_committed_assets("portable-remote").unwrap(),
            Some(remote_package.assets)
        );
        assert_eq!(
            engine
                .db
                .get_rule_evidence("portable-remote", "run-script")
                .unwrap()[0]
                .session_id,
            "remote-edit"
        );
        assert_eq!(
            remote_git.read_committed_assets("portable").unwrap(),
            Some(local.assets)
        );
    }

    #[test]
    fn package_sync_dry_run_does_not_publish_or_index() {
        let (dir, mut engine, remote_git, remote) = package_fixture();
        test_package(dir.path(), "remote-only")
            .write_archive(&remote_git)
            .unwrap();
        let local_head = engine.git.repo().head().ok().and_then(|head| head.target());
        let remote_head = remote_git.repo().head().unwrap().target();
        let report = sync_packages(
            &mut engine,
            &remote_git,
            &remote,
            &SyncOptions {
                dry_run: true,
                ..Default::default()
            },
        );
        assert_eq!(report.pulled, ["portable"]);
        assert_eq!(
            engine.git.repo().head().ok().and_then(|head| head.target()),
            local_head
        );
        assert_eq!(remote_git.repo().head().unwrap().target(), remote_head);
        assert!(engine.db.get_skill("portable").unwrap().is_none());
        assert!(!engine.git.skill_exists("portable"));
    }

    #[test]
    fn unreadable_companion_never_gets_overwritten_on_first_or_forced_sync() {
        let (dir, mut engine, remote_git, remote) = package_fixture();
        let package = test_package(dir.path(), "valid");
        package.write_archive(&engine.git).unwrap();
        package.write_archive(&remote_git).unwrap();
        let mut corrupt = serde_json::to_value(&package.assets).unwrap();
        corrupt["files"][0]["sha256"] = serde_json::json!("invalid");
        let relative = Path::new("skills/by-id/portable/assets.json");
        fs::write(
            remote_git.root().join(relative),
            serde_json::to_vec(&corrupt).unwrap(),
        )
        .unwrap();
        let repo = remote_git.repo();
        let mut index = repo.index().unwrap();
        index.add_path(relative).unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        let signature = git2::Signature::now("test", "test@example.com").unwrap();
        let corrupt_head = repo
            .commit(
                Some("HEAD"),
                &signature,
                &signature,
                "corrupt fixture",
                &tree,
                &[&parent],
            )
            .unwrap();
        for force in [false, true] {
            let report = sync_packages(
                &mut engine,
                &remote_git,
                &remote,
                &SyncOptions {
                    force,
                    ..Default::default()
                },
            );
            assert!(!report.errors.is_empty());
            assert!(report.pushed.is_empty() && report.pulled.is_empty());
            assert_eq!(repo.head().unwrap().target(), Some(corrupt_head));
            assert!(!engine.state.skill_states.contains_key("portable"));
        }
    }

    #[test]
    fn package_transfer_refuses_a_changed_source_snapshot() {
        let (dir, engine, _, _) = package_fixture();
        test_package(dir.path(), "first")
            .write_archive(&engine.git)
            .unwrap();
        let filter = RemoteConfig::new("all", RemoteType::FileSystem, "")
            .skill_filter()
            .unwrap();
        let (snapshots, errors) = engine.snapshot_archive(&engine.git, &filter).unwrap();
        assert!(errors.is_empty());
        test_package(dir.path(), "second")
            .write_archive(&engine.git)
            .unwrap();
        assert!(SkillPackage::read_snapshot(&engine.git, &snapshots["portable"]).is_err());
    }

    #[test]
    fn package_sync_refuses_a_pending_spec_paired_with_committed_companions() {
        let (dir, mut engine, remote_git, remote) = package_fixture();
        let package = test_package(dir.path(), "published");
        package.write_archive(&engine.git).unwrap();
        let mut pending = package.spec.clone();
        pending.metadata.description = "Unfinished transaction".to_string();
        fs::write(
            engine
                .git
                .skill_path("portable")
                .unwrap()
                .join("skill.spec.json"),
            serde_json::to_vec(&pending).unwrap(),
        )
        .unwrap();
        let report = sync_packages(&mut engine, &remote_git, &remote, &SyncOptions::default());
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("uncommitted specification"))
        );
        assert!(report.pushed.is_empty());
        assert!(!remote_git.skill_exists("portable"));
    }

    #[test]
    fn package_pull_rechecks_destination_under_the_write_lock() {
        let (dir, mut engine, _, _) = package_fixture();
        test_package(dir.path(), "previous")
            .write_archive(&engine.git)
            .unwrap();
        let filter = RemoteConfig::new("all", RemoteType::FileSystem, "")
            .skill_filter()
            .unwrap();
        let (snapshots, _) = engine.snapshot_archive(&engine.git, &filter).unwrap();
        let concurrent = test_package(dir.path(), "concurrent");
        concurrent.write_archive(&engine.git).unwrap();
        let incoming = test_package(dir.path(), "incoming");
        let manager = TxManager::new(
            engine.db.clone(),
            engine.git.clone(),
            engine.ms_root.clone(),
        )
        .unwrap();
        assert!(
            engine
                .write_local_package(&incoming, Some(&snapshots["portable"]), &manager)
                .is_err()
        );
        assert!(
            engine
                .write_local_package(&incoming, None, &manager)
                .is_err()
        );
        assert_eq!(
            engine.git.read_committed_assets("portable").unwrap(),
            Some(concurrent.assets)
        );
        assert!(engine.db.list_incomplete_transactions().unwrap().is_empty());
    }

    fn make_snap(hash: &str, seconds_ago: i64) -> SkillSnapshot {
        SkillSnapshot {
            hash: hash.to_string(),
            id: "test".to_string(),
            modified: Utc::now() - chrono::Duration::seconds(seconds_ago),
        }
    }

    #[test]
    fn test_sync_logic_synced() {
        let snap = make_snap("hash1", 10);
        assert_eq!(
            determine_sync_status(Some(&snap), Some(&snap), Some("hash1")),
            SkillSyncStatus::Synced
        );
    }

    #[test]
    fn test_sync_logic_local_ahead() {
        let local = make_snap("hash2", 0);
        let remote = make_snap("hash1", 10);
        // Base matches remote (remote hasn't changed, local has)
        assert_eq!(
            determine_sync_status(Some(&local), Some(&remote), Some("hash1")),
            SkillSyncStatus::LocalAhead
        );
    }

    #[test]
    fn test_sync_logic_remote_ahead() {
        let local = make_snap("hash1", 10);
        let remote = make_snap("hash2", 0);
        // Base matches local (local hasn't changed, remote has)
        assert_eq!(
            determine_sync_status(Some(&local), Some(&remote), Some("hash1")),
            SkillSyncStatus::RemoteAhead
        );
    }

    #[test]
    fn test_sync_logic_conflict() {
        let local = make_snap("hashA", 0);
        let remote = make_snap("hashB", 0);
        // Base matches neither (both changed independently)
        assert_eq!(
            determine_sync_status(Some(&local), Some(&remote), Some("hash1")),
            SkillSyncStatus::Conflict
        );
    }

    #[test]
    fn test_sync_logic_conflict_no_base() {
        let local = make_snap("hashA", 0);
        let remote = make_snap("hashB", 0);
        // No history, but content differs
        assert_eq!(
            determine_sync_status(Some(&local), Some(&remote), None),
            SkillSyncStatus::Conflict
        );
    }

    #[test]
    fn test_sync_logic_lww_failure_reproduction() {
        // Reproduce the LWW bug scenario from legacy logic
        let local = make_snap("hashA", 100); // Modified older
        let remote = make_snap("hashB", 50); // Modified newer

        // In legacy LWW logic: remote > local -> RemoteAhead.
        // This would overwrite local changes (hashA).

        // In new 3-way logic:
        // Case 1: We started from hash1.
        // Local changed hash1 -> hashA.
        // Remote changed hash1 -> hashB.
        // Result should be Conflict.
        assert_eq!(
            determine_sync_status(Some(&local), Some(&remote), Some("hash1")),
            SkillSyncStatus::Conflict
        );
    }

    #[test]
    fn test_sync_logic_deletion_propagation_and_modify_delete_conflict() {
        let snap_base = make_snap("hash1", 10);
        let snap_modified = make_snap("hash2", 0);

        // Deleted on remote, unchanged locally -> RemoteAhead (delete locally)
        assert_eq!(
            determine_sync_status(Some(&snap_base), None, Some("hash1")),
            SkillSyncStatus::RemoteAhead
        );
        // Deleted on remote, modified locally -> Conflict
        assert_eq!(
            determine_sync_status(Some(&snap_modified), None, Some("hash1")),
            SkillSyncStatus::Conflict
        );
        // Deleted locally, unchanged on remote -> LocalAhead (delete on remote)
        assert_eq!(
            determine_sync_status(None, Some(&snap_base), Some("hash1")),
            SkillSyncStatus::LocalAhead
        );
        // Deleted locally, modified on remote -> Conflict
        assert_eq!(
            determine_sync_status(None, Some(&snap_modified), Some("hash1")),
            SkillSyncStatus::Conflict
        );
    }
}
