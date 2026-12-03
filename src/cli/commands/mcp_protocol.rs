//! Stateless MCP request validation and response metadata.
//!
//! The 2026-07-28 profile uses per-request metadata, not an initialize handshake.
//! Keep this boundary independent of storage and transport so rejected protocol
//! requests cannot reach a mutating tool.
//! Specification: https://modelcontextprotocol.io/specification/2026-07-28/basic

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

pub(super) const MODERN_VERSION: &str = "2026-07-28";
pub(super) const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
pub(super) const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const CLIENT_INFO_KEY: &str = "io.modelcontextprotocol/clientInfo";
const SERVER_INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";
const LOG_LEVEL_KEY: &str = "io.modelcontextprotocol/logLevel";

#[derive(Debug)]
pub(super) struct ProtocolError {
    pub code: i32,
    pub message: String,
    pub data: Option<Value>,
}

impl ProtocolError {
    fn invalid_params(message: &str) -> Self {
        Self {
            code: -32602,
            message: message.into(),
            data: None,
        }
    }

    pub(super) fn header(message: &str) -> Self {
        Self {
            code: -32020,
            message: format!("Header mismatch: {message}"),
            data: None,
        }
    }

    pub fn response(&self, request: &Value) -> Value {
        let mut response = json!({
            "jsonrpc": "2.0",
            "error": {"code": self.code, "message": self.message},
        });
        // Modern errors omit an unreadable/invalid ID instead of emitting null,
        // which is not a permitted request or response ID in this profile.
        if let Some(id) = request.get("id").filter(|id| valid_id(id)) {
            response["id"] = id.clone();
        }
        if let Some(data) = &self.data {
            response["error"]["data"] = data.clone();
        }
        response
    }
}

fn valid_id(id: &Value) -> bool {
    match id {
        Value::String(_) => true,
        Value::Number(number) => {
            number.is_i64()
                || number.is_u64()
                || number.as_f64().is_some_and(|value| value.fract() == 0.0)
        }
        _ => false,
    }
}

/// Explicit modern metadata selects the stateless profile on stdio/TCP.
/// Legacy clients keep their existing initialization-based behavior.
pub(super) fn is_modern_request(request: &Value) -> bool {
    request.get("method").and_then(Value::as_str) == Some("server/discover")
        || request
            .pointer("/params/_meta")
            .and_then(Value::as_object)
            .is_some_and(|meta| {
                [
                    VERSION_KEY,
                    CAPABILITIES_KEY,
                    CLIENT_INFO_KEY,
                    LOG_LEVEL_KEY,
                ]
                .iter()
                .any(|key| meta.contains_key(*key))
            })
}

/// Validate an ordinary modern request before dispatch. Notifications have no
/// ID and are handled separately by the transport; they never call tools here.
pub(super) fn validate_modern_request(
    request: &Value,
    supported_versions: &[&str],
) -> Result<(), ProtocolError> {
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || request.get("method").and_then(Value::as_str).is_none()
        || !request.get("id").is_some_and(valid_id)
    {
        return Err(ProtocolError {
            code: -32600,
            message:
                "Modern MCP requests require jsonrpc 2.0, a method, and a string or integer ID"
                    .into(),
            data: None,
        });
    }
    let meta = request
        .get("params")
        .and_then(Value::as_object)
        .and_then(|params| params.get("_meta"))
        .and_then(Value::as_object)
        .ok_or_else(|| ProtocolError::invalid_params("Modern MCP requests require params._meta"))?;
    let version = meta
        .get(VERSION_KEY)
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ProtocolError::invalid_params(
                "Missing or invalid io.modelcontextprotocol/protocolVersion",
            )
        })?;
    if version != MODERN_VERSION {
        return Err(ProtocolError {
            code: -32022,
            message: "Unsupported protocol version".into(),
            data: Some(json!({"supported": supported_versions, "requested": version})),
        });
    }
    if !meta.get(CAPABILITIES_KEY).is_some_and(Value::is_object) {
        return Err(ProtocolError::invalid_params(
            "Missing or invalid io.modelcontextprotocol/clientCapabilities",
        ));
    }
    if let Some(info) = meta.get(CLIENT_INFO_KEY)
        && (!info.is_object()
            || info.get("name").and_then(Value::as_str).is_none()
            || info.get("version").and_then(Value::as_str).is_none())
    {
        return Err(ProtocolError::invalid_params(
            "Client information requires string name and version fields",
        ));
    }
    if let Some(level) = meta.get(LOG_LEVEL_KEY)
        && !matches!(
            level.as_str(),
            Some(
                "debug"
                    | "info"
                    | "notice"
                    | "warning"
                    | "error"
                    | "critical"
                    | "alert"
                    | "emergency"
            )
        )
    {
        return Err(ProtocolError::invalid_params("Invalid MCP log level"));
    }
    if request["method"] == "tools/call" {
        let params = &request["params"];
        if !params.get("name").is_some_and(Value::is_string) {
            return Err(ProtocolError::invalid_params(
                "tools/call requires a string name",
            ));
        }
        if params
            .get("arguments")
            .is_some_and(|arguments| !arguments.is_object())
        {
            return Err(ProtocolError::invalid_params(
                "tools/call arguments must be an object",
            ));
        }
    }
    Ok(())
}

