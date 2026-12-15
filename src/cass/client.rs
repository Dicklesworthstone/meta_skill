//! CASS CLI client
//!
//! Wraps the CASS CLI for programmatic access using robot mode.
//! Never runs bare cass - always uses --robot/--json for automation.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::Instant;

use crate::storage::conn::{Connection, ConnectionExt};
use fsqlite::compat::{OptionalExtension, RowExt};
use serde::{Deserialize, Serialize};

use crate::ms_params as params;

use crate::error::{MsError, Result};
use crate::security::SafetyGate;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SourceScan {
    Changed,
    MarkedIncremental,
    Topic,
}

/// One bounded batch of source matches. An explicit terminal cursor can prove
/// exhaustion even when the final page happens to fill the batch.
#[derive(Debug)]
pub(crate) struct SourceBatch {
    pub matches: Vec<SessionMatch>,
    pub may_have_more: bool,
}

/// An indexed legacy session ID can match one path or several.
pub(crate) enum EvidencePath {
    Found(String),
    Ambiguous,
}

pub(crate) fn direct_evidence_path(reference: &str) -> bool {
    reference.contains('/')
        || reference.contains('\\')
        || reference.ends_with(".jsonl")
        || reference.ends_with(".json")
        || std::path::Path::new(reference).exists()
}

/// Client for interacting with CASS (Coding Agent Session Search)
pub struct CassClient {
    /// Path to cass binary (default: "cass")
    cass_bin: PathBuf,

    /// Whether CASS auto-detection or explicit binary is enabled
    enabled: bool,

    /// Optional glob pattern for filtering session file paths
    session_pattern: Option<String>,

    /// Optional temporal cutoff for filtering sessions
    since: Option<chrono::DateTime<chrono::Utc>>,

    /// CASS data directory (optional, uses default if not set)
    data_dir: Option<PathBuf>,

    /// Session fingerprint cache for incremental processing
    fingerprint_cache: Option<FingerprintCache>,

    /// Optional safety gate for command execution
    safety: Option<SafetyGate>,

    /// Shared deadline for one autonomous build attempt, including all probes.
    deadline: Option<Instant>,

    /// Keep source identities unambiguous across projects. Older build
    /// checkpoints retain their original filename-based identities.
    source_path_ids: bool,
}

impl CassClient {
    pub(crate) const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Create a new CASS client with default settings
    #[must_use]
    pub fn new() -> Self {
        Self {
            cass_bin: PathBuf::from("cass"),
            enabled: true,
            session_pattern: None,
            since: None,
            data_dir: None,
            fingerprint_cache: None,
            safety: None,
            deadline: None,
            source_path_ids: false,
        }
    }

    /// Create a CASS client with custom binary path
    pub fn with_binary(binary: impl Into<PathBuf>) -> Self {
        Self {
            cass_bin: binary.into(),
            enabled: true,
            session_pattern: None,
            since: None,
            data_dir: None,
            fingerprint_cache: None,
            safety: None,
            deadline: None,
            source_path_ids: false,
        }
    }

