//! Inspect immutable skill package revisions in the managed Git archive.
//!
//! A package revision includes its canonical spec, provenance, and captured
//! companions. Generated Markdown and usage logs are not version identities.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use git2::{Commit, ErrorCode, Oid, Repository, Tree};
use serde::Serialize;
use serde_json::{Value, json};

use crate::app::AppContext;
use crate::cli::output::{OutputFormat, emit_json_for_format};
use crate::core::assets::{AssetSnapshot, MAX_ASSET_SNAPSHOT_BYTES};
use crate::error::{MsError, Result};
use crate::storage::GitArchive;

const ARTIFACTS: [&str; 3] = ["skill.spec.json", "evidence.json", "assets.json"];

#[derive(Args, Debug)]
pub struct VersionArgs {
    #[command(subcommand)]
    pub command: VersionCommand,
}

#[derive(Subcommand, Debug)]
pub enum VersionCommand {
    /// List package changes along the archive's first-parent history
    History(VersionHistoryArgs),
    /// Compare canonical content, provenance, and companions at two revisions
    Diff(VersionDiffArgs),
}

#[derive(Args, Debug)]
pub struct VersionHistoryArgs {
    /// Exact archived skill ID (including a deleted or deprecated ID)
    pub skill: String,

    /// Maximum package revisions to show
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=1000))]
    pub limit: u32,
}

#[derive(Args, Debug)]
pub struct VersionDiffArgs {
    /// Exact archived skill ID; aliases are not followed
    pub skill: String,

    /// Archive Git revision, such as a revision from `ms version history`
    pub from: String,

    /// Archive Git revision to compare against (defaults to HEAD)
    #[arg(default_value = "HEAD")]
    pub to: String,
}

#[derive(Debug, Serialize)]
struct HistoryReport {
    status: &'static str,
    skill_id: String,
    head: String,
    order: &'static str,
    entries: Vec<HistoryEntry>,
}

