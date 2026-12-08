//! Plan an upgrade from semantic releases recorded in the local archive.

use clap::Args;
use semver::Version;
use serde::Serialize;

use super::{artifact_key, package_path, read_spec, release_notes, version};
use crate::app::AppContext;
use crate::cli::output::{OutputFormat, emit_json_for_format};
use crate::error::{MsError, Result};
use crate::storage::GitArchive;

#[derive(Args, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionCheckArgs {
    /// Exact skill ID currently present in the archive
    pub skill: String,
    /// Archived semantic version to compare from (default: archive HEAD; unversioned starts at 0.0.0)
    #[arg(long, value_name = "VERSION")]
    pub from: Option<String>,
    /// Archived target (default: highest local semantic version, including prereleases)
    #[arg(long, value_name = "VERSION")]
    pub to: Option<String>,
}

struct Release {
    version: Option<Version>,
    revision: String,
    message: String,
    breaking_changes: Vec<String>,
}

#[derive(Serialize)]
struct Step {
    from_version: String,
    to_version: String,
    revision: String,
    message: String,
    major_change: bool,
    breaking_changes: Vec<String>,
    requires_review: bool,
}

#[derive(Serialize)]
pub(in crate::cli::commands) struct CheckReport {
    status: &'static str,
    scope: &'static str,
    skill_id: String,
    archive_head: String,
    /// As declared in the current package, including unversioned legacy sources.
    current_version: Option<String>,
    from_version: String,
    to_version: String,
    target_revision: String,
    outcome: &'static str,
    explanation: &'static str,
    review_steps: usize,
    steps: Vec<Step>,
}

pub(super) fn run(ctx: &AppContext, args: &VersionCheckArgs) -> Result<()> {
    let report = check(&ctx.git, args)?;
    if !matches!(ctx.output_format, OutputFormat::Plain | OutputFormat::Human) {
        return emit_json_for_format(&report, ctx.output_format);
    }
    println!(
        "{}: {} -> {} (local archive)",
        report.skill_id, report.from_version, report.to_version
    );
    println!("{}", report.explanation);
    for step in &report.steps {
        let marker = if step.requires_review {
            " [review]"
        } else {
            ""
        };
        println!(
            "  {} -> {}{}  {}",
            step.from_version, step.to_version, marker, step.message
        );
        for change in &step.breaking_changes {
            println!("    Breaking change: {change}");
        }
    }
    Ok(())
}

fn semantic(raw: &str) -> std::result::Result<Version, semver::Error> {
    Version::parse(raw.strip_prefix('v').unwrap_or(raw))
}

fn archived_version(raw: Option<&str>) -> Option<Version> {
    match raw {
        None | Some("") => Some(Version::new(0, 0, 0)),
        Some(raw) => semantic(raw).ok(),
    }
}

fn selector(raw: &str, skill: &str, catalog: &[Release]) -> Result<Version> {
    let parsed = semantic(raw)
        .map_err(|e| MsError::ValidationFailed(format!("invalid semantic version '{raw}': {e}")))?;
    if !catalog
        .iter()
        .any(|release| release.version.as_ref() == Some(&parsed))
    {
        return Err(MsError::SkillNotFound(format!(
            "version '{raw}' is absent from the current archived history of exact skill ID '{skill}'"
        )));
    }
    Ok(parsed)
}

