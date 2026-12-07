//! Complete an external authoring source only after Git has committed its release.
//! Call prepare and recover while holding the global writer lock.
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use git2::{ObjectType, Oid, Repository, Tree};
use serde::{Deserialize, Serialize};

use crate::core::SkillSpec;
use crate::error::{MsError, Result};
use crate::storage::{Database, GitArchive};

const JOURNAL: &str = "pending-release-source.json";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
enum File {
    Markdown,
    Spec,
    Lens,
    Evidence,
}

impl File {
    fn archived_name(self) -> &'static str {
        match self {
            Self::Markdown => "SKILL.md",
            Self::Spec => "skill.spec.json",
            Self::Lens => "spec.lens.json",
            Self::Evidence => "evidence.json",
        }
    }

    fn path(self, origin: &Path) -> PathBuf {
        if self == Self::Markdown {
            origin.to_owned()
        } else {
            origin.with_file_name(self.archived_name())
        }
    }
}

fn fields(origin: &Path) -> &'static [File] {
    if origin.file_name().is_some_and(|name| name == "SKILL.md") {
        &[File::Markdown, File::Spec, File::Lens, File::Evidence]
    } else {
        &[File::Markdown]
    }
}

fn conflict(message: impl std::fmt::Display) -> MsError {
    MsError::TransactionFailed(format!("external release source: {message}"))
}

fn hash(bytes: &[u8]) -> Result<String> {
    Ok(Oid::hash_object(ObjectType::Blob, bytes)?.to_string())
}

fn file_hash(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(hash(&fs::read(path)?)?)),
        Ok(_) => Err(conflict(format!(
            "{} is not a regular file",
            path.display()
        ))),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    before: Option<String>,
    after: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    skill_id: String,
    origin: PathBuf,
    directory: PathBuf,
    archive_parent: String,
    spec_blob: String,
    message: String,
    files: BTreeMap<File, Change>,
}

/// Snapshot taken before the bump command parses the package.
pub(crate) struct Snapshot {
    origin: PathBuf,
    directory: PathBuf,
    before: BTreeMap<File, Option<String>>,
}

fn validate_origin(db: &Database, id: &str, origin: &Path) -> Result<PathBuf> {
    let Some((indexed, root)) = db.get_skill_origin(id)? else {
        return Err(conflict(format!("no indexed authoring source for {id}")));
    };
    if !origin.is_absolute() || origin != Path::new(&indexed) {
        return Err(conflict(format!(
            "the indexed authoring source for {id} changed"
        )));
    }
    let dir = origin
        .parent()
        .ok_or_else(|| conflict("missing source directory"))?
        .canonicalize()?;
    let root = Path::new(&root);
    if origin != root && !dir.starts_with(root.canonicalize()?) {
        return Err(conflict(format!(
            "{} lies outside its indexed root",
            origin.display()
        )));
    }
    Ok(dir)
}

impl Snapshot {
    pub(crate) fn capture(
        db: &Database,
        git: &GitArchive,
        id: &str,
        origin: &Path,
    ) -> Result<Option<Self>> {
        let archive = git
            .skill_path(id)
            .ok_or_else(|| conflict("invalid skill ID"))?;
        if origin.canonicalize()? == archive.join("SKILL.md").canonicalize()? {
            return Ok(None);
        }
        let directory = validate_origin(db, id, origin)?;
        let before = fields(origin)
            .iter()
            .map(|&kind| Ok((kind, file_hash(&kind.path(origin))?)))
            .collect::<Result<_>>()?;
        Ok(Some(Self {
            origin: origin.to_owned(),
            directory,
            before,
        }))
    }

    pub(crate) fn prepare(
        &self,
        root: &Path,
        db: &Database,
        git: &GitArchive,
        spec: &SkillSpec,
        message: &str,
        outputs: &[(PathBuf, &[u8])],
    ) -> Result<()> {
        if pending(root)? {
            return Err(conflict("a previous source publication requires recovery"));
        }
        if validate_origin(db, &spec.metadata.id, &self.origin)? != self.directory {
            return Err(conflict("the indexed source directory changed"));
        }
        let mut files = BTreeMap::new();
        for (&kind, before) in &self.before {
            let path = kind.path(&self.origin);
            if file_hash(&path)? != *before {
                return Err(conflict(format!(
                    "{} changed while preparing the release",
                    path.display()
                )));
            }
            let after = outputs
                .iter()
                .find(|(p, _)| p == &path)
                .map(|(_, data)| hash(data))
                .transpose()?;
            if after.is_none() && (before.is_some() || matches!(kind, File::Markdown | File::Spec))
            {
                return Err(conflict(format!(
                    "missing generated output for {}",
                    path.display()
                )));
            }
            files.insert(
                kind,
                Change {
                    before: before.clone(),
                    after,
                },
            );
        }
        if files
            .values()
            .filter(|change| change.after.is_some())
            .count()
            != outputs.len()
        {
            return Err(conflict(
                "the release produced duplicate or unexpected source files",
            ));
        }
        let intent = Intent {
            skill_id: spec.metadata.id.clone(),
            origin: self.origin.clone(),
            directory: self.directory.clone(),
            archive_parent: git.repo().head()?.peel_to_commit()?.id().to_string(),
            spec_blob: hash(&serde_json::to_vec_pretty(spec)?)?,
            message: message.to_owned(),
            files,
        };
        for &kind in intent.files.keys() {
            if file_hash(&intent.previous(kind))?.is_some() {
                return Err(conflict("an earlier source backup needs inspection"));
            }
        }
        crate::core::recovery::atomic_write(&root.join(JOURNAL), &serde_json::to_vec(&intent)?)
    }
}