#[derive(Debug, Serialize)]
struct HistoryEntry {
    revision: String,
    version: Option<String>,
    timestamp: String,
    message: String,
    present: bool,
    current: bool,
    changed_artifacts: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
struct DiffReport {
    status: &'static str,
    skill_id: String,
    from_revision: String,
    to_revision: String,
    from_version: Option<String>,
    to_version: Option<String>,
    from_present: bool,
    to_present: bool,
    same: bool,
    changes: Vec<PackageChange>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ChangeKind {
    Added,
    Removed,
    Modified,
}

#[derive(Debug, Serialize)]
struct PackageChange {
    /// JSON Pointer within the package view: spec, evidence, or companions.
    path: String,
    kind: ChangeKind,
    before: Option<Value>,
    after: Option<Value>,
}

pub fn run(ctx: &AppContext, args: &VersionArgs) -> Result<()> {
    match &args.command {
        VersionCommand::History(args) => {
            let report = history(&ctx.git, &args.skill, args.limit)?;
            if !matches!(ctx.output_format, OutputFormat::Human | OutputFormat::Plain) {
                return emit_json_for_format(&report, ctx.output_format);
            }
            println!("Archive history for {} (first parent):", report.skill_id);
            for entry in &report.entries {
                let version = entry.version.as_deref().unwrap_or("unknown version");
                let state = if entry.present { version } else { "deleted" };
                let current = if entry.current { " [current]" } else { "" };
                println!(
                    "{}  {}  {}{}",
                    entry.revision, entry.timestamp, state, current
                );
                println!("  {}", entry.message);
                println!("  Changed: {}", entry.changed_artifacts.join(", "));
            }
            Ok(())
        }
        VersionCommand::Diff(args) => {
            let report = diff(&ctx.git, &args.skill, &args.from, &args.to)?;
            if !matches!(ctx.output_format, OutputFormat::Human | OutputFormat::Plain) {
                return emit_json_for_format(&report, ctx.output_format);
            }
            println!(
                "{}: {} -> {}",
                report.skill_id, report.from_revision, report.to_revision
            );
            if report.same {
                println!("No package differences.");
            }
            for change in &report.changes {
                let path = if change.path.is_empty() {
                    "<package>"
                } else {
                    &change.path
                };
                println!("{:?} {path}", change.kind);
                if let Some(before) = &change.before {
                    println!("  - {before}");
                }
                if let Some(after) = &change.after {
                    println!("  + {after}");
                }
            }
            Ok(())
        }
    }
}

fn package_path(archive: &GitArchive, skill_id: &str) -> Result<PathBuf> {
    let path = archive.skill_path(skill_id).ok_or_else(|| {
        MsError::ValidationFailed("version commands require a valid exact skill ID".into())
    })?;
    path.strip_prefix(archive.root())
        .map(Path::to_path_buf)
        .map_err(|err| MsError::ValidationFailed(format!("invalid archive path: {err}")))
}

fn artifact_key(tree: &Tree<'_>, path: &Path) -> Result<Option<(Oid, i32)>> {
    match tree.get_path(path) {
        Ok(entry) => {
            if !matches!(entry.filemode(), 0o100_644 | 0o100_755) {
                return Err(MsError::ValidationFailed(format!(
                    "archived artifact {} is not a regular file",
                    path.display()
                )));
            }
            Ok(Some((entry.id(), entry.filemode())))
        }
        Err(err) if err.code() == ErrorCode::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn read_json(repo: &Repository, tree: &Tree<'_>, path: &Path) -> Result<Option<Value>> {
    let Some((oid, _)) = artifact_key(tree, path)? else {
        return Ok(None);
    };
    let blob = repo.find_blob(oid)?;
    // Historical objects are untrusted too; bound them before JSON allocation.
    if blob.size() > MAX_ASSET_SNAPSHOT_BYTES {
        return Err(MsError::ValidationFailed(format!(
            "archived artifact {} exceeds the size limit",
            path.display()
        )));
    }
    serde_json::from_slice(blob.content())
        .map(Some)
        .map_err(|err| {
            MsError::ValidationFailed(format!(
                "invalid archived artifact {}: {err}",
                path.display()
            ))
        })
}

fn read_spec(
    repo: &Repository,
    tree: &Tree<'_>,
    path: &Path,
    skill_id: &str,
) -> Result<Option<Value>> {
    let spec = read_json(repo, tree, &path.join(ARTIFACTS[0]))?;
    if let Some(spec) = &spec {
        if spec.pointer("/metadata/id").and_then(Value::as_str) != Some(skill_id) {
            return Err(MsError::ValidationFailed(format!(
                "archived spec identity does not match '{skill_id}'"
            )));
        }
    } else if ARTIFACTS[1..]
        .iter()
        .map(|name| artifact_key(tree, &path.join(name)))
        .collect::<Result<Vec<_>>>()?
        .iter()
        .any(Option::is_some)
    {
        return Err(MsError::ValidationFailed(format!(
            "archived package '{skill_id}' has artifacts but no canonical spec"
        )));
    }
    Ok(spec)
}

fn version(spec: Option<&Value>) -> Option<String> {
    spec.and_then(|value| value.pointer("/metadata/version"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn history(archive: &GitArchive, skill_id: &str, limit: u32) -> Result<HistoryReport> {
    let path = package_path(archive, skill_id)?;
    if !(1..=1000).contains(&limit) {
        return Err(MsError::ValidationFailed(
            "history limit must be between 1 and 1000".into(),
        ));
    }
    let repo = archive.repo();
    let mut commit = repo.head()?.peel_to_commit()?;
    let head = commit.id().to_string();
    let mut entries = Vec::new();
    loop {
        let tree = commit.tree()?;
        let parent = if commit.parent_count() == 0 {
            None
        } else {
            Some(commit.parent(0)?)
        };
        let parent_tree = parent.as_ref().map(Commit::tree).transpose()?;
        let mut changed_artifacts = Vec::new();
        for name in ARTIFACTS {
            let artifact_path = path.join(name);
            let current = artifact_key(&tree, &artifact_path)?;
            let previous = parent_tree
                .as_ref()
                .map(|tree| artifact_key(tree, &artifact_path))
                .transpose()?
                .flatten();
            if current != previous {
                changed_artifacts.push(name);
            }
        }
        if !changed_artifacts.is_empty() {
            let spec = read_spec(repo, &tree, &path, skill_id)?;
            let timestamp =
                chrono::DateTime::<chrono::Utc>::from_timestamp(commit.time().seconds(), 0)
                    .ok_or_else(|| MsError::ValidationFailed("invalid archive commit time".into()))?
                    .to_rfc3339();
            entries.push(HistoryEntry {
                revision: commit.id().to_string(),
                version: version(spec.as_ref()),
                timestamp,
                message: commit
                    .summary()
                    .ok()
                    .flatten()
                    .unwrap_or_default()
                    .to_string(),
                present: spec.is_some(),
                current: entries.is_empty(),
                changed_artifacts,
            });
        }
        if entries.len() >= limit as usize {
            break;
        }
        let Some(previous) = parent else {
            break;
        };
        commit = previous;
    }
    if entries.is_empty() {
        return Err(MsError::SkillNotFound(format!(
            "no archived history for exact skill ID '{skill_id}'"
        )));
    }
    Ok(HistoryReport {
        status: "ok",
        skill_id: skill_id.into(),
        head,
        order: "first_parent_newest_first",
        entries,
    })
}

/// Keep the historical JSON intact, including older schema versions and unknown
/// fields. Captured companion bytes are verified, then represented by metadata.
/// A null companion snapshot means unknown legacy contents, not an empty package.
fn package_view(
    repo: &Repository,
    commit: &Commit<'_>,
    path: &Path,
    skill_id: &str,
) -> Result<Value> {
    let tree = commit.tree()?;
    let Some(spec) = read_spec(repo, &tree, path, skill_id)? else {
        return Ok(Value::Null);
    };
    let evidence = read_json(repo, &tree, &path.join(ARTIFACTS[1]))?;
    let companions = match read_json(repo, &tree, &path.join(ARTIFACTS[2]))? {
        None => Value::Null,
        Some(value) => {
            let snapshot: AssetSnapshot = serde_json::from_value(value)?;
            snapshot.validate()?;
            let mut files = serde_json::Map::new();
            for mut file in snapshot.files {
                file.content = None;
                files.insert(
                    file.path.to_string_lossy().into_owned(),
                    serde_json::to_value(file)?,
                );
            }
            Value::Object(files)
        }
    };
    Ok(json!({ "spec": spec, "evidence": evidence, "companions": companions }))
}

fn resolve_revision<'repo>(repo: &'repo Repository, revision: &str) -> Result<Commit<'repo>> {
    repo.revparse_single(revision)
        .and_then(|object| object.peel_to_commit())
        .map_err(|err| {
            MsError::ValidationFailed(format!(
                "cannot resolve archive revision '{revision}': {err}; use a revision from ms version history"
            ))
        })
}

fn diff(archive: &GitArchive, skill_id: &str, from: &str, to: &str) -> Result<DiffReport> {
    let path = package_path(archive, skill_id)?;
    let repo = archive.repo();
    let from_commit = resolve_revision(repo, from)?;
    let to_commit = resolve_revision(repo, to)?;
    let before = package_view(repo, &from_commit, &path, skill_id)?;
    let after = package_view(repo, &to_commit, &path, skill_id)?;
    if before.is_null() && after.is_null() {
        return Err(MsError::SkillNotFound(format!(
            "exact skill ID '{skill_id}' is absent at both archive revisions"
        )));
    }
    let mut changes = Vec::new();
    compare_values(
        "",
        (!before.is_null()).then_some(&before),
        (!after.is_null()).then_some(&after),
        &mut changes,
    );
    Ok(DiffReport {
        status: "ok",
        skill_id: skill_id.into(),
        from_revision: from_commit.id().to_string(),
        to_revision: to_commit.id().to_string(),
        from_version: version(before.get("spec")),
        to_version: version(after.get("spec")),
        from_present: !before.is_null(),
        to_present: !after.is_null(),
        same: changes.is_empty(),
        changes,
    })
}

fn pointer_child(path: &str, key: &str) -> String {
    format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"))
}

fn compare_values(
    path: &str,
    before: Option<&Value>,
    after: Option<&Value>,
    changes: &mut Vec<PackageChange>,
) {
    if before == after {
        return;
    }
    match (before, after) {
        (Some(Value::Object(left)), Some(Value::Object(right))) => {
            let keys: BTreeSet<_> = left.keys().chain(right.keys()).collect();
            for key in keys {
                compare_values(
                    &pointer_child(path, key),
                    left.get(key),
                    right.get(key),
                    changes,
                );
            }
        }
        (Some(Value::Array(left)), Some(Value::Array(right))) => {
            for index in 0..left.len().max(right.len()) {
                compare_values(
                    &format!("{path}/{index}"),
                    left.get(index),
                    right.get(index),
                    changes,
                );
            }
        }
        _ => changes.push(PackageChange {
            path: path.to_string(),
            kind: match (before, after) {
                (None, _) => ChangeKind::Added,
                (_, None) => ChangeKind::Removed,
                _ => ChangeKind::Modified,
            },
            before: before.cloned(),
            after: after.cloned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::skill::{AssetEncoding, CompanionFile, CompanionKind};
    use crate::core::{BlockType, SkillBlock, SkillSection, SkillSpec};
    use sha2::{Digest, Sha256};

    fn spec() -> SkillSpec {
        let mut spec = SkillSpec::new("versioned", "Versioned skill");
        spec.metadata.version = "1.0.0".into();
        spec.sections.push(SkillSection {
            id: "rules".into(),
            title: "Rules".into(),
            blocks: vec![SkillBlock {
                id: "stable-rule".into(),
                block_type: BlockType::Rule,
                content: "Keep the original instruction.".into(),
            }],
        });
        spec
    }

    fn snapshot(content: &str, executable: bool) -> AssetSnapshot {
        AssetSnapshot {
            format_version: AssetSnapshot::FORMAT_VERSION,
            files: vec![CompanionFile {
                path: "scripts/run.sh".into(),
                kind: CompanionKind::Script,
                encoding: AssetEncoding::Utf8,
                size_bytes: content.len() as u64,
                sha256: hex::encode(Sha256::digest(content.as_bytes())),
                executable,
                content: Some(content.into()),
            }],
        }
    }

    fn commit_fixture_artifact(archive: &GitArchive, name: &str) -> String {
        let repo = archive.repo();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        let mut index = repo.index().unwrap();
        index
            .add_path(&Path::new("skills/by-id/versioned").join(name))
            .unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let signature = git2::Signature::now("version-test", "version@example.test").unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "Publish malformed fixture",
            &tree,
            &[&parent],
        )
        .unwrap()
        .to_string()
    }

    #[test]
    fn history_filters_unrelated_and_identical_publications() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let mut skill = spec();
        let first = archive.write_skill(&skill).unwrap();
        archive
            .write_skill(&SkillSpec::new("other", "Other"))
            .unwrap();
        skill.metadata.version = "2.0.0".into();
        skill.sections[0].blocks[0].content = "Use the new instruction.".into();
        let second = archive.write_skill(&skill).unwrap();
        let unchanged = archive.write_skill(&skill).unwrap();

        let report = history(&archive, "versioned", 20).unwrap();
        assert_eq!(report.head, unchanged.oid);
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].revision, second.oid);
        assert_eq!(report.entries[0].version.as_deref(), Some("2.0.0"));
        assert!(report.entries[0].current);
        assert_eq!(report.entries[1].revision, first.oid);
        assert!(!report.entries[1].current);
        assert_eq!(history(&archive, "versioned", 1).unwrap().entries.len(), 1);
        assert_eq!(
            archive.repo().head().unwrap().target().unwrap().to_string(),
            unchanged.oid
        );
    }

    #[test]
    fn diff_preserves_canonical_identity_and_companion_changes() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let mut skill = spec();
        let old_assets = snapshot("echo original-secret-payload\n", true);
        let first = archive
            .write_skill_packages(&[(&skill, None, Some(&old_assets))])
            .unwrap();
        skill.metadata.version = "1.1.0".into();
        skill.sections[0].blocks[0].id = "replacement-rule".into();
        skill.sections[0].blocks[0].block_type = BlockType::Command;
        let new_assets = snapshot("echo updated-secret-payload\n", false);
        let second = archive
            .write_skill_packages(&[(&skill, None, Some(&new_assets))])
            .unwrap();

        let report = diff(&archive, "versioned", &first.oid, &second.oid).unwrap();
        assert!(!report.same);
        assert_eq!(report.from_version.as_deref(), Some("1.0.0"));
        assert_eq!(report.to_version.as_deref(), Some("1.1.0"));
        for path in [
            "/spec/metadata/version",
            "/spec/sections/0/blocks/0/id",
            "/spec/sections/0/blocks/0/block_type",
            "/companions/scripts~1run.sh/sha256",
            "/companions/scripts~1run.sh/executable",
        ] {
            assert!(
                report.changes.iter().any(|change| change.path == path),
                "{path}"
            );
        }
        let output = serde_json::to_string(&report).unwrap();
        assert!(!output.contains("secret-payload"));
        assert!(
            diff(&archive, "versioned", &second.oid, "HEAD")
                .unwrap()
                .same
        );
    }

    #[test]
    fn companion_only_change_is_a_revision_and_empty_diff_retires_file() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let skill = spec();
        let assets = snapshot("echo companion\n", true);
        let first = archive
            .write_skill_packages(&[(&skill, None, Some(&assets))])
            .unwrap();
        let empty = AssetSnapshot::default();
        let second = archive
            .write_skill_packages(&[(&skill, None, Some(&empty))])
            .unwrap();
        let report = history(&archive, "versioned", 20).unwrap();
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].changed_artifacts, ["assets.json"]);
        let differences = diff(&archive, "versioned", &first.oid, &second.oid).unwrap();
        assert_eq!(differences.changes.len(), 1);
        assert_eq!(differences.changes[0].path, "/companions/scripts~1run.sh");
        assert_eq!(differences.changes[0].kind, ChangeKind::Removed);
    }

