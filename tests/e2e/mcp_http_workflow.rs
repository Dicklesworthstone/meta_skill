//! Streamable HTTP MCP integration through real CLI processes.

use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::Result;
use reqwest::blocking::{Client, RequestBuilder, Response};
use serde_json::{Value, json};

use super::fixture::E2EFixture;
use ms::error::MsError;

const HTTP_PROTOCOL: &str = "2025-11-25";

struct HttpMcpServer {
    child: Child,
    address: SocketAddr,
    client: Client,
    stderr_reader: Option<std::thread::JoinHandle<()>>,
}

impl HttpMcpServer {
    fn spawn(fixture: &E2EFixture) -> Result<Self> {
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(20))
            .build()?;
        let mut child = Command::new(env!("CARGO_BIN_EXE_ms"))
            .args(["mcp", "serve", "--port", "0", "--debug"])
            .env("HOME", &fixture.root)
            .env("MS_ROOT", &fixture.ms_root)
            .env("MS_CONFIG", &fixture.config_path)
            .env("MS_PLAIN_OUTPUT", "1")
            .current_dir(&fixture.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let stderr = child.stderr.take().expect("HTTP server stderr");
        let (ready, address) = mpsc::sync_channel(1);
        let stderr_reader = std::thread::spawn(move || {
            for line in BufReader::new(stderr)
                .lines()
                .map_while(std::result::Result::ok)
            {
                if let Some(address) = line
                    .strip_prefix("[ms-mcp] HTTP transport listening on http://")
                    .and_then(|address| address.strip_suffix("/mcp"))
                {
                    let _ = ready.send(address.parse::<SocketAddr>());
                }
                // Drain the entire lifetime of stderr so debug logging cannot
                // backpressure an otherwise healthy HTTP request.
            }
        });
        let address = match address.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(address)) => address,
            result => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stderr_reader.join();
                return Err(MsError::Timeout(format!(
                    "MCP HTTP server did not report its endpoint: {result:?}"
                ))
                .into());
            }
        };
        Ok(Self {
            child,
            address,
            client,
            stderr_reader: Some(stderr_reader),
        })
    }

    fn endpoint(&self) -> String {
        format!("http://{}/mcp", self.address)
    }

    fn post(&self) -> RequestBuilder {
        self.client
            .post(self.endpoint())
            .header("Accept", "application/json, text/event-stream")
    }

    fn request(&self, id: u64, method: &str, params: Value) -> Result<Value> {
        let response = self
            .post()
            .header("MCP-Protocol-Version", HTTP_PROTOCOL)
            .json(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
            .send()?;
        assert_eq!(response.status(), 200);
        assert!(response.headers().get("mcp-session-id").is_none());
        let body = response.text()?;
        assert!(!body.contains('\x1b'), "MCP response contains ANSI output");
        let response: Value = serde_json::from_str(&body)?;
        assert_eq!(response["id"], id);
        Ok(response)
    }

    fn initialize(&self, proposed_version: &str) -> Result<Value> {
        // Initialization precedes negotiation and therefore omits the header.
        let response = self
            .post()
            .json(&json!({
                "jsonrpc":"2.0", "id":1, "method":"initialize",
                "params":{
                    "protocolVersion": proposed_version,
                    "capabilities":{},
                    "clientInfo":{"name":"ms-http-e2e", "version":"1.0"},
                },
            }))
            .send()?;
        assert_eq!(response.status(), 200);
        assert!(response.headers().get("mcp-session-id").is_none());
        Ok(response.json()?)
    }

    fn tool(&self, id: u64, name: &str, arguments: Value) -> Result<Value> {
        let response = self.request(
            id,
            "tools/call",
            json!({"name":name, "arguments":arguments}),
        )?;
        assert!(response.get("error").is_none(), "{response}");
        assert_ne!(response["result"]["isError"], true, "{response}");
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .expect("tool text");
        Ok(serde_json::from_str(text)?)
    }
}

impl Drop for HttpMcpServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.stderr_reader.take() {
            let _ = reader.join();
        }
    }
}

fn assert_protocol_error(response: Response, status: u16, code: i64) -> Result<()> {
    assert_eq!(response.status(), status);
    let response: Value = response.json()?;
    assert_eq!(response["error"]["code"], code, "{response}");
    Ok(())
}

