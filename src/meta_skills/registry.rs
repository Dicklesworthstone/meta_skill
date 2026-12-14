use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use crate::error::{MsError, Result};

use super::parser::MetaSkillParser;
use super::types::MetaSkill;

#[derive(Debug, Default)]
pub struct MetaSkillRegistry {
    meta_skills: HashMap<String, MetaSkill>,
    source_files: HashMap<String, Vec<PathBuf>>,
    tag_index: HashMap<String, Vec<String>>,
    tech_stack_index: HashMap<String, Vec<String>>,
}

/// Request-local discovery for loaders and recommendations. Broken definitions
/// retain their own diagnostics without hiding unrelated, usable task kits.
#[derive(Debug, Default)]
pub(crate) struct MetaSkillDiscovery {
    pub(crate) registry: MetaSkillRegistry,
    pub(crate) unavailable: HashMap<String, String>,
    pub(crate) warnings: Vec<String>,
}

impl MetaSkillDiscovery {
    /// Installed definitions form the base layer; authored files may override
    /// them without changing the bundle's signed or locally recorded content.
    pub(crate) fn from_installation(bundle_root: &Path, paths: &[PathBuf]) -> Self {
        let mut discovery = Self::default();
        if let Err(error) = discovery.load_installed_bundles(bundle_root) {
            discovery.warnings.push(format!(
                "cannot discover installed task kits in {}: {error}",
                bundle_root.display()
            ));
        }
        discovery.load_paths(paths);
        discovery
    }

    fn load_installed_bundles(&mut self, bundle_root: &Path) -> Result<()> {
        let installed = crate::bundler::registry::BundleRegistry::load(bundle_root)?;
        let mut definitions = BTreeMap::<_, Vec<_>>::new();
        for bundle in installed.list() {
            for definition in &bundle.meta_skills {
                definitions
                    .entry(definition.id.clone())
                    .or_default()
                    .push((bundle.id.as_str(), definition));
            }
        }
        for (id, mut sources) in definitions {
            sources.sort_by(|left, right| left.0.cmp(right.0));
            let loaded = if sources.len() != 1 {
                let owners = sources
                    .iter()
                    .map(|(owner, _)| *owner)
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(MsError::InvalidSkill(format!(
                    "task kit '{id}' has multiple installed definitions in bundles: {owners}; create an authored TOML override to select the intended definition"
                )))
            } else {
                let (owner, definition) = sources[0];
                definition
                    .parse()
                    .and_then(|meta| self.registry.insert(meta))
                    .map_err(|error| {
                        MsError::InvalidSkill(format!(
                            "cannot load task kit '{id}' from bundle '{owner}': {error}"
                        ))
                    })
            };
            if let Err(error) = loaded {
                let diagnostic = error.to_string();
                self.unavailable.insert(id, diagnostic.clone());
                self.warnings.push(diagnostic);
            }
        }
        Ok(())
    }

    fn load_paths(&mut self, paths: &[PathBuf]) {
        for path in paths {
            if matches!(path.try_exists(), Ok(false)) {
                continue;
            }
            for entry in WalkDir::new(path).follow_links(true).sort_by_file_name() {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        self.warnings
                            .push(format!("task-kit discovery failed: {error}"));
                        continue;
                    }
                };
                let path = entry.path();
                if !path.is_file() || !is_meta_skill_file(path) {
                    continue;
                }
                let content = std::fs::read_to_string(path);
                let loaded = match &content {
                    Ok(content) if !content.contains("[meta_skill]") => continue,
                    Ok(content) => MetaSkillParser::parse_str(content, path).and_then(|meta| {
                        let id = meta.id.clone();
                        self.registry.insert_file(meta, path)?;
                        self.unavailable.remove(&id);
                        Ok(())
                    }),
                    Err(error) => Err(MsError::InvalidSkill(format!(
                        "read meta-skill {}: {error}",
                        path.display()
                    ))),
                };
                if let Err(error) = loaded {
                    let diagnostic = format!(
                        "cannot load task-kit definition {}: {error}",
                        path.display()
                    );
                    // A readable ID retains override precedence even if the
                    // definition is invalid. Filenames never determine IDs.
                    if let Some(id) = content
                        .ok()
                        .and_then(|content| toml::from_str::<toml::Value>(&content).ok())
                        .and_then(|doc| {
                            doc.get("meta_skill")?
                                .get("id")?
                                .as_str()
                                .filter(|id| !id.is_empty())
                                .map(str::to_string)
                        })
                    {
                        self.unavailable.insert(id, diagnostic.clone());
                    }
                    self.warnings.push(diagnostic);
                }
            }
        }
        self.warnings.sort();
        self.warnings.dedup();
    }

    pub(crate) fn get(&self, id: &str) -> Result<Option<&MetaSkill>> {
        if let Some(error) = self.unavailable.get(id) {
            return Err(MsError::InvalidSkill(error.clone()));
        }
        Ok(self.registry.get(id))
    }

    /// Only definitions whose final override is valid may be recommended.
    pub(crate) fn all(&self) -> Vec<&MetaSkill> {
        let mut kits: Vec<_> = self
            .registry
            .all()
            .into_iter()
            .filter(|kit| !self.unavailable.contains_key(&kit.id))
            .collect();
        kits.sort_by(|left, right| left.id.cmp(&right.id));
        kits
    }
}

