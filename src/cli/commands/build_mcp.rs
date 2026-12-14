//! Autonomous builds with server-owned execution, output and safety policy.
use super::{
    AppContext, AutoBuildCheckpoint, BuildArgs, BuildPhase, BuildSession, MsError, OutputFormat,
    Result, auto_cass_config, checkpoint, resume_auto, run_auto, run_auto_session, status,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    query: Option<String>,
    resume: Option<String>,
    name: Option<String>,
    tags: Option<Vec<String>>,
    source_paths: Option<Vec<String>>,
    pattern_id: Option<String>,
    sessions: Option<usize>,
    min_sessions: Option<usize>,
    min_patterns: Option<usize>,
    min_session_quality: Option<f32>,
    min_confidence: Option<f32>,
    duration_seconds: Option<u64>,
}

fn invalid(message: &str) -> MsError {
    MsError::ValidationFailed(message.to_owned())
}

fn valid_text(text: &str) -> bool {
    !text.trim().is_empty() && !text.chars().any(char::is_control)
}

impl Request {
    fn options(self, duration: String) -> Result<BuildArgs> {
        let query = self
            .query
            .filter(|q| valid_text(q))
            .ok_or_else(|| invalid("Provide a build query or resume ID"))?;
        if self.source_paths.as_ref().is_some_and(Vec::is_empty) {
            return Err(invalid(
                "An explicit selection must contain at least one source",
            ));
        }
        let sources = self.source_paths.unwrap_or_default();
        if let Some(id) = &self.pattern_id {
            super::parse_pattern_id(id).map_err(invalid)?;
            if sources.is_empty() {
                return Err(invalid("pattern_id requires explicit source_paths"));
            }
        }
        let sessions = self
            .sessions
            .unwrap_or(if sources.is_empty() { 5 } else { sources.len() });
        let tags = self.tags.unwrap_or_default();
        if !(1..=10_000).contains(&sessions)
            || self.min_sessions == Some(0)
            || self.min_patterns == Some(0)
            || self
                .min_session_quality
                .is_some_and(|v| !(0.0..=1.0).contains(&v))
            || self
                .min_confidence
                .is_some_and(|v| !(0.0..=1.0).contains(&v))
        {
            return Err(invalid("Invalid build session limit or quality gates"));
        }
        if self.name.as_deref().is_some_and(|v| !valid_text(v))
            || tags.iter().any(|v| !valid_text(v))
            || sources.iter().any(|v| !valid_text(v))
            || sources.len() > sessions
            || sources
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != sources.len()
        {
            return Err(invalid(
                "Use nonempty names and tags, and distinct source paths within the session limit",
            ));
        }
        Ok(BuildArgs {
            command: None,
            topics: Vec::new(),
            from_cass: Some(query),
            cass_path: None,
            source_paths: sources,
            pattern_id: self.pattern_id,
            tags,
            since: None,
            bead_id: None,
            close_bead_on_success: false,
            guided: false,
            tui: false,
            name: self.name,
            sessions,
            duration: Some(duration),
            checkpoint_interval: None,
            resume: None,
            with_cm: false,
            min_session_quality: self.min_session_quality.unwrap_or(0.6),
            redaction_report: false,
            no_redact: false,
            no_antipatterns: false,
            no_injection_filter: false,
            generalize: "heuristic".into(),
            llm_critique: false,
            llm_extract: false,
            output: None,
            output_spec: None,
            min_confidence: self.min_confidence.unwrap_or(0.8),
            min_sessions: self.min_sessions,
            min_patterns: self.min_patterns,
            auto: true,
            resolve_uncertainties: false,
        })
    }
}