    /// Create a CASS client from `CassConfig`, honoring `cass_path`, `auto_detect`, and `session_pattern`.
    #[must_use]
    pub fn from_config(config: &crate::config::CassConfig) -> Self {
        let (cass_bin, enabled) = if let Some(path) = config
            .cass_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            (PathBuf::from(path), true)
        } else if config.auto_detect {
            (PathBuf::from("cass"), true)
        } else {
            (PathBuf::from("cass"), false)
        };
        let session_pattern =
            Some(config.session_pattern.trim().to_string()).filter(|p| !p.is_empty() && p != "*");
        let mut client = Self {
            cass_bin,
            enabled,
            session_pattern,
            since: None,
            data_dir: None,
            fingerprint_cache: None,
            safety: None,
            deadline: None,
            source_path_ids: false,
        };
        if let Ok(dir) = std::env::var("CASS_DATA_DIR") {
            if !dir.trim().is_empty() {
                client = client.with_data_dir(dir);
            }
        }
        client
    }

    /// Create a CASS client from `AppContext`, respecting `CassConfig` (`auto_detect`,
    /// `cass_path`, `session_pattern`) and attaching `SafetyGate` whenever DCG is
    /// installed or explicitly configured (meta_skill-rqg5).
    #[must_use]
    pub fn from_context(ctx: &crate::app::AppContext) -> Self {
        let mut client = Self::from_config(&ctx.config.cass);
        let gate = SafetyGate::from_context(ctx);
        let custom_dcg = ctx.config.safety.dcg_bin != std::path::Path::new("dcg");
        if custom_dcg || gate.status().dcg_version.is_some() {
            client = client.with_safety(gate);
        }
        client
    }

    /// Set a glob pattern to filter session file paths
    #[must_use]
    pub fn with_session_pattern(mut self, pattern: impl Into<String>) -> Self {
        let pat = pattern.into();
        let trimmed = pat.trim();
        self.session_pattern = if trimmed.is_empty() || trimmed == "*" {
            None
        } else {
            Some(trimmed.to_string())
        };
        self
    }

    /// Set a temporal cutoff to filter sessions
    #[must_use]
    pub const fn with_since(mut self, since: Option<chrono::DateTime<chrono::Utc>>) -> Self {
        self.since = since;
        self
    }

    /// Set the CASS data directory
    pub fn with_data_dir(mut self, data_dir: impl Into<PathBuf>) -> Self {
        self.data_dir = Some(data_dir.into());
        self
    }

    /// Set the fingerprint cache for incremental processing
    pub fn with_fingerprint_cache(mut self, cache: FingerprintCache) -> Self {
        self.fingerprint_cache = Some(cache);
        self
    }

    pub fn with_safety(mut self, safety: SafetyGate) -> Self {
        self.safety = Some(safety);
        self
    }

    /// Bound every operation by the same absolute deadline, rather than giving
    /// each search page, availability probe, or export a fresh time allowance.
    #[must_use]
    pub const fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// Identify exported evidence by the exact catalog path. Search hits keep
    /// their aliases so session marks can be resolved before choosing inputs.
    #[must_use]
    pub(crate) const fn with_source_path_ids(mut self, enabled: bool) -> Self {
        self.source_path_ids = enabled;
        self
    }

    /// Check if CASS is available and responsive
    pub fn is_available(&self) -> bool {
        self.check_available().unwrap_or(false)
    }

    /// Preserve deadline expiration for callers that must distinguish an
    /// interrupted scan from an unavailable binary or an exhausted search.
    fn check_available(&self) -> Result<bool> {
        self.check_deadline()?;
        if !self.enabled {
            return Ok(false);
        }
        let mut cmd = Command::new(&self.cass_bin);
        cmd.arg("--version");
        match self.command_output(&mut cmd) {
            Ok(output) => Ok(output.status.success()),
            Err(error @ MsError::Timeout(_)) => Err(error),
            Err(_) => Ok(false),
        }
    }

    /// Check whether a `SessionMatch` satisfies configured `session_pattern` and `since` filters.
    #[must_use]
    pub fn matches_filters(&self, m: &SessionMatch) -> bool {
        if let Some(ref pattern) = self.session_pattern {
            if !m.path.is_empty() {
                let has_extension = std::path::Path::new(&m.path).extension().is_some();
                // For default "*.jsonl", allow extensionless synthetic IDs in mock environments,
                // but enforce glob matching whenever a file extension or custom pattern is present.
                if has_extension || pattern != "*.jsonl" {
                    if let Ok(glob_pat) = glob::Pattern::new(pattern) {
                        let file_name = std::path::Path::new(&m.path)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or(&m.path);
                        if !glob_pat.matches(&m.path) && !glob_pat.matches(file_name) {
                            return false;
                        }
                    }
                }
            }
        }
        if let Some(cutoff) = self.since {
            if let Some(ref ts_str) = m.timestamp {
                if let Some(ts) = parse_session_timestamp(ts_str) {
                    if ts < cutoff {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Get CASS health status
    pub fn health(&self) -> Result<CassHealth> {
        let output = self.run_command(&["health", "--robot"])?;
        serde_json::from_slice(&output)
            .map_err(|e| MsError::CassUnavailable(format!("Failed to parse health output: {e}")))
    }

    /// Search sessions with the given query
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SessionMatch>> {
        let output =
            self.run_command(&["search", query, "--robot", "--limit", &limit.to_string()])?;

        let results: CassSearchResults = serde_json::from_slice(&output)
            .map_err(|e| MsError::CassUnavailable(format!("Failed to parse search output: {e}")))?;

        let matches = results
            .hits
            .into_iter()
            .map(normalize_match)
            .filter(|m| self.matches_filters(m))
            .collect();
        self.check_deadline()?;
        Ok(matches)
    }

    /// Fetch a full session by its file path.
    ///
    /// cass 0.6.x removed `cass show`; the conversation body is now obtained via
    /// `cass export <path> --format json`, which returns a JSON array of messages.
    ///
    /// CASS may return flattened messages or native Claude and Codex records.
    /// Mining and scoring consume the same normalized messages, tool calls, and
    /// tool results as direct reads of exported session files.
    pub fn get_session(&self, session_path: &str) -> Result<Session> {
        // `--include-tools` makes cass emit the inline `[Tool: …]` markers we
        // reconstruct below; without it some export paths omit them entirely.
        let output = self.run_command(&[
            "export",
            session_path,
            "--format",
            "json",
            "--include-tools",
        ])?;
        let mut session = session_from_export(session_path, &output).map_err(|e| {
            MsError::CassUnavailable(format!("Failed to parse session export: {e}"))
        })?;
        if self.source_path_ids {
            session.id.clone_from(&session.path);
        }
        self.check_deadline()?;
        Ok(session)
    }

    /// Capture the processed revision before exporting. Publication can be
    /// delayed by review or a restart, during which another build may advance it.
    pub(crate) fn export_for_build(&self, path: &str) -> Result<(Session, Option<String>)> {
        let prior = match &self.fingerprint_cache {
            Some(cache) => cache.content_hash(path)?,
            None => None,
        };
        Ok((self.get_session(path)?, prior))
    }

    /// Resolve a stored evidence reference to an exported session.
    ///
    /// Evidence from older builds contains a filename stem, while CASS export
    /// requires the full source path. Search all pages and reject ambiguous
    /// stems rather than quietly attributing a rule to the wrong conversation.
    pub fn resolve_session_reference(&self, session_ref: &str) -> Result<Session> {
        if direct_evidence_path(session_ref) {
            return self.get_session(session_ref);
        }
        let matches = self.find_evidence_paths(&HashSet::from([session_ref]))?;
        match matches.get(session_ref) {
            Some(EvidencePath::Found(path)) => self.get_session(path),
            Some(EvidencePath::Ambiguous) => Err(MsError::CassUnavailable(format!(
                "Evidence session ID {session_ref:?} matches multiple source paths; use an exact session path"
            ))),
            None => Err(MsError::CassUnavailable(format!(
                "Evidence session {session_ref:?} was not found in the CASS index"
            ))),
        }
    }

    /// Scan the catalog once for all requested IDs. Only a complete scan can
    /// establish that a bare ID is unique or missing.
    pub(crate) fn find_evidence_paths(
        &self,
        ids: &HashSet<&str>,
    ) -> Result<HashMap<String, EvidencePath>> {
        let mut matches = HashMap::new();
        if ids.is_empty() {
            return Ok(matches);
        }
        self.visit_catalog(|hit| {
            for key in [hit.session_id.as_str(), session_stem(&hit.path)] {
                if ids.contains(key) {
                    matches
                        .entry(key.to_owned())
                        .and_modify(|prior| {
                            if matches!(prior, EvidencePath::Found(path) if *path != hit.path) {
                                *prior = EvidencePath::Ambiguous;
                            }
                        })
                        .or_insert_with(|| EvidencePath::Found(hit.path.clone()));
                }
            }
        })?;
        Ok(matches)
    }

    /// Retain every catalog identity for each requested path. An alias on a
    /// later page may exclude an otherwise eligible source from positive mining.
    pub(crate) fn selected_source_matches(&self, paths: &[String]) -> Result<Vec<SessionMatch>> {
        let mut selected: HashMap<&str, Vec<SessionMatch>> = paths
            .iter()
            .map(|path| (path.as_str(), Vec::new()))
            .collect();
        let mut eligible = HashSet::new();
        let mut aliases = HashSet::new();
        self.visit_catalog(|mut hit| {
            if let Some(rows) = selected.get_mut(hit.path.as_str()) {
                if self.matches_filters(&hit) {
                    eligible.insert(hit.path.clone());
                }
                if aliases.insert((hit.path.clone(), hit.session_id.clone())) {
                    hit.snippet = None;
                    rows.push(hit);
                }
            }
        })?;
        let mut matches = Vec::new();
        for path in paths {
            if !eligible.contains(path) {
                return Err(MsError::ValidationFailed(format!(
                    "CASS source {path:?} is absent from the catalog or outside the configured filters"
                )));
            }
            if let Some(rows) = selected.remove(path.as_str()) {
                matches.extend(rows);
            }
        }
        Ok(matches)
    }

    fn visit_catalog(&self, mut visit: impl FnMut(SessionMatch)) -> Result<()> {
        let mut cursor = None::<String>;
        let mut seen_cursors = std::collections::HashSet::new();
        let mut hits_seen = 0usize;
        loop {
            let mut args = vec!["search", "*", "--robot", "--robot-meta", "--limit", "100"];
            if let Some(value) = &cursor {
                args.extend(["--cursor", value.as_str()]);
            }
            let output = self.run_command(&args)?;
            let results: CassSearchResults = serde_json::from_slice(&output).map_err(|error| {
                MsError::CassUnavailable(format!("Failed to read CASS source catalog: {error}"))
            })?;
            let returned = results.hits.len();
            hits_seen = hits_seen.saturating_add(returned);
            for hit in results.hits.into_iter().map(normalize_match) {
                self.check_deadline()?;
                visit(hit);
            }
            self.check_deadline()?;
            let has_cursor_metadata = results
                .metadata
                .as_ref()
                .is_some_and(|metadata| metadata.cursor_present);
            let next = results
                .metadata
                .and_then(|metadata| metadata.next_cursor)
                .filter(|value| !value.is_empty());
            match next {
                Some(next) => {
                    if !seen_cursors.insert(next.clone()) {
                        return Err(MsError::CassUnavailable(
                            "CASS catalog search returned a repeated pagination cursor".into(),
                        ));
                    }
                    cursor = Some(next);
                }
                None if !has_cursor_metadata
                    && (results.truncated
                        || results.total_count > hits_seen
                        || returned == 100) =>
                {
                    return Err(MsError::CassUnavailable(
                        "CASS catalog search was truncated without a next cursor".into(),
                    ));
                }
                None => break,
            }
        }
        Ok(())
    }

    /// Expand an inclusive, zero-based normalized message range with context.
    /// Uses the same export normalization as mining, never raw JSONL line numbers.
    pub fn expand_session(
        &self,
        session_ref: &str,
        start_message: usize,
        end_message: usize,
        context_messages: usize,
    ) -> Result<SessionExpanded> {
        self.resolve_session_reference(session_ref)?
            .expand_messages(start_message, end_message, context_messages)
    }

    /// Get the inclusive, zero-based normalized message excerpt used by mining.
    pub fn view_excerpt(
        &self,
        session_ref: &str,
        start_message: usize,
        end_message: usize,
    ) -> Result<String> {
        let expanded = self.expand_session(session_ref, start_message, end_message, 0)?;
        Ok(expanded
            .session
            .messages
            .iter()
            .map(SessionMessage::evidence_text)
            .filter(|content| !content.is_empty())
            .collect::<Vec<_>>()
            .join("\n"))
    }

    /// Incremental scan: only return sessions not seen or changed since last scan
    pub fn incremental_sessions(&self, limit: usize) -> Result<Vec<SessionMatch>> {
        self.incremental_search("*", limit)
    }

    /// Scan pages until enough distinct, unconsumed sessions are found. Search
    /// hashes are not export fingerprints: current CASS omits them altogether.
    /// Re-export known sources before comparing with the bytes committed by a
    /// successful build. Merely discovering a source never consumes it.
    pub(crate) fn incremental_search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SessionMatch>> {
        self.incremental_search_excluding(query, limit, &std::collections::HashSet::new())
    }

    /// Continue a bounded discovery pass without returning sources already
    /// assessed by the current build. Rejected sources remain unconsumed so a
    /// future build can reassess them under different quality settings.
    pub(crate) fn incremental_search_excluding(
        &self,
        query: &str,
        limit: usize,
        excluded_paths: &std::collections::HashSet<String>,
    ) -> Result<Vec<SessionMatch>> {
        Ok(self
            .source_matches(query, limit, excluded_paths, SourceScan::Changed)?
            .matches)
    }

    /// Marked builds must see aliases on later pages and in supplemental
    /// queries before deciding whether a transcript may be opened at all.
    pub(crate) fn source_matches(
        &self,
        query: &str,
        limit: usize,
        excluded_paths: &std::collections::HashSet<String>,
        mode: SourceScan,
    ) -> Result<SourceBatch> {
        self.scan_source_matches(query, limit, excluded_paths, mode, |_| false)
    }

    /// Fill a guided selection with distinct eligible sources, without opening
    /// transcripts. Retain all observed aliases so a later exclusion can still
    /// invalidate an earlier hit for the same path.
    pub(crate) fn topic_sources_excluding(
        &self,
        query: &str,
        limit: usize,
        excluded_paths: &std::collections::HashSet<String>,
        is_excluded: impl FnMut(&SessionMatch) -> bool,
    ) -> Result<SourceBatch> {
        self.scan_source_matches(query, limit, excluded_paths, SourceScan::Topic, is_excluded)
    }

    fn scan_source_matches(
        &self,
        query: &str,
        limit: usize,
        excluded_paths: &std::collections::HashSet<String>,
        mode: SourceScan,
        mut is_excluded: impl FnMut(&SessionMatch) -> bool,
    ) -> Result<SourceBatch> {
        let metadata_only = mode != SourceScan::Changed;
        if limit == 0 {
            return Ok(SourceBatch {
                matches: Vec::new(),
                may_have_more: false,
            });
        }
        let page_limit = limit.min(100);
        let page_size = page_limit.to_string();
        let mut cursor = None::<String>;
        let mut seen_cursors = std::collections::HashSet::new();
        let mut seen_paths = std::collections::HashSet::new();
        let mut ineligible_paths = std::collections::HashSet::new();
        let mut hits_seen = 0usize;
        let mut delta = Vec::new();
        loop {
            let mut args = vec![
                "search",
                query,
                "--robot",
                "--robot-meta",
                "--limit",
                &page_size,
            ];
            if let Some(value) = &cursor {
                args.extend(["--cursor", value.as_str()]);
            }
            let output = self.run_command(&args)?;
            let results: CassSearchResults = serde_json::from_slice(&output).map_err(|error| {
                MsError::CassUnavailable(format!(
                    "Failed to parse incremental search output: {error}"
                ))
            })?;
            let returned = results.hits.len();
            hits_seen = hits_seen.saturating_add(returned);
            let has_metadata = results
                .metadata
                .as_ref()
                .is_some_and(|metadata| metadata.cursor_present);
            let next_cursor = results
                .metadata
                .and_then(|metadata| metadata.next_cursor)
                .filter(|value| !value.is_empty());
            for mut matched in results.hits.into_iter().map(normalize_match) {
                self.check_deadline()?;
                if !self.matches_filters(&matched) {
                    continue;
                }
                if excluded_paths.contains(&matched.path) {
                    // Guided refills still need a newly observed negative alias
                    // for an assessed source, without counting it as new capacity.
                    // Other scans pass an always-false predicate and keep their
                    // existing exclusion behavior.
                    if metadata_only && is_excluded(&matched) {
                        delta.push(matched);
                    }
                    continue;
                }
                if metadata_only {
                    seen_paths.insert(matched.path.clone());
                    if is_excluded(&matched) {
                        ineligible_paths.insert(matched.path.clone());
                    }
                    delta.push(matched);
                    continue;
                }
                if !seen_paths.insert(matched.path.clone()) || !self.source_changed(&mut matched)? {
                    continue;
                }
                delta.push(matched);
                if delta.len() == limit {
                    self.check_deadline()?;
                    return Ok(SourceBatch {
                        matches: delta,
                        may_have_more: true,
                    });
                }
            }
            self.check_deadline()?;
            // Finish this page so a later hit for the same path can still supply
            // a stronger mark. Further pages belong to the next discovery window.
            let uncertain_end = !has_metadata
                && (results.truncated || results.total_count > hits_seen || returned == page_limit);
            if metadata_only && seen_paths.len() - ineligible_paths.len() >= limit {
                return Ok(SourceBatch {
                    matches: delta,
                    may_have_more: next_cursor.is_some() || uncertain_end,
                });
            }
            match next_cursor {
                Some(next) => {
                    if !seen_cursors.insert(next.clone()) {
                        return Err(MsError::CassUnavailable(
                            "CASS incremental search returned a repeated pagination cursor".into(),
                        ));
                    }
                    cursor = Some(next);
                }
                // An explicit terminal cursor wins over a total-count estimate.
                // Without metadata a full/clamped page cannot prove exhaustion.
                None if uncertain_end && mode == SourceScan::Topic && !delta.is_empty() => {
                    // Legacy search may fill a page with several hits from one
                    // source. Let quality assessment use those hits. If it asks
                    // for more, their paths are excluded and truncation surfaces.
                    return Ok(SourceBatch {
                        matches: delta,
                        may_have_more: true,
                    });
                }
                None if uncertain_end => {
                    return Err(MsError::CassUnavailable(
                        "CASS incremental search was truncated without a next cursor".into(),
                    ));
                }
                None => {
                    return Ok(SourceBatch {
                        matches: delta,
                        may_have_more: false,
                    });
                }
            }
        }
    }

    /// Search-result hashes are not export fingerprints. Compare the bytes
    /// for this exact path only after its eligibility has been established.
    pub(crate) fn source_changed(&self, matched: &mut SessionMatch) -> Result<bool> {
        if let Some(cache) = &self.fingerprint_cache
            && let Some(previous) = cache.content_hash(&matched.path)?
        {
            let source = self.get_session(&matched.path)?;
            if source.content_hash == previous {
                return Ok(false);
            }
            matched.content_hash = Some(source.content_hash);
        }
        Ok(true)
    }

    /// Update the cache after processing this exact source path successfully.
    pub fn mark_session_processed(&self, source_path: &str, content_hash: &str) -> Result<()> {
        if let Some(cache) = &self.fingerprint_cache {
            cache.update(source_path, content_hash)?;
        }
        Ok(())
    }

    /// Get CASS capabilities and schema information
    pub fn capabilities(&self) -> Result<CassCapabilities> {
        let output = self.run_command(&["capabilities", "--robot"])?;
        serde_json::from_slice(&output)
            .map_err(|e| MsError::CassUnavailable(format!("Failed to parse capabilities: {e}")))
    }

    /// Get lightweight session metadata.
    ///
    /// cass 0.6.x removed `cass metadata`, so this derives what it can from the
    /// exported conversation (currently the message count).
    pub fn session_metadata(&self, session_path: &str) -> Result<SessionMetadata> {
        let session = self.get_session(session_path)?;
        Ok(SessionMetadata {
            message_count: session.messages.len(),
            ..SessionMetadata::default()
        })
    }

    /// Run a CASS command and return stdout
    fn run_command(&self, args: &[&str]) -> Result<Vec<u8>> {
        if !self.check_available()? {
            return Err(MsError::CassUnavailable(
                "CASS binary not found or not executable".into(),
            ));
        }

        let mut cmd = Command::new(&self.cass_bin);
        cmd.args(args);

        // Add data directory if set
        if let Some(ref data_dir) = self.data_dir {
            cmd.args(["--data-dir", &data_dir.to_string_lossy()]);
        }

        let output = self.command_output(&mut cmd)?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let exit_code = output.status.code().unwrap_or(-1);

            // Classify errors
            return Err(classify_cass_error(exit_code, &stderr));
        }

        Ok(output.stdout)
    }

    fn check_deadline(&self) -> Result<()> {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(MsError::Timeout(
                "CASS operation exceeded the autonomous build duration".into(),
            ));
        }
        Ok(())
    }

    fn command_output(&self, command: &mut Command) -> Result<Output> {
        self.check_deadline()?;
        if let Some(gate) = self.safety.as_ref() {
            gate.enforce_until(&command_string(command), None, self.deadline)?;
        }
        self.check_deadline()?;
        let output = if let Some(deadline) = self.deadline {
            // CASS returns complete JSON documents. Preserve their full output;
            // truncating a response would corrupt exports and fingerprints.
            crate::utils::process::output_until(command, deadline, usize::MAX)?
        } else {
            let mut attempts = 0u8;
            loop {
                match command.output() {
                    Ok(output) => break output,
                    Err(err)
                        if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 5 =>
                    {
                        attempts += 1;
                        std::thread::sleep(std::time::Duration::from_millis(
                            10 * u64::from(attempts),
                        ));
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        };
        self.check_deadline()?;
        Ok(output)
    }
}

fn command_string(cmd: &Command) -> String {
    let program = cmd.get_program().to_string_lossy().to_string();
    let args = cmd
        .get_args()
        .map(|arg| {
            let s = arg.to_string_lossy();
            if s.chars()
                .any(|c| c.is_whitespace() || "()[]{}$|&;<>`'\"*?!".contains(c))
            {
                format!("'{}'", s.replace('\'', "'\\''"))
            } else {
                s.to_string()
            }
        })
        .collect::<Vec<_>>();
    if args.is_empty() {
        program
    } else {
        format!("{program} {}", args.join(" "))
    }
}

impl Default for CassClient {
    fn default() -> Self {
        Self::new()
    }
}

/// Parse a session timestamp string (RFC3339, YYYY-MM-DD, or epoch milliseconds/seconds).
pub fn parse_session_timestamp(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let trimmed = raw.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return date
            .and_hms_opt(0, 0, 0)
            .map(|dt| chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(dt, chrono::Utc));
    }
    if let Ok(num) = trimmed.parse::<i64>() {
        if num > 1_000_000_000_000 {
            return chrono::DateTime::from_timestamp_millis(num);
        } else if num > 0 {
            return chrono::DateTime::from_timestamp(num, 0);
        }
    }
    None
}

/// Classify CASS errors into actionable categories
fn classify_cass_error(exit_code: i32, stderr: &str) -> MsError {
    let stderr_lower = stderr.to_lowercase();

    // Not found errors (exit code 2 or specific messages)
    if exit_code == 2 || stderr_lower.contains("not found") || stderr_lower.contains("no such") {
        return MsError::SkillNotFound(stderr.to_string());
    }

    // Database/IO errors (transient, retriable)
    if stderr_lower.contains("database") || stderr_lower.contains("locked") {
        return MsError::TransactionFailed(stderr.to_string());
    }

    // Mining/extraction failures
    if stderr_lower.contains("mining") || stderr_lower.contains("extract") {
        return MsError::MiningFailed(stderr.to_string());
    }

    // Default: CASS unavailable/generic error
    MsError::CassUnavailable(format!("CASS command failed (exit {exit_code}): {stderr}"))
}

/// Derive a stable session id from a session file path: the file stem
/// (e.g. `/…/<uuid>.jsonl` → `<uuid>`).
pub(crate) fn session_id_from_path(path: &str) -> String {
    session_stem(path).to_owned()
}

fn session_stem(path: &str) -> &str {
    std::path::Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
}

/// Fill in fields cass 0.6.x no longer emits (currently the derived `session_id`).
fn normalize_match(mut m: SessionMatch) -> SessionMatch {
    if m.session_id.is_empty() {
        m.session_id = session_id_from_path(&m.path);
    }
    m
}

/// SHA-256 of the raw export bytes, used as a change-detection fingerprint
/// (cass 0.6.x no longer emits a `content_hash`).
fn content_hash_of(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Deserialize an optional timestamp that cass may emit as an epoch-ms integer
/// (`created_at`) or a string, into `Option<String>`.
fn de_opt_timestamp<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::String(s) => Some(s),
        _ => None,
    })
}

/// Construct the same indexed session from a CASS export or a native JSONL
/// rollout. Keep the raw-byte fingerprint shared with the incremental cache.
pub(super) fn session_from_export(
    session_path: &str,
    output: &[u8],
) -> serde_json::Result<Session> {
    use serde::de::Error;
    use serde_json::Value;

    let first = output.iter().find(|byte| !byte.is_ascii_whitespace());
    let mut records = match first {
        Some(b'[') => serde_json::from_slice::<Vec<Value>>(output)?,
        Some(b'{') => serde_json::Deserializer::from_slice(output)
            .into_iter::<Value>()
            .collect::<serde_json::Result<Vec<_>>>()?,
        _ => {
            return Err(serde_json::Error::custom(
                "expected a session record or array",
            ));
        }
    };
    // Some exported chats wrap the entire conversation in a single object.
    // Never treat a nested "messages" argument inside an actual turn as one.
    if let [envelope] = records.as_mut_slice()
        && envelope.get("role").is_none()
        && envelope.get("type").is_none()
        && let Some(Value::Array(turns)) = envelope.get_mut("messages")
    {
        records = std::mem::take(turns);
    }
    if !records.is_empty()
        && !records.iter().any(|record| {
            ["type", "role", "content", "tool_calls", "tool_results"]
                .iter()
                .any(|field| record.get(*field).is_some())
        })
    {
        return Err(serde_json::Error::custom("unrecognized session record"));
    }
    let mut messages = normalize_export_records(records);
    // cass export does not emit a per-message index; assign positional indices
    // so downstream consumers that key on `SessionMessage::index`
    // (e.g. mining taint tracking) get stable, distinct values.
    for (i, message) in messages.iter_mut().enumerate() {
        message.index = i;
    }
    Ok(Session {
        id: session_id_from_path(session_path),
        path: session_path.to_string(),
        messages,
        metadata: SessionMetadata::default(),
        content_hash: content_hash_of(output),
    })
}

/// Normalize a `cass export --format json` payload into [`SessionMessage`]s.
///
/// Supported payloads include these agent and CASS record shapes:
///
/// - the flat array some cass 0.6.x paths emit: `{role, content, timestamp,
///   author}` objects with tool activity rendered as inline `[Tool: …]`
///   markers inside `content`;
/// - the raw Claude Code JSONL records, verbatim (observed on cass
///   0.6.24/0.6.25): `{type: "user"|"assistant", message: {role, content}}`
///   interleaved with non-message records (`attachment`, `mode`,
///   `last-prompt`, `permission-mode`, …), where `message.content` is either
///   a plain string or an array of `text` / `thinking` / `tool_use` /
///   `tool_result` blocks.
///
/// The old decode path deserialized the raw shape "successfully" into
/// messages with empty `role`/`content` — every [`SessionMessage`] field is
/// `#[serde(default)]` — so the quality scorer had literally nothing to
/// score. That is why every session came out at exactly 0% with zero
/// patterns, and why the 096f071 marker fix could never fire.
///
/// Native Codex rollouts use `response_item` envelopes. Their `event_msg`
/// mirrors and reasoning records do not contribute additional observations.
///
/// Flat recordings can also store tool calls as separate turns or as
/// nested function objects with JSON-encoded arguments. Decode each sibling
/// independently so one malformed invocation cannot erase other evidence.
fn normalize_export_records(records: Vec<serde_json::Value>) -> Vec<SessionMessage> {
    use serde_json::Value;

    let mut messages = Vec::with_capacity(records.len());
    for record in records {
        let kind = record.get("type").and_then(Value::as_str);
        let message = match kind {
            Some(
                "response_item"
                | "function_call"
                | "function_call_output"
                | "custom_tool_call"
                | "custom_tool_call_output",
            ) => {
                let payload = if kind == Some("response_item") {
                    record.get("payload")
                } else {
                    Some(&record)
                };
                if let Some(message) = payload.and_then(codex_response_message) {
                    messages.push(message);
                }
                continue;
            }
            Some("user" | "assistant") => record.get("message").unwrap_or(&record),
            Some("message" | "tool_use" | "tool_result" | "tool") | None if record.is_object() => {
                &record
            }
            // Raw metadata, mirrored event_msg events, and reasoning records.
            _ => continue,
        };
        let mut role = message
            .get("role")
            .and_then(Value::as_str)
            .or(kind)
            .unwrap_or_default();
        if kind == Some("message") && !matches!(role, "assistant" | "user" | "tool" | "function") {
            continue;
        }

        let mut content_parts: Vec<String> = Vec::new();
        let mut tool_calls: Vec<_> = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(structured_call)
            .collect();
        let mut tool_results: Vec<_> = message
            .get("tool_results")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|result| result.is_object())
            .map(structured_result)
            .collect();
        if role == "tool_use" {
            if tool_calls.is_empty() {
                tool_calls.extend(structured_call(message));
            }
            role = "assistant";
        }
        let standalone_result =
            matches!(role, "tool_result" | "tool" | "function") && tool_results.is_empty();
        if standalone_result {
            tool_results.push(structured_result(message));
        }
        match message.get("content").filter(|_| !standalone_result) {
            Some(serde_json::Value::String(text)) => {
                if !text.is_empty() {
                    content_parts.push(text.clone());
                }
            }
            Some(serde_json::Value::Array(blocks)) => {
                for block in blocks {
                    match block.get("type").and_then(serde_json::Value::as_str) {
                        Some("text" | "input_text" | "output_text") => {
                            if let Some(text) =
                                block.get("text").and_then(serde_json::Value::as_str)
                            {
                                if !text.is_empty() {
                                    content_parts.push(text.to_string());
                                }
                            }
                        }
                        // Model-internal reasoning: the miner and scorer key on
                        // user-visible content and structured tool activity, so
                        // thinking would only dilute their signals.
                        Some("thinking") => {}
                        Some("tool_use") => tool_calls.extend(structured_call(block)),
                        Some("tool_result") => tool_results.push(structured_result(block)),
                        _ => {}
                    }
                }
            }
            _ => {}
        }

        // A raw record that yielded neither content nor tool activity (e.g. a
        // thinking-only turn) contributes nothing to score or mine.
        // Retain flat positions even for null role/content, as old evidence
        // points to these positional indices.
        if kind.is_some()
            && content_parts.is_empty()
            && tool_calls.is_empty()
            && tool_results.is_empty()
        {
            continue;
        }
        if !tool_results.is_empty() && content_parts.is_empty() && tool_calls.is_empty() {
            // Claude transports tool replies inside user turns. An empty
            // user reply would incorrectly score as session abandonment.
            role = "tool";
        }
        let content = content_parts.join("\n");
        if tool_calls.is_empty() && role == "assistant" && kind != Some("message") {
            tool_calls = parse_inline_tool_markers(&content, messages.len());
        }
        messages.push(SessionMessage {
            index: 0, // positional indices are assigned by the caller
            role: role.to_string(),
            content,
            tool_calls,
            tool_results,
        });
    }
    messages
}

fn structured_call(call: &serde_json::Value) -> Option<ToolCall> {
    use serde_json::Value;
    let function = call.get("function").unwrap_or(call);
    let name = function
        .get("name")
        .or_else(|| function.get("tool"))?
        .as_str()?
        .trim();
    if name.is_empty() {
        return None;
    }
    let id = call
        .get("call_id")
        .or_else(|| call.get("tool_call_id"))
        .or_else(|| call.get("tool_use_id"))
        .or_else(|| call.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let raw = function
        .get("arguments")
        .or_else(|| function.get("parameters"))
        .or_else(|| function.get("input"));
    let mut arguments = structured_arguments(raw);
    // Normalize the compact CASS file/edit vocabulary for every consumer,
    // including workflow steps and before/after refactor extraction.
    if matches!(
        name.to_ascii_lowercase().as_str(),
        "read" | "edit" | "write" | "notebookedit"
    ) && let Some(fields) = arguments.as_object_mut()
    {
        for (short, canonical) in [
            ("file", "file_path"),
            ("old", "old_string"),
            ("new", "new_string"),
        ] {
            if !fields.contains_key(canonical)
                && let Some(value) = fields.remove(short)
            {
                fields.insert(canonical.into(), value);
            }
        }
    }
    Some(ToolCall {
        id,
        name: name.into(),
        arguments,
    })
}

fn structured_arguments(raw: Option<&serde_json::Value>) -> serde_json::Value {
    use serde_json::Value;
    match raw {
        Some(Value::String(encoded)) => serde_json::from_str::<Value>(encoded).ok(),
        Some(object @ Value::Object(_)) => Some(object.clone()),
        _ => None,
    }
    .filter(Value::is_object)
    .unwrap_or(Value::Null)
}

fn structured_result(result: &serde_json::Value) -> ToolResult {
    use serde_json::Value;
    let tool_call_id = result
        .get("tool_call_id")
        .or_else(|| result.get("tool_use_id"))
        .or_else(|| result.get("call_id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let content =
        stringify_tool_result_content(result.get("content").or_else(|| result.get("output")));
    let exit_code = result.get("exit_code").and_then(Value::as_i64);
    let is_error = result.get("is_error").and_then(Value::as_bool) == Some(true)
        || exit_code.is_some_and(|code| code != 0)
        || process_status(&content) == Some(InvocationOutcome::Failed);
    let mut result = ToolResult {
        tool_call_id,
        content,
        is_error,
    };
    // A zero exit code is affirmative evidence for a retry, unlike an
    // absent is_error flag. Retain it in the same header as shell exports.
    if exit_code == Some(0) && result.observed_outcome().is_none() {
        result.content.insert_str(0, "Exit code: 0\n");
    }
    result
}

/// Native Codex rollouts interleave response items with mirrored event_msg
/// notifications. Response items alone carry ordered messages and call IDs.
fn codex_response_message(payload: &serde_json::Value) -> Option<SessionMessage> {
    use serde_json::Value;

    let mut message = SessionMessage {
        index: 0,
        role: String::new(),
        content: String::new(),
        tool_calls: Vec::new(),
        tool_results: Vec::new(),
    };
    match payload.get("type")?.as_str()? {
        "message" => {
            let role = payload.get("role")?.as_str()?;
            if !matches!(role, "user" | "assistant") {
                return None;
            }
            message.role = role.to_string();
            message.content = codex_visible_text(payload.get("content")?);
            if message.content.is_empty() {
                return None;
            }
        }
        kind @ ("function_call" | "custom_tool_call") => {
            let name = payload.get("name")?.as_str()?.trim();
            let id = payload.get("call_id")?.as_str()?.trim();
            if name.is_empty() || id.is_empty() {
                return None;
            }
            let namespace = payload
                .get("namespace")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty());
            let name = match namespace {
                Some(namespace) if !name.starts_with(&format!("{namespace}.")) => {
                    format!("{namespace}.{name}")
                }
                _ => name.to_string(),
            };
            let arguments = if kind == "custom_tool_call" {
                // Codex custom tools receive raw text. Keep the patch intact
                // for evidence, secret redaction and injection screening.
                if !matches!(name.as_str(), "apply_patch" | "functions.apply_patch") {
                    return None;
                }
                if payload
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s != "completed")
                {
                    Value::Null
                } else {
                    serde_json::json!({"input":payload.get("input")?.as_str()?})
                }
            } else {
                structured_arguments(payload.get("arguments"))
            };
            message.role = "assistant".to_string();
            message.tool_calls.push(ToolCall {
                id: id.to_string(),
                name,
                arguments,
            });
        }
        kind @ ("function_call_output" | "custom_tool_call_output") => {
            let id = payload.get("call_id")?.as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            message.role = "tool".to_string();
            let output = payload.get("output")?;
            let content = if kind == "custom_tool_call_output" || output.is_object() {
                stringify_tool_result_content(Some(output))
            } else {
                codex_visible_text(output)
            };
            message.tool_results.push(ToolResult {
                tool_call_id: id.to_string(),
                is_error: process_status(&content) == Some(InvocationOutcome::Failed)
                    || payload.get("is_error").and_then(Value::as_bool) == Some(true)
                    || payload
                        .get("exit_code")
                        .and_then(Value::as_i64)
                        .is_some_and(|code| code != 0)
                    || payload
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s != "completed"),
                content,
            });
        }
        _ => return None,
    }
    Some(message)
}

fn codex_visible_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter(|part| {
                matches!(
                    part.get("type").and_then(serde_json::Value::as_str),
                    Some("input_text" | "output_text")
                )
            })
            .filter_map(|part| part.get("text")?.as_str())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Render a raw `tool_result` block's `content` — a plain string, an array of
/// `{type: "text", text}` blocks, or occasionally something else — as the flat
/// string [`ToolResult::content`] expects.
fn stringify_tool_result_content(content: Option<&serde_json::Value>) -> String {
    match content {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| {
                matches!(
                    block.get("type").and_then(serde_json::Value::as_str),
                    None | Some("text" | "input_text" | "output_text")
                )
            })
            .filter_map(|block| {
                block
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// Reconstruct structured [`ToolCall`]s from cass's inline `[Tool: …]` markers.
///
/// cass 0.6.x renders tool invocations as plain-text markers inside a message's
/// `content` instead of structured fields. The two observed shapes are:
/// `[Tool: <Name>]` (name only, e.g. `[Tool: Grep]`) and
/// `[Tool: <Name> - <detail>]`, where `<detail>` is a file path for
/// file-oriented tools (`Read`/`Edit`/`Write`/`NotebookEdit`) and a
/// human-readable description for shell tools (`Bash`/`Shell`/…). A single
/// message may contain several markers.
///
/// Preserve shell details as descriptions, never as executable commands: the
/// raw command is unrecoverable from this export shape. File-oriented details
/// are paths and can be mapped to `file_path`. The recovered tool identity still
/// contributes activity signals to quality scoring and phase detection without
/// manufacturing command recipes from prose. `msg_index` is woven into a
/// synthetic, unique id so taint/evidence tracking sees distinct calls.
fn parse_inline_tool_markers(content: &str, msg_index: usize) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    let mut rest = content;
    let mut seq = 0usize;

    while let Some(start) = rest.find("[Tool:") {
        // Advance past the matched prefix, then find the closing bracket.
        let after_prefix = &rest[start + "[Tool:".len()..];
        let Some(end_rel) = after_prefix.find(']') else {
            break;
        };
        let inner = after_prefix[..end_rel].trim();
        rest = &after_prefix[end_rel + 1..];

        if inner.is_empty() {
            continue;
        }

        // Split "<Name>" or "<Name> - <detail>".
        let (name, detail) = match inner.split_once(" - ") {
            Some((n, d)) => (n.trim(), Some(d.trim())),
            None => (inner, None),
        };
        if name.is_empty() {
            continue;
        }

        let name_lower = name.to_lowercase();
        let arguments = match (name_lower.as_str(), detail) {
            // A description is not command source. Only structured exports may
            // populate command/cmd for executable recipe extraction.
            (name, Some(d)) if is_shell_tool(name) => {
                serde_json::json!({ "description": d })
            }
            // File-oriented tools: the detail is a file path.
            ("read" | "edit" | "write" | "notebookedit" | "multiedit", Some(d)) => {
                serde_json::json!({ "file_path": d })
            }
            // Any other tool with a detail: keep it under a generic key.
            (_, Some(d)) => serde_json::json!({ "detail": d }),
            // Name-only markers (e.g. `[Tool: Grep]`).
            (_, None) => serde_json::json!({}),
        };

        calls.push(ToolCall {
            id: format!("inline_{msg_index}_{seq}"),
            name: name.to_string(),
            arguments,
        });
        seq += 1;
    }

    calls
}

/// Deserialize a message string field (`role`, `content`) that cass may emit as
/// a JSON string or `null` (some messages — e.g. tool-only turns — carry no
/// textual body, and some carry no role). `#[serde(default)]` alone does not
/// cover a present-but-`null` value, which would otherwise fail the whole
/// session export with "invalid type: null, expected a string".
fn de_string_or_null<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

// =============================================================================
// Data Types
// =============================================================================

/// CASS search results wrapper
#[derive(Debug, Clone, Deserialize)]
pub struct CassSearchResults {
    #[serde(alias = "matches")]
    pub hits: Vec<SessionMatch>,
    #[serde(default, alias = "total_matches")]
    pub total_count: usize,
    #[serde(default, alias = "hits_clamped")]
    pub truncated: bool,
    /// Opaque page cursor requested with `--robot-meta`.
    #[serde(default, rename = "_meta")]
    pub metadata: Option<CassSearchMetadata>,
}

#[derive(Debug, Clone)]
pub struct CassSearchMetadata {
    pub next_cursor: Option<String>,
    /// Only an explicitly returned cursor field can establish exhaustion.
    /// Other robot metadata may be present even when pagination is unavailable.
    pub cursor_present: bool,
}

impl<'de> Deserialize<'de> for CassSearchMetadata {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let mut fields = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        let cursor = fields.remove("next_cursor");
        let cursor_present = cursor.is_some();
        let next_cursor = cursor
            .map(serde_json::from_value::<Option<String>>)
            .transpose()
            .map_err(serde::de::Error::custom)?
            .flatten();
        Ok(Self {
            next_cursor,
            cursor_present,
        })
    }
}

/// A match from CASS search.
///
/// cass 0.6.x emits hits as `{ source_path, score, snippet, workspace, created_at, … }`
/// with no `session_id`. We alias the renamed fields, default everything optional, and
/// derive `session_id` from the path in [`CassClient::search`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMatch {
    /// Session ID. Not emitted by cass 0.6.x — derived from `path` after parsing.
    #[serde(default)]
    pub session_id: String,

    /// Path to session file (cass 0.6.x: `source_path`).
    #[serde(default, alias = "source_path")]
    pub path: String,

    /// Relevance score
    #[serde(default)]
    pub score: f32,

    /// Preview snippet
    #[serde(default)]
    pub snippet: Option<String>,

    /// Content hash for change detection. Not emitted by cass 0.6.x.
    #[serde(default)]
    pub content_hash: Option<String>,

    /// Project / workspace associated with the session (cass 0.6.x: `workspace`).
    #[serde(default, alias = "workspace")]
    pub project: Option<String>,

    /// Session timestamp. cass 0.6.x emits epoch-ms `created_at`; coerced to a string.
    #[serde(default, alias = "created_at", deserialize_with = "de_opt_timestamp")]
    pub timestamp: Option<String>,
}

impl SessionMatch {
    /// CASS search IDs can differ from the file-stem identity returned by export.
    pub(crate) fn source_keys(&self) -> [&str; 3] {
        [&self.session_id, &self.path, session_stem(&self.path)]
    }
}

/// Each search row can name the same export differently. Resolve marks across
/// all matching rows before selecting or fetching the first row for a path.
pub(crate) fn marked_source_paths(
    hits: &[SessionMatch],
    is_marked: impl Fn(&str) -> bool,
) -> std::collections::HashSet<String> {
    hits.iter()
        .filter(|hit| hit.source_keys().into_iter().any(&is_marked))
        .map(|hit| hit.path.clone())
        .collect()
}

/// Full session content
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub path: String,
    pub messages: Vec<SessionMessage>,
    pub metadata: SessionMetadata,
    pub content_hash: String,
}

