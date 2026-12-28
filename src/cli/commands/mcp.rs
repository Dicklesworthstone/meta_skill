//! ms mcp - MCP (Model Context Protocol) server mode
//!
//! Exposes ms functionality as an MCP server for tool-based integration
//! with AI coding agents. Supports stdio transport (primary) and optional
//! TCP and Streamable HTTP transports.
//!
//! # Output Safety
//!
//! **CRITICAL**: MCP responses MUST always be valid JSON. This module enforces:
//! - All output is sanitized to remove ANSI escape codes
//! - All responses are validated before sending
//! - Environment variables cannot enable rich output
//! - Config settings cannot enable rich output
//!
//! See [`sanitize_mcp_output`] and [`validate_mcp_json`] for details.

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};

use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{debug, warn};

use crate::app::{AppContext, StoreIdentity};
use crate::cli::output::OutputFormat;
use crate::cli::output::emit_json;
use crate::core::spec_lens::parse_markdown;
use crate::error::{MsError, Result};
use crate::lint::rules::all_rules;
use crate::lint::{ValidationConfig, ValidationEngine};
use walkdir::WalkDir;

#[path = "mcp_http.rs"]
mod http_transport;
#[path = "mcp_protocol.rs"]
mod mcp_protocol;

/// MCP server protocol version
const PROTOCOL_VERSION: &str = "2024-11-05";
const STREAM_SUPPORTED_VERSIONS: &[&str] = &[mcp_protocol::MODERN_VERSION, PROTOCOL_VERSION];
/// Server name for identification
const SERVER_NAME: &str = "ms";
/// Server version (from cargo)
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

// ============================================================================
// MCP Output Safety
// ============================================================================
//
// CRITICAL: MCP responses MUST be valid JSON with NO ANSI codes.
// These functions ensure output safety regardless of environment or config.

/// Check if rich output would have been enabled based on environment.
///
/// Returns Some(reason) if rich output would be enabled, None otherwise.
/// Used for logging warnings when MCP blocks rich output.
fn would_enable_rich_output() -> Option<&'static str> {
    use std::io::IsTerminal;

    // Check env vars that might enable rich output
    if std::env::var_os("MS_FORCE_RICH").is_some() {
        return Some("MS_FORCE_RICH");
    }
    if std::env::var_os("FORCE_COLOR").is_some() {
        return Some("FORCE_COLOR");
    }
    if std::env::var_os("CLICOLOR_FORCE").is_some() {
        return Some("CLICOLOR_FORCE");
    }

    // Check if stdout is a terminal (would default to rich)
    if std::io::stdout().is_terminal() {
        // Only if NO_COLOR and MS_PLAIN_OUTPUT are not set
        if std::env::var_os("NO_COLOR").is_none() && std::env::var_os("MS_PLAIN_OUTPUT").is_none() {
            return Some("terminal_default");
        }
    }

    None
}

/// Strip ANSI escape codes from a string.
///
/// Uses a simple state machine to handle:
/// - CSI sequences: ESC [ ... final_byte
/// - OSC sequences: ESC ] ... (ST | BEL)
/// - Simple escapes: ESC followed by single char
#[must_use]
pub fn strip_ansi(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Start of escape sequence
            match chars.peek() {
                Some('[') => {
                    // CSI sequence: ESC [ ... final_byte (0x40-0x7E)
                    chars.next(); // consume '['
                    while let Some(&ch) = chars.peek() {
                        chars.next();
                        if (0x40..=0x7E).contains(&(ch as u32)) {
                            break; // final byte
                        }
                    }
                }
                Some(']') => {
                    // OSC sequence: ESC ] ... (ST or BEL)
                    chars.next(); // consume ']'
                    while let Some(&ch) = chars.peek() {
                        chars.next();
                        if ch == '\x07' {
                            break; // BEL terminator
                        }
                        if ch == '\x1b' {
                            // Check for ST (ESC \)
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                                break;
                            }
                        }
                    }
                }
                Some(_) => {
                    // Simple escape sequence (ESC + one char)
                    chars.next();
                }
                None => {
                    // Lone ESC at end of string - skip it
                }
            }
        } else {
            result.push(c);
        }
    }

    result
}

/// Check if a string contains ANSI escape codes.
#[must_use]
pub fn contains_ansi(s: &str) -> bool {
    s.contains('\x1b')
}

/// Sanitize output for MCP responses.
///
/// This function:
/// 1. Strips any ANSI escape codes
/// 2. Validates the result is clean
/// 3. Logs a warning if ANSI codes were found
#[must_use]
pub fn sanitize_mcp_output(s: &str) -> String {
    if contains_ansi(s) {
        warn!(
            "MCP output contained ANSI codes - stripping. This indicates a bug in output handling."
        );
        strip_ansi(s)
    } else {
        s.to_string()
    }
}

/// Validate that a JSON string is safe for MCP transport.
///
/// Returns an error if the JSON contains ANSI escape codes.
pub fn validate_mcp_json(json: &str) -> std::result::Result<(), String> {
    if contains_ansi(json) {
        Err("MCP response contains ANSI escape codes".to_string())
    } else {
        Ok(())
    }
}

/// Serialize a JSON-RPC response with safety checks.
///
/// This function:
/// 1. Serializes the response to JSON
/// 2. Strips any ANSI codes that might have leaked through
/// 3. Validates the result
/// 4. Logs warnings if issues were found
fn serialize_response_safe(response: &impl Serialize) -> String {
    match serde_json::to_string(response) {
        Ok(json) => {
            if contains_ansi(&json) {
                warn!(
                    "JSON-RPC response contained ANSI codes after serialization - this is a bug!"
                );
                strip_ansi(&json)
            } else {
                json
            }
        }
        Err(e) => {
            // Fallback: return a minimal error response
            warn!("Failed to serialize JSON-RPC response: {}", e);
            let fallback = JsonRpcResponse::error(
                None,
                INTERNAL_ERROR,
                format!("Failed to serialize response: {e}"),
                None,
            );
            serde_json::to_string(&fallback).unwrap_or_else(|_| {
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"Serialization failed"}}"#
                    .to_string()
            })
        }
    }
}

#[derive(Args, Debug)]
pub struct McpArgs {
    #[command(subcommand)]
    pub command: McpCommand,
}

#[derive(Subcommand, Debug)]
pub enum McpCommand {
    /// Start MCP server (stdio by default, optional HTTP or raw TCP)
    Serve(ServeArgs),
    /// List available MCP tools
    Tools,
}

#[derive(Args, Debug)]
pub struct ServeArgs {
    /// Serve Streamable HTTP at http://127.0.0.1:PORT/mcp
    #[arg(long, conflicts_with = "tcp_port")]
    pub port: Option<u16>,

    /// Serve concurrent clients over TCP on localhost instead of stdio
    #[arg(long)]
    pub tcp_port: Option<u16>,

    /// Enable debug logging to stderr
    #[arg(long)]
    pub debug: bool,
}

// ============================================================================
// JSON-RPC 2.0 Types
// ============================================================================

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: String,
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

impl JsonRpcResponse {
    fn success(id: Option<Value>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    fn error(id: Option<Value>, code: i32, message: String, data: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message,
                data,
            }),
        }
    }
}

// JSON-RPC 2.0 error codes
const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;
const INTERNAL_ERROR: i32 = -32603;

// ============================================================================
// MCP Protocol Types
// ============================================================================

#[derive(Debug, Serialize)]
struct ServerCapabilities {
    tools: ToolsCapability,
}

#[derive(Debug, Serialize)]
struct ToolsCapability {
    #[serde(rename = "listChanged")]
    list_changed: bool,
}

#[derive(Debug, Serialize)]
struct ServerInfo {
    name: String,
    version: String,
}

#[derive(Debug, Serialize)]
struct InitializeResult {
    #[serde(rename = "protocolVersion")]
    protocol_version: String,
    capabilities: ServerCapabilities,
    #[serde(rename = "serverInfo")]
    server_info: ServerInfo,
}

#[derive(Debug, Serialize)]
struct Tool {
    name: String,
    description: String,
    #[serde(rename = "inputSchema")]
    input_schema: Value,
}

#[derive(Debug, Serialize)]
struct ToolsListResult {
    tools: Vec<Tool>,
}

#[derive(Debug, Serialize)]
struct ToolResult {
    content: Vec<ToolContent>,
    #[serde(rename = "isError", skip_serializing_if = "Option::is_none")]
    is_error: Option<bool>,
}

#[derive(Debug, Serialize)]
struct ToolContent {
    #[serde(rename = "type")]
    content_type: String,
    text: String,
}

impl ToolResult {
    /// Create a text result, sanitizing any ANSI codes.
    ///
    /// # Safety
    /// This function sanitizes the input to ensure no ANSI codes
    /// leak into MCP responses.
    fn text(text: String) -> Self {
        // CRITICAL: Sanitize text to remove any ANSI codes
        let sanitized = sanitize_mcp_output(&text);
        Self {
            content: vec![ToolContent {
                content_type: "text".to_string(),
                text: sanitized,
            }],
            is_error: None,
        }
    }

    /// Create an error result, sanitizing any ANSI codes.
    ///
    /// # Safety
    /// This function sanitizes the input to ensure no ANSI codes
    /// leak into MCP responses.
    fn error(message: String) -> Self {
        // CRITICAL: Sanitize message to remove any ANSI codes
        let sanitized = sanitize_mcp_output(&message);
        Self {
            content: vec![ToolContent {
                content_type: "text".to_string(),
                text: sanitized,
            }],
            is_error: Some(true),
        }
    }

    /// Failed preflight checks retain their structured diagnostics for the agent.
    fn diagnostic(report: &impl Serialize, satisfied: bool) -> Result<Self> {
        let mut result = Self::text(serde_json::to_string_pretty(report)?);
        if !satisfied {
            result.is_error = Some(true);
        }
        Ok(result)
    }
}

// ============================================================================
// Tool Definitions
// ============================================================================