#[test]
fn test_mcp_http_negotiates_and_shares_index_search_and_load() -> Result<()> {
    let mut fixture = E2EFixture::new("mcp_http_index_search_load");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    fixture.create_skill("http-shared", "---\nid: http-shared\nname: HTTP Shared\ndescription: HTTP interoperability\n---\n\n## Rules\n\n- Inspect the httpnebulacanary before making changes.\n")?;
    let server = HttpMcpServer::spawn(&fixture)?;
    // A connected client that never sends a header must not block admission.
    let _idle = TcpStream::connect_timeout(&server.address, Duration::from_secs(5))?;
    let initialized = server.initialize(HTTP_PROTOCOL)?;
    assert_eq!(initialized["result"]["protocolVersion"], HTTP_PROTOCOL);
    assert!(initialized["result"]["capabilities"]["tools"].is_object());
    let notification = server
        .post()
        .header("MCP-Protocol-Version", HTTP_PROTOCOL)
        .json(&json!({
            "jsonrpc":"2.0", "method":"notifications/initialized",
        }))
        .send()?;
    assert_eq!(notification.status(), 202);
    assert!(notification.bytes()?.is_empty());

    let tools = server.request(2, "tools/list", json!({}))?;
    for name in ["index", "search", "load"] {
        assert!(
            tools["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == name)
        );
    }
    let indexed = server.tool(3, "index", json!({}))?;
    assert_eq!(indexed["indexed"], 1);
    let search = server.tool(
        4,
        "search",
        json!({"query":"httpnebulacanary", "search_type":"bm25"}),
    )?;
    assert_eq!(search["results"][0]["id"], "http-shared");
    let load = server.tool(5, "load", json!({"skill":"http-shared", "level":"full"}))?;
    assert!(
        load["content"]
            .as_str()
            .unwrap()
            .contains("httpnebulacanary")
    );

    // An independent CLI publication while HTTP stays running must be visible
    // through a fresh request, without restarting the server or its index.
    fixture.create_skill("http-independent", "---\nid: http-independent\nname: HTTP Independent\ndescription: Independent HTTP publication\n---\n\n## Rules\n\n- Preserve the httpexternalcanary during updates.\n")?;
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "index while HTTP server is idle");
    let search = server.tool(
        6,
        "search",
        json!({"query":"httpexternalcanary", "search_type":"bm25"}),
    )?;
    assert_eq!(search["results"][0]["id"], "http-independent");
    let get = server.client.get(server.endpoint()).send()?;
    assert_eq!(get.status(), 405);
    assert_eq!(get.headers().get("allow").unwrap(), "POST");
    Ok(())
}

#[test]
fn test_mcp_http_refuses_invalid_protocol_and_origin_before_tools_run() -> Result<()> {
    let mut fixture = E2EFixture::new("mcp_http_protocol_validation");
    let initialized = fixture.init();
    fixture.assert_success(&initialized, "init");
    fixture.create_skill("http-not-indexed", "---\nid: http-not-indexed\nname: HTTP Not Indexed\ndescription: Request admission guard\n---\n\n## Rules\n\n- This skill must not be indexed by a rejected request.\n")?;
    let server = HttpMcpServer::spawn(&fixture)?;
    // A different proposal receives the implemented legacy HTTP version, not
    // an unsupported claim of modern protocol support.
    let initialized = server.initialize("2026-07-28")?;
    assert_eq!(initialized["result"]["protocolVersion"], HTTP_PROTOCOL);
    let index = json!({
        "jsonrpc":"2.0", "id":2, "method":"tools/call",
        "params":{"name":"index", "arguments":{}},
    });
    for (name, value) in [
        ("Origin", "https://attacker.example"),
        ("Host", "attacker.example"),
    ] {
        let response = server
            .post()
            .header("MCP-Protocol-Version", HTTP_PROTOCOL)
            .header(name, value)
            .json(&index)
            .send()?;
        assert_protocol_error(response, 403, -32600)?;
    }
    let response = server
        .post()
        .header("MCP-Protocol-Version", "2026-07-28")
        .json(&index)
        .send()?;
    assert_protocol_error(response, 400, -32600)?;
    let response = server.post().json(&index).send()?;
    assert_protocol_error(response, 400, -32600)?;
    for id in [Value::Null, json!(1.5), json!(false)] {
        let mut malformed = index.clone();
        malformed["id"] = id;
        let response = server
            .post()
            .header("MCP-Protocol-Version", HTTP_PROTOCOL)
            .json(&malformed)
            .send()?;
        assert_protocol_error(response, 400, -32600)?;
    }
    let mut notification = index;
    notification.as_object_mut().unwrap().remove("id");
    let response = server
        .post()
        .header("MCP-Protocol-Version", HTTP_PROTOCOL)
        .json(&notification)
        .send()?;
    assert_protocol_error(response, 400, -32600)?;
    let response = server
        .post()
        .header("MCP-Protocol-Version", HTTP_PROTOCOL)
        .header("Content-Type", "application/json")
        .body("{broken")
        .send()?;
    assert_protocol_error(response, 400, -32700)?;
    let response = server
        .post()
        .json(&json!({"jsonrpc":"2.0", "id":3, "method":"initialize", "params":{}}))
        .send()?;
    assert_protocol_error(response, 400, -32602)?;

    let listed = server.tool(10, "list", json!({}))?;
    assert!(
        listed["skills"].as_array().unwrap().is_empty(),
        "rejected requests must not reach index: {listed}"
    );
    let unknown = server.request(11, "unknown/method", json!({}))?;
    assert_eq!(unknown["error"]["code"], -32601);
    let ping = server.request(12, "ping", json!({}))?;
    assert!(ping.get("result").is_some());
    Ok(())
}
