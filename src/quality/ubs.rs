//! UBS (Ultimate Bug Scanner) integration.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Instant;

use regex::Regex;
use std::sync::LazyLock;

use crate::error::{MsError, Result};
use crate::security::SafetyGate;

#[derive(Debug, Clone)]
pub struct UbsClient {
    ubs_path: PathBuf,
    safety: Option<SafetyGate>,
    deadline: Option<Instant>,
}

impl UbsClient {
    #[must_use]
    pub fn new(ubs_path: Option<PathBuf>) -> Self {
        Self {
            ubs_path: ubs_path.unwrap_or_else(|| PathBuf::from("ubs")),
            safety: None,
            deadline: None,
        }
    }

    #[must_use]
    pub fn with_safety(mut self, safety: SafetyGate) -> Self {
        self.safety = Some(safety);
        self
    }

    /// Share the build's remaining budget across guard checks and scans.
    #[must_use]
    pub const fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    pub fn check_files(&self, files: &[PathBuf]) -> Result<UbsResult> {
        check_deadline(self.deadline)?;
        if files.is_empty() {
            return Ok(UbsResult::empty());
        }

        let mut cmd = Command::new(&self.ubs_path);
        for file in files {
            cmd.arg(file);
        }
        run_ubs(cmd, self.safety.as_ref(), self.deadline)
    }

    pub fn check_dir(&self, dir: &Path, only: Option<&str>) -> Result<UbsResult> {
        let mut cmd = Command::new(&self.ubs_path);
        if let Some(lang) = only {
            cmd.arg(format!("--only={lang}"));
        }
        cmd.arg(dir);
        run_ubs(cmd, self.safety.as_ref(), self.deadline)
    }

    pub fn check_staged(&self, repo_root: &Path) -> Result<UbsResult> {
        let mut git_cmd = Command::new("git");
        git_cmd
            .arg("diff")
            .arg("--name-only")
            .arg("--cached")
            // Only enumerate paths that still exist on disk after the commit:
            // Added/Copied/Modified/Renamed. Deleted (D) paths must be excluded
            // — handing a removed file to UBS yields a "file not found" failure
            // (clean:false, findings:0) that blocks legitimate delete-only commits.
            // Renames (R) report the new (existing) path, so they are safe to scan.
            .arg("--diff-filter=ACMR")
            .current_dir(repo_root);
        let output = command_output(
            &mut git_cmd,
            self.safety.as_ref(),
            self.deadline,
            "git diff",
        )?;

        if !output.status.success() {
            return Err(MsError::Config("git diff failed".to_string()));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let files = staged_files_from_diff_output(&stdout, repo_root);
        check_deadline(self.deadline)?;

        if files.is_empty() {
            return Ok(UbsResult::empty());
        }

        self.check_files(&files)
    }
}

/// Parse the output of `git diff --name-only --cached --diff-filter=ACMR`
/// into absolute paths rooted at `repo_root`.
///
/// Blank lines are skipped. Because the caller restricts git's output to
/// Added/Copied/Modified/Renamed entries, every returned path corresponds to a
/// file that exists on disk and can be scanned by UBS; deleted paths are never
/// included.
fn staged_files_from_diff_output(stdout: &str, repo_root: &Path) -> Vec<PathBuf> {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| repo_root.join(line))
        .collect()
}

#[derive(Debug, Clone)]
pub struct UbsResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub findings: Vec<UbsFinding>,
}

impl UbsResult {
    const fn empty() -> Self {
        Self {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            findings: Vec::new(),
        }
    }

    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.exit_code == 0 && self.findings.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct UbsFinding {
    pub category: String,
    pub severity: UbsSeverity,
    pub file: PathBuf,
    pub line: u32,
    pub column: u32,
    pub message: String,
    pub suggested_fix: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub enum UbsSeverity {
    Critical,
    Important,
    Contextual,
}

fn check_deadline(deadline: Option<Instant>) -> Result<()> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(MsError::Timeout(
            "UBS operation exceeded the autonomous build duration".into(),
        ));
    }
    Ok(())
}

fn command_output(
    cmd: &mut Command,
    gate: Option<&SafetyGate>,
    deadline: Option<Instant>,
    operation: &str,
) -> Result<Output> {
    check_deadline(deadline)?;
    if let Some(gate) = gate {
        gate.enforce_until(&command_string(cmd), None, deadline)?;
    }
    check_deadline(deadline)?;
    let output = if let Some(deadline) = deadline {
        // Findings and diagnostics must remain complete, as with Command::output.
        crate::utils::process::output_until(cmd, deadline, usize::MAX)?
    } else {
        cmd.output()
            .map_err(|err| MsError::Config(format!("{operation}: {err}")))?
    };
    check_deadline(deadline)?;
    Ok(output)
}

fn run_ubs(
    mut cmd: Command,
    gate: Option<&SafetyGate>,
    deadline: Option<Instant>,
) -> Result<UbsResult> {
    let output = command_output(&mut cmd, gate, deadline, "run ubs")?;
    let exit_code = output.status.code().unwrap_or(1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let findings = parse_findings(&stdout);
    check_deadline(deadline)?;
    Ok(UbsResult {
        exit_code,
        stdout,
        stderr,
        findings,
    })
}

fn command_string(cmd: &Command) -> String {
    let program = cmd.get_program().to_string_lossy().to_string();
    let args = cmd
        .get_args()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>();
    if args.is_empty() {
        program
    } else {
        format!("{program} {}", args.join(" "))
    }
}

/// Static regex for parsing UBS findings (compiled once).
static ISSUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<file>[^:]+):(?P<line>\d+):(?P<col>\d+)\s*-\s*(?P<msg>.+)$")
        .expect("invalid UBS issue regex")
});