fn define_tools() -> Vec<Tool> {
    let search_filters = serde_json::json!({
        "layer": {"type": "string", "description": "Source layer (base, org, project, user) or its legacy alias"},
        "tags": {"type": "array", "items": {"type": "string"}, "description": "Match any of these tags"},
        "min_quality": {"type": "number", "minimum": 0, "maximum": 1},
        "include_deprecated": {"type": "boolean", "default": false}
    });
    let mut tools = vec![
        Tool {
            name: "search".to_string(),
            description: "Search for skills using BM25 full-text and hybrid semantic search"
                .to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search query text"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Maximum number of results (default: 20)",
                        "default": 20
                    },
                    "layer": search_filters["layer"],
                    "tags": search_filters["tags"],
                    "min_quality": search_filters["min_quality"],
                    "include_deprecated": search_filters["include_deprecated"],
                    "filters": {
                        "type": "object",
                        "description": "Search filters. Top-level filter values override their nested counterparts.",
                        "properties": search_filters,
                        "additionalProperties": false
                    },
                    "search_type": {"type": "string", "enum": ["hybrid", "bm25", "semantic"], "default": "hybrid"},
                    "cwd": {"type": "string", "description": "Existing project directory for context-aware ranking"},
                    "snippets": {"type": "boolean", "description": "Include matching text excerpts"},
                    "explain": {"type": "boolean", "description": "Return ranking details and filter counts"}
                },
                "required": ["query"]
            }),
        },
        Tool {
            name: "load".to_string(),
            description: "Load a skill by ID with progressive disclosure and token packing; rule_exposures identifies complete rules that can receive outcomes using this load's usage receipt"
                .to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "skill": {
                        "type": "string",
                        "description": "Skill or meta-skill ID, or skill alias to load"
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["skill", "meta_skill"],
                        "description": "Select an ordinary skill or task kit explicitly. Without kind, an exact task-kit ID takes precedence."
                    },
                    "package_versions": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "description": "Exact NAME=VERSION overrides for this request and its prerequisites, one per package"
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Existing working directory for source conditions, prerequisites, and project-local meta-skills"
                    },
                    "full": {
                        "type": "boolean",
                        "description": "Include full skill content",
                        "default": false
                    },
                    "level": {
                        "type": "string",
                        "enum": ["minimal", "overview", "standard", "full", "complete", "auto"],
                        "description": "Use auto to adapt to outcomes for these instructions in this project and session"
                    },
                    "pack": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Token budget for constrained slice packing"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["balanced", "utility-first", "coverage-first", "pitfall-safe"],
                        "description": "Packing strategy for individual skills or contracted meta-skills",
                        "default": "balanced"
                    },
                    "contract": {
                        "type": "string",
                        "enum": ["complete", "debug", "refactor", "learn", "quickref", "codegen"],
                        "description": "Built-in packing contract; requires pack and cannot be combined with contract_id. Fails if required content cannot fit."
                    },
                    "contract_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Custom packing contract ID; requires pack and cannot be combined with contract"
                    },
                    "max_per_group": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Maximum slices per coverage group unless the contract sets its own limit",
                        "default": 2
                    },
                    "no_track": {
                        "type": "boolean",
                        "description": "Load without recording usage, feedback, or resolution-cache updates",
                        "default": false
                    },
                    "session_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Agent session for usage and feedback attribution; defaults to MS_SESSION_ID. Tracked loads return a usage_id receipt."
                    },
                    "deps": {
                        "type": "string",
                        "enum": ["auto", "full", "off"],
                        "description": "Load prerequisite content at overview or full level, or disable dependencies",
                        "default": "auto"
                    },
                    "for_ntm": {
                        "type": "boolean",
                        "description": "Optimize packing for NTM multi-agent swarm sessions",
                        "default": false
                    }
                },
                "required": ["skill"]
            }),
        },
        Tool {
            name: "experiment_status".to_string(),
            description: "Inspect trial assignments, observed outcomes, allocation statistics and the recorded winner. Reports without a verified trial are excluded.".into(),
            input_schema: serde_json::json!({
                "type": "object", "additionalProperties": false,
                "properties": {
                    "experiment_id": {"type":"string","minLength":1},
                    "metric": {"type":"string","minLength":1}
                },
                "required":["experiment_id"]
            }),
        },
        Tool {
            name: "experiment_record".to_string(),
            description: "Attach a complete set of metrics to one experiment_load receipt. Identical retries are idempotent. Use outcome for simple success or failure.".into(),
            input_schema: serde_json::json!({
                "type": "object", "additionalProperties": false,
                "properties": {
                    "experiment_id": {"type":"string","minLength":1},
                    "variant_id": {"type":"string","minLength":1},
                    "usage_id": {"type":"string","minLength":1},
                    "session_id": {"type":"string","minLength":1},
                    "metrics": {
                        "type":"object","minProperties":1,
                        "additionalProperties":{"type":["boolean","number","string"]}
                    }
                },
                "required":["experiment_id","variant_id","usage_id","metrics"]
            }),
        },
        Tool {
            name: "pack".to_string(),
            description: "Pack indexed skills and meta-skill task kits in caller order under one total token budget. Resolves aliases and project-local kits, deduplicates repeated roots, reports every request's outcome, and never records usage or feedback. Kits include prerequisite slices in their content; ordinary skills share separately returned prerequisite views. Partial results retain their content with isError=true.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "skill_ids": {
                        "type": "array",
                        "minItems": 1,
                        "items": {"type": "string", "minLength": 1},
                        "description": "Indexed skill IDs, aliases, or meta-skill task-kit IDs, highest priority first. Repeated canonical roots are charged once. Exact kit IDs take precedence, as with load."
                    },
                    "package_versions": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "description": "Exact NAME=VERSION overrides for this request and its prerequisites, one per package"
                    },
                    "budget_tokens": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Shared budget for disclosed skill metadata, instructions, and newly emitted prerequisites"
                    },
                    "cwd": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Existing project directory used for conditions and prerequisites; defaults to the server working directory"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["balanced", "utility-first", "coverage-first", "pitfall-safe"],
                        "default": "balanced",
                        "description": "Slice selection strategy within each root; earlier roots receive the remaining budget first"
                    },
                    "contract": {
                        "type": "string",
                        "enum": ["complete", "debug", "refactor", "learn", "quickref", "codegen"],
                        "description": "Required coverage for each root; cannot be combined with contract_id"
                    },
                    "contract_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Custom contract required of each root; cannot be combined with contract"
                    },
                    "max_per_group": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 2,
                        "description": "Maximum slices per coverage group unless overridden by the contract"
                    },
                    "deps": {
                        "type": "string",
                        "enum": ["auto", "full", "off"],
                        "default": "auto",
                        "description": "Prerequisite disclosure. Ordinary skill roots share prerequisite views; each task kit embeds its own prerequisite slices and is budgeted as a complete document."
                    },
                    "for_ntm": {
                        "type": "boolean",
                        "default": false,
                        "description": "Optimize slice selection for NTM multi-agent swarm sessions"
                    }
                },
                "required": ["skill_ids", "budget_tokens"]
            }),
        },
        Tool {
            name: "deps".to_string(),
            description: "Inspect a skill's prerequisite load order, missing capabilities, and cycles without loading content or recording usage".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "skill": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Indexed skill ID or alias"
                    },
                    "graph": {
                        "type": "boolean",
                        "description": "Include reachable skill IDs and the capability behind each dependency edge",
                        "default": false
                    }
                },
                "required": ["skill"]
            }),
        },
        Tool {
            name: "requirements".to_string(),
            description: "Check canonical skill requirements, composition, and available providers before loading. Select one skill or all indexed skills; unmet requirements return detailed checks with isError=true.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "skill": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Indexed skill ID or alias; mutually exclusive with all=true"
                    },
                    "all": {
                        "type": "boolean",
                        "description": "Check every indexed skill instead of selecting one skill",
                        "default": false
                    },
                    "cwd": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Existing project directory for optional block-condition diagnostics; defaults to the server working directory"
                    }
                },
                "oneOf": [
                    {"required": ["skill"], "properties": {"all": {"const": false}}},
                    {"required": ["all"], "properties": {"all": {"const": true}}, "not": {"required": ["skill"]}}
                ]
            }),
        },
        Tool {
            name: "evidence".to_string(),
            description: "Inspect skill provenance and redacted excerpts, or check live CASS citations against their recorded content. References without a digest receive location-only checks.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["show", "verify"],
                        "default": "show",
                        "description": "Show provenance or verify current sources. Verify reports per-citation statuses including source_changed and excludes transcript text."
                    },
                    "skill": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Indexed skill ID or alias to inspect"
                    },
                    "rule_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Specific rule ID to get evidence for"
                    },
                    "excerpts": {
                        "type": "boolean",
                        "default": false,
                        "description": "Retrieve missing excerpts from CASS; reuse redacted cached excerpts when available"
                    },
                    "expand_context": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": super::evidence::MAX_EVIDENCE_CONTEXT_MESSAGES,
                        "default": 0,
                        "description": "Messages before and after each evidence range; a positive value fetches current source even when an excerpt is cached"
                    }
                },
                "required": ["skill"],
                "allOf": [{
                    "if": {"required": ["action"], "properties": {"action": {"const": "verify"}}},
                    "then": {"properties": {"excerpts": {"const": false}, "expand_context": {"const": 0}}}
                }]
            }),
        },
        Tool {
            name: "evidence_impact".to_string(),
            description: "Find every stored skill rule citing an exact CASS session or one message in it. Returns the offline provenance graph with citation ranges and hashes.".to_string(),
            input_schema: serde_json::json!({
                "type": "object", "additionalProperties": false, "required": ["session"],
                "properties": {
                    "session": { "type": "string", "minLength": 1, "description": "Exact stored session ID or transcript path" },
                    "message": { "type": "integer", "minimum": 0, "maximum": u32::MAX, "description": "Zero-based message index within an inclusive citation range" },
                    "skill": { "type": "string", "minLength": 1, "description": "Restrict results to this exact stored skill ID" },
                    "rule_id": { "type": "string", "minLength": 1, "description": "Restrict results to this rule within the selected skill" }
                },
                "allOf": [{"if": {"required": ["rule_id"]}, "then": {"required": ["skill"]}}]
            }),
        },
        Tool {
            name: "list".to_string(),
            description: "List all indexed skills".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of results",
                        "default": 50
                    },
                    "offset": {
                        "type": "integer",
                        "description": "Number of results to skip",
                        "default": 0
                    }
                }
            }),
        },
        Tool {
            name: "show".to_string(),
            description: concat!(
                "Show detailed information about a specific skill. ",
                "Returns a compact companion manifest; use read_file for bounded reads."
            )
            .to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "skill": {
                        "type": "string",
                        "description": "Skill ID or name"
                    },
                    "full": {
                        "type": "boolean",
                        "description": "Show full skill content",
                        "default": false
                    }
                },
                "required": ["skill"]
            }),
        },
        Tool {
            name: "read_file".to_string(),
            description: concat!(
                "Read a bounded UTF-8 companion file from an indexed skill. ",
                "The path is relative to skill_dir; absolute paths, traversal, and ",
                "symlink escapes are rejected. Use the manifest from show/load first."
            )
            .to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "skill": { "type": "string", "description": "Skill ID, name, or alias" },
                    "path": { "type": "string", "description": "Relative file path inside the skill directory" },
                    "start_line": { "type": "integer", "minimum": 1, "default": 1 },
                    "max_lines": { "type": "integer", "minimum": 1, "maximum": 10000, "default": 400 }
                },
                "required": ["skill", "path"]
            }),
        },
        Tool {
            name: "list_files".to_string(),
            description: "List companion-file metadata without reading file contents. Use offset/limit for large skill packages.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "skill": { "type": "string", "description": "Skill ID, name, or alias" },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 200 }
                },
                "required": ["skill"]
            }),
        },
        Tool {
            name: "version_history".to_string(),
            description: "List committed revisions of an exact skill ID, including release notes, provenance changes, companion updates, and deleted packages.".to_string(),
            input_schema: serde_json::json!({
                "type": "object", "additionalProperties": false, "required": ["skill"],
                "properties": {
                    "skill": { "type": "string", "minLength": 1, "description": "Exact archived skill ID" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 20 }
                }
            }),
        },
        Tool {
            name: "coverage".into(),
            description: "Compare distinct CASS sessions and marks with active skill tags. Use gaps for uncovered topics or suggest for ranked build opportunities with exact eligible sources. Reads metadata only.".into(),
            input_schema: serde_json::json!({
                "type":"object", "additionalProperties":false,
                "properties": {
                    "view":{"type":"string", "enum":["summary","gaps","suggest"], "default":"summary"},
                    "query":{"type":"string", "minLength":1, "default":"*"},
                    "limit":{"type":"integer", "minimum":1, "maximum":10000, "default":500},
                    "min_sessions":{"type":"integer", "minimum":1, "default":5},
                    "top":{"type":"integer", "minimum":0, "description":"0 for all. Defaults to 1 suggestion or 20 topics."}
                }
            }),
        },
        Tool {
            name: "cross_project".into(),
            description: "Find repeated patterns across distinct CASS workspaces. The summary reads metadata only. Patterns and gaps inspect eligible sessions, omit excerpts, and provide exact source selections for build. Gaps exclude matches to active indexed skills.".into(),
            input_schema: serde_json::json!({
                "type":"object","additionalProperties":false,
                "properties":{
                    "view":{"type":"string","enum":["summary","patterns","gaps"],"default":"summary"},
                    "query":{"type":"string","minLength":1,"default":"*"},
                    "limit":{"type":"integer","minimum":1,"maximum":10000,"description":"Maximum distinct sources. Defaults to 1000 for summary and 200 for mining."},
                    "include_unknown":{"type":"boolean","default":false},
                    "top":{"type":"integer","minimum":0,"default":20,"description":"Maximum returned rows, or 0 for all"},
                    "min_sessions":{"type":"integer","minimum":1,"default":1,"description":"Summary only, per project"},
                    "min_occurrences":{"type":"integer","minimum":1,"default":2,"description":"Patterns and gaps only, distinct sources per pattern"},
                    "min_projects":{"type":"integer","minimum":1,"default":2,"description":"Patterns and gaps only"},
                    "search_limit":{"type":"integer","minimum":1,"default":3,"description":"Gaps only, initial search results per pattern"},
                    "min_score":{"type":"number","minimum":0,"default":0,"description":"Gaps only, minimum BM25 score for coverage"}
                }
            }),
        },
        Tool {
            name: "build".into(),
            description: "Mine CASS sessions, publish a new skill and index it. Pass a query or build_arguments from coverage or cross_project. Pattern selections are rechecked against qualified evidence. For interrupted MCP builds pass only resume and an optional new time budget.".into(),
            input_schema: serde_json::json!({
                "type":"object", "additionalProperties":false,
                "oneOf":[{"required":["query"]},{"required":["resume"]}],
                "properties":{
                    "query":{"type":"string","minLength":1,"description":"CASS query or topic for selected sources. * alone mines changed sessions."},
                    "resume":{"type":"string","minLength":1},
                    "name":{"type":"string","minLength":1},
                    "tags":{"type":"array","items":{"type":"string","minLength":1}},
                    "source_paths":{"type":"array","minItems":1,"maxItems":10000,"uniqueItems":true,"items":{"type":"string","minLength":1},"description":"Exact transcript paths from the server's CASS catalog."},
                    "pattern_id":{"type":"string","pattern":"^pattern_[0-9a-f]{64}$","description":"Publish only this cross_project operation or recipe. Requires source_paths."},
                    "sessions":{"type":"integer","minimum":1,"maximum":10000,"description":"Defaults to selected path count, or 5 for topic queries."},
                    "min_sessions":{"type":"integer","minimum":1,"default":3},
                    "min_patterns":{"type":"integer","minimum":1,"default":5},
                    "min_confidence":{"type":"number","minimum":0,"maximum":1,"default":0.8},
                    "min_session_quality":{"type":"number","minimum":0,"maximum":1,"default":0.6},
                    "duration_seconds":{"type":"integer","minimum":1,"maximum":600,"default":60}
                },
                "dependentRequired":{"pattern_id":["source_paths"]}
            }),
        },
        Tool {
            name: "build_status".to_string(),
            description: "Inspect a saved autonomous or guided build, or list saved builds when session_id is omitted. Validates checkpoint integrity and reports progress, cached-work counts and resume arguments without running CASS or exposing saved source content. This is a checkpoint snapshot, not a process-liveness check.".to_string(),
            input_schema: serde_json::json!({
                "type": "object", "additionalProperties": false,
                "properties": {
                    "session_id": { "type": "string", "minLength": 1, "description": "Exact saved build session ID; omit to discover builds" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 20 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "List pagination only; must be zero for an exact session" }
                }
            }),
        },
        Tool {
            name: "version_check".to_string(),
            description: "Plan a local archived skill upgrade. Reports ordered releases, breaking-change notes and steps requiring review.".to_string(),
            input_schema: serde_json::json!({
                "type": "object", "additionalProperties": false, "required": ["skill"],
                "properties": {
                    "skill": { "type": "string", "minLength": 1, "description": "Exact archived skill ID" },
                    "from": { "type": "string", "minLength": 1, "description": "Archived semantic baseline, defaults to the current package" },
                    "to": { "type": "string", "minLength": 1, "description": "Archived semantic target, defaults to the highest local version" }
                }
            }),
        },
        Tool {
            name: "version_diff".to_string(),
            description: "Compare the specification, evidence and companion metadata for one skill at two committed revisions. Accepts exact skill versions or archive Git references.".to_string(),
            input_schema: serde_json::json!({
                "type": "object", "additionalProperties": false, "required": ["skill", "from"],
                "properties": {
                    "skill": { "type": "string", "minLength": 1, "description": "Exact archived skill ID" },
                    "from": { "type": "string", "minLength": 1, "description": "Base skill version or archive revision" },
                    "to": { "type": "string", "minLength": 1, "default": "HEAD", "description": "Target skill version or archive revision" }
                }
            }),
        },
        Tool {
            name: "doctor".to_string(),
            description: "Run installation diagnostics and optionally repair recoverable state. Returns detailed checks and marks remaining issues as a tool error.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "fix": {
                        "type": "boolean",
                        "description": "Attempt real repairs under the global writer lock; false only diagnoses",
                        "default": false
                    },
                    "check": {
                        "type": "string",
                        "enum": [
                            "db", "database", "git", "archive", "stores", "consistency",
                            "transactions", "safety", "security", "recovery", "perf",
                            "output", "output-mode", "origins", "index", "indexing", "blobs", "requirements",
                            "tools", "layers", "beads"
                        ],
                        "description": "Run only this check; recovery includes durable publications, search and cache"
                    },
                    "comprehensive": {
                        "type": "boolean",
                        "description": "Include recovery diagnostics alongside the default installation checks",
                        "default": false
                    }
                }
            }),
        },
        Tool {
            name: "lint".to_string(),
            description:
                "Lint a skill file for validation issues, security problems, and quality warnings"
                    .to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to SKILL.md file to lint"
                    },
                    "skill": {
                        "type": "string",
                        "description": "Skill ID to lint (alternative to path, reads from archive)"
                    },
                    "strict": {
                        "type": "boolean",
                        "description": "Treat warnings as errors",
                        "default": false
                    },
                    "rules": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Only run specific rules (by rule ID)"
                    }
                }
            }),
        },
        Tool {
            name: "suggest".to_string(),
            description: "Get context-aware skill suggestions with learned ranking, discovery, and optional loading"
                .to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "cwd": {
                        "type": "string",
                        "description": "Existing working directory for context detection"
                    },
                    "file": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Active file for matching skill file patterns, absolute or relative to cwd"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Maximum main suggestions (default: 5)",
                        "default": 5
                    },
                    "explain": {
                        "type": "boolean",
                        "description": "Include an explanation and score breakdown",
                        "default": false
                    },
                    "threshold": {
                        "type": "number",
                        "minimum": 0.0,
                        "maximum": 1.0,
                        "description": "Minimum final score for main and discovery suggestions",
                        "default": 0.3
                    },
                    "domain": {
                        "type": "string",
                        "description": "Filter suggestions by domain, tag, name, or description"
                    },
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Task to retrieve matching skills for before applying context and preferences"
                    },
                    "discover": {
                        "type": "boolean",
                        "description": "Include up to three eligible under-explored skills",
                        "default": false
                    },
                    "personal": {
                        "type": "boolean",
                        "description": "Give additional weight to historical preferences",
                        "default": false
                    },
                    "pack": {
                        "type": "integer", "minimum": 0,
                        "description": "Preview each suggestion within this token cap, including prerequisites, without recording it as shown or loaded unless load is true"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["balanced", "utility-first", "coverage-first", "pitfall-safe", "utility_first", "coverage_first", "pitfall_safe"],
                        "default": "balanced"
                    },
                    "max_per_group": {
                        "type": "integer", "minimum": 0, "default": 2,
                        "description": "Maximum slices selected from one group when packing"
                    },
                    "budget": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Shared suggestion/load budget, or tokens per agent when for_ntm is true"
                    },
                    "load": {
                        "type": "boolean",
                        "description": "Load the top suggestions and their prerequisites",
                        "default": false
                    },
                    "top": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Maximum main suggestions to load (used with load)",
                        "default": 3
                    },
                    "ignore_cooldowns": {
                        "type": "boolean",
                        "description": "Allow recently shown suggestions to appear again",
                        "default": false
                    },
                    "session_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Agent session for independent suggestion exposure, cooldowns, and load receipts; defaults to MS_SESSION_ID"
                    },
                    "no_bandit": {
                        "type": "boolean",
                        "description": "Use deterministic ranking without bandit exploration",
                        "default": false
                    },
                    "for_ntm": {
                        "type": "boolean",
                        "description": "Return deterministic, read-only complementary content packs in swarm_plan; incompatible with load",
                        "default": false
                    },
                    "agents": {
                        "type": "integer", "minimum": 1, "maximum": 32, "default": 3,
                        "description": "Number of agents; requires for_ntm"
                    },
                    "objective": {
                        "type": "string",
                        "enum": ["coverage_first", "redundancy_min", "safety_first", "coverage-first", "redundancy-min", "safety-first"],
                        "default": "coverage_first",
                        "description": "Collective allocation objective; requires for_ntm"
                    },
                    "replicate_pitfalls": {
                        "type": "boolean", "default": false,
                        "description": "Require active pitfalls and their local prerequisites in every agent pack; requires for_ntm"
                    }
                }
            }),
        },
        Tool {
            name: "feedback".to_string(),
            description: "Record feedback for a skill (helpful/not helpful). Supply the load's usage_id to attribute delayed feedback to that exact disclosure; identical retries are idempotent.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "skill_id": {
                        "type": "string",
                        "description": "Skill ID to provide feedback for"
                    },
                    "helpful": {
                        "type": "boolean",
                        "description": "Whether the skill was helpful"
                    },
                    "comment": {
                        "type": "string",
                        "description": "Optional feedback comment"
                    },
                    "context": {
                        "type": "object",
                        "description": "Legacy client metadata; attribution uses the context captured at load time"
                    },
                    "session_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Session that received the skill; defaults to MS_SESSION_ID or the selected receipt's session"
                    },
                    "usage_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Exact receipt returned by load or suggest; otherwise use this session's latest tracked load"
                    }
                },
                "required": ["skill_id", "helpful"]
            }),
        },
        Tool {
            name: "reconcile".to_string(),
            description: "Preview test outcomes linked to an exact tracked load in its CASS session. Returns check locations without transcript text. Set apply only to record a conclusive observation. Retries are idempotent.".to_string(),
            input_schema: serde_json::json!({
                "type":"object",
                "additionalProperties":false,
                "properties":{
                    "usage_id":{"type":"string","minLength":1,"description":"Exact receipt returned by load with a CASS session ID"},
                    "apply":{"type":"boolean","default":false,"description":"Record a conclusive observation as the skill outcome"}
                },
                "required":["usage_id"]
            }),
        },
        Tool {
            name: "outcome".to_string(),
            description: "Record whether a loaded skill or a completely disclosed rule succeeded. Rule outcomes require the exact usage_id returned by load and provide separate evidence for rule calibration; identical retries are idempotent.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "skill_id": {"type": "string", "minLength": 1, "description": "Skill ID or alias"},
                    "success": {"type": "boolean", "description": "Whether using the skill succeeded"},
                    "session_id": {
                        "type": "string", "minLength": 1,
                        "description": "Session that received the skill; defaults to MS_SESSION_ID or the selected receipt's session"
                    },
                    "usage_id": {
                        "type": "string", "minLength": 1,
                        "description": "Exact receipt returned by load or suggest; otherwise use this session's latest tracked load"
                    },
                    "rule_id": {
                        "type": "string", "minLength": 1,
                        "description": "Rule ID from load's rule_exposures; requires an explicit usage_id"
                    },
                    "followed": {
                        "type": "boolean", "default": true,
                        "description": "Whether the rule was followed; requires rule_id. False records an observation excluded from strength calibration"
                    }
                },
                "required": ["skill_id", "success"],
                "dependentRequired": {"rule_id": ["usage_id"], "followed": ["rule_id"]}
            }),
        },
        Tool {
            name: "calibrate".to_string(),
            description: "Calibrate a skill's current rule strengths from explicit receipt-bound rule outcomes. Only followed outcomes for the exact current content count; dry_run previews the shared CLI calculation without changing packing weights.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "skill_id": {
                        "type": "string", "minLength": 1,
                        "description": "Skill ID or alias whose current rules should be calibrated"
                    },
                    "min_observations": {
                        "type": "integer", "minimum": 1, "default": 5,
                        "description": "Minimum followed outcomes for each rule's exact current content"
                    },
                    "dry_run": {
                        "type": "boolean", "default": false,
                        "description": "Preview strengths without changing learned packing weights"
                    }
                },
                "required": ["skill_id"]
            }),
        },
        Tool {
            name: "index".to_string(),
            description: "Index skills from specified paths".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Paths to index (default: configured paths)"
                    },
                    "force": {
                        "type": "boolean",
                        "description": "Force re-index even if unchanged",
                        "default": false
                    }
                }
            }),
        },
        Tool {
            name: "validate".to_string(),
            description: "Validate a skill specification".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "content": {
                        "type": "string",
                        "description": "Skill markdown content to validate"
                    },
                    "path": {
                        "type": "string",
                        "description": "Path to skill file (alternative to content)"
                    }
                }
            }),
        },
        Tool {
            name: "config".to_string(),
            description: "Read ms configuration values".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["get", "list"],
                        "description": "Action to perform",
                        "default": "list"
                    },
                    "key": {
                        "type": "string",
                        "description": "Configuration key (for get)"
                    }
                }
            }),
        },
        Tool {
            name: "safety".to_string(),
            description: "Check command safety using DCG tiers (Safe, Caution, Danger, Critical)"
                .to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command to classify and check"
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID for audit logging"
                    }
                },
                "required": ["command"]
            }),
        },
        Tool {
            name: "security".to_string(),
            description: "Scan text or skill content for prompt injection (ACIP) and secrets"
                .to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "content": {
                        "type": "string",
                        "description": "Text content to scan"
                    },
                    "skill": {
                        "type": "string",
                        "description": "Skill ID to scan (alternative to content)"
                    },
                    "source": {
                        "type": "string",
                        "enum": ["user", "assistant", "tool", "file"],
                        "description": "Trust boundary source (default: user)",
                        "default": "user"
                    }
                }
            }),
        },
        Tool {
            name: "dedup".to_string(),
            description: "Scan indexed skills for near-duplicates and alias candidates".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "threshold": {
                        "type": "number",
                        "description": "Similarity threshold (0.0-1.0, default: 0.85)",
                        "default": 0.85
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum duplicate pairs to return (default: 50)",
                        "default": 50
                    }
                }
            }),
        },
    ];
    // Share the ordinary load schema for all disclosure options. Only the
    // allocator can select the skill and a trial always requires a receipt.
    let mut schema = tools
        .iter()
        .find(|tool| tool.name == "load")
        .expect("load is a built-in tool")
        .input_schema
        .clone();
    let props = schema["properties"].as_object_mut().expect("object schema");
    props.remove("skill");
    props.remove("no_track");
    props.remove("for_ntm");
    props.insert("level".into(), serde_json::json!({
        "type": "string",
        "enum": ["standard", "full", "complete", "auto"],
        "description": "Trials must expose usable guidance. Use load for metadata or an overview."
    }));
    for name in ["experiment_id", "variant_id", "metric"] {
        props.insert(
            name.into(),
            serde_json::json!({"type":"string","minLength":1}),
        );
    }
    props.insert("context".into(), serde_json::json!({"type":"object","description":"Optional assignment metadata stored with this trial"}));
    schema["required"] = serde_json::json!(["experiment_id"]);
    schema["additionalProperties"] = Value::Bool(false);
    tools.push(Tool {
        name: "experiment_load".into(),
        description: "Allocate and load a pinned skill or slice trial. Omit variant_id to use the experiment strategy. Returns experiment.variant.id, data.skill_id, data.content and data.usage_id for reporting outcomes.".into(),
        input_schema: schema,
    });
    tools
}