pub(super) struct RequestHeaders<'a> {
    pub version: Option<&'a str>,
    pub method: Option<&'a str>,
    pub name: Option<&'a str>,
}

/// The HTTP envelope and JSON body must name the same operation. Transport
/// code rejects duplicate standard headers before constructing this view.
pub(super) fn validate_modern_headers(
    request: &Value,
    headers: &RequestHeaders<'_>,
) -> Result<(), ProtocolError> {
    let version = headers
        .version
        .ok_or_else(|| ProtocolError::header("MCP-Protocol-Version is required"))?;
    let method = headers
        .method
        .ok_or_else(|| ProtocolError::header("Mcp-Method is required"))?;
    for value in [version, method] {
        if value.is_empty() || !value.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
            return Err(ProtocolError::header("invalid standard header characters"));
        }
    }
    let body_version = request
        .pointer("/params/_meta")
        .and_then(|meta| meta.get(VERSION_KEY))
        .and_then(Value::as_str);
    if body_version != Some(version) {
        return Err(ProtocolError::header(
            "MCP-Protocol-Version does not match the request metadata",
        ));
    }
    if request.get("method").and_then(Value::as_str) != Some(method) {
        return Err(ProtocolError::header("Mcp-Method does not match method"));
    }
    let field = match method {
        "tools/call" | "prompts/get" => Some("name"),
        "resources/read" => Some("uri"),
        _ => None,
    };
    if let Some(field) = field {
        let name = headers
            .name
            .ok_or_else(|| ProtocolError::header("Mcp-Name is required for this method"))?;
        let decoded = decode_name(name)?;
        if request
            .get("params")
            .and_then(|params| params.get(field))
            .and_then(Value::as_str)
            != Some(decoded.as_str())
        {
            return Err(ProtocolError::header(
                "Mcp-Name does not match the named request argument",
            ));
        }
    }
    Ok(())
}

/// Check metadata and routing together before HTTP queue admission. A header
/// mismatch must not be hidden by an unsupported version in the body.
pub(super) fn validate_modern_http_request(
    request: &Value,
    headers: &RequestHeaders<'_>,
    supported_versions: &[&str],
) -> Result<(), ProtocolError> {
    let validated = validate_modern_request(request, supported_versions);
    if let Err(error) = &validated
        && error.code != -32022
    {
        return validated;
    }
    validate_modern_headers(request, headers)?;
    validated
}

fn decode_name(header: &str) -> Result<String, ProtocolError> {
    if !header.is_ascii()
        || header.trim() != header
        || !header
            .bytes()
            .all(|byte| byte == b'\t' || (0x20..=0x7e).contains(&byte))
    {
        return Err(ProtocolError::header(
            "Mcp-Name is not a safe ASCII header value",
        ));
    }
    if let Some(encoded) = header
        .strip_prefix("=?base64?")
        .and_then(|value| value.strip_suffix("?="))
    {
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|_| ProtocolError::header("Mcp-Name contains invalid Base64"))?;
        String::from_utf8(bytes).map_err(|_| ProtocolError::header("decoded Mcp-Name is not UTF-8"))
    } else {
        Ok(header.into())
    }
}

