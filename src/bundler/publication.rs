//! Durable publication of bundle deployments, canonical skills and registry state.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::local_safety::hash_bytes;
use super::{BundlePackage, BundleRegistry, InstalledBundle};
use crate::core::SkillLayer;
use crate::core::recovery::atomic_write;
use crate::error::{MsError, Result};

const JOURNAL: &str = "publication.json";

pub(crate) const CANONICAL_FILES: &[&str] = &[
    "metadata.yaml",
    "skill.spec.json",
    "SKILL.md",
    "spec.lens.json",
    "evidence.json",
    "assets.json",
    "slices.json",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PublicationPhase {
    Prepared,
    Deployed,
    Indexed,
}

#[derive(Serialize, Deserialize)]
struct Deployment {
    target: PathBuf,
    previous_digest: Option<String>,
    digest: String,
    preserved_digest: String,
}

/// A sealed input bundle survives until deployment, indexing and registry
/// publication finish. Directory backups preserve every original local file.
#[derive(Serialize, Deserialize)]
pub(crate) struct BundlePublication {
    format_version: u32,
    pub bundle: InstalledBundle,
    previous_bundle: Option<InstalledBundle>,
    pub layers: HashMap<String, SkillLayer>,
    pub skill_ids: Vec<String>,
    /// Committed canonical trees observed before this publication began.
    pub canonical_before: HashMap<String, Option<String>>,
    canonical_worktree_before: HashMap<String, Option<String>>,
    pub phase: PublicationPhase,
    package_hash: String,
    deployments: Vec<Deployment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub companions: Vec<Self>,
    #[serde(skip)]
    directory: PathBuf,
}

impl BundlePublication {
    pub fn create(
        root: &Path,
        package: &BundlePackage,
        bundle: InstalledBundle,
        skill_ids: Vec<String>,
        layers: HashMap<String, SkillLayer>,
        canonical_before: HashMap<String, Option<String>>,
    ) -> Result<Self> {
        let previous_bundle = BundleRegistry::open(root)?.get(&bundle.id).cloned();
        let mut canonical_worktree_before = HashMap::new();
        for id in &skill_ids {
            let relative = Path::new("skills/by-id").join(id);
            validate_target(&relative)?;
            let canonical = root.join(relative);
            check_path(root, &canonical)?;
            canonical_worktree_before.insert(id.clone(), existing_digest(&canonical)?);
        }
        let directory = root
            .join("bundles/transactions")
            .join(uuid::Uuid::new_v4().to_string());
        check_path(root, &directory)?;
        std::fs::create_dir_all(directory.join("next"))?;
        std::fs::create_dir(directory.join("previous"))?;
        let bytes = package.to_bytes()?;
        atomic_write(&directory.join("bundle.msb"), &bytes)?;
        sync_ancestors(root, &directory)?;
        Ok(Self {
            format_version: 1,
            bundle,
            previous_bundle,
            layers,
            skill_ids,
            canonical_before,
            canonical_worktree_before,
            phase: PublicationPhase::Prepared,
            package_hash: hash_bytes(&bytes),
            deployments: Vec::new(),
            companions: Vec::new(),
            directory,
        })
    }

    /// Nest every unsealed stage under one durable journal before deployment.
    /// An interruption while assembling the group leaves only unsealed stages.
    pub fn coordinate(root: &Path, publications: Vec<Self>) -> Result<Self> {
        if publications.is_empty() || publications.len() > 256 {
            return Err(MsError::ValidationFailed(
                "a coordinated publication must contain between 1 and 256 bundles".into(),
            ));
        }
        for publication in &publications {
            check_path(root, &publication.directory)?;
            if publication.phase != PublicationPhase::Prepared
                || !publication.companions.is_empty()
                || publication.directory.join(JOURNAL).try_exists()?
            {
                return Err(MsError::ValidationFailed(
                    "only unsealed prepared bundles can be coordinated".into(),
                ));
            }
        }
        let mut publications = publications.into_iter();
        let mut primary = publications.next().ok_or_else(|| {
            MsError::ValidationFailed("coordinated publication has no bundles".into())
        })?;
        primary.format_version = 2;
        primary.companions = publications.collect();
        primary.validate_members()?;
        for (index, companion) in primary.companions.iter_mut().enumerate() {
            let destination = primary.directory.join("members").join(index.to_string());
            check_path(root, &destination)?;
            rename_synced(root, &companion.directory, &destination)?;
            companion.directory = destination;
        }
        Ok(primary)
    }

    pub fn members(&self) -> impl Iterator<Item = &Self> {
        std::iter::once(self).chain(self.companions.iter())
    }

    fn validate_members(&self) -> Result<()> {
        if !matches!(self.format_version, 1 | 2)
            || (self.format_version == 1 && !self.companions.is_empty())
            || self.companions.len() >= 256
        {
            return Err(MsError::ValidationFailed(
                "unsupported bundle publication journal version or group size".into(),
            ));
        }
        let mut bundles = HashSet::new();
        let mut skills = HashSet::new();
        let mut targets: Vec<&Path> = Vec::new();
        for (index, member) in self.members().enumerate() {
            if (index != 0 && (member.format_version != 1 || !member.companions.is_empty()))
                || !bundles.insert(&member.bundle.id)
                || member.skill_ids.iter().any(|id| !skills.insert(id))
            {
                return Err(MsError::ValidationFailed(
                    "pending bundle group has nested or duplicate members".into(),
                ));
            }
            for deployment in &member.deployments {
                validate_target(&deployment.target)?;
                if targets.iter().any(|other| {
                    other.starts_with(&deployment.target) || deployment.target.starts_with(other)
                }) {
                    return Err(MsError::ValidationFailed(
                        "overlapping pending bundle directories".into(),
                    ));
                }
                targets.push(&deployment.target);
            }
        }
        Ok(())
    }

    /// Capture the old tree before copying it, and reject local changes made
    /// during staging. No live directory is modified until every stage is sealed.
    pub fn stage_directory(
        &mut self,
        root: &Path,
        target: &Path,
        prepare: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        check_path(root, target)?;
        let relative = target.strip_prefix(root).map_err(|_| {
            MsError::ValidationFailed(format!(
                "bundle target is outside archive: {}",
                target.display()
            ))
        })?;
        let relative: PathBuf = relative
            .components()
            .filter(|part| !matches!(part, Component::CurDir))
            .collect();
        validate_target(&relative)?;
        if self.deployments.iter().any(|previous| {
            previous.target.starts_with(&relative) || relative.starts_with(&previous.target)
        }) {
            return Err(MsError::ValidationFailed(
                "overlapping bundle deployment directories".into(),
            ));
        }
        let previous_digest = existing_digest(target)?;
        let stage = self
            .directory
            .join("next")
            .join(self.deployments.len().to_string());
        prepare(&stage)?;
        if existing_digest(target)? != previous_digest {
            return Err(MsError::ValidationFailed(format!(
                "bundle directory changed while preparing update: {}",
                target.display()
            )));
        }
        sync_tree(&stage)?;
        self.deployments.push(Deployment {
            target: relative,
            previous_digest,
            digest: tree_digest(&stage)?,
            preserved_digest: tree_digest_filtered(&stage, true)?,
        });
        Ok(())
    }

    /// The journal becomes visible only after every replacement is durable.
    pub fn seal(&self) -> Result<()> {
        self.validate_members()?;
        for member in self.members() {
            sync_directory(&member.directory.join("next"))?;
        }
        self.save()
    }

    fn save(&self) -> Result<()> {
        atomic_write(
            &self.directory.join(JOURNAL),
            &serde_json::to_vec_pretty(self)?,
        )
    }

    pub fn set_phase(&mut self, phase: PublicationPhase) -> Result<()> {
        self.phase = phase;
        self.save()
    }

    pub fn recovery_directory(&self) -> &Path {
        &self.directory
    }

    pub fn package(&self) -> Result<BundlePackage> {
        let bytes = std::fs::read(self.directory.join("bundle.msb"))?;
        if hash_bytes(&bytes) != self.package_hash {
            return Err(MsError::ValidationFailed(
                "pending bundle payload checksum mismatch".into(),
            ));
        }
        let package = BundlePackage::from_bytes(&bytes)?;
        package.verify()?;
        if package.manifest.bundle.id != self.bundle.id {
            return Err(MsError::ValidationFailed(
                "pending bundle identity mismatch".into(),
            ));
        }
        Ok(package)
    }

    pub fn validate_registry(&self, root: &Path) -> Result<()> {
        let registry = BundleRegistry::open(root)?;
        let current = serde_json::to_value(registry.get(&self.bundle.id))?;
        if current != serde_json::to_value(self.previous_bundle.as_ref())?
            && current != serde_json::to_value(Some(&self.bundle))?
        {
            return Err(MsError::ValidationFailed(format!(
                "bundle {} registry changed after publication began",
                self.bundle.id
            )));
        }
        Ok(())
    }

    /// Every rename is replayable, including the gap between backing up an old
    /// directory and installing its replacement. Check all trees before moving
    /// any of them, so a later conflict cannot partially deploy another skill.
    pub fn deploy(&mut self, root: &Path) -> Result<()> {
        self.validate_prepared(root)?;
        for (index, deployment) in self.deployments.iter().enumerate() {
            let target = root.join(&deployment.target);
            let stage = self.directory.join("next").join(index.to_string());
            let previous = self.directory.join("previous").join(index.to_string());
            if stage.try_exists()? {
                if target.try_exists()? {
                    rename_synced(root, &target, &previous)?;
                }
                rename_synced(root, &stage, &target)?;
            }
        }
        self.set_phase(PublicationPhase::Deployed)
    }

    pub fn validate_prepared(&self, root: &Path) -> Result<()> {
        for (index, deployment) in self.deployments.iter().enumerate() {
            let target = root.join(&deployment.target);
            let stage = self.directory.join("next").join(index.to_string());
            let previous = self.directory.join("previous").join(index.to_string());
            check_path(root, &target)?;
            check_path(root, &stage)?;
            check_path(root, &previous)?;
            let staged = existing_digest(&stage)?;
            let current = existing_digest(&target)?;
            let backup = existing_digest(&previous)?;
            let valid = match staged {
                Some(digest) if digest == deployment.digest => {
                    (backup.is_none() && current == deployment.previous_digest)
                        || (current.is_none()
                            && backup.is_some()
                            && backup == deployment.previous_digest)
                }
                None => {
                    current.as_ref() == Some(&deployment.digest)
                        && backup == deployment.previous_digest
                }
                Some(_) => false,
            };
            if !valid {
                return Err(MsError::ValidationFailed(format!(
                    "bundle deployment changed during recovery: {}",
                    target.display()
                )));
            }
        }
        Ok(())
    }

    /// Canonical publication regenerates its sidecars. Admit that normalization
    /// only when the caller verifies the desired committed payload and unchanged
    /// generated worktree files; companion files and local additions must still
    /// match the sealed stage. A partial canonical write fails closed.
    pub fn validate_deployed(
        &self,
        root: &Path,
        mut canonical_is_clean: impl FnMut(&Path) -> Result<bool>,
    ) -> Result<()> {
        for deployment in &self.deployments {
            let target = root.join(&deployment.target);
            check_path(root, &target)?;
            if tree_digest(&target)? == deployment.digest {
                continue;
            }
            if tree_digest_filtered(&target, true)? == deployment.preserved_digest
                && canonical_is_clean(&target)?
            {
                continue;
            }
            return Err(MsError::ValidationFailed(format!(
                "deployed bundle files changed after publication began: {}; preserved the files and recovery journal",
                target.display()
            )));
        }
        Ok(())
    }

    pub fn original_canonical_matches(&self, root: &Path, id: &str) -> Result<bool> {
        let original = self.canonical_worktree_before.get(id).ok_or_else(|| {
            MsError::ValidationFailed(format!("pending bundle has no original worktree for {id}"))
        })?;
        let canonical = root.join("skills/by-id").join(id);
        check_path(root, &canonical)?;
        Ok(existing_digest(&canonical)? == *original)
    }

    /// Move completed state out of the recovery queue while retaining originals.
    pub fn finish(self, root: &Path) -> Result<()> {
        let id = self
            .directory
            .file_name()
            .ok_or_else(|| MsError::Config("invalid publication directory".into()))?;
        let backup = root
            .join("bundles/backups")
            .join(hash_bytes(self.bundle.id.as_bytes()).replace(':', "-"))
            .join(id);
        check_path(root, &backup)?;
        rename_synced(root, &self.directory, &backup)
    }
}

pub(crate) fn pending(root: &Path) -> Result<Vec<BundlePublication>> {
    let transactions = root.join("bundles/transactions");
    check_path(root, &transactions)?;
    if !transactions.try_exists()? {
        return Ok(Vec::new());
    }
    let mut directories = std::fs::read_dir(&transactions)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    directories.sort();
    let mut journals = Vec::new();
    for directory in directories {
        check_path(root, &directory)?;
        let path = directory.join(JOURNAL);
        check_path(root, &path)?;
        if !path.try_exists()? {
            continue;
        }
        let mut journal: BundlePublication = serde_json::from_slice(&std::fs::read(&path)?)?;
        journal.validate_members()?;
        for (index, companion) in journal.companions.iter_mut().enumerate() {
            companion.directory = directory.join("members").join(index.to_string());
            check_path(root, &companion.directory)?;
        }
        journal.directory = directory;
        journals.push(journal);
    }
    Ok(journals)
}

fn validate_target(path: &Path) -> Result<()> {
    let components: Vec<_> = path.components().collect();
    if components.is_empty()
        || components
            .iter()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(MsError::ValidationFailed(
            "invalid pending bundle target".into(),
        ));
    }
    let first = components[0]
        .as_os_str()
        .to_string_lossy()
        .to_ascii_lowercase();
    if matches!(first.as_str(), ".git" | "bundles" | "builds" | "tombstones")
        || (first == "skills"
            && (components.len() == 1
                || components[1]
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("by-source")
                || (components[1]
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("by-id")
                    && components.len() < 3)))
    {
        return Err(MsError::ValidationFailed(
            "pending bundle targets an archive-owned directory".into(),
        ));
    }
    Ok(())
}