// ============================================================================
// MCP Server Implementation
// ============================================================================

pub fn run(ctx: &AppContext, args: &McpArgs) -> Result<()> {
    match &args.command {
        McpCommand::Serve(serve_args) => run_serve(ctx, serve_args),
        McpCommand::Tools => run_tools(ctx),
    }
}

fn run_tools(ctx: &AppContext) -> Result<()> {
    let tools = define_tools();
    if ctx.output_format != OutputFormat::Human {
        emit_json(&serde_json::json!({
            "tools": tools,
            "count": tools.len()
        }))
    } else {
        println!("Available MCP Tools:\n");
        for tool in &tools {
            println!("  {} - {}", tool.name, tool.description);
        }
        println!("\n{} tools available.", tools.len());
        Ok(())
    }
}

fn run_serve(ctx: &AppContext, args: &ServeArgs) -> Result<()> {
    let debug = args.debug;

    if debug {
        let mode = if args.port.is_some() {
            "HTTP"
        } else if args.tcp_port.is_some() {
            "TCP"
        } else {
            "stdio"
        };
        eprintln!("[ms-mcp] Starting MCP server ({mode} mode)");
        eprintln!("[ms-mcp] Server: {SERVER_NAME} v{SERVER_VERSION}");
        eprintln!(
            "[ms-mcp] Protocols: {} (stateless), {} (legacy)",
            mcp_protocol::MODERN_VERSION,
            if args.port.is_some() {
                http_transport::PROTOCOL_VERSION
            } else {
                PROTOCOL_VERSION
            }
        );
    }

    // CRITICAL: Check if rich output would have been enabled and warn
    if let Some(reason) = would_enable_rich_output() {
        debug!(
            reason,
            "Rich output would be enabled but MCP forces plain mode"
        );
        if debug {
            eprintln!("[ms-mcp] Note: Rich output blocked for MCP (would be enabled by: {reason})");
        }
    }

    if let Some(port) = args.port {
        return run_http_server(ctx.clone(), port, debug);
    }

    if let Some(port) = args.tcp_port {
        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).map_err(|e| {
            MsError::Config(format!(
                "Failed to bind MCP TCP server on 127.0.0.1:{port}: {e}"
            ))
        })?;
        if debug {
            eprintln!(
                "[ms-mcp] TCP transport listening on {}",
                listener.local_addr()?
            );
        }
        return run_tcp_server(ctx.clone(), listener, debug);
    }

    // Own a mutable copy of the context so the server can reopen its backing
    // store if the on-disk state directory is rebuilt/replaced underneath it
    // while it runs (issue #135). The clone shares the same open `Arc` handles
    // until the first reopen swaps in fresh ones.
    run_stdio_server(ctx.clone(), debug)
}

