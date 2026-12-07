//! Recoverable publication of complete canonical directories.
//!
//! The Git commit is the decision record for the existing SQLite/Git 2PC.
//! An immutable filesystem journal only bridges directory renames: before the
//! commit becomes reachable, recovery restores the exact original directories;
//! after it becomes reachable, recovery finishes the prepared publication.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use git2::{ErrorCode, Oid, Repository};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::GitArchive;
use crate::error::{MsError, Result};

const JOURNALS: &str = "builds/.canonical-publications";

#[derive(Debug, Serialize, Deserialize)]
struct DirectoryChange {
    skill_id: String,
    original: Option<String>,
    prepared: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Journal {
    version: u8,
    reference: String,
    original_commit: Option<String>,
    prepared_commit: String,
    original_index: Option<String>,
    original_index_clean: bool,
    directories: Vec<DirectoryChange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectoryState {
    Original,
    BetweenRenames,
    Published,
}

pub(super) struct CanonicalPublication {
    root: PathBuf,
    directory: PathBuf,
    journal: Journal,
}

impl CanonicalPublication {
    pub(super) fn new(archive: &GitArchive) -> Result<Self> {
        let (reference, original_commit) = head_state(archive.repo())?;
        let directory = archive
            .root()
            .join(JOURNALS)
            .join("active")
            .join(Uuid::new_v4().to_string());
        check_path(archive.root(), &directory)?;
        fs::create_dir_all(directory.join("next"))?;
        fs::create_dir_all(directory.join("previous"))?;
        let original_index = file_digest(&archive.repo().path().join("index"))?;
        let original_index_clean = if original_index.is_some() {
            let saved_index = directory.join("original.index");
            fs::copy(archive.repo().path().join("index"), &saved_index)?;
            if file_digest(&saved_index)? != original_index
                || file_digest(&archive.repo().path().join("index"))? != original_index
            {
                return Err(MsError::TransactionFailed(
                    "Git index changed while canonical publication was prepared".into(),
                ));
            }
            let mut index = git2::Index::open(&saved_index)?;
            if index.has_conflicts() {
                false
            } else if let Some(parent) = original_commit {
                index.write_tree_to(archive.repo())?
                    == archive.repo().find_commit(parent)?.tree_id()
            } else {
                index.is_empty()
            }
        } else {
            true
        };
        Ok(Self {
            root: archive.root().to_path_buf(),
            directory,
            journal: Journal {
                version: 1,
                reference,
                original_commit: original_commit.map(|oid| oid.to_string()),
                prepared_commit: String::new(),
                original_index,
                original_index_clean,
                directories: Vec::new(),
            },
        })
    }

    pub(super) fn index_path(&self) -> PathBuf {
        self.directory.join("prepared.index")
    }

    pub(super) fn parent(&self) -> Result<Option<Oid>> {
        self.journal
            .original_commit
            .as_deref()
            .map(Oid::from_str)
            .transpose()
            .map_err(Into::into)
    }

    /// Copy local files and links without ever writing through the live package.
    pub(super) fn stage(&mut self, archive: &GitArchive, skill_id: &str) -> Result<PathBuf> {
        let target = archive
            .skill_path(skill_id)
            .ok_or_else(|| MsError::ValidationFailed("invalid canonical skill ID".into()))?;
        check_path(&self.root, &target)?;
        let original = directory_digest(&target)?;
        let next = self
            .directory
            .join("next")
            .join(self.journal.directories.len().to_string());
        if original.is_some() {
            copy_directory(&target, &next)?;
            if directory_digest(&target)? != original || directory_digest(&next)? != original {
                return Err(self.conflict("the original package changed while it was copied"));
            }
        } else {
            fs::create_dir(&next)?;
        }
        self.journal.directories.push(DirectoryChange {
            skill_id: skill_id.to_string(),
            original,
            prepared: String::new(),
        });
        Ok(next)
    }

    /// No live path may change before this journal and every staged byte are durable.
    pub(super) fn seal(&mut self, commit: Oid) -> Result<()> {
        self.journal.prepared_commit = commit.to_string();
        for (position, change) in self.journal.directories.iter_mut().enumerate() {
            let next = self.directory.join("next").join(position.to_string());
            change.prepared = directory_digest(&next)?.ok_or_else(|| {
                MsError::TransactionFailed("prepared canonical directory disappeared".into())
            })?;
        }
        self.states()?;
        for change in &self.journal.directories {
            if change.original.is_some() {
                sync_tree(&self.root.join("skills/by-id").join(&change.skill_id))?;
            }
        }
        sync_tree(&self.directory)?;
        let temporary = self.directory.join("journal.prepared");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec_pretty(&self.journal)?)?;
        file.sync_all()?;
        fs::rename(temporary, self.directory.join("journal.json"))?;
        sync_ancestors(&self.root, &self.directory)
    }

    pub(super) fn publish(&self) -> Result<()> {
        // Validate the whole batch before changing its first directory.
        self.states()?;
        for position in 0..self.journal.directories.len() {
            let (target, next, previous) = self.paths(position);
            match self.state(position)? {
                DirectoryState::Original => {
                    if self.journal.directories[position].original.is_some() {
                        rename_synced(&self.root, &target, &previous)?;
                    }
                    rename_synced(&self.root, &next, &target)?;
                }
                DirectoryState::BetweenRenames => {
                    rename_synced(&self.root, &next, &target)?;
                }
                DirectoryState::Published => {}
            }
        }
        Ok(())
    }

    /// Advance only the exact reference and parent captured before staging.
    pub(super) fn commit(&self, repo: &Repository) -> Result<()> {
        if self
            .states()?
            .iter()
            .any(|state| *state != DirectoryState::Published)
        {
            return Err(self.conflict("canonical packages are not completely published"));
        }
        let (reference, current) = head_state(repo)?;
        if reference != self.journal.reference || current != self.parent()? {
            return Err(self.conflict("Git HEAD changed while canonical packages were prepared"));
        }
        let prepared = Oid::from_str(&self.journal.prepared_commit)?;
        let message = "ms: publish canonical packages";
        if let Some(parent) = current {
            repo.reference_matching(&reference, prepared, true, parent, message)?;
        } else {
            repo.reference(&reference, prepared, false, message)?;
        }
        // libgit2 atomically updates the ref; persist its containing directory.
        let reference_path = repo.path().join(&reference);
        if reference_path.is_file() {
            File::open(&reference_path)?.sync_all()?;
            sync_ancestors(
                repo.path(),
                reference_path.parent().ok_or_else(|| {
                    MsError::TransactionFailed("canonical reference has no parent".into())
                })?,
            )?;
        }
        Ok(())
    }

    pub(super) fn finish(self, repo: &Repository) -> Result<()> {
        self.states()?;
        self.refresh_index(repo)?;
        let completed = self.root.join(JOURNALS).join("completed");
        check_path(&self.root, &completed)?;
        fs::create_dir_all(&completed)?;
        let name = self
            .directory
            .file_name()
            .ok_or_else(|| MsError::TransactionFailed("canonical journal has no name".into()))?;
        rename_synced(&self.root, &self.directory, &completed.join(name))
    }

    /// The repository index is derived state, but a later user's staged changes
    /// must not be replaced when replaying an already committed publication.
    fn refresh_index(&self, repo: &Repository) -> Result<()> {
        let (_, head) = head_state(repo)?;
        if !self.journal.original_index_clean
            || head != Some(Oid::from_str(&self.journal.prepared_commit)?)
        {
            return Ok(());
        }
        let path = repo.path().join("index");
        if file_digest(&path)? != self.journal.original_index {
            return Ok(());
        }
        let mut index = repo.index()?;
        index.read(true)?;
        if file_digest(&path)? != self.journal.original_index {
            return Ok(());
        }
        index.read_tree(
            &repo
                .find_commit(Oid::from_str(&self.journal.prepared_commit)?)?
                .tree()?,
        )?;
        index.write()?;
        File::open(&path)?.sync_all()?;
        sync_directory(repo.path())
    }

    fn rollback(&self) -> Result<()> {
        self.states()?;
        for position in (0..self.journal.directories.len()).rev() {
            let (target, next, previous) = self.paths(position);
            match self.state(position)? {
                DirectoryState::Published => {
                    // Retain the attempted new bytes too; never delete either version.
                    rename_synced(&self.root, &target, &next)?;
                    if self.journal.directories[position].original.is_some() {
                        rename_synced(&self.root, &previous, &target)?;
                    }
                }
                DirectoryState::BetweenRenames => {
                    rename_synced(&self.root, &previous, &target)?;
                }
                DirectoryState::Original => {}
            }
        }
        Ok(())
    }

    fn paths(&self, position: usize) -> (PathBuf, PathBuf, PathBuf) {
        (
            self.root
                .join("skills/by-id")
                .join(&self.journal.directories[position].skill_id),
            self.directory.join("next").join(position.to_string()),
            self.directory.join("previous").join(position.to_string()),
        )
    }

    /// Locations plus sealed byte/mode/link fingerprints identify every rename
    /// boundary, including a second interruption during rollback.
    fn states(&self) -> Result<Vec<DirectoryState>> {
        (0..self.journal.directories.len())
            .map(|position| self.state(position))
            .collect()
    }

    fn state(&self, position: usize) -> Result<DirectoryState> {
        let change = &self.journal.directories[position];
        let (target, next, previous) = self.paths(position);
        for path in [&target, &next, &previous] {
            check_path(&self.root, path)?;
        }
        let live = directory_digest(&target)?;
        let staged = directory_digest(&next)?;
        let backup = directory_digest(&previous)?;
        let prepared = Some(change.prepared.clone());
        if live == change.original && staged == prepared && backup.is_none() {
            Ok(DirectoryState::Original)
        } else if change.original.is_some()
            && live.is_none()
            && staged == prepared
            && backup == change.original
        {
            Ok(DirectoryState::BetweenRenames)
        } else if live == prepared && staged.is_none() && backup == change.original {
            Ok(DirectoryState::Published)
        } else {
            Err(self.conflict(&format!(
                "canonical package {} or its saved files changed after preparation",
                change.skill_id
            )))
        }
    }

    fn conflict(&self, reason: &str) -> MsError {
        MsError::TransactionFailed(format!(
            "{reason}; no conflicting files were replaced. Inspect canonical recovery data at {}",
            self.directory.display()
        ))
    }

    fn validate(&self, archive: &GitArchive) -> Result<()> {
        if self.journal.version != 1 || self.journal.directories.is_empty() {
            return Err(self.conflict("invalid canonical publication journal"));
        }
        let mut ids = HashSet::new();
        for change in &self.journal.directories {
            if archive.skill_path(&change.skill_id).is_none() || !ids.insert(&change.skill_id) {
                return Err(self.conflict("invalid or duplicate canonical publication target"));
            }
        }
        let prepared = archive
            .repo()
            .find_commit(Oid::from_str(&self.journal.prepared_commit)?)?;
        match self.parent()? {
            Some(parent) if prepared.parent_count() == 1 && prepared.parent_id(0)? == parent => {}
            None if prepared.parent_count() == 0 => {}
            _ => return Err(self.conflict("canonical publication commit has a different parent")),
        }
        Ok(())
    }

    fn recover(self, archive: &GitArchive) -> Result<()> {
        self.validate(archive)?;
        // Preflight every package even if an unrelated later commit moved HEAD.
        self.states()?;
        let (_, head) = head_state(archive.repo())?;
        let prepared = Oid::from_str(&self.journal.prepared_commit)?;
        let committed = match head {
            Some(head) => head == prepared || archive.repo().graph_descendant_of(head, prepared)?,
            None => false,
        };
        if committed {
            let current_tree = archive
                .repo()
                .find_commit(
                    head.ok_or_else(|| self.conflict("missing committed canonical HEAD"))?,
                )?
                .tree()?;
            let prepared_tree = archive.repo().find_commit(prepared)?.tree()?;
            for change in &self.journal.directories {
                let path = Path::new("skills/by-id").join(&change.skill_id);
                if current_tree.get_path(&path)?.id() != prepared_tree.get_path(&path)?.id() {
                    return Err(
                        self.conflict("a later commit changed an affected canonical package")
                    );
                }
            }
            self.publish()?;
        } else if head == self.parent()? {
            self.rollback()?;
        } else {
            return Err(
                self.conflict("Git history diverged from an interrupted canonical publication")
            );
        }
        self.finish(archive.repo())
    }
}

pub(super) fn has_pending(root: &Path) -> Result<bool> {
    Ok(!pending_directories(root)?.is_empty())
}

pub(super) fn recover(archive: &GitArchive) -> Result<usize> {
    let directories = pending_directories(archive.root())?;
    let count = directories.len();
    for directory in directories {
        let journal = serde_json::from_slice(&fs::read(directory.join("journal.json"))?).map_err(
            |error| {
                MsError::TransactionFailed(format!(
                    "invalid canonical recovery journal at {}: {error}",
                    directory.display()
                ))
            },
        )?;
        CanonicalPublication {
            root: archive.root().to_path_buf(),
            directory,
            journal,
        }
        .recover(archive)?;
    }
    Ok(count)
}

fn pending_directories(root: &Path) -> Result<Vec<PathBuf>> {
    let active = root.join(JOURNALS).join("active");
    check_path(root, &active)?;
    let entries = match fs::read_dir(&active) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut directories = Vec::new();
    for entry in entries {
        let path = entry?.path();
        check_path(root, &path)?;
        let journal = path.join("journal.json");
        check_path(root, &journal)?;
        match fs::symlink_metadata(&journal) {
            Ok(meta) if meta.is_file() => directories.push(path),
            Ok(_) => {
                return Err(MsError::TransactionFailed(format!(
                    "canonical journal is not a regular file: {}",
                    journal.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    directories.sort();
    Ok(directories)
}

fn head_state(repo: &Repository) -> Result<(String, Option<Oid>)> {
    match repo.head() {
        Ok(head) => Ok((head.name()?.to_string(), Some(head.peel_to_commit()?.id()))),
        Err(error) if matches!(error.code(), ErrorCode::UnbornBranch | ErrorCode::NotFound) => {
            let head = repo.find_reference("HEAD")?;
            let target = head.symbolic_target()?.ok_or_else(|| {
                MsError::TransactionFailed("unborn Git HEAD has no branch".into())
            })?;
            Ok((target.to_string(), None))
        }
        Err(error) => Err(error.into()),
    }
}

fn check_path(root: &Path, path: &Path) -> Result<()> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| MsError::ValidationFailed("canonical publication escaped archive".into()))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(MsError::ValidationFailed(
                "invalid canonical publication path".into(),
            ));
        }
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.is_symlink() => {
                return Err(MsError::ValidationFailed(format!(
                    "canonical publication path is a symbolic link: {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn file_digest(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(hex::encode(Sha256::digest(fs::read(path)?)))),
        Ok(_) => Err(MsError::TransactionFailed(format!(
            "expected a regular canonical file: {}",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn directory_digest(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(MsError::TransactionFailed(format!(
                "expected a canonical directory: {}",
                path.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let mut entries = Vec::new();
    for entry in walkdir::WalkDir::new(path).follow_links(false) {
        let entry = entry.map_err(|error| {
            MsError::TransactionFailed(format!("inspect canonical directory: {error}"))
        })?;
        let relative = entry
            .path()
            .strip_prefix(path)
            .map_err(|error| MsError::TransactionFailed(error.to_string()))?;
        let content = if entry.file_type().is_symlink() {
            format!("link:{:?}", fs::read_link(entry.path())?.as_os_str())
        } else if entry.file_type().is_file() {
            hex::encode(Sha256::digest(fs::read(entry.path())?))
        } else if entry.file_type().is_dir() {
            "directory".to_string()
        } else {
            return Err(MsError::ValidationFailed(format!(
                "unsupported canonical file: {}",
                entry.path().display()
            )));
        };
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            fs::symlink_metadata(entry.path())?.permissions().mode()
        };
        #[cfg(not(unix))]
        let mode = u32::from(fs::symlink_metadata(entry.path())?.permissions().readonly());
        entries.push((relative.to_path_buf(), content, mode));
    }
    entries.sort();
    Ok(Some(hex::encode(Sha256::digest(serde_json::to_vec(
        &entries,
    )?))))
}

fn copy_directory(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            let target = fs::read_link(&from)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, &to)?;
            #[cfg(windows)]
            if from.is_dir() {
                std::os::windows::fs::symlink_dir(target, &to)?;
            } else {
                std::os::windows::fs::symlink_file(target, &to)?;
            }
            #[cfg(not(any(unix, windows)))]
            return Err(MsError::ValidationFailed(
                "cannot preserve canonical symbolic links on this platform".into(),
            ));
        } else if kind.is_dir() {
            copy_directory(&from, &to)?;
        } else if kind.is_file() {
            fs::copy(&from, &to)?;
        } else {
            return Err(MsError::ValidationFailed(format!(
                "unsupported local canonical file: {}",
                from.display()
            )));
        }
    }
    fs::set_permissions(destination, fs::symlink_metadata(source)?.permissions())?;
    Ok(())
}

fn rename_synced(root: &Path, from: &Path, to: &Path) -> Result<()> {
    check_path(root, from)?;
    check_path(root, to)?;
    match fs::symlink_metadata(to) {
        Ok(_) => {
            return Err(MsError::TransactionFailed(format!(
                "canonical rename destination already exists: {}",
                to.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let parent = to
        .parent()
        .ok_or_else(|| MsError::TransactionFailed("canonical rename has no parent".into()))?;
    fs::create_dir_all(parent)?;
    sync_ancestors(root, parent)?;
    fs::rename(from, to)?;
    sync_directory(
        from.parent()
            .ok_or_else(|| MsError::TransactionFailed("canonical source has no parent".into()))?,
    )?;
    sync_directory(parent)
}

fn sync_ancestors(root: &Path, path: &Path) -> Result<()> {
    for parent in path
        .ancestors()
        .take_while(|parent| parent.starts_with(root))
    {
        sync_directory(parent)?;
    }
    Ok(())
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn sync_tree(path: &Path) -> Result<()> {
    for entry in walkdir::WalkDir::new(path)
        .follow_links(false)
        .contents_first(true)
    {
        let entry = entry.map_err(|error| {
            MsError::TransactionFailed(format!("sync canonical publication: {error}"))
        })?;
        if entry.file_type().is_file() {
            File::open(entry.path())?.sync_all()?;
        } else if entry.file_type().is_dir() {
            sync_directory(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{SkillMetadata, SkillSpec};
    use tempfile::tempdir;

    fn skill(id: &str, version: &str) -> SkillSpec {
        SkillSpec {
            format_version: SkillSpec::FORMAT_VERSION.to_string(),
            metadata: SkillMetadata {
                id: id.into(),
                name: format!("Skill {id}"),
                version: version.into(),
                description: format!("Version {version}"),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn prepared_pair(archive: &GitArchive) -> CanonicalPublication {
        let first = skill("first", "2.0.0");
        let second = skill("second", "2.0.0");
        archive
            .prepare_skill_packages(&[(&first, None, None), (&second, None, None)], None)
            .unwrap()
            .0
    }

    #[test]
    fn unavailable_durability_configuration_allows_reads_but_refuses_new_writes() {
        let temporary = tempdir().unwrap();
        let root = temporary.path().join("archive");
        let archive = GitArchive::open(&root).unwrap();
        archive.write_skill(&skill("readable", "1.0.0")).unwrap();
        archive
            .repo()
            .config()
            .unwrap()
            .set_bool("core.fsyncObjectFiles", false)
            .unwrap();
        let lock = archive.repo().path().join("config.lock");
        let original_head = archive.repo().head().unwrap().target();
        drop(archive);
        fs::write(&lock, b"another process holds the configuration lock").unwrap();

        let readable = GitArchive::open(&root).unwrap();
        assert_eq!(
            readable.read_skill("readable").unwrap().metadata.version,
            "1.0.0"
        );
        let error = readable
            .write_skill(&skill("readable", "2.0.0"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("durable Git object writes are unavailable"),
            "{error}"
        );
        assert_eq!(readable.repo().head().unwrap().target(), original_head);
        assert!(!GitArchive::has_pending_publications(&root).unwrap());

        fs::rename(lock, temporary.path().join("saved-config-lock")).unwrap();
        let writable = GitArchive::open(&root).unwrap();
        writable.write_skill(&skill("readable", "2.0.0")).unwrap();
        assert_eq!(
            writable.read_skill("readable").unwrap().metadata.version,
            "2.0.0"
        );
    }

    fn initial_pair(archive: &GitArchive) -> Vec<(PathBuf, Option<String>)> {
        archive
            .write_skills_batch(&[&skill("first", "1.0.0"), &skill("second", "1.0.0")])
            .unwrap();
        ["first", "second"]
            .iter()
            .map(|id| {
                let path = archive.skill_path(id).unwrap();
                // This represents an already deployed bundle, before canonical
                // normalization: rollback must restore these bytes, not Git HEAD.
                fs::write(path.join("SKILL.md"), format!("# Raw package {id}\r\n")).unwrap();
                fs::write(path.join("local.bin"), [0, 255, 1, 128]).unwrap();
                let digest = directory_digest(&path).unwrap();
                (path, digest)
            })
            .collect()
    }

    #[test]
    fn interrupted_directory_swaps_restore_exact_prepublication_packages() {
        for boundary in 0..=6 {
            let temporary = tempdir().unwrap();
            let archive = GitArchive::open(temporary.path().join("archive")).unwrap();
            let originals = initial_pair(&archive);
            let original_head = archive.repo().head().unwrap().target();
            let publication = prepared_pair(&archive);
            let recovery_directory = publication.directory.clone();
            for step in 0..boundary.min(4) {
                let (target, next, previous) = publication.paths(step / 2);
                if step % 2 == 0 {
                    rename_synced(archive.root(), &target, &previous).unwrap();
                } else {
                    rename_synced(archive.root(), &next, &target).unwrap();
                }
            }
            // Also crash at both boundaries of a rollback that already began.
            if boundary >= 5 {
                let (target, next, previous) = publication.paths(1);
                rename_synced(archive.root(), &target, &next).unwrap();
                if boundary == 6 {
                    rename_synced(archive.root(), &previous, &target).unwrap();
                }
            }
            drop(publication);
            assert!(GitArchive::has_pending_publications(archive.root()).unwrap());
            assert_eq!(
                archive.recover_publications().unwrap(),
                1,
                "boundary {boundary}"
            );
            assert_eq!(archive.repo().head().unwrap().target(), original_head);
            for (path, original) in originals {
                assert_eq!(
                    directory_digest(&path).unwrap(),
                    original,
                    "boundary {boundary}"
                );
            }
            assert!(!GitArchive::has_pending_publications(archive.root()).unwrap());
            let completed = archive
                .root()
                .join(JOURNALS)
                .join("completed")
                .join(recovery_directory.file_name().unwrap());
            assert!(completed.join("journal.json").is_file());
            assert!(completed.join("next/0/skill.spec.json").is_file());
            assert_eq!(archive.recover_publications().unwrap(), 0);
        }
    }

    #[test]
    fn committed_publication_recovers_without_a_second_commit_and_retains_originals() {
        let temporary = tempdir().unwrap();
        let archive = GitArchive::open(temporary.path().join("archive")).unwrap();
        initial_pair(&archive);
        let publication = prepared_pair(&archive);
        let completed = archive
            .root()
            .join(JOURNALS)
            .join("completed")
            .join(publication.directory.file_name().unwrap());
        publication.publish().unwrap();
        publication.commit(archive.repo()).unwrap();
        let committed = archive.repo().head().unwrap().target();
        drop(publication);

        assert_eq!(archive.recover_publications().unwrap(), 1);
        assert_eq!(archive.repo().head().unwrap().target(), committed);
        assert_eq!(
            archive.read_skill("first").unwrap().metadata.version,
            "2.0.0"
        );
        assert_eq!(
            fs::read(completed.join("previous/0/SKILL.md")).unwrap(),
            b"# Raw package first\r\n"
        );
        assert_eq!(
            fs::read(completed.join("previous/0/local.bin")).unwrap(),
            [0, 255, 1, 128]
        );
        assert_eq!(archive.recover_publications().unwrap(), 0);
    }

    #[test]
    fn edits_after_interruption_block_the_entire_rollback_before_any_mutation() {
        let temporary = tempdir().unwrap();
        let archive = GitArchive::open(temporary.path().join("archive")).unwrap();
        initial_pair(&archive);
        let publication = prepared_pair(&archive);
        publication.publish().unwrap();
        let first = archive.skill_path("first").unwrap();
        let second = archive.skill_path("second").unwrap();
        fs::write(first.join("local.bin"), b"new user work").unwrap();
        let before_first = directory_digest(&first).unwrap();
        let before_second = directory_digest(&second).unwrap();
        let backup = directory_digest(&publication.paths(0).2).unwrap();

        let error = archive.recover_publications().unwrap_err().to_string();
        assert!(error.contains("changed after preparation"), "{error}");
        assert_eq!(directory_digest(&first).unwrap(), before_first);
        assert_eq!(directory_digest(&second).unwrap(), before_second);
        assert_eq!(directory_digest(&publication.paths(0).2).unwrap(), backup);
        assert!(GitArchive::has_pending_publications(archive.root()).unwrap());
    }

    #[test]
    fn staged_and_saved_original_edits_are_never_overwritten() {
        for edit_backup in [false, true] {
            let temporary = tempdir().unwrap();
            let archive = GitArchive::open(temporary.path().join("archive")).unwrap();
            let originals = initial_pair(&archive);
            let publication = prepared_pair(&archive);
            if edit_backup {
                publication.publish().unwrap();
            }
            let path = if edit_backup {
                publication.paths(0).2
            } else {
                publication.paths(0).1
            };
            fs::write(path.join("local.bin"), b"manual recovery work").unwrap();
            let live = originals
                .iter()
                .map(|(path, _)| directory_digest(path).unwrap())
                .collect::<Vec<_>>();
            assert!(archive.recover_publications().is_err());
            assert_eq!(
                fs::read(path.join("local.bin")).unwrap(),
                b"manual recovery work"
            );
            for ((path, _), digest) in originals.iter().zip(live) {
                assert_eq!(directory_digest(path).unwrap(), digest);
            }
        }
    }

    #[test]
    fn new_package_rollback_retains_attempted_bytes_without_leaving_a_live_directory() {
        let temporary = tempdir().unwrap();
        let archive = GitArchive::open(temporary.path().join("archive")).unwrap();
        let new_skill = skill("new", "1.0.0");
        let (publication, _) = archive
            .prepare_skill_packages(&[(&new_skill, None, None)], None)
            .unwrap();
        let completed = archive
            .root()
            .join(JOURNALS)
            .join("completed")
            .join(publication.directory.file_name().unwrap());
        publication.publish().unwrap();
        assert!(archive.skill_exists("new"));
        assert_eq!(archive.recover_publications().unwrap(), 1);
        assert!(!archive.skill_exists("new"));
        assert!(completed.join("next/0/skill.spec.json").is_file());
        assert!(!archive.skill_committed("new").unwrap());
    }

    #[test]
    fn incomplete_preparation_never_changes_live_packages_or_creates_replay_work() {
        let temporary = tempdir().unwrap();
        let archive = GitArchive::open(temporary.path().join("archive")).unwrap();
        let originals = initial_pair(&archive);
        let mut publication = CanonicalPublication::new(&archive).unwrap();
        let next = publication.stage(&archive, "first").unwrap();
        fs::write(next.join("skill.spec.json"), b"{ interrupted serialization").unwrap();
        drop(publication);
        assert!(!GitArchive::has_pending_publications(archive.root()).unwrap());
        assert_eq!(archive.recover_publications().unwrap(), 0);
        for (path, original) in originals {
            assert_eq!(directory_digest(&path).unwrap(), original);
        }
    }

    #[test]
    fn unrelated_later_commits_and_staged_user_changes_survive_recovery() {
        let temporary = tempdir().unwrap();
        let archive = GitArchive::open(temporary.path().join("archive")).unwrap();
        initial_pair(&archive);
        let publication = prepared_pair(&archive);
        publication.publish().unwrap();
        publication.commit(archive.repo()).unwrap();
        let parent = archive.repo().head().unwrap().peel_to_commit().unwrap();
        let mut tree = archive
            .repo()
            .treebuilder(Some(&parent.tree().unwrap()))
            .unwrap();
        let blob = archive.repo().blob(b"unrelated later work").unwrap();
        tree.insert("unrelated.txt", blob, 0o100644).unwrap();
        let tree = archive.repo().find_tree(tree.write().unwrap()).unwrap();
        let later = archive
            .repo()
            .commit(
                Some("HEAD"),
                &archive.signature,
                &archive.signature,
                "Unrelated update",
                &tree,
                &[&parent],
            )
            .unwrap();
        fs::write(archive.root().join("draft.txt"), b"staged user draft").unwrap();
        let mut index = archive.repo().index().unwrap();
        index.read_tree(&tree).unwrap();
        index.add_path(Path::new("draft.txt")).unwrap();
        index.write().unwrap();
        let index_bytes = fs::read(archive.repo().path().join("index")).unwrap();

        assert_eq!(archive.recover_publications().unwrap(), 1);
        assert_eq!(archive.repo().head().unwrap().target(), Some(later));
        assert_eq!(
            fs::read(archive.repo().path().join("index")).unwrap(),
            index_bytes
        );
        assert_eq!(
            archive.read_skill("second").unwrap().metadata.version,
            "2.0.0"
        );
    }

    #[test]
    fn initially_staged_changes_and_original_index_bytes_survive_publication() {
        let temporary = tempdir().unwrap();
        let archive = GitArchive::open(temporary.path().join("archive")).unwrap();
        initial_pair(&archive);
        fs::write(archive.root().join("user-draft.txt"), b"uncommitted draft").unwrap();
        let mut index = archive.repo().index().unwrap();
        index.add_path(Path::new("user-draft.txt")).unwrap();
        index.write().unwrap();
        let original_index = fs::read(archive.repo().path().join("index")).unwrap();
        let publication = prepared_pair(&archive);
        let completed = archive
            .root()
            .join(JOURNALS)
            .join("completed")
            .join(publication.directory.file_name().unwrap());
        publication.publish().unwrap();
        publication.commit(archive.repo()).unwrap();
        assert_eq!(archive.recover_publications().unwrap(), 1);
        assert_eq!(
            fs::read(archive.repo().path().join("index")).unwrap(),
            original_index
        );
        assert_eq!(
            fs::read(completed.join("original.index")).unwrap(),
            original_index
        );
        let head = archive.repo().head().unwrap().peel_to_commit().unwrap();
        assert!(
            head.tree()
                .unwrap()
                .get_path(Path::new("user-draft.txt"))
                .is_err()
        );
    }

    #[test]
    fn committed_publication_does_not_replace_new_user_edits_on_replay() {
        let temporary = tempdir().unwrap();
        let archive = GitArchive::open(temporary.path().join("archive")).unwrap();
        initial_pair(&archive);
        let publication = prepared_pair(&archive);
        publication.publish().unwrap();
        publication.commit(archive.repo()).unwrap();
        let first = archive.skill_path("first").unwrap();
        fs::write(first.join("SKILL.md"), b"new user instructions").unwrap();
        let before = directory_digest(&first).unwrap();
        let head = archive.repo().head().unwrap().target();
        assert!(archive.recover_publications().is_err());
        assert_eq!(archive.repo().head().unwrap().target(), head);
        assert_eq!(directory_digest(&first).unwrap(), before);
        assert!(publication.paths(0).2.join("SKILL.md").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn local_links_are_preserved_but_generated_links_cannot_write_outside_the_archive() {
        use std::os::unix::fs::symlink;
        let temporary = tempdir().unwrap();
        let archive = GitArchive::open(temporary.path().join("archive")).unwrap();
        let outside = temporary.path().join("outside.txt");
        fs::write(&outside, b"external file").unwrap();
        archive.write_skill(&skill("linked", "1.0.0")).unwrap();
        let path = archive.skill_path("linked").unwrap();
        symlink(&outside, path.join("local-link")).unwrap();
        archive.write_skill(&skill("linked", "2.0.0")).unwrap();
        assert_eq!(fs::read_link(path.join("local-link")).unwrap(), outside);
        assert_eq!(fs::read(&outside).unwrap(), b"external file");

        fs::rename(path.join("SKILL.md"), path.join("saved-markdown")).unwrap();
        symlink(&outside, path.join("SKILL.md")).unwrap();
        let before = directory_digest(&path).unwrap();
        let head = archive.repo().head().unwrap().target();
        assert!(archive.write_skill(&skill("linked", "3.0.0")).is_err());
        assert_eq!(directory_digest(&path).unwrap(), before);
        assert_eq!(archive.repo().head().unwrap().target(), head);
        assert_eq!(fs::read(&outside).unwrap(), b"external file");
    }
}
