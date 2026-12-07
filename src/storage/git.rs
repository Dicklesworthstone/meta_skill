//! Git archive layer for skill versioning

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use git2::{Commit, ErrorCode, Oid, Repository, Signature};
use serde::{Deserialize, Serialize};

use crate::core::assets::{AssetSnapshot, MAX_ASSET_SNAPSHOT_BYTES};
use crate::core::{SkillMetadata, SkillSpec, spec_lens::compile_with_lens};
use crate::error::{MsError, Result};

mod publication;

/// Git archive for skill versioning and audit trail
pub struct GitArchive {
    repo: Repository,
    root: PathBuf,
    signature: Signature<'static>,
    write_unavailable_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillCommit {
    pub oid: String,
    pub message: String,
}

impl GitArchive {
    /// Open existing archive or initialize new one
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let root = path.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;

        let repo = match Repository::open(&root) {
            Ok(repo) => repo,
            Err(_) => Repository::init(&root)?,
        };

        Self::ensure_structure(&root)?;

        // libgit2 reads this repository setting when opening its object database.
        // Enable it before any blobs/trees/commits are created so a sealed
        // canonical journal never depends on unsynced Git objects. Reading an
        // existing archive remains possible when its configuration is locked
        // or read-only; that handle must refuse writes until reopened.
        let mut config = repo.config()?;
        let write_unavailable_reason = if config.get_bool("core.fsyncObjectFiles").unwrap_or(false)
        {
            None
        } else {
            config
                .set_bool("core.fsyncObjectFiles", true)
                .err()
                .map(|error| error.to_string())
        };

        let signature = repo
            .signature()
            .or_else(|_| Signature::now("ms", "ms@localhost"))
            .map_err(MsError::Git)?;

        Ok(Self {
            repo,
            root,
            signature,
            write_unavailable_reason,
        })
    }

    /// Inspect an existing archive without creating its layout or changing
    /// repository configuration. Repairs must reopen it after writer admission.
    pub(crate) fn open_existing_readonly(path: impl AsRef<Path>) -> Result<Self> {
        let root = path.as_ref().to_path_buf();
        let repo = Repository::open(&root)?;
        let signature = repo
            .signature()
            .or_else(|_| Signature::now("ms", "ms@localhost"))
            .map_err(MsError::Git)?;
        Ok(Self {
            repo,
            root,
            signature,
            write_unavailable_reason: Some(
                "archive was opened for diagnostics; reopen it for writing".to_string(),
            ),
        })
    }

    fn require_durable_writes(&self) -> Result<()> {
        if let Some(reason) = &self.write_unavailable_reason {
            return Err(MsError::TransactionFailed(format!(
                "durable Git object writes are unavailable: {reason}; resolve the archive \
                 configuration error and reopen it before writing canonical packages"
            )));
        }
        Ok(())
    }