    #[test]
    fn provenance_only_change_is_visible_without_a_spec_change() {
        use crate::core::{EvidenceCoverage, EvidenceLevel, EvidenceRef, SkillEvidenceIndex};

        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let skill = spec();
        let first = archive.write_skill(&skill).unwrap();
        let evidence = SkillEvidenceIndex {
            rules: std::collections::BTreeMap::from([(
                "stable-rule".into(),
                vec![EvidenceRef {
                    session_id: "source-session".into(),
                    message_range: (12, 15),
                    snippet_hash: "snippet-hash".into(),
                    excerpt: None,
                    level: EvidenceLevel::Pointer,
                    confidence: 0.9,
                }],
            )]),
            coverage: EvidenceCoverage {
                total_rules: 1,
                rules_with_evidence: 1,
                avg_confidence: 0.9,
            },
        };
        archive
            .write_skills_batch_with_evidence(&[(&skill, Some(&evidence))])
            .unwrap();
        let report = history(&archive, "versioned", 20).unwrap();
        assert_eq!(report.entries[0].changed_artifacts, ["evidence.json"]);
        let differences = diff(&archive, "versioned", &first.oid, "HEAD").unwrap();
        assert!(
            differences
                .changes
                .iter()
                .all(|change| change.path.starts_with("/evidence/"))
        );
        let added = differences
            .changes
            .iter()
            .find(|change| change.path == "/evidence/rules/stable-rule")
            .unwrap();
        assert_eq!(added.kind, ChangeKind::Added);
        assert_eq!(
            added.after.as_ref().unwrap()[0]["session_id"],
            "source-session"
        );
    }

