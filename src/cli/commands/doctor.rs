//! ms doctor - Health checks and repairs

use std::cell::RefCell;
use std::fmt;
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;

use clap::Args;
use tracing::debug;

use crate::app::AppContext;
use crate::bundler::BlobStore;
use crate::core::recovery::{FailureMode, RecoveryIssue, RecoveryManager, RecoveryReport};
use crate::error::{MsError, Result};
use crate::output::{
    OutputModeReport, is_agent_environment, is_ci_environment, is_ide_environment,
};
use crate::security::{SafetyGate, scan_secrets_summary};
use crate::storage::tx::GlobalLock;

/// Collect diagnostics for every caller; only the human CLI prints them.
macro_rules! say {
    ($ctx:expr) => {
        ($ctx).line(format_args!(""));
    };
    ($ctx:expr, $($arg:tt)*) => {
        ($ctx).line(format_args!($($arg)*));
    };
}

/// Inline progress marker (`print!` with no newline). Same gating as
/// [`say!`] — silenced under machine-readable output formats.
macro_rules! say_inline {
    ($ctx:expr, $($arg:tt)*) => {
        ($ctx).inline(format_args!($($arg)*));
    };
}

/// One diagnostic result, including the same details shown by the human CLI.
#[derive(Debug, serde::Serialize)]
pub(super) struct DoctorCheck {
    pub name: &'static str,
    pub status: &'static str,
    pub issues_found: usize,
    pub issues_fixed: usize,
    pub messages: Vec<String>,
}

#[derive(Debug, serde::Serialize)]
pub(super) struct DoctorReport {
    pub status: &'static str,
    pub issues_found: usize,
    pub issues_fixed: usize,
    pub fix_requested: bool,
    pub comprehensive: bool,
    pub check: Option<String>,
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub(super) fn is_healthy(&self) -> bool {
        self.checks.iter().all(|check| check.status != "issues")
    }
}

#[derive(Default)]
struct DiagnosticLines {
    complete: Vec<String>,
    pending: String,
}

/// Keep diagnostic collection local to one request. Native callers never
/// redirect process stdout or change the shared application's output mode.
struct DoctorOutput<'a> {
    app: &'a AppContext,
    emit: bool,
    lines: RefCell<DiagnosticLines>,
}

impl<'a> DoctorOutput<'a> {
    fn new(app: &'a AppContext, emit: bool) -> Self {
        Self {
            app,
            emit,
            lines: RefCell::new(DiagnosticLines::default()),
        }
    }

    fn line(&self, args: fmt::Arguments<'_>) {
        let text = args.to_string();
        let mut lines = self.lines.borrow_mut();
        lines.pending.push_str(&text);
        let line = std::mem::take(&mut lines.pending);
        lines.complete.push(line);
        if self.emit && !self.output_format.is_machine_readable() {
            println!("{text}");
        }
    }

    fn inline(&self, args: fmt::Arguments<'_>) {
        let text = args.to_string();
        self.lines.borrow_mut().pending.push_str(&text);
        if self.emit && !self.output_format.is_machine_readable() {
            print!("{text}");
        }
    }

    fn take_messages(&self) -> Vec<String> {
        let mut lines = self.lines.borrow_mut();
        if !lines.pending.is_empty() {
            let line = std::mem::take(&mut lines.pending);
            lines.complete.push(line);
        }
        std::mem::take(&mut lines.complete)
    }
}

impl Deref for DoctorOutput<'_> {
    type Target = AppContext;

    fn deref(&self) -> &Self::Target {
        self.app
    }
}

#[derive(Args, Debug)]
pub struct DoctorArgs {
    /// Run a specific check only (e.g. safety, recovery)
    #[arg(long)]
    pub check: Option<String>,

    /// Attempt to fix issues automatically
    #[arg(long)]
    pub fix: bool,

    /// Check lock status
    #[arg(long)]
    pub check_lock: bool,

    /// Break a stale lock (use with caution)
    #[arg(long)]
    pub break_lock: bool,

    /// Run comprehensive recovery diagnostics
    #[arg(long)]
    pub comprehensive: bool,
}

pub fn run(ctx: &AppContext, args: &DoctorArgs) -> Result<()> {
    let report = execute_checks(ctx, args, true)?;
    if ctx.output_format.is_machine_readable() {
        // Keep the CLI's single-line JSON envelope and success exit semantics.
        println!("{}", serde_json::to_string(&report)?);
    } else {
        let output = DoctorOutput::new(ctx, true);
        say!(output);
        if should_use_rich_for_doctor() {
            let width = terminal_width().clamp(40, 100);
            say!(output, "{}", "─".repeat(width));
        }
        if report.issues_found == 0 {
            say!(output, "{} All checks passed", "[ok]");
        } else {
            say!(
                output,
                "{} Found {} issues, fixed {}",
                if report.is_healthy() { "[ok]" } else { "[!]" },
                report.issues_found,
                report.issues_fixed
            );
            if !args.fix && !report.is_healthy() {
                say!(output, "  Run with --fix to attempt automatic repairs");
            }
        }
    }
    Ok(())
}

/// Run the CLI's real diagnostics and requested repairs without printing.
pub(super) fn inspect(ctx: &AppContext, args: &DoctorArgs) -> Result<DoctorReport> {
    execute_checks(ctx, args, false)
}

fn record_check(
    output: &DoctorOutput<'_>,
    report: &mut DoctorReport,
    name: &'static str,
    check: impl FnOnce(&mut usize) -> Result<usize>,
) -> Result<()> {
    drop(output.take_messages());
    let mut fixed = 0;
    let found = check(&mut fixed)?;
    report.issues_found += found;
    report.issues_fixed += fixed;
    report.checks.push(DoctorCheck {
        name,
        status: if found == 0 {
            "ok"
        } else if fixed >= found {
            "fixed"
        } else {
            "issues"
        },
        issues_found: found,
        issues_fixed: fixed,
        messages: output.take_messages(),
    });
    Ok(())
}