pub(super) fn discovery_result(name: &str, version: &str, supported_versions: &[&str]) -> Value {
    json!({
        "resultType": "complete",
        "supportedVersions": supported_versions,
        "capabilities": {"tools": {}},
        "_meta": {SERVER_INFO_KEY: {"name": name, "version": version}},
    })
}

/// Adapt completed legacy tool/list results to the modern result envelope.
pub(super) fn complete_result(result: &mut Value, name: &str, version: &str) {
    if let Some(result) = result.as_object_mut() {
        result.insert("resultType".into(), json!("complete"));
        let meta = result.entry("_meta").or_insert_with(|| json!({}));
        if let Some(meta) = meta.as_object_mut() {
            meta.insert(
                SERVER_INFO_KEY.into(),
                json!({"name": name, "version": version}),
            );
        }
    }
}

/// Run only supported ordinary RPCs after modern validation. Storage belongs
/// to the caller's dispatcher; malformed requests never invoke that callback.
pub(super) fn dispatch_modern_request(
    request: &Value,
    supported_versions: &[&str],
    name: &str,
    version: &str,
    dispatch: impl FnOnce(&Value) -> Value,
) -> Value {
    if let Err(error) = validate_modern_request(request, supported_versions) {
        return error.response(request);
    }
    let method = request["method"].as_str().expect("validated method");
    if method == "server/discover" {
        return json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": discovery_result(name, version, supported_versions),
        });
    }
    // The initialization handshake and shutdown RPC are legacy operations.
    // Their handlers must not accidentally become part of the modern profile.
    if !matches!(method, "tools/list" | "tools/call") {
        return ProtocolError {
            code: -32601,
            message: format!("Method not found: {method}"),
            data: None,
        }
        .response(request);
    }
    let mut response = dispatch(request);
    if let Some(result) = response.get_mut("result") {
        complete_result(result, name, version);
    }
    response
}

/// A cancellation notification never receives a response on stdio or raw TCP,
/// including when it carries modern metadata. The serial application dispatcher
/// has completed earlier requests before it consumes these notifications.
pub(super) fn dispatch_modern_stream_request(
    request: &Value,
    supported_versions: &[&str],
    name: &str,
    version: &str,
    dispatch: impl FnOnce(&Value) -> Value,
) -> Option<Value> {
    if request.get("id").is_none()
        && request.get("method").and_then(Value::as_str) == Some("notifications/cancelled")
    {
        return None;
    }
    Some(dispatch_modern_request(
        request,
        supported_versions,
        name,
        version,
        dispatch,
    ))
}