pub(in crate::cli::commands) fn check(
    archive: &GitArchive,
    args: &VersionCheckArgs,
) -> Result<CheckReport> {
    let path = package_path(archive, &args.skill)?;
    let spec_path = path.join("skill.spec.json");
    let repo = archive.repo();
    let mut commit = repo.head()?.peel_to_commit()?;
    let head = commit.id().to_string();
    let tree = commit.tree()?;
    let current = read_spec(repo, &tree, &path, &args.skill)?.ok_or_else(|| {
        MsError::SkillNotFound(format!(
            "exact skill ID '{}' is absent at archive HEAD",
            args.skill
        ))
    })?;
    let current_version = version(Some(&current));

    // Walk only this package's current lifetime. A deleted and recreated ID
    // has no demonstrated upgrade path from its previous incarnation.
    let mut catalog = Vec::new();
    loop {
        let tree = commit.tree()?;
        let current_key = artifact_key(&tree, &spec_path)?;
        let parent = if commit.parent_count() == 0 {
            None
        } else {
            Some(commit.parent(0)?)
        };
        let previous_key = match &parent {
            Some(parent) => artifact_key(&parent.tree()?, &spec_path)?,
            None => None,
        };
        if current_key != previous_key {
            let spec = read_spec(repo, &tree, &path, &args.skill)?;
            let (message, breaking_changes) = release_notes(&commit);
            catalog.push(Release {
                version: archived_version(version(spec.as_ref()).as_deref()),
                revision: commit.id().to_string(),
                message,
                breaking_changes,
            });
        }
        if previous_key.is_none() {
            break;
        }
        let Some(parent) = parent else { break };
        commit = parent;
    }
    catalog.reverse();
    // A same-label content edit is not a new release and does not replace
    // the release commit's immutable notes.
    catalog.dedup_by(|later, earlier| later.version == earlier.version);
    let from = match &args.from {
        Some(raw) => selector(raw, &args.skill, &catalog)?,
        None => archived_version(current_version.as_deref()).ok_or_else(|| {
            MsError::ValidationFailed(format!(
                "current archived version {:?} is not semantic; choose an archived --from VERSION",
                current_version.as_deref().unwrap_or_default()
            ))
        })?,
    };
    let target = match &args.to {
        Some(raw) => selector(raw, &args.skill, &catalog)?,
        None => catalog
            .iter()
            .filter_map(|r| r.version.as_ref())
            .fold(&from, |best, v| {
                if v.cmp_precedence(best).is_gt() {
                    v
                } else {
                    best
                }
            })
            .clone(),
    };
    if target.cmp_precedence(&from).is_lt() {
        return Err(MsError::ValidationFailed(format!(
            "target {target} precedes baseline {from}; version check plans upgrades"
        )));
    }
    let target_pos = catalog
        .iter()
        .position(|r| r.version.as_ref() == Some(&target))
        .ok_or_else(|| {
            MsError::SkillNotFound(format!("no archived release of {} at {target}", args.skill))
        })?;
    let mut report = CheckReport {
        status: "ok",
        scope: "local_archive",
        skill_id: args.skill.clone(),
        archive_head: head,
        current_version,
        from_version: from.to_string(),
        to_version: target.to_string(),
        target_revision: catalog[target_pos].revision.clone(),
        outcome: "at_target",
        explanation: "The comparison baseline is already at the target version.",
        review_steps: 0,
        steps: Vec::new(),
    };
    if from == target {
        return Ok(report);
    }
    if from.cmp_precedence(&target).is_eq() {
        report.outcome = "same_precedence";
        report.explanation = "The two archived versions differ only in build metadata.";
        return Ok(report);
    }

    // Use the original introduction of the target. Sorting version numbers or
    // treating a later restore as a release would invent ancestry and lose notes.
    if let Some(steps) = upgrade_steps(&catalog[..=target_pos], &from) {
        report.outcome = "upgrade_available";
        report.explanation = "The local archive records these releases in order.";
        report.review_steps = steps.iter().filter(|step| step.requires_review).count();
        report.steps = steps;
    } else {
        report.outcome = "no_upgrade_path";
        report.explanation = "There is no uninterrupted increasing release sequence from the baseline to this target's original publication.";
    }
    Ok(report)
}

