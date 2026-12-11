//! Publish an accepted build as a complete, immediately usable registry package.
//!
//! The caller owns the checkpoint and the final completion marker. It records
//! `started` while holding the returned writer lock before writing any output,
//! and keeps that checkpoint until archive, database and search publication all
//! finish. Retrying may reuse only the exact frozen package.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::app::AppContext;
use crate::core::assets::AssetSnapshot;
use crate::core::{SkillEvidenceIndex, SkillLayer, SkillSpec};
use crate::error::{MsError, Result};
use crate::storage::{GlobalLock, TxManager};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::cli::commands) struct PublicationState {
    pub assets: AssetSnapshot,
    pub started: bool,
}

impl PublicationState {
    pub fn capture(skill_path: &Path) -> Result<Self> {
        let directory = skill_path.parent().ok_or_else(|| {
            MsError::ValidationFailed("Build output has no source directory".into())
        })?;
        let assets = match std::fs::symlink_metadata(directory) {
            Ok(_) => crate::core::assets::discover_in_directory(directory)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => AssetSnapshot::default(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            assets,
            started: false,
        })
    }
}

pub(in crate::cli::commands) struct BuildPackage {
    pub spec: SkillSpec,
    evidence: SkillEvidenceIndex,
    assets: AssetSnapshot,
}

impl BuildPackage {
    pub fn parse(
        skill_path: &Path,
        spec_json: &str,
        markdown: &str,
        evidence_json: &str,
        state: &PublicationState,
    ) -> Result<Self> {
        let (spec, evidence) = crate::core::validation::parse_skill_package(
            skill_path,
            markdown,
            Some(spec_json),
            Some(evidence_json),
        )?;
        state.assets.validate()?;
        Ok(Self {
            spec,
            evidence: evidence.expect("provided evidence was validated"),
            assets: state.assets.clone(),
        })
    }