pub(super) fn http_status(response: &Value) -> u16 {
    match response.pointer("/error/code").and_then(Value::as_i64) {
        Some(-32601) => 404,
        Some(-32700 | -32600 | -32602 | -32020 | -32022) => 400,
        _ => 200,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: &str) -> Value {
        let mut request = json!({
            "jsonrpc": "2.0", "id": "request-1", "method": method,
            "params": {"_meta": {VERSION_KEY: MODERN_VERSION, CAPABILITIES_KEY: {}}},
        });
        if method == "tools/call" {
            request["params"]["name"] = json!("index");
        }
        request
    }

    #[test]
    fn modern_requests_are_independent_of_initialization() {
        let request = request("tools/list");
        assert!(is_modern_request(&request));
        validate_modern_request(&request, &[MODERN_VERSION]).unwrap();
        let result = discovery_result("ms", "test", &[MODERN_VERSION, "2025-11-25"]);
        assert_eq!(
            result["supportedVersions"],
            json!([MODERN_VERSION, "2025-11-25"])
        );
        assert_eq!(result["resultType"], "complete");
        assert_eq!(result["_meta"][SERVER_INFO_KEY]["name"], "ms");
        assert!(!is_modern_request(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2024-11-05", "capabilities": {}},
        })));
    }

    #[test]
    fn missing_metadata_and_unknown_versions_are_actionable_errors() {
        let mut request = request("tools/list");
        request["params"]["_meta"]
            .as_object_mut()
            .unwrap()
            .remove(CAPABILITIES_KEY);
        let error = validate_modern_request(&request, &[MODERN_VERSION]).unwrap_err();
        assert_eq!(error.code, -32602);
        assert_eq!(error.response(&request)["id"], "request-1");
        request["params"]["_meta"][CAPABILITIES_KEY] = json!({});
        request["params"]["_meta"][VERSION_KEY] = json!("1900-01-01");
        let error = validate_modern_request(&request, &[MODERN_VERSION]).unwrap_err();
        assert_eq!(error.code, -32022);
        assert_eq!(
            error.response(&request)["error"]["data"]["requested"],
            "1900-01-01"
        );
        assert_eq!(
            error.response(&request)["error"]["data"]["supported"],
            json!([MODERN_VERSION])
        );
    }

    #[test]
    fn invalid_modern_ids_are_not_echoed_as_valid_response_ids() {
        for id in [Value::Null, json!(0.5), json!(true), json!([]), json!({})] {
            let mut request = request("tools/list");
            request["id"] = id;
            let error = validate_modern_request(&request, &[MODERN_VERSION]).unwrap_err();
            assert_eq!(error.code, -32600);
            assert!(error.response(&request).get("id").is_none());
        }
        for id in [
            json!(0),
            json!(-1),
            json!(u64::MAX),
            json!(1.0),
            json!("one"),
        ] {
            let mut request = request("tools/list");
            request["id"] = id;
            validate_modern_request(&request, &[MODERN_VERSION]).unwrap();
        }
    }

    #[test]
    fn routing_headers_cannot_select_a_different_tool() {
        let mut request = request("tools/call");
        request["params"]["name"] = json!("ms_search");
        let headers = RequestHeaders {
            version: Some(MODERN_VERSION),
            method: Some("tools/call"),
            name: Some("ms_search"),
        };
        validate_modern_headers(&request, &headers).unwrap();
        for headers in [
            RequestHeaders {
                version: None,
                ..headers
            },
            RequestHeaders {
                version: Some("2025-11-25"),
                ..headers
            },
            RequestHeaders {
                method: None,
                ..headers
            },
            RequestHeaders {
                method: Some("tools/list"),
                ..headers
            },
            RequestHeaders {
                name: None,
                ..headers
            },
            RequestHeaders {
                name: Some("ms_index"),
                ..headers
            },
        ] {
            assert_eq!(
                validate_modern_headers(&request, &headers)
                    .unwrap_err()
                    .code,
                -32020
            );
        }
    }

    #[test]
    fn encoded_names_are_decoded_once_and_compared_to_the_body() {
        for name in ["世界", " padded ", "=?base64?literal?=", "line1\nline2"] {
            let mut request = request("resources/read");
            request["params"]["uri"] = json!(name);
            let encoded = format!("=?base64?{}?=", STANDARD.encode(name.as_bytes()));
            validate_modern_headers(
                &request,
                &RequestHeaders {
                    version: Some(MODERN_VERSION),
                    method: Some("resources/read"),
                    name: Some(&encoded),
                },
            )
            .unwrap();
        }
        for malformed in ["=?base64?!!!!?=", "=?base64?/w==?=", " 世界 ", " padded "] {
            assert_eq!(decode_name(malformed).unwrap_err().code, -32020);
        }
    }

    #[test]
    fn modern_completion_preserves_tool_content_and_existing_metadata() {
        let mut result = json!({
            "content": [{"type": "text", "text": "exact skill contents"}],
            "isError": false,
            "_meta": {"com.example/trace": "preserved"},
        });
        complete_result(&mut result, "ms", "0.4.1");
        assert_eq!(result["content"][0]["text"], "exact skill contents");
        assert_eq!(result["resultType"], "complete");
        assert_eq!(result["_meta"]["com.example/trace"], "preserved");
        assert_eq!(result["_meta"][SERVER_INFO_KEY]["version"], "0.4.1");
    }

    #[test]
    fn modern_dispatch_refuses_invalid_requests_before_application_work() {
        let mut missing_id = request("tools/call");
        missing_id.as_object_mut().unwrap().remove("id");
        let mut missing_capabilities = request("tools/call");
        missing_capabilities["params"]["_meta"]
            .as_object_mut()
            .unwrap()
            .remove(CAPABILITIES_KEY);
        let mut unsupported = request("tools/call");
        unsupported["params"]["_meta"][VERSION_KEY] = json!("2099-01-01");
        for (request, code) in [
            (missing_id, -32600),
            (missing_capabilities, -32602),
            (unsupported, -32022),
        ] {
            let response = dispatch_modern_request(
                &request,
                &[MODERN_VERSION, "2024-11-05"],
                "ms",
                "test",
                |_| panic!("rejected requests must never reach a tool"),
            );
            assert_eq!(response["error"]["code"], code);
            assert_eq!(http_status(&response), 400);
            if request.get("id").is_none() {
                assert!(response.get("id").is_none());
            }
        }
        for arguments in [
            Value::Null,
            json!([]),
            json!(true),
            json!(1),
            json!("unsafe defaults"),
        ] {
            let mut request = request("tools/call");
            request["params"]["arguments"] = arguments;
            let response =
                dispatch_modern_request(&request, &[MODERN_VERSION], "ms", "test", |_| {
                    panic!("invalid arguments must not deserialize as mutating tool defaults")
                });
            assert_eq!(response["error"]["code"], -32602);
        }
    }

    #[test]
    fn modern_stream_cancellation_remains_response_free_without_allowing_tool_notifications() {
        let mut cancelled = request("notifications/cancelled");
        cancelled.as_object_mut().unwrap().remove("id");
        cancelled["params"]["requestId"] = json!("completed-request");
        assert!(
            dispatch_modern_stream_request(
                &cancelled,
                &[MODERN_VERSION],
                "ms",
                "test",
                |_| panic!("cancellation notification must not invoke a tool"),
            )
            .is_none()
        );
        // Notifications remain fire-and-forget even when their cancellation
        // payload is incomplete; no-ID tool calls still fail closed.
        cancelled["params"]
            .as_object_mut()
            .unwrap()
            .remove("requestId");
        assert!(
            dispatch_modern_stream_request(
                &cancelled,
                &[MODERN_VERSION],
                "ms",
                "test",
                |_| panic!("malformed cancellation notification must be ignored"),
            )
            .is_none()
        );
        let mut tool = request("tools/call");
        tool.as_object_mut().unwrap().remove("id");
        let response =
            dispatch_modern_stream_request(&tool, &[MODERN_VERSION], "ms", "test", |_| {
                panic!("a tool notification must not mutate state")
            })
            .unwrap();
        assert_eq!(response["error"]["code"], -32600);
        assert!(response.get("id").is_none());
    }

    #[test]
    fn modern_dispatch_discovers_and_completes_without_legacy_handshake() {
        let supported = [MODERN_VERSION, "2024-11-05"];
        let discovered = dispatch_modern_request(
            &request("server/discover"),
            &supported,
            "ms",
            "test",
            |_| panic!("discovery must not open application stores"),
        );
        assert_eq!(discovered["id"], "request-1");
        assert_eq!(discovered["result"]["supportedVersions"], json!(supported));
        assert_eq!(http_status(&discovered), 200);
        for method in [
            "initialize",
            "shutdown",
            "ping",
            "resources/list",
            "resources/templates/list",
            "unknown/method",
        ] {
            let response =
                dispatch_modern_request(&request(method), &supported, "ms", "test", |_| {
                    panic!("unsupported RPC must not call a legacy handler")
                });
            assert_eq!(response["error"]["code"], -32601);
            assert_eq!(http_status(&response), 404);
        }
        let response = dispatch_modern_request(
            &request("tools/call"),
            &supported,
            "ms",
            "test",
            |request| {
                json!({
                    "jsonrpc": "2.0", "id": request["id"],
                    "result": {"content": [{"type": "text", "text": "skill guidance"}]},
                })
            },
        );
        assert_eq!(response["result"]["resultType"], "complete");
        assert_eq!(response["result"]["content"][0]["text"], "skill guidance");
        assert_eq!(response["result"]["_meta"][SERVER_INFO_KEY]["name"], "ms");
    }
}