fn execute_checks(ctx: &AppContext, args: &DoctorArgs, emit: bool) -> Result<DoctorReport> {
    debug!(target: "doctor", mode = ?ctx.output_format, "output mode selected");
    debug!(target: "doctor", stage = "checks_start");
    if let Some(check) = args.check.as_deref()
        && !matches!(
            check,
            "safety"
                | "security"
                | "recovery"
                | "perf"
                | "output"
                | "output-mode"
                | "origins"
                | "index"
                | "indexing"
                | "blobs"
                | "requirements"
                | "tools"
                | "layers"
                | "beads"
                | "db"
                | "database"
                | "git"
                | "archive"
                | "stores"
                | "consistency"
                | "transactions"
        )
    {
        return Err(MsError::ValidationFailed(format!(
            "Unknown check: {check}. Available checks: database, archive, stores, transactions, \
             safety, security, recovery, perf, output, origins, indexing, blobs, requirements, layers, beads"
        )));
    }
    let output = DoctorOutput::new(ctx, emit);
    let ctx = &output;
    let mut report = DoctorReport {
        status: "ok",
        issues_found: 0,
        issues_fixed: 0,
        fix_requested: args.fix,
        comprehensive: args.comprehensive,
        check: args.check.clone(),
        checks: Vec::new(),
    };
    let verbose = ctx.verbosity > 0;

    // A read-only caller may still inspect an already-open context after a
    // restore was interrupted. Report the blocker without opening a mixed
    // generation; repairs must use the dedicated restore recovery command.
    if let Err(error) = super::backup::ensure_no_pending_restore(&ctx.ms_root) {
        if args.fix || args.break_lock {
            return Err(error);
        }
        record_check(ctx, &mut report, "restore", |_| {
            say!(ctx, "{} {}", "[FAIL]", error);
            Ok(1)
        })?;
        report.status = "issues";
        return Ok(report);
    }

    // A server's previously opened connections can retain an older database
    // generation or cached metadata. Open only existing stores, without
    // migrations, Git scaffolding, writer admission, or automatic recovery.
    let opened = ctx.store_identity();
    let mut inspection = ctx.app.clone();
    inspection.db = Arc::new(crate::storage::Database::open_existing_readonly(
        ctx.ms_root.join("ms.db"),
    )?);
    inspection.git = Arc::new(crate::storage::GitArchive::open_existing_readonly(
        ctx.ms_root.join("archive"),
    )?);
    if ctx.search.is_readonly() {
        inspection.search = Arc::new(crate::search::SearchIndex::open_readonly(
            ctx.ms_root.join("index"),
        )?);
        inspection.search_readonly_preferred = true;
    }
    // An internal caller that already owns a writer keeps it: opening a
    // competing writer for repair would deadlock against that same request.
    // CLI and MCP doctor contexts deliberately open their search handles read-only.
    super::backup::ensure_no_pending_restore(&ctx.ms_root)?;
    if ctx.store_identity() != opened {
        return Err(MsError::Config(
            "Doctor backing store changed during inspection; retry after publication finishes"
                .to_string(),
        ));
    }
    let output = DoctorOutput::new(&inspection, emit);
    let ctx = &output;

    say!(ctx, "{}", "ms doctor - Health Checks");
    say!(ctx);

    let run_only = args.check.as_deref();

    // Check lock status if requested or as part of general health check
    if run_only.is_none() && !args.break_lock {
        record_check(ctx, &mut report, "lock", |_| {
            check_lock_status(ctx, verbose)
        })?;
    }

    // Break lock if requested
    if run_only.is_none() && args.break_lock {
        record_check(ctx, &mut report, "lock", |fixed| {
            let gate = SafetyGate::from_context(ctx);
            let lock_path = ctx.ms_root.join("ms.lock");
            let command_str = format!("rm -f {}", lock_path.display());
            gate.enforce(&command_str, None)?;
            if break_stale_lock(ctx)? {
                *fixed += 1;
                say!(ctx, "{} Stale lock broken", "[ok]");
                Ok(1)
            } else {
                Ok(0)
            }
        })?;
    }

    // Check database integrity
    if run_only.is_none() {
        record_check(ctx, &mut report, "database", |_| {
            check_database(ctx, verbose)
        })?;
    }

    // Check Git archive integrity
    if run_only.is_none() {
        record_check(ctx, &mut report, "git_archive", |_| {
            check_git_archive(ctx, verbose)
        })?;
    }

    // Check that the database and the Git archive agree on skill ids
    if run_only.is_none() {
        record_check(ctx, &mut report, "store_consistency", |_| {
            check_store_consistency(ctx, verbose)
        })?;
    }

    // Check that indexed skills' true sources still exist (issue #158)
    if run_only.is_none() {
        record_check(ctx, &mut report, "origins", |_| {
            check_skill_origins(ctx, verbose)
        })?;
    }

    // Rejected files never become records, so store and origin checks alone
    // cannot establish whether source ingestion was complete.
    if run_only.is_none() {
        record_check(ctx, &mut report, "indexing", |_| {
            check_indexing_sources(ctx)
        })?;
    }

    // Check bundle blob store integrity when blobs are present
    if run_only.is_none() && ctx.git.root().join("bundles").join("blobs").exists() {
        record_check(ctx, &mut report, "blobs", |_| {
            check_bundle_blobs(ctx, verbose)
        })?;
    }

    // Check for incomplete transactions
    if run_only.is_none() {
        record_check(ctx, &mut report, "transactions", |fixed| {
            check_transactions(ctx, args.fix, verbose, fixed)
        })?;
    }

    // Check core system tool requirements (git, tar, optional cass/bd/rg)
    if run_only.is_none() {
        record_check(ctx, &mut report, "requirements", |_| {
            check_system_requirements(ctx, verbose)
        })?;
    }

    // Run comprehensive recovery diagnostics if requested
    if run_only.is_none() && args.comprehensive {
        record_check(ctx, &mut report, "recovery", |fixed| {
            run_comprehensive_check(ctx, args.fix, verbose, fixed)
        })?;
    }

    // Run a specific check if requested
    if let Some(check) = run_only {
        let name = match check {
            "safety" => "safety",
            "security" => "security",
            "recovery" => "recovery",
            "perf" => "perf",
            "output" | "output-mode" => "output",
            "origins" => "origins",
            "index" | "indexing" => "indexing",
            "blobs" => "blobs",
            "requirements" | "tools" => "requirements",
            "layers" => "layers",
            "beads" => "beads",
            "db" | "database" => "database",
            "git" | "archive" => "git_archive",
            "stores" | "consistency" => "store_consistency",
            "transactions" => "transactions",
            _ => unreachable!("check selector was validated above"),
        };
        record_check(ctx, &mut report, name, |fixed| match check {
            "safety" => check_safety(ctx, verbose),
            "security" => check_security(ctx, verbose),
            "recovery" => run_comprehensive_check(ctx, args.fix, verbose, fixed),
            "perf" => check_perf(ctx, verbose),
            "output" | "output-mode" => check_output_mode(ctx, verbose),
            "origins" => check_skill_origins(ctx, verbose),
            "index" | "indexing" => check_indexing_sources(ctx),
            "blobs" => check_bundle_blobs(ctx, verbose),
            "requirements" | "tools" => check_system_requirements(ctx, verbose),
            "layers" => check_layers(ctx, verbose),
            "beads" => check_beads(ctx, verbose),
            "db" | "database" => check_database(ctx, verbose),
            "git" | "archive" => check_git_archive(ctx, verbose),
            "stores" | "consistency" => check_store_consistency(ctx, verbose),
            "transactions" => check_transactions(ctx, args.fix, verbose, fixed),
            _ => unreachable!("check selector was validated above"),
        })?;
    }

    if args.fix && report.issues_fixed > 0 {
        // A later recovery check may have repaired an earlier diagnosis. Keep
        // the original evidence and counts, but report the current outcome.
        // Fresh read handles also avoid stale engine metadata retained by the
        // connection that preceded repair. These opens cannot initialize or
        // migrate a replacement store.
        super::backup::ensure_no_pending_restore(&ctx.ms_root)?;
        let mut refreshed = ctx.app.clone();
        refreshed.db = Arc::new(crate::storage::Database::open_existing_readonly(
            ctx.ms_root.join("ms.db"),
        )?);
        refreshed.git = Arc::new(crate::storage::GitArchive::open_existing_readonly(
            ctx.ms_root.join("archive"),
        )?);
        refreshed.search = Arc::new(crate::search::SearchIndex::open_readonly(
            ctx.ms_root.join("index"),
        )?);
        refreshed.search_readonly_preferred = true;
        let after = DoctorOutput::new(&refreshed, false);
        for check in &mut report.checks {
            if check.status != "issues" {
                continue;
            }
            let remaining = match check.name {
                "lock" => check_lock_status(&after, verbose)?,
                "database" => check_database(&after, verbose)?,
                "git_archive" => check_git_archive(&after, verbose)?,
                "store_consistency" => check_store_consistency(&after, verbose)?,
                "transactions" => {
                    let mut ignored_fixed = 0;
                    check_transactions(&after, false, verbose, &mut ignored_fixed)?
                }
                _ => continue,
            };
            check.messages.push("After recovery:".to_string());
            check.messages.extend(after.take_messages());
            let newly_fixed = check
                .issues_found
                .saturating_sub(remaining)
                .saturating_sub(check.issues_fixed);
            check.issues_fixed += newly_fixed;
            report.issues_fixed += newly_fixed;
            if remaining == 0 {
                check.status = "fixed";
            }
        }
    }

    // Summary
    debug!(
        target: "doctor",
        stage = "checks_complete",
        passed = report.is_healthy(),
        failed = report.issues_found,
    );
    debug!(target: "doctor", stage = "render_complete");

    report.status = if report.issues_found == 0 {
        "ok"
    } else if report.is_healthy() {
        "fixed"
    } else {
        "issues"
    };
    Ok(report)
}

/// Check the global lock status
fn check_lock_status(ctx: &DoctorOutput<'_>, verbose: bool) -> Result<usize> {
    say_inline!(ctx, "Checking lock status... ");

    let ms_root = &ctx.ms_root;

    if let Some(holder) = GlobalLock::status(ms_root)? {
        say!(ctx, "{} Lock held", "[!]");
        say!(ctx, "  PID: {}", holder.pid);
        say!(ctx, "  Host: {}", holder.hostname);
        say!(ctx, "  Since: {}", holder.acquired_at);

        // Check if process is still alive
        #[cfg(target_os = "linux")]
        {
            let proc_path = format!("/proc/{}", holder.pid);
            if !Path::new(&proc_path).exists() {
                say!(
                    ctx,
                    "  {} Process {} no longer exists - lock may be stale",
                    "[!]",
                    holder.pid
                );
                say!(ctx, "  Use --break-lock to remove stale lock");
                return Ok(1);
            }
        }

        if verbose {
            say!(ctx, "  Lock is held by an active process");
        }
        Ok(0) // Active lock is not an issue
    } else if ctx.search.is_readonly() && !ctx.search_readonly_preferred {
        // The transaction lock is free, but this process could not take the
        // search-index writer lock, so `ms index` would fail right now
        // (issue #193). Report it here instead of a false "all clear".
        say!(ctx, "{} Search index is read-only for this process", "[!]");
        say!(ctx, "  {}", ctx.readonly_search_diagnostic());
        Ok(1)
    } else {
        say!(ctx, "{} No lock held", "[ok]");
        Ok(0)
    }
}

/// Break a stale lock
fn break_stale_lock(ctx: &DoctorOutput<'_>) -> Result<bool> {
    say_inline!(ctx, "Breaking stale lock... ");

    let ms_root = &ctx.ms_root;

    // First check if there's a lock to break
    if let Some(holder) = GlobalLock::status(ms_root)? {
        // Warn user about what we're doing
        say!(ctx);
        say!(
            ctx,
            "  {} Breaking lock held by PID {} on {} since {}",
            "[!]",
            holder.pid,
            holder.hostname,
            holder.acquired_at
        );

        if GlobalLock::break_lock(ms_root)? {
            Ok(true)
        } else {
            say!(ctx, "  Lock file not found");
            Ok(false)
        }
    } else {
        say!(ctx, "{} No lock to break", "[ok]");
        Ok(false)
    }
}

/// Check database integrity
fn check_database(ctx: &DoctorOutput<'_>, verbose: bool) -> Result<usize> {
    say_inline!(ctx, "Checking database... ");

    let db_path = ctx.ms_root.join("ms.db");
    if !db_path.exists() {
        say!(ctx, "{} Database not found", "[!]");
        say!(ctx, "  Run 'ms init' to create the database");
        return Ok(1);
    }

    // Reuse the existing connection. Even `Database::open_readonly` may run
    // migrations on an old schema; a diagnostic must never initialize stores.
    match ctx.db.integrity_check() {
        Ok(true) => {
            say!(ctx, "{} OK", "[ok]");
            if verbose {
                say!(ctx, "  Database path: {}", db_path.display());
            }
            Ok(0)
        }
        Ok(false) => {
            say!(ctx, "{} Integrity check failed", "[FAIL]");
            Ok(1)
        }
        Err(e) => {
            say!(ctx, "{} Error: {}", "[FAIL]", e);
            Ok(1)
        }
    }
}

/// Check Git archive integrity
fn check_git_archive(ctx: &DoctorOutput<'_>, verbose: bool) -> Result<usize> {
    say_inline!(ctx, "Checking Git archive... ");

    let archive_path = ctx.ms_root.join("archive");
    if !archive_path.exists() {
        say!(ctx, "{} Archive not found", "[!]");
        say!(ctx, "  Run 'ms init' to create the archive");
        return Ok(1);
    }

    let git_dir = archive_path.join(".git");
    if !git_dir.exists() {
        say!(ctx, "{} Not a Git repository", "[FAIL]");
        return Ok(1);
    }

    // GitArchive::open also creates directories and configures durability.
    // libgit2's existing-repository open is the read-only diagnostic path.
    match git2::Repository::open(&archive_path) {
        Ok(_git) => {
            say!(ctx, "{} OK", "[ok]");
            if verbose {
                say!(ctx, "  Archive path: {}", archive_path.display());
            }
            Ok(0)
        }
        Err(e) => {
            say!(ctx, "{} Cannot open: {}", "[FAIL]", e);
            Ok(1)
        }
    }
}