    /// Get a reference to the repository
    #[must_use]
    pub const fn repo(&self) -> &Repository {
        &self.repo
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Get the path to a skill directory in the archive
    ///
    /// Returns None if `skill_id` contains path traversal sequences.
    #[must_use]
    pub fn skill_path(&self, skill_id: &str) -> Option<PathBuf> {
        // Prevent path traversal attacks
        if skill_id.trim().is_empty() {
            return None;
        }
        if skill_id == "." || skill_id == ".." {
            return None;
        }
        if skill_id.contains("..") || skill_id.contains('/') || skill_id.contains('\\') {
            return None;
        }
        // Stricter check: must be safe filename characters only
        if !skill_id
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.')
        {
            return None;
        }

        Some(self.root.join("skills/by-id").join(skill_id))
    }

    /// Refuse to replace tracked edits or untracked files in one skill package.
    /// Validated skill IDs contain no pathspec metacharacters.
    pub fn require_clean_skill_package(&self, skill_id: &str) -> Result<()> {
        self.skill_path(skill_id).ok_or_else(|| {
            MsError::ValidationFailed("invalid skill ID for archive package".into())
        })?;
        let mut options = git2::StatusOptions::new();
        options
            .include_untracked(true)
            .recurse_untracked_dirs(true)
            .pathspec(format!("skills/by-id/{skill_id}/"));
        let changes = self.repo.statuses(Some(&mut options))?;
        if !changes.is_empty() {
            return Err(MsError::ValidationFailed(format!(
                "skill '{skill_id}' has uncommitted package edits; publish or reconcile them before merging"
            )));
        }
        Ok(())
    }

    /// Check if a skill exists in the archive (has spec file)
    #[must_use]
    pub fn skill_exists(&self, skill_id: &str) -> bool {
        self.skill_path(skill_id)
            .is_some_and(|p| p.join("skill.spec.json").exists())
    }

    /// Check if a skill exists in the current HEAD commit.
    /// This is used for 2PC recovery to verify if a commit actually happened.
    pub fn skill_committed(&self, skill_id: &str) -> Result<bool> {
        // Safe because skill_exists/skill_path checks for traversal, but we construct path manually here
        // to match repo root relative path.
        if skill_id.trim().is_empty()
            || skill_id == "."
            || skill_id == ".."
            || skill_id.contains('/')
            || skill_id.contains('\\')
        {
            return Ok(false);
        }

        let path = Path::new("skills/by-id")
            .join(skill_id)
            .join("skill.spec.json");
        let head = match self.repo.head() {
            Ok(h) => h,
            Err(_) => return Ok(false), // No head = no commits
        };

        let target = head
            .target()
            .ok_or_else(|| MsError::Git(git2::Error::from_str("HEAD is not a commit")))?;
        let commit = self.repo.find_commit(target)?;
        let tree = commit.tree().map_err(MsError::Git)?;

        match tree.get_path(&path) {
            Ok(_) => Ok(true),
            Err(e) if e.code() == ErrorCode::NotFound => Ok(false),
            Err(e) => Err(MsError::Git(e)),
        }
    }

    /// Start each archive publication from committed state. A failed transaction
    /// may leave a different companion snapshot staged; preserving an artifact
    /// means preserving HEAD, never inheriting that abandoned index entry.
    fn publication_index(&self) -> Result<git2::Index> {
        let mut index = self.repo.index()?;
        match self.repo.head() {
            Ok(head) => index.read_tree(&head.peel_to_commit()?.tree()?)?,
            Err(err) if matches!(err.code(), ErrorCode::UnbornBranch | ErrorCode::NotFound) => {
                index.clear()?;
            }
            Err(err) => return Err(err.into()),
        }
        Ok(index)
    }

    /// Read an archived artifact from HEAD, never from a partial working-tree write.
    fn read_committed_file(
        &self,
        skill_id: &str,
        name: &str,
        max_bytes: Option<usize>,
    ) -> Result<Option<Vec<u8>>> {
        let skill_dir = self
            .skill_path(skill_id)
            .ok_or_else(|| MsError::ValidationFailed("invalid skill archive ID".to_string()))?;
        let head = match self.repo.head() {
            Ok(head) => head,
            Err(err) if matches!(err.code(), ErrorCode::UnbornBranch | ErrorCode::NotFound) => {
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        let tree = head.peel_to_commit()?.tree()?;
        let relative = skill_dir.strip_prefix(&self.root).map_err(|err| {
            MsError::ValidationFailed(format!("invalid skill archive path: {err}"))
        })?;
        let entry = match tree.get_path(&relative.join(name)) {
            Ok(entry) => entry,
            Err(err) if err.code() == ErrorCode::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let blob = self.repo.find_blob(entry.id())?;
        if max_bytes.is_some_and(|limit| blob.size() > limit) {
            return Err(MsError::ValidationFailed(format!(
                "committed artifact {skill_id}/{name} exceeds the size limit"
            )));
        }
        Ok(Some(blob.content().to_vec()))
    }

    pub fn read_committed_skill(&self, skill_id: &str) -> Result<Option<SkillSpec>> {
        self.read_committed_file(skill_id, "skill.spec.json", None)?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(Into::into))
            .transpose()
    }

    pub fn read_committed_evidence(
        &self,
        skill_id: &str,
    ) -> Result<Option<crate::core::SkillEvidenceIndex>> {
        self.read_committed_file(skill_id, "evidence.json", None)?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(Into::into))
            .transpose()
    }

    /// Read and validate the exact companion snapshot from HEAD.
    /// Absence means a legacy package; an empty snapshot explicitly retires all companions.
    pub fn read_committed_assets(&self, skill_id: &str) -> Result<Option<AssetSnapshot>> {
        let Some(bytes) =
            self.read_committed_file(skill_id, "assets.json", Some(MAX_ASSET_SNAPSHOT_BYTES))?
        else {
            return Ok(None);
        };
        let snapshot: AssetSnapshot = serde_json::from_slice(&bytes)?;
        snapshot.validate()?;
        Ok(Some(snapshot))
    }

    /// Recovery must match the companion payload even when the skill spec is unchanged.
    pub fn skill_package_committed(
        &self,
        spec: &SkillSpec,
        evidence: Option<&crate::core::SkillEvidenceIndex>,
        assets: Option<&AssetSnapshot>,
    ) -> Result<bool> {
        if !self.skill_payload_committed(spec, evidence)? {
            return Ok(false);
        }
        if let Some(expected) = assets {
            expected.validate()?;
            return Ok(self.read_committed_assets(&spec.metadata.id)?.as_ref() == Some(expected));
        }
        Ok(true)
    }

    /// Verify the transaction's actual payload, not an older version with the same ID.
    pub fn skill_payload_committed(
        &self,
        spec: &SkillSpec,
        evidence: Option<&crate::core::SkillEvidenceIndex>,
    ) -> Result<bool> {
        let Some(committed) = self.read_committed_skill(&spec.metadata.id)? else {
            return Ok(false);
        };
        if serde_json::to_value(&committed)? != serde_json::to_value(spec)? {
            return Ok(false);
        }
        if let Some(expected) = evidence {
            let Some(committed) = self.read_committed_evidence(&spec.metadata.id)? else {
                return Ok(false);
            };
            return Ok(serde_json::to_value(committed)? == serde_json::to_value(expected)?);
        }
        Ok(true)
    }

    pub fn list_skill_ids(&self) -> Result<Vec<String>> {
        let base = self.root.join("skills/by-id");
        if !base.exists() {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for entry in fs::read_dir(base)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                if let Some(name) = entry.file_name().to_str() {
                    ids.push(name.to_string());
                }
            }
        }
        ids.sort();
        Ok(ids)
    }

    /// Efficiently get modification times for many files in a single pass.
    /// Paths must be relative to the repository root.
    pub fn get_bulk_last_modified(
        &self,
        paths: &[PathBuf],
    ) -> Result<HashMap<PathBuf, DateTime<Utc>>> {
        let mut results = HashMap::new();
        let mut pending: HashSet<PathBuf> = paths.iter().cloned().collect();

        if pending.is_empty() {
            return Ok(results);
        }

        let mut revwalk = self.repo.revwalk()?;
        match self.repo.head() {
            Ok(head) => {
                if let Some(oid) = head.target() {
                    revwalk.push(oid)?;
                } else {
                    // No commits yet
                    return Ok(results);
                }
            }
            Err(_) => return Ok(results),
        }
        revwalk
            .set_sorting(git2::Sort::TIME)
            .map_err(MsError::Git)?;

        // Iterate commits
        for oid in revwalk {
            let oid = oid.map_err(MsError::Git)?;
            let commit = self.repo.find_commit(oid)?;
            let tree = commit.tree().map_err(MsError::Git)?;

            let parent_tree = if let Ok(parent) = commit.parent(0) {
                Some(parent.tree().map_err(MsError::Git)?)
            } else {
                None
            };

            let diff = self
                .repo
                .diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)
                .map_err(MsError::Git)?;

            // Check modified files in this commit
            for delta in diff.deltas() {
                if let Some(path) = delta.new_file().path() {
                    let path_buf = path.to_path_buf();
                    if pending.contains(&path_buf) {
                        let time = DateTime::from_timestamp(commit.time().seconds(), 0)
                            .ok_or_else(|| MsError::Git(git2::Error::from_str("invalid time")))?;
                        results.insert(path_buf.clone(), time);
                        pending.remove(&path_buf);
                    }
                }
            }

            if pending.is_empty() {
                break;
            }
        }

        Ok(results)
    }