    #[test]
    fn deleted_skill_history_and_diff_remain_available() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let first = archive.write_skill(&spec()).unwrap();
        let deletion = archive.delete_skill("versioned").unwrap();
        let report = history(&archive, "versioned", 20).unwrap();
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].revision, deletion.oid);
        assert!(!report.entries[0].present);
        let differences = diff(&archive, "versioned", &first.oid, "HEAD").unwrap();
        assert!(differences.from_present);
        assert!(!differences.to_present);
        assert!(!differences.same);
        assert_eq!(differences.changes[0].kind, ChangeKind::Removed);
    }

    #[test]
    fn historical_read_ignores_dirty_archive_and_rejects_bad_references() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let first = archive.write_skill(&spec()).unwrap();
        let path = archive
            .skill_path("versioned")
            .unwrap()
            .join("skill.spec.json");
        std::fs::write(path, "not the committed package").unwrap();
        assert!(
            diff(&archive, "versioned", &first.oid, "HEAD")
                .unwrap()
                .same
        );
        assert_eq!(history(&archive, "versioned", 20).unwrap().entries.len(), 1);
        assert!(diff(&archive, "versioned", "does-not-exist", "HEAD").is_err());
        assert!(diff(&archive, "versioned", "HEAD^{tree}", "HEAD").is_err());
        assert!(diff(&archive, "absent", "HEAD", "HEAD").is_err());
        assert!(history(&archive, "../versioned", 20).is_err());
        assert!(history(&archive, "versioned", 0).is_err());
    }

    #[test]
    fn legacy_unknown_companions_are_distinct_from_captured_empty_package() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let skill = spec();
        let first = archive.write_skill(&skill).unwrap();
        let empty = AssetSnapshot::default();
        archive
            .write_skill_packages(&[(&skill, None, Some(&empty))])
            .unwrap();
        let report = diff(&archive, "versioned", &first.oid, "HEAD").unwrap();
        let change = report
            .changes
            .iter()
            .find(|change| change.path == "/companions")
            .unwrap();
        assert_eq!(change.before, Some(Value::Null));
        assert_eq!(change.after, Some(json!({})));
    }

    #[test]
    fn corrupt_historical_specs_and_companion_hashes_are_rejected() {
        for bytes in [
            "not valid json",
            r#"{"metadata":{"id":"another-skill","version":"1.0.0"}}"#,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let archive = GitArchive::open(dir.path()).unwrap();
            let first = archive.write_skill(&spec()).unwrap();
            let source = archive
                .skill_path("versioned")
                .unwrap()
                .join("skill.spec.json");
            std::fs::write(source, bytes).unwrap();
            commit_fixture_artifact(&archive, "skill.spec.json");
            assert!(history(&archive, "versioned", 20).is_err());
            assert!(diff(&archive, "versioned", &first.oid, "HEAD").is_err());
        }

        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let skill = spec();
        let mut assets = snapshot("echo verified\n", true);
        let first = archive
            .write_skill_packages(&[(&skill, None, Some(&assets))])
            .unwrap();
        assets.files[0].sha256 = "0".repeat(64);
        std::fs::write(
            archive.skill_path("versioned").unwrap().join("assets.json"),
            serde_json::to_vec(&assets).unwrap(),
        )
        .unwrap();
        commit_fixture_artifact(&archive, "assets.json");
        let error = diff(&archive, "versioned", &first.oid, "HEAD").unwrap_err();
        assert!(error.to_string().contains("SHA-256"));
    }

    #[cfg(unix)]
    #[test]
    fn a_committed_symlink_cannot_supply_a_canonical_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let archive = GitArchive::open(dir.path()).unwrap();
        let first = archive.write_skill(&spec()).unwrap();
        let package = archive.skill_path("versioned").unwrap();
        std::fs::rename(
            package.join("skill.spec.json"),
            package.join("original.spec.json"),
        )
        .unwrap();
        std::os::unix::fs::symlink("original.spec.json", package.join("skill.spec.json")).unwrap();
        commit_fixture_artifact(&archive, "skill.spec.json");
        assert!(history(&archive, "versioned", 20).is_err());
        let error = diff(&archive, "versioned", &first.oid, "HEAD").unwrap_err();
        assert!(error.to_string().contains("not a regular file"));
    }
}