pub(crate) fn pending(root: &Path) -> Result<bool> {
    match fs::symlink_metadata(root.join(JOURNAL)) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(conflict(
            "pending-release-source.json is not a regular file",
        )),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

impl Intent {
    fn path(&self, kind: File) -> PathBuf {
        self.directory.join(
            kind.path(&self.origin)
                .file_name()
                .expect("validated release source filename"),
        )
    }

    fn previous(&self, kind: File) -> PathBuf {
        self.directory.join(format!(
            ".ms-release-{}-{}.previous",
            self.archive_parent,
            kind.archived_name()
        ))
    }

    /// Inspect the first-parent Git decision, including when recovery follows an unrelated commit.
    fn release_tree<'a>(&self, git: &'a GitArchive) -> Result<Option<Tree<'a>>> {
        let repo = git.repo();
        let base = Oid::from_str(&self.archive_parent)?;
        let target = Oid::from_str(&self.spec_blob)?;
        if git.skill_path(&self.skill_id).is_none() || base.to_string() != self.archive_parent {
            return Err(conflict("invalid archive identity in release journal"));
        }
        let package = Path::new("skills/by-id").join(&self.skill_id);
        let head = repo.head()?.peel_to_commit()?;
        if head.id() == base {
            return Ok(None);
        }
        let current = head.tree()?;
        let mut child = head;
        let mut release = None;
        while child.parent_count() > 0 {
            let parent = child.parent(0)?;
            if release.is_none() && child.message_bytes() == self.message.as_bytes() {
                let tree = child.tree()?;
                let spec = match tree.get_path(&package.join("skill.spec.json")) {
                    Ok(entry) => Some(entry.id()),
                    Err(err) if err.code() == git2::ErrorCode::NotFound => None,
                    Err(err) => return Err(err.into()),
                };
                if spec == Some(target) {
                    release = Some(tree);
                }
            }
            if parent.id() == base {
                if let Some(tree) = &release {
                    if current.get_path(&package)?.id() != tree.get_path(&package)?.id() {
                        return Err(conflict(
                            "the released package changed again before its source was synchronized",
                        ));
                    }
                }
                return Ok(release);
            }
            child = parent;
        }
        Err(conflict("release parent is no longer in archive history"))
    }

    fn target<'repo>(
        &self,
        repo: &'repo Repository,
        tree: &Tree<'_>,
        kind: File,
        change: &Change,
    ) -> Result<Option<git2::Blob<'repo>>> {
        let Some(after) = &change.after else {
            return Ok(None);
        };
        let path = Path::new("skills/by-id")
            .join(&self.skill_id)
            .join(kind.archived_name());
        let entry = tree.get_path(&path)?;
        if !matches!(entry.filemode(), 0o100644 | 0o100755) || entry.id().to_string() != *after {
            return Err(conflict(format!(
                "committed {} differs from the prepared source",
                kind.archived_name()
            )));
        }
        Ok(Some(repo.find_blob(entry.id())?))
    }

    fn verify_source(&self, kind: File, change: &Change) -> Result<()> {
        let path = self.path(kind);
        let current = file_hash(&path)?;
        let previous = file_hash(&self.previous(kind))?;
        if previous.is_some() && previous != change.before {
            if current.is_none() {
                fs::hard_link(self.previous(kind), &path)?;
                sync_dir(&self.directory)?;
            }
            return Err(conflict(format!(
                "unexpected saved contents for {}; inspect {}",
                path.display(),
                self.previous(kind).display()
            )));
        }
        if current == change.before
            || current == change.after
            || (current.is_none() && previous.is_some())
        {
            return Ok(());
        }
        Err(conflict(format!(
            "{} was independently changed; preserve the edit and reconcile it with the released package before retrying",
            path.display()
        )))
    }

    fn install(&self, kind: File, change: &Change, bytes: &[u8]) -> Result<()> {
        let path = self.path(kind);
        let previous = self.previous(kind);
        self.verify_source(kind, change)?;
        if file_hash(&path)? == change.after {
            return Ok(());
        }
        let mut staged = tempfile::NamedTempFile::new_in(&self.directory)?;
        if change.before.is_some() {
            let metadata_path = if previous.try_exists()? {
                &previous
            } else {
                &path
            };
            staged
                .as_file()
                .set_permissions(fs::metadata(metadata_path)?.permissions())?;
        }
        staged.write_all(bytes)?;
        staged.as_file().sync_all()?;
        if change.before.is_some() && file_hash(&path)? == change.before && previous.try_exists()? {
            // The editor restored the original generation after our rename.
            // Keep the live copy until claimed again.
            fs::remove_file(&previous)?;
        }
        if change.before.is_some() && !previous.try_exists()? {
            // Claim the old directory entry, then inspect what was actually displaced.
            // An editor saving a different generation in this interval keeps its bytes.
            fs::rename(&path, &previous)?;
            sync_dir(&self.directory)?;
            if file_hash(&previous)? != change.before {
                if !path.try_exists()? {
                    fs::hard_link(&previous, &path)?;
                }
                return Err(conflict(format!(
                    "{} changed during publication; retained {}",
                    path.display(),
                    previous.display()
                )));
            }
        }
        match staged.persist_noclobber(&path) {
            Ok(_) => {}
            Err(err)
                if err.error.kind() == ErrorKind::AlreadyExists
                    && file_hash(&path)? == change.after => {}
            Err(err) => {
                return Err(conflict(format!(
                    "could not install {} without replacing another writer's file: {}",
                    path.display(),
                    err.error
                )));
            }
        }
        sync_dir(&self.directory)
    }
}

