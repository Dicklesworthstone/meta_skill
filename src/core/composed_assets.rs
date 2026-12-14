//! Companion files for a skill's complete inheritance and include graph.
//!
//! Composition keeps package-relative paths intact. Different files at the same
//! path cannot safely be rebound to a parent, child, or included source, so a
//! complete load reports that ambiguity instead of returning the wrong bytes.

use std::collections::{BTreeMap, HashSet};

use super::assets::{AssetSnapshot, MAX_ASSET_FILES, MAX_ASSET_TOTAL_BYTES};
use super::resolution::SkillRepository;
use super::skill::{CompanionFile, SkillAssets, SkillSpec};
use crate::error::{MsError, Result};

/// Hydrate the canonical source packages that contribute composed instructions.
/// `snapshot_for` must read committed package data, never mutable source files.
/// Each source is read once, including sources reached through multiple aliases.
pub(crate) fn resolve_composed_assets<R, F>(
    root: &SkillSpec,
    repository: &R,
    mut snapshot_for: F,
) -> Result<SkillAssets>
where
    R: SkillRepository + ?Sized,
    F: FnMut(&str) -> Result<AssetSnapshot>,
{
    let mut sources = Vec::new();
    collect_sources(
        root,
        repository,
        &mut Vec::new(),
        &mut HashSet::new(),
        &mut sources,
    )?;

    let mut files: BTreeMap<String, (String, CompanionFile)> = BTreeMap::new();
    let mut total_bytes = 0usize;
    for source in sources {
        let snapshot = snapshot_for(&source)?;
        snapshot.validate()?;
        for file in snapshot.files {
            // Snapshots sort by their portable spelling, not Path's component
            // ordering (which orders "a/file" before "a.sh").
            let path = file.path.to_string_lossy().into_owned();
            if let Some((previous_source, previous)) = files.get(&path) {
                if previous != &file {
                    return Err(MsError::ValidationFailed(format!(
                        "composed skill '{}' has conflicting companion '{}' from '{}' and '{}'; use distinct package-relative paths or identical captured contents and permissions, then re-index the source skills",
                        root.metadata.id,
                        file.path.display(),
                        previous_source,
                        source,
                    )));
                }
            } else {
                if let Some((previous_source, previous)) = files.values().find(|(_, previous)| {
                    file.path.starts_with(&previous.path) || previous.path.starts_with(&file.path)
                }) {
                    return Err(MsError::ValidationFailed(format!(
                        "composed skill '{}' has conflicting file/directory paths '{}' from '{}' and '{}' from '{}'; use distinct package-relative paths, then re-index the source skills",
                        root.metadata.id,
                        previous.path.display(),
                        previous_source,
                        file.path.display(),
                        source,
                    )));
                }
                total_bytes += file.size_bytes as usize;
                // Bound the combined package before retaining more captured
                // files. Each source was already independently validated.
                if files.len() >= MAX_ASSET_FILES || total_bytes > MAX_ASSET_TOTAL_BYTES {
                    return Err(MsError::ValidationFailed(format!(
                        "composed skill '{}' exceeds the complete companion package limits ({MAX_ASSET_FILES} files, {MAX_ASSET_TOTAL_BYTES} bytes)",
                        root.metadata.id,
                    )));
                }
                files.insert(path, (source.clone(), file));
            }
        }
    }

    let snapshot = AssetSnapshot {
        format_version: AssetSnapshot::FORMAT_VERSION,
        files: files.into_values().map(|(_, file)| file).collect(),
    };
    snapshot.validate()?;
    Ok(snapshot.with_contents())
}

/// Legacy packages without companions may lack a snapshot. Metadata announcing
/// companions must have a captured snapshot before their bytes can be disclosed.
pub(crate) fn complete_snapshot(
    skill_id: &str,
    metadata: &SkillAssets,
    snapshot: Option<AssetSnapshot>,
) -> Result<AssetSnapshot> {
    if let Some(snapshot) = snapshot {
        return Ok(snapshot);
    }
    if metadata.scripts.is_empty()
        && metadata.references.is_empty()
        && metadata.tests.is_empty()
        && metadata.files.is_empty()
    {
        return Ok(AssetSnapshot::default());
    }
    Err(MsError::ValidationFailed(format!(
        "skill '{skill_id}' has companion files without a committed snapshot; re-index the skill before complete disclosure",
    )))
}