    pub fn recent_commits(&self, limit: usize) -> Result<Vec<SkillCommit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let mut revwalk = self.repo.revwalk()?;
        match self.repo.head() {
            Ok(head) => {
                if let Some(oid) = head.target() {
                    revwalk.push(oid)?;
                } else {
                    return Ok(Vec::new());
                }
            }
            Err(err) if err.code() == ErrorCode::UnbornBranch => return Ok(Vec::new()),
            Err(err) if err.code() == ErrorCode::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(MsError::Git(err)),
        }

        let mut commits = Vec::new();
        for oid in revwalk.take(limit) {
            let oid = oid.map_err(MsError::Git)?;
            let commit = self.repo.find_commit(oid)?;
            // git2 0.21: `summary()` returns `Result<Option<&str>, Error>`
            // (errors on non-UTF8). Fall back to an empty summary in either case.
            let message = commit
                .summary()
                .ok()
                .flatten()
                .unwrap_or_default()
                .to_string();
            commits.push(SkillCommit {
                oid: oid.to_string(),
                message,
            });
        }

        Ok(commits)
    }

    /// Write a skill spec + compiled markdown into the archive and commit.
    pub fn write_skill(&self, spec: &SkillSpec) -> Result<SkillCommit> {
        self.write_skill_packages(&[(spec, None, None)])
    }

    /// Write multiple skill specs + compiled markdown into the archive in a single commit.
    pub fn write_skills_batch(&self, specs: &[&SkillSpec]) -> Result<SkillCommit> {
        let items: Vec<_> = specs.iter().map(|spec| (*spec, None)).collect();
        self.write_skills_batch_with_evidence(&items)
    }

    /// Commit canonical skills and their provenance, preserving existing companion snapshots.
    pub fn write_skills_batch_with_evidence(
        &self,
        skills: &[(&SkillSpec, Option<&crate::core::SkillEvidenceIndex>)],
    ) -> Result<SkillCommit> {
        let packages: Vec<_> = skills
            .iter()
            .map(|(spec, evidence)| (*spec, *evidence, None))
            .collect();
        self.write_skill_packages(&packages)
    }

    /// Nonmutating startup probe. The caller acquires GlobalLock before replay.
    pub fn has_pending_publications(root: &Path) -> Result<bool> {
        publication::has_pending(root)
    }

    /// Recover canonical directory swaps before inspecting SQLite/Git 2PC state.
    /// Caller must hold GlobalLock when coordinating concurrent writers.
    pub fn recover_publications(&self) -> Result<usize> {
        publication::recover(self)
    }

    /// Atomically version canonical skills, provenance, and captured companions.
    /// None preserves an existing snapshot; Some(empty) records an empty package.
    ///
    /// Complete directories are prepared and synced before any live path changes.
    /// The Git commit decides whether recovery completes or restores the originals.
    pub fn write_skill_packages(
        &self,
        skills: &[(
            &SkillSpec,
            Option<&crate::core::SkillEvidenceIndex>,
            Option<&AssetSnapshot>,
        )],
    ) -> Result<SkillCommit> {
        self.write_skill_packages_with_message(skills, None)
    }

    pub(crate) fn write_skill_packages_with_message(
        &self,
        skills: &[(
            &SkillSpec,
            Option<&crate::core::SkillEvidenceIndex>,
            Option<&AssetSnapshot>,
        )],
        message: Option<&str>,
    ) -> Result<SkillCommit> {
        self.recover_publications()?;
        let (publication, commit) = self.prepare_skill_packages(skills, message)?;
        publication.publish()?;
        publication.commit(&self.repo)?;
        publication.finish(&self.repo)?;
        Ok(commit)
    }

    fn prepare_skill_packages(
        &self,
        skills: &[(
            &SkillSpec,
            Option<&crate::core::SkillEvidenceIndex>,
            Option<&AssetSnapshot>,
        )],
        message: Option<&str>,
    ) -> Result<(publication::CanonicalPublication, SkillCommit)> {
        self.require_durable_writes()?;
        if skills.is_empty() {
            return Err(MsError::ValidationFailed(
                "cannot commit an empty skill batch".to_string(),
            ));
        }
        let mut ids = HashSet::new();
        for (spec, _, assets) in skills {
            if let Some(snapshot) = assets {
                snapshot.validate()?;
            }
            let id = &spec.metadata.id;
            if id.trim().is_empty() {
                return Err(MsError::ValidationFailed(
                    "skill id must be non-empty".into(),
                ));
            }
            if id.contains("..") || id.contains('/') || id.contains('\\') {
                return Err(MsError::ValidationFailed(
                    "skill id must not contain path traversal sequences".into(),
                ));
            }
            if self.skill_path(id).is_none() || !ids.insert(id) {
                return Err(MsError::ValidationFailed(format!(
                    "invalid or duplicate canonical skill ID: {id}"
                )));
            }
        }

        let mut publication = publication::CanonicalPublication::new(self)?;
        // A separate index ensures interrupted preparation cannot stage partial
        // artifacts in the user's live repository index.
        let mut index = git2::Index::open(&publication.index_path())?;
        if let Some(parent) = publication.parent()? {
            index.read_tree(&self.repo.find_commit(parent)?.tree()?)?;
        }
        for (spec, evidence, assets) in skills {
            let skill_id = &spec.metadata.id;
            let skill_dir = publication.stage(self, skill_id)?;
            let mut names = vec![
                "metadata.yaml",
                "skill.spec.json",
                "spec.lens.json",
                "SKILL.md",
                "evidence.json",
                "slices.json",
                "usage-log.jsonl",
            ];
            let preserved_assets = if assets.is_none() {
                self.read_committed_file(skill_id, "assets.json", Some(MAX_ASSET_SNAPSHOT_BYTES))?
            } else {
                None
            };
            if assets.is_some() || preserved_assets.is_some() {
                names.push("assets.json");
            }
            for name in &names {
                let path = skill_dir.join(name);
                match fs::symlink_metadata(&path) {
                    Ok(meta) if !meta.is_file() => {
                        return Err(MsError::ValidationFailed(format!(
                            "canonical generated artifact is not a regular file: {skill_id}/{name}"
                        )));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            for name in ["evidence", "tests"] {
                let path = skill_dir.join(name);
                match fs::symlink_metadata(&path) {
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        fs::create_dir(&path)?;
                    }
                    Err(error) => return Err(error.into()),
                }
            }

            let (compiled_markdown, lens_mapping) = compile_with_lens(spec)?;
            let slice_index = crate::core::slicing::SkillSlicer::slice(spec);
            let evidence_index = match evidence.cloned() {
                Some(evidence) => evidence,
                None => self
                    .read_committed_evidence(skill_id)?
                    .unwrap_or_else(|| build_default_evidence_index(spec)),
            };
            write_string(
                &skill_dir.join("metadata.yaml"),
                &serde_yaml::to_string(&spec.metadata)?,
            )?;
            write_string(
                &skill_dir.join("skill.spec.json"),
                &serde_json::to_string_pretty(spec)?,
            )?;
            write_string(&skill_dir.join("SKILL.md"), &compiled_markdown)?;
            write_string(
                &skill_dir.join("spec.lens.json"),
                &serde_json::to_string_pretty(&lens_mapping)?,
            )?;
            write_string(
                &skill_dir.join("evidence.json"),
                &serde_json::to_string_pretty(&evidence_index)?,
            )?;
            write_string(
                &skill_dir.join("slices.json"),
                &serde_json::to_string_pretty(&slice_index)?,
            )?;
            if let Some(snapshot) = assets {
                write_string(
                    &skill_dir.join("assets.json"),
                    &serde_json::to_string_pretty(snapshot)?,
                )?;
            } else if let Some(bytes) = preserved_assets {
                // None preserves the committed snapshot, never an abandoned
                // partial live sidecar from an earlier interrupted write.
                fs::write(skill_dir.join("assets.json"), bytes)?;
            }
            ensure_file(&skill_dir.join("usage-log.jsonl"))?;
            for name in names {
                if name == "assets.json" && assets.is_none() {
                    continue;
                }
                add_prepared_path(
                    &self.repo,
                    &mut index,
                    &skill_dir.join(name),
                    &format!("skills/by-id/{skill_id}/{name}"),
                )?;
            }
        }
        index.write()?;
        let tree_id = index.write_tree_to(&self.repo)?;
        let tree = self.repo.find_tree(tree_id)?;
        let message = if let Some(message) = message {
            message.to_owned()
        } else if skills.len() == 1 {
            format!("Update skill {}", skills[0].0.metadata.id)
        } else {
            format!("Update {} skills", skills.len())
        };
        let parents = publication
            .parent()?
            .map(|oid| self.repo.find_commit(oid))
            .transpose()?;
        let parent_refs: Vec<_> = parents.iter().collect();
        // Creating the object does not decide the transaction. Only the later
        // compare-and-swap of HEAD, after directory publication, commits it.
        let oid = self.repo.commit(
            None,
            &self.signature,
            &self.signature,
            &message,
            &tree,
            &parent_refs,
        )?;
        publication.seal(oid)?;
        Ok((
            publication,
            SkillCommit {
                oid: oid.to_string(),
                message,
            },
        ))
    }

    /// Read a skill spec from the archive.
    pub fn read_skill(&self, skill_id: &str) -> Result<SkillSpec> {
        let skill_path = self.skill_path(skill_id).ok_or_else(|| {
            MsError::ValidationFailed("skill id contains path traversal sequences".to_string())
        })?;
        let spec_path = skill_path.join("skill.spec.json");
        let contents = fs::read_to_string(spec_path)?;
        let spec = serde_json::from_str(&contents)?;
        Ok(spec)
    }

    /// Read skill metadata from the archive.
    pub fn read_metadata(&self, skill_id: &str) -> Result<SkillMetadata> {
        let skill_path = self.skill_path(skill_id).ok_or_else(|| {
            MsError::ValidationFailed("skill id contains path traversal sequences".to_string())
        })?;
        let metadata_path = skill_path.join("metadata.yaml");
        let contents = fs::read_to_string(metadata_path)?;
        let metadata = serde_yaml::from_str(&contents)?;
        Ok(metadata)
    }

    /// Delete a skill directory and commit the removal.
    pub fn delete_skill(&self, skill_id: &str) -> Result<SkillCommit> {
        self.require_durable_writes()?;
        self.recover_publications()?;
        let skill_dir = self.skill_path(skill_id).ok_or_else(|| {
            MsError::ValidationFailed("skill id contains path traversal sequences".to_string())
        })?;
        if !skill_dir.exists() {
            return Err(MsError::SkillNotFound(skill_id.to_string()));
        }
        let tombstone_dir = tombstone_skill_dir(&self.root, &skill_dir)?;

        let mut index = self.publication_index()?;
        let rel = skill_dir.strip_prefix(&self.root).map_err(|_| {
            MsError::ValidationFailed("skill path not under archive root".to_string())
        })?;
        index.remove_dir(rel, 0)?;
        add_dir_recursive(&mut index, &self.root, &tombstone_dir)?;
        index.write()?;

        let tree_id = index.write_tree()?;
        let tree = self.repo.find_tree(tree_id)?;
        let message = format!("Tombstone skill {skill_id}");
        let oid = commit_with_parents(&self.repo, &self.signature, &tree, &message)?;

        Ok(SkillCommit {
            oid: oid.to_string(),
            message,
        })
    }

    fn ensure_structure(root: &Path) -> Result<()> {
        fs::create_dir_all(root.join("skills/by-id"))?;
        fs::create_dir_all(root.join("skills/by-source"))?;
        fs::create_dir_all(root.join("builds"))?;
        fs::create_dir_all(root.join("bundles/published"))?;
        let readme = root.join("README.md");
        if !readme.exists() {
            write_string(
                &readme,
                "# ms archive\n\nThis directory contains the ms skill archive.\n",
            )?;
        }
        Ok(())
    }
}

fn tombstone_skill_dir(root: &Path, skill_dir: &Path) -> Result<PathBuf> {
    let tombstones = root.join("tombstones");
    fs::create_dir_all(&tombstones)?;
    let name = skill_dir
        .file_name()
        .ok_or_else(|| MsError::ValidationFailed("invalid skill directory".to_string()))?;
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S");
    let tombstone = tombstones.join(format!("{}_{}", name.to_string_lossy(), stamp));
    fs::rename(skill_dir, &tombstone)?;
    Ok(tombstone)
}

fn build_default_evidence_index(spec: &SkillSpec) -> crate::core::skill::SkillEvidenceIndex {
    let total_rules = spec
        .sections
        .iter()
        .flat_map(|s| s.blocks.iter())
        .filter(|b| b.block_type == crate::core::BlockType::Rule)
        .count();
    crate::core::skill::SkillEvidenceIndex {
        rules: std::collections::BTreeMap::new(),
        coverage: crate::core::skill::EvidenceCoverage {
            total_rules,
            rules_with_evidence: 0,
            avg_confidence: 0.0,
        },
    }
}

fn write_string(path: &Path, contents: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, contents)?;
    Ok(())
}