    /// Check ownership after recovery and before persisting publication intent.
    /// A fresh build never replaces another skill, even when mining a delta from
    /// the same topic. Only an already-started exact replay may reuse its ID.
    pub fn check_target(
        &self,
        ctx: &AppContext,
        skill_path: &Path,
        output_spec: Option<&Path>,
        started: bool,
    ) -> Result<()> {
        let id = &self.spec.metadata.id;
        let archive_path = ctx.git.skill_path(id).ok_or_else(|| {
            MsError::ValidationFailed(format!("Build produced an invalid skill ID: {id}"))
        })?;
        let resolved_skill = ensure_external_output(ctx, skill_path)?;
        let directory = resolved_skill.parent().ok_or_else(|| {
            MsError::ValidationFailed("Build output has no source directory".into())
        })?;
        let origins = ctx.db.list_skill_origins()?;
        // Every build writes canonical sidecars beside SKILL.md. A registered
        // loose Markdown source in that directory owns those sidecars too.
        for owner in &origins {
            if owner.skill_id != *id
                && resolve_output(Path::new(&owner.origin_path))?.parent() == Some(directory)
            {
                return Err(MsError::ValidationFailed(format!(
                    "Build output {} would modify the source package of skill '{}'. Choose a different --output directory so the previous skill remains intact.",
                    skill_path.display(),
                    owner.skill_id
                )));
            }
        }
        if let Some(path) = output_spec {
            let resolved_export = ensure_external_output(ctx, path)?;
            for artifact in [
                "SKILL.md",
                "evidence.json",
                "patterns.json",
                "build-manifest.json",
                "mining-manifest.json",
                "calibration.md",
                "assets.json",
            ] {
                if resolved_export == directory.join(artifact) {
                    return Err(MsError::ValidationFailed(format!(
                        "--output-spec would replace the generated {artifact}. Choose a separate JSON file or this package's skill.spec.json."
                    )));
                }
            }
            // An export can target a loose registered Markdown file, or a
            // sidecar beside a canonical SKILL.md. Neither grants ownership of
            // that other skill's source package.
            for protected in [path.to_path_buf(), path.with_file_name("SKILL.md")] {
                for owner in ctx.db.find_skill_ids_by_origin_path(&protected)? {
                    if owner != *id {
                        return Err(MsError::ValidationFailed(format!(
                            "--output-spec {} would modify the source package of skill '{owner}'. Choose a separate output file.",
                            path.display()
                        )));
                    }
                }
            }
            if resolved_export.file_name().is_some_and(|name| {
                [
                    "skill.spec.json",
                    "evidence.json",
                    "spec.lens.json",
                    "metadata.yaml",
                    "assets.json",
                ]
                .iter()
                .any(|sidecar| name == *sidecar)
            }) {
                for owner in &origins {
                    if owner.skill_id != *id
                        && resolve_output(Path::new(&owner.origin_path))?.parent()
                            == resolved_export.parent()
                    {
                        return Err(MsError::ValidationFailed(format!(
                            "--output-spec {} would modify a sidecar of skill '{}'. Choose a separate output file.",
                            path.display(),
                            owner.skill_id
                        )));
                    }
                }
            }
        }

        if let Some(alias) = ctx.db.resolve_alias(id)? {
            return Err(collision(
                id,
                &format!("the ID is an alias for {}", alias.canonical_id),
            ));
        }
        let existing = ctx.db.get_skill(id)?;
        if existing.as_ref().is_some_and(|skill| skill.is_deprecated) {
            return Err(collision(id, "the existing skill is retired"));
        }
        let committed = ctx.git.skill_committed(id)?;
        if existing.is_some() || committed {
            if !started
                || !committed
                || !ctx.git.skill_package_committed(
                    &self.spec,
                    Some(&self.evidence),
                    Some(&self.assets),
                )?
            {
                return Err(collision(id, "another package already owns this ID"));
            }
            if existing
                .as_ref()
                .is_some_and(|skill| skill.source_layer != SkillLayer::Project.as_str())
            {
                return Err(collision(
                    id,
                    "the existing package belongs to another layer",
                ));
            }
            if ctx.db.get_skill_origin(id)?.is_some() && !ctx.db.skill_came_from(id, skill_path)? {
                return Err(collision(id, "the existing package has another source"));
            }
        } else {
            // Git status omits an empty or ignored orphan directory, and exists()
            // misses dangling links. Neither is an available publication target.
            match std::fs::symlink_metadata(&archive_path) {
                Ok(_) => {
                    return Err(collision(
                        id,
                        "the archive path already contains local data",
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        ctx.git.require_clean_skill_package(id)?;

        for owner in ctx.db.find_skill_ids_by_origin_path(skill_path)? {
            if owner != *id {
                return Err(MsError::ValidationFailed(format!(
                    "Build output {} is the source of skill '{owner}'. Choose a different --output directory so the previous skill remains intact.",
                    skill_path.display()
                )));
            }
        }
        Ok(())
    }

    /// The caller holds GlobalLock and has durably saved publication intent.
    pub fn publish(&self, ctx: &AppContext, skill_path: &Path) -> Result<()> {
        let manager = TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?;
        manager.write_skill_packages(&[(
            &self.spec,
            SkillLayer::Project,
            Some(&self.evidence),
            Some(&self.assets),
        )])?;
        let source = std::path::absolute(skill_path)?;
        let root = source.parent().ok_or_else(|| {
            MsError::ValidationFailed("Build output has no source directory".into())
        })?;
        ctx.db.record_skill_origin(
            &self.spec.metadata.id,
            &source.to_string_lossy(),
            &root.to_string_lossy(),
        )?;
        crate::cli::commands::index::refresh_published_skill(
            ctx,
            std::slice::from_ref(&self.spec.metadata.id),
        )
    }
}

/// Take the publication lock only at completion, never throughout mining or review.
pub(in crate::cli::commands) fn lock(ctx: &AppContext) -> Result<GlobalLock> {
    lock_for_store(ctx, None)
}

pub(super) fn lock_for_store(
    ctx: &AppContext,
    expected: Option<crate::app::StoreIdentity>,
) -> Result<GlobalLock> {
    ctx.require_writable_search()?;
    let lock = GlobalLock::acquire(&ctx.ms_root)?;
    if expected.is_some_and(|opened| ctx.store_identity() != opened) {
        return Err(MsError::ValidationFailed(
            "Stores changed while mining. Resume the saved build to publish against current stores.".into(),
        ));
    }
    TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?.recover()?;
    Ok(lock)
}

fn collision(id: &str, reason: &str) -> MsError {
    MsError::ValidationFailed(format!(
        "Cannot publish build as '{id}': {reason}. Start a new build with a different --name; existing skills are never replaced by newly mined sessions."
    ))
}

/// Exported build files must not bypass the archive's transaction writer. Resolve
/// the nearest existing ancestor so a new child of a symlink is covered as well.
fn ensure_external_output(ctx: &AppContext, path: &Path) -> Result<PathBuf> {
    let archive = ctx.git.root().canonicalize()?;
    let resolved = resolve_output(path)?;
    if resolved.starts_with(&archive) {
        return Err(MsError::ValidationFailed(format!(
            "Build output {} is inside the managed archive. Choose an external --output directory; the completed skill is registered automatically.",
            path.display()
        )));
    }
    Ok(resolved)
}

pub(in crate::cli::commands) fn resolve_output(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut ancestor = absolute.as_path();
    let mut suffix = Vec::new();
    let resolved = loop {
        match ancestor.canonicalize() {
            Ok(mut prefix) => {
                for name in suffix.iter().rev() {
                    prefix.push(name);
                }
                break prefix;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = ancestor.file_name().ok_or_else(|| {
                    MsError::ValidationFailed("Build output has no existing ancestor".into())
                })?;
                suffix.push(name.to_os_string());
                ancestor = ancestor.parent().ok_or_else(|| {
                    MsError::ValidationFailed("Build output has no parent directory".into())
                })?;
            }
            Err(error) => return Err(error.into()),
        }
    };
    Ok(resolved)
}