pub(crate) fn recover(root: &Path, db: &Database, git: &GitArchive) -> Result<()> {
    if !pending(root)? {
        return Ok(());
    }
    let journal = root.join(JOURNAL);
    let intent: Intent = serde_json::from_slice(&fs::read(&journal)?)?;
    if let Some(tree) = intent.release_tree(git)? {
        if validate_origin(db, &intent.skill_id, &intent.origin)? != intent.directory
            || intent.files.keys().copied().collect::<Vec<_>>().as_slice() != fields(&intent.origin)
        {
            return Err(conflict(
                "release origin or file set no longer matches the indexed source",
            ));
        }
        // Preflight the complete set before writing the first member.
        for (&kind, change) in &intent.files {
            if change.after.is_none()
                && (change.before.is_some() || matches!(kind, File::Markdown | File::Spec))
            {
                return Err(conflict("invalid generated file in release journal"));
            }
            intent.target(git.repo(), &tree, kind, change)?;
            intent.verify_source(kind, change)?;
        }
        for (&kind, change) in &intent.files {
            if let Some(blob) = intent.target(git.repo(), &tree, kind, change)? {
                intent.install(kind, change, blob.content())?;
            }
        }
        for (&kind, change) in &intent.files {
            intent.verify_source(kind, change)?;
            if file_hash(&intent.path(kind))? != change.after {
                return Err(conflict("source changed before publication finished"));
            }
        }
        for (&kind, change) in &intent.files {
            let old = intent.previous(kind);
            if let Some(displaced) = file_hash(&old)? {
                if Some(displaced) != change.before {
                    return Err(conflict("saved source changed"));
                }
                fs::remove_file(old)?;
            }
        }
        sync_dir(&intent.directory)?;
    }
    fs::remove_file(journal)?;
    sync_dir(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(dir: &Path) -> Intent {
        Intent {
            skill_id: "demo".into(),
            origin: dir.join("SKILL.md"),
            directory: dir.to_owned(),
            archive_parent: "1111111111111111111111111111111111111111".into(),
            spec_blob: String::new(),
            message: "Release demo".into(),
            files: BTreeMap::new(),
        }
    }

    #[test]
    fn interrupted_install_preserves_an_edit_and_resumes_after_reconciliation() {
        let dir = tempfile::tempdir().unwrap();
        let intent = fixture(dir.path());
        let kind = File::Markdown;
        let path = intent.path(kind);
        let previous = intent.previous(kind);
        let change = Change {
            before: Some(hash(b"old").unwrap()),
            after: Some(hash(b"new").unwrap()),
        };
        fs::write(&path, b"old").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        }
        fs::rename(&path, &previous).unwrap();
        fs::write(&path, b"independent edit").unwrap();
        assert!(intent.install(kind, &change, b"new").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"independent edit");
        assert_eq!(fs::read(&previous).unwrap(), b"old");
        fs::remove_file(&path).unwrap();
        intent.install(kind, &change, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read(&previous).unwrap(), b"old");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
        intent.install(kind, &change, b"new").unwrap();
    }

    #[test]
    fn interrupted_claim_of_an_unexpected_edit_restores_the_edit_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let intent = fixture(dir.path());
        let kind = File::Markdown;
        let change = Change {
            before: Some(hash(b"base").unwrap()),
            after: Some(hash(b"target").unwrap()),
        };
        fs::write(intent.previous(kind), b"saved while releasing").unwrap();
        assert!(intent.verify_source(kind, &change).is_err());
        assert_eq!(
            fs::read(intent.path(kind)).unwrap(),
            b"saved while releasing"
        );
    }
}