fn parse_findings(output: &str) -> Vec<UbsFinding> {
    let mut findings = Vec::new();
    let mut current_category = String::new();
    let mut current_severity = UbsSeverity::Contextual;
    let mut last_index: Option<usize> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if line.contains("Critical") {
            current_severity = UbsSeverity::Critical;
        } else if line.contains("Important") {
            current_severity = UbsSeverity::Important;
        } else if line.contains("Contextual") {
            current_severity = UbsSeverity::Contextual;
        }

        if let Some((left, _)) = line.split_once('(') {
            let trimmed = left
                .trim()
                .trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
            if !trimmed.is_empty() {
                current_category = trimmed.to_string();
            }
        }

        if let Some(caps) = ISSUE_RE.captures(line) {
            let file = caps["file"].to_string();
            let line_num = caps["line"].parse::<u32>().unwrap_or(0);
            let col_num = caps["col"].parse::<u32>().unwrap_or(0);
            let message = caps["msg"].to_string();
            findings.push(UbsFinding {
                category: current_category.clone(),
                severity: current_severity,
                file: PathBuf::from(file),
                line: line_num,
                column: col_num,
                message,
                suggested_fix: None,
            });
            last_index = Some(findings.len() - 1);
            continue;
        }

        if line.to_lowercase().starts_with("suggested fix")
            || line.to_lowercase().starts_with("fix")
        {
            if let Some(idx) = last_index {
                findings[idx].suggested_fix = Some(line.to_string());
            }
        }
    }

    findings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_files_roots_paths_and_skips_blanks() {
        let root = Path::new("/repo");
        let out = "src/a.rs\n\n  \nsrc/b.rs\n";
        let files = staged_files_from_diff_output(out, root);
        assert_eq!(
            files,
            vec![
                PathBuf::from("/repo/src/a.rs"),
                PathBuf::from("/repo/src/b.rs"),
            ]
        );
    }

    #[test]
    fn staged_files_empty_for_delete_only_filtered_output() {
        // `git diff --name-only --cached --diff-filter=ACMR` emits nothing for a
        // commit that only deletes files (deletions are filtered out by git), so
        // the parsed list is empty and no path is ever handed to UBS.
        let root = Path::new("/repo");
        assert!(staged_files_from_diff_output("", root).is_empty());
        assert!(staged_files_from_diff_output("\n\n", root).is_empty());
    }

    #[test]
    fn expired_scans_never_report_clean_or_binary_unavailability() {
        let client =
            UbsClient::new(Some(PathBuf::from("/nonexistent/ubs"))).with_deadline(Instant::now());
        assert!(matches!(client.check_files(&[]), Err(MsError::Timeout(_))));
        assert!(matches!(
            client.check_dir(Path::new("/nonexistent"), None),
            Err(MsError::Timeout(_))
        ));
        assert!(matches!(
            client.check_staged(Path::new("/nonexistent")),
            Err(MsError::Timeout(_))
        ));
    }

    #[test]
    fn unavailable_scanner_remains_distinct_from_timeout() {
        let client = UbsClient::new(Some(PathBuf::from("/nonexistent/meta-skill-ubs")))
            .with_deadline(Instant::now() + std::time::Duration::from_secs(3));
        let error = client
            .check_files(&[PathBuf::from("example.rs")])
            .unwrap_err();
        assert!(matches!(error, MsError::Config(_)), "{error}");
    }

    #[cfg(unix)]
    fn scripted_ubs(directory: &Path, script: &str) -> UbsClient {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.join("ubs");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        UbsClient::new(Some(path))
    }

    #[cfg(unix)]
    #[test]
    fn scanner_and_inherited_pipes_obey_the_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let client = scripted_ubs(directory.path(), "#!/bin/sh\nsleep 5 &\nexit 0\n");
        let start = Instant::now();
        let error = client
            .with_deadline(start + std::time::Duration::from_millis(80))
            .check_files(&[PathBuf::from("example.rs")])
            .unwrap_err();
        assert!(matches!(error, MsError::Timeout(_)), "{error}");
        assert!(start.elapsed() < std::time::Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn deadline_scans_preserve_findings_exit_code_and_diagnostics() {
        let directory = tempfile::tempdir().unwrap();
        let client = scripted_ubs(
            directory.path(),
            "#!/bin/sh\nprintf '%s\\n' 'Critical' 'example.rs:4:2 - unchecked value' 'Suggested fix: validate the value'\nprintf 'scanner diagnostic' >&2\nexit 1\n",
        );
        let result = client
            .with_deadline(Instant::now() + std::time::Duration::from_secs(3))
            .check_dir(directory.path(), Some("rust"))
            .unwrap();
        assert!(!result.is_clean());
        assert_eq!(result.exit_code, 1);
        assert_eq!(result.stderr, "scanner diagnostic");
        assert_eq!(result.findings.len(), 1);
        let finding = &result.findings[0];
        assert!(matches!(finding.severity, UbsSeverity::Critical));
        assert_eq!(finding.file, PathBuf::from("example.rs"));
        assert_eq!((finding.line, finding.column), (4, 2));
        assert_eq!(finding.message, "unchecked value");
        assert_eq!(
            finding.suggested_fix.as_deref(),
            Some("Suggested fix: validate the value")
        );
    }
}