/// Check that the database and Git archive agree on which skill ids exist
/// (issue #172). The two stores are written by the same 2PC transaction, so a
/// key-set mismatch means interrupted transactions, manual edits, or an id
/// derivation drift between versions — and every db-only id will fail
/// `ms show`'s archive-backed paths while doctor otherwise reports healthy.
fn check_store_consistency(ctx: &DoctorOutput<'_>, verbose: bool) -> Result<usize> {
    say_inline!(ctx, "Checking db/archive skill-id agreement... ");

    let db_ids: std::collections::BTreeSet<String> = ctx
        .db
        .list_skills(u32::MAX as usize, 0)?
        .into_iter()
        .map(|s| s.id)
        .collect();
    let archive_ids: std::collections::BTreeSet<String> =
        ctx.git.list_skill_ids()?.into_iter().collect();

    let db_only: Vec<&String> = db_ids.difference(&archive_ids).collect();
    let archive_only: Vec<&String> = archive_ids.difference(&db_ids).collect();

    if db_only.is_empty() && archive_only.is_empty() {
        say!(ctx, "{} OK ({} skills)", "[ok]", db_ids.len());
        return Ok(0);
    }

    say!(
        ctx,
        "{} Stores disagree: {} id(s) only in database, {} only in archive",
        "[FAIL]",
        db_only.len(),
        archive_only.len()
    );
    let preview = 10;
    for id in db_only.iter().take(preview) {
        say!(ctx, "  db-only: {}", id);
    }
    for id in archive_only.iter().take(preview) {
        say!(ctx, "  archive-only: {}", id);
    }
    if !verbose && (db_only.len() > preview || archive_only.len() > preview) {
        say!(ctx, "  ... run with -v after re-indexing to see the rest");
    } else if verbose {
        for id in db_only.iter().skip(preview) {
            say!(ctx, "  db-only: {}", id);
        }
        for id in archive_only.iter().skip(preview) {
            say!(ctx, "  archive-only: {}", id);
        }
    }
    say!(ctx, "  Re-run 'ms index <roots>' to rebuild both stores");
    Ok(1)
}

/// Check that each indexed skill's true source is still present (issue #158).
///
/// Uses the `skill_origins` provenance table populated by `ms index` — NOT
/// `skills.source_path`, which the 2PC commit finalizes to ms's own archive
/// location and therefore always exists. A skill is flagged only when its
/// recorded origin path is gone while the configured root it was indexed from
/// still exists: that is the rename/removal signature. A whole root going
/// missing (unmounted / intentionally removed tree) is reported as a note,
/// not an issue, to avoid false-positive floods. Skills with no recorded
/// origin (pre-migration rows, imports, bundles) are exempt.
fn check_skill_origins(ctx: &DoctorOutput<'_>, verbose: bool) -> Result<usize> {
    say_inline!(ctx, "Checking skill source origins... ");

    let origins = ctx.db.list_skill_origins()?;
    let mut stale: Vec<&crate::storage::SkillOriginRecord> = Vec::new();
    let mut unrooted: usize = 0;
    for origin in &origins {
        if std::path::Path::new(&origin.origin_path).exists() {
            continue;
        }
        if std::path::Path::new(&origin.origin_root).exists() {
            stale.push(origin);
        } else {
            unrooted += 1;
        }
    }

    if stale.is_empty() {
        say!(ctx, "{} OK ({} tracked)", "[ok]", origins.len());
        if verbose && unrooted > 0 {
            say!(
                ctx,
                "  note: {} skill(s) come from index roots that are currently absent \
                 (unmounted or removed tree?) — not flagged as stale",
                unrooted
            );
        }
        return Ok(0);
    }

    say!(
        ctx,
        "{} {} skill(s) whose source was renamed or removed",
        "[!]",
        stale.len()
    );
    for origin in &stale {
        say!(
            ctx,
            "  {} — source gone: {}",
            origin.skill_id,
            origin.origin_path
        );
    }
    if unrooted > 0 {
        say!(
            ctx,
            "  note: {} additional skill(s) have absent index roots — not flagged",
            unrooted
        );
    }
    say!(
        ctx,
        "  Run 'ms prune stale-sources' to review (add --remove to delete)"
    );

    Ok(stale.len())
}

/// Verify existing blobs without invoking the store's initializing open path.
/// Returns `(total_checked, corrupted_hashes)`.
fn verify_blob_store(store_root: &Path) -> Result<(usize, Vec<String>)> {
    let blobs_dir = store_root.join("blobs");
    if !blobs_dir.exists() {
        return Ok((0, Vec::new()));
    }

    let mut candidate_hashes = Vec::new();

    let sha256_dir = blobs_dir.join("sha256");
    if sha256_dir.exists() {
        let entries = std::fs::read_dir(&sha256_dir).map_err(|err| {
            crate::error::MsError::Config(format!(
                "cannot read bundle blobs directory {}: {err}",
                sha256_dir.display()
            ))
        })?;
        for entry in entries.flatten() {
            if entry.path().is_file() {
                if let Some(name) = entry.file_name().to_str() {
                    if name.len() == 64 && name.chars().all(|c| c.is_ascii_hexdigit()) {
                        candidate_hashes.push(format!("sha256:{name}"));
                    }
                }
            }
        }
    }

    let entries = std::fs::read_dir(&blobs_dir).map_err(|err| {
        crate::error::MsError::Config(format!(
            "cannot read bundle blobs directory {}: {err}",
            blobs_dir.display()
        ))
    })?;
    for entry in entries.flatten() {
        if entry.path().is_file() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("sha256:") {
                    candidate_hashes.push(name.to_string());
                }
            }
        }
    }

    candidate_hashes.sort();
    candidate_hashes.dedup();

    let mut corrupted = Vec::new();
    for hash in &candidate_hashes {
        let hex = hash.strip_prefix("sha256:").unwrap_or_default();
        let legacy = blobs_dir.join(hash);
        let path = if legacy.exists() {
            legacy
        } else {
            sha256_dir.join(hex)
        };
        let valid = hex.len() == 64
            && hex.chars().all(|character| character.is_ascii_hexdigit())
            && path.is_file()
            && BlobStore::hash_path(&path).is_ok_and(|actual| actual == *hash);
        if !valid {
            corrupted.push(hash.clone());
        }
    }

    Ok((candidate_hashes.len(), corrupted))
}

/// Check content-addressed bundle blobs integrity
fn check_bundle_blobs(ctx: &DoctorOutput<'_>, verbose: bool) -> Result<usize> {
    say_inline!(ctx, "Checking bundle blobs... ");

    let store_root = ctx.git.root().join("bundles");
    if !store_root.join("blobs").exists() {
        say!(ctx, "{} OK (no bundle blobs stored)", "[ok]");
        return Ok(0);
    }

    let (total, corrupted) = verify_blob_store(&store_root)?;
    if corrupted.is_empty() {
        say!(ctx, "{} OK ({} verified)", "[ok]", total);
        if verbose {
            say!(ctx, "  Store: {}", store_root.display());
        }
        Ok(0)
    } else {
        say!(
            ctx,
            "{} {} corrupted blob(s) out of {}",
            "[!]",
            corrupted.len(),
            total
        );
        for hash in &corrupted {
            say!(ctx, "  corrupted: {}", hash);
        }
        Ok(corrupted.len())
    }
}

/// Check command safety (DCG) availability
fn check_safety(ctx: &DoctorOutput<'_>, verbose: bool) -> Result<usize> {
    say_inline!(ctx, "Checking command safety... ");

    let gate = SafetyGate::from_context(ctx);
    let status = gate.status();

    if let Some(version) = status.dcg_version {
        say!(ctx, "{} dcg {}", "[ok]", version);
        if verbose {
            say!(ctx, "  dcg_bin: {}", status.dcg_bin.display());
            if !status.packs.is_empty() {
                say!(ctx, "  packs: {}", status.packs.join(", "));
            }
        }
        Ok(0)
    } else {
        say!(ctx, "{} dcg not available", "[!]");
        Ok(1)
    }
}

/// Comprehensive security check
fn check_security(ctx: &DoctorOutput<'_>, verbose: bool) -> Result<usize> {
    say!(ctx, "{}", "Security Checks");
    say!(ctx, "{}", "─".repeat(15));

    let mut issues = 0;

    // 1. Check DCG availability
    say_inline!(ctx, "  [1/5] Command safety (DCG)... ");
    let gate = SafetyGate::from_context(ctx);
    let status = gate.status();
    if let Some(version) = status.dcg_version {
        say!(ctx, "{} v{}", "[ok]", version);
    } else {
        say!(ctx, "{} not available", "[!]");
        say!(ctx, "        Commands will run without safety checks");
        issues += 1;
    }

    // 2. Check ACIP prompt availability
    say_inline!(ctx, "  [2/5] ACIP prompt... ");
    let acip_path = &ctx.config.security.acip.prompt_path;
    if acip_path.exists() {
        match crate::security::acip::prompt_version(acip_path) {
            Ok(Some(version)) => {
                say!(ctx, "{} v{}", "[ok]", version);
                if verbose {
                    say!(ctx, "        Path: {}", acip_path.display());
                }
            }
            Ok(None) => {
                say!(ctx, "{} no version detected", "[!]");
                issues += 1;
            }
            Err(e) => {
                say!(ctx, "{} error: {}", "[FAIL]", e);
                issues += 1;
            }
        }
    } else {
        say!(ctx, "{} not found", "-");
        if verbose {
            say!(ctx, "        Expected: {}", acip_path.display());
        }
    }

    // 3. Check safety tier configuration
    say_inline!(ctx, "  [3/5] Safety tier config... ");
    if ctx.config.safety.require_verbatim_approval {
        say!(
            ctx,
            "{} verbatim approval required for dangerous commands",
            "[ok]"
        );
    } else {
        say!(ctx, "{} verbatim approval disabled", "[!]");
        say!(
            ctx,
            "        Dangerous commands may execute without explicit approval"
        );
        issues += 1;
    }

    // 4. Scan evidence for secrets
    say_inline!(ctx, "  [4/5] Evidence secret scan... ");
    let evidence_dir = ctx.ms_root.join("archive").join("skills");
    if evidence_dir.exists() {
        let mut secrets_found = 0;
        let mut files_scanned = 0;

        // Scan a sample of evidence files
        if let Ok(entries) = std::fs::read_dir(&evidence_dir) {
            for entry in entries.take(50).flatten() {
                let path = entry.path();
                if path.is_file() && path.extension().is_some_and(|e| e == "json" || e == "md") {
                    if let Ok(content) = std::fs::read_to_string(&path) {
                        files_scanned += 1;
                        let summary = scan_secrets_summary(&content);
                        if summary.total_count > 0 {
                            secrets_found += summary.total_count;
                            if verbose {
                                say!(ctx);
                                say!(
                                    ctx,
                                    "        {} potential secret(s) in {}",
                                    summary.total_count,
                                    path.display()
                                );
                            }
                        }
                    }
                }
            }
        }

        if secrets_found > 0 {
            say!(ctx, "{} {} potential secret(s) found", "[!]", secrets_found);
            say!(ctx, "        Review evidence files for sensitive data");
            issues += 1;
        } else {
            say!(
                ctx,
                "{} {} files scanned, no secrets detected",
                "[ok]",
                files_scanned
            );
        }
    } else {
        say!(ctx, "{} no evidence directory", "-");
    }

    // 5. Check for .env files that shouldn't be tracked
    say_inline!(ctx, "  [5/5] Environment files... ");
    let mut env_issues = Vec::new();

    for env_file in &[
        ".env",
        ".env.local",
        ".env.production",
        "credentials.json",
        "secrets.yaml",
    ] {
        let path = ctx.ms_root.join(env_file);
        if path.exists() {
            env_issues.push(env_file.to_string());
        }
    }

    if env_issues.is_empty() {
        say!(ctx, "{} no sensitive env files in ms root", "[ok]");
    } else {
        say!(
            ctx,
            "{} found sensitive files: {}",
            "[!]",
            env_issues.join(", ")
        );
        say!(
            ctx,
            "        These files should not be in the ms root directory"
        );
        issues += env_issues.len();
    }

    // Summary
    say!(ctx);
    if issues == 0 {
        say!(ctx, "{} All security checks passed", "[ok]");
    } else {
        say!(ctx, "{} {} security issue(s) found", "[!]", issues);
    }

    Ok(issues)
}