fn collect_sources<R: SkillRepository + ?Sized>(
    spec: &SkillSpec,
    repository: &R,
    active: &mut Vec<String>,
    visited: &mut HashSet<String>,
    sources: &mut Vec<String>,
) -> Result<()> {
    let id = &spec.metadata.id;
    if let Some(start) = active.iter().position(|source| source == id) {
        let mut cycle = active[start..].to_vec();
        cycle.push(id.clone());
        return Err(MsError::CyclicInheritance {
            skill_id: id.clone(),
            cycle,
        });
    }
    if visited.contains(id) {
        return Ok(());
    }
    active.push(id.clone());
    if let Some(parent_id) = &spec.extends {
        let parent = repository.resolve_reference(parent_id)?.ok_or_else(|| {
            MsError::ParentSkillNotFound {
                parent_id: parent_id.clone(),
                child_id: id.clone(),
            }
        })?;
        collect_sources(&parent.spec, repository, active, visited, sources)?;
    }
    for include in &spec.includes {
        // The instruction resolver treats a missing include as a warning and
        // carries on. Companion hydration must preserve that behavior.
        if let Some(source) = repository.resolve_reference(&include.skill)? {
            collect_sources(&source.spec, repository, active, visited, sources)?;
        }
    }
    active.pop();
    visited.insert(id.clone());
    sources.push(id.clone());
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use sha2::{Digest, Sha256};

    use super::*;
    use crate::core::resolution::RepositorySkillReference;
    use crate::core::skill::{
        AssetEncoding, CompanionKind, IncludePosition, IncludeTarget, SkillInclude,
    };

    #[derive(Default)]
    struct Repository {
        specs: HashMap<String, SkillSpec>,
        aliases: HashMap<String, String>,
    }

    impl SkillRepository for Repository {
        fn get(&self, id: &str) -> Result<Option<SkillSpec>> {
            Ok(self.specs.get(id).cloned())
        }

        fn resolve_reference(&self, reference: &str) -> Result<Option<RepositorySkillReference>> {
            let canonical = self
                .aliases
                .get(reference)
                .map_or(reference, String::as_str);
            Ok(self
                .specs
                .get(canonical)
                .map(|spec| RepositorySkillReference {
                    canonical_id: canonical.into(),
                    spec: spec.clone(),
                    chain: vec![reference.into(), canonical.into()],
                    warnings: Vec::new(),
                }))
        }
    }

    fn include(skill: &str) -> SkillInclude {
        SkillInclude {
            skill: skill.into(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        }
    }

    fn snapshot(path: &str, content: &str) -> AssetSnapshot {
        AssetSnapshot {
            format_version: AssetSnapshot::FORMAT_VERSION,
            files: vec![CompanionFile {
                path: path.into(),
                kind: CompanionKind::Script,
                encoding: AssetEncoding::Utf8,
                size_bytes: content.len() as u64,
                sha256: hex::encode(Sha256::digest(content.as_bytes())),
                executable: true,
                content: Some(content.into()),
            }],
        }
    }

    #[test]
    fn complete_composition_hydrates_transitive_canonical_sources_once() {
        let mut root = SkillSpec::new("root", "Root");
        root.extends = Some("retired-parent".into());
        root.includes = vec![include("included-alias"), include("optional-missing")];
        let mut parent = SkillSpec::new("current-parent", "Parent");
        parent.includes = vec![include("shared")];
        let mut included = SkillSpec::new("included", "Included");
        included.extends = Some("grandparent".into());
        included.includes = vec![include("shared")];
        let mut repo = Repository::default();
        for spec in [
            parent,
            included,
            SkillSpec::new("grandparent", "Grandparent"),
            SkillSpec::new("shared", "Shared"),
        ] {
            repo.specs.insert(spec.metadata.id.clone(), spec);
        }
        repo.aliases
            .insert("retired-parent".into(), "current-parent".into());
        repo.aliases
            .insert("included-alias".into(), "included".into());
        let mut reads = Vec::new();
        let assets = resolve_composed_assets(&root, &repo, |id| {
            reads.push(id.to_string());
            Ok(if id == "root" {
                AssetSnapshot::default()
            } else {
                snapshot(&format!("scripts/{id}.sh"), &format!("echo {id}\n"))
            })
        })
        .unwrap();
        assert_eq!(
            reads,
            [
                "shared",
                "current-parent",
                "grandparent",
                "included",
                "root"
            ]
        );
        assert_eq!(assets.files.len(), 4);
        assert_eq!(assets.scripts.len(), 4);
        assert!(assets.files.iter().all(|file| file.content.is_some()));
        assert!(
            assets
                .files
                .windows(2)
                .all(|pair| pair[0].path < pair[1].path)
        );
        let plan = crate::core::disclosure::DisclosurePlan::Level(
            crate::core::disclosure::DisclosureLevel::Complete,
        );
        let complete = crate::core::disclosure::disclose(&root, &assets, &plan).unwrap();
        let without_companions =
            crate::core::disclosure::disclose(&root, &SkillAssets::default(), &plan).unwrap();
        assert_eq!(complete.assets, assets.files);
        assert_eq!(complete.scripts.len(), 4);
        assert!(complete.token_estimate > without_companions.token_estimate);
    }

    #[test]
    fn complete_composition_deduplicates_identical_companions() {
        let mut root = SkillSpec::new("root", "Root");
        root.extends = Some("parent".into());
        let mut repo = Repository::default();
        repo.specs
            .insert("parent".into(), SkillSpec::new("parent", "Parent"));
        let assets = resolve_composed_assets(&root, &repo, |_| {
            Ok(snapshot("scripts/check.sh", "echo shared\n"))
        })
        .unwrap();
        assert_eq!(assets.files.len(), 1);
        assert_eq!(assets.scripts.len(), 1);
        assert_eq!(assets.files[0].content.as_deref(), Some("echo shared\n"));
    }

    #[test]
    fn complete_composition_sorts_paths_by_portable_spelling() {
        let mut root = SkillSpec::new("root", "Root");
        root.includes = vec![include("helper")];
        let mut repo = Repository::default();
        repo.specs
            .insert("helper".into(), SkillSpec::new("helper", "Helper"));
        let assets = resolve_composed_assets(&root, &repo, |id| {
            Ok(snapshot(
                if id == "helper" {
                    "scripts/a/run.sh"
                } else {
                    "scripts/a.sh"
                },
                "echo captured\n",
            ))
        })
        .unwrap();
        assert_eq!(assets.files[0].path, std::path::Path::new("scripts/a.sh"));
        assert_eq!(
            assets.files[1].path,
            std::path::Path::new("scripts/a/run.sh")
        );
    }

    #[test]
    fn complete_composition_rejects_conflicting_contents_and_permissions() {
        let mut root = SkillSpec::new("root", "Root");
        root.includes = vec![include("helper")];
        let mut repo = Repository::default();
        repo.specs
            .insert("helper".into(), SkillSpec::new("helper", "Helper"));
        for different_contents in [true, false] {
            let error = resolve_composed_assets(&root, &repo, |id| {
                let mut file = snapshot("scripts/check.sh", "echo shared\n");
                if id == "root" {
                    if different_contents {
                        file = snapshot("scripts/check.sh", "echo different\n");
                    } else {
                        file.files[0].executable = false;
                    }
                }
                Ok(file)
            })
            .unwrap_err()
            .to_string();
            assert!(error.contains("scripts/check.sh"));
            assert!(error.contains("'helper'") && error.contains("'root'"));
            assert!(error.contains("re-index"));
        }
    }

    #[test]
    fn complete_composition_preserves_missing_parent_and_cycle_errors() {
        let mut root = SkillSpec::new("root", "Root");
        root.extends = Some("absent".into());
        let mut repo = Repository::default();
        assert!(matches!(
            resolve_composed_assets(&root, &repo, |_| panic!(
                "no snapshot before graph validation"
            )),
            Err(MsError::ParentSkillNotFound { .. })
        ));
        root.extends = None;
        root.includes = vec![include("root-alias")];
        repo.aliases.insert("root-alias".into(), "root".into());
        repo.specs.insert("root".into(), root.clone());
        assert!(matches!(
            resolve_composed_assets(&root, &repo, |_| panic!("no snapshot before graph validation")),
            Err(MsError::CyclicInheritance { cycle, .. }) if cycle == ["root", "root"]
        ));
    }

    #[test]
    fn complete_composition_checks_each_captured_payload() {
        let root = SkillSpec::new("root", "Root");
        let error = resolve_composed_assets(&root, &Repository::default(), |_| {
            let mut invalid = snapshot("scripts/check.sh", "captured bytes");
            invalid.files[0].content = Some("changed bytes".into());
            Ok(invalid)
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("payload"));
    }

    #[test]
    fn complete_composition_rejects_cross_source_file_directory_collisions() {
        let mut root = SkillSpec::new("root", "Root");
        root.includes = vec![include("helper")];
        let mut repo = Repository::default();
        repo.specs
            .insert("helper".into(), SkillSpec::new("helper", "Helper"));
        for parent_first in [true, false] {
            let error = resolve_composed_assets(&root, &repo, |id| {
                Ok(snapshot(
                    if (id == "helper") == parent_first {
                        "scripts/check"
                    } else {
                        "scripts/check/run.sh"
                    },
                    "captured\n",
                ))
            })
            .unwrap_err()
            .to_string();
            assert!(error.contains("file/directory"));
            assert!(error.contains("'helper'") && error.contains("'root'"));
        }
    }

    #[test]
    fn complete_composition_bounds_the_combined_package() {
        let mut root = SkillSpec::new("root", "Root");
        root.includes = vec![include("helper")];
        let mut repo = Repository::default();
        repo.specs
            .insert("helper".into(), SkillSpec::new("helper", "Helper"));
        let error = resolve_composed_assets(&root, &repo, |id| {
            let files = (0..=MAX_ASSET_FILES / 2)
                .map(|number| {
                    snapshot(&format!("scripts/{id}/{number:04}.sh"), "x")
                        .files
                        .remove(0)
                })
                .collect();
            Ok(AssetSnapshot {
                format_version: AssetSnapshot::FORMAT_VERSION,
                files,
            })
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("complete companion package limits"));
    }

    #[test]
    fn complete_composition_keeps_legacy_snapshot_requirements() {
        let empty = SkillAssets::default();
        assert!(
            complete_snapshot("legacy", &empty, None)
                .unwrap()
                .files
                .is_empty()
        );
        let recorded = snapshot("scripts/check.sh", "echo captured\n");
        let metadata = recorded.metadata();
        let error = complete_snapshot("parent", &metadata, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("'parent'") && error.contains("re-index"));
        // An explicitly empty current snapshot retires an old companion list.
        assert!(
            complete_snapshot("parent", &metadata, Some(AssetSnapshot::default()))
                .unwrap()
                .files
                .is_empty()
        );
    }
}