impl Session {
    /// Select source messages without changing their original positional indices.
    /// Refuse stale or inverted evidence ranges instead of silently showing an
    /// unrelated prefix or the entire conversation.
    pub fn expand_messages(
        &self,
        start: usize,
        end: usize,
        context: usize,
    ) -> Result<SessionExpanded> {
        if start > end || end >= self.messages.len() {
            return Err(MsError::ValidationFailed(format!(
                "evidence range {start}-{end} is outside session {:?} ({} messages)",
                self.id,
                self.messages.len()
            )));
        }
        let after_start = end + 1;
        Ok(SessionExpanded {
            session: Self {
                id: self.id.clone(),
                path: self.path.clone(),
                messages: self.messages[start..=end].to_vec(),
                metadata: self.metadata.clone(),
                content_hash: self.content_hash.clone(),
            },
            context_before: self.messages[start.saturating_sub(context)..start].to_vec(),
            context_after: self.messages
                [after_start..after_start.saturating_add(context).min(self.messages.len())]
                .to_vec(),
        })
    }
}

/// A message within a session
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMessage {
    #[serde(default)]
    pub index: usize,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub role: String,
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub content: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub tool_results: Vec<ToolResult>,
}

impl SessionMessage {
    /// Render source evidence, including structured commands and tool results
    /// that native agent exports keep outside their prose content. Callers
    /// exposing this text must apply the same redaction as mined excerpts.
    pub fn evidence_text(&self) -> String {
        let mut parts = Vec::new();
        if !self.content.trim().is_empty() {
            parts.push(self.content.clone());
        }
        for call in &self.tool_calls {
            parts.push(format!("[Tool: {}]\n{}", call.name, call.arguments));
        }
        for result in &self.tool_results {
            parts.push(format!(
                "[Tool result{}: {}]\n{}",
                if result.is_error { " (error)" } else { "" },
                result.tool_call_id,
                result.content
            ));
        }
        parts.join("\n")
    }
}