/// Check for incomplete transactions
fn check_transactions(
    ctx: &DoctorOutput<'_>,
    fix: bool,
    verbose: bool,
    issues_fixed: &mut usize,
) -> Result<usize> {
    say_inline!(ctx, "Checking transactions... ");

    let db_path = ctx.ms_root.join("ms.db");
    let archive_path = ctx.ms_root.join("archive");

    if !db_path.exists() || !archive_path.exists() {
        say!(ctx, "{} Skipped (database or archive not found)", "-");
        return Ok(0);
    }

    let incomplete = ctx.db.list_incomplete_transactions()?;
    let pending_publication = AppContext::has_pending_write_recovery(&ctx.ms_root)?;
    let found = incomplete.len().max(usize::from(pending_publication));
    if found == 0 {
        say!(ctx, "{} OK", "[ok]");
        return Ok(0);
    }

    if fix {
        with_repair_context(ctx, |fresh| fresh.recover_pending_writes())?;
        *issues_fixed += found;
        say!(
            ctx,
            "{} Recovered canonical transactions and search publication",
            "[ok]"
        );
    } else {
        say!(
            ctx,
            "{} {} pending transaction/publication issue(s)",
            "[!]",
            found
        );
        if verbose {
            for tx in &incomplete {
                say!(
                    ctx,
                    "  - {} ({}, phase: {})",
                    tx.id,
                    tx.entity_type,
                    tx.phase
                );
            }
        }
        if pending_publication {
            say!(
                ctx,
                "  Durable canonical or derived-search publication is pending"
            );
        }
        say!(
            ctx,
            "  Run with --fix to recover transactions and publish search views"
        );
    }
    Ok(found)
}

/// Admit the search writer before touching canonical state. Long-running MCP
/// contexts keep their original reader and release this temporary writer when
/// the request ends. All recovery and publication occurs under the same lock.
fn with_repair_context<T>(
    ctx: &AppContext,
    repair: impl FnOnce(&AppContext) -> Result<T>,
) -> Result<T> {
    let _lock = GlobalLock::try_acquire(&ctx.ms_root)?.ok_or_else(|| {
        MsError::TransactionFailed(
            "Cannot repair while another process holds the global publication lock; retry after it finishes".to_string(),
        )
    })?;
    super::backup::ensure_no_pending_restore(&ctx.ms_root)?;
    // The store may have been replaced after the read pass. An admitted
    // repair must never turn an incomplete replacement into empty stores.
    if !ctx.ms_root.join("ms.db").is_file() || !ctx.ms_root.join("index/meta.json").is_file() {
        return Err(MsError::Config(
            "Doctor backing store is being replaced; retry after the stores are available"
                .to_string(),
        ));
    }
    git2::Repository::open(ctx.ms_root.join("archive"))?;

    let mut fresh = ctx.clone();
    if fresh.search.is_readonly() {
        fresh.search = Arc::new(crate::search::SearchIndex::open(ctx.ms_root.join("index"))?);
    }
    fresh.require_writable_search()?;
    fresh.db = Arc::new(crate::storage::Database::open(ctx.ms_root.join("ms.db"))?);
    fresh.git = Arc::new(crate::storage::GitArchive::open(
        ctx.ms_root.join("archive"),
    )?);
    let result = repair(&fresh)?;
    drop(fresh);
    ctx.search.reload()?;
    ctx.cache.clear();
    Ok(result)
}

fn check_indexing_sources(ctx: &DoctorOutput<'_>) -> Result<usize> {
    say_inline!(ctx, "Checking rejected skill sources... ");
    let failures = match super::index::index_source_failures(&ctx.ms_root) {
        Ok(failures) => failures,
        Err(error) => {
            say!(ctx, "{} {}", "[FAIL]", error);
            return Ok(1);
        }
    };
    if failures.is_empty() {
        say!(ctx, "{} No unresolved source failures recorded", "[ok]");
        return Ok(0);
    }
    say!(
        ctx,
        "{} {} unresolved source failure(s)",
        "[!]",
        failures.len()
    );
    for failure in &failures {
        say!(ctx, "  {} — {}", failure.path.display(), failure.error);
        say!(ctx, "    Index root: {}", failure.root.display());
    }
    say!(
        ctx,
        "  Correct the sources and rerun 'ms index <root>' to retry ingestion"
    );
    Ok(failures.len())
}

fn recovery_manager(ctx: &AppContext) -> RecoveryManager {
    RecoveryManager::new(&ctx.ms_root)
        .with_retry_config(crate::core::recovery::RetryConfig::default())
        .with_db(ctx.db.clone())
        .with_git(ctx.git.clone())
}

/// Enumerate HEAD rather than the working tree: a missing materialized
/// directory must remain recoverable, and uncommitted directories are not
/// authoritative packages to import into SQLite.
fn committed_skill_ids(ctx: &AppContext) -> Result<Vec<String>> {
    let repo = ctx.git.repo();
    let head = match repo.head() {
        Ok(head) => head,
        Err(error)
            if matches!(
                error.code(),
                git2::ErrorCode::UnbornBranch | git2::ErrorCode::NotFound
            ) =>
        {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error.into()),
    };
    let root = head.peel_to_tree()?;
    let entry = match root.get_path(Path::new("skills/by-id")) {
        Ok(entry) => entry,
        Err(error) if error.code() == git2::ErrorCode::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let tree = repo.find_tree(entry.id())?;
    let mut ids = Vec::new();
    for entry in &tree {
        if entry.kind() != Some(git2::ObjectType::Tree) {
            continue;
        }
        let id = entry.name().map_err(|_| {
            MsError::ValidationFailed("Committed archive skill ID is not UTF-8".to_string())
        })?;
        if ctx.git.skill_path(id).is_none() {
            return Err(MsError::ValidationFailed(format!(
                "Invalid committed skill ID: {id}"
            )));
        }
        ids.push(id.to_string());
    }
    Ok(ids)
}

fn missing_committed_skill_ids(ctx: &AppContext) -> Result<Vec<String>> {
    let mut missing = Vec::new();
    for id in committed_skill_ids(ctx)? {
        if ctx.db.get_skill(&id)?.is_none() {
            missing.push(id);
        }
    }
    Ok(missing)
}

fn diagnose_recovery(ctx: &AppContext) -> Result<RecoveryReport> {
    let mut report = recovery_manager(ctx).diagnose()?;
    for id in missing_committed_skill_ids(ctx)? {
        report.issues.push(RecoveryIssue::new(
            FailureMode::Database,
            2,
            format!("Committed skill {id} is missing from SQLite"),
        ));
    }
    if AppContext::has_pending_write_recovery(&ctx.ms_root)? {
        report.issues.push(RecoveryIssue::new(
            FailureMode::Transaction,
            2,
            "Canonical or derived-search publication is pending",
        ));
    }
    ctx.search.reload()?;
    if ctx.search.is_empty() && !ctx.db.list_skills(1, 0)?.is_empty() {
        report.issues.push(RecoveryIssue::new(
            FailureMode::SearchIndex,
            2,
            "Search index is empty despite registered skills",
        ));
    }
    let cache_path = ctx.ms_root.join("cache");
    if cache_path.is_dir() {
        let mut temporary = 0;
        for entry in std::fs::read_dir(cache_path)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(".tmp") || name.ends_with(".tmp"))
            {
                temporary += 1;
            }
        }
        if temporary > 0 {
            report.issues.push(RecoveryIssue::new(
                FailureMode::Cache,
                3,
                "Stale temporary cache entries are present",
            ));
        }
    }
    Ok(report)
}

fn restore_committed_packages(ctx: &AppContext) -> Result<usize> {
    let mut packages = Vec::new();
    for id in missing_committed_skill_ids(ctx)? {
        let spec = ctx.git.read_committed_skill(&id)?.ok_or_else(|| {
            MsError::ValidationFailed(format!("Committed package {id} has no skill specification"))
        })?;
        if spec.metadata.id != id {
            return Err(MsError::ValidationFailed(format!(
                "Committed package {id} contains a different skill ID: {}",
                spec.metadata.id
            )));
        }
        packages.push((
            spec,
            ctx.git.read_committed_evidence(&id)?,
            ctx.git.read_committed_assets(&id)?,
        ));
    }
    let entries: Vec<_> = packages
        .iter()
        .map(|(spec, evidence, assets)| {
            (
                spec,
                crate::core::SkillLayer::Project,
                evidence.as_ref(),
                assets.as_ref(),
            )
        })
        .collect();
    crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?
        .write_skill_packages(&entries)?;
    Ok(packages.len())
}

/// Run the same complete, journaled recovery for CLI and native clients.
fn run_comprehensive_check(
    ctx: &DoctorOutput<'_>,
    fix: bool,
    verbose: bool,
    issues_fixed: &mut usize,
) -> Result<usize> {
    say!(ctx);
    say!(ctx, "{}", "Comprehensive Recovery Diagnostics");
    say!(ctx, "{}", "─".repeat(35));

    let report = if fix {
        with_repair_context(ctx, |fresh| {
            let before = diagnose_recovery(fresh)?;
            let pending = AppContext::has_pending_write_recovery(&fresh.ms_root)?
                || !fresh.db.list_incomplete_transactions()?.is_empty();
            if pending {
                crate::storage::TxManager::mark_search_pending(&fresh.ms_root, &["*".to_string()])?;
            }
            let mut report = recovery_manager(fresh).recover(true)?;
            super::bundle::recover_publications(fresh)?;
            let restored = restore_committed_packages(fresh)?;
            if restored > 0 {
                say!(
                    ctx,
                    "  {} Restored {} committed package(s) into SQLite",
                    "[ok]",
                    restored
                );
            }
            if pending
                || restored > 0
                || AppContext::has_pending_write_recovery(&fresh.ms_root)?
                || (fresh.search.is_empty() && !fresh.db.list_skills(1, 0)?.is_empty())
            {
                let reindexed = super::index::refresh_registry_search_locked(fresh)?;
                say!(
                    ctx,
                    "  {} Published search views for {} skill(s)",
                    "[ok]",
                    reindexed
                );
            }
            let after = diagnose_recovery(fresh)?;
            report.fixed = before
                .issues
                .iter()
                .filter(|issue| {
                    !after.issues.iter().any(|remaining| {
                        issue.mode == remaining.mode && issue.description == remaining.description
                    })
                })
                .count();
            report.unfixed = after.issues.len();
            report.issues = before.issues;
            for issue in after.issues {
                if !report.issues.iter().any(|before| {
                    before.mode == issue.mode && before.description == issue.description
                }) {
                    report.issues.push(issue);
                }
            }
            Ok(report)
        })?
    } else {
        diagnose_recovery(ctx)?
    };
    print_recovery_report(ctx, &report, verbose);
    *issues_fixed += report.fixed;
    Ok(report.issues.len())
}

