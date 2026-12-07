//! Publish a semantic version of an indexed skill through its authoring source.

use clap::{ArgGroup, Args};
use semver::Version;
use serde_json::json;

use crate::app::AppContext;
use crate::cli::commands::edit;
use crate::cli::output::{OutputFormat, emit_json_for_format};
use crate::error::{MsError, Result};
use crate::storage::{GlobalLock, TxManager};

#[derive(Args, Debug)]
#[command(group(ArgGroup::new("increment").required(true).args(["major", "minor", "patch", "to"])))]
pub struct VersionBumpArgs {
    /// Exact indexed skill ID
    pub skill: String,
    /// Increment the major version and reset minor and patch
    #[arg(long)]
    pub major: bool,
    /// Increment the minor version and reset patch
    #[arg(long)]
    pub minor: bool,
    /// Increment the patch version
    #[arg(long)]
    pub patch: bool,
    /// Publish this exact newer semantic version, including a prerelease
    #[arg(long, value_name = "VERSION")]
    pub to: Option<String>,
    /// Require this currently published version (use when retrying an automated bump)
    #[arg(long, value_name = "VERSION")]
    pub from: Option<String>,
    /// Release summary to record in version history
    #[arg(long)]
    pub message: Option<String>,
    /// Breaking change to record in version history (repeatable)
    #[arg(long, value_name = "CHANGE")]
    pub breaking: Vec<String>,
    /// Show the release without writing source files or publishing a revision
    #[arg(long)]
    pub dry_run: bool,
}

fn parse_version(raw: &str) -> Result<Version> {
    Version::parse(raw.strip_prefix('v').unwrap_or(raw)).map_err(|error| {
        MsError::ValidationFailed(format!("invalid semantic version '{raw}': {error}"))
    })
}

fn package_version(raw: &str) -> Result<Version> {
    if raw.is_empty() {
        Ok(Version::new(0, 0, 0))
    } else {
        parse_version(raw)
    }
}

fn next_version(args: &VersionBumpArgs, current: &Version) -> Result<Version> {
    if let Some(from) = &args.from
        && parse_version(from)? != *current
    {
        return Err(MsError::ValidationFailed(format!(
            "expected version {from}, but '{}' is at {current}",
            args.skill
        )));
    }
    let increment = |n: u64| {
        n.checked_add(1).ok_or_else(|| {
            MsError::ValidationFailed(format!("version component overflow at {current}"))
        })
    };
    let next = if let Some(target) = &args.to {
        parse_version(target)?
    } else if args.major {
        Version::new(increment(current.major)?, 0, 0)
    } else if args.minor {
        Version::new(current.major, increment(current.minor)?, 0)
    } else {
        Version::new(current.major, current.minor, increment(current.patch)?)
    };
    if !next.cmp_precedence(current).is_gt() {
        return Err(MsError::ValidationFailed(format!(
            "release version {next} must be newer than {current}"
        )));
    }
    Ok(next)
}

fn release_message(args: &VersionBumpArgs, version: &Version) -> Result<String> {
    let mut message = format!("Release {} {version}", args.skill);
    for line in args.message.iter().chain(&args.breaking) {
        if line.trim().is_empty() || line.chars().any(char::is_control) {
            return Err(MsError::ValidationFailed(
                "release summaries and breaking changes must each be a single nonempty line".into(),
            ));
        }
    }
    if let Some(summary) = &args.message {
        message.push_str(": ");
        message.push_str(summary.trim());
    }
    if !args.breaking.is_empty() {
        message.push('\n');
        for change in &args.breaking {
            message.push_str("\nBreaking change: ");
            message.push_str(change.trim());
        }
    }
    Ok(message)
}