/// Tool call within a message
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// Shell tool names emitted by supported agents in CASS exports.
pub(crate) fn is_shell_tool(name: &str) -> bool {
    [
        "bash",
        "shell",
        "command",
        "terminal",
        "exec",
        "exec_command",
        "functions.exec_command",
    ]
    .iter()
    .any(|known| name.eq_ignore_ascii_case(known))
}

impl ToolCall {
    pub(crate) fn is_stdin(&self) -> bool {
        matches!(self.name.as_str(), "write_stdin" | "functions.write_stdin")
    }

    pub(super) fn is_patch(&self) -> bool {
        matches!(self.name.as_str(), "apply_patch" | "functions.apply_patch")
    }

    /// Decode only top-level patch directives. Lines in diff hunks are
    /// prefixed with a space, '+' or '-' and never establish file targets.
    fn patch_targets(&self) -> Option<Vec<(&'static str, &str)>> {
        let input = self
            .arguments
            .get("input")
            .or_else(|| self.arguments.get("patch"))?
            .as_str()?;
        let mut lines = input.trim().lines().peekable();
        if lines.next()? != "*** Begin Patch" || lines.next_back()? != "*** End Patch" {
            return None;
        }
        let mut targets = Vec::new();
        while let Some(line) = lines.next() {
            if !line.starts_with("*** ") || line == "*** End of File" {
                continue;
            }
            let (op, path) = if let Some(path) = line.strip_prefix("*** Update File: ") {
                if let Some(dest) = lines.peek().and_then(|s| s.strip_prefix("*** Move to: ")) {
                    lines.next();
                    ("M", dest)
                } else {
                    ("M", path)
                }
            } else if let Some(path) = line.strip_prefix("*** Add File: ") {
                ("A", path)
            } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
                ("D", path)
            } else {
                return None;
            };
            let path = path.trim();
            if path.is_empty() || path.chars().any(char::is_control) {
                return None;
            }
            targets.push((op, path));
        }
        (!targets.is_empty()).then_some(targets)
    }

    pub(super) fn patch_actions(&self) -> Vec<String> {
        self.patch_targets()
            .into_iter()
            .flatten()
            .map(|(op, path)| match op {
                "A" => format!("Add: {path}"),
                "D" => format!("Delete: {path}"),
                _ => format!("Edit: {path}"),
            })
            .collect()
    }

    /// Only structured invocation arguments are executable evidence. A display
    /// description from an inline marker cannot reconstruct the original command.
    pub(crate) fn shell_command(&self) -> Option<&str> {
        if !is_shell_tool(&self.name) {
            return None;
        }
        self.arguments
            .get("command")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                self.arguments
                    .get("cmd")
                    .and_then(serde_json::Value::as_str)
            })
    }
}