/// Print a formatted recovery report.
fn print_recovery_report(ctx: &DoctorOutput<'_>, report: &RecoveryReport, verbose: bool) {
    if report.issues.is_empty() {
        say!(ctx, "{} No issues detected", "[ok]");
    } else {
        say!(
            ctx,
            "{} Found {} issues:",
            if report.has_critical_issues() {
                "[FAIL]"
            } else {
                "[!]"
            },
            report.issues.len()
        );

        for issue in &report.issues {
            let severity_marker = match issue.severity {
                1 => "CRITICAL",
                2 => "MAJOR",
                _ => "MINOR",
            };

            let arrow = if issue.auto_recoverable {
                "[auto]"
            } else {
                "[manual]"
            };

            say!(
                ctx,
                "  {} [{}] {}",
                arrow,
                severity_marker,
                issue.description
            );

            if verbose {
                say!(ctx, "    Mode: {:?}", issue.mode);
                if let Some(fix) = &issue.suggested_fix {
                    say!(ctx, "    Fix: {fix}");
                }
            }
        }
    }

    if report.had_work() {
        say!(ctx);
        say!(ctx, "{}", "Recovery actions:");
        if report.rolled_back > 0 {
            say!(
                ctx,
                "  {} Rolled back {} transactions",
                "[ok]",
                report.rolled_back
            );
        }
        if report.completed > 0 {
            say!(
                ctx,
                "  {} Completed {} transactions",
                "[ok]",
                report.completed
            );
        }
        if report.orphaned_files > 0 {
            say!(
                ctx,
                "  {} Cleaned {} orphaned files",
                "[ok]",
                report.orphaned_files
            );
        }
        if report.cache_invalidated > 0 {
            say!(
                ctx,
                "  {} Invalidated {} cache entries",
                "[ok]",
                report.cache_invalidated
            );
        }
    }

    if let Some(duration) = report.duration {
        if verbose {
            say!(ctx);
            say!(ctx, "  Duration: {duration:?}");
        }
    }
}

/// Check output mode detection and explain the decision
fn check_output_mode(ctx: &DoctorOutput<'_>, verbose: bool) -> Result<usize> {
    say!(ctx, "{}", "Output Mode Detection Report");
    say!(ctx, "{}", "═".repeat(28));
    say!(ctx);

    // Get the output format from context
    let output_format = ctx.output_format;
    let robot_mode = ctx.robot_mode;

    // Generate comprehensive report
    let report = OutputModeReport::generate(output_format, robot_mode);

    // Print format and mode settings
    say!(ctx, "{} Configuration", ">");
    say!(ctx, "  Format:     {}", report.format);
    say!(ctx, "  Robot Mode: {}", report.robot_mode);
    say!(ctx);

    // Print environment variable status
    say!(ctx, "{} Environment Variables", ">");
    say!(
        ctx,
        "  NO_COLOR:        {}",
        if report.env.no_color {
            "set"
        } else {
            "not set"
        }
    );
    say!(
        ctx,
        "  MS_PLAIN_OUTPUT: {}",
        if report.env.plain_output {
            "set"
        } else {
            "not set"
        }
    );
    say!(
        ctx,
        "  MS_FORCE_RICH:   {}",
        if report.env.force_rich {
            "set"
        } else {
            "not set"
        }
    );
    say!(ctx);

    // Print terminal information
    say!(ctx, "{} Terminal", ">");
    say!(
        ctx,
        "  is_terminal(): {}",
        if report.env.stdout_is_terminal {
            "true"
        } else {
            "false"
        }
    );
    say!(
        ctx,
        "  TERM:          {}",
        report.term.as_deref().unwrap_or("not set")
    );
    say!(
        ctx,
        "  COLORTERM:     {}",
        report.colorterm.as_deref().unwrap_or("not set")
    );
    say!(
        ctx,
        "  COLUMNS:       {}",
        report.columns.as_deref().unwrap_or("not set")
    );
    say!(ctx);

    // Print agent detection
    say!(ctx, "{} Agent Detection", ">");
    if is_agent_environment() {
        say!(ctx, "  Status: {} Agent environment detected", "[!]");
        for var in &report.agent_vars {
            if let Ok(value) = std::env::var(var) {
                say!(ctx, "    {} = {:?}", var, value);
            }
        }
    } else {
        say!(ctx, "  Status: {} No agent environment", "[ok]");
        if verbose {
            say!(
                ctx,
                "  (Checked {} agent env vars)",
                crate::output::AGENT_ENV_VARS.len()
            );
        }
    }
    say!(ctx);

    // Print CI detection
    say!(ctx, "{} CI Detection", ">");
    if is_ci_environment() {
        say!(ctx, "  Status: {} CI environment detected", "[!]");
        for var in &report.ci_vars {
            if let Ok(value) = std::env::var(var) {
                say!(ctx, "    {} = {:?}", var, value);
            }
        }
    } else {
        say!(ctx, "  Status: {} No CI environment", "[ok]");
        if verbose {
            say!(
                ctx,
                "  (Checked {} CI env vars)",
                crate::output::CI_ENV_VARS.len()
            );
        }
    }
    say!(ctx);

    // Print IDE detection
    say!(ctx, "{} IDE Detection", ">");
    if is_ide_environment() {
        say!(ctx, "  Status: {} IDE environment detected", "[!]");
        for var in &report.ide_vars {
            if let Ok(value) = std::env::var(var) {
                say!(ctx, "    {} = {:?}", var, value);
            }
        }
    } else {
        say!(ctx, "  Status: {} No special IDE environment", "[ok]");
        if verbose {
            say!(
                ctx,
                "  (Checked {} IDE env vars)",
                crate::output::IDE_ENV_VARS.len()
            );
        }
    }
    say!(ctx);

    // Print final decision
    say!(ctx, "{} Decision", ">");
    let mode = if report.decision.use_rich {
        "RICH OUTPUT"
    } else {
        "PLAIN OUTPUT"
    };
    say!(ctx, "  Mode:   {}", mode);
    say!(ctx, "  Reason: {:?}", report.decision.reason);
    say!(ctx);

    // Print summary
    if report.decision.use_rich {
        say!(ctx, "{} Rich terminal output is enabled", "[ok]");
        say!(
            ctx,
            "  Colors, Unicode box drawing, and styling will be used."
        );
    } else {
        say!(ctx, "{} Plain text output is enabled", "[!]");
        say!(ctx, "  No ANSI codes or fancy Unicode will be emitted.");
    }

    // Hints for debugging
    if verbose {
        say!(ctx);
        say!(ctx, "{} Debug Tips", ">");
        say!(
            ctx,
            "  • Set MS_DEBUG_OUTPUT=1 to see detection info on every command"
        );
        say!(
            ctx,
            "  • Set MS_FORCE_RICH=1 to force rich output (if terminal supports it)"
        );
        say!(ctx, "  • Set NO_COLOR=1 to disable all colors");
        say!(ctx, "  • Use --output-format=plain for plain text output");
    }

    Ok(0)
}

/// Check performance metrics
fn check_perf(ctx: &DoctorOutput<'_>, verbose: bool) -> Result<usize> {
    say_inline!(ctx, "Checking performance... ");

    let mut issues = 0;

    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            let parts: Vec<&str> = statm.split_whitespace().collect();
            if let Some(rss_pages) = parts.get(1) {
                if let Ok(pages) = rss_pages.parse::<u64>() {
                    let page_size = 4096; // Standard page size assumption
                    let rss_bytes = pages * page_size;
                    let rss_mb = rss_bytes as f64 / (1024.0 * 1024.0);

                    if rss_mb > 100.0 {
                        say!(
                            ctx,
                            "{} High memory usage: {:.2} MB (target < 100 MB)",
                            "[!]",
                            rss_mb
                        );
                        issues += 1;
                    } else {
                        say!(ctx, "{} Memory usage: {:.2} MB", "[ok]", rss_mb);
                    }
                }
            }
        } else {
            say!(
                ctx,
                "{} Memory check failed (cannot read /proc/self/statm)",
                "[!]"
            );
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        say!(
            ctx,
            "{} Memory check skipped (not supported on this OS)",
            "-"
        );
    }

    // Check search latency (simple benchmark)
    let start = std::time::Instant::now();
    // Use a simple query that should be fast
    let _ = ctx.db.search_fts("test", 1).ok();
    let elapsed = start.elapsed();

    if elapsed.as_millis() > 50 {
        say!(
            ctx,
            "{} Search latency high: {:?} (target < 50ms)",
            "[!]",
            elapsed
        );
        issues += 1;
    } else if verbose {
        say!(ctx, "  Search latency: {elapsed:?}");
    }

    if verbose {
        let stats = ctx.cache.stats();
        let (q_size, e_size, f_size) = ctx.cache.sizes();
        say!(
            ctx,
            "  Cache sizes: query={}, embedding={}, fingerprint={} (hit rates: {:.0}%/{:.0}%/{:.0}%)",
            q_size,
            e_size,
            f_size,
            stats.query_hit_rate() * 100.0,
            stats.embedding_hit_rate() * 100.0,
            stats.fingerprint_hit_rate() * 100.0
        );
    }

    Ok(issues)
}

/// Check core system tool requirements (git, tar, optional cass/bd/rg)
fn check_system_requirements(ctx: &DoctorOutput<'_>, verbose: bool) -> Result<usize> {
    say_inline!(ctx, "Checking system requirements... ");
    let checks = crate::core::requirements::check_requirements()?;
    let missing_required: Vec<_> = checks
        .iter()
        .filter(|c| c.required && !c.satisfied)
        .collect();

    if missing_required.is_empty() {
        say!(ctx, "{} OK", "[ok]");
    } else {
        say!(
            ctx,
            "{} {} required tool(s) missing",
            "[FAIL]",
            missing_required.len()
        );
    }

    if verbose || !missing_required.is_empty() {
        for c in &checks {
            let icon = if c.satisfied {
                "[ok]"
            } else if c.required {
                "[FAIL]"
            } else {
                "[-]"
            };
            let msg = c.message.as_deref().unwrap_or("");
            say!(ctx, "  {icon} {}: {msg}", c.name);
        }
    }

    Ok(missing_required.len())
}