fn ensure_file(path: &Path) -> Result<()> {
    if !path.exists() {
        write_string(path, "")?;
    }
    Ok(())
}

/// Add staged bytes under their canonical Git path, never their staging path.
fn add_prepared_path(
    repo: &Repository,
    index: &mut git2::Index,
    source: &Path,
    canonical_path: &str,
) -> Result<()> {
    let bytes = fs::read(source)?;
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(source)?.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = false;
    let entry = git2::IndexEntry {
        ctime: git2::IndexTime::new(0, 0),
        mtime: git2::IndexTime::new(0, 0),
        dev: 0,
        ino: 0,
        mode: if executable { 0o100755 } else { 0o100644 },
        uid: 0,
        gid: 0,
        file_size: u32::try_from(bytes.len()).map_err(|_| {
            MsError::ValidationFailed("canonical artifact is too large for Git".into())
        })?,
        id: repo.blob(&bytes)?,
        flags: 0,
        flags_extended: 0,
        path: canonical_path.as_bytes().to_vec(),
    };
    index.add(&entry)?;
    Ok(())
}

fn add_path(index: &mut git2::Index, root: &Path, path: &Path) -> Result<()> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| MsError::ValidationFailed("path not under archive root".to_string()))?;
    index.add_path(rel)?;
    Ok(())
}