/// Tool result within a message
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    #[serde(default)]
    pub tool_call_id: String,
    pub content: String,
    #[serde(default)]
    pub is_error: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InvocationOutcome {
    Running(Option<u64>),
    Failed,
    Succeeded,
}

impl InvocationOutcome {
    fn from_exit_code(code: i64) -> Self {
        if code == 0 {
            Self::Succeeded
        } else {
            Self::Failed
        }
    }
}

fn process_id(value: &serde_json::Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

/// Codex records process status in a short envelope, before the command's
/// stdout. Never search stdout for status lines (it can contain copied logs).
pub(crate) fn process_status(content: &str) -> Option<InvocationOutcome> {
    if content.starts_with('{') {
        let envelope: serde_json::Value = serde_json::from_str(content).ok()?;
        envelope.get("output")?.as_str()?;
        if let Some(code) = envelope
            .pointer("/metadata/exit_code")
            .and_then(serde_json::Value::as_i64)
        {
            return Some(InvocationOutcome::from_exit_code(code));
        }
        return envelope
            .pointer("/metadata/session_id")
            .filter(|id| !id.is_null())
            .map(|id| InvocationOutcome::Running(process_id(id)));
    }
    for line in content.lines().take(6).map(str::trim) {
        if let Some(id) = line.strip_prefix("Process running with session ID ") {
            return Some(InvocationOutcome::Running(id.trim().parse().ok()));
        }
        if let Some(code) = line
            .strip_prefix("Process exited with code ")
            .or_else(|| line.strip_prefix("Exit code: "))
        {
            return code
                .trim()
                .parse()
                .ok()
                .map(InvocationOutcome::from_exit_code);
        }
        if !line.is_empty() && !line.starts_with("Chunk ID: ") && !line.starts_with("Wall time: ") {
            break;
        }
    }
    None
}

impl ToolResult {
    /// A completed call merely records the model's request. Require the
    /// patch tool's own success receipt for the same set of operations.
    fn confirms_patch(&self, call: &ToolCall) -> bool {
        if self.is_error
            || matches!(
                process_status(&self.content),
                Some(InvocationOutcome::Failed | InvocationOutcome::Running(_))
            )
        {
            return false;
        }
        let Some(expected) = call.patch_targets() else {
            return false;
        };
        let envelope = serde_json::from_str::<serde_json::Value>(&self.content).ok();
        let output = envelope
            .as_ref()
            .and_then(|value| value.get("output")?.as_str())
            .unwrap_or(&self.content);
        let mut lines = output.trim().lines();
        if lines.next() != Some("Success. Updated the following files:") {
            return false;
        }
        let mut remaining = expected.iter().copied().collect::<HashSet<_>>();
        remaining.len() == expected.len()
            && lines.all(|line| line.split_once(' ').is_some_and(|op| remaining.remove(&op)))
            && remaining.is_empty()
    }

    /// A missing result, arbitrary tool text, or "0 failed" is not a
    /// confirmed failure. Conversely, absence of is_error alone does not
    /// establish that an asynchronous command finished successfully.
    pub(crate) fn observed_outcome(&self) -> Option<InvocationOutcome> {
        if self.is_error {
            return Some(InvocationOutcome::Failed);
        }
        let status = process_status(&self.content);
        if matches!(
            status,
            Some(InvocationOutcome::Failed | InvocationOutcome::Running(_))
        ) {
            return status;
        }
        if let Some(passed) = super::quality::test_tool_outcome(&self.content, false) {
            return Some(if passed {
                InvocationOutcome::Succeeded
            } else {
                InvocationOutcome::Failed
            });
        }
        let first = self
            .content
            .lines()
            .next()?
            .trim_start()
            .to_ascii_lowercase();
        if ["error:", "error[", "fatal:", "panic:", "exception:"]
            .iter()
            .any(|label| first.starts_with(label))
        {
            return Some(InvocationOutcome::Failed);
        }
        status
    }
}

/// A process may outlive its launch call. Codex returns each subsequent
/// chunk on a new call ID. Associate read-only polls with the unique shell
/// launch that was running when the poll began, never just the last command.
#[derive(Default)]
struct ShellProcesses<'a> {
    active: HashMap<u64, Option<&'a str>>,
    polls: HashMap<&'a str, (u64, &'a str)>,
}

impl<'a> ShellProcesses<'a> {
    fn launch(&mut self, session: u64, id: &'a str) {
        let owner = self.active.entry(session).or_insert(Some(id));
        if *owner != Some(id) {
            // Two outstanding launches claim the same process. No future
            // poll can reliably distinguish them.
            *owner = None;
        }
    }

    fn start_poll(&mut self, call: &'a ToolCall, unique: bool) {
        let Some(session) = call.arguments.get("session_id").and_then(process_id) else {
            return;
        };
        if call
            .arguments
            .get("chars")
            .is_some_and(|chars| chars.as_str() != Some(""))
        {
            // Input changes the operation. Replaying the original command
            // alone would not reproduce its result, even after another poll.
            self.active.remove(&session);
        } else if unique && let Some(&Some(id)) = self.active.get(&session) {
            self.polls.insert(&call.id, (session, id));
        }
    }

    fn poll_owner(&mut self, result: &ToolResult) -> Option<&'a str> {
        let (session, owner) = self.polls.remove(result.tool_call_id.as_str())?;
        if self.active.get(&session) != Some(&Some(owner)) {
            return None;
        }
        // A failed transport or output resembling a test summary is not
        // confirmation that the underlying process exited.
        match process_status(&result.content)? {
            InvocationOutcome::Running(current) if current == Some(session) => {}
            InvocationOutcome::Succeeded if result.is_error => return None,
            InvocationOutcome::Succeeded | InvocationOutcome::Failed => {
                self.active.remove(&session);
            }
            _ => return None,
        }
        Some(owner)
    }
}

/// A failed or unfinished call must not become positive evidence. Named
/// results can arrive out of order. An anonymous result only implicates
/// anonymous calls on its own turn or the immediately preceding call batch.
#[derive(Default)]
pub(crate) struct ExcludedCalls<'a> {
    ids: HashSet<&'a str>,
    anonymous_turns: HashSet<usize>,
    pub(super) calls: HashMap<&'a str, Option<(usize, &'a ToolCall)>>,
    poll_sources: HashMap<(usize, usize), &'a str>,
    pub(super) patch_results: HashMap<&'a str, usize>,
}

impl<'a> ExcludedCalls<'a> {
    pub(crate) fn from_messages(messages: &'a [SessionMessage]) -> Self {
        let mut excluded = Self::default();
        let mut pending = HashSet::new();
        let mut processes = ShellProcesses::default();
        let mut anonymous_turn = None;
        for (pos, message) in messages.iter().enumerate() {
            if message.role == "assistant" {
                for call in &message.tool_calls {
                    if !call.id.trim().is_empty() {
                        // Neither a retry nor a poll can safely be matched to
                        // duplicate launch or transport identifiers.
                        excluded
                            .calls
                            .entry(&call.id)
                            .and_modify(|slot| *slot = None)
                            .or_insert(Some((pos, call)));
                    }
                }
            }
        }
        for (pos, message) in messages.iter().enumerate() {
            if message.role == "assistant" {
                for call in message.tool_calls.iter().filter(|call| call.is_stdin()) {
                    let unique = excluded
                        .calls
                        .get(call.id.as_str())
                        .is_some_and(Option::is_some);
                    processes.start_poll(call, unique);
                }
            }
            if !message.tool_calls.is_empty() || message.tool_results.is_empty() {
                anonymous_turn = message
                    .tool_calls
                    .iter()
                    .any(|call| call.id.trim().is_empty())
                    .then_some(message.index);
            }
            for (ordinal, result) in message.tool_results.iter().enumerate() {
                let mut id = result.tool_call_id.as_str();
                if let Some(Some((start, call))) = excluded.calls.get(id)
                    && call.is_patch()
                {
                    if *start > pos
                        || !result.confirms_patch(call)
                        || excluded.patch_results.insert(id, pos).is_some()
                    {
                        excluded.ids.insert(id);
                    }
                    continue;
                }
                let Some(outcome) = result.observed_outcome() else {
                    continue;
                };
                if id.trim().is_empty() {
                    // With no IDs we cannot choose among parallel siblings.
                    if outcome != InvocationOutcome::Succeeded
                        && let Some(index) = anonymous_turn
                    {
                        excluded.anonymous_turns.insert(index);
                    }
                    continue;
                }
                if let Some(Some((start, call))) = excluded.calls.get(id)
                    && *start <= pos
                {
                    if call.is_stdin() {
                        let Some(owner) = processes.poll_owner(result) else {
                            continue;
                        };
                        excluded.poll_sources.insert((pos, ordinal), owner);
                        id = owner;
                    } else if let InvocationOutcome::Running(Some(session)) = outcome
                        && call.shell_command().is_some()
                    {
                        processes.launch(session, id);
                    }
                }
                match outcome {
                    InvocationOutcome::Running(_) => {
                        pending.insert(id);
                        if super::quality::test_tool_outcome(&result.content, false) == Some(false)
                        {
                            excluded.ids.insert(id);
                        }
                    }
                    InvocationOutcome::Succeeded => {
                        pending.remove(id);
                    }
                    InvocationOutcome::Failed => {
                        excluded.ids.insert(id);
                    }
                }
            }
        }
        excluded.ids.extend(pending);
        excluded
    }

    /// Resolve a result for analysis without changing the original evidence.
    pub(crate) fn source_id<'b>(
        &'b self,
        pos: usize,
        ordinal: usize,
        result: &'b ToolResult,
    ) -> &'b str {
        self.poll_sources
            .get(&(pos, ordinal))
            .copied()
            .unwrap_or(&result.tool_call_id)
    }

    /// Identify the unique invocation that owns this result. A terminal
    /// read-only poll resolves to its original shell launch; an unpaired poll
    /// remains a transport call so consumers can avoid blaming another action.
    pub(crate) fn source_call(
        &self,
        pos: usize,
        ordinal: usize,
        result: &ToolResult,
    ) -> Option<(usize, &'a ToolCall)> {
        let id = self.source_id(pos, ordinal, result);
        let &(start, call) = self.calls.get(id)?.as_ref()?;
        (start <= pos).then_some((start, call))
    }

    /// Test output in an early chunk only counts if the owning command
    /// finished. Unmatched polls and ambiguous launch IDs cannot prove it.
    pub(crate) fn confirms_test_result(
        &self,
        pos: usize,
        ordinal: usize,
        result: &ToolResult,
    ) -> bool {
        let id = self.source_id(pos, ordinal, result);
        match self.calls.get(id) {
            Some(Some((start, call))) => {
                *start <= pos && !call.is_stdin() && !call.is_patch() && !self.ids.contains(id)
            }
            Some(None) => false,
            None => result.observed_outcome() == Some(InvocationOutcome::Succeeded),
        }
    }

    pub(super) fn contains(&self, turn: usize, call: &ToolCall) -> bool {
        if call.is_patch() && !self.patch_results.contains_key(call.id.as_str()) {
            return true;
        }
        if call.is_stdin() {
            // Polling is transport, never a standalone action in a skill.
            return true;
        }
        if call.id.trim().is_empty() {
            self.anonymous_turns.contains(&turn)
        } else {
            self.ids.contains(call.id.as_str())
        }
    }
}

/// Session metadata
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionMetadata {
    pub project: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub message_count: usize,
    pub token_count: Option<usize>,
    pub tags: Vec<String>,
}

/// Expanded session with context
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionExpanded {
    pub session: Session,
    pub context_before: Vec<SessionMessage>,
    pub context_after: Vec<SessionMessage>,
}