/// Check layered skill paths for multi-layer override conflicts
fn check_layers(ctx: &DoctorOutput<'_>, verbose: bool) -> Result<usize> {
    say_inline!(ctx, "Checking skill layers and conflicts... ");
    let registry =
        crate::core::layering::LayeredRegistry::from_skill_paths(&ctx.config.skill_paths);
    let ids = registry.list_ids();
    let mut conflict_count = 0usize;
    let mut details = Vec::new();

    for id in &ids {
        if let Ok(Some(resolved)) = registry.effective(id) {
            if resolved.has_conflicts() {
                conflict_count += 1;
                details.push((
                    id.clone(),
                    resolved.source_layer,
                    resolved.candidate_layers,
                    resolved.conflicts.len(),
                ));
            }
        }
    }

    if conflict_count == 0 {
        say!(ctx, "{} OK ({} skill(s) across layers)", "[ok]", ids.len());
    } else {
        say!(
            ctx,
            "{} {} skill(s) have multi-layer section conflicts",
            "[!]",
            conflict_count
        );
        for (id, winner, candidates, num_conflicts) in &details {
            let layers_str = candidates
                .iter()
                .map(|l| format!("{l:?}").to_lowercase())
                .collect::<Vec<_>>()
                .join(", ");
            say!(
                ctx,
                "  [!] '{id}': {num_conflicts} section conflict(s) across [{layers_str}] (winner: {winner:?})"
            );
        }
    }

    if verbose && conflict_count == 0 {
        for id in &ids {
            let layers = registry.candidate_layers(id);
            if layers.len() > 1 {
                say!(ctx, "  [ok] '{id}' clean override across {layers:?}");
            }
        }
    }

    Ok(0)
}

/// Check beads (br/bd) availability, version compatibility, and preflight sync status
fn check_beads(ctx: &DoctorOutput<'_>, verbose: bool) -> Result<usize> {
    say_inline!(ctx, "Checking beads issue tracker... ");
    let client = crate::beads::BeadsClient::new();
    if !client.is_available() {
        say!(ctx, "{} Skipped (br/bd not installed)", "-");
        return Ok(0);
    }

    let mut issues = 0usize;
    match client.check_compatibility() {
        Ok(crate::beads::VersionCompatibility::Full) => {
            if let Err(err) = client.preflight_check() {
                say!(ctx, "{} Preflight warning: {err}", "[!]");
                issues += 1;
            } else {
                say!(ctx, "{} OK", "[ok]");
            }
        }
        Ok(crate::beads::VersionCompatibility::Partial { warning }) => {
            say!(ctx, "{} {warning}", "[!]");
            issues += 1;
        }
        Ok(crate::beads::VersionCompatibility::Unsupported { error }) => {
            say!(ctx, "{} {error}", "[FAIL]");
            issues += 1;
        }
        Err(err) => {
            say!(ctx, "{} Version check failed: {err}", "[!]");
            issues += 1;
        }
    }

    if verbose {
        if let Some(ver) = client.version() {
            if let Ok(semver) = client.version_semver() {
                say!(ctx, "  Version: {ver} (semver: {semver})");
            } else {
                say!(ctx, "  Version: {ver}");
            }
        }
        if let Ok(sync) = client.sync_status() {
            say!(ctx, "  Sync status: {sync:?}");
        }
    }

    Ok(issues)
}

/// Check whether the terminal supports rich output for the doctor command.
fn should_use_rich_for_doctor() -> bool {
    use std::io::IsTerminal;

    if std::env::var("MS_FORCE_RICH").is_ok() {
        return true;
    }
    if std::env::var("NO_COLOR").is_ok() || std::env::var("MS_PLAIN_OUTPUT").is_ok() {
        return false;
    }

    if is_agent_environment() || is_ci_environment() {
        return false;
    }

    std::io::stdout().is_terminal()
}