fn add_dir_recursive(index: &mut git2::Index, root: &Path, dir: &Path) -> Result<()> {
    for entry in walkdir::WalkDir::new(dir) {
        let entry = entry.map_err(|err| MsError::Config(format!("walk tombstone: {err}")))?;
        if entry.file_type().is_file() {
            add_path(index, root, entry.path())?;
        }
    }
    Ok(())
}

fn commit_with_parents(
    repo: &Repository,
    signature: &Signature,
    tree: &git2::Tree<'_>,
    message: &str,
) -> Result<Oid> {
    let parents = match repo.head() {
        Ok(head) => {
            if let Some(oid) = head.target() {
                vec![repo.find_commit(oid)?]
            } else {
                Vec::new()
            }
        }
        Err(err) if err.code() == ErrorCode::UnbornBranch => Vec::new(),
        Err(err) if err.code() == ErrorCode::NotFound => Vec::new(),
        Err(err) => return Err(MsError::Git(err)),
    };

    let parent_refs: Vec<&Commit<'_>> = parents.iter().collect();
    let oid = repo.commit(
        Some("HEAD"),
        signature,
        signature,
        message,
        tree,
        &parent_refs,
    )?;
    Ok(oid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_spec(id: &str) -> SkillSpec {
        SkillSpec {
            format_version: SkillSpec::FORMAT_VERSION.to_string(),
            metadata: crate::core::SkillMetadata {
                id: id.to_string(),
                name: "Sample Skill".to_string(),
                version: "1.0.0".to_string(),
                description: "Sample description".to_string(),
                ..Default::default()
            },
            sections: vec![crate::core::SkillSection {
                id: "intro".to_string(),
                title: "Introduction".to_string(),
                blocks: vec![crate::core::SkillBlock {
                    id: "block-1".to_string(),
                    block_type: crate::core::BlockType::Text,
                    content: "Hello".to_string(),
                }],
            }],
            ..Default::default()
        }
    }

    #[test]
    fn diagnostic_open_does_not_initialize_or_reconfigure_an_archive() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing/archive");
        assert!(GitArchive::open_existing_readonly(&missing).is_err());
        assert!(!dir.path().join("missing").exists());

        let archive_path = dir.path().join("archive");
        drop(Repository::init(&archive_path).unwrap());
        let config_path = archive_path.join(".git/config");
        let original = fs::read(&config_path).unwrap();
        let archive = GitArchive::open_existing_readonly(&archive_path).unwrap();
        assert!(archive.read_committed_skill("absent").unwrap().is_none());
        assert_eq!(fs::read(&config_path).unwrap(), original);
        for path in ["README.md", "skills", "builds", "bundles"] {
            assert!(!archive_path.join(path).exists());
        }
    }

    #[test]
    fn clean_package_guard_preserves_tracked_edits_and_untracked_additions() {
        let dir = tempdir().unwrap();
        let archive = GitArchive::open(dir.path().join("archive")).unwrap();
        let source = dir.path().join("source");
        fs::create_dir_all(source.join("references")).unwrap();
        fs::write(source.join("SKILL.md"), "# Source\n").unwrap();
        fs::write(source.join("references/guide.md"), "Captured companion").unwrap();
        let assets = crate::core::assets::discover(&source.join("SKILL.md")).unwrap();
        let spec = sample_spec("merge-clean");
        archive
            .write_skill_packages(&[(&spec, None, Some(&assets))])
            .unwrap();
        let package = archive.skill_path(&spec.metadata.id).unwrap();
        archive
            .require_clean_skill_package(&spec.metadata.id)
            .unwrap();
        assert!(archive.require_clean_skill_package("*").is_err());
        for name in ["SKILL.md", "evidence.json", "assets.json"] {
            let path = package.join(name);
            let committed = fs::read(&path).unwrap();
            fs::write(&path, "An unpublished edit that must survive.").unwrap();
            assert!(
                archive
                    .require_clean_skill_package(&spec.metadata.id)
                    .is_err(),
                "{name}"
            );
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                "An unpublished edit that must survive."
            );
            if name == "assets.json" {
                let relative = Path::new("skills/by-id").join(&spec.metadata.id).join(name);
                let mut index = archive.repo.index().unwrap();
                index.add_path(&relative).unwrap();
                index.write().unwrap();
                fs::write(&path, &committed).unwrap();
                assert!(
                    archive
                        .require_clean_skill_package(&spec.metadata.id)
                        .is_err()
                );
                index.add_path(&relative).unwrap();
                index.write().unwrap();
            } else {
                fs::write(&path, committed).unwrap();
            }
            archive
                .require_clean_skill_package(&spec.metadata.id)
                .unwrap();
        }
        // Dirty packages elsewhere in the archive do not block this merge.
        let other = sample_spec("unrelated");
        archive.write_skill(&other).unwrap();
        fs::write(
            archive.skill_path("unrelated").unwrap().join("SKILL.md"),
            "Unrelated edit",
        )
        .unwrap();
        archive
            .require_clean_skill_package(&spec.metadata.id)
            .unwrap();
        fs::create_dir_all(package.join("references")).unwrap();
        let addition = package.join("references/unpublished.md");
        fs::write(&addition, "Untracked content").unwrap();
        assert!(
            archive
                .require_clean_skill_package(&spec.metadata.id)
                .is_err()
        );
        assert_eq!(fs::read_to_string(addition).unwrap(), "Untracked content");
        assert_eq!(
            archive.read_committed_assets(&spec.metadata.id).unwrap(),
            Some(assets)
        );
    }

    #[test]
    fn test_committed_companions_survive_source_moves_and_ignore_partial_writes() {
        let dir = tempdir().unwrap();
        let archive = GitArchive::open(dir.path().join("archive")).unwrap();
        let source = dir.path().join("source");
        fs::create_dir_all(source.join("references")).unwrap();
        fs::write(source.join("SKILL.md"), "# Source\n").unwrap();
        fs::write(
            source.join("references/guide.md"),
            "Archived instructions.\n",
        )
        .unwrap();
        let assets = crate::core::assets::discover(&source.join("SKILL.md")).unwrap();
        let spec = sample_spec("companions");
        archive
            .write_skill_packages(&[(&spec, None, Some(&assets))])
            .unwrap();
        fs::rename(&source, dir.path().join("moved-source")).unwrap();
        let snapshot_path = archive
            .skill_path("companions")
            .unwrap()
            .join("assets.json");
        fs::write(&snapshot_path, "a partial uncommitted write").unwrap();
        assert_eq!(
            archive.read_committed_assets("companions").unwrap(),
            Some(assets.clone())
        );
        assert!(
            archive
                .skill_package_committed(&spec, None, Some(&assets))
                .unwrap()
        );

        // Existing callers that only write a spec/evidence do not erase companions.
        archive
            .write_skills_batch_with_evidence(&[(&spec, None)])
            .unwrap();
        assert_eq!(
            archive.read_committed_assets("companions").unwrap(),
            Some(assets.clone())
        );
        let empty = AssetSnapshot::default();
        assert!(
            !archive
                .skill_package_committed(&spec, None, Some(&empty))
                .unwrap()
        );
        archive
            .write_skill_packages(&[(&spec, None, Some(&empty))])
            .unwrap();
        assert_eq!(
            archive.read_committed_assets("companions").unwrap(),
            Some(empty)
        );
        assert!(
            !archive
                .skill_package_committed(&spec, None, Some(&assets))
                .unwrap()
        );
    }

    #[test]
    fn test_preserved_companions_ignore_abandoned_staged_snapshots() {
        let dir = tempdir().unwrap();
        let archive = GitArchive::open(dir.path().join("archive")).unwrap();
        let source = dir.path().join("source");
        fs::create_dir_all(source.join("scripts")).unwrap();
        fs::write(source.join("SKILL.md"), "# Source\n").unwrap();
        fs::write(source.join("scripts/run.sh"), "echo original\n").unwrap();
        let original = crate::core::assets::discover(&source.join("SKILL.md")).unwrap();
        let spec = sample_spec("staged-companions");
        archive
            .write_skill_packages(&[(&spec, None, Some(&original))])
            .unwrap();
        fs::write(source.join("scripts/run.sh"), "echo abandoned\n").unwrap();
        let abandoned = crate::core::assets::discover(&source.join("SKILL.md")).unwrap();
        let assets_path = archive
            .skill_path(&spec.metadata.id)
            .unwrap()
            .join("assets.json");
        let evidence_path = archive
            .skill_path(&spec.metadata.id)
            .unwrap()
            .join("evidence.json");
        let original_evidence = archive
            .read_committed_evidence(&spec.metadata.id)
            .unwrap()
            .unwrap();
        let mut abandoned_evidence = original_evidence.clone();
        abandoned_evidence.coverage.total_rules = 19;
        for single_write in [false, true] {
            write_string(&assets_path, &serde_json::to_string(&abandoned).unwrap()).unwrap();
            write_string(
                &evidence_path,
                &serde_json::to_string(&abandoned_evidence).unwrap(),
            )
            .unwrap();
            let mut staged = archive.repo.index().unwrap();
            add_path(&mut staged, &archive.root, &assets_path).unwrap();
            add_path(&mut staged, &archive.root, &evidence_path).unwrap();
            staged.write().unwrap();
            drop(staged);
            if single_write {
                archive.write_skill(&spec).unwrap();
            } else {
                archive
                    .write_skill_packages(&[(&spec, None, None)])
                    .unwrap();
            }
            assert_eq!(
                archive.read_committed_assets(&spec.metadata.id).unwrap(),
                Some(original.clone())
            );
            assert_eq!(
                serde_json::to_value(
                    archive
                        .read_committed_evidence(&spec.metadata.id)
                        .unwrap()
                        .unwrap()
                )
                .unwrap(),
                serde_json::to_value(&original_evidence).unwrap(),
            );
        }
    }

    #[test]
    fn test_committed_companion_reader_rejects_tampered_payloads() {
        let dir = tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let spec = sample_spec("tampered-companions");
        archive
            .write_skill_packages(&[(&spec, None, Some(&AssetSnapshot::default()))])
            .unwrap();
        let assets_path = archive
            .skill_path(&spec.metadata.id)
            .unwrap()
            .join("assets.json");
        let tampered = serde_json::json!({
            "format_version": 1,
            "files": [{
                "path": "scripts/run.sh",
                "kind": "script",
                "encoding": "utf8",
                "size_bytes": 8,
                "sha256": "incorrect",
                "executable": false,
                "content": "echo ok\n"
            }]
        });
        write_string(&assets_path, &serde_json::to_string(&tampered).unwrap()).unwrap();
        let mut index = archive.repo.index().unwrap();
        add_path(&mut index, &archive.root, &assets_path).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = archive.repo.find_tree(tree_id).unwrap();
        commit_with_parents(
            &archive.repo,
            &archive.signature,
            &tree,
            "Corrupt snapshot fixture",
        )
        .unwrap();
        assert!(archive.read_committed_assets(&spec.metadata.id).is_err());
    }

    #[test]
    fn test_archive_init() {
        let dir = tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();

        assert!(dir.path().join(".git").exists());
        assert!(archive.root().join("skills/by-id").exists());
        assert!(archive.root().join("builds").exists());
        assert!(archive.root().join("README.md").exists());
    }

    #[test]
    fn test_skill_write_read() {
        let dir = tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();

        let spec = sample_spec("test-skill");
        archive.write_skill(&spec).unwrap();

        let skill_dir = dir.path().join("skills/by-id/test-skill");
        assert!(skill_dir.join("skill.spec.json").exists());
        assert!(skill_dir.join("SKILL.md").exists());
        assert!(skill_dir.join("metadata.yaml").exists());

        let read_spec = archive.read_skill("test-skill").unwrap();
        assert_eq!(read_spec.metadata.id, "test-skill");

        let metadata = archive.read_metadata("test-skill").unwrap();
        assert_eq!(metadata.id, "test-skill");
        assert!(skill_dir.join("evidence").exists());
        assert!(skill_dir.join("tests").exists());
        assert!(skill_dir.join("usage-log.jsonl").exists());
    }

    #[test]
    fn test_git_history() {
        let dir = tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();

        let spec = sample_spec("hist-skill");
        let commit = archive.write_skill(&spec).unwrap();

        assert!(!commit.oid.is_empty());
        assert!(commit.message.contains("hist-skill"));
    }

    #[test]
    fn test_skill_delete() {
        let dir = tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();

        let spec = sample_spec("delete-skill");
        archive.write_skill(&spec).unwrap();
        let commit = archive.delete_skill("delete-skill").unwrap();
        assert!(commit.message.contains("delete-skill"));
        assert!(!dir.path().join("skills/by-id/delete-skill").exists());
    }

    #[test]
    fn test_list_skill_ids() {
        let dir = tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let spec_a = sample_spec("alpha");
        let spec_b = sample_spec("beta");
        archive.write_skill(&spec_b).unwrap();
        archive.write_skill(&spec_a).unwrap();

        let ids = archive.list_skill_ids().unwrap();
        assert_eq!(ids, vec!["alpha".to_string(), "beta".to_string()]);
    }

    #[test]
    fn test_recent_commits() {
        let dir = tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let spec = sample_spec("recent-skill");
        archive.write_skill(&spec).unwrap();

        let commits = archive.recent_commits(5).unwrap();
        assert!(!commits.is_empty());
        assert!(commits[0].message.contains("recent-skill"));
    }

    #[test]
    fn test_path_traversal_blocked() {
        let dir = tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();

        // Test that path traversal is blocked in skill_path
        assert!(archive.skill_path("../etc/passwd").is_none());
        assert!(archive.skill_path("foo/../bar").is_none());
        assert!(archive.skill_path("foo/bar").is_none());
        assert!(archive.skill_path("foo\\bar").is_none());

        // Test valid skill_id passes
        assert!(archive.skill_path("valid-skill").is_some());
        assert!(archive.skill_path("skill_123").is_some());

        // Test that write_skill rejects path traversal
        let mut spec = sample_spec("../malicious");
        let err = archive.write_skill(&spec).unwrap_err();
        assert!(err.to_string().contains("path traversal"));

        // Test that read_skill rejects path traversal
        spec.metadata.id = "valid-skill".to_string();
        archive.write_skill(&spec).unwrap();
        let err = archive.read_skill("../malicious").unwrap_err();
        assert!(err.to_string().contains("path traversal"));

        // Test that skill_exists returns false for path traversal
        assert!(!archive.skill_exists("../etc/passwd"));
    }

    #[test]
    fn test_dot_skill_id_should_fail() {
        let dir = tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();

        // Currently this might pass if the bug exists (we want it to return None or Err)
        // If it returns Some, it means we can write to the parent directory
        let path = archive.skill_path(".");
        assert!(path.is_none(), "Should reject '.' as skill ID");
    }

    #[test]
    fn test_skill_committed() {
        let dir = tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();

        let spec = sample_spec("comm-skill");

        // Not committed yet
        assert!(!archive.skill_committed("comm-skill").unwrap());

        // Write and commit
        archive.write_skill(&spec).unwrap();

        // Now committed
        assert!(archive.skill_committed("comm-skill").unwrap());

        // Create a file manually (uncommitted)
        let uncomm_dir = dir.path().join("skills/by-id/uncomm-skill");
        fs::create_dir_all(&uncomm_dir).unwrap();
        fs::write(uncomm_dir.join("skill.spec.json"), "{}").unwrap();

        // Should exist on disk but not committed
        assert!(archive.skill_exists("uncomm-skill"));
        assert!(!archive.skill_committed("uncomm-skill").unwrap());
    }
}