/// CASS health status
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CassHealth {
    pub healthy: bool,
    pub version: String,
    pub database_ok: bool,
    pub index_ok: bool,
    pub session_count: usize,
    pub last_indexed: Option<String>,
}

/// CASS capabilities and schema
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CassCapabilities {
    pub version: String,
    pub search_modes: Vec<String>,
    pub output_formats: Vec<String>,
    pub max_results: usize,
    pub supports_incremental: bool,
    pub supports_robot_mode: bool,
}

// =============================================================================
// Fingerprint Cache
// =============================================================================

/// Cache of session fingerprints to avoid reprocessing unchanged sessions
pub struct FingerprintCache {
    conn: Connection,
}

impl FingerprintCache {
    /// Create a new fingerprint cache using the provided `SQLite` connection
    pub const fn new(conn: Connection) -> Self {
        Self { conn }
    }

    /// Open or create a fingerprint cache at the given path
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        // fsqlite::Connection::open takes `impl Into<String>` instead of a
        // `Path`, so go through the lossy stringification — the cache path
        // always derives from a UTF-8 `PathBuf`.
        let conn = Connection::open(path.as_ref().to_string_lossy().into_owned())?;

        // Create table if not exists
        conn.execute(
            "CREATE TABLE IF NOT EXISTS cass_fingerprints (
                session_id TEXT PRIMARY KEY,
                content_hash TEXT NOT NULL,
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
            )",
        )?;

        Ok(Self { conn })
    }

    /// Check if a session is new or has changed since last scan
    pub fn is_new_or_changed(&self, session_id: &str, content_hash: &str) -> Result<bool> {
        let cached_hash = self.content_hash(session_id)?;

        match cached_hash {
            None => Ok(true),                             // New session
            Some(ref h) if h != content_hash => Ok(true), // Changed
            _ => Ok(false),                               // Unchanged
        }
    }

    pub(crate) fn content_hash(&self, session_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row_map(
                "SELECT content_hash FROM cass_fingerprints WHERE session_id = ?",
                params![session_id],
                |row| row.get_typed::<String>(0),
            )
            .optional()?)
    }

    /// Update the fingerprint for a session
    pub fn update(&self, session_id: &str, content_hash: &str) -> Result<()> {
        self.conn.execute_compat(
            "INSERT INTO cass_fingerprints (session_id, content_hash, updated_at)
             VALUES (?, ?, datetime('now'))
             ON CONFLICT(session_id) DO UPDATE SET
                content_hash = excluded.content_hash,
                updated_at = excluded.updated_at",
            params![session_id, content_hash],
        )?;
        Ok(())
    }

    /// Remove a fingerprint entry
    pub fn remove(&self, session_id: &str) -> Result<()> {
        self.conn.execute_compat(
            "DELETE FROM cass_fingerprints WHERE session_id = ?",
            params![session_id],
        )?;
        Ok(())
    }

    /// Clear all fingerprints (force full rescan)
    pub fn clear(&self) -> Result<()> {
        self.conn.execute("DELETE FROM cass_fingerprints")?;
        Ok(())
    }

    /// Get count of cached fingerprints
    pub fn count(&self) -> Result<usize> {
        let count: i64 = self.conn.query_row_map(
            "SELECT COUNT(*) FROM cass_fingerprints",
            params![],
            |row| row.get_typed::<i64>(0),
        )?;
        Ok(count as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_cass_client_creation() {
        let client = CassClient::new();
        assert_eq!(client.cass_bin, PathBuf::from("cass"));
    }

    #[test]
    fn test_cass_client_builder() {
        let client = CassClient::with_binary("/usr/local/bin/cass").with_data_dir("/data/cass");
        assert_eq!(client.cass_bin, PathBuf::from("/usr/local/bin/cass"));
        assert_eq!(client.data_dir, Some(PathBuf::from("/data/cass")));
    }

    #[test]
    fn evidence_expansion_uses_inclusive_normalized_message_ranges() {
        let records: Vec<_> = (0..9)
            .map(|index| serde_json::json!({"role": "assistant", "content": format!("message {index}")}))
            .collect();
        let session = session_from_export(
            "/sessions/source.jsonl",
            &serde_json::to_vec(&records).unwrap(),
        )
        .unwrap();
        let expanded = session.expand_messages(4, 5, 2).unwrap();
        let indices = |messages: &[SessionMessage]| {
            messages
                .iter()
                .map(|message| message.index)
                .collect::<Vec<_>>()
        };
        assert_eq!(indices(&expanded.context_before), vec![2, 3]);
        assert_eq!(indices(&expanded.session.messages), vec![4, 5]);
        assert_eq!(indices(&expanded.context_after), vec![6, 7]);
        assert_eq!(expanded.session.messages[0].content, "message 4");
        assert_eq!(expanded.session.path, session.path);
        assert_eq!(expanded.session.content_hash, session.content_hash);
        let all = session.expand_messages(0, 0, usize::MAX).unwrap();
        assert!(all.context_before.is_empty());
        assert_eq!(all.context_after.len(), 8);
        assert!(session.expand_messages(2, 1, 0).is_err());
        assert!(session.expand_messages(0, 9, 3).is_err());
        assert!(session.expand_messages(0, usize::MAX, 3).is_err());
        let empty = session_from_export("empty.jsonl", b"[]").unwrap();
        assert!(empty.expand_messages(0, 0, 0).is_err());
    }

    #[cfg(unix)]
    fn evidence_source_client(
        directory: &std::path::Path,
        final_hits: &serde_json::Value,
    ) -> CassClient {
        use std::os::unix::fs::PermissionsExt;

        let last_page = directory.join("last-page.json");
        std::fs::write(
            &last_page,
            serde_json::json!({
                "hits": final_hits,
                "total_matches": 1000,
                "_meta": {"next_cursor": null}
            })
            .to_string(),
        )
        .unwrap();
        let script = directory.join("evidence-cass");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
case "$1" in
  --version) echo 'cass 0.6.0' ;;
  search)
    case " $* " in
      *' --cursor next-page '*) cat '{}' ;;
      *) echo '{{"hits":[{{"source_path":"/sessions/other.jsonl"}}],"_meta":{{"next_cursor":"next-page"}}}}' ;;
    esac ;;
  export)
    [ "$2" = '/sessions/target.jsonl' ] || exit 7
    [ "$3 $4 $5" = '--format json --include-tools' ] || exit 8
    echo '[{{"role":"assistant","content":"before"}},{{"role":"assistant","content":"matched"}},{{"role":"user","content":"after"}}]' ;;
  *) exit 9 ;;