impl MetaSkillRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Strict discovery for authoring and inspection commands. Local files
    /// override installed definitions before unresolved bundle errors are
    /// reported, so users can recover an ambiguous or damaged installed kit.
    pub(crate) fn from_installation(bundle_root: &Path, paths: &[PathBuf]) -> Result<Self> {
        let mut discovery = MetaSkillDiscovery::default();
        discovery.load_installed_bundles(bundle_root)?;
        discovery.registry.load_from_paths(paths)?;
        let mut failures: Vec<_> = discovery
            .unavailable
            .iter()
            .filter(|(id, _)| !discovery.registry.source_files.contains_key(*id))
            .map(|(_, error)| error.as_str())
            .collect();
        failures.sort();
        if !failures.is_empty() {
            return Err(MsError::InvalidSkill(failures.join("; ")));
        }
        Ok(discovery.registry)
    }

    pub fn insert(&mut self, meta_skill: MetaSkill) -> Result<()> {
        meta_skill.validate()?;
        let id = meta_skill.id.clone();

        // Remove old index entries if updating
        if let Some(old) = self.meta_skills.insert(id, meta_skill.clone()) {
            self.remove_from_indexes(&old);
        }

        // Add new index entries
        self.add_to_indexes(&meta_skill);
        Ok(())
    }

    fn add_to_indexes(&mut self, meta_skill: &MetaSkill) {
        for tag in &meta_skill.metadata.tags {
            self.tag_index
                .entry(tag.clone())
                .or_default()
                .push(meta_skill.id.clone());
        }

        for stack in &meta_skill.metadata.tech_stacks {
            self.tech_stack_index
                .entry(stack.clone())
                .or_default()
                .push(meta_skill.id.clone());
        }
    }

    fn remove_from_indexes(&mut self, meta_skill: &MetaSkill) {
        for tag in &meta_skill.metadata.tags {
            if let Some(list) = self.tag_index.get_mut(tag) {
                if let Some(pos) = list.iter().position(|id| id == &meta_skill.id) {
                    list.swap_remove(pos);
                }
            }
        }

        for stack in &meta_skill.metadata.tech_stacks {
            if let Some(list) = self.tech_stack_index.get_mut(stack) {
                if let Some(pos) = list.iter().position(|id| id == &meta_skill.id) {
                    list.swap_remove(pos);
                }
            }
        }
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&MetaSkill> {
        self.meta_skills.get(id)
    }

    #[must_use]
    pub fn all(&self) -> Vec<&MetaSkill> {
        self.meta_skills.values().collect()
    }

    #[must_use]
    pub fn search(&self, query: &MetaSkillQuery) -> Vec<&MetaSkill> {
        let mut results: Vec<&MetaSkill> = self.meta_skills.values().collect();

        if let Some(text) = &query.text {
            let needle = text.to_lowercase();
            results.retain(|ms| {
                ms.id.to_lowercase().contains(&needle)
                    || ms.name.to_lowercase().contains(&needle)
                    || ms.description.to_lowercase().contains(&needle)
            });
        }

        if !query.tags.is_empty() {
            results.retain(|ms| {
                query
                    .tags
                    .iter()
                    .any(|tag| ms.metadata.tags.iter().any(|t| t == tag))
            });
        }

        if let Some(stack) = &query.tech_stack {
            results.retain(|ms| ms.metadata.tech_stacks.iter().any(|s| s == stack));
        }

        results.sort_by(|left, right| left.id.cmp(&right.id));
        results
    }

    pub fn load_from_paths(&mut self, paths: &[PathBuf]) -> Result<usize> {
        let mut count = 0usize;
        for path in paths {
            if path.is_file() {
                count += usize::from(self.load_file(path)?);
                continue;
            }

            if path.is_dir() {
                for entry in WalkDir::new(path)
                    .follow_links(true)
                    .sort_by_file_name()
                    .into_iter()
                    .filter_map(std::result::Result::ok)
                {
                    let entry_path = entry.path();
                    if !entry_path.is_file() {
                        continue;
                    }
                    count += usize::from(self.load_file(entry_path)?);
                }
            }
        }
        Ok(count)
    }

    fn load_file(&mut self, path: &Path) -> Result<bool> {
        let Some(meta) = parse_if_meta_skill(path)? else {
            return Ok(false);
        };
        self.insert_file(meta, path)?;
        Ok(true)
    }

    fn insert_file(&mut self, meta: MetaSkill, path: &Path) -> Result<()> {
        let id = meta.id.clone();
        self.insert(meta)?;
        self.source_files
            .entry(id)
            .or_default()
            .push(path.to_path_buf());
        Ok(())
    }

    /// Resolve one physical file for an edit, even when discovery roots overlap.
    pub(crate) fn definition_path(&self, id: &str) -> Result<PathBuf> {
        let paths = self
            .source_files
            .get(id)
            .ok_or_else(|| {
                if self.meta_skills.contains_key(id) {
                    MsError::ValidationFailed(format!(
                        "task kit '{id}' is installed from a bundle and has no editable TOML file; create a local override in .ms/meta-skills/{id}.toml, then pass that file to ms meta edit or ms meta pin"
                    ))
                } else {
                    MsError::NotFound(format!("meta-skill: {id}"))
                }
            })?;
        let mut paths = paths
            .iter()
            .map(std::fs::canonicalize)
            .collect::<std::io::Result<Vec<_>>>()?;
        paths.sort();
        paths.dedup();
        match paths.as_slice() {
            [path] => Ok(path.clone()),
            _ => Err(MsError::ValidationFailed(format!(
                "multiple definitions for '{id}'; pass the intended TOML file to ms meta edit: {}",
                paths
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    #[must_use]
    pub fn stats(&self) -> MetaSkillRegistryStats {
        MetaSkillRegistryStats {
            total: self.meta_skills.len(),
            tags_indexed: self.tag_index.len(),
            tech_stacks_indexed: self.tech_stack_index.len(),
        }
    }
}

#[derive(Debug, Default)]
pub struct MetaSkillQuery {
    pub text: Option<String>,
    pub tags: Vec<String>,
    pub tech_stack: Option<String>,
}

#[derive(Debug)]
pub struct MetaSkillRegistryStats {
    pub total: usize,
    pub tags_indexed: usize,
    pub tech_stacks_indexed: usize,
}

fn is_meta_skill_file(path: &Path) -> bool {
    matches!(path.extension().and_then(|ext| ext.to_str()), Some("toml"))
}

fn parse_if_meta_skill(path: &Path) -> Result<Option<MetaSkill>> {
    if !is_meta_skill_file(path) {
        return Ok(None);
    }

    let content = std::fs::read_to_string(path).map_err(|err| {
        MsError::InvalidSkill(format!("read meta-skill {}: {err}", path.display()))
    })?;
    if !content.contains("[meta_skill]") {
        return Ok(None);
    }

    let meta = MetaSkillParser::parse_str(&content, path)?;
    Ok(Some(meta))
}

#[cfg(test)]
mod tests {
    use super::super::types::{MetaSkillMetadata, MetaSkillSliceRef, PinStrategy};
    use super::*;
    use crate::bundler::{BundleRegistry, BundledMetaSkill, InstalledBundle};

    // =========================================
    // Test Helpers
    // =========================================

    fn valid_slice_ref() -> MetaSkillSliceRef {
        MetaSkillSliceRef {
            skill_id: "skill-1".to_string(),
            slice_ids: vec![],
            level: None,
            priority: 0,
            required: false,
            conditions: vec![],
        }
    }

    fn meta_skill_with_id(id: &str) -> MetaSkill {
        MetaSkill {
            id: id.to_string(),
            name: format!("Meta {id}"),
            description: format!("Description for {id}"),
            slices: vec![valid_slice_ref()],
            pin_strategy: PinStrategy::LatestCompatible,
            metadata: MetaSkillMetadata::default(),
            min_context_tokens: 0,
            recommended_context_tokens: 0,
        }
    }

    fn meta_skill_with_tags(id: &str, tags: Vec<&str>) -> MetaSkill {
        let mut meta = meta_skill_with_id(id);
        meta.metadata.tags = tags.into_iter().map(String::from).collect();
        meta
    }

    fn meta_skill_with_stacks(id: &str, stacks: Vec<&str>) -> MetaSkill {
        let mut meta = meta_skill_with_id(id);
        meta.metadata.tech_stacks = stacks.into_iter().map(String::from).collect();
        meta
    }

    fn bundled_kit(id: &str, name: &str) -> BundledMetaSkill {
        BundledMetaSkill {
            id: id.into(),
            definition: format!(
                "[meta_skill]\nid = {id:?}\nname = {name:?}\ndescription = \"Portable task kit\"\n\n[meta_skill.pin_strategy]\nexact_version = \"1.2.3\"\n\n[[slices]]\nskill_id = \"source\"\nslice_ids = [\"rule\"]\nrequired = true\n"
            ),
        }
    }

    fn installed_bundle(id: &str, kits: Vec<BundledMetaSkill>) -> InstalledBundle {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "version": "1.0.0",
            "source": { "type": "file", "path": format!("/{id}.msb") },
            "installed_at": "2026-01-01T00:00:00Z",
            "skills": ["source"],
            "meta_skills": kits,
            "checksum": null
        }))
        .unwrap()
    }

    // =========================================
    // Registry Construction Tests
    // =========================================

    #[test]
    fn registry_new_is_empty() {
        let registry = MetaSkillRegistry::new();
        assert!(registry.all().is_empty());
        let stats = registry.stats();
        assert_eq!(stats.total, 0);
    }

    #[test]
    fn registry_default_is_empty() {
        let registry = MetaSkillRegistry::default();
        assert!(registry.all().is_empty());
    }

    #[test]
    fn installed_task_kits_are_discovered_without_authoring_files() {
        let directory = tempfile::tempdir().unwrap();
        let archive = directory.path().join("archive");
        let authored = directory.path().join("state/meta-skills");
        let paths = [authored.clone()];
        assert!(
            MetaSkillDiscovery::from_installation(&archive, &paths)
                .all()
                .is_empty()
        );
        assert_eq!(
            MetaSkillRegistry::from_installation(&archive, &paths)
                .unwrap()
                .stats()
                .total,
            0
        );
        assert!(!archive.exists());

        let mut installed = BundleRegistry::open(&archive).unwrap();
        installed
            .register(installed_bundle(
                "team",
                vec![
                    bundled_kit("zeta", "Last kit"),
                    bundled_kit("alpha", "First kit"),
                ],
            ))
            .unwrap();
        let registry_path = archive.join("bundles/installed_bundles.json");
        let original = std::fs::read(&registry_path).unwrap();
        let discovery = MetaSkillDiscovery::from_installation(&archive, &paths);
        let ids: Vec<_> = discovery
            .all()
            .into_iter()
            .map(|kit| kit.id.as_str())
            .collect();
        assert_eq!(ids, ["alpha", "zeta"]);
        assert!(discovery.warnings.is_empty());
        let alpha = discovery.get("alpha").unwrap().unwrap();
        assert_eq!(
            alpha.pin_strategy,
            PinStrategy::ExactVersion("1.2.3".into())
        );
        assert_eq!(alpha.slices[0].slice_ids, ["rule"]);
        assert!(alpha.slices[0].required);

        let strict = MetaSkillRegistry::from_installation(&archive, &paths).unwrap();
        assert_eq!(strict.stats().total, 2);
        let search_ids: Vec<_> = strict
            .search(&MetaSkillQuery::default())
            .into_iter()
            .map(|kit| kit.id.as_str())
            .collect();
        assert_eq!(search_ids, ["alpha", "zeta"]);
        let edit_error = strict.definition_path("alpha").unwrap_err().to_string();
        assert!(
            edit_error.contains("local override") && edit_error.contains("ms meta pin"),
            "{edit_error}"
        );
        assert_eq!(std::fs::read(&registry_path).unwrap(), original);
        assert!(!authored.exists());
    }

    #[test]
    fn authored_files_override_bundled_kits_and_rejected_overrides_stay_unavailable() {
        let directory = tempfile::tempdir().unwrap();
        let archive = directory.path().join("archive");
        let authored = directory.path().join("state/meta-skills");
        std::fs::create_dir_all(&authored).unwrap();
        let mut installed = BundleRegistry::open(&archive).unwrap();
        installed
            .register(installed_bundle(
                "team",
                vec![
                    bundled_kit("shared", "Installed"),
                    bundled_kit("healthy", "Healthy"),
                ],
            ))
            .unwrap();
        let registry_path = archive.join("bundles/installed_bundles.json");
        let original = std::fs::read(&registry_path).unwrap();
        let path = authored.join("local.toml");
        std::fs::write(&path, bundled_kit("shared", "Authored override").definition).unwrap();
        let paths = [authored];

        let discovery = MetaSkillDiscovery::from_installation(&archive, &paths);
        assert_eq!(
            discovery.get("shared").unwrap().unwrap().name,
            "Authored override"
        );
        let strict = MetaSkillRegistry::from_installation(&archive, &paths).unwrap();
        assert_eq!(strict.get("shared").unwrap().name, "Authored override");
        assert_eq!(
            strict.definition_path("shared").unwrap(),
            path.canonicalize().unwrap()
        );
        assert_eq!(strict.stats().total, 2);

        std::fs::write(
            &path,
            "[meta_skill]\nid = 'shared'\nname = 'Rejected'\ndescription = 'Missing slices'\n",
        )
        .unwrap();
        let rejected = MetaSkillDiscovery::from_installation(&archive, &paths);
        assert!(rejected.get("shared").is_err());
        assert!(rejected.get("healthy").unwrap().is_some());
        assert!(MetaSkillRegistry::from_installation(&archive, &paths).is_err());
        assert_eq!(std::fs::read(&registry_path).unwrap(), original);
    }

    #[test]
    fn installed_definition_errors_are_isolated_deterministic_and_repairable() {
        let directory = tempfile::tempdir().unwrap();
        let archive = directory.path().join("archive");
        let mut installed = BundleRegistry::open(&archive).unwrap();
        let broken = BundledMetaSkill {
            id: "broken".into(),
            definition: "[meta_skill]\nname = [".into(),
        };
        let mismatched = BundledMetaSkill {
            id: "mismatched".into(),
            definition: bundled_kit("unexpected", "Mismatched").definition,
        };
        installed
            .register(installed_bundle(
                "z-bundle",
                vec![
                    bundled_kit("duplicate", "Second owner"),
                    broken,
                    mismatched,
                    bundled_kit("healthy", "Healthy"),
                ],
            ))
            .unwrap();
        installed
            .register(installed_bundle(
                "a-bundle",
                vec![bundled_kit("duplicate", "First owner")],
            ))
            .unwrap();

        let discovery = MetaSkillDiscovery::from_installation(&archive, &[]);
        assert_eq!(discovery.all().len(), 1);
        assert!(discovery.get("healthy").unwrap().is_some());
        assert!(discovery.get("unexpected").unwrap().is_none());
        let duplicate_error = discovery.get("duplicate").unwrap_err().to_string();
        assert!(
            duplicate_error.contains("a-bundle, z-bundle"),
            "{duplicate_error}"
        );
        assert!(
            discovery
                .get("broken")
                .unwrap_err()
                .to_string()
                .contains("z-bundle")
        );
        assert!(
            discovery
                .get("mismatched")
                .unwrap_err()
                .to_string()
                .contains("different id")
        );
        assert_eq!(
            discovery.warnings,
            MetaSkillDiscovery::from_installation(&archive, &[]).warnings
        );
        assert!(MetaSkillRegistry::from_installation(&archive, &[]).is_err());

        let authored = directory.path().join("authored");
        std::fs::create_dir_all(&authored).unwrap();
        for id in ["broken", "duplicate", "mismatched"] {
            std::fs::write(
                authored.join(format!("{id}.toml")),
                bundled_kit(id, "Local recovery").definition,
            )
            .unwrap();
        }
        let paths = [authored];
        let repaired = MetaSkillDiscovery::from_installation(&archive, &paths);
        assert_eq!(repaired.all().len(), 4);
        assert!(repaired.unavailable.is_empty());
        let strict = MetaSkillRegistry::from_installation(&archive, &paths).unwrap();
        assert_eq!(strict.stats().total, 4);
        assert_eq!(strict.get("duplicate").unwrap().name, "Local recovery");
    }

    #[test]
    fn installed_task_kit_discovery_reloads_updates_and_removal() {
        let directory = tempfile::tempdir().unwrap();
        let archive = directory.path().join("archive");
        let mut installed = BundleRegistry::open(&archive).unwrap();
        installed
            .register(installed_bundle(
                "team",
                vec![bundled_kit("task", "Original")],
            ))
            .unwrap();
        let original = MetaSkillDiscovery::from_installation(&archive, &[]);
        assert_eq!(original.get("task").unwrap().unwrap().name, "Original");

        installed
            .register(installed_bundle(
                "team",
                vec![bundled_kit("task", "Updated")],
            ))
            .unwrap();
        let updated = MetaSkillDiscovery::from_installation(&archive, &[]);
        assert_eq!(updated.get("task").unwrap().unwrap().name, "Updated");
        installed.unregister("team").unwrap();
        let removed = MetaSkillDiscovery::from_installation(&archive, &[]);
        assert!(removed.get("task").unwrap().is_none());
        assert!(removed.all().is_empty());
        assert_eq!(
            MetaSkillRegistry::from_installation(&archive, &[])
                .unwrap()
                .stats()
                .total,
            0
        );
    }

    #[test]
    fn corrupted_bundle_registry_preserves_authored_discovery_and_disk_contents() {
        let directory = tempfile::tempdir().unwrap();
        let archive = directory.path().join("archive");
        std::fs::create_dir_all(archive.join("bundles")).unwrap();
        let registry_path = archive.join("bundles/installed_bundles.json");
        std::fs::write(&registry_path, "{corrupt registry").unwrap();
        let authored = directory.path().join("authored");
        std::fs::create_dir_all(&authored).unwrap();
        std::fs::write(
            authored.join("local.toml"),
            bundled_kit("local", "Local").definition,
        )
        .unwrap();
        let paths = [authored];

        let discovery = MetaSkillDiscovery::from_installation(&archive, &paths);
        assert!(discovery.get("local").unwrap().is_some());
        assert!(
            discovery
                .warnings
                .iter()
                .any(|warning| warning.contains("invalid bundle registry"))
        );
        let error = MetaSkillRegistry::from_installation(&archive, &paths)
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid bundle registry"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&registry_path).unwrap(),
            "{corrupt registry"
        );
    }

    #[test]
    fn discovery_isolates_failures_and_respects_rejected_overrides() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let definition = |id: &str, name: &str, valid: bool| {
            let mut text =
                format!("[meta_skill]\nid = {id:?}\nname = {name:?}\ndescription = \"Task kit\"\n");
            if valid {
                text.push_str("\n[[slices]]\nskill_id = \"source\"\n");
            }
            text
        };
        std::fs::write(first.join("broken.toml"), "[meta_skill]\nname = [").unwrap();
        std::fs::write(first.join("opaque.toml"), [0xff, 0xfe]).unwrap();
        std::fs::write(
            first.join("working.toml"),
            definition("working", "Working", true),
        )
        .unwrap();
        std::fs::write(
            first.join("overridden.toml"),
            definition("overridden", "Older", true),
        )
        .unwrap();
        std::fs::write(
            first.join("repaired.toml"),
            definition("repaired", "Rejected", false),
        )
        .unwrap();
        std::fs::write(
            second.join("overridden.toml"),
            definition("overridden", "Rejected override", false),
        )
        .unwrap();
        std::fs::write(
            second.join("repaired.toml"),
            definition("repaired", "Repaired", true),
        )
        .unwrap();

        let discovery = MetaSkillDiscovery::from_installation(
            &directory.path().join("archive"),
            &[first, second],
        );
        let ids: Vec<_> = discovery
            .all()
            .into_iter()
            .map(|kit| kit.id.as_str())
            .collect();
        assert_eq!(ids, ["repaired", "working"]);
        assert_eq!(discovery.get("working").unwrap().unwrap().name, "Working");
        assert_eq!(discovery.get("repaired").unwrap().unwrap().name, "Repaired");
        let error = discovery.get("overridden").unwrap_err().to_string();
        assert!(
            error.contains("second") && error.contains("overridden.toml"),
            "{error}"
        );
        assert!(discovery.get("opaque").unwrap().is_none());
        assert!(discovery.get("unknown").unwrap().is_none());
        assert!(
            discovery
                .warnings
                .iter()
                .any(|warning| warning.contains("broken.toml"))
        );
        assert!(
            discovery
                .warnings
                .iter()
                .any(|warning| warning.contains("opaque.toml"))
        );
    }

    #[test]
    fn registry_debug() {
        let registry = MetaSkillRegistry::new();
        let debug = format!("{:?}", registry);
        assert!(debug.contains("MetaSkillRegistry"));
    }

    // =========================================
    // Registry Insert Tests
    // =========================================

    #[test]
    fn registry_insert_single() {
        let mut registry = MetaSkillRegistry::new();
        let meta = meta_skill_with_id("meta-1");
        registry.insert(meta).unwrap();

        assert_eq!(registry.all().len(), 1);
        assert!(registry.get("meta-1").is_some());
    }

    #[test]
    fn registry_insert_multiple() {
        let mut registry = MetaSkillRegistry::new();
        registry.insert(meta_skill_with_id("meta-1")).unwrap();
        registry.insert(meta_skill_with_id("meta-2")).unwrap();
        registry.insert(meta_skill_with_id("meta-3")).unwrap();

        assert_eq!(registry.all().len(), 3);
    }

    #[test]
    fn registry_insert_updates_existing() {
        let mut registry = MetaSkillRegistry::new();
        let mut meta = meta_skill_with_id("meta-1");
        meta.description = "Original".to_string();
        registry.insert(meta).unwrap();

        let mut updated = meta_skill_with_id("meta-1");
        updated.description = "Updated".to_string();
        registry.insert(updated).unwrap();

        assert_eq!(registry.all().len(), 1);
        let found = registry.get("meta-1").unwrap();
        assert_eq!(found.description, "Updated");
    }

    #[test]
    fn registry_insert_validates() {
        let mut registry = MetaSkillRegistry::new();
        let invalid = MetaSkill {
            id: "".to_string(), // Invalid
            name: "Name".to_string(),
            description: "Desc".to_string(),
            slices: vec![valid_slice_ref()],
            pin_strategy: PinStrategy::LatestCompatible,
            metadata: MetaSkillMetadata::default(),
            min_context_tokens: 0,
            recommended_context_tokens: 0,
        };

        assert!(registry.insert(invalid).is_err());
        assert_eq!(registry.all().len(), 0);
    }

    // =========================================
    // Registry Indexing Tests
    // =========================================

    #[test]
    fn registry_indexes_tags_and_stacks() {
        let meta = MetaSkill {
            id: "test".to_string(),
            name: "Test".to_string(),
            description: "Desc".to_string(),
            slices: vec![valid_slice_ref()],
            pin_strategy: PinStrategy::LatestCompatible,
            metadata: MetaSkillMetadata {
                author: None,
                version: "0.1.0".to_string(),
                tags: vec!["tag1".to_string()],
                tech_stacks: vec!["rust".to_string()],
                updated_at: None,
            },
            min_context_tokens: 0,
            recommended_context_tokens: 0,
        };

        let mut registry = MetaSkillRegistry::new();
        registry.insert(meta).unwrap();
        let stats = registry.stats();
        assert_eq!(stats.total, 1);
        assert_eq!(stats.tags_indexed, 1);
        assert_eq!(stats.tech_stacks_indexed, 1);
    }

    #[test]
    fn registry_indexes_multiple_tags() {
        let mut registry = MetaSkillRegistry::new();
        registry
            .insert(meta_skill_with_tags("m1", vec!["cli", "rust"]))
            .unwrap();

        let stats = registry.stats();
        assert_eq!(stats.tags_indexed, 2);
    }

    #[test]
    fn registry_indexes_shared_tags() {
        let mut registry = MetaSkillRegistry::new();
        registry
            .insert(meta_skill_with_tags("m1", vec!["rust"]))
            .unwrap();
        registry
            .insert(meta_skill_with_tags("m2", vec!["rust"]))
            .unwrap();

        // Both share "rust" tag
        let stats = registry.stats();
        assert_eq!(stats.tags_indexed, 1);
        assert_eq!(stats.total, 2);
    }

    #[test]
    fn registry_update_reindexes_tags() {
        let mut registry = MetaSkillRegistry::new();
        registry
            .insert(meta_skill_with_tags("m1", vec!["old-tag"]))
            .unwrap();

        // Update with new tags
        registry
            .insert(meta_skill_with_tags("m1", vec!["new-tag"]))
            .unwrap();

        let query = MetaSkillQuery {
            text: None,
            tags: vec!["old-tag".to_string()],
            tech_stack: None,
        };
        assert!(registry.search(&query).is_empty());

        let query = MetaSkillQuery {
            text: None,
            tags: vec!["new-tag".to_string()],
            tech_stack: None,
        };
        assert_eq!(registry.search(&query).len(), 1);
    }

    // =========================================
    // Registry Get Tests
    // =========================================

    #[test]
    fn registry_get_existing() {
        let mut registry = MetaSkillRegistry::new();
        registry.insert(meta_skill_with_id("meta-1")).unwrap();

        let found = registry.get("meta-1");
        assert!(found.is_some());
        assert_eq!(found.unwrap().id, "meta-1");
    }

    #[test]
    fn registry_get_nonexistent() {
        let registry = MetaSkillRegistry::new();
        assert!(registry.get("nonexistent").is_none());
    }

    // =========================================
    // Registry Search Tests
    // =========================================

    #[test]
    fn registry_search_by_text_in_id() {
        let mut registry = MetaSkillRegistry::new();
        registry.insert(meta_skill_with_id("rust-cli")).unwrap();
        registry.insert(meta_skill_with_id("python-web")).unwrap();

        let query = MetaSkillQuery {
            text: Some("rust".to_string()),
            tags: vec![],
            tech_stack: None,
        };

        let results = registry.search(&query);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "rust-cli");
    }

    #[test]
    fn registry_search_by_text_in_name() {
        let mut registry = MetaSkillRegistry::new();
        let mut meta = meta_skill_with_id("m1");
        meta.name = "Rust CLI Tools".to_string();
        registry.insert(meta).unwrap();

        let query = MetaSkillQuery {
            text: Some("tools".to_string()),
            tags: vec![],
            tech_stack: None,
        };

        let results = registry.search(&query);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn registry_search_by_text_in_description() {
        let mut registry = MetaSkillRegistry::new();
        let mut meta = meta_skill_with_id("m1");
        meta.description = "Learn advanced Kubernetes techniques".to_string();
        registry.insert(meta).unwrap();

        let query = MetaSkillQuery {
            text: Some("kubernetes".to_string()),
            tags: vec![],
            tech_stack: None,
        };

        let results = registry.search(&query);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn registry_search_by_text_case_insensitive() {
        let mut registry = MetaSkillRegistry::new();
        registry.insert(meta_skill_with_id("RUST-CLI")).unwrap();

        let query = MetaSkillQuery {
            text: Some("rust".to_string()),
            tags: vec![],
            tech_stack: None,
        };

        assert_eq!(registry.search(&query).len(), 1);
    }

    #[test]
    fn registry_search_by_tags() {
        let mut registry = MetaSkillRegistry::new();
        registry
            .insert(meta_skill_with_tags("m1", vec!["rust", "cli"]))
            .unwrap();
        registry
            .insert(meta_skill_with_tags("m2", vec!["python"]))
            .unwrap();

        let query = MetaSkillQuery {
            text: None,
            tags: vec!["rust".to_string()],
            tech_stack: None,
        };

        let results = registry.search(&query);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "m1");
    }

    #[test]
    fn registry_search_by_multiple_tags_any_match() {
        let mut registry = MetaSkillRegistry::new();
        registry
            .insert(meta_skill_with_tags("m1", vec!["rust"]))
            .unwrap();
        registry
            .insert(meta_skill_with_tags("m2", vec!["python"]))
            .unwrap();

        // Should find m1 because it has "rust"
        let query = MetaSkillQuery {
            text: None,
            tags: vec!["rust".to_string(), "go".to_string()],
            tech_stack: None,
        };

        let results = registry.search(&query);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "m1");
    }

    #[test]
    fn registry_search_by_tech_stack() {
        let mut registry = MetaSkillRegistry::new();
        registry
            .insert(meta_skill_with_stacks("m1", vec!["rust"]))
            .unwrap();
        registry
            .insert(meta_skill_with_stacks("m2", vec!["python"]))
            .unwrap();

        let query = MetaSkillQuery {
            text: None,
            tags: vec![],
            tech_stack: Some("rust".to_string()),
        };

        let results = registry.search(&query);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "m1");
    }

    #[test]
    fn registry_search_combined_filters() {
        let mut registry = MetaSkillRegistry::new();
        let mut m1 = meta_skill_with_tags("rust-web", vec!["web"]);
        m1.metadata.tech_stacks = vec!["rust".to_string()];
        registry.insert(m1).unwrap();

        let mut m2 = meta_skill_with_tags("python-web", vec!["web"]);
        m2.metadata.tech_stacks = vec!["python".to_string()];
        registry.insert(m2).unwrap();

        // Search for "web" tag with "rust" tech stack
        let query = MetaSkillQuery {
            text: None,
            tags: vec!["web".to_string()],
            tech_stack: Some("rust".to_string()),
        };

        let results = registry.search(&query);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "rust-web");
    }

    #[test]
    fn registry_search_empty_query_returns_all() {
        let mut registry = MetaSkillRegistry::new();
        registry.insert(meta_skill_with_id("m1")).unwrap();
        registry.insert(meta_skill_with_id("m2")).unwrap();

        let query = MetaSkillQuery::default();
        let results = registry.search(&query);
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn registry_search_no_matches() {
        let mut registry = MetaSkillRegistry::new();
        registry.insert(meta_skill_with_id("rust-cli")).unwrap();

        let query = MetaSkillQuery {
            text: Some("nonexistent".to_string()),
            tags: vec![],
            tech_stack: None,
        };

        assert!(registry.search(&query).is_empty());
    }

    // =========================================
    // Registry Stats Tests
    // =========================================

    #[test]
    fn registry_stats_empty() {
        let registry = MetaSkillRegistry::new();
        let stats = registry.stats();
        assert_eq!(stats.total, 0);
        assert_eq!(stats.tags_indexed, 0);
        assert_eq!(stats.tech_stacks_indexed, 0);
    }

    #[test]
    fn registry_stats_debug() {
        let registry = MetaSkillRegistry::new();
        let stats = registry.stats();
        let debug = format!("{:?}", stats);
        assert!(debug.contains("MetaSkillRegistryStats"));
    }

    // =========================================
    // MetaSkillQuery Tests
    // =========================================

    #[test]
    fn query_default_values() {
        let query = MetaSkillQuery::default();
        assert!(query.text.is_none());
        assert!(query.tags.is_empty());
        assert!(query.tech_stack.is_none());
    }

    #[test]
    fn query_debug() {
        let query = MetaSkillQuery {
            text: Some("test".to_string()),
            tags: vec!["tag1".to_string()],
            tech_stack: Some("rust".to_string()),
        };
        let debug = format!("{:?}", query);
        assert!(debug.contains("MetaSkillQuery"));
        assert!(debug.contains("test"));
    }

    // =========================================
    // is_meta_skill_file Tests
    // =========================================

    #[test]
    fn is_meta_skill_file_toml() {
        assert!(is_meta_skill_file(Path::new("skill.toml")));
        assert!(is_meta_skill_file(Path::new("/path/to/meta.toml")));
    }

    #[test]
    fn is_meta_skill_file_non_toml() {
        assert!(!is_meta_skill_file(Path::new("skill.md")));
        assert!(!is_meta_skill_file(Path::new("skill.json")));
        assert!(!is_meta_skill_file(Path::new("skill")));
    }
}