pub(super) fn run(ctx: &AppContext, args: &VersionBumpArgs) -> Result<()> {
    let path = super::package_path(&ctx.git, &args.skill)?;
    let _lock = if args.dry_run {
        None
    } else {
        ctx.require_writable_search()?;
        let lock = GlobalLock::acquire(&ctx.ms_root)?;
        TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?.recover()?;
        Some(lock)
    };
    let stored = ctx
        .db
        .get_skill(&args.skill)?
        .ok_or_else(|| MsError::SkillNotFound(args.skill.clone()))?;
    let committed = ctx
        .git
        .read_committed_skill(&args.skill)?
        .ok_or_else(|| MsError::SkillNotFound(args.skill.clone()))?;
    if stored.is_deprecated || committed.metadata.id != args.skill {
        return Err(MsError::ValidationFailed(format!(
            "cannot release inactive or mismatched package '{}'",
            args.skill
        )));
    }
    ctx.git.require_clean_skill_package(&args.skill)?;
    let current = package_version(&committed.metadata.version)?;
    let next = next_version(args, &current)?;
    let label = next.to_string();
    let message = release_message(args, &next)?;
    match super::resolve_revision(ctx.git.repo(), &path, &args.skill, &label) {
        Ok(_) => {
            return Err(MsError::ValidationFailed(format!(
                "'{}' already published version {next}; choose a newer unused version",
                args.skill
            )));
        }
        Err(MsError::SkillNotFound(_)) => {}
        Err(error) => return Err(error),
    }

    let source_path = edit::indexed_authoring_path(ctx, &args.skill)?;
    let snapshot = if args.dry_run {
        None
    } else {
        crate::storage::release_source::Snapshot::capture(
            &ctx.db,
            &ctx.git,
            &args.skill,
            &source_path,
        )?
    };
    let contents = std::fs::read_to_string(&source_path)?;
    let (source, evidence) = edit::read_authoring_source(&source_path, &contents)?;
    if source.metadata.id != args.skill {
        return Err(MsError::ValidationFailed(format!(
            "source {} now identifies '{}'; re-index before releasing '{}'",
            source_path.display(),
            source.metadata.id,
            args.skill
        )));
    }
    // The source group may have been durably written just before a previous
    // attempt failed to commit the archive. Resume the same target in that case.
    let source_version = package_version(&source.metadata.version)?;
    if source_version != current && source_version != next {
        return Err(MsError::ValidationFailed(format!(
            "source is at {source_version} and archive is at {current}; reconcile before releasing {next}"
        )));
    }
    let revision = if args.dry_run {
        None
    } else {
        let mut updated = source.clone();
        updated.metadata.version.clone_from(&label);
        edit::publish_skill_change(
            ctx,
            &source_path,
            &source,
            &updated,
            evidence,
            Some(edit::Release {
                message: &message,
                source: snapshot.as_ref(),
            }),
        )?;
        Some(ctx.git.repo().head()?.peel_to_commit()?.id().to_string())
    };
    if matches!(ctx.output_format, OutputFormat::Human | OutputFormat::Plain) {
        println!(
            "{} {}: {current} -> {next}",
            if args.dry_run {
                "Would release"
            } else {
                "Released"
            },
            args.skill
        );
        println!("{message}");
        if let Some(oid) = revision {
            println!("Archive revision: {oid}");
        }
        return Ok(());
    }
    emit_json_for_format(
        &json!({
            "status": "ok", "skill_id": args.skill, "from_version": current.to_string(),
            "to_version": label, "source": source_path, "published": !args.dry_run,
            "revision": revision, "message": args.message, "breaking_changes": args.breaking
        }),
        ctx.output_format,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        bump: VersionBumpArgs,
    }

    #[test]
    fn semantic_increments_reset_lower_components_and_precheck_publication() {
        let base = parse_version("v1.2.9-beta.3+host").unwrap();
        for (flag, expected) in [
            ("--major", "2.0.0"),
            ("--minor", "1.3.0"),
            ("--patch", "1.2.10"),
        ] {
            let args = Cli::try_parse_from(["ms", "id", flag]).unwrap().bump;
            assert_eq!(next_version(&args, &base).unwrap().to_string(), expected);
        }
        let exact = Cli::try_parse_from(["ms", "id", "--to", "1.2.9"])
            .unwrap()
            .bump;
        assert_eq!(next_version(&exact, &base).unwrap().to_string(), "1.2.9");
        assert!(next_version(&exact, &parse_version("1.2.9+previous").unwrap()).is_err());
        let stale = Cli::try_parse_from(["ms", "id", "--major", "--from", "1.2.9"])
            .unwrap()
            .bump;
        assert!(next_version(&stale, &base).is_err());
        let args = Cli::try_parse_from(["ms", "id", "--major"]).unwrap().bump;
        assert!(next_version(&args, &Version::new(u64::MAX, 2, 9)).is_err());
        assert_eq!(package_version("").unwrap(), Version::new(0, 0, 0));
        assert!(Cli::try_parse_from(["ms", "id"]).is_err());
        assert!(Cli::try_parse_from(["ms", "id", "--major", "--patch"]).is_err());
    }

    #[test]
    fn release_notes_survive_as_separate_archive_history_lines() {
        let args = Cli::try_parse_from([
            "ms",
            "id",
            "--minor",
            "--message",
            "New examples",
            "--breaking",
            "Old alias removed",
            "--breaking",
            "New setup",
        ])
        .unwrap()
        .bump;
        assert_eq!(
            release_message(&args, &Version::new(1, 1, 0)).unwrap(),
            "Release id 1.1.0: New examples\n\nBreaking change: Old alias removed\nBreaking change: New setup"
        );
        let bad = Cli::try_parse_from([
            "ms",
            "id",
            "--patch",
            "--message",
            "ok\nBreaking change: forged",
        ])
        .unwrap()
        .bump;
        assert!(release_message(&bad, &Version::new(0, 0, 1)).is_err());
    }
}