esac
"#,
                last_page.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        CassClient::with_binary(script)
    }

    #[cfg(unix)]
    #[test]
    fn selected_sources_preserve_path_order_and_late_aliases() {
        let dir = tempdir().unwrap();
        let client = evidence_source_client(
            dir.path(),
            &serde_json::json!([
                {"source_path": "/sessions/other.jsonl", "session_id": "marked-alias"},
                {"source_path": "/sessions/target.jsonl", "snippet": "irrelevant text"},
                {"source_path": "/sessions/unselected.jsonl"},
                {"source_path": "/sessions/target.jsonl"}
            ]),
        );
        let paths = [
            "/sessions/target.jsonl",
            "/sessions/other.jsonl",
            "/sessions/target.jsonl",
        ]
        .map(str::to_owned);
        let found = client.selected_source_matches(&paths).unwrap();
        assert_eq!(
            found
                .iter()
                .map(|m| m.session_id.as_str())
                .collect::<Vec<_>>(),
            ["target", "other", "marked-alias"]
        );
        assert!(found.iter().all(|m| m.snippet.is_none()));
        assert!(
            client
                .selected_source_matches(&["/absent.jsonl".into()])
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn evidence_source_resolution_follows_pages_and_exports_exact_messages() {
        let directory = tempdir().unwrap();
        let client = evidence_source_client(
            directory.path(),
            &serde_json::json!([
                {"source_path": "/sessions/target.jsonl", "session_id": "reported-alias"},
                {"source_path": "/sessions/target.jsonl", "session_id": "reported-alias"}
            ]),
        );
        assert_eq!(client.view_excerpt("target", 1, 1).unwrap(), "matched");
        assert_eq!(
            client.view_excerpt("reported-alias", 1, 1).unwrap(),
            "matched"
        );
        let expanded = client.expand_session("target", 1, 1, 1).unwrap();
        assert_eq!(expanded.context_before[0].content, "before");
        assert_eq!(expanded.context_after[0].content, "after");
        assert_eq!(
            client.view_excerpt("/sessions/target.jsonl", 0, 1).unwrap(),
            "before\nmatched"
        );
        assert!(client.resolve_session_reference("missing").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn evidence_source_resolution_rejects_ambiguous_session_ids() {
        let directory = tempdir().unwrap();
        let client = evidence_source_client(
            directory.path(),
            &serde_json::json!([
                {"source_path": "/sessions/target.jsonl"},
                {"source_path": "/other-project/target.jsonl"}
            ]),
        );
        let error = client.resolve_session_reference("target").unwrap_err();
        assert!(error.to_string().contains("multiple source paths"));
    }

    #[cfg(unix)]
    #[test]
    fn source_path_identities_keep_catalog_aliases_and_export_fingerprints() {
        let directory = tempdir().unwrap();
        let client = evidence_source_client(
            directory.path(),
            &serde_json::json!([
                {"source_path": "/sessions/target.jsonl", "session_id": "marked-alias"}
            ]),
        );
        let original = client.get_session("/sessions/target.jsonl").unwrap();
        assert_eq!(original.id, "target");

        let client = client.with_source_path_ids(true);
        let hits = client
            .selected_source_matches(&["/sessions/target.jsonl".into()])
            .unwrap();
        assert_eq!(hits[0].session_id, "marked-alias");
        assert_eq!(
            hits[0].source_keys(),
            ["marked-alias", "/sessions/target.jsonl", "target"]
        );
        let exported = client.get_session(&hits[0].path).unwrap();
        assert_eq!(exported.id, "/sessions/target.jsonl");
        assert_eq!(exported.path, original.path);
        assert_eq!(exported.content_hash, original.content_hash);
        assert_eq!(exported.messages.len(), original.messages.len());
        assert_eq!(
            client.resolve_session_reference("marked-alias").unwrap().id,
            "/sessions/target.jsonl"
        );
    }

    #[test]
    fn test_incremental_scan_with_zero_limit_does_not_spawn_cass() {
        let client = CassClient::with_binary("/nonexistent/cass");
        assert!(client.incremental_sessions(0).unwrap().is_empty());
    }

    #[test]
    fn expired_build_deadline_is_not_binary_unavailability_or_empty_search() {
        let client = CassClient::with_binary("/nonexistent/cass").with_deadline(Instant::now());
        assert!(matches!(client.search("*", 1), Err(MsError::Timeout(_))));
        assert!(matches!(
            client.incremental_sessions(1),
            Err(MsError::Timeout(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn build_deadline_bounds_cass_probe_and_session_export() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let directory = tempdir().unwrap();
        let binary = directory.path().join("slow-cass");
        std::fs::write(
            &binary,
            r#"#!/bin/sh
task_root=$(dirname "$0")
case "$1" in
  --version)
    if [ "$(cat "$task_root/stall")" = probe ]; then sleep 10; fi
    echo 'cass 0.6.0' ;;
  search) echo '{"hits":[],"_meta":{"next_cursor":null}}' ;;
  export) sleep 10; echo '[]' ;;
  *) exit 64 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        for phase in ["probe", "export"] {
            std::fs::write(directory.path().join("stall"), phase).unwrap();
            let started = Instant::now();
            let client = CassClient::with_binary(&binary)
                .with_deadline(started + Duration::from_millis(150));
            let error = if phase == "probe" {
                client.incremental_sessions(1).unwrap_err()
            } else {
                client.get_session("/sessions/one.jsonl").unwrap_err()
            };
            assert!(matches!(error, MsError::Timeout(_)), "{phase}: {error}");
            assert!(started.elapsed() < Duration::from_secs(3), "{phase}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_incremental_scan_excludes_assessed_sources_without_consuming_them() {
        let directory = tempdir().unwrap();
        let client = evidence_source_client(
            directory.path(),
            &serde_json::json!([{ "source_path": "/sessions/target.jsonl" }]),
        )
        .with_fingerprint_cache(
            FingerprintCache::open(directory.path().join("fingerprints.db")).unwrap(),
        );
        let assessed = std::collections::HashSet::from(["/sessions/other.jsonl".to_string()]);
        let next = client
            .incremental_search_excluding("*", 1, &assessed)
            .unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].path, "/sessions/target.jsonl");
        // Exclusion is local to the current build, not a successful-publication mark.
        assert_eq!(
            client.incremental_sessions(1).unwrap()[0].session_id,
            "other"
        );
        assert_eq!(
            client.fingerprint_cache.as_ref().unwrap().count().unwrap(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_incremental_scan_continues_past_filtered_pages_and_rejects_bad_pagination() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let first_page = dir.path().join("first.json");
        let second_page = dir.path().join("second.json");
        std::fs::write(
            &first_page,
            serde_json::json!({
                "hits":[
                    {"source_path":"/sessions/excluded.md"},
                    {"source_path":"/sessions/old.jsonl", "created_at":"2020-01-01"},
                ],
                "_meta":{"next_cursor":"second"},
            })
            .to_string(),
        )
        .unwrap();
        let second = serde_json::json!({
            "hits":[{"source_path":"/sessions/kept.jsonl", "created_at":"2026-01-01"}],
            "_meta":{"next_cursor":null},
        });
        std::fs::write(&second_page, second.to_string()).unwrap();
        let binary = dir.path().join("cass");
        std::fs::write(
            &binary,
            r#"#!/bin/sh
task_root=$(dirname "$0")
case "$1" in
  --version) echo 'cass 0.6.0' ;;
  search)
    shift 2
    cursor=first
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --robot|--robot-meta) shift ;;
        --limit) shift 2 ;;
        --cursor) cursor="$2"; shift 2 ;;
        *) exit 64 ;;
      esac
    done
    case "$cursor" in
      first|second) cat "$task_root/$cursor.json" ;;
      *) exit 64 ;;
    esac
    ;;
  *) echo 'new sessions should not be exported during discovery' >&2; exit 64 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let client = CassClient::with_binary(binary)
            .with_session_pattern("*.jsonl")
            .with_since(parse_session_timestamp("2025-01-01"));
        let matches = client.incremental_sessions(2).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].session_id, "kept");

        let mut repeated = second;
        repeated["_meta"]["next_cursor"] = serde_json::json!("second");
        std::fs::write(&second_page, repeated.to_string()).unwrap();
        let error = client.incremental_sessions(2).unwrap_err();
        assert!(error.to_string().contains("repeated pagination cursor"));

        // CASS counts may be estimated or calculated before source filtering.
        // An explicit terminal cursor, rather than the count, ends the scan.
        std::fs::write(
            &first_page,
            serde_json::json!({
                "hits":[{"source_path":"/sessions/excluded.md"}],
                "total_matches":99,
                "_meta":{"next_cursor":null},
            })
            .to_string(),
        )
        .unwrap();
        assert!(client.incremental_sessions(2).unwrap().is_empty());

        std::fs::write(
            &first_page,
            serde_json::json!({
                "hits":[{"source_path":"/sessions/excluded.md"}],
                "total_matches":2,
            })
            .to_string(),
        )
        .unwrap();
        let error = client.incremental_sessions(2).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("truncated without a next cursor")
        );

        // A legacy topic search filled the raw page but found only one
        // distinct source. Its aliases must still reach quality assessment.
        std::fs::write(
            &first_page,
            serde_json::json!({
                "hits":[
                    {"source_path":"/sessions/kept.jsonl", "session_id":"alias-a"},
                    {"source_path":"/sessions/kept.jsonl", "session_id":"alias-b"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let empty = std::collections::HashSet::new();
        let page = client
            .source_matches("checks", 2, &empty, SourceScan::Topic)
            .unwrap();
        assert_eq!(page.matches.len(), 2);
        assert!(page.may_have_more);
        let assessed = std::collections::HashSet::from([page.matches[0].path.clone()]);
        let error = client
            .source_matches("checks", 2, &assessed, SourceScan::Topic)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("truncated without a next cursor")
        );

        // Timing or cache metadata does not establish pagination completeness.
        // Both discovery and evidence resolution must reject a truncated page
        // whose metadata omits the cursor field entirely.
        for metadata in [serde_json::json!({}), serde_json::json!({"elapsed_ms": 1})] {
            std::fs::write(
                &first_page,
                serde_json::json!({
                    "hits":[{"source_path":"/sessions/excluded.md"}],
                    "truncated":true,
                    "_meta":metadata,
                })
                .to_string(),
            )
            .unwrap();
            for error in [
                client.incremental_sessions(2).unwrap_err(),
                client.resolve_session_reference("target").unwrap_err(),
            ] {
                assert!(
                    error
                        .to_string()
                        .contains("truncated without a next cursor")
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_incremental_fingerprints_are_scoped_to_full_source_paths() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let cache = FingerprintCache::open(dir.path().join("fp.db")).unwrap();
        cache
            .update("/project-a/same.jsonl", "identical-content")
            .unwrap();
        // Old unscoped entries must not consume an unrelated new source either.
        cache.update("same", "identical-content").unwrap();
        let binary = dir.path().join("cass");
        std::fs::write(&binary, r#"#!/bin/sh
case "$1" in
  --version) echo 'cass 0.6.0' ;;
  search) echo '{"hits":[{"source_path":"/project-b/same.jsonl","content_hash":"identical-content"}],"_meta":{"next_cursor":null}}' ;;
  *) echo 'an unconsumed source does not need a comparison export' >&2; exit 64 ;;
esac
"#).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let client = CassClient::with_binary(binary).with_fingerprint_cache(cache);
        let matches = client.incremental_sessions(2).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].path, "/project-b/same.jsonl");
        assert_eq!(
            client.fingerprint_cache.as_ref().unwrap().count().unwrap(),
            2
        );
    }

    #[test]
    fn test_fingerprint_cache_new_session() {
        let dir = tempdir().unwrap();
        let cache = FingerprintCache::open(dir.path().join("fp.db")).unwrap();

        // New session should return true
        assert!(cache.is_new_or_changed("session-1", "hash-abc").unwrap());
    }

    #[test]
    fn test_fingerprint_cache_unchanged_session() {
        let dir = tempdir().unwrap();
        let cache = FingerprintCache::open(dir.path().join("fp.db")).unwrap();

        // Update fingerprint
        cache.update("session-1", "hash-abc").unwrap();

        // Same hash should return false (unchanged)
        assert!(!cache.is_new_or_changed("session-1", "hash-abc").unwrap());
    }

    #[test]
    fn test_fingerprint_cache_changed_session() {
        let dir = tempdir().unwrap();
        let cache = FingerprintCache::open(dir.path().join("fp.db")).unwrap();

        // Update fingerprint
        cache.update("session-1", "hash-abc").unwrap();

        // Different hash should return true (changed)
        assert!(cache.is_new_or_changed("session-1", "hash-xyz").unwrap());
    }

    #[test]
    fn test_fingerprint_cache_clear() {
        let dir = tempdir().unwrap();
        let cache = FingerprintCache::open(dir.path().join("fp.db")).unwrap();

        cache.update("session-1", "hash-abc").unwrap();
        cache.update("session-2", "hash-def").unwrap();
        assert_eq!(cache.count().unwrap(), 2);

        cache.clear().unwrap();
        assert_eq!(cache.count().unwrap(), 0);
    }

    #[test]
    fn test_error_classification_not_found() {
        let err = classify_cass_error(2, "Session not found: xyz");
        assert!(matches!(err, MsError::SkillNotFound(_)));
    }

    #[test]
    fn test_error_classification_transient() {
        let err = classify_cass_error(1, "Database is locked");
        assert!(matches!(err, MsError::TransactionFailed(_)));
    }

    #[test]
    fn test_error_classification_mining() {
        let err = classify_cass_error(1, "Mining failed: insufficient data");
        assert!(matches!(err, MsError::MiningFailed(_)));
    }

    #[test]
    fn test_error_classification_generic() {
        let err = classify_cass_error(42, "Unknown error");
        assert!(matches!(err, MsError::CassUnavailable(_)));
    }

    /// Regression test for issue #114: a representative cass 0.6.x
    /// `export --format json` payload must deserialize into correctly-roled,
    /// positionally-indexed messages, tolerate null `role`/`content`, and
    /// reconstruct structured `tool_calls` from cass's inline `[Tool: …]`
    /// markers so the pattern miner sees tool activity.
    #[test]
    fn test_parse_cass_export_recovers_messages_and_tool_calls() {
        // Mirrors the real cass 0.6.x export shape: a flat array of
        // {role, content, timestamp, author}. Includes a plain user turn, an
        // assistant turn whose content carries multiple inline tool markers,
        // and a tool-only turn with BOTH `role` and `content` present-but-null.
        let raw = serde_json::json!([
            {
                "role": "user",
                "content": "Fix the failing tests in the auth module",
                "timestamp": 1771881674174i64
            },
            {
                "role": "assistant",
                "content": "Let me look at the file and run the tests.\n[Tool: Read - /src/auth/mod.rs]\n[Tool: Bash - Run the auth test suite and show output]\n[Tool: Grep]",
                "timestamp": 1771881676620i64,
                "author": "claude-opus-4-6"
            },
            {
                "role": null,
                "content": null,
                "timestamp": 1771881680000i64
            }
        ]);
        let bytes = serde_json::to_vec(&raw).unwrap();

        // Parse exactly as `get_session` does (sans the subprocess call).
        let records: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
        let mut messages = normalize_export_records(records);
        for (i, message) in messages.iter_mut().enumerate() {
            message.index = i;
            if message.tool_calls.is_empty() {
                message.tool_calls = parse_inline_tool_markers(&message.content, i);
            }
        }

        // Three messages survived (null role/content tolerated, not dropped).
        assert_eq!(messages.len(), 3, "all records should deserialize");

        // Positional indexing.
        assert_eq!(messages[0].index, 0);
        assert_eq!(messages[1].index, 1);
        assert_eq!(messages[2].index, 2);

        // Roles and content correctly extracted from the flat shape.
        assert_eq!(messages[0].role, "user");
        assert_eq!(
            messages[0].content,
            "Fix the failing tests in the auth module"
        );
        assert_eq!(messages[1].role, "assistant");
        assert!(messages[1].content.contains("run the tests"));

        // Null role/content coerced to empty strings (not a hard parse failure).
        assert_eq!(messages[2].role, "");
        assert_eq!(messages[2].content, "");

        // Inline `[Tool: …]` markers reconstructed into structured tool_calls.
        let tcs = &messages[1].tool_calls;
        assert_eq!(tcs.len(), 3, "Read, Bash and Grep markers recovered");

        let read = tcs.iter().find(|t| t.name == "Read").expect("Read call");
        assert_eq!(
            read.arguments.get("file_path").and_then(|v| v.as_str()),
            Some("/src/auth/mod.rs"),
            "file path routed to arguments.file_path"
        );

        let bash = tcs.iter().find(|t| t.name == "Bash").expect("Bash call");
        assert_eq!(
            bash.arguments.get("description").and_then(|v| v.as_str()),
            Some("Run the auth test suite and show output"),
            "shell detail remains a description"
        );
        assert!(bash.arguments.get("command").is_none());

        let grep = tcs.iter().find(|t| t.name == "Grep").expect("Grep call");
        assert!(
            grep.arguments
                .as_object()
                .is_some_and(serde_json::Map::is_empty),
            "name-only marker has empty arguments"
        );

        // Synthetic ids are unique within the message.
        let ids: std::collections::HashSet<_> = tcs.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids.len(), 3, "tool_call ids are distinct");
    }

    /// Regression test for issue #171: on cass 0.6.24/0.6.25 the export is
    /// the raw Claude Code JSONL — metadata records interleaved with
    /// `{type, message: {role, content}}` records whose content is a string
    /// or an array of text/thinking/tool_use/tool_result blocks. The shape
    /// mirrors a real `cass export --format json --include-tools` payload
    /// profiled on cass 0.6.24. The old decode yielded empty role/content
    /// for every record, so every session scored exactly 0%.
    #[test]
    fn test_normalize_raw_claude_jsonl_export_shape() {
        let raw = serde_json::json!([
            {"type": "last-prompt", "leafUuid": "leaf", "sessionId": "s"},
            {"type": "mode", "mode": "normal", "sessionId": "s"},
            {"type": "attachment", "attachment": {}, "uuid": "u1", "parentUuid": null},
            {"type": "user", "uuid": "u2", "timestamp": "2026-08-17T00:00:00Z",
             "message": {"role": "user", "content": "Fix the failing tests in the auth module"}},
            {"type": "assistant", "uuid": "u3",
             "message": {"role": "assistant", "content": [
                 {"type": "thinking", "thinking": "internal chain of thought"},
                 {"type": "text", "text": "Let me look at the file and run the tests."},
                 {"type": "tool_use", "id": "toolu_1", "name": "Bash",
                  "input": {"command": "cargo test -p auth"}},
                 {"type": "tool_use", "id": "toolu_2", "name": "Read",
                  "input": {"file_path": "/src/auth/mod.rs"}}
             ]}},
            {"type": "user", "uuid": "u4",
             "message": {"role": "user", "content": [
                 {"type": "tool_result", "tool_use_id": "toolu_1", "is_error": true,
                  "content": "error[E0432]: unresolved import"}
             ]}},
            {"type": "user", "uuid": "u5",
             "message": {"role": "user", "content": [
                 {"type": "tool_result", "tool_use_id": "toolu_2", "is_error": false,
                  "content": [{"type": "text", "text": "mod tests;"},
                               {"type": "text", "text": "pub fn login() {}"}]}
             ]}},
            {"type": "assistant", "uuid": "u6",
             "message": {"role": "assistant", "content": [
                 {"type": "thinking", "thinking": "thinking-only turn"}
             ]}}
        ]);
        let records: Vec<serde_json::Value> = serde_json::from_value(raw).unwrap();
        let mut messages = normalize_export_records(records);
        for (i, message) in messages.iter_mut().enumerate() {
            message.index = i;
            if message.tool_calls.is_empty() {
                message.tool_calls = parse_inline_tool_markers(&message.content, i);
            }
        }

        // Metadata, attachment, and thinking-only records contribute nothing;
        // the four conversation-bearing records survive with positional indices.
        assert_eq!(messages.len(), 4, "got: {messages:#?}");
        assert_eq!(messages[3].index, 3);

        assert_eq!(messages[0].role, "user");
        assert_eq!(
            messages[0].content,
            "Fix the failing tests in the auth module"
        );

        assert_eq!(messages[1].role, "assistant");
        assert_eq!(
            messages[1].content,
            "Let me look at the file and run the tests."
        );
        assert!(
            !messages[1].content.contains("internal chain"),
            "thinking must not leak into content"
        );
        let calls = &messages[1].tool_calls;
        assert_eq!(calls.len(), 2, "structured tool_use blocks recovered");
        assert_eq!(calls[0].name, "Bash");
        assert_eq!(
            calls[0].arguments.get("command").and_then(|v| v.as_str()),
            Some("cargo test -p auth"),
            "mining keys command extraction on arguments.command"
        );
        assert_eq!(calls[1].name, "Read");
        assert_eq!(
            calls[1].arguments.get("file_path").and_then(|v| v.as_str()),
            Some("/src/auth/mod.rs")
        );

        // tool_result: error flag preserved, string content passed through.
        assert_eq!(messages[2].tool_results.len(), 1);
        assert!(messages[2].tool_results[0].is_error);
        assert!(messages[2].tool_results[0].content.contains("E0432"));

        // tool_result with block-array content flattens to joined text.
        assert_eq!(
            messages[3].tool_results[0].content,
            "mod tests;\npub fn login() {}"
        );
        assert!(!messages[3].tool_results[0].is_error);
    }

    /// The end-to-end symptom from issue #171: a raw-shape session must not
    /// score 0% once normalized. Uses the same fixture shape as above with a
    /// resolution-looking tail so the scorer has real signals to find.
    #[test]
    fn test_normalized_raw_export_scores_above_zero() {
        use crate::cass::quality::QualityScorer;

        let raw = serde_json::json!([
            {"type": "mode", "mode": "normal", "sessionId": "s"},
            {"type": "user", "message": {"role": "user", "content": "Fix the failing auth tests"}},
            {"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "text", "text": "Running the suite to reproduce the failure."},
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cargo test -p auth"}}
            ]}},
            {"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "is_error": false, "content": "test result: ok. 12 passed"}
            ]}},
            {"type": "assistant", "message": {"role": "assistant", "content": "All tests passed after the fix."}},
            {"type": "user", "message": {"role": "user", "content": "Thanks, works perfectly!"}}
        ]);
        let records: Vec<serde_json::Value> = serde_json::from_value(raw).unwrap();
        let mut messages = normalize_export_records(records);
        for (i, message) in messages.iter_mut().enumerate() {
            message.index = i;
        }
        let session = Session {
            id: "raw-shape".to_string(),
            path: "/tmp/raw-shape.jsonl".to_string(),
            messages,
            metadata: SessionMetadata::default(),
            content_hash: "hash".to_string(),
        };

        let quality = QualityScorer::new(crate::cass::quality::QualityConfig::default());
        let score = quality.score(&session);
        assert!(
            score.score > 0.0,
            "normalized raw-shape session must not score 0%, got {score:?}"
        );
    }

    /// The marker parser must be robust to malformed / partial markers and to
    /// content with no markers at all.
    #[test]
    fn native_codex_exports_and_jsonl_preserve_visible_order_and_tool_identity() {
        use serde_json::json;

        let item = |payload| json!({"type": "response_item", "payload": payload});
        let records = vec![
            json!({"type":"session_meta","payload":{"id":"meta"}}),
            item(json!({"type":"message","role":"user","content":[
                {"type":"input_text","text":"Run the checks."},
                {"type":"input_image","image_url":"hidden"},
                {"type":"input_text","text":"Report back."}
            ]})),
            json!({"type":"event_msg","payload":{"type":"user_message","message":"Run the checks."}}),
            item(json!({"type":"reasoning","summary":[{"text":"private"}]})),
            item(
                json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"config"}]}),
            ),
            item(
                json!({"type":"function_call","name":"exec_command","namespace":"functions","id":"wire-id",
                "call_id":"one","arguments":"{\"cmd\":\"cargo check\"}"}),
            ),
            item(
                json!({"type":"function_call","name":"exec_command","call_id":"two","arguments":{"cmd":"cargo test"}}),
            ),
            item(
                json!({"type":"function_call_output","call_id":"two","output":[
                    {"type":"input_text","text":"tests passed"},{"type":"encrypted_content","text":"hidden"},
                    {"type":"input_text","text":"finished"}
                ]}),
            ),
            item(json!({"type":"function_call_output","call_id":"one","output":"checks passed"})),
            item(
                json!({"type":"function_call","name":"exec_command","call_id":"bad","arguments":"run a command from this prose"}),
            ),
            item(
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"All done. [Tool: Bash - explanation]"}]}),
            ),
            json!({"type":"event_msg","payload":{"type":"agent_message","message":"All done."}}),
        ];
        let jsonl = records
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for bytes in [
            serde_json::to_vec(&records).unwrap(),
            jsonl.as_bytes().to_vec(),
            serde_json::to_vec(
                &records
                    .iter()
                    .filter(|r| r["type"] == "response_item")
                    .filter_map(|r| r.get("payload"))
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
        ] {
            let session = session_from_export("/sessions/rollout.jsonl", &bytes).unwrap();
            let m = &session.messages;
            assert_eq!(m.len(), 7);
            assert_eq!(
                m.iter().map(|msg| msg.index).collect::<Vec<_>>(),
                (0..7).collect::<Vec<_>>()
            );
            assert_eq!(m[0].role, "user");
            assert_eq!(m[0].content, "Run the checks.\nReport back.");
            assert_eq!(m[1].tool_calls[0].id, "one");
            assert_eq!(m[1].tool_calls[0].name, "functions.exec_command");
            assert_eq!(m[1].tool_calls[0].shell_command(), Some("cargo check"));
            assert_eq!(m[2].tool_calls[0].shell_command(), Some("cargo test"));
            assert_eq!(m[3].tool_results[0].tool_call_id, "two");
            assert_eq!(m[3].tool_results[0].content, "tests passed\nfinished");
            assert_eq!(m[4].tool_results[0].tool_call_id, "one");
            assert_eq!(m[4].tool_results[0].content, "checks passed");
            assert!(m[5].tool_calls[0].shell_command().is_none());
            assert!(m[6].tool_calls.is_empty());
            assert_eq!(m[6].role, "assistant");
        }

        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), jsonl).unwrap();
        let patterns =
            crate::cass::mining::extract_patterns(file.path().to_str().unwrap()).unwrap();
        let recipe = patterns
            .iter()
            .find(|p| {
                matches!(
                    p.pattern_type,
                    crate::cass::mining::SimplePatternType::CommandRecipe
                )
            })
            .unwrap();
        assert!(recipe.content.contains("cargo check"));
        assert!(recipe.content.contains("cargo test"));
        assert!(!recipe.content.contains("from this prose"));
        assert!(session_from_export("broken", b"{\"type\":\"response_item\"}\n{broken}").is_err());
    }

    #[test]
    fn test_parse_inline_tool_markers_edge_cases() {
        // No markers -> no calls.
        assert!(parse_inline_tool_markers("just some prose", 0).is_empty());
        // Unterminated marker -> no panic, no calls.
        assert!(parse_inline_tool_markers("[Tool: Bash - never closed", 0).is_empty());
        // Empty marker body -> skipped.
        assert!(parse_inline_tool_markers("[Tool: ]", 0).is_empty());
        // Two valid markers back to back.
        let calls = parse_inline_tool_markers("[Tool: Edit - /a/b.rs][Tool: Write - /c/d.rs]", 7);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "Edit");
        assert_eq!(
            calls[0].arguments.get("file_path").and_then(|v| v.as_str()),
            Some("/a/b.rs")
        );
        assert!(calls[0].id.starts_with("inline_7_"));
    }

    #[test]
    fn test_inline_descriptions_never_become_executable_recipes() {
        let description = "Run the auth test suite and show output";
        let mut session = Session {
            id: "inline-description".to_string(),
            path: "/sessions/inline-description.jsonl".to_string(),
            content_hash: "hash".to_string(),
            metadata: SessionMetadata::default(),
            messages: vec![SessionMessage {
                index: 0,
                role: "assistant".to_string(),
                content: format!("[Tool: Bash - {description}]"),
                tool_calls: parse_inline_tool_markers(&format!("[Tool: Bash - {description}]"), 0),
                tool_results: Vec::new(),
            }],
        };
        let patterns = crate::cass::mining::extract_from_session(&session).unwrap();
        assert!(patterns.iter().all(|pattern| !matches!(
            pattern.pattern_type,
            crate::cass::mining::PatternType::CommandPattern { .. }
        )));

        session.messages.push(SessionMessage {
            index: 1,
            role: "assistant".to_string(),
            content: "Run the recorded command.".to_string(),
            tool_calls: vec![ToolCall {
                id: "structured-command".to_string(),
                name: "Bash".to_string(),
                arguments: serde_json::json!({"command":"cargo test -p auth --locked"}),
            }],
            tool_results: Vec::new(),
        });
        let patterns = crate::cass::mining::extract_from_session(&session).unwrap();
        let commands: Vec<_> = patterns
            .iter()
            .filter_map(|pattern| match &pattern.pattern_type {
                crate::cass::mining::PatternType::CommandPattern { commands, .. } => {
                    Some(commands.as_slice())
                }
                _ => None,
            })
            .flatten()
            .map(String::as_str)
            .collect();
        assert_eq!(commands, vec!["cargo test -p auth --locked"]);
    }

    #[test]
    fn test_cass_client_from_config_and_filters() {
        let mut cfg = crate::config::CassConfig::default();
        cfg.auto_detect = false;
        let disabled_client = CassClient::from_config(&cfg);
        assert!(!disabled_client.is_available());

        cfg.auto_detect = true;
        cfg.session_pattern = "proj_*.jsonl".to_string();
        let cutoff = parse_session_timestamp("2026-10-10T00:00:00Z").unwrap();
        let client = CassClient::from_config(&cfg).with_since(Some(cutoff));

        let matching = SessionMatch {
            session_id: "s1".to_string(),
            path: "/sessions/proj_alpha.jsonl".to_string(),
            score: 0.9,
            snippet: None,
            content_hash: None,
            project: None,
            timestamp: Some("2026-10-12T12:00:00Z".to_string()),
        };
        assert!(client.matches_filters(&matching));

        let wrong_pattern = SessionMatch {
            path: "/sessions/other.jsonl".to_string(),
            ..matching.clone()
        };
        assert!(!client.matches_filters(&wrong_pattern));

        let too_old = SessionMatch {
            timestamp: Some("2026-10-01T00:00:00Z".to_string()),
            ..matching
        };
        assert!(!client.matches_filters(&too_old));
    }

    #[test]
    fn test_cass_client_from_config_ignores_blank_cass_path() {
        let mut cfg = crate::config::CassConfig::default();
        cfg.auto_detect = false;
        cfg.cass_path = Some("   ".to_string());
        let disabled = CassClient::from_config(&cfg);
        assert!(!disabled.enabled);
        assert_eq!(disabled.cass_bin, PathBuf::from("cass"));

        cfg.auto_detect = true;
        cfg.cass_path = Some("".to_string());
        let fallback = CassClient::from_config(&cfg);
        assert!(fallback.enabled);
        assert_eq!(fallback.cass_bin, PathBuf::from("cass"));

        cfg.auto_detect = false;
        cfg.cass_path = Some("  /custom/bin/cass  ".to_string());
        let explicit = CassClient::from_config(&cfg);
        assert!(explicit.enabled);
        assert_eq!(explicit.cass_bin, PathBuf::from("/custom/bin/cass"));
    }
}