/// Check every component without following links, including links within root.
pub(crate) fn check_path(root: &Path, path: &Path) -> Result<()> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| MsError::ValidationFailed("bundle path is outside archive".into()))?;
    let mut current = root.to_path_buf();
    for part in relative.components() {
        if !matches!(part, Component::Normal(_) | Component::CurDir) {
            return Err(MsError::ValidationFailed(
                "invalid bundle path component".into(),
            ));
        }
        current.push(part.as_os_str());
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.is_symlink() => {
                return Err(MsError::ValidationFailed(format!(
                    "bundle path is a symlink: {}",
                    current.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
    }
    Ok(())
}

fn rename_synced(root: &Path, from: &Path, to: &Path) -> Result<()> {
    let parent = to
        .parent()
        .ok_or_else(|| MsError::Config("missing publication parent".into()))?;
    std::fs::create_dir_all(parent)?;
    sync_ancestors(root, parent)?;
    std::fs::rename(from, to)?;
    sync_directory(
        from.parent()
            .ok_or_else(|| MsError::Config("missing publication parent".into()))?,
    )?;
    sync_directory(parent)
}

fn sync_ancestors(root: &Path, path: &Path) -> Result<()> {
    for parent in path.ancestors() {
        if !parent.starts_with(root) {
            break;
        }
        sync_directory(parent)?;
    }
    Ok(())
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    std::fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn sync_tree(path: &Path) -> Result<()> {
    for entry in walkdir::WalkDir::new(path)
        .follow_links(false)
        .contents_first(true)
    {
        let entry =
            entry.map_err(|error| MsError::Config(format!("sync bundle directory: {error}")))?;
        if entry.file_type().is_file() {
            std::fs::File::open(entry.path())?.sync_all()?;
        } else if entry.file_type().is_dir() {
            sync_directory(entry.path())?;
        }
    }
    Ok(())
}

fn existing_digest(path: &Path) -> Result<Option<String>> {
    if path.try_exists()? {
        tree_digest(path).map(Some)
    } else {
        Ok(None)
    }
}

fn tree_digest(path: &Path) -> Result<String> {
    tree_digest_filtered(path, false)
}

fn tree_digest_filtered(path: &Path, canonical_normalization: bool) -> Result<String> {
    let mut entries = Vec::new();
    for entry in walkdir::WalkDir::new(path).follow_links(false) {
        let entry =
            entry.map_err(|error| MsError::Config(format!("inspect prepared bundle: {error}")))?;
        let relative = entry
            .path()
            .strip_prefix(path)
            .map_err(|error| MsError::Config(error.to_string()))?;
        if canonical_normalization
            && (CANONICAL_FILES
                .iter()
                .any(|name| relative == Path::new(name))
                || relative == Path::new(".bundle_meta.json")
                || relative == Path::new("usage-log.jsonl")
                || (entry.file_type().is_dir()
                    && (relative == Path::new("evidence") || relative == Path::new("tests"))))
        {
            continue;
        }
        let content = if entry.file_type().is_symlink() {
            format!("link:{}", std::fs::read_link(entry.path())?.display())
        } else if entry.file_type().is_file() {
            hash_bytes(&std::fs::read(entry.path())?)
        } else if entry.file_type().is_dir() {
            "directory".to_string()
        } else {
            return Err(MsError::ValidationFailed(
                "unsupported entry in bundle deployment".into(),
            ));
        };
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::symlink_metadata(entry.path())?
                .permissions()
                .mode()
        };
        #[cfg(not(unix))]
        let mode = u32::from(
            std::fs::symlink_metadata(entry.path())?
                .permissions()
                .readonly(),
        );
        entries.push((relative.to_path_buf(), content, mode));
    }
    entries.sort();
    Ok(hash_bytes(&serde_json::to_vec(&entries)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundler::{BundleInfo, BundleManifest, BundledSkill, InstallSource};
    use std::fs;

    fn publication(root: &Path) -> BundlePublication {
        let names = ["first", "second"];
        let manifest = BundleManifest {
            bundle: BundleInfo {
                id: "release".into(),
                name: "Release".into(),
                version: "2.0.0".into(),
                description: None,
                authors: Vec::new(),
                license: None,
                repository: None,
                keywords: Vec::new(),
                ms_version: None,
            },
            skills: names
                .iter()
                .map(|name| BundledSkill {
                    name: (*name).into(),
                    path: PathBuf::from(name),
                    version: Some("2.0.0".into()),
                    hash: None,
                    optional: false,
                })
                .collect(),
            meta_skills: Vec::new(),
            dependencies: Vec::new(),
            checksum: None,
            signatures: Vec::new(),
        };
        let files = names
            .iter()
            .map(|name| {
                (
                    (*name).to_string(),
                    vec![(PathBuf::from("SKILL.md"), b"# Release\n".to_vec())],
                )
            })
            .collect();
        let package = BundlePackage::build_from_files(manifest, &files).unwrap();
        let bundle = InstalledBundle {
            id: "release".into(),
            version: "2.0.0".into(),
            source: InstallSource::File {
                path: "/offline/release.msb".into(),
            },
            installed_at: chrono::Utc::now(),
            skills: names.iter().map(|name| (*name).to_string()).collect(),
            meta_skills: Vec::new(),
            retained_skills: Vec::new(),
            selected_skills_only: false,
            skill_paths: HashMap::new(),
            checksum: package.manifest.checksum.clone(),
            dependencies: Vec::new(),
            dependency_base: None,
        };
        BundlePublication::create(
            root,
            &package,
            bundle,
            names.iter().map(|name| (*name).to_string()).collect(),
            names
                .iter()
                .map(|name| ((*name).to_string(), SkillLayer::Project))
                .collect(),
            names
                .iter()
                .map(|name| ((*name).to_string(), None))
                .collect(),
        )
        .unwrap()
    }

    fn tree(path: &Path, body: &str) {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("SKILL.md"), body).unwrap();
    }

    fn stage(publication: &mut BundlePublication, root: &Path, name: &str) {
        publication
            .stage_directory(root, &root.join(name), |path| {
                tree(path, &format!("new {name}"));
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn unsealed_stages_never_expose_partial_installations() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        tree(&root.join("first"), "old first");
        let mut journal = publication(root);
        stage(&mut journal, root, "first");
        stage(&mut journal, root, "second");
        assert!(pending(root).unwrap().is_empty());
        assert_eq!(
            fs::read_to_string(root.join("first/SKILL.md")).unwrap(),
            "old first"
        );
        assert!(!root.join("second").exists());
        journal.seal().unwrap();
        let saved = pending(root).unwrap().pop().unwrap();
        assert_eq!(saved.package().unwrap().manifest.bundle.version, "2.0.0");
        assert_eq!(saved.deployments.len(), 2);
    }

    #[test]
    fn recovery_finishes_every_directory_rename_boundary_and_retains_originals() {
        for boundary in 0..=4 {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            tree(&root.join("first"), "old first");
            tree(&root.join("second"), "old second");
            let mut journal = publication(root);
            stage(&mut journal, root, "first");
            stage(&mut journal, root, "second");
            journal.seal().unwrap();
            let directory = journal.directory.clone();
            if boundary >= 1 {
                fs::rename(root.join("first"), directory.join("previous/0")).unwrap();
            }
            if boundary >= 2 {
                fs::rename(directory.join("next/0"), root.join("first")).unwrap();
            }
            if boundary >= 3 {
                fs::rename(root.join("second"), directory.join("previous/1")).unwrap();
            }
            if boundary >= 4 {
                fs::rename(directory.join("next/1"), root.join("second")).unwrap();
            }
            drop(journal);
            let mut recovered = pending(root).unwrap().pop().unwrap();
            recovered.deploy(root).unwrap();
            recovered.deploy(root).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("first/SKILL.md")).unwrap(),
                "new first"
            );
            assert_eq!(
                fs::read_to_string(root.join("second/SKILL.md")).unwrap(),
                "new second"
            );
            assert_eq!(
                fs::read_to_string(directory.join("previous/0/SKILL.md")).unwrap(),
                "old first"
            );
            assert_eq!(
                fs::read_to_string(directory.join("previous/1/SKILL.md")).unwrap(),
                "old second"
            );
            recovered.set_phase(PublicationPhase::Indexed).unwrap();
            BundleRegistry::open(root)
                .unwrap()
                .register(recovered.bundle.clone())
                .unwrap();
            let backup = root
                .join("bundles/backups")
                .join(hash_bytes(b"release").replace(':', "-"))
                .join(directory.file_name().unwrap());
            recovered.finish(root).unwrap();
            assert!(pending(root).unwrap().is_empty());
            assert_eq!(
                fs::read_to_string(backup.join("previous/1/SKILL.md")).unwrap(),
                "old second"
            );
            assert_eq!(
                BundleRegistry::open(root)
                    .unwrap()
                    .get("release")
                    .unwrap()
                    .version,
                "2.0.0"
            );
        }
    }

    #[test]
    fn a_new_target_published_before_phase_save_is_recoverable() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut journal = publication(root);
        stage(&mut journal, root, "first");
        journal.seal().unwrap();
        fs::rename(journal.directory.join("next/0"), root.join("first")).unwrap();
        let mut recovered = pending(root).unwrap().pop().unwrap();
        recovered.deploy(root).unwrap();
        assert_eq!(recovered.phase, PublicationPhase::Deployed);
        assert_eq!(
            fs::read_to_string(root.join("first/SKILL.md")).unwrap(),
            "new first"
        );
    }

    #[test]
    fn corrupt_later_stage_or_changed_original_never_overwrites_an_earlier_skill() {
        for change_original in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            tree(&root.join("first"), "old first");
            tree(&root.join("second"), "old second");
            let mut journal = publication(root);
            stage(&mut journal, root, "first");
            stage(&mut journal, root, "second");
            journal.seal().unwrap();
            let changed = if change_original {
                root.join("second/SKILL.md")
            } else {
                journal.directory.join("next/1/SKILL.md")
            };
            fs::write(&changed, "later edits").unwrap();
            let mut recovered = pending(root).unwrap().pop().unwrap();
            assert!(recovered.deploy(root).is_err());
            assert_eq!(
                fs::read_to_string(root.join("first/SKILL.md")).unwrap(),
                "old first"
            );
            assert_eq!(fs::read_to_string(changed).unwrap(), "later edits");
            assert!(!journal.directory.join("previous/0").exists());
        }
    }

    #[test]
    fn changes_during_staging_abort_before_a_recoverable_intent_is_published() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        tree(&root.join("first"), "original");
        let mut journal = publication(root);
        let result = journal.stage_directory(root, &root.join("first"), |path| {
            tree(path, "replacement");
            fs::write(root.join("first/SKILL.md"), "concurrent edit")?;
            Ok(())
        });
        assert!(result.is_err());
        assert!(pending(root).unwrap().is_empty());
        assert_eq!(
            fs::read_to_string(root.join("first/SKILL.md")).unwrap(),
            "concurrent edit"
        );
    }

    #[test]
    fn later_registry_release_and_corrupt_saved_payload_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let journal = publication(root);
        journal.seal().unwrap();
        let mut later = journal.bundle.clone();
        later.version = "3.0.0".into();
        BundleRegistry::open(root).unwrap().register(later).unwrap();
        assert!(journal.validate_registry(root).is_err());
        fs::write(journal.directory.join("bundle.msb"), "corrupt").unwrap();
        assert!(journal.package().is_err());
        assert_eq!(
            BundleRegistry::open(root)
                .unwrap()
                .get("release")
                .unwrap()
                .version,
            "3.0.0"
        );
    }

    #[test]
    fn edits_after_deployment_are_not_overwritten_on_retry() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut journal = publication(root);
        stage(&mut journal, root, "first");
        journal.seal().unwrap();
        journal.deploy(root).unwrap();
        fs::write(root.join("first/SKILL.md"), "post-crash edit").unwrap();
        let recovered = pending(root).unwrap().pop().unwrap();
        assert!(recovered.validate_deployed(root, |_| Ok(false)).is_err());
        assert_eq!(
            fs::read_to_string(root.join("first/SKILL.md")).unwrap(),
            "post-crash edit"
        );
        assert_eq!(recovered.phase, PublicationPhase::Deployed);
    }

    #[test]
    fn verified_canonical_normalization_still_protects_companions_and_local_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut journal = publication(root);
        journal
            .stage_directory(root, &root.join("first"), |stage| {
                tree(stage, "raw markdown");
                fs::create_dir(stage.join("scripts"))?;
                fs::write(stage.join("scripts/run.sh"), "upstream script")?;
                fs::write(stage.join("notes.txt"), "local notes")?;
                Ok(())
            })
            .unwrap();
        journal.seal().unwrap();
        journal.deploy(root).unwrap();
        fs::write(root.join("first/SKILL.md"), "canonical markdown").unwrap();
        fs::write(root.join("first/skill.spec.json"), "{}").unwrap();
        fs::write(root.join("first/.bundle_meta.json"), "{}").unwrap();
        fs::create_dir(root.join("first/evidence")).unwrap();
        fs::create_dir(root.join("first/tests")).unwrap();
        fs::write(root.join("first/usage-log.jsonl"), "").unwrap();
        assert!(journal.validate_deployed(root, |_| Ok(false)).is_err());
        journal.validate_deployed(root, |_| Ok(true)).unwrap();
        fs::write(root.join("first/scripts/run.sh"), "changed script").unwrap();
        assert!(journal.validate_deployed(root, |_| Ok(true)).is_err());
        fs::write(root.join("first/scripts/run.sh"), "upstream script").unwrap();
        fs::write(root.join("first/notes.txt"), "new local notes").unwrap();
        assert!(journal.validate_deployed(root, |_| Ok(true)).is_err());
        assert_eq!(
            fs::read_to_string(root.join("first/notes.txt")).unwrap(),
            "new local notes"
        );
    }

    #[cfg(unix)]
    #[test]
    fn recovery_refuses_a_destination_replaced_by_a_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        tree(&root.join("first"), "original");
        tree(&root.join("outside"), "outside");
        let mut journal = publication(root);
        stage(&mut journal, root, "first");
        journal.seal().unwrap();
        fs::rename(root.join("first"), root.join("preserved-original")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), root.join("first")).unwrap();
        assert!(pending(root).unwrap().pop().unwrap().deploy(root).is_err());
        assert_eq!(
            fs::read_to_string(root.join("outside/SKILL.md")).unwrap(),
            "outside"
        );
        assert_eq!(
            fs::read_to_string(root.join("preserved-original/SKILL.md")).unwrap(),
            "original"
        );
    }
}