fn upgrade_steps(catalog: &[Release], from: &Version) -> Option<Vec<Step>> {
    let baseline = catalog
        .iter()
        .rposition(|entry| entry.version.as_ref() == Some(from))?;
    let mut steps = Vec::new();
    for pair in catalog[baseline..].windows(2) {
        let previous = pair[0].version.as_ref()?;
        let release = &pair[1];
        let next = release.version.as_ref()?;
        if !next.cmp_precedence(previous).is_gt() {
            return None;
        }
        let major_change = next.major > previous.major;
        steps.push(Step {
            from_version: previous.to_string(),
            to_version: next.to_string(),
            revision: release.revision.clone(),
            message: release.message.clone(),
            major_change,
            breaking_changes: release.breaking_changes.clone(),
            requires_review: major_change || !release.breaking_changes.is_empty(),
        });
    }
    Some(steps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::path::Path;

    // A real first-parent Git history allows imported, edited, deleted and
    // restored versions that the strictly increasing bump command cannot create.
    fn commit(archive: &GitArchive, raw: Option<&str>, message: &str) -> String {
        let path = Path::new("skills/by-id/demo/skill.spec.json");
        let full = archive.root().join(path);
        let repo = archive.repo();
        let mut index = repo.index().unwrap();
        if let Some(raw) = raw {
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            let spec = json!({"metadata": {"id": "demo", "version": raw, "description": message}});
            fs::write(full, spec.to_string()).unwrap();
            index.add_path(path).unwrap();
        } else {
            fs::remove_file(full).unwrap();
            index.remove_path(path).unwrap();
        }
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let parent = repo.head().ok().map(|head| head.peel_to_commit().unwrap());
        let parents: Vec<_> = parent.iter().collect();
        let signature = git2::Signature::now("tester", "tester@example.org").unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            message,
            &tree,
            &parents,
        )
        .unwrap()
        .to_string()
    }

    fn args(from: Option<&str>, to: Option<&str>) -> VersionCheckArgs {
        VersionCheckArgs {
            skill: "demo".into(),
            from: from.map(String::from),
            to: to.map(String::from),
        }
    }

    #[test]
    fn original_notes_survive_same_label_edits_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        commit(&archive, Some(""), "Imported unversioned package");
        let minor = commit(
            &archive,
            Some("0.1.0"),
            "New fallback\n\nBreaking change: Rename x",
        );
        commit(&archive, Some("0.1.0"), "Edit examples");
        let major = commit(&archive, Some("1.0.0-rc.1"), "First release candidate");
        commit(&archive, Some(""), "Restore the initial package");
        let plan = check(&archive, &args(None, None)).unwrap();
        assert_eq!(plan.outcome, "upgrade_available");
        assert_eq!(plan.from_version, "0.0.0");
        assert_eq!(plan.to_version, "1.0.0-rc.1");
        assert_eq!(plan.target_revision, major);
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].message, "New fallback");
        assert_eq!(plan.steps[0].breaking_changes, ["Rename x"]);
        assert_eq!(plan.steps[0].revision, minor);
        assert_eq!(plan.review_steps, 2);
    }

    #[test]
    fn rejects_unrecorded_paths_across_rollbacks_invalid_labels_and_recreation() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        for label in ["1.0.0", "1.2.0", "1.1.0", "2.0.0"] {
            commit(&archive, Some(label), label);
        }
        assert_eq!(
            check(&archive, &args(Some("1.0.0"), None)).unwrap().outcome,
            "no_upgrade_path"
        );
        assert_eq!(
            check(&archive, &args(Some("1.1.0"), None))
                .unwrap()
                .steps
                .len(),
            1
        );
        commit(&archive, Some("legacy-label"), "Legacy import");
        assert!(check(&archive, &args(None, None)).is_err());
        commit(&archive, Some("2.1.0"), "Recover semantic labels");
        assert_eq!(
            check(&archive, &args(Some("2.0.0"), None)).unwrap().outcome,
            "no_upgrade_path"
        );
        commit(&archive, None, "Delete demo");
        commit(&archive, Some("0.1.0+one"), "Recreate demo");
        assert!(check(&archive, &args(Some("2.0.0"), None)).is_err());
        commit(&archive, Some("0.1.0+two"), "Replace build");
        let builds = check(&archive, &args(Some("0.1.0+one"), Some("0.1.0+two"))).unwrap();
        assert_eq!(builds.outcome, "same_precedence");
        assert!(builds.steps.is_empty());
    }
}