pub(in crate::cli::commands) fn run(ctx: &AppContext, input: &Value) -> Result<Value> {
    let request: Request = serde_json::from_value(input.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid build parameters: {err}")))?;
    let seconds = request.duration_seconds.unwrap_or(60);
    if !(1..=600).contains(&seconds) {
        return Err(invalid("duration_seconds must be between 1 and 600"));
    }
    let duration = format!("{seconds}s");
    let mut ctx = ctx.clone();
    ctx.output_format = OutputFormat::Json;
    ctx.robot_mode = true;
    if let Some(id) = request.resume.as_deref() {
        if input.as_object().is_none_or(|args| {
            args.keys()
                .any(|key| !matches!(key.as_str(), "resume" | "duration_seconds"))
        }) {
            return Err(invalid(
                "Resume accepts only a session ID and a fresh time budget",
            ));
        }
        let checkpoint = status::read_checkpoint(&ctx.ms_root, id)?;
        return resume_auto(&ctx, checkpoint, Some(&duration), None, true);
    }
    if input.get("source_paths").is_some_and(Value::is_null) {
        return Err(invalid("Pass a nonempty array of source paths or omit it"));
    }
    if input.get("pattern_id").is_some_and(Value::is_null) {
        return Err(invalid("Pass a pattern ID or omit pattern_id"));
    }
    let options = request.options(duration)?;
    run_auto(&ctx, &options, None, None, true)
}

/// Recheck the capability boundary before replaying saved inputs and again
/// before issuing writes. CLI builds may carry flags unavailable to MCP.
pub(super) fn validate_scope(ctx: &AppContext, saved: &AutoBuildCheckpoint) -> Result<()> {
    let options = &saved.options;
    let builds = checkpoint::absolute_path(&ctx.ms_root.join("builds"))?;
    let output = builds.join(&saved.session_id);
    let config = auto_cass_config(ctx)?;
    let data_dir = std::env::var_os("CASS_DATA_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .map(|path| checkpoint::absolute_path(&path))
        .transpose()?;
    if !saved.mcp
        || !saved.session_id.starts_with("build-")
        || !saved
            .session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        || saved.output_dir != output
        || options.output.as_ref() != Some(&output)
        || options.output_spec.is_some()
        || options.cass_path.is_some()
        || saved.cass_config.cass_path != config.cass_path
        || saved.cass_config.auto_detect != config.auto_detect
        || saved.cass_config.session_pattern != config.session_pattern
        || saved.cass_data_dir != data_dir
        || options.no_redact
        || options.no_injection_filter
        || options.no_antipatterns
        || options.bead_id.is_some()
        || options.with_cm
        || saved.cm_context.is_some()
        || options.generalize != "heuristic"
        || options.llm_critique
        || options.llm_extract
        || saved.model_review.is_some()
    {
        return Err(invalid(
            "Only MCP builds with matching server settings can be resumed here",
        ));
    }
    for path in [ctx.ms_root.join("checkpoints"), builds, output] {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
            Ok(_) => {
                return Err(invalid(
                    "Build and checkpoint directories must be real directories",
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn attempt(
    ctx: &AppContext,
    session: &mut BuildSession,
    saved: &mut AutoBuildCheckpoint,
) -> Result<Value> {
    session.server_stores = Some(ctx.store_identity());
    let mut result = match run_auto_session(ctx, session, saved, None) {
        Ok(report) => report,
        Err(err) => {
            let diagnostic = crate::security::secret_scanner::redact_secrets(&err.to_string());
            json!({
                "status":"interrupted", "session_id":session.session_id,
                "phase":session.phase.to_string(), "error":diagnostic,
                "checkpoint_saved":status::read_checkpoint(&ctx.ms_root, &session.session_id).is_ok(),
            })
        }
    };
    if result["checkpoint_saved"] == true && saved.phase != BuildPhase::Failed {
        result["mcp_build_arguments"] = json!({"resume":session.session_id});
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_selection_mcp_requires_paths_and_preserves_gates() {
        let id = format!("pattern_{}", "ae".repeat(32));
        let parse = |input| {
            serde_json::from_value::<Request>(input)
                .unwrap()
                .options("30s".into())
        };
        let mut input = json!({"query":"checking", "pattern_id":id});
        assert!(parse(input.clone()).is_err());
        input["source_paths"] = json!(["a.jsonl", "b.jsonl"]);
        let args = parse(input.clone()).unwrap();
        assert_eq!(args.pattern_id.as_ref(), Some(&id));
        assert_eq!(args.sessions, 2);
        assert_eq!(super::super::gates_from_args(&args).min_patterns, 5);
        assert!(!args.include_antipatterns());
        input["pattern_id"] = json!("pattern_123");
        assert!(parse(input).is_err());
    }
}