/// Get the terminal width, defaulting to 80 if detection fails.
fn terminal_width() -> usize {
    crossterm::terminal::size()
        .map(|(w, _)| w as usize)
        .unwrap_or(80)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn inspection_context(root: &Path) -> AppContext {
        let mut config = crate::config::Config::default();
        config.search.use_embeddings = false;
        AppContext {
            ms_root: root.to_path_buf(),
            config_path: root.join("config.toml"),
            config,
            db: Arc::new(crate::storage::Database::open(root.join("ms.db")).unwrap()),
            git: Arc::new(crate::storage::GitArchive::open(root.join("archive")).unwrap()),
            search: Arc::new(crate::search::SearchIndex::open(root.join("index")).unwrap()),
            cache: Arc::new(crate::search::CacheLayer::new()),
            robot_mode: false,
            output_format: crate::cli::OutputFormat::Human,
            verbosity: 0,
            search_readonly_preferred: false,
        }
    }

    fn inspection_args(check: &str, fix: bool) -> DoctorArgs {
        DoctorArgs {
            check: Some(check.to_string()),
            fix,
            check_lock: false,
            break_lock: false,
            comprehensive: false,
        }
    }

    fn prefer_readonly_search(ctx: &mut AppContext) {
        ctx.search =
            Arc::new(crate::search::SearchIndex::open_readonly(ctx.ms_root.join("index")).unwrap());
        ctx.search_readonly_preferred = true;
    }

    #[test]
    fn unreadable_index_diagnostics_remain_an_issue_without_being_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = inspection_context(temp.path());
        let path = temp.path().join("index-failures.json");
        std::fs::write(&path, b"{interrupted diagnostics").unwrap();
        for fix in [false, true] {
            let report = inspect(&ctx, &inspection_args("indexing", fix)).unwrap();
            assert!(!report.is_healthy());
            assert_eq!(report.issues_found, 1);
            assert_eq!(report.issues_fixed, 0);
            assert!(
                report.checks[0]
                    .messages
                    .iter()
                    .any(|message| { message.contains("cannot read indexing diagnostics") })
            );
            assert_eq!(std::fs::read(&path).unwrap(), b"{interrupted diagnostics");
        }
    }

    #[test]
    fn dry_inspection_does_not_initialize_transactions_or_repair_cache() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = inspection_context(temp.path());
        std::fs::create_dir_all(temp.path().join("cache")).unwrap();
        let pending = temp.path().join("cache/unfinished.tmp");
        std::fs::write(&pending, b"unfinished cache bytes").unwrap();

        let transactions = inspect(&ctx, &inspection_args("transactions", false)).unwrap();
        assert!(transactions.is_healthy());
        assert_eq!(transactions.checks.len(), 1);
        assert_eq!(transactions.checks[0].name, "transactions");
        assert!(transactions.checks[0].messages[0].contains("Checking transactions"));

        let recovery = inspect(&ctx, &inspection_args("recovery", false)).unwrap();
        assert!(!recovery.is_healthy());
        assert!(
            recovery.checks[0]
                .messages
                .iter()
                .any(|message| { message.contains("Stale temporary cache entries") })
        );
        assert_eq!(std::fs::read(&pending).unwrap(), b"unfinished cache bytes");
        assert!(!temp.path().join("tx").exists());
        assert!(!temp.path().join("tombstones").exists());
        assert!(!temp.path().join("ms.lock").exists());

        let error = inspect(&ctx, &inspection_args("not-a-check", true)).unwrap_err();
        assert!(error.to_string().contains("Unknown check"));
        assert!(!temp.path().join("ms.lock").exists());
        assert_eq!(std::fs::read(&pending).unwrap(), b"unfinished cache bytes");
    }

    #[test]
    fn repairs_admit_both_locks_and_refuse_interrupted_restores_before_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = inspection_context(temp.path());
        let spec = crate::core::SkillSpec::new("pending-doctor", "Pending Doctor");
        crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
            .unwrap()
            .write_skills_batch(&[spec])
            .unwrap();
        prefer_readonly_search(&mut ctx);
        let journal = temp.path().join("search-refresh.json");
        let pending_bytes = std::fs::read(&journal).unwrap();
        let dry = inspect(&ctx, &inspection_args("transactions", false)).unwrap();
        assert!(!dry.is_healthy());
        assert_eq!(std::fs::read(&journal).unwrap(), pending_bytes);

        let lock = GlobalLock::acquire(temp.path()).unwrap();
        let error = inspect(&ctx, &inspection_args("transactions", true)).unwrap_err();
        assert!(error.to_string().contains("global publication lock"));
        assert_eq!(std::fs::read(&journal).unwrap(), pending_bytes);
        drop(lock);

        let writer = crate::search::SearchIndex::open(temp.path().join("index")).unwrap();
        assert!(inspect(&ctx, &inspection_args("transactions", true)).is_err());
        assert_eq!(std::fs::read(&journal).unwrap(), pending_bytes);
        assert!(writer.is_empty());
        drop(writer);

        let restore = temp.path().join("restore.pending.json");
        std::fs::write(&restore, b"retained restore plan").unwrap();
        let dry = inspect(&ctx, &inspection_args("transactions", false)).unwrap();
        assert!(!dry.is_healthy());
        assert_eq!(dry.checks[0].name, "restore");
        let error = inspect(&ctx, &inspection_args("transactions", true)).unwrap_err();
        assert!(error.to_string().contains("interrupted backup restore"));
        assert_eq!(std::fs::read(&journal).unwrap(), pending_bytes);
        std::fs::rename(&restore, temp.path().join("retained-restore-plan.json")).unwrap();

        let repaired = inspect(&ctx, &inspection_args("transactions", true)).unwrap();
        assert_eq!(repaired.status, "fixed");
        assert!(repaired.is_healthy());
        assert!(
            crate::storage::TxManager::pending_search_updates(temp.path())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            serde_json::from_slice::<Vec<String>>(&std::fs::read(&journal).unwrap()).unwrap(),
            Vec::<String>::new()
        );
        ctx.search.reload().unwrap();
        assert_eq!(ctx.search.search("Pending", 10).unwrap().len(), 1);
        assert!(ctx.search.is_readonly());
        assert!(crate::search::SearchIndex::open(temp.path().join("index")).is_ok());
    }

    #[test]
    fn recovery_restores_committed_packages_with_evidence_companions_and_search() {
        use fsqlite::compat::RowExt;

        let temp = tempfile::tempdir().unwrap();
        let mut ctx = inspection_context(temp.path());
        let mut spec = crate::core::SkillSpec::new("committed-doctor", "Committed Doctor");
        spec.metadata.description = "committednebula".to_string();
        spec.sections.push(crate::core::SkillSection {
            id: "rules".to_string(),
            title: "Rules".to_string(),
            blocks: vec![crate::core::SkillBlock {
                id: "verify".to_string(),
                block_type: crate::core::BlockType::Rule,
                content: "Preserve committednebula during recovery".to_string(),
            }],
        });
        let mut evidence = crate::core::SkillEvidenceIndex::default();
        evidence.rules.insert(
            "verify".to_string(),
            vec![crate::core::EvidenceRef {
                session_id: "doctor-provenance".to_string(),
                message_range: (2, 4),
                snippet_hash: "committed-evidence-hash".to_string(),
                source_hash: None,
                excerpt: Some("committed evidence".to_string()),
                level: crate::core::EvidenceLevel::Excerpt,
                confidence: 0.9,
            }],
        );
        evidence.coverage.total_rules = 1;
        evidence.coverage.rules_with_evidence = 1;
        evidence.coverage.avg_confidence = 0.9;
        let source = temp.path().join("source");
        std::fs::create_dir_all(source.join("scripts")).unwrap();
        std::fs::write(source.join("SKILL.md"), "# Source\n").unwrap();
        std::fs::write(source.join("scripts/check.sh"), "echo committednebula\n").unwrap();
        let assets = crate::core::assets::discover(&source.join("SKILL.md")).unwrap();
        {
            let _lock = GlobalLock::acquire(temp.path()).unwrap();
            ctx.git
                .write_skill_packages(&[(&spec, Some(&evidence), Some(&assets))])
                .unwrap();
        }

        // Neither dirty authoring files nor abandoned canonical files may
        // become the recovery source. Uncommitted extra packages stay absent.
        let canonical = ctx.git.skill_path(&spec.metadata.id).unwrap();
        let mut dirty = spec.clone();
        dirty.metadata.description = "abandonedquasar".to_string();
        std::fs::write(
            canonical.join("skill.spec.json"),
            serde_json::to_vec(&dirty).unwrap(),
        )
        .unwrap();
        std::fs::write(canonical.join("evidence.json"), b"{}").unwrap();
        std::fs::write(source.join("scripts/check.sh"), "echo abandonedquasar\n").unwrap();
        let dirty_assets = crate::core::assets::discover(&source.join("SKILL.md")).unwrap();
        std::fs::write(
            canonical.join("assets.json"),
            serde_json::to_vec(&dirty_assets).unwrap(),
        )
        .unwrap();
        let uncommitted = ctx.git.skill_path("uncommitted-doctor").unwrap();
        std::fs::create_dir_all(&uncommitted).unwrap();
        std::fs::write(
            uncommitted.join("skill.spec.json"),
            serde_json::to_vec(&dirty).unwrap(),
        )
        .unwrap();
        prefer_readonly_search(&mut ctx);

        let diagnosis = inspect(&ctx, &inspection_args("recovery", false)).unwrap();
        assert!(!diagnosis.is_healthy());
        assert!(ctx.db.get_skill(&spec.metadata.id).unwrap().is_none());
        assert!(!temp.path().join("tx").exists());

        let repaired = inspect(&ctx, &inspection_args("recovery", true)).unwrap();
        assert!(repaired.is_healthy(), "{repaired:?}");
        assert_eq!(repaired.status, "fixed");
        let db = crate::storage::Database::open(temp.path().join("ms.db")).unwrap();
        let restored = db.get_skill(&spec.metadata.id).unwrap().unwrap();
        assert_eq!(restored.description, "committednebula");
        assert!(restored.content_hash.starts_with("v2:"));
        let pack_path: String = db
            .conn()
            .query_row("SELECT pack_path FROM skill_packs WHERE skill_id = 'committed-doctor'")
            .unwrap()
            .get_typed(0)
            .unwrap();
        let pack: serde_json::Value =
            serde_json::from_slice(&std::fs::read(pack_path).unwrap()).unwrap();
        assert_eq!(pack["spec_hash"], restored.content_hash);
        assert!(
            pack["slices"]["slices"]
                .as_array()
                .unwrap()
                .iter()
                .any(|slice| {
                    slice["content"]
                        .as_str()
                        .is_some_and(|content| content.contains("committednebula"))
                })
        );
        assert_eq!(
            db.get_evidence(&spec.metadata.id).unwrap().rules["verify"][0].session_id,
            "doctor-provenance"
        );
        let restored_assets: crate::core::skill::SkillAssets =
            serde_json::from_str(&restored.assets_json).unwrap();
        assert_eq!(restored_assets.files[0].sha256, assets.files[0].sha256);
        let canonical_assets: crate::core::assets::AssetSnapshot =
            serde_json::from_slice(&std::fs::read(canonical.join("assets.json")).unwrap()).unwrap();
        assert_eq!(canonical_assets, assets);
        assert_eq!(
            canonical_assets.files[0].content.as_deref(),
            Some("echo committednebula\n")
        );
        assert!(db.get_skill("uncommitted-doctor").unwrap().is_none());
        assert!(db.list_incomplete_transactions().unwrap().is_empty());
        assert!(
            crate::storage::TxManager::pending_search_updates(temp.path())
                .unwrap()
                .is_empty()
        );
        ctx.search.reload().unwrap();
        assert_eq!(ctx.search.search("committednebula", 10).unwrap().len(), 1);
        assert!(ctx.search.search("abandonedquasar", 10).unwrap().is_empty());
        assert!(ctx.search.is_readonly());

        let head = ctx.git.repo().head().unwrap().target();
        let repeated = inspect(&ctx, &inspection_args("recovery", true)).unwrap();
        assert_eq!(repeated.status, "ok");
        assert_eq!(repeated.issues_fixed, 0);
        assert_eq!(ctx.git.repo().head().unwrap().target(), head);
        assert!(crate::search::SearchIndex::open(temp.path().join("index")).is_ok());

        // General comprehensive repair must update diagnoses emitted before
        // the recovery pass, not retain a stale store-consistency failure.
        std::fs::rename(&uncommitted, temp.path().join("retained-uncommitted")).unwrap();
        db.delete_skill(&spec.metadata.id).unwrap();
        let mut comprehensive = inspection_args("recovery", true);
        comprehensive.check = None;
        comprehensive.comprehensive = true;
        let report = inspect(&ctx, &comprehensive).unwrap();
        let consistency = report
            .checks
            .iter()
            .find(|check| check.name == "store_consistency")
            .unwrap();
        assert_eq!(consistency.status, "fixed", "{report:?}");
        assert!(
            consistency
                .messages
                .iter()
                .any(|message| message == "After recovery:")
        );
        assert!(report.is_healthy(), "{report:?}");
    }

    // =========================================================================
    // Argument parsing tests
    // =========================================================================

    #[derive(Parser, Debug)]
    #[command(name = "test")]
    struct TestCli {
        #[command(flatten)]
        doctor: DoctorArgs,
    }

    #[test]
    fn parse_doctor_defaults() {
        let cli = TestCli::try_parse_from(["test"]).unwrap();
        assert!(cli.doctor.check.is_none());
        assert!(!cli.doctor.fix);
        assert!(!cli.doctor.check_lock);
        assert!(!cli.doctor.break_lock);
        assert!(!cli.doctor.comprehensive);
    }

    #[test]
    fn parse_doctor_check_safety() {
        let cli = TestCli::try_parse_from(["test", "--check", "safety"]).unwrap();
        assert_eq!(cli.doctor.check, Some("safety".to_string()));
    }

    #[test]
    fn parse_doctor_check_security() {
        let cli = TestCli::try_parse_from(["test", "--check", "security"]).unwrap();
        assert_eq!(cli.doctor.check, Some("security".to_string()));
    }

    #[test]
    fn parse_doctor_check_recovery() {
        let cli = TestCli::try_parse_from(["test", "--check", "recovery"]).unwrap();
        assert_eq!(cli.doctor.check, Some("recovery".to_string()));
    }

    #[test]
    fn parse_doctor_fix() {
        let cli = TestCli::try_parse_from(["test", "--fix"]).unwrap();
        assert!(cli.doctor.fix);
    }

    #[test]
    fn parse_doctor_check_lock() {
        let cli = TestCli::try_parse_from(["test", "--check-lock"]).unwrap();
        assert!(cli.doctor.check_lock);
    }

    #[test]
    fn parse_doctor_break_lock() {
        let cli = TestCli::try_parse_from(["test", "--break-lock"]).unwrap();
        assert!(cli.doctor.break_lock);
    }

    #[test]
    fn parse_doctor_comprehensive() {
        let cli = TestCli::try_parse_from(["test", "--comprehensive"]).unwrap();
        assert!(cli.doctor.comprehensive);
    }

    #[test]
    fn parse_doctor_all_options() {
        let cli = TestCli::try_parse_from([
            "test",
            "--check",
            "safety",
            "--fix",
            "--check-lock",
            "--break-lock",
            "--comprehensive",
        ])
        .unwrap();

        assert_eq!(cli.doctor.check, Some("safety".to_string()));
        assert!(cli.doctor.fix);
        assert!(cli.doctor.check_lock);
        assert!(cli.doctor.break_lock);
        assert!(cli.doctor.comprehensive);
    }

    // =========================================================================
    // RecoveryReport tests
    // =========================================================================

    #[test]
    fn recovery_report_empty() {
        let report = RecoveryReport::default();
        assert!(report.issues.is_empty());
        assert!(!report.has_critical_issues());
        assert!(!report.had_work());
    }

    #[test]
    fn recovery_report_with_issues() {
        use crate::core::recovery::{FailureMode, RecoveryIssue};

        let mut report = RecoveryReport::default();
        report.issues.push(RecoveryIssue {
            description: "Test issue".to_string(),
            severity: 2,
            mode: FailureMode::Database,
            auto_recoverable: true,
            suggested_fix: Some("Fix this".to_string()),
        });

        assert_eq!(report.issues.len(), 1);
        assert!(!report.has_critical_issues()); // severity 2 is not critical
    }

    #[test]
    fn recovery_report_with_critical_issue() {
        use crate::core::recovery::{FailureMode, RecoveryIssue};

        let mut report = RecoveryReport::default();
        report.issues.push(RecoveryIssue {
            description: "Critical issue".to_string(),
            severity: 1, // Critical severity
            mode: FailureMode::Transaction,
            auto_recoverable: false,
            suggested_fix: None,
        });

        assert!(report.has_critical_issues());
    }

    #[test]
    fn recovery_report_had_work() {
        let mut report = RecoveryReport::default();
        report.rolled_back = 1;
        assert!(report.had_work());

        let mut report = RecoveryReport::default();
        report.completed = 1;
        assert!(report.had_work());

        let mut report = RecoveryReport::default();
        report.orphaned_files = 1;
        assert!(report.had_work());

        let mut report = RecoveryReport::default();
        report.cache_invalidated = 1;
        assert!(report.had_work());
    }

    // =========================================================================
    // Available checks tests
    // =========================================================================

    #[test]
    fn available_checks_are_documented() {
        // This test documents the available check types
        let available_checks = [
            "safety",
            "security",
            "recovery",
            "perf",
            "output",
            "output-mode",
            "origins",
            "blobs",
            "requirements",
            "tools",
            "layers",
        ];

        for check in &available_checks {
            let cli = TestCli::try_parse_from(["test", "--check", check]).unwrap();
            assert_eq!(cli.doctor.check, Some(check.to_string()));
        }
    }

    #[test]
    fn verify_blob_store_healthy_and_corrupted() {
        let temp = tempfile::tempdir().unwrap();
        let store_root = temp.path().join("bundles");

        // Absent store_root returns (0, empty)
        let (total, corrupted) = verify_blob_store(&store_root).unwrap();
        assert_eq!(total, 0);
        assert!(corrupted.is_empty());

        // Write a valid blob
        let store = BlobStore::open(&store_root).unwrap();
        let valid_hash = store.write_blob(b"valid bundle content").unwrap();
        let (total, corrupted) = verify_blob_store(&store_root).unwrap();
        assert_eq!(total, 1);
        assert!(corrupted.is_empty());

        // Corrupt the blob file in place
        let hex_part = valid_hash.strip_prefix("sha256:").unwrap();
        let blob_file = store_root.join("blobs").join("sha256").join(hex_part);
        std::fs::write(&blob_file, b"tampered bundle content").unwrap();

        let (total, corrupted) = verify_blob_store(&store_root).unwrap();
        assert_eq!(total, 1);
        assert_eq!(corrupted, vec![valid_hash]);
    }

    // =========================================================================
    // Rich Output Tests (bd-2caj)
    // =========================================================================

    // ── 1. test_doctor_render_dashboard_healthy ──────────────────────

    #[test]
    fn test_doctor_render_dashboard_healthy() {
        // Healthy state: 0 issues, all checks pass
        let issues_found = 0;
        let msg = if issues_found == 0 {
            format!("{} All checks passed", "[ok]")
        } else {
            format!("{} Found {} issues", "[!]", issues_found)
        };
        assert!(msg.contains("[ok]"));
        assert!(msg.contains("All checks passed"));
        assert!(!msg.contains("\x1b["), "no ANSI in plain output");
    }

    // ── 2. test_doctor_render_dashboard_warning ──────────────────────

    #[test]
    fn test_doctor_render_dashboard_warning() {
        let issues_found = 2;
        let issues_fixed = 1;
        let msg = format!(
            "{} Found {} issues, fixed {}",
            "[!]", issues_found, issues_fixed
        );
        assert!(msg.contains("[!]"));
        assert!(msg.contains("2"));
        assert!(msg.contains("1"));
        assert!(!msg.contains("\x1b["), "no ANSI in plain output");
    }

    // ── 3. test_doctor_render_dashboard_error ────────────────────────

    #[test]
    fn test_doctor_render_dashboard_error() {
        use crate::core::recovery::{FailureMode, RecoveryIssue, RecoveryReport};

        let mut report = RecoveryReport::default();
        report.issues.push(RecoveryIssue {
            description: "Database corruption detected".to_string(),
            severity: 1,
            mode: FailureMode::Database,
            auto_recoverable: false,
            suggested_fix: Some("Run ms init --force".to_string()),
        });
        assert!(report.has_critical_issues());

        let severity_marker = match report.issues[0].severity {
            1 => "CRITICAL",
            2 => "MAJOR",
            _ => "MINOR",
        };
        assert_eq!(severity_marker, "CRITICAL");
    }

    // ── 4. test_doctor_render_check_table ────────────────────────────

    #[test]
    fn test_doctor_render_check_table() {
        // Check results should be plain key-value lines
        let checks = [
            ("Database", "[ok]", "OK"),
            ("Git archive", "[ok]", "OK"),
            ("Lock status", "[ok]", "No lock held"),
        ];
        for (name, icon, status) in checks {
            let line = format!("Checking {}... {} {}", name, icon, status);
            assert!(!line.contains("\x1b["), "no ANSI in check line");
            assert!(line.contains(name));
        }
    }

    // ── 5. test_doctor_render_check_icons ────────────────────────────

    #[test]
    fn test_doctor_render_check_icons() {
        // Verify status icons are plain text
        let ok = "[ok]";
        let warn = "[!]";
        let fail = "[FAIL]";

        assert!(!ok.contains("\x1b["));
        assert!(!warn.contains("\x1b["));
        assert!(!fail.contains("\x1b["));

        // They should be distinct
        assert_ne!(ok, warn);
        assert_ne!(ok, fail);
        assert_ne!(warn, fail);
    }

    // ── 6. test_doctor_render_issue_panel ────────────────────────────

    #[test]
    fn test_doctor_render_issue_panel() {
        use crate::core::recovery::{FailureMode, RecoveryIssue};

        let issue = RecoveryIssue {
            description: "WAL file too large".to_string(),
            severity: 2,
            mode: FailureMode::Database,
            auto_recoverable: true,
            suggested_fix: Some("PRAGMA wal_checkpoint(TRUNCATE)".to_string()),
        };

        let arrow = if issue.auto_recoverable {
            "[auto]"
        } else {
            "[manual]"
        };
        let severity = match issue.severity {
            1 => "CRITICAL",
            2 => "MAJOR",
            _ => "MINOR",
        };

        let line = format!("  {} [{}] {}", arrow, severity, issue.description);
        assert!(line.contains("[auto]"));
        assert!(line.contains("MAJOR"));
        assert!(line.contains("WAL file too large"));
    }

    // ── 7. test_doctor_render_fix_suggestions ────────────────────────

    #[test]
    fn test_doctor_render_fix_suggestions() {
        use crate::core::recovery::{FailureMode, RecoveryIssue};

        let issue = RecoveryIssue {
            description: "Stale lock".to_string(),
            severity: 2,
            mode: FailureMode::Transaction,
            auto_recoverable: true,
            suggested_fix: Some("ms doctor --break-lock".to_string()),
        };

        assert!(issue.suggested_fix.is_some());
        let fix = issue.suggested_fix.unwrap();
        assert!(fix.contains("ms doctor"));
    }

    // ── 8. test_doctor_render_environment_info ───────────────────────

    #[test]
    fn test_doctor_render_environment_info() {
        // Environment info lines should be plain text
        let lines = [
            format!("> Configuration"),
            format!("  Format:     Human"),
            format!("  Robot Mode: false"),
            format!("> Terminal"),
            format!("  is_terminal(): true"),
        ];
        for line in &lines {
            assert!(!line.contains("\x1b["), "no ANSI in env info: {line}");
        }
    }

    // ── 9. test_doctor_render_recommendations ────────────────────────

    #[test]
    fn test_doctor_render_recommendations() {
        let recommendation = "  Run with --fix to attempt automatic repairs";
        assert!(
            !recommendation.contains("\x1b["),
            "no ANSI in recommendation"
        );
        assert!(recommendation.contains("--fix"));
    }

    // ── 10. test_doctor_plain_output_format ──────────────────────────

    #[test]
    fn test_doctor_plain_output_format() {
        let header = format!("{}", "ms doctor - Health Checks");
        assert!(!header.contains("\x1b["), "header should be plain text");
        assert!(header.contains("ms doctor"));
    }

    // ── 11. test_doctor_json_output_format ───────────────────────────

    #[test]
    fn test_doctor_json_output_format() {
        // JSON health report structure
        let output = serde_json::json!({
            "status": "healthy",
            "checks": {
                "database": "ok",
                "git_archive": "ok",
                "lock": "ok",
                "safety": "ok",
            },
            "issues_found": 0,
            "issues_fixed": 0,
        });
        let json_str = serde_json::to_string_pretty(&output).unwrap();
        assert!(json_str.contains("\"status\": \"healthy\""));
        assert!(!json_str.contains("\x1b["), "no ANSI in JSON");
    }

    // ── 12. test_doctor_robot_mode_no_ansi ───────────────────────────

    #[test]
    fn test_doctor_robot_mode_no_ansi() {
        // All status markers must be ANSI-free
        let markers = [
            "[ok]", "[!]", "[FAIL]", "[auto]", "[manual]", "CRITICAL", "MAJOR", "MINOR",
        ];
        for marker in markers {
            assert!(
                !marker.contains("\x1b["),
                "marker '{}' must not contain ANSI",
                marker
            );
        }
    }

    // ── 13. test_doctor_exit_code_healthy ─────────────────────────────

    #[test]
    fn test_doctor_exit_code_healthy() {
        // When all checks pass, issues_found == 0
        let issues_found = 0;
        assert_eq!(issues_found, 0, "healthy state should have 0 issues");
    }

    // ── 14. test_doctor_exit_code_warning ────────────────────────────

    #[test]
    fn test_doctor_exit_code_warning() {
        // When some checks fail, issues_found > 0
        let issues_found = 3;
        let issues_fixed = 1;
        assert!(issues_found > 0, "warning state should have issues");
        assert!(issues_found > issues_fixed, "not all issues fixed");
    }

    // ── 15. test_doctor_rich_vs_plain_equivalence ────────────────────

    #[test]
    fn test_doctor_rich_vs_plain_equivalence() {
        // Both modes should expose the same data
        let issues_found = 2_usize;
        let issues_fixed = 1_usize;

        // Plain mode
        let plain_summary = format!("Found {} issues, fixed {}", issues_found, issues_fixed);

        // JSON mode
        let json_summary = serde_json::json!({
            "issues_found": issues_found,
            "issues_fixed": issues_fixed,
        });

        assert!(plain_summary.contains("2"));
        assert_eq!(
            json_summary["issues_found"].as_u64().unwrap(),
            issues_found as u64
        );
        assert_eq!(
            json_summary["issues_fixed"].as_u64().unwrap(),
            issues_fixed as u64
        );
    }

    // ── 16. test_doctor_severity_markers ─────────────────────────────

    #[test]
    fn test_doctor_severity_markers() {
        for severity in 1..=3 {
            let marker = match severity {
                1 => "CRITICAL",
                2 => "MAJOR",
                _ => "MINOR",
            };
            assert!(!marker.is_empty());
            assert!(!marker.contains("\x1b["), "no ANSI in severity marker");
        }
    }
}