fn run_http_server(mut ctx: AppContext, port: u16, debug: bool) -> Result<()> {
    let mut server = http_transport::HttpServer::bind(port).map_err(|error| {
        MsError::Config(format!(
            "Failed to bind MCP HTTP server on 127.0.0.1:{port}: {error}"
        ))
    })?;
    if debug {
        eprintln!(
            "[ms-mcp] HTTP transport listening on http://{}/mcp",
            server.address()
        );
    }
    let mut opened = ctx.store_identity();
    while let Some(event) = server.next_event() {
        match event {
            http_transport::HttpEvent::Request(request) => {
                // Skip queued work once its HTTP response receiver has closed.
                // Started operations keep their normal transaction/recovery
                // behavior if a client disconnects before receiving the reply.
                if request.reply.is_closed() {
                    continue;
                }
                let response = handle_http_request(
                    &mut ctx,
                    &mut opened,
                    &request.body,
                    request.protocol_version.as_deref(),
                    request.modern,
                    debug,
                );
                let _ = request.reply.send(response);
            }
            http_transport::HttpEvent::Failed(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// The I/O boundary has already checked modern routing headers. Revalidate the
/// modern envelope at dispatch, before any operation can access application state.
fn handle_http_request(
    ctx: &mut AppContext,
    opened: &mut StoreIdentity,
    body: &str,
    protocol_version: Option<&str>,
    modern: bool,
    debug: bool,
) -> http_transport::HttpReply {
    if modern {
        let response = match serde_json::from_str::<Value>(body) {
            Ok(request) => handle_modern_request(
                ctx,
                opened,
                &request,
                http_transport::SUPPORTED_VERSIONS,
                debug,
            ),
            Err(error) => mcp_protocol::ProtocolError {
                code: PARSE_ERROR,
                message: format!("Parse error: {error}"),
                data: None,
            }
            .response(&Value::Null),
        };
        return http_transport::HttpReply {
            status: mcp_protocol::http_status(&response),
            body: Some(serialize_response_safe(&response)),
        };
    }
    let failure = |response: JsonRpcResponse| http_transport::HttpReply {
        status: 400,
        body: Some(serialize_response_safe(&response)),
    };
    let request = match parse_request(body) {
        Ok(request) => request,
        Err(response) => return failure(response),
    };
    // MCP IDs are strings or integers, unlike JSON-RPC's broader null/number
    // allowance. An invalid notification must not invoke a mutating tool.
    if request
        .id
        .as_ref()
        .is_some_and(|id| !id.is_string() && !(id.as_i64().is_some() || id.as_u64().is_some()))
        || (request.id.is_none() && !request.method.starts_with("notifications/"))
        || (!request.params.is_null() && !request.params.is_object())
    {
        return failure(JsonRpcResponse::error(
            None,
            INVALID_REQUEST,
            "Invalid MCP request envelope".to_string(),
            None,
        ));
    }
    if request.method == "initialize" {
        let params = &request.params;
        let client_info = params.get("clientInfo");
        if params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .is_none()
            || !params.get("capabilities").is_some_and(Value::is_object)
            || !client_info.is_some_and(|info| {
                info.get("name").is_some_and(Value::is_string)
                    && info.get("version").is_some_and(Value::is_string)
            })
        {
            return failure(JsonRpcResponse::error(
                request.id,
                INVALID_PARAMS,
                "initialize requires protocolVersion, capabilities, and clientInfo name/version"
                    .to_string(),
                None,
            ));
        }
        // Initialization belongs to the legacy profile. Modern clients use
        // per-request metadata and server/discover instead of this handshake.
        let response = initialize_response(request.id, http_transport::PROTOCOL_VERSION);
        return http_transport::HttpReply {
            status: 200,
            body: Some(serialize_response_safe(&response)),
        };
    }
    if protocol_version != Some(http_transport::PROTOCOL_VERSION) {
        return failure(JsonRpcResponse::error(
            request.id,
            INVALID_REQUEST,
            "MCP-Protocol-Version: 2025-11-25 is required after initialization".to_string(),
            None,
        ));
    }
    match handle_request(ctx, opened, body, debug) {
        Some(response) => http_transport::HttpReply {
            status: 200,
            body: Some(serialize_response_safe(&response)),
        },
        None => http_transport::HttpReply {
            status: 202,
            body: None,
        },
    }
}

// Keep socket I/O concurrent without sharing the non-Sync database/archive
// handles or racing read-modify-write updates to feedback and cooldown files.
// Each connection has at most one outstanding request, so an idle client or
// a client that stops reading its responses cannot hold up other agents.
const MAX_TCP_CONNECTIONS: usize = 64;
const MAX_TCP_REQUEST_BYTES: usize = 1024 * 1024;

enum TcpEvent {
    Request {
        line: String,
        reply: mpsc::SyncSender<Option<String>>,
    },
    AcceptError(io::Error),
}

struct TcpConnectionPermit(Arc<AtomicUsize>);

impl Drop for TcpConnectionPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn run_tcp_server(mut ctx: AppContext, listener: std::net::TcpListener, debug: bool) -> Result<()> {
    let (events, requests) = mpsc::sync_channel(MAX_TCP_CONNECTIONS);
    std::thread::Builder::new()
        .name("ms-mcp-accept".to_string())
        .spawn(move || accept_tcp_clients(listener, events))?;

    let mut opened = ctx.store_identity();
    for event in requests {
        match event {
            TcpEvent::Request { line, reply } => {
                let response = handle_wire_request(&mut ctx, &mut opened, &line, debug);
                // Notifications still acknowledge the worker internally so it
                // can read the next request, but emit no bytes on the socket.
                let _ = reply.send(response);
            }
            TcpEvent::AcceptError(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn accept_tcp_clients(listener: std::net::TcpListener, events: mpsc::SyncSender<TcpEvent>) {
    let active = Arc::new(AtomicUsize::new(0));
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                let _ = events.send(TcpEvent::AcceptError(error));
                break;
            }
        };
        // Only the acceptor increments this counter; workers decrement it
        // when their socket closes, including on spawn failure or panic.
        if active.load(Ordering::Relaxed) >= MAX_TCP_CONNECTIONS {
            warn!("MCP TCP connection limit reached; refusing additional client");
            continue;
        }
        active.fetch_add(1, Ordering::Relaxed);
        let permit = TcpConnectionPermit(Arc::clone(&active));
        let events = events.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("ms-mcp-client".to_string())
            .spawn(move || {
                let _permit = permit;
                if let Err(error) = serve_tcp_client(stream, &events) {
                    debug!(%error, "MCP TCP client disconnected");
                }
            })
        {
            warn!(%error, "Unable to start MCP TCP client worker");
        }
    }
}

fn serve_tcp_client(
    stream: std::net::TcpStream,
    events: &mpsc::SyncSender<TcpEvent>,
) -> io::Result<()> {
    stream.set_write_timeout(Some(std::time::Duration::from_secs(30)))?;
    let mut writer = io::BufWriter::new(stream.try_clone()?);
    let mut reader = io::BufReader::new(stream);
    loop {
        let mut bytes = Vec::new();
        let count = io::Read::take(&mut reader, (MAX_TCP_REQUEST_BYTES + 1) as u64)
            .read_until(b'\n', &mut bytes)?;
        if count == 0 {
            return Ok(());
        }
        if count > MAX_TCP_REQUEST_BYTES {
            let error = JsonRpcResponse::error(
                None,
                -32600,
                format!("TCP request exceeds {MAX_TCP_REQUEST_BYTES} bytes"),
                None,
            );
            writeln!(writer, "{}", serialize_response_safe(&error))?;
            writer.flush()?;
            return Ok(());
        }
        let line = String::from_utf8(bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if line.trim().is_empty() {
            continue;
        }
        let (reply, response) = mpsc::sync_channel(1);
        if events.send(TcpEvent::Request { line, reply }).is_err() {
            return Ok(());
        }
        match response.recv() {
            Ok(Some(response)) => {
                writeln!(writer, "{response}")?;
                writer.flush()?;
            }
            Ok(None) => {}
            Err(_) => return Ok(()),
        }
    }
}

fn run_stdio_server(mut ctx: AppContext, debug: bool) -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    // Identity of the backing store we currently have open. Re-checked before
    // each request so a rebuild that renames the state dir out from under us is
    // detected and the DB + search index are reopened (issue #135).
    let mut opened = ctx.store_identity();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                if debug {
                    eprintln!("[ms-mcp] stdin read error: {e}");
                }
                break;
            }
        };

        if line.trim().is_empty() {
            continue;
        }

        if debug {
            eprintln!("[ms-mcp] <- {line}");
        }

        // Handle request - returns None for notifications (no response needed)
        if let Some(response_json) = handle_wire_request(&mut ctx, &mut opened, &line, debug) {
            // Double-check: validate the response is safe (should always pass after sanitization)
            if let Err(e) = validate_mcp_json(&response_json) {
                // This should never happen, but log it if it does
                warn!("MCP response validation failed after sanitization: {}", e);
            }

            if debug {
                eprintln!("[ms-mcp] -> {response_json}");
            }

            if writeln!(stdout, "{response_json}").is_err() {
                break;
            }
            let _ = stdout.flush();
        } else if debug {
            eprintln!("[ms-mcp] -> (no response - notification)");
        }
    }

    if debug {
        eprintln!("[ms-mcp] Server shutting down");
    }

    Ok(())
}

/// Reopen the backing store if it changed on disk since `opened` was recorded.
///
/// A long-running MCP server keeps handles to renamed files after a rebuild
/// moves its state directory aside. Missing or incomplete replacement stores
/// must block tool execution; otherwise acknowledged writes can land in the
/// orphaned database while file-based tracking goes into a different directory.
fn maybe_reopen_stores(
    ctx: &mut AppContext,
    opened: &mut StoreIdentity,
    debug: bool,
) -> Result<()> {
    let mut current = ctx.store_identity();
    let archive_path = ctx.ms_root.join("archive");
    let needs_write_recovery = AppContext::has_pending_write_recovery(&ctx.ms_root)?;
    if current == *opened && !needs_write_recovery {
        return Ok(());
    }
    if !current.db_present() {
        return Err(MsError::Config(
            "MCP backing store is being replaced; retry after the database is available"
                .to_string(),
        ));
    }
    // The general open helpers initialize missing stores. During recovery that
    // would publish an empty index/archive in the middle of someone else's
    // rebuild, so require the replacement components to exist first.
    if !ctx.ms_root.join("index/meta.json").is_file() {
        return Err(MsError::Config(
            "MCP replacement search index is not ready; retry after the rebuild".to_string(),
        ));
    }
    git2::Repository::open(&archive_path)?;

    // A running server does not pass through startup again. Recover ordinary
    // canonical writes and search publication as well as bundle transactions,
    // even when all backing-store inodes are unchanged.
    // A live publisher may still own the lock; return a retryable error instead
    // of blocking every MCP connection behind it.
    let recovery_lock = if needs_write_recovery {
        Some(
            crate::storage::GlobalLock::try_acquire(&ctx.ms_root)?.ok_or_else(|| {
                MsError::TransactionFailed(
                    "skill publication is in progress; retry after it finishes".to_string(),
                )
            })?,
        )
    } else {
        None
    };
    if needs_write_recovery {
        // Connections opened before the publisher can retain stale metadata.
        // Build fresh writer stores only for recovery, then release the Tantivy
        // writer before restoring the server's normal read-only search handle.
        let mut recovery = ctx.clone();
        recovery.db = Arc::new(crate::storage::Database::open(ctx.ms_root.join("ms.db"))?);
        recovery.git = Arc::new(crate::storage::GitArchive::open(&archive_path)?);
        recovery.search = Arc::new(crate::search::SearchIndex::open(ctx.ms_root.join("index"))?);
        recovery.recover_pending_writes()?;
        drop(recovery);
        current = ctx.store_identity();
    }

    let result = match ctx.reopen_stores() {
        Ok(()) => {
            // Do not baseline the new handles against a later replacement
            // that raced this reopen. Leave that change visible to the next
            // request and refuse to use this potentially mixed generation.
            *opened = current;
            if ctx.store_identity() != *opened {
                return Err(MsError::Config(
                    "MCP backing store changed again during recovery; retry the request"
                        .to_string(),
                ));
            }
            if debug {
                eprintln!(
                    "[ms-mcp] Backing store changed on disk; reopened SQLite DB + search index"
                );
            }
            Ok(())
        }
        Err(error) => {
            warn!("MCP: backing store changed on disk but reopen failed (will retry): {error}");
            if debug {
                eprintln!(
                    "[ms-mcp] reopen after store change failed (retry next request): {error}"
                );
            }
            Err(error)
        }
    };
    drop(recovery_lock);
    result
}

/// Distinguish malformed JSON, invalid envelopes, and valid notifications before
/// touching storage. An explicit null ID is a request, not an absent ID.
fn parse_request(line: &str) -> std::result::Result<JsonRpcRequest, JsonRpcResponse> {
    let value: Value = serde_json::from_str(line).map_err(|error| {
        JsonRpcResponse::error(None, PARSE_ERROR, format!("Parse error: {error}"), None)
    })?;
    let id = value.get("id").cloned();
    if !value.is_object()
        || value.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || value.get("method").and_then(Value::as_str).is_none()
        || value
            .get("params")
            .is_some_and(|params| !params.is_object() && !params.is_array())
        || id
            .as_ref()
            .is_some_and(|id| !matches!(id, Value::Null | Value::Number(_) | Value::String(_)))
    {
        return Err(JsonRpcResponse::error(
            None,
            INVALID_REQUEST,
            "Invalid JSON-RPC request".to_string(),
            None,
        ));
    }

    let mut request: JsonRpcRequest = serde_json::from_value(value).map_err(|error| {
        JsonRpcResponse::error(
            None,
            INVALID_REQUEST,
            format!("Invalid request: {error}"),
            None,
        )
    })?;
    // Option<Value> deserialization collapses explicit null and missing fields.
    request.id = id;
    Ok(request)
}

/// Select the stateless profile from each request, never from shared connection
/// state. Legacy clients retain their existing envelopes and notifications.
fn handle_wire_request(
    ctx: &mut AppContext,
    opened: &mut StoreIdentity,
    line: &str,
    debug: bool,
) -> Option<String> {
    if let Ok(request) = serde_json::from_str::<Value>(line)
        && mcp_protocol::is_modern_request(&request)
    {
        return mcp_protocol::dispatch_modern_stream_request(
            &request,
            STREAM_SUPPORTED_VERSIONS,
            SERVER_NAME,
            SERVER_VERSION,
            |request| dispatch_legacy_response(ctx, opened, request, debug),
        )
        .as_ref()
        .map(serialize_response_safe);
    }
    handle_request(ctx, opened, line, debug)
        .as_ref()
        .map(serialize_response_safe)
}

fn handle_modern_request(
    ctx: &mut AppContext,
    opened: &mut StoreIdentity,
    request: &Value,
    supported_versions: &[&str],
    debug: bool,
) -> Value {
    mcp_protocol::dispatch_modern_request(
        request,
        supported_versions,
        SERVER_NAME,
        SERVER_VERSION,
        |request| dispatch_legacy_response(ctx, opened, request, debug),
    )
}

fn dispatch_legacy_response(
    ctx: &mut AppContext,
    opened: &mut StoreIdentity,
    request: &Value,
    debug: bool,
) -> Value {
    handle_request(ctx, opened, &request.to_string(), debug)
        .and_then(|response| serde_json::to_value(response).ok())
        .unwrap_or_else(|| {
            mcp_protocol::ProtocolError {
                code: INTERNAL_ERROR,
                message: "MCP dispatcher did not produce a response".into(),
                data: None,
            }
            .response(request)
        })
}

fn handle_request(
    ctx: &mut AppContext,
    opened: &mut StoreIdentity,
    line: &str,
    debug: bool,
) -> Option<JsonRpcResponse> {
    let request = match parse_request(line) {
        Ok(request) => request,
        Err(response) => return Some(response),
    };
    let notification = request.id.is_none();

    // Protocol discovery and checkpoint inspection remain usable while a
    // rebuild is in progress. Store-backed tools must never use stale handles.
    if request.method == "tools/call"
        && !matches!(
            request.params.get("name").and_then(Value::as_str),
            Some("doctor" | "build_status")
        )
    {
        // Doctor validates its request and opens an isolated, strictly read-only
        // view of the current stores; build_status reads only checkpoint files.
        // Generic reopening can initialize stores or replay journals, so it
        // must not precede either inspection request.
        if let Err(error) = maybe_reopen_stores(ctx, opened, debug) {
            return (!notification).then(|| {
                JsonRpcResponse::error(
                    request.id,
                    INTERNAL_ERROR,
                    format!("MCP backing store unavailable: {error}"),
                    Some(serde_json::json!({"retryable": true})),
                )
            });
        }
    }

    let response = match request.method.as_str() {
        "initialize" => Some(handle_initialize(request.id, &request.params)),
        "initialized" | "notifications/initialized" => handle_initialized(request.id),
        "tools/list" => Some(handle_tools_list(request.id)),
        "tools/call" => Some(handle_tools_call(ctx, request.id, &request.params, debug)),
        "ping" => Some(handle_ping(request.id)),
        "shutdown" => Some(handle_shutdown(request.id)),
        "resources/list" => Some(JsonRpcResponse::success(
            request.id,
            serde_json::json!({"resources": []}),
        )),
        "resources/templates/list" => Some(JsonRpcResponse::success(
            request.id,
            serde_json::json!({"resourceTemplates": []}),
        )),
        _ => Some(JsonRpcResponse::error(
            request.id,
            METHOD_NOT_FOUND,
            format!("Method not found: {}", request.method),
            None,
        )),
    };
    // All valid notifications execute once but emit no envelope, including
    // known methods and failed tool calls. Otherwise the unsolicited response
    // can be mistaken for the next request's response on either transport.
    if notification { None } else { response }
}

fn handle_initialize(id: Option<Value>, _params: &Value) -> JsonRpcResponse {
    initialize_response(id, PROTOCOL_VERSION)
}

fn initialize_response(id: Option<Value>, protocol_version: &str) -> JsonRpcResponse {
    let result = InitializeResult {
        protocol_version: protocol_version.to_string(),
        capabilities: ServerCapabilities {
            tools: ToolsCapability {
                list_changed: false,
            },
        },
        server_info: ServerInfo {
            name: SERVER_NAME.to_string(),
            version: SERVER_VERSION.to_string(),
        },
    };
    JsonRpcResponse::success(id, serde_json::to_value(result).unwrap())
}

fn handle_initialized(id: Option<Value>) -> Option<JsonRpcResponse> {
    // JSON-RPC 2.0: Notifications (no id) MUST NOT receive a response
    // If id is present, respond (unusual but permitted)
    id.map(|id| JsonRpcResponse::success(Some(id), serde_json::json!({})))
}

fn handle_tools_list(id: Option<Value>) -> JsonRpcResponse {
    let result = ToolsListResult {
        tools: define_tools(),
    };
    JsonRpcResponse::success(id, serde_json::to_value(result).unwrap())
}

fn handle_tools_call(
    ctx: &AppContext,
    id: Option<Value>,
    params: &Value,
    debug: bool,
) -> JsonRpcResponse {
    // Extract tool name and arguments
    let name = match params.get("name").and_then(|v| v.as_str()) {
        Some(n) => n,
        None => {
            return JsonRpcResponse::error(
                id,
                INVALID_PARAMS,
                "Missing required parameter: name".to_string(),
                None,
            );
        }
    };

    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or(serde_json::json!({}));

    if debug {
        eprintln!("[ms-mcp] Calling tool: {name} with {arguments:?}");
    }

    // Dispatch to tool handler
    let result = match name {
        "search" => handle_tool_search(ctx, &arguments),
        "load" => handle_tool_load(ctx, &arguments),
        "experiment_load" => handle_tool_experiment_load(ctx, &arguments),
        "experiment_status" => handle_tool_experiment_status(ctx, &arguments),
        "experiment_record" => handle_tool_experiment_record(ctx, &arguments),
        "pack" => handle_tool_pack(ctx, &arguments),
        "deps" => handle_tool_deps(ctx, &arguments),
        "requirements" => handle_tool_requirements(ctx, &arguments),
        "evidence" => handle_tool_evidence(ctx, &arguments),
        "evidence_impact" => handle_tool_evidence_impact(ctx, &arguments),
        "list" => handle_tool_list(ctx, &arguments),
        "show" => handle_tool_show(ctx, &arguments),
        "read_file" => handle_tool_read_file(ctx, &arguments),
        "list_files" => handle_tool_list_files(ctx, &arguments),
        "version_history" => handle_tool_version_history(ctx, &arguments),
        "coverage" => handle_tool_coverage(ctx, &arguments),
        "cross_project" => handle_tool_cross_project(ctx, &arguments),
        "build" => handle_tool_build(ctx, &arguments),
        "build_status" => handle_tool_build_status(ctx, &arguments),
        "version_diff" => handle_tool_version_diff(ctx, &arguments),
        "version_check" => handle_tool_version_check(ctx, &arguments),
        "doctor" => handle_tool_doctor(ctx, &arguments),
        "lint" => handle_tool_lint(ctx, &arguments),
        "suggest" => handle_tool_suggest(ctx, &arguments),
        "feedback" => handle_tool_feedback(ctx, &arguments),
        "outcome" => handle_tool_outcome(ctx, &arguments),
        "reconcile" => handle_tool_reconcile(ctx, &arguments),
        "calibrate" => handle_tool_calibrate(ctx, &arguments),
        "index" => handle_tool_index(ctx, &arguments),
        "validate" => handle_tool_validate(ctx, &arguments),
        "config" => handle_tool_config(ctx, &arguments),
        "safety" => handle_tool_safety(ctx, &arguments),
        "security" => handle_tool_security(ctx, &arguments),
        "dedup" => handle_tool_dedup(ctx, &arguments),
        _ => {
            return JsonRpcResponse::error(
                id,
                INVALID_PARAMS,
                format!("Unknown tool: {name}"),
                None,
            );
        }
    };

    match result {
        Ok(tool_result) => JsonRpcResponse::success(id, serde_json::to_value(tool_result).unwrap()),
        Err(e) => {
            let tool_result = ToolResult::error(e.to_string());
            JsonRpcResponse::success(id, serde_json::to_value(tool_result).unwrap())
        }
    }
}

fn handle_ping(id: Option<Value>) -> JsonRpcResponse {
    JsonRpcResponse::success(id, serde_json::json!({}))
}

fn handle_shutdown(id: Option<Value>) -> JsonRpcResponse {
    JsonRpcResponse::success(id, serde_json::json!({}))
}

// ============================================================================
// Tool Handlers
// ============================================================================

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DepsToolArgs {
    skill: String,
    #[serde(default)]
    graph: bool,
}

fn handle_tool_deps(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: DepsToolArgs = serde_json::from_value(args.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid deps parameters: {err}")))?;
    if args.skill.trim().is_empty() {
        return Err(MsError::ValidationFailed("skill must not be empty".into()));
    }
    let inspection = super::deps::inspect(ctx, &args.skill)?;
    ToolResult::diagnostic(&inspection.to_json(args.graph), inspection.plan.is_ok())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequirementsToolArgs {
    skill: Option<String>,
    #[serde(default)]
    all: bool,
    cwd: Option<String>,
}

fn handle_tool_requirements(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: RequirementsToolArgs = serde_json::from_value(args.clone()).map_err(|err| {
        MsError::ValidationFailed(format!("Invalid requirements parameters: {err}"))
    })?;
    if args.skill.is_some() == args.all {
        return Err(MsError::ValidationFailed(
            "provide exactly one of skill or all=true".into(),
        ));
    }
    if args
        .skill
        .as_deref()
        .is_some_and(|skill| skill.trim().is_empty())
    {
        return Err(MsError::ValidationFailed("skill must not be empty".into()));
    }
    let working_dir = match args.cwd {
        Some(cwd) => {
            if cwd.trim().is_empty() || !std::path::Path::new(&cwd).is_dir() {
                return Err(MsError::ValidationFailed(
                    "cwd must name an existing working directory".into(),
                ));
            }
            std::path::PathBuf::from(cwd)
        }
        None => std::env::current_dir()?,
    };
    if let Some(skill) = args.skill {
        let (report, warnings) = super::requirements::inspect_skill(ctx, &skill, &working_dir)?;
        let mut payload = serde_json::to_value(&report)?;
        payload["warnings"] = serde_json::json!(warnings);
        ToolResult::diagnostic(&payload, report.satisfied)
    } else {
        let catalog = super::requirements::inspect_all(ctx, &working_dir)?;
        ToolResult::diagnostic(&catalog.to_json(), catalog.all_satisfied())
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchToolFilters {
    layer: Option<String>,
    tags: Option<Vec<String>>,
    min_quality: Option<f32>,
    include_deprecated: Option<bool>,
}

#[derive(Deserialize)]
struct SearchToolArgs {
    query: String,
    limit: Option<usize>,
    search_type: Option<String>,
    cwd: Option<std::path::PathBuf>,
    #[serde(default)]
    explain: bool,
    #[serde(default)]
    snippets: bool,
    #[serde(default)]
    filters: SearchToolFilters,
    #[serde(flatten)]
    top_level: SearchToolFilters,
}

fn handle_tool_search(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let input: SearchToolArgs = serde_json::from_value(args.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid search parameters: {err}")))?;
    let search_type = input.search_type.unwrap_or_else(|| "hybrid".to_string());
    if !matches!(search_type.as_str(), "bm25" | "semantic" | "hybrid") {
        return Err(MsError::ValidationFailed(
            "search_type must be bm25, semantic, or hybrid".to_string(),
        ));
    }
    if input.cwd.as_ref().is_some_and(|cwd| !cwd.is_dir()) {
        return Err(MsError::ValidationFailed(
            "cwd must name an existing working directory".to_string(),
        ));
    }
    let min_quality = input.top_level.min_quality.or(input.filters.min_quality);
    if min_quality.is_some_and(|q| !(0.0..=1.0).contains(&q)) {
        return Err(MsError::ValidationFailed(
            "min_quality must be between 0 and 1".to_string(),
        ));
    }
    let search = super::search::SearchArgs {
        query: input.query,
        limit: input.limit.unwrap_or(20),
        layer: input.top_level.layer.or(input.filters.layer),
        tags: None,
        min_quality,
        include_deprecated: input
            .top_level
            .include_deprecated
            .or(input.filters.include_deprecated)
            .unwrap_or(false),
        search_type,
        explain: input.explain,
        snippets: input.snippets,
    };
    let mut filters = search.filters().map_err(MsError::ValidationFailed)?;
    if let Some(tags) = input.top_level.tags.or(input.filters.tags) {
        filters.tags = tags.into_iter().map(|tag| tag.to_lowercase()).collect();
    }
    let output = super::search::search_json(ctx, &search, &filters, input.cwd.as_deref())?;
    Ok(ToolResult::text(output))
}

#[derive(Deserialize)]
struct LoadToolArgs {
    skill: String,
    kind: Option<super::load::LoadKind>,
    #[serde(default)]
    package_versions: Vec<String>,
    session_id: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    full: bool,
    level: Option<String>,
    pack: Option<usize>,
    mode: Option<String>,
    contract: Option<String>,
    contract_id: Option<String>,
    max_per_group: Option<usize>,
    #[serde(default)]
    no_track: bool,
    #[serde(default)]
    for_ntm: bool,
    deps: Option<String>,
}

fn load_tool_options(args: &LoadToolArgs) -> Result<(super::load::LoadArgs, std::path::PathBuf)> {
    let package_versions = args
        .package_versions
        .iter()
        .map(|raw| {
            raw.parse::<crate::core::skill::PackageVersion>()
                .map_err(MsError::ValidationFailed)
        })
        .collect::<Result<Vec<_>>>()?;
    crate::core::skill::check_package_versions(&package_versions)?;
    let session = crate::suggestions::tracking::resolve_session_id(args.session_id.as_deref())?;
    let mode = args
        .mode
        .as_deref()
        .map(|mode| super::load::CliPackMode::from_str(mode, false))
        .transpose()
        .map_err(|err| MsError::ValidationFailed(format!("Invalid packing mode: {err}")))?
        .unwrap_or_default();
    let contract = args
        .contract
        .as_deref()
        .map(|contract| super::load::CliPackContract::from_str(contract, false))
        .transpose()
        .map_err(|err| MsError::ValidationFailed(format!("Invalid packing contract: {err}")))?;
    if contract.is_some() && args.contract_id.is_some() {
        return Err(MsError::ValidationFailed(
            "use either contract or contract_id".to_string(),
        ));
    }
    if (contract.is_some() || args.contract_id.is_some()) && args.pack.is_none() {
        return Err(MsError::ValidationFailed(
            "contract and contract_id require pack".to_string(),
        ));
    }
    if args
        .contract_id
        .as_deref()
        .is_some_and(|id| id.trim().is_empty())
    {
        return Err(MsError::ValidationFailed(
            "contract_id must not be empty".to_string(),
        ));
    }
    let working_dir = if let Some(cwd) = &args.cwd {
        if cwd.trim().is_empty() || !std::path::Path::new(cwd).is_dir() {
            return Err(MsError::ValidationFailed(
                "cwd must name an existing working directory".to_string(),
            ));
        }
        std::path::PathBuf::from(cwd)
    } else {
        std::env::current_dir()?
    };
    if let Some(level) = &args.level {
        if !matches!(
            level.as_str(),
            "minimal" | "overview" | "standard" | "full" | "complete" | "auto"
        ) {
            return Err(MsError::ValidationFailed(
                "level must be one of: minimal, overview, standard, full, complete, auto"
                    .to_string(),
            ));
        }
    }
    let deps = match args.deps.as_deref() {
        None | Some("auto") => super::load::DepsMode::Auto,
        Some("full") => super::load::DepsMode::Full,
        Some("off") => super::load::DepsMode::Off,
        Some(_) => {
            return Err(MsError::ValidationFailed(
                "deps must be one of: auto, full, off".to_string(),
            ));
        }
    };

    // Use the same defaults and resolution as `ms load`, including prerequisite
    // content. A call without disclosure flags must load the skill, not just
    // return the metadata already available from `show`.
    let load_args = super::load::LoadArgs {
        skill: Some(args.skill.clone()),
        kind: args.kind,
        package_versions,
        auto: false,
        no_track: args.no_track,
        session,
        threshold: None,
        max_skills: None,
        confirm: false,
        dry_run: false,
        level: args.level.clone(),
        pack: args.pack,
        mode,
        contract,
        contract_id: args.contract_id.clone(),
        max_per_group: args.max_per_group.unwrap_or(2),
        full: args.full && args.level.is_none() && args.pack.is_none(),
        complete: false,
        deps,
        experiment_id: None,
        variant_id: None,
        for_ntm: args.for_ntm,
    };
    Ok((load_args, working_dir))
}

fn handle_tool_load(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: LoadToolArgs = serde_json::from_value(args.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid load parameters: {err}")))?;
    let (load_args, working_dir) = load_tool_options(&args)?;

    if let Some(meta) =
        super::load::try_load_meta_skill_in_dir(ctx, &load_args, &args.skill, &working_dir)?
    {
        let output = serde_json::json!({
            "type": "meta_skill",
            "cwd": working_dir.display().to_string(),
            "skill_id": meta.meta_skill_id,
            "name": meta.meta_skill_name,
            "content": meta.packed_content,
            "token_estimate": meta.tokens_used,
            "budget": args.pack,
            "slices_included": meta.slices_loaded,
            "slices_skipped": meta.slices_skipped,
            "source_skill_ids": meta.source_skill_ids,
            "usage_receipts": meta.usage_receipts,
            "rule_exposures": meta.rule_exposures,
            "warnings": meta.warnings,
        });
        return Ok(ToolResult::text(serde_json::to_string_pretty(&output)?));
    }

    let loaded = super::load::load_skill_in_dir(ctx, &load_args, &args.skill, &working_dir)?;
    let skill = ctx
        .db
        .get_skill(&loaded.skill_id)?
        .ok_or_else(|| MsError::SkillNotFound(loaded.skill_id.clone()))?;
    let token_estimate = loaded.total_token_count();
    let dependencies = loaded.dependency_payloads();
    let origin = ctx.db.get_skill_origin(&skill.id)?;
    let mut output = serde_json::json!({
        "type": "skill",
        "cwd": working_dir.display().to_string(),
        "skill_id": loaded.skill_id,
        "usage_id": loaded.usage_id,
        "session_id": loaded.session_id,
        "rule_exposures": loaded.rule_exposures,
        "name": loaded.name,
        "description": skill.description,
        "content": loaded.disclosed.body.unwrap_or_default(),
        "layer": skill.source_layer,
        "quality_score": skill.quality_score,
        "level": format!("{:?}", loaded.disclosed.level).to_lowercase(),
        "token_estimate": token_estimate,
        "root_token_estimate": loaded.disclosed.token_estimate,
        "slices_included": loaded.slices_included,
        "inheritance_chain": loaded.inheritance_chain,
        "included_from": loaded.included_from,
        "dependencies_loaded": loaded.dependencies_loaded,
        "dependencies": dependencies,
        "scripts": loaded.disclosed.scripts,
        "references": loaded.disclosed.references,
        "assets": loaded.disclosed.assets,
        "warnings": loaded.warnings,
    });

    output["origin_path"] = serde_json::json!(origin.as_ref().map(|(path, _)| path));
    output["origin_root"] = serde_json::json!(origin.as_ref().map(|(_, root)| root));
    add_companion_manifest(&mut output, origin.as_ref());

    Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrialToolArgs {
    experiment_id: String,
    #[serde(default)]
    package_versions: Vec<String>,
    variant_id: Option<String>,
    metric: Option<String>,
    context: Option<serde_json::Map<String, Value>>,
    session_id: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    full: bool,
    level: Option<String>,
    pack: Option<usize>,
    mode: Option<String>,
    contract: Option<String>,
    contract_id: Option<String>,
    max_per_group: Option<usize>,
    deps: Option<String>,
}

fn handle_tool_experiment_load(ctx: &AppContext, input: &Value) -> Result<ToolResult> {
    let args: TrialToolArgs = serde_json::from_value(input.clone())
        .map_err(|err| MsError::ValidationFailed(format!("invalid trial parameters: {err}")))?;
    let (options, cwd) = load_tool_options(&LoadToolArgs {
        skill: String::new(),
        kind: Some(super::load::LoadKind::Skill),
        package_versions: args.package_versions,
        session_id: args.session_id,
        cwd: args.cwd,
        full: args.full,
        level: args.level,
        pack: args.pack,
        mode: args.mode,
        contract: args.contract,
        contract_id: args.contract_id,
        max_per_group: args.max_per_group,
        no_track: false,
        for_ntm: false,
        deps: args.deps,
    })?;
    let trial = super::experiment::load_trial(
        ctx,
        &args.experiment_id,
        args.metric.as_deref(),
        args.variant_id.as_deref(),
        args.context
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?,
        &cwd,
        options,
    )?;
    ToolResult::diagnostic(&trial.payload(), true)
}

fn handle_tool_experiment_status(ctx: &AppContext, input: &Value) -> Result<ToolResult> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Status {
        experiment_id: String,
        metric: Option<String>,
    }
    let args: Status = serde_json::from_value(input.clone())
        .map_err(|err| MsError::ValidationFailed(format!("invalid status parameters: {err}")))?;
    let status = super::experiment::trial_status(
        ctx,
        &super::experiment::ExperimentStatusArgs {
            experiment_id: args.experiment_id,
            metric: args.metric,
        },
    )?;
    ToolResult::diagnostic(&status, true)
}

fn handle_tool_experiment_record(ctx: &AppContext, input: &Value) -> Result<ToolResult> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Report {
        experiment_id: String,
        variant_id: String,
        usage_id: String,
        session_id: Option<String>,
        metrics: serde_json::Map<String, Value>,
    }
    let args: Report = serde_json::from_value(input.clone())
        .map_err(|err| MsError::ValidationFailed(format!("invalid trial metrics: {err}")))?;
    if args.metrics.is_empty()
        || args.metrics.iter().any(|(key, value)| {
            key.trim().is_empty()
                || key.trim() != key
                || !(value.is_boolean() || value.is_string() || value.is_number())
        })
    {
        return Err(MsError::ValidationFailed(
            "provide named metrics with boolean, string, or numeric values".into(),
        ));
    }
    let (event, replayed) = super::experiment::record_metrics(
        ctx,
        &args.experiment_id,
        &args.variant_id,
        &args.usage_id,
        &serde_json::to_string(&args.metrics)?,
        args.session_id.as_deref(),
    )?;
    ToolResult::diagnostic(
        &serde_json::json!({
            "status": "ok", "event": event, "usage_id": args.usage_id, "replayed": replayed,
        }),
        true,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackToolArgs {
    skill_ids: Vec<String>,
    #[serde(default)]
    package_versions: Vec<String>,
    budget_tokens: usize,
    cwd: Option<String>,
    mode: Option<String>,
    contract: Option<String>,
    contract_id: Option<String>,
    max_per_group: Option<usize>,
    deps: Option<String>,
    #[serde(default)]
    for_ntm: bool,
}

fn handle_tool_pack(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: PackToolArgs = serde_json::from_value(args.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid pack parameters: {err}")))?;
    let options = LoadToolArgs {
        skill: String::new(),
        kind: None,
        package_versions: args.package_versions,
        session_id: None,
        cwd: args.cwd,
        full: false,
        level: None,
        pack: Some(args.budget_tokens),
        mode: args.mode,
        contract: args.contract,
        contract_id: args.contract_id,
        max_per_group: args.max_per_group,
        no_track: true,
        for_ntm: args.for_ntm,
        deps: args.deps,
    };
    let (load_args, working_dir) = load_tool_options(&options)?;
    let packed = super::load::pack_skills_in_dir(ctx, &load_args, &args.skill_ids, &working_dir)?;
    let satisfied = packed.satisfied();
    let status = if satisfied {
        "ok"
    } else if packed.packed.is_empty() {
        "unavailable"
    } else {
        "partial"
    };
    let skills: Vec<_> = packed
        .packed
        .iter()
        .map(|root| match root {
            super::load::PackedRoot::Skill(root) => serde_json::json!({
                "type": "skill",
                "skill_id": root.skill_id,
                "name": root.name,
                "frontmatter": root.disclosed.frontmatter,
                "content": root.disclosed.body,
                "level": root.disclosed.level.name(),
                "token_estimate": root.disclosed.token_estimate,
                "slices_included": root.slices_included,
                "inheritance_chain": root.inheritance_chain,
                "included_from": root.included_from,
                "dependencies_loaded": root.dependencies_loaded,
                "scripts": root.disclosed.scripts,
                "references": root.disclosed.references,
                "assets": root.disclosed.assets,
                "warnings": root.warnings,
            }),
            super::load::PackedRoot::MetaSkill(meta) => serde_json::json!({
                "type": "meta_skill",
                "skill_id": meta.meta_skill_id,
                "name": meta.meta_skill_name,
                "content": meta.packed_content,
                "token_estimate": meta.tokens_used,
                "slices_included": meta.slices_loaded,
                "slices_skipped": meta.slices_skipped,
                "source_skill_ids": meta.source_skill_ids,
                "rule_exposures": meta.rule_exposures,
                "warnings": meta.warnings,
            }),
        })
        .collect();
    let dependencies: Vec<_> = packed
        .packed
        .iter()
        .filter_map(|root| match root {
            super::load::PackedRoot::Skill(skill) => Some(skill),
            super::load::PackedRoot::MetaSkill(_) => None,
        })
        .flat_map(|skill| skill.dependency_payloads())
        .collect();
    ToolResult::diagnostic(
        &serde_json::json!({
            "status": status,
            "selection_order": "caller",
            "cwd": working_dir.display().to_string(),
            "budget_tokens": packed.budget_tokens,
            "token_estimate": packed.total_tokens,
            "remaining_tokens": packed.budget_tokens.saturating_sub(packed.total_tokens),
            "requests": packed.requests,
            "skills": skills,
            "dependencies": dependencies,
        }),
        satisfied,
    )
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EvidenceAction {
    #[default]
    Show,
    Verify,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceToolArgs {
    #[serde(default)]
    action: EvidenceAction,
    skill: String,
    rule_id: Option<String>,
    #[serde(default)]
    excerpts: bool,
    #[serde(default)]
    expand_context: usize,
}

fn handle_tool_evidence(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: EvidenceToolArgs = serde_json::from_value(args.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid evidence parameters: {err}")))?;
    if matches!(args.action, EvidenceAction::Verify) {
        if args.excerpts || args.expand_context != 0 {
            return Err(MsError::ValidationFailed(
                "evidence verify accepts skill and rule_id; excerpt and context retrieval require action=show".into(),
            ));
        }
        let report = super::evidence::audit(ctx, &args.skill, args.rule_id.as_deref())?;
        return ToolResult::diagnostic(&report, report.passed());
    }
    let report = super::evidence::inspect(
        ctx,
        &args.skill,
        args.rule_id.as_deref(),
        args.excerpts,
        args.expand_context,
    )?;
    Ok(ToolResult::text(serde_json::to_string_pretty(
        &report.to_json(),
    )?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceImpactToolArgs {
    session: String,
    message: Option<u32>,
    skill: Option<String>,
    rule_id: Option<String>,
}

fn handle_tool_evidence_impact(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: EvidenceImpactToolArgs = serde_json::from_value(args.clone()).map_err(|err| {
        MsError::ValidationFailed(format!("Invalid evidence_impact parameters: {err}"))
    })?;
    if [
        Some(args.session.as_str()),
        args.skill.as_deref(),
        args.rule_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|s| s.trim().is_empty())
    {
        return Err(MsError::ValidationFailed(
            "session, skill and rule IDs must be nonempty".into(),
        ));
    }
    let graph = super::evidence::render_graph(
        ctx,
        args.skill.as_deref(),
        args.rule_id.as_deref(),
        Some((&args.session, args.message)),
        "json",
    )?;
    Ok(ToolResult::text(graph))
}

fn handle_tool_list(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let limit = args
        .get("limit")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(50) as usize;
    let offset = args
        .get("offset")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as usize;

    let all_skills = ctx.db.list_skills(limit, offset)?;

    let output = serde_json::json!({
        "count": all_skills.len(),
        "skills": all_skills.iter().map(|s| {
            serde_json::json!({
                "id": s.id,
                "name": s.name,
                "description": s.description,
                "layer": s.source_layer,
            })
        }).collect::<Vec<_>>()
    });

    Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VersionHistoryToolArgs {
    skill: String,
    limit: Option<u32>,
}

fn handle_tool_version_history(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: VersionHistoryToolArgs = serde_json::from_value(args.clone()).map_err(|err| {
        MsError::ValidationFailed(format!("Invalid version_history parameters: {err}"))
    })?;
    let report = super::version::history(&ctx.git, &args.skill, args.limit.unwrap_or(20))?;
    Ok(ToolResult::text(serde_json::to_string_pretty(&report)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildStatusToolArgs {
    session_id: Option<String>,
    limit: Option<u32>,
    offset: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CoverageToolArgs {
    view: Option<super::cross_project::CoverageView>,
    query: Option<String>,
    limit: Option<usize>,
    min_sessions: Option<usize>,
    top: Option<usize>,
}

fn handle_tool_coverage(ctx: &AppContext, input: &Value) -> Result<ToolResult> {
    use super::cross_project::{CoverageArgs, CoverageView, coverage_json};
    let args: CoverageToolArgs = serde_json::from_value(input.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid coverage parameters: {err}")))?;
    let request = CoverageArgs {
        view: args.view.unwrap_or(CoverageView::Summary),
        query: args.query.unwrap_or_else(|| "*".into()),
        limit: args.limit.unwrap_or(500),
        min_sessions: args.min_sessions.unwrap_or(5),
        top: args.top,
        cass_path: None,
    };
    if request.query.trim().is_empty()
        || !(1..=10_000).contains(&request.limit)
        || request.min_sessions == 0
    {
        return Err(MsError::ValidationFailed(
            "coverage needs a nonempty query, limit from 1 to 10000 and positive min_sessions"
                .into(),
        ));
    }
    let report = coverage_json(ctx, &request)?;
    let mut result = ToolResult::text(serde_json::to_string_pretty(&report)?);
    if report["status"] == "partial" {
        result.is_error = Some(true);
    }
    Ok(result)
}

#[derive(Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
enum ProjectView {
    #[default]
    Summary,
    Patterns,
    Gaps,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CrossProjectToolArgs {
    #[serde(default)]
    view: ProjectView,
    query: Option<String>,
    limit: Option<usize>,
    top: Option<usize>,
    #[serde(default)]
    include_unknown: bool,
    min_sessions: Option<usize>,
    min_occurrences: Option<usize>,
    min_projects: Option<usize>,
    search_limit: Option<usize>,
    min_score: Option<f32>,
}

fn handle_tool_cross_project(ctx: &AppContext, input: &Value) -> Result<ToolResult> {
    use super::cross_project::{
        CrossProjectCommand, CrossProjectGapsArgs, CrossProjectPatternsArgs,
        CrossProjectSummaryArgs, analysis_json,
    };
    let args: CrossProjectToolArgs = serde_json::from_value(input.clone()).map_err(|err| {
        MsError::ValidationFailed(format!("Invalid cross_project parameters: {err}"))
    })?;
    let summary = args.view == ProjectView::Summary;
    let query = args.query.unwrap_or_else(|| "*".into());
    let limit = args.limit.unwrap_or(if summary { 1000 } else { 200 });
    let top = args.top.unwrap_or(20);
    let include_unknown = args.include_unknown;
    if query.trim().is_empty()
        || query.chars().any(char::is_control)
        || !(1..=10_000).contains(&limit)
        || args.min_sessions == Some(0)
        || args.min_occurrences == Some(0)
        || args.min_projects == Some(0)
        || args.search_limit == Some(0)
        || args
            .min_score
            .is_some_and(|score| !score.is_finite() || score < 0.0)
    {
        return Err(MsError::ValidationFailed(
            "Use a nonempty query, limit from 1 to 10000, positive thresholds and a finite nonnegative score".into(),
        ));
    }
    if (summary && (args.min_occurrences.is_some() || args.min_projects.is_some()))
        || (!summary && args.min_sessions.is_some())
        || (args.view != ProjectView::Gaps
            && (args.search_limit.is_some() || args.min_score.is_some()))
    {
        return Err(MsError::ValidationFailed(
            "min_sessions is for summary, min_projects and min_occurrences are for patterns or gaps, and score and search thresholds require gaps".into(),
        ));
    }
    let min_occurrences = args.min_occurrences.unwrap_or(2);
    let min_projects = args.min_projects.unwrap_or(2);
    let command = match args.view {
        ProjectView::Summary => CrossProjectCommand::Summary(CrossProjectSummaryArgs {
            query,
            limit,
            top,
            include_unknown,
            min_sessions: args.min_sessions.unwrap_or(1),
            cass_path: None,
        }),
        ProjectView::Patterns => CrossProjectCommand::Patterns(CrossProjectPatternsArgs {
            query,
            limit,
            top,
            include_unknown,
            min_occurrences,
            min_projects,
            cass_path: None,
        }),
        ProjectView::Gaps => CrossProjectCommand::Gaps(CrossProjectGapsArgs {
            query,
            limit,
            top,
            include_unknown,
            min_occurrences,
            min_projects,
            cass_path: None,
            search_limit: args.search_limit.unwrap_or(3),
            min_score: args.min_score.unwrap_or(0.0),
        }),
    };
    let report = analysis_json(ctx, &command)?;
    Ok(ToolResult::text(serde_json::to_string_pretty(&report)?))
}

fn handle_tool_build(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let mut report = super::build::run_mcp(ctx, args)?;
    // Partial publication is recoverable. Keep the session ID even on a
    // reader refresh failure, so the caller can inspect the existing build.
    ctx.cache.clear();
    if let Err(err) = ctx.search.reload() {
        report["reload_error"] = Value::String(err.to_string());
    }
    let mut result = ToolResult::text(serde_json::to_string_pretty(&report)?);
    if !matches!(
        report["status"].as_str(),
        Some("complete" | "no_new_sessions")
    ) || !report["reload_error"].is_null()
    {
        result.is_error = Some(true);
    }
    Ok(result)
}

fn handle_tool_build_status(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: BuildStatusToolArgs = serde_json::from_value(args.clone()).map_err(|err| {
        MsError::ValidationFailed(format!("Invalid build_status parameters: {err}"))
    })?;
    let report = super::build::status::inspect(
        &ctx.ms_root,
        args.session_id.as_deref(),
        args.limit.unwrap_or(20),
        args.offset.unwrap_or(0),
    )?;
    Ok(ToolResult::text(serde_json::to_string_pretty(&report)?))
}

fn handle_tool_version_check(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: super::version::VersionCheckArgs =
        serde_json::from_value(args.clone()).map_err(|err| {
            MsError::ValidationFailed(format!("Invalid version_check parameters: {err}"))
        })?;
    let report = super::version::check_upgrade(&ctx.git, &args)?;
    Ok(ToolResult::text(serde_json::to_string_pretty(&report)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VersionDiffToolArgs {
    skill: String,
    from: String,
    to: Option<String>,
}

fn handle_tool_version_diff(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: VersionDiffToolArgs = serde_json::from_value(args.clone()).map_err(|err| {
        MsError::ValidationFailed(format!("Invalid version_diff parameters: {err}"))
    })?;
    let report = super::version::diff(
        &ctx.git,
        &args.skill,
        &args.from,
        args.to.as_deref().unwrap_or("HEAD"),
    )?;
    Ok(ToolResult::text(serde_json::to_string_pretty(&report)?))
}

const MAX_COMPANION_READ_BYTES: u64 = 1024 * 1024;
const DEFAULT_COMPANION_READ_LINES: usize = 400;
const MAX_COMPANION_READ_LINES: usize = 10_000;
const DEFAULT_COMPANION_LIST_LIMIT: usize = 200;
const MAX_COMPANION_LIST_LIMIT: usize = 500;

#[derive(Debug, Default)]
struct CompanionManifest {
    skill_dir: Option<String>,
    files: Vec<String>,
    references: Vec<String>,
    scripts: Vec<String>,
    entries: Vec<CompanionManifestEntry>,
    warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct CompanionManifestEntry {
    path: String,
    kind: &'static str,
    size_bytes: u64,
    executable: bool,
}

fn is_script_path(path: &str) -> bool {
    matches!(
        Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str()),
        Some(
            "sh" | "bash"
                | "zsh"
                | "py"
                | "rb"
                | "js"
                | "mjs"
                | "ts"
                | "rs"
                | "go"
                | "pl"
                | "php"
                | "ps1"
                | "bat"
                | "cmd"
        )
    )
}

fn companion_manifest(origin: Option<&(String, String)>) -> CompanionManifest {
    let Some((origin_path, _)) = origin else {
        return CompanionManifest::default();
    };
    let Some(skill_dir) = Path::new(origin_path).parent() else {
        return CompanionManifest::default();
    };
    let Ok(root) = skill_dir.canonicalize() else {
        return CompanionManifest {
            skill_dir: Some(skill_dir.display().to_string()),
            warnings: vec!["skill directory could not be canonicalized".to_string()],
            ..Default::default()
        };
    };

    let mut manifest = CompanionManifest {
        skill_dir: Some(root.display().to_string()),
        ..Default::default()
    };
    let walker = WalkDir::new(&root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            !name.starts_with('.') && !matches!(name.as_ref(), "node_modules" | ".git")
        });
    for entry in walker.filter_map(std::result::Result::ok) {
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(&root) else {
            continue;
        };
        if relative == Path::new("SKILL.md")
            || relative.components().any(|component| {
                matches!(component, Component::Normal(name) if name.to_string_lossy().starts_with('.'))
            })
        {
            continue;
        }
        let relative = relative.to_string_lossy().replace('\\', "/");
        let kind = if relative.starts_with("references/") {
            "reference"
        } else if relative.starts_with("scripts/")
            || (!relative.contains('/') && is_script_path(&relative))
        {
            "script"
        } else if relative.starts_with("tests/") {
            "test"
        } else if relative.starts_with("assets/") {
            "asset"
        } else {
            "companion"
        };
        let Ok(metadata) = entry.metadata() else {
            manifest
                .warnings
                .push(format!("could not read metadata for {relative}"));
            continue;
        };
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;
        manifest.entries.push(CompanionManifestEntry {
            path: relative.clone(),
            kind,
            size_bytes: metadata.len(),
            executable,
        });
        manifest.files.push(relative.clone());
        if relative.starts_with("references/") {
            manifest.references.push(relative);
        } else if relative.starts_with("scripts/")
            || (!relative.contains('/') && is_script_path(&relative))
        {
            manifest.scripts.push(relative);
        }
    }
    manifest.files.sort();
    manifest.references.sort();
    manifest.scripts.sort();
    manifest
        .entries
        .sort_by(|left, right| left.path.cmp(&right.path));
    manifest
}

fn add_companion_manifest(output: &mut Value, origin: Option<&(String, String)>) {
    let manifest = companion_manifest(origin);
    output["skill_dir"] = serde_json::json!(manifest.skill_dir);
    output["files"] = serde_json::json!(manifest.files);
    output["references"] = serde_json::json!(manifest.references);
    output["scripts"] = serde_json::json!(manifest.scripts);
    output["companion_manifest"] = serde_json::json!(manifest.entries);
    output["companion_warnings"] = serde_json::json!(manifest.warnings);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListFilesToolArgs {
    skill: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

fn handle_tool_list_files(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: ListFilesToolArgs = serde_json::from_value(args.clone()).map_err(|err| {
        MsError::ValidationFailed(format!("Invalid list_files parameters: {err}"))
    })?;
    let skill = resolve_skill(ctx, &args.skill)?;
    let origin = ctx.db.get_skill_origin(&skill.id)?;
    let manifest = companion_manifest(origin.as_ref());
    let offset = args.offset.unwrap_or(0);
    let limit = args.limit.unwrap_or(DEFAULT_COMPANION_LIST_LIMIT);
    if limit == 0 || limit > MAX_COMPANION_LIST_LIMIT {
        return Err(MsError::ValidationFailed(format!(
            "limit must be 1..={MAX_COMPANION_LIST_LIMIT}"
        )));
    }
    let total = manifest.entries.len();
    let files = manifest
        .entries
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect::<Vec<_>>();
    let next_offset = (offset + files.len() < total).then_some(offset + files.len());
    let output = serde_json::json!({
        "skill": skill.id,
        "skill_dir": manifest.skill_dir,
        "offset": offset,
        "limit": limit,
        "total": total,
        "next_offset": next_offset,
        "files": files,
        "warnings": manifest.warnings,
    });
    Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
}

fn resolve_skill(ctx: &AppContext, skill_id: &str) -> Result<crate::storage::SkillRecord> {
    if let Some(skill) = ctx.db.get_skill(skill_id)? {
        return Ok(skill);
    }
    if let Some(alias) = ctx.db.resolve_alias(skill_id)? {
        return ctx
            .db
            .get_skill(&alias.canonical_id)?
            .ok_or_else(|| MsError::SkillNotFound(skill_id.to_string()));
    }
    Err(MsError::SkillNotFound(skill_id.to_string()))
}

fn resolve_companion_path(
    ctx: &AppContext,
    skill_id: &str,
    relative_path: &str,
) -> Result<(String, PathBuf)> {
    if relative_path.is_empty() || relative_path.contains('\\') {
        return Err(MsError::ValidationFailed(
            "path must be a non-empty relative path using '/' separators".to_string(),
        ));
    }
    let relative = Path::new(relative_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(MsError::ValidationFailed(
            "path must stay relative to the indexed skill directory".to_string(),
        ));
    }
    let skill = resolve_skill(ctx, skill_id)?;
    let Some((origin_path, _)) = ctx.db.get_skill_origin(&skill.id)? else {
        return Err(MsError::ValidationFailed(
            "skill has no indexed filesystem origin".to_string(),
        ));
    };
    let skill_dir = Path::new(&origin_path)
        .parent()
        .ok_or_else(|| MsError::ValidationFailed("skill origin has no parent directory".into()))?
        .canonicalize()
        .map_err(|error| {
            MsError::ValidationFailed(format!("cannot resolve skill directory: {error}"))
        })?;
    let target = crate::security::path_policy::canonicalize_with_root(
        &skill_dir.join(relative),
        &skill_dir,
    )?;
    if !target.is_file() {
        return Err(MsError::ValidationFailed(
            "companion path is not a regular file".to_string(),
        ));
    }
    Ok((skill_dir.display().to_string(), target))
}

fn handle_tool_read_file(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let skill_id = args.get("skill").and_then(Value::as_str).ok_or_else(|| {
        MsError::ValidationFailed("Missing required parameter: skill".to_string())
    })?;
    let relative_path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| MsError::ValidationFailed("Missing required parameter: path".to_string()))?;
    let start_line = args.get("start_line").and_then(Value::as_u64).unwrap_or(1);
    let max_lines = args
        .get("max_lines")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_COMPANION_READ_LINES as u64);
    if start_line == 0 || max_lines == 0 || max_lines > MAX_COMPANION_READ_LINES as u64 {
        return Err(MsError::ValidationFailed(format!(
            "start_line must be >= 1 and max_lines must be 1..={MAX_COMPANION_READ_LINES}"
        )));
    }
    let (skill_dir, target) = resolve_companion_path(ctx, skill_id, relative_path)?;
    let file = std::fs::File::open(&target)?;
    let mut reader = BufReader::new(file);
    let start = start_line as usize;
    let wanted = max_lines as usize;
    let mut line = String::new();
    let mut line_number = 0usize;
    let mut lines = Vec::with_capacity(wanted);
    let mut output_bytes = 0usize;
    let mut truncated = false;
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        line_number += 1;
        if line_number < start {
            continue;
        }
        if lines.len() >= wanted || output_bytes + line.len() > MAX_COMPANION_READ_BYTES as usize {
            truncated = true;
            break;
        }
        output_bytes += line.len();
        lines.push(line.trim_end_matches(['\r', '\n']).to_string());
    }
    let output = serde_json::json!({
        "skill": skill_id,
        "skill_dir": skill_dir,
        "path": relative_path,
        "start_line": start_line,
        "line_count": lines.len(),
        "content": lines.join("\n"),
        "truncated": truncated,
    });
    Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
}

fn handle_tool_show(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let skill_id = args.get("skill").and_then(|v| v.as_str()).ok_or_else(|| {
        MsError::ValidationFailed("Missing required parameter: skill".to_string())
    })?;

    let full = args
        .get("full")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    let skill = resolve_skill(ctx, skill_id)?;
    let origin = ctx.db.get_skill_origin(&skill.id)?;

    let mut output = if full {
        serde_json::json!({
            "id": skill.id,
            "name": skill.name,
            "description": skill.description,
            "layer": skill.source_layer,
            "quality_score": skill.quality_score,
            "is_deprecated": skill.is_deprecated,
            "content": skill.body,
        })
    } else {
        serde_json::json!({
            "id": skill.id,
            "name": skill.name,
            "description": skill.description,
            "layer": skill.source_layer,
        })
    };

    output["origin_path"] = serde_json::json!(origin.as_ref().map(|(path, _)| path));
    output["origin_root"] = serde_json::json!(origin.as_ref().map(|(_, root)| root));
    add_companion_manifest(&mut output, origin.as_ref());

    Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DoctorToolArgs {
    #[serde(default)]
    fix: bool,
    check: Option<String>,
    #[serde(default)]
    comprehensive: bool,
}

fn handle_tool_doctor(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: DoctorToolArgs = serde_json::from_value(args.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid doctor parameters: {err}")))?;
    let report = super::doctor::inspect(
        ctx,
        &super::doctor::DoctorArgs {
            fix: args.fix,
            check: args.check,
            comprehensive: args.comprehensive,
            check_lock: false,
            break_lock: false,
        },
    )?;
    ToolResult::diagnostic(&report, report.is_healthy())
}

fn handle_tool_lint(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    // Get skill content - either from path or skill ID
    let (content, source) = if let Some(path) = args.get("path").and_then(|v| v.as_str()) {
        let content = std::fs::read_to_string(path)
            .map_err(|e| MsError::Config(format!("Failed to read {path}: {e}")))?;
        (content, path.to_string())
    } else if let Some(skill_id) = args.get("skill").and_then(|v| v.as_str()) {
        // Read from git archive
        let spec = ctx.git.read_skill(skill_id)?;
        let content = crate::core::spec_lens::compile_markdown(&spec);
        (content, format!("skill:{skill_id}"))
    } else {
        return Err(MsError::ValidationFailed(
            "Either 'path' or 'skill' parameter is required".to_string(),
        ));
    };

    // Parse the skill
    let spec =
        parse_markdown(&content).map_err(|e| MsError::InvalidSkill(format!("{source}: {e}")))?;

    // Build validation config
    let mut config = ValidationConfig::new();
    if args
        .get("strict")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        config = config.strict();
    }

    // Build engine with rules
    let mut engine = ValidationEngine::new(config);

    // Filter rules if specified
    let rules_filter: Option<std::collections::HashSet<&str>> = args
        .get("rules")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect());

    for rule in all_rules() {
        if let Some(ref filter) = rules_filter {
            if !filter.contains(rule.id()) {
                continue;
            }
        }
        engine.register(rule);
    }

    // Run validation
    let result = engine.validate(&spec);

    // Build output
    let output = serde_json::json!({
        "source": source,
        "skill_id": spec.metadata.id,
        "passed": result.passed,
        "error_count": result.error_count(),
        "warning_count": result.warning_count(),
        "info_count": result.infos().count(),
        "diagnostics": result.diagnostics.iter().map(|d| {
            serde_json::json!({
                "rule_id": d.rule_id,
                "severity": format!("{}", d.severity),
                "category": format!("{}", d.category),
                "message": d.message,
                "span": d.span.as_ref().map(|s| serde_json::json!({
                    "start_line": s.start_line,
                    "start_col": s.start_col,
                    "end_line": s.end_line,
                    "end_col": s.end_col,
                })),
                "suggestion": d.suggestion,
                "fix_available": d.fix_available,
            })
        }).collect::<Vec<_>>()
    });

    Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SuggestToolArgs {
    cwd: Option<String>,
    session_id: Option<String>,
    file: Option<std::path::PathBuf>,
    query: Option<String>,
    limit: Option<usize>,
    #[serde(default)]
    explain: bool,
    threshold: Option<f32>,
    domain: Option<String>,
    #[serde(default)]
    discover: bool,
    #[serde(default)]
    personal: bool,
    budget: Option<usize>,
    pack: Option<usize>,
    mode: Option<String>,
    max_per_group: Option<usize>,
    #[serde(default)]
    load: bool,
    top: Option<usize>,
    #[serde(default)]
    ignore_cooldowns: bool,
    #[serde(default)]
    no_bandit: bool,
    #[serde(default)]
    for_ntm: bool,
    agents: Option<usize>,
    objective: Option<crate::meta_skills::swarm::PackObjective>,
    #[serde(default)]
    replicate_pitfalls: bool,
}

fn handle_tool_suggest(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: SuggestToolArgs = serde_json::from_value(args.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid suggest parameters: {err}")))?;
    if let Some(cwd) = &args.cwd {
        if cwd.trim().is_empty() || !std::path::Path::new(cwd).is_dir() {
            return Err(MsError::ValidationFailed(
                "cwd must name an existing working directory".to_string(),
            ));
        }
    }
    if args
        .domain
        .as_deref()
        .is_some_and(|domain| domain.trim().is_empty())
    {
        return Err(MsError::ValidationFailed(
            "domain must not be empty".to_string(),
        ));
    }

    let threshold = args.threshold.unwrap_or(0.3);
    let suggest_args = super::suggest::SuggestArgs {
        query: args.query,
        session: args.session_id,
        limit: args.limit.unwrap_or(5),
        discover: args.discover,
        personal: args.personal,
        explain: args.explain,
        domain: args.domain,
        load: args.load,
        top: args.top.unwrap_or(3),
        cwd: args.cwd,
        file: args.file,
        budget: args.budget,
        pack: args.pack,
        mode: super::load::CliPackMode::from_str(args.mode.as_deref().unwrap_or("balanced"), false)
            .map_err(MsError::ValidationFailed)?,
        max_per_group: args.max_per_group.unwrap_or(2),
        ignore_cooldowns: args.ignore_cooldowns,
        reset_cooldowns: false,
        no_bandit: args.no_bandit,
        bandit_exploration: None,
        reset_bandit: false,
        for_ntm: args.for_ntm,
        agents: args.agents,
        objective: args.objective,
        replicate_pitfalls: args.replicate_pitfalls,
    };

    // Selection, budgets, cooldowns, and feedback share the CLI pipeline.
    // Only this adapter renders the MCP response; no command output may reach
    // the JSON-RPC stream before the response envelope.
    let mut suggest_ctx = ctx.clone();
    suggest_ctx.output_format = OutputFormat::Json;
    suggest_ctx.robot_mode = true;
    let recommendations = super::suggest::recommend(&suggest_ctx, &suggest_args, Some(threshold))?;
    let suggestions = &recommendations.output;
    let contexts: Vec<_> = recommendations
        .detected_contexts
        .iter()
        .map(|project| {
            serde_json::json!({
                "project_type": format!("{:?}", project.project_type),
                "confidence": project.confidence,
                "marker_path": project.marker_path.display().to_string(),
                "marker_pattern": project.marker_pattern,
            })
        })
        .collect();

    let mut output = serde_json::json!({
        "status": "ok",
        "cwd": suggestions.context.cwd,
        "threshold": threshold,
        "detected_contexts": contexts,
        "context": suggestions.context,
        "count": suggestions.suggestions.len(),
        "suggestions": suggestions.suggestions.iter().map(|item| {
            suggestion_tool_item(item, suggest_args.explain)
        }).collect::<Vec<_>>(),
        "discovery_suggestions": suggestions.discovery_suggestions.iter().map(|item| {
            suggestion_tool_item(item, suggest_args.explain)
        }).collect::<Vec<_>>(),
        "loaded_skills": suggestions.loaded_skills,
    });
    if let Some(plan) = &suggestions.swarm_plan {
        output["swarm_plan"] = serde_json::to_value(plan)?;
    }

    Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
}

fn suggestion_tool_item(
    suggestion: &crate::cli::formatters::SuggestionItem,
    explain: bool,
) -> Value {
    let mut item = serde_json::json!({
        "skill_id": suggestion.skill_id,
        "kind": suggestion.kind,
        "source_skill_ids": suggestion.source_skill_ids,
        "name": suggestion.name,
        "description": suggestion.description,
        "score": suggestion.confidence,
        "is_discovery": suggestion.is_discovery,
        "tags": suggestion.tags,
        "requirements": suggestion.requirements,
    });
    if let Some(pack) = &suggestion.pack {
        item["pack_budget"] = serde_json::json!(pack.pack_budget);
        item["packed_token_estimate"] = serde_json::json!(pack.packed_token_estimate);
        item["slice_count"] = serde_json::json!(pack.slice_count);
        item["dependencies"] = serde_json::json!(pack.dependencies);
    }
    if explain {
        item["explanation"] = serde_json::json!(
            suggestion
                .reason
                .as_deref()
                .unwrap_or("Ranked from working context and usage history")
        );
        if let Some(breakdown) = &suggestion.breakdown {
            item["breakdown"] = serde_json::json!(breakdown);
        }
    }
    item
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FeedbackToolArgs {
    skill_id: String,
    helpful: bool,
    comment: Option<String>,
    session_id: Option<String>,
    usage_id: Option<String>,
    #[serde(rename = "context")]
    _legacy_context: Option<serde_json::Map<String, Value>>,
}

fn handle_tool_feedback(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: FeedbackToolArgs = serde_json::from_value(args.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid feedback parameters: {err}")))?;
    let feedback_type = if args.helpful { "positive" } else { "negative" };
    let result = crate::suggestions::learning::record_feedback(
        ctx,
        &args.skill_id,
        feedback_type,
        None,
        args.comment.as_deref(),
        crate::suggestions::learning::FeedbackTarget {
            session_id: args.session_id.as_deref(),
            usage_id: args.usage_id.as_deref(),
        },
    )?;

    let output = serde_json::json!({
        "recorded": true,
        "skill_id": result.record.skill_id,
        "feedback_id": result.record.id,
        "helpful": args.helpful,
        "comment": args.comment,
        "usage_id": result.usage_id,
        "session_id": result.session_id,
        "replayed": result.replayed,
    });

    Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OutcomeToolArgs {
    skill_id: String,
    success: bool,
    session_id: Option<String>,
    usage_id: Option<String>,
    rule_id: Option<String>,
    followed: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReconcileToolArgs {
    usage_id: String,
    #[serde(default)]
    apply: bool,
}

fn handle_tool_reconcile(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: ReconcileToolArgs = serde_json::from_value(args.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid reconcile parameters: {err}")))?;
    let report = super::feedback::reconcile(ctx, &args.usage_id, args.apply)?;
    Ok(ToolResult::text(serde_json::to_string_pretty(&report)?))
}

fn handle_tool_outcome(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    // Explicit nulls must not silently turn a malformed rule report into a
    // whole-skill outcome or an observation that claims the rule was followed.
    if args.get("rule_id").is_some_and(Value::is_null)
        || args.get("followed").is_some_and(Value::is_null)
    {
        return Err(MsError::ValidationFailed(
            "rule_id and followed must not be null when supplied".to_string(),
        ));
    }
    let args: OutcomeToolArgs = serde_json::from_value(args.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid outcome parameters: {err}")))?;
    if let Some(rule_id) = &args.rule_id {
        let result = crate::suggestions::rules::record_rule_outcome(
            ctx,
            &args.skill_id,
            rule_id,
            args.success,
            args.followed.unwrap_or(true),
            crate::suggestions::learning::FeedbackTarget {
                session_id: args.session_id.as_deref(),
                usage_id: args.usage_id.as_deref(),
            },
        )?;
        let output = serde_json::json!({
            "recorded": true,
            "skill_id": result.skill_id,
            "rule_id": result.rule_id,
            "content_hash": result.content_hash,
            "success": result.success,
            "followed": result.followed,
            "usage_id": result.usage_id,
            "session_id": result.session_id,
            "replayed": result.replayed,
        });
        return Ok(ToolResult::text(serde_json::to_string_pretty(&output)?));
    }
    if args.followed.is_some() {
        return Err(MsError::ValidationFailed(
            "followed requires rule_id".to_string(),
        ));
    }
    let result = crate::suggestions::learning::record_outcome(
        ctx,
        &args.skill_id,
        args.success,
        crate::suggestions::learning::FeedbackTarget {
            session_id: args.session_id.as_deref(),
            usage_id: args.usage_id.as_deref(),
        },
    )?;
    let output = serde_json::json!({
        "recorded": true,
        "skill_id": result.skill_id,
        "success": args.success,
        "usage_id": result.usage_id,
        "session_id": result.session_id,
        "replayed": result.replayed,
    });
    Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CalibrateToolArgs {
    skill_id: String,
    #[serde(default = "default_calibration_min_observations")]
    min_observations: u64,
    #[serde(default)]
    dry_run: bool,
}

fn default_calibration_min_observations() -> u64 {
    5
}

fn handle_tool_calibrate(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: CalibrateToolArgs = serde_json::from_value(args.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid calibrate parameters: {err}")))?;
    if args.skill_id.trim().is_empty() {
        return Err(MsError::ValidationFailed(
            "skill_id must not be empty".to_string(),
        ));
    }
    let report = super::calibrate::evaluate(
        ctx,
        &super::calibrate::CalibrateArgs {
            skill: args.skill_id,
            min_observations: args.min_observations,
            dry_run: args.dry_run,
        },
    )?;
    Ok(ToolResult::text(serde_json::to_string_pretty(&report)?))
}

#[derive(Deserialize)]
struct IndexToolArgs {
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    force: bool,
}

fn handle_tool_index(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let args: IndexToolArgs = serde_json::from_value(args.clone())
        .map_err(|err| MsError::ValidationFailed(format!("Invalid index parameters: {err}")))?;
    if args.paths.iter().any(|path| path.trim().is_empty()) {
        return Err(MsError::ValidationFailed(
            "index paths must not be empty".to_string(),
        ));
    }
    let index_args = super::index::IndexArgs {
        paths: args.paths,
        force: args.force,
        watch: false,
        all: false,
        from_ru: false,
    };

    // Keep the server's normal read-only handle: the writer lock belongs only
    // to this request and is released on success and failure alike. Reuse the
    // CLI pipeline for locking, validation, dual persistence, and embeddings.
    let mut index_ctx = ctx.clone();
    if index_ctx.search.is_readonly() {
        index_ctx.search =
            std::sync::Arc::new(crate::search::SearchIndex::open(ctx.ms_root.join("index"))?);
    }
    index_ctx.output_format = OutputFormat::Json;
    index_ctx.robot_mode = true;
    let mut report = Value::Null;
    let indexed = super::index::run_into(&index_ctx, &index_args, Some(&mut report));
    drop(index_ctx);

    // Readers must see this request's commit immediately, including any valid
    // skills persisted before a partial failure. Do not wait for Tantivy's
    // delayed reload or leave cached results from before the index operation.
    ctx.cache.clear();
    let reloaded = ctx.search.reload();
    indexed?;
    reloaded?;

    let mut result = ToolResult::text(serde_json::to_string_pretty(&report)?);
    if report["status"] == "partial" {
        result.is_error = Some(true);
    }
    Ok(result)
}

fn handle_tool_validate(_ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    // Get content from either content param or path
    let (content, source) = if let Some(content) = args.get("content").and_then(|v| v.as_str()) {
        (content.to_string(), "inline".to_string())
    } else if let Some(path) = args.get("path").and_then(|v| v.as_str()) {
        let content = std::fs::read_to_string(path)
            .map_err(|e| MsError::Config(format!("Failed to read {path}: {e}")))?;
        (content, path.to_string())
    } else {
        return Err(MsError::ValidationFailed(
            "Either 'content' or 'path' parameter is required".to_string(),
        ));
    };

    // Parse the skill
    let spec =
        parse_markdown(&content).map_err(|e| MsError::InvalidSkill(format!("{source}: {e}")))?;

    // Build validation engine
    let config = ValidationConfig::new();
    let mut engine = ValidationEngine::new(config);

    for rule in all_rules() {
        engine.register(rule);
    }

    // Run validation
    let result = engine.validate(&spec);

    let output = serde_json::json!({
        "source": source,
        "valid": result.passed,
        "skill_id": spec.metadata.id,
        "skill_name": spec.metadata.name,
        "error_count": result.error_count(),
        "warning_count": result.warning_count(),
        "errors": result.errors().map(|d| {
            serde_json::json!({
                "rule_id": d.rule_id,
                "message": d.message,
                "suggestion": d.suggestion,
            })
        }).collect::<Vec<_>>(),
        "warnings": result.warnings().map(|d| {
            serde_json::json!({
                "rule_id": d.rule_id,
                "message": d.message,
            })
        }).collect::<Vec<_>>(),
    });

    Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
}

fn handle_tool_config(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("list");

    let key = args.get("key").and_then(|v| v.as_str());

    match action {
        "list" => {
            // Return config summary
            let output = serde_json::json!({
                "action": "list",
                "config": {
                    "skill_paths": {
                        "global": ctx.config.skill_paths.global,
                        "project": ctx.config.skill_paths.project,
                        "local": ctx.config.skill_paths.local,
                        "community": ctx.config.skill_paths.community,
                    },
                    "search": {
                        "use_embeddings": ctx.config.search.use_embeddings,
                        "bm25_weight": ctx.config.search.bm25_weight,
                        "semantic_weight": ctx.config.search.semantic_weight,
                    },
                    "cache": {
                        "enabled": ctx.config.cache.enabled,
                        "max_size_mb": ctx.config.cache.max_size_mb,
                        "ttl_seconds": ctx.config.cache.ttl_seconds,
                    },
                }
            });
            Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
        }
        "get" => {
            let key = key.ok_or_else(|| {
                MsError::ValidationFailed("'key' parameter required for get action".to_string())
            })?;

            // Get specific config value
            let value = match key {
                "skill_paths.global" => serde_json::to_value(&ctx.config.skill_paths.global)?,
                "skill_paths.project" => serde_json::to_value(&ctx.config.skill_paths.project)?,
                "skill_paths.local" => serde_json::to_value(&ctx.config.skill_paths.local)?,
                "skill_paths.community" => serde_json::to_value(&ctx.config.skill_paths.community)?,
                "search.use_embeddings" => serde_json::to_value(ctx.config.search.use_embeddings)?,
                "search.bm25_weight" => serde_json::to_value(ctx.config.search.bm25_weight)?,
                "search.semantic_weight" => {
                    serde_json::to_value(ctx.config.search.semantic_weight)?
                }
                "cache.enabled" => serde_json::to_value(ctx.config.cache.enabled)?,
                "cache.max_size_mb" => serde_json::to_value(ctx.config.cache.max_size_mb)?,
                "cache.ttl_seconds" => serde_json::to_value(ctx.config.cache.ttl_seconds)?,
                _ => {
                    return Err(MsError::ValidationFailed(format!(
                        "Unknown config key: {key}"
                    )));
                }
            };

            let output = serde_json::json!({
                "action": "get",
                "key": key,
                "value": value,
            });
            Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
        }
        // Config is read-only through MCP: the safety gate reads these keys, so a client
        // must not be able to rewrite them.
        "set" => Err(MsError::ValidationFailed(
            "Config is read-only through MCP. Use 'ms config set' CLI.".to_string(),
        )),
        _ => Err(MsError::ValidationFailed(format!(
            "Unknown action: {action}. Valid actions: list, get"
        ))),
    }
}

fn handle_tool_safety(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let command = args
        .get("command")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            MsError::ValidationFailed("Missing required parameter: command".to_string())
        })?;
    let session_id = args.get("session_id").and_then(|v| v.as_str());

    let gate = crate::security::SafetyGate::from_context(ctx);
    let status = gate.status();
    let enforce_result = gate.enforce(command, session_id);
    let allowed = enforce_result.is_ok();
    let reason = match &enforce_result {
        Ok(()) => "allowed".to_string(),
        Err(e) => e.to_string(),
    };

    let output = serde_json::json!({
        "command": command,
        "allowed": allowed,
        "reason": reason,
        "dcg_available": status.dcg_version.is_some(),
        "dcg_version": status.dcg_version,
        "packs": status.packs,
    });
    Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
}

fn handle_tool_security(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let content = if let Some(text) = args.get("content").and_then(|v| v.as_str()) {
        text.to_string()
    } else if let Some(skill_id) = args.get("skill").and_then(|v| v.as_str()) {
        let skill = ctx
            .db
            .get_skill(skill_id)?
            .ok_or_else(|| MsError::SkillNotFound(skill_id.to_string()))?;
        skill.body
    } else {
        return Err(MsError::ValidationFailed(
            "Either 'content' or 'skill' parameter is required".to_string(),
        ));
    };

    let source_str = args
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("user");
    let source = match source_str {
        "user" | "user_input" => crate::security::ContentSource::User,
        "assistant" | "agent_message" => crate::security::ContentSource::Assistant,
        "tool" | "tool_output" => crate::security::ContentSource::ToolOutput,
        "file" | "file_content" | "skill" => crate::security::ContentSource::File,
        other => {
            return Err(MsError::ValidationFailed(format!(
                "Invalid source '{other}'. Valid: user, assistant, tool, file"
            )));
        }
    };

    let secret_summary = crate::security::scan_secrets_summary(&content);
    let mut acip_cfg = ctx.config.security.acip.clone();
    acip_cfg.enabled = true;
    let acip_result = match crate::security::AcipEngine::load(acip_cfg) {
        Ok(engine) => engine.analyze(&content, source).ok(),
        Err(_) => None,
    };

    let is_disallowed = acip_result.as_ref().is_some_and(|a| {
        matches!(
            a.classification,
            crate::security::AcipClassification::Disallowed { .. }
        )
    });

    let by_type: std::collections::BTreeMap<String, usize> = secret_summary
        .by_type
        .iter()
        .map(|(k, v)| (format!("{k:?}"), *v))
        .collect();
    let output = serde_json::json!({
        "safe": secret_summary.total_count == 0 && !is_disallowed,
        "secrets": {
            "total_count": secret_summary.total_count,
            "by_type": by_type,
        },
        "acip": acip_result.map(|a| serde_json::json!({
            "classification": a.classification,
            "safe_excerpt": a.safe_excerpt,
            "audit_tag": a.audit_tag,
        })),
    });

    Ok(ToolResult::text(serde_json::to_string_pretty(&output)?))
}

fn handle_tool_dedup(ctx: &AppContext, args: &Value) -> Result<ToolResult> {
    let threshold = args
        .get("threshold")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.85) as f32;
    let limit = args
        .get("limit")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(50) as usize;

    let embedder = crate::search::build_embedder(&ctx.config.search)?;
    let mut config = crate::dedup::DedupConfig::default();
    config.similarity_threshold = threshold;
    let engine = crate::dedup::DeduplicationEngine::new(config, embedder.as_ref());

    let total_skills = ctx.db.list_skills(10000, 0).map_or(0, |s| s.len());
    let pairs = engine.scan_all(ctx.db.as_ref())?;
    let summary = crate::dedup::DeduplicationSummary::from_pairs(total_skills, pairs, limit);

    Ok(ToolResult::text(serde_json::to_string_pretty(&summary)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_define_tools() {
        let tools = define_tools();
        assert!(!tools.is_empty());
        assert!(tools.iter().any(|t| t.name == "search"));
        assert!(tools.iter().any(|t| t.name == "load"));
    }

    #[test]
    fn test_jsonrpc_response_success() {
        let resp =
            JsonRpcResponse::success(Some(serde_json::json!(1)), serde_json::json!({"ok": true}));
        assert!(resp.result.is_some());
        assert!(resp.error.is_none());
    }

    #[test]
    fn test_jsonrpc_response_error() {
        let resp = JsonRpcResponse::error(
            Some(serde_json::json!(1)),
            -32600,
            "Invalid".to_string(),
            None,
        );
        assert!(resp.result.is_none());
        assert!(resp.error.is_some());
    }

    #[test]
    fn test_parse_request_distinguishes_notifications_and_null_ids() {
        let notification = parse_request(r#"{"jsonrpc":"2.0","method":"ping"}"#).unwrap();
        assert!(notification.id.is_none());
        let null_id = parse_request(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#).unwrap();
        assert_eq!(null_id.id, Some(Value::Null));
        for id in [serde_json::json!(17), serde_json::json!("request-17")] {
            let request = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "ping"});
            assert_eq!(parse_request(&request.to_string()).unwrap().id, Some(id));
        }
    }

    #[test]
    fn test_parse_request_errors_have_null_id() {
        let malformed = parse_request("{").unwrap_err();
        assert_eq!(malformed.error.as_ref().unwrap().code, PARSE_ERROR);
        let encoded: Value = serde_json::from_str(&serialize_response_safe(&malformed)).unwrap();
        assert_eq!(encoded.get("id"), Some(&Value::Null));

        for invalid in [
            serde_json::json!(null),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!({"jsonrpc": "1.0", "method": "ping", "id": 1}),
            serde_json::json!({"jsonrpc": "2.0", "method": 5}),
            serde_json::json!({"jsonrpc": "2.0", "method": "ping", "id": true}),
            serde_json::json!({"jsonrpc": "2.0", "method": "ping", "id": []}),
            serde_json::json!({"jsonrpc": "2.0", "method": "ping", "params": false}),
            serde_json::json!({"jsonrpc": "2.0", "method": "ping", "params": null}),
        ] {
            let response = parse_request(&invalid.to_string()).unwrap_err();
            assert_eq!(response.error.as_ref().unwrap().code, INVALID_REQUEST);
            let encoded: Value = serde_json::from_str(&serialize_response_safe(&response)).unwrap();
            assert_eq!(encoded.get("id"), Some(&Value::Null));
        }
    }

    #[test]
    fn test_tool_result_text() {
        let result = ToolResult::text("hello".to_string());
        assert_eq!(result.content.len(), 1);
        assert_eq!(result.content[0].text, "hello");
        assert!(result.is_error.is_none());
    }

    #[test]
    fn test_tool_result_error() {
        let result = ToolResult::error("failed".to_string());
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn test_handle_initialized_notification() {
        // JSON-RPC 2.0: Notifications (no id) MUST NOT receive a response
        let result = handle_initialized(None);
        assert!(
            result.is_none(),
            "Notification should not produce a response"
        );
    }

    #[test]
    fn test_handle_initialized_with_id() {
        // When id is present (unusual but permitted), respond
        let result = handle_initialized(Some(serde_json::json!(42)));
        assert!(
            result.is_some(),
            "Request with id should produce a response"
        );
        let response = result.unwrap();
        assert!(response.result.is_some());
        assert!(response.error.is_none());
    }

    #[test]
    fn test_define_tools_includes_lint() {
        let tools = define_tools();
        assert!(tools.iter().any(|t| t.name == "lint"));
    }

    #[test]
    fn test_lint_tool_schema() {
        let tools = define_tools();
        let lint_tool = tools.iter().find(|t| t.name == "lint").unwrap();

        // Check that lint tool has expected properties in schema
        let props = lint_tool.input_schema.get("properties").unwrap();
        assert!(props.get("path").is_some());
        assert!(props.get("skill").is_some());
        assert!(props.get("strict").is_some());
        assert!(props.get("rules").is_some());
    }

    #[test]
    fn test_define_tools_includes_suggest() {
        let tools = define_tools();
        assert!(tools.iter().any(|t| t.name == "suggest"));
    }

    #[test]
    fn test_suggest_tool_schema() {
        let tools = define_tools();
        let tool = tools.iter().find(|t| t.name == "suggest").unwrap();

        let props = tool.input_schema.get("properties").unwrap();
        assert!(props.get("cwd").is_some());
        assert!(props.get("limit").is_some());
        assert!(props.get("explain").is_some());
        assert!(props.get("query").is_some());
    }

    #[test]
    fn test_define_tools_includes_feedback() {
        let tools = define_tools();
        assert!(tools.iter().any(|t| t.name == "feedback"));
    }

    #[test]
    fn test_feedback_tool_schema() {
        let tools = define_tools();
        let tool = tools.iter().find(|t| t.name == "feedback").unwrap();

        let props = tool.input_schema.get("properties").unwrap();
        assert!(props.get("skill_id").is_some());
        assert!(props.get("helpful").is_some());
        assert!(props.get("comment").is_some());

        // skill_id and helpful are required
        let required = tool
            .input_schema
            .get("required")
            .unwrap()
            .as_array()
            .unwrap();
        assert!(required.iter().any(|r| r == "skill_id"));
        assert!(required.iter().any(|r| r == "helpful"));
    }

    #[test]
    fn test_define_tools_includes_index() {
        let tools = define_tools();
        assert!(tools.iter().any(|t| t.name == "index"));
    }

    #[test]
    fn test_index_tool_schema() {
        let tools = define_tools();
        let tool = tools.iter().find(|t| t.name == "index").unwrap();

        let props = tool.input_schema.get("properties").unwrap();
        assert!(props.get("paths").is_some());
        assert!(props.get("force").is_some());
    }

    #[test]
    fn test_define_tools_includes_validate() {
        let tools = define_tools();
        assert!(tools.iter().any(|t| t.name == "validate"));
    }

    #[test]
    fn test_validate_tool_schema() {
        let tools = define_tools();
        let tool = tools.iter().find(|t| t.name == "validate").unwrap();

        let props = tool.input_schema.get("properties").unwrap();
        assert!(props.get("content").is_some());
        assert!(props.get("path").is_some());
    }

    #[test]
    fn test_define_tools_includes_config() {
        let tools = define_tools();
        assert!(tools.iter().any(|t| t.name == "config"));
    }

    #[test]
    fn test_config_tool_schema() {
        let tools = define_tools();
        let tool = tools.iter().find(|t| t.name == "config").unwrap();

        let props = tool.input_schema.get("properties").unwrap();
        assert!(props.get("action").is_some());
        assert!(props.get("key").is_some());
        assert!(props.get("value").is_none());

        let actions = props["action"]["enum"].as_array().unwrap();
        assert!(!actions.iter().any(|action| action == "set"));
    }

    #[test]
    fn test_tool_count() {
        let tools = define_tools();
        // We should have at least 12 tools: search, load, evidence, list, show, doctor, lint,
        // suggest, feedback, index, validate, config
        assert!(
            tools.len() >= 12,
            "Expected at least 12 tools, got {}",
            tools.len()
        );
    }

    // ========================================================================
    // MCP Output Safety Tests
    // ========================================================================

    #[test]
    fn test_strip_ansi_no_codes() {
        let input = "Hello, world!";
        assert_eq!(strip_ansi(input), input);
    }

    #[test]
    fn test_strip_ansi_simple_color() {
        // Red text: ESC[31m
        let input = "\x1b[31mRed text\x1b[0m";
        assert_eq!(strip_ansi(input), "Red text");
    }

    #[test]
    fn test_strip_ansi_bold() {
        // Bold: ESC[1m
        let input = "\x1b[1mBold\x1b[0m normal";
        assert_eq!(strip_ansi(input), "Bold normal");
    }

    #[test]
    fn test_strip_ansi_complex_sequence() {
        // Bold red on white: ESC[1;31;47m
        let input = "\x1b[1;31;47mStyled\x1b[0m";
        assert_eq!(strip_ansi(input), "Styled");
    }

    #[test]
    fn test_strip_ansi_multiple_sequences() {
        let input = "\x1b[32mGreen\x1b[0m and \x1b[34mBlue\x1b[0m";
        assert_eq!(strip_ansi(input), "Green and Blue");
    }

    #[test]
    fn test_strip_ansi_cursor_movement() {
        // Cursor up: ESC[A
        let input = "Line 1\x1b[ALine 2";
        assert_eq!(strip_ansi(input), "Line 1Line 2");
    }

    #[test]
    fn test_strip_ansi_osc_sequence() {
        // OSC for setting window title: ESC]0;Title BEL
        let input = "\x1b]0;Window Title\x07Content";
        assert_eq!(strip_ansi(input), "Content");
    }

    #[test]
    fn test_strip_ansi_osc_with_st() {
        // OSC terminated with ST (ESC \)
        let input = "\x1b]0;Title\x1b\\Content";
        assert_eq!(strip_ansi(input), "Content");
    }

    #[test]
    fn test_strip_ansi_preserves_unicode() {
        let input = "\x1b[32m✓\x1b[0m Check passed \x1b[31m✗\x1b[0m";
        assert_eq!(strip_ansi(input), "✓ Check passed ✗");
    }

    #[test]
    fn test_strip_ansi_preserves_json() {
        // Normal (non-raw) literal so `\x1b` is a real ESC byte, not the 4-char
        // text "\x1b"; otherwise strip_ansi has nothing to strip.
        let input = "{\"status\": \"\x1b[32mok\x1b[0m\"}";
        let expected = r#"{"status": "ok"}"#;
        assert_eq!(strip_ansi(input), expected);
    }

    #[test]
    fn test_strip_ansi_hyperlink() {
        // OSC 8 hyperlink: ESC]8;;URL ST text ESC]8;; ST
        let input = "\x1b]8;;https://example.com\x1b\\Click here\x1b]8;;\x1b\\";
        assert_eq!(strip_ansi(input), "Click here");
    }

    #[test]
    fn test_strip_ansi_lone_escape() {
        // Lone ESC at end should be stripped
        let input = "Text\x1b";
        assert_eq!(strip_ansi(input), "Text");
    }

    #[test]
    fn test_strip_ansi_simple_escape() {
        // Simple escape: ESC followed by single char (not [ or ])
        let input = "\x1bcCleared";
        assert_eq!(strip_ansi(input), "Cleared");
    }

    #[test]
    fn test_contains_ansi_true() {
        assert!(contains_ansi("\x1b[31mRed\x1b[0m"));
    }

    #[test]
    fn test_contains_ansi_false() {
        assert!(!contains_ansi("Plain text"));
    }

    #[test]
    fn test_sanitize_mcp_output_clean() {
        let input = "Clean text";
        assert_eq!(sanitize_mcp_output(input), input);
    }

    #[test]
    fn test_sanitize_mcp_output_with_ansi() {
        let input = "\x1b[32mGreen\x1b[0m";
        assert_eq!(sanitize_mcp_output(input), "Green");
    }

    #[test]
    fn test_validate_mcp_json_clean() {
        let json = r#"{"result": "ok"}"#;
        assert!(validate_mcp_json(json).is_ok());
    }

    #[test]
    fn test_validate_mcp_json_with_ansi() {
        // Normal (non-raw) literal so `\x1b` is a real ESC byte, not the 4-char
        // text "\x1b"; otherwise the JSON contains no ANSI to reject.
        let json = "{\"result\": \"\x1b[32mok\x1b[0m\"}";
        assert!(validate_mcp_json(json).is_err());
    }

    #[test]
    fn test_tool_result_text_sanitizes_ansi() {
        let result = ToolResult::text("\x1b[31mError\x1b[0m message".to_string());
        assert_eq!(result.content[0].text, "Error message");
        assert!(!contains_ansi(&result.content[0].text));
    }

    #[test]
    fn test_tool_result_error_sanitizes_ansi() {
        let result = ToolResult::error("\x1b[31mFailed\x1b[0m".to_string());
        assert_eq!(result.content[0].text, "Failed");
        assert!(!contains_ansi(&result.content[0].text));
    }

    #[test]
    fn test_serialize_response_safe_clean() {
        let response = JsonRpcResponse::success(
            Some(serde_json::json!(1)),
            serde_json::json!({"status": "ok"}),
        );
        let json = serialize_response_safe(&response);
        assert!(!contains_ansi(&json));
        assert!(json.contains("ok"));
    }

    #[test]
    fn test_serialize_response_safe_with_ansi_in_error() {
        // Even if somehow ANSI codes got into the response, they should be stripped
        let response = JsonRpcResponse::error(
            Some(serde_json::json!(1)),
            -32600,
            "Error".to_string(),
            None,
        );
        let json = serialize_response_safe(&response);
        assert!(!contains_ansi(&json));
    }

    #[test]
    fn test_would_enable_rich_output_respects_no_color() {
        // This test just verifies the function exists and returns Option
        // Actual behavior depends on environment
        let _ = would_enable_rich_output();
    }

    #[test]
    fn test_strip_ansi_256_color() {
        // 256-color: ESC[38;5;196m (foreground color 196)
        let input = "\x1b[38;5;196mRed 256\x1b[0m";
        assert_eq!(strip_ansi(input), "Red 256");
    }

    #[test]
    fn test_strip_ansi_truecolor() {
        // True color: ESC[38;2;255;0;0m (RGB red)
        let input = "\x1b[38;2;255;0;0mTrue Red\x1b[0m";
        assert_eq!(strip_ansi(input), "True Red");
    }

    #[test]
    fn test_strip_ansi_empty_string() {
        assert_eq!(strip_ansi(""), "");
    }

    #[test]
    fn test_strip_ansi_only_escape() {
        assert_eq!(strip_ansi("\x1b[0m"), "");
    }

    #[test]
    fn test_mcp_json_response_is_valid() {
        // Test that a typical tool response produces valid JSON
        let tool_result = ToolResult::text(r#"{"count": 5, "results": []}"#.to_string());
        let response = JsonRpcResponse::success(
            Some(serde_json::json!(1)),
            serde_json::to_value(tool_result).unwrap(),
        );
        let json = serialize_response_safe(&response);

        // Should be parseable JSON
        let parsed: serde_json::Result<serde_json::Value> = serde_json::from_str(&json);
        assert!(parsed.is_ok(), "Response should be valid JSON");

        // Should not contain ANSI
        assert!(
            !contains_ansi(&json),
            "Response should not contain ANSI codes"
        );
    }

    #[test]
    fn test_define_tools_includes_safety_security_dedup() {
        let tools = define_tools();
        assert!(tools.iter().any(|t| t.name == "safety"));
        assert!(tools.iter().any(|t| t.name == "security"));
        assert!(tools.iter().any(|t| t.name == "dedup"));
    }

    #[test]
    fn test_search_and_load_enriched_tool_schemas() {
        let tools = define_tools();
        let search_tool = tools.iter().find(|t| t.name == "search").unwrap();
        let search_props = search_tool.input_schema.get("properties").unwrap();
        assert!(search_props.get("layer").is_some());
        assert!(search_props.get("tags").is_some());

        let load_tool = tools.iter().find(|t| t.name == "load").unwrap();
        let load_props = load_tool.input_schema.get("properties").unwrap();
        assert!(load_props.get("level").is_some());
        assert!(load_props.get("pack").is_some());
        assert_eq!(
            load_props["mode"]["enum"],
            serde_json::json!([
                "balanced",
                "utility-first",
                "coverage-first",
                "pitfall-safe"
            ])
        );
        assert_eq!(
            load_props["contract"]["enum"],
            serde_json::json!([
                "complete", "debug", "refactor", "learn", "quickref", "codegen"
            ])
        );
        assert!(load_props.get("contract_id").is_some());
        assert_eq!(load_props["max_per_group"]["default"], 2);
        assert_eq!(load_props["no_track"]["default"], false);
        assert_eq!(
            load_props["deps"]["enum"],
            serde_json::json!(["auto", "full", "off"])
        );
        assert!(load_props.get("for_ntm").is_some());
    }
    fn bundle_recovery_context() -> (tempfile::TempDir, AppContext) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        // Match a running MCP server: initialize once, then release the writer.
        drop(crate::search::SearchIndex::open(root.join("index")).unwrap());
        let ctx = AppContext {
            ms_root: root.clone(),
            config_path: root.join("config.toml"),
            config: crate::config::Config::default(),
            db: Arc::new(crate::storage::Database::open(root.join("ms.db")).unwrap()),
            git: Arc::new(crate::storage::GitArchive::open(root.join("archive")).unwrap()),
            search: Arc::new(
                crate::search::SearchIndex::open_readonly(&root.join("index")).unwrap(),
            ),
            cache: Arc::new(crate::search::CacheLayer::new()),
            robot_mode: true,
            output_format: OutputFormat::Json,
            verbosity: 0,
            search_readonly_preferred: true,
        };
        (directory, ctx)
    }

    #[test]
    fn mcp_stream_selects_modern_requests_without_changing_legacy_envelopes() {
        let (_directory, mut ctx) = bundle_recovery_context();
        let mut opened = ctx.store_identity();
        let mut modern = serde_json::json!({
            "jsonrpc": "2.0", "id": "modern-1", "method": "server/discover",
            "params": {"_meta": {
                (mcp_protocol::VERSION_KEY): mcp_protocol::MODERN_VERSION,
                (mcp_protocol::CAPABILITIES_KEY): {},
            }},
        });
        let discovered =
            handle_wire_request(&mut ctx, &mut opened, &modern.to_string(), false).unwrap();
        let discovered: Value = serde_json::from_str(&discovered).unwrap();
        assert_eq!(
            discovered["result"]["supportedVersions"],
            serde_json::json!(STREAM_SUPPORTED_VERSIONS)
        );
        assert_eq!(discovered["result"]["resultType"], "complete");

        modern["method"] = serde_json::json!("tools/list");
        let listed =
            handle_wire_request(&mut ctx, &mut opened, &modern.to_string(), false).unwrap();
        let listed: Value = serde_json::from_str(&listed).unwrap();
        assert!(
            listed["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "load")
        );
        assert_eq!(
            listed["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            SERVER_NAME
        );

        modern["method"] = serde_json::json!("notifications/cancelled");
        modern.as_object_mut().unwrap().remove("id");
        modern["params"]["requestId"] = serde_json::json!("modern-1");
        assert!(handle_wire_request(&mut ctx, &mut opened, &modern.to_string(), false).is_none());
        modern["method"] = serde_json::json!("tools/call");
        modern["params"]["name"] = serde_json::json!("index");
        modern["params"]["arguments"] = serde_json::json!({});
        let rejected =
            handle_wire_request(&mut ctx, &mut opened, &modern.to_string(), false).unwrap();
        let rejected: Value = serde_json::from_str(&rejected).unwrap();
        assert_eq!(rejected["error"]["code"], INVALID_REQUEST);
        assert!(rejected.get("id").is_none());

        modern["id"] = serde_json::json!("modern-2");
        modern["params"]["name"] = serde_json::json!("unknown-tool");
        let rejected = handle_http_request(
            &mut ctx,
            &mut opened,
            &modern.to_string(),
            Some(mcp_protocol::MODERN_VERSION),
            true,
            false,
        );
        assert_eq!(rejected.status, 400);
        let rejected: Value = serde_json::from_str(rejected.body.as_deref().unwrap()).unwrap();
        assert_eq!(rejected["error"]["code"], INVALID_PARAMS);
        assert!(rejected.get("result").is_none());

        for (line, legacy_version) in [
            (
                r#"{"jsonrpc":"2.0","id":4,"method":"initialize","params":{}}"#,
                Some(PROTOCOL_VERSION),
            ),
            (r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#, None),
        ] {
            let response = handle_wire_request(&mut ctx, &mut opened, line, false).unwrap();
            let response: Value = serde_json::from_str(&response).unwrap();
            assert!(response.get("result").is_some());
            assert!(response["result"].get("resultType").is_none());
            if let Some(version) = legacy_version {
                assert_eq!(response["result"]["protocolVersion"], version);
            }
        }
    }

    #[test]
    fn mcp_recovers_pending_bundle_without_store_inode_replacement() {
        use std::collections::HashMap;
        use std::path::PathBuf;

        use crate::bundler::publication::BundlePublication;
        use crate::bundler::{BundleManifest, BundlePackage, InstalledBundle};
        use crate::core::SkillLayer;

        let (_directory, mut ctx) = bundle_recovery_context();
        let mut opened = ctx.store_identity();
        let markdown = "---\nid: mcp-bundled\nname: MCP Bundled\n\
            description: Recovered bundle\n---\n\n## Rules\n\n\
            RECOVERED_BUNDLE_GUIDANCE\n";
        let manifest = BundleManifest::from_toml_str(
            "[bundle]\nid = 'mcp-bundle'\nname = 'MCP Bundle'\nversion = '1.0.0'\n\
             [[skills]]\nname = 'mcp-bundled'\npath = 'mcp-bundled'\n",
        )
        .unwrap();
        let files = HashMap::from([(
            "mcp-bundled".to_string(),
            vec![(PathBuf::from("SKILL.md"), markdown.as_bytes().to_vec())],
        )]);
        let package = BundlePackage::build_from_files(manifest, &files).unwrap();
        let installed: InstalledBundle = serde_json::from_value(serde_json::json!({
            "id": "mcp-bundle",
            "version": "1.0.0",
            "source": {"type": "file", "path": "sealed-input.msb"},
            "installed_at": chrono::Utc::now(),
            "skills": ["mcp-bundled"],
            "skill_paths": {"mcp-bundled": "mcp-bundled"},
        }))
        .unwrap();
        let archive = ctx.ms_root.join("archive");
        let store = crate::bundler::BlobStore::open(archive.join("bundles")).unwrap();
        package.write_missing_blobs(&store).unwrap();
        let mut publication = BundlePublication::create(
            &archive,
            &package,
            installed,
            vec!["mcp-bundled".to_string()],
            HashMap::from([("mcp-bundled".to_string(), SkillLayer::Project)]),
            HashMap::from([("mcp-bundled".to_string(), None)]),
        )
        .unwrap();
        publication
            .stage_directory(&archive, &archive.join("mcp-bundled"), |stage| {
                std::fs::create_dir(stage)?;
                std::fs::write(stage.join("SKILL.md"), markdown)?;
                let baseline = serde_json::json!({
                    "SKILL.md": crate::bundler::local_safety::hash_bytes(markdown.as_bytes())
                });
                std::fs::write(
                    stage.join(".bundle_meta.json"),
                    serde_json::to_vec_pretty(&baseline)?,
                )?;
                Ok(())
            })
            .unwrap();
        publication.seal().unwrap();
        assert_eq!(ctx.store_identity(), opened);
        assert!(ctx.db.get_skill("mcp-bundled").unwrap().is_none());

        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 41,
            "method": "tools/call",
            "params": {
                "name": "show",
                "arguments": {"skill": "mcp-bundled", "full": true}
            }
        });
        let response = handle_request(&mut ctx, &mut opened, &request.to_string(), false).unwrap();
        assert!(response.error.is_none(), "{:?}", response.error);
        let result = response.result.unwrap();
        let body: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["id"], "mcp-bundled");
        assert!(
            body["content"]
                .as_str()
                .unwrap()
                .contains("RECOVERED_BUNDLE_GUIDANCE")
        );
        assert!(
            crate::bundler::publication::pending(&archive)
                .unwrap()
                .is_empty()
        );
        assert_eq!(ctx.store_identity(), opened);
        assert!(ctx.search.is_readonly());
        // Recovery must not keep the writer lock for the server's lifetime.
        assert!(crate::search::SearchIndex::open(ctx.ms_root.join("index")).is_ok());
    }

    #[test]
    fn mcp_blocks_tools_on_invalid_publication_but_keeps_ping_available() {
        let (_directory, mut ctx) = bundle_recovery_context();
        let mut opened = ctx.store_identity();
        let transaction = ctx.ms_root.join("archive/bundles/transactions/broken");
        std::fs::create_dir_all(&transaction).unwrap();
        std::fs::write(transaction.join("publication.json"), "{invalid").unwrap();

        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tools/call",
            "params": {"name": "list", "arguments": {}}
        });
        let response = handle_request(&mut ctx, &mut opened, &request.to_string(), false).unwrap();
        let error = response.error.unwrap();
        assert_eq!(error.code, INTERNAL_ERROR);
        assert!(error.message.contains("pending bundle publication"));
        assert_eq!(error.data.unwrap()["retryable"], true);

        let ping = serde_json::json!({"jsonrpc": "2.0", "id": 43, "method": "ping"});
        let response = handle_request(&mut ctx, &mut opened, &ping.to_string(), false).unwrap();
        assert!(response.error.is_none());
        assert!(transaction.join("publication.json").exists());
    }

    #[test]
    fn mcp_repairs_search_after_a_cleaned_up_canonical_transaction() {
        let (_directory, mut ctx) = bundle_recovery_context();
        ctx.config.search.use_embeddings = false;
        let spec = crate::core::spec_lens::parse_markdown(
            "---\nid: mcp-canonical\nname: MCP Canonical\n\
             description: Canonical recovery\n---\n\n## Rules\n\ncanonicalsearchmarker\n",
        )
        .unwrap();
        {
            let _lock = crate::storage::GlobalLock::acquire(&ctx.ms_root).unwrap();
            crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
                .unwrap()
                .write_skill(&spec)
                .unwrap();
        }
        assert!(!crate::storage::TxManager::has_pending_records(&ctx.ms_root).unwrap());
        // Baseline after the write: the pending journal must trigger recovery
        // independently of whether any store identity changed.
        let mut opened = ctx.store_identity();
        assert!(
            ctx.search
                .search("canonicalsearchmarker", 5)
                .unwrap()
                .is_empty()
        );

        maybe_reopen_stores(&mut ctx, &mut opened, false).unwrap();

        let found = ctx.search.search("canonicalsearchmarker", 5).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].skill_id, "mcp-canonical");
        assert!(!AppContext::has_pending_write_recovery(&ctx.ms_root).unwrap());
        assert_eq!(ctx.store_identity(), opened);
        assert!(ctx.search.is_readonly());
        assert!(crate::search::SearchIndex::open(ctx.ms_root.join("index")).is_ok());
    }

    #[test]
    fn mcp_keeps_pending_search_and_returns_retryable_error_during_publication() {
        let (_directory, mut ctx) = bundle_recovery_context();
        let mut opened = ctx.store_identity();
        let lock = crate::storage::GlobalLock::acquire(&ctx.ms_root).unwrap();
        crate::storage::TxManager::mark_search_pending(
            &ctx.ms_root,
            &["active-publisher".to_string()],
        )
        .unwrap();
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 44,
            "method": "tools/call",
            "params": {"name": "list", "arguments": {}}
        });
        let response = handle_request(&mut ctx, &mut opened, &request.to_string(), false).unwrap();
        let error = response.error.unwrap();
        assert_eq!(error.code, INTERNAL_ERROR);
        assert_eq!(error.data.unwrap()["retryable"], true);
        assert!(error.message.contains("publication is in progress"));
        assert!(AppContext::has_pending_write_recovery(&ctx.ms_root).unwrap());
        drop(lock);

        // The same server can finish the abandoned work once the writer exits.
        let response = handle_request(&mut ctx, &mut opened, &request.to_string(), false).unwrap();
        assert!(response.error.is_none(), "{:?}", response.error);
        assert!(!AppContext::has_pending_write_recovery(&ctx.ms_root).unwrap());
    }

    #[test]
    fn mcp_reopens_after_an_external_search_publication_finishes() {
        let (_directory, mut ctx) = bundle_recovery_context();
        ctx.config.search.use_embeddings = false;
        let mut opened = ctx.store_identity();
        let old_db = ctx.db.clone();
        let spec = crate::core::spec_lens::parse_markdown(
            "---\nid: external-published\nname: External Publication\n\
             description: Completed external write\n---\n\n## Rules\n\nexternalpublicationmarker\n",
        )
        .unwrap();
        {
            let _lock = crate::storage::GlobalLock::acquire(&ctx.ms_root).unwrap();
            let mut writer = ctx.clone();
            writer.db =
                Arc::new(crate::storage::Database::open(ctx.ms_root.join("ms.db")).unwrap());
            writer.git =
                Arc::new(crate::storage::GitArchive::open(ctx.ms_root.join("archive")).unwrap());
            writer.search =
                Arc::new(crate::search::SearchIndex::open(ctx.ms_root.join("index")).unwrap());
            crate::storage::TxManager::new(
                writer.db.clone(),
                writer.git.clone(),
                writer.ms_root.clone(),
            )
            .unwrap()
            .write_skill(&spec)
            .unwrap();
            super::super::index::refresh_published_skill(
                &writer,
                std::slice::from_ref(&spec.metadata.id),
            )
            .unwrap();
        }
        assert!(!AppContext::has_pending_write_recovery(&ctx.ms_root).unwrap());
        assert_ne!(ctx.store_identity(), opened);
        maybe_reopen_stores(&mut ctx, &mut opened, false).unwrap();

        assert!(!Arc::ptr_eq(&old_db, &ctx.db));
        let found = ctx.search.search("externalpublicationmarker", 5).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].skill_id, spec.metadata.id);
        assert!(ctx.search.is_readonly());
        assert_eq!(ctx.store_identity(), opened);
    }
}
