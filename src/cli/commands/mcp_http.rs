//! Loopback Streamable HTTP transport for the serial MCP dispatcher.
//!
//! This module owns HTTP framing and bounded socket I/O. It deliberately knows
//! nothing about application stores: only the dispatcher receives complete,
//! admitted requests, and database handles never cross a worker thread.

use std::convert::Infallible;
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Body, Bytes, Incoming};
use hyper::header::{ACCEPT, ALLOW, CACHE_CONTROL, CONNECTION, CONTENT_TYPE, HOST, ORIGIN};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::Value;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;

use super::mcp_protocol::{self, ProtocolError, RequestHeaders};

pub(super) const PROTOCOL_VERSION: &str = "2025-11-25";
pub(super) const SUPPORTED_VERSIONS: &[&str] = &[mcp_protocol::MODERN_VERSION, PROTOCOL_VERSION];
const MAX_REQUEST_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy)]
struct Limits {
    connections: usize,
    queue: usize,
    header_timeout: Duration,
    body_timeout: Duration,
    queue_timeout: Duration,
    write_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 64,
            queue: 32,
            header_timeout: Duration::from_secs(10),
            body_timeout: Duration::from_secs(15),
            queue_timeout: Duration::from_secs(5),
            write_timeout: Duration::from_secs(30),
        }
    }
}

pub(super) struct HttpRequest {
    pub body: String,
    pub protocol_version: Option<String>,
    pub modern: bool,
    pub reply: oneshot::Sender<HttpReply>,
}

pub(super) struct HttpReply {
    pub status: u16,
    pub body: Option<String>,
}

pub(super) enum HttpEvent {
    Request(HttpRequest),
    Failed(io::Error),
}

/// A single I/O runtime serves bounded concurrent clients. The owner receives
/// requests synchronously and can keep non-Send application state on its thread.
pub(super) struct HttpServer {
    address: SocketAddr,
    requests: mpsc::Receiver<HttpEvent>,
    shutdown: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl HttpServer {
    pub fn bind(port: u16) -> io::Result<Self> {
        Self::bind_with_limits(port, Limits::default())
    }

    fn bind_with_limits(port: u16, limits: Limits) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (events, requests) = mpsc::channel(limits.queue);
        let (shutdown, stopped) = oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("ms-mcp-http".to_string())
            .spawn(move || {
                runtime.block_on(async move {
                    if let Err(error) = serve(listener, events.clone(), stopped, limits).await {
                        let _ = events.send(HttpEvent::Failed(error)).await;
                    }
                });
            })?;
        Ok(Self {
            address,
            requests,
            shutdown: Some(shutdown),
            worker: Some(worker),
        })
    }

    pub const fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn next_event(&mut self) -> Option<HttpEvent> {
        self.requests.blocking_recv()
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.requests.close();
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

async fn serve(
    listener: TcpListener,
    events: mpsc::Sender<HttpEvent>,
    mut stopped: oneshot::Receiver<()>,
    limits: Limits,
) -> io::Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let port = listener.local_addr()?.port();
    let slots = Arc::new(Semaphore::new(limits.connections));
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stopped => break,
            Some(_) = clients.join_next(), if !clients.is_empty() => {},
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                };
                let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
                    // Refuse excess sockets before allocating a parser or body.
                    continue;
                };
                let events = events.clone();
                clients.spawn(async move {
                    let _slot = slot;
                    let (ready, mut response_ready) = watch::channel(false);
                    let service = service_fn(move |request| {
                        let events = events.clone();
                        let ready = ready.clone();
                        async move {
                            let response = receive(request, port, events, limits).await;
                            let _ = ready.send(true);
                            Ok::<_, Infallible>(response)
                        }
                    });
                    let mut builder = http1::Builder::new();
                    builder
                        .keep_alive(false)
                        .max_headers(64)
                        .max_buf_size(32 * 1024)
                        .timer(TokioTimer::new())
                        .header_read_timeout(limits.header_timeout);
                    let connection = builder.serve_connection(TokioIo::new(stream), service);
                    tokio::pin!(connection);
                    tokio::select! {
                        _ = &mut connection => {},
                        _ = response_ready.changed() => {
                            // The write deadline starts after tool execution,
                            // so a long index operation is not timed out while
                            // it is still committing. A slow reader is bounded.
                            let _ = tokio::time::timeout(limits.write_timeout, &mut connection).await;
                        },
                    }
                });
            },
        }
    }
    clients.shutdown().await;
    Ok(())
}

type HttpResponse = Response<Full<Bytes>>;

async fn receive(
    request: Request<Incoming>,
    port: u16,
    events: mpsc::Sender<HttpEvent>,
    limits: Limits,
) -> HttpResponse {
    // Keep each header independently: joining duplicate routing fields could
    // cause an intermediary and the tool dispatcher to select different work.
    let protocol_version = single_header(request.headers(), "mcp-protocol-version")
        .map(|value| value.map(str::to_owned));
    let method =
        single_header(request.headers(), "mcp-method").map(|value| value.map(str::to_owned));
    let name = single_header(request.headers(), "mcp-name").map(|value| value.map(str::to_owned));
    let modern_hint = match &protocol_version {
        Ok(Some(version)) => version != PROTOCOL_VERSION,
        Ok(None) => {
            request.headers().contains_key("mcp-method")
                || request.headers().contains_key("mcp-name")
        }
        Err(()) => true,
    };
    let failure = |status, message| error_reply(status, message, modern_hint);
    if !trusted_endpoint(&request, port) {
        return failure(StatusCode::FORBIDDEN, "Untrusted Host or Origin");
    }
    if request.uri().path() != "/mcp" {
        return failure(StatusCode::NOT_FOUND, "MCP endpoint is /mcp");
    }
    if request.method() != Method::POST {
        let mut response = failure(StatusCode::METHOD_NOT_ALLOWED, "Use POST /mcp");
        response
            .headers_mut()
            .insert(ALLOW, "POST".parse().unwrap());
        return response;
    }
    if !json_content_type(request.headers()) {
        return failure(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json with UTF-8 encoding",
        );
    }
    if !accepts(request.headers(), "application/json")
        || !accepts(request.headers(), "text/event-stream")
    {
        return failure(
            StatusCode::NOT_ACCEPTABLE,
            "Accept must allow application/json and text/event-stream",
        );
    }
    if request
        .body()
        .size_hint()
        .upper()
        .is_some_and(|size| size > MAX_REQUEST_BYTES as u64)
    {
        return failure(StatusCode::PAYLOAD_TOO_LARGE, "MCP request exceeds 1 MiB");
    }
    let body = match tokio::time::timeout(
        limits.body_timeout,
        Limited::new(request.into_body(), MAX_REQUEST_BYTES).collect(),
    )
    .await
    {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(error)) if error.is::<LengthLimitError>() => {
            return failure(StatusCode::PAYLOAD_TOO_LARGE, "MCP request exceeds 1 MiB");
        }
        Ok(Err(_)) => return failure(StatusCode::BAD_REQUEST, "Incomplete HTTP request body"),
        Err(_) => return failure(StatusCode::REQUEST_TIMEOUT, "HTTP request body timed out"),
    };
    let body = match String::from_utf8(body.to_vec()) {
        Ok(body) => body,
        Err(_) => return failure(StatusCode::BAD_REQUEST, "MCP requests must use UTF-8"),
    };
    let parsed = serde_json::from_str::<Value>(&body);
    let modern = modern_hint || parsed.as_ref().is_ok_and(mcp_protocol::is_modern_request);
    let response_identity = if modern {
        let request = match parsed {
            Ok(request) => request,
            Err(error) => {
                return protocol_error_reply(
                    ProtocolError {
                        code: -32700,
                        message: format!("Parse error: {error}"),
                        data: None,
                    },
                    &Value::Null,
                );
            }
        };
        for (header, value) in [
            ("MCP-Protocol-Version", &protocol_version),
            ("Mcp-Method", &method),
            ("Mcp-Name", &name),
        ] {
            if value.is_err() {
                return protocol_error_reply(
                    ProtocolError::header(&format!("duplicate or malformed {header}")),
                    &request,
                );
            }
        }
        let headers = RequestHeaders {
            version: protocol_version
                .as_ref()
                .ok()
                .and_then(|value| value.as_deref()),
            method: method.as_ref().ok().and_then(|value| value.as_deref()),
            name: name.as_ref().ok().and_then(|value| value.as_deref()),
        };
        if let Err(error) =
            mcp_protocol::validate_modern_http_request(&request, &headers, SUPPORTED_VERSIONS)
        {
            return protocol_error_reply(error, &request);
        }
        Some(serde_json::json!({"id": request["id"]}))
    } else {
        None
    };
    let protocol_version = protocol_version.unwrap_or_default();
    let unavailable = |message: &str| match &response_identity {
        Some(request) => make_response(HttpReply {
            status: 503,
            body: Some(
                ProtocolError {
                    code: -32603,
                    message: message.into(),
                    data: Some(serde_json::json!({"retryable": true})),
                }
                .response(request)
                .to_string(),
            ),
        }),
        None => error_reply(StatusCode::SERVICE_UNAVAILABLE, message, false),
    };
    // Reserve admission before handing off the request. A full queue must not
    // execute a request later after reporting that it was refused.
    let permit = match tokio::time::timeout(limits.queue_timeout, events.reserve()).await {
        Ok(Ok(permit)) => permit,
        _ => {
            return unavailable("MCP dispatcher is busy; retry the request");
        }
    };
    let (reply, response) = oneshot::channel();
    permit.send(HttpEvent::Request(HttpRequest {
        body,
        protocol_version,
        modern,
        reply,
    }));
    match response.await {
        Ok(reply) => make_response(reply),
        Err(_) => unavailable("MCP dispatcher is unavailable"),
    }
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, ()> {
    let mut values = headers.get_all(name).iter();
    let value = values.next();
    if values.next().is_some() {
        return Err(());
    }
    value
        .map(|value| value.to_str().map_err(|_| ()))
        .transpose()
}

fn trusted_endpoint(request: &Request<Incoming>, port: u16) -> bool {
    let Ok(Some(host)) = single_header(request.headers(), HOST.as_str()) else {
        return false;
    };
    let Ok(authority) = host.parse::<hyper::http::uri::Authority>() else {
        return false;
    };
    if authority.as_str().contains('@')
        || !(authority.host().eq_ignore_ascii_case("localhost") || authority.host() == "127.0.0.1")
        || authority.port_u16().unwrap_or(80) != port
    {
        return false;
    }
    if request
        .uri()
        .authority()
        .is_some_and(|value| value != &authority)
        || request
            .uri()
            .scheme_str()
            .is_some_and(|scheme| scheme != "http")
    {
        return false;
    }
    match single_header(request.headers(), ORIGIN.as_str()) {
        Ok(None) => true,
        Ok(Some(origin)) => origin.parse::<hyper::Uri>().is_ok_and(|origin| {
            origin.scheme_str() == Some("http")
                && origin.authority().is_some_and(|value| value == &authority)
                && origin.path() == "/"
                && origin.query().is_none()
        }),
        Err(()) => false,
    }
}

fn json_content_type(headers: &HeaderMap) -> bool {
    let Ok(Some(content_type)) = single_header(headers, CONTENT_TYPE.as_str()) else {
        return false;
    };
    let mut parts = content_type.split(';');
    if !parts
        .next()
        .is_some_and(|part| part.trim().eq_ignore_ascii_case("application/json"))
    {
        return false;
    }
    parts.all(|part| {
        let Some((name, value)) = part.trim().split_once('=') else {
            return false;
        };
        !name.trim().eq_ignore_ascii_case("charset")
            || value.trim().trim_matches('"').eq_ignore_ascii_case("utf-8")
    })
}

fn accepts(headers: &HeaderMap, media_type: &str) -> bool {
    let mut best_match = None;
    for value in headers.get_all(ACCEPT) {
        let Ok(value) = value.to_str() else { continue };
        for range in value.split(',') {
            let mut parts = range.split(';');
            let media_range = parts.next().unwrap_or_default().trim();
            let specificity = if media_range.eq_ignore_ascii_case(media_type) {
                2
            } else if media_range.strip_suffix("/*").is_some_and(|prefix| {
                media_type
                    .split_once('/')
                    .is_some_and(|(kind, _)| kind.eq_ignore_ascii_case(prefix))
            }) {
                1
            } else if media_range == "*/*" {
                0
            } else {
                continue;
            };
            let allowed = parts.all(|parameter| {
                let Some((name, value)) = parameter.trim().split_once('=') else {
                    return true;
                };
                !name.trim().eq_ignore_ascii_case("q")
                    || value
                        .trim()
                        .parse::<f32>()
                        .is_ok_and(|quality| quality > 0.0 && quality <= 1.0)
            });
            // A specific refusal (application/json;q=0) takes precedence
            // over a permissive wildcard, as required by HTTP negotiation.
            if best_match.is_none_or(|(priority, _)| specificity >= priority) {
                best_match = Some((specificity, allowed));
            }
        }
    }
    best_match.is_some_and(|(_, allowed)| allowed)
}

fn error_reply(status: StatusCode, message: &str, modern: bool) -> HttpResponse {
    let mut response = serde_json::json!({
        "jsonrpc": "2.0",
        "error": {"code": -32600, "message": message},
    });
    if !modern {
        response["id"] = Value::Null;
    }
    make_response(HttpReply {
        status: status.as_u16(),
        body: Some(response.to_string()),
    })
}

fn protocol_error_reply(error: ProtocolError, request: &Value) -> HttpResponse {
    make_response(HttpReply {
        status: 400,
        body: Some(error.response(request).to_string()),
    })
}

fn make_response(reply: HttpReply) -> HttpResponse {
    let has_body = reply.body.is_some();
    let mut response = Response::new(Full::new(Bytes::from(reply.body.unwrap_or_default())));
    *response.status_mut() =
        StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response
        .headers_mut()
        .insert(CONNECTION, "close".parse().unwrap());
    response
        .headers_mut()
        .insert(CACHE_CONTROL, "no-store".parse().unwrap());
    if has_body {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, "application/json".parse().unwrap());
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Instant;

    struct WireResponse {
        status: u16,
        headers: String,
        body: String,
    }

    fn connect(address: SocketAddr) -> TcpStream {
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(3)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    }

    fn read_response(stream: &mut TcpStream) -> WireResponse {
        let mut wire = String::new();
        stream.read_to_string(&mut wire).unwrap();
        let (headers, body) = wire.split_once("\r\n\r\n").expect("HTTP response framing");
        WireResponse {
            status: headers.split_whitespace().nth(1).unwrap().parse().unwrap(),
            headers: headers.to_lowercase(),
            body: body.to_string(),
        }
    }

    fn exchange(address: SocketAddr, wire: Vec<u8>) -> WireResponse {
        let mut stream = connect(address);
        stream.write_all(&wire).unwrap();
        read_response(&mut stream)
    }

    fn post(address: SocketAddr, body: &str) -> Vec<u8> {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: {PROTOCOL_VERSION}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ).into_bytes()
    }

    fn modern_request(method: &str) -> Value {
        serde_json::json!({
            "jsonrpc": "2.0", "id": "modern-1", "method": method,
            "params": {
                "name": "index", "arguments": {},
                "_meta": {
                    (mcp_protocol::VERSION_KEY): mcp_protocol::MODERN_VERSION,
                    (mcp_protocol::CAPABILITIES_KEY): {},
                },
            },
        })
    }

    fn modern_post(address: SocketAddr, body: &str, method: &str) -> String {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: {}\r\nMcp-Method: {method}\r\nMcp-Name: index\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            mcp_protocol::MODERN_VERSION,
            body.len(),
        )
    }

    fn next_request(server: &mut HttpServer) -> HttpRequest {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match server.requests.try_recv() {
                Ok(HttpEvent::Request(request)) => return request,
                Ok(HttpEvent::Failed(error)) => panic!("HTTP worker failed: {error}"),
                Err(mpsc::error::TryRecvError::Disconnected) => panic!("HTTP worker exited"),
                Err(mpsc::error::TryRecvError::Empty) => {
                    assert!(Instant::now() < deadline, "HTTP request was not dispatched");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    fn finish(request: HttpRequest, status: u16, body: Option<&str>) {
        assert!(
            request
                .reply
                .send(HttpReply {
                    status,
                    body: body.map(str::to_string),
                })
                .is_ok()
        );
    }

    #[test]
    fn http_delivers_post_bodies_and_empty_notification_responses() {
        let mut server = HttpServer::bind(0).unwrap();
        let address = server.address();
        let body = r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#;
        let wire = post(address, body);
        let client = std::thread::spawn(move || exchange(address, wire));
        let request = next_request(&mut server);
        assert_eq!(request.body, body);
        assert_eq!(request.protocol_version.as_deref(), Some(PROTOCOL_VERSION));
        assert!(!request.modern);
        finish(
            request,
            200,
            Some(r#"{"jsonrpc":"2.0","id":7,"result":{}}"#),
        );
        let response = client.join().unwrap();
        assert_eq!(response.status, 200);
        assert!(response.headers.contains("content-type: application/json"));
        assert!(response.headers.contains("cache-control: no-store"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&response.body).unwrap()["id"],
            7
        );

        let notification = post(
            address,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        );
        let client = std::thread::spawn(move || exchange(address, notification));
        finish(next_request(&mut server), 202, None);
        let response = client.join().unwrap();
        assert_eq!(response.status, 202);
        assert!(response.body.is_empty());
    }

    #[test]
    fn http_modern_requests_discover_dispatch_and_complete_without_initialization() {
        let mut server = HttpServer::bind(0).unwrap();
        let address = server.address();
        let mut calls = 0;
        for method in ["server/discover", "tools/call", "ping", "unknown/method"] {
            let body = modern_request(method).to_string();
            // Encoded routing names must be decoded before comparison and the
            // application must still see the original JSON name exactly once.
            let wire = modern_post(address, &body, method)
                .replace("Mcp-Name: index", "Mcp-Name: =?base64?aW5kZXg=?=");
            let client = std::thread::spawn(move || exchange(address, wire.into_bytes()));
            let request = next_request(&mut server);
            assert!(request.modern);
            assert_eq!(
                request.protocol_version.as_deref(),
                Some(mcp_protocol::MODERN_VERSION),
            );
            let parsed: Value = serde_json::from_str(&request.body).unwrap();
            let response = mcp_protocol::dispatch_modern_request(
                &parsed,
                SUPPORTED_VERSIONS,
                "ms",
                "test",
                |request| {
                    calls += 1;
                    assert_eq!(request["params"]["name"], "index");
                    serde_json::json!({
                        "jsonrpc": "2.0", "id": request["id"],
                        "result": {"content": [{"type": "text", "text": "indexed once"}]},
                    })
                },
            );
            finish(
                request,
                mcp_protocol::http_status(&response),
                Some(&response.to_string()),
            );
            let response = client.join().unwrap();
            let parsed: Value = serde_json::from_str(&response.body).unwrap();
            assert_eq!(parsed["id"], "modern-1");
            assert!(!response.headers.contains("mcp-session-id"));
            if matches!(method, "ping" | "unknown/method") {
                assert_eq!(response.status, 404);
                assert_eq!(parsed["error"]["code"], -32601);
            } else {
                assert_eq!(response.status, 200);
                assert_eq!(parsed["result"]["resultType"], "complete");
                assert_eq!(
                    parsed["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
                    "ms",
                );
                if method == "server/discover" {
                    assert_eq!(
                        parsed["result"]["supportedVersions"],
                        serde_json::json!(SUPPORTED_VERSIONS)
                    );
                } else {
                    assert_eq!(parsed["result"]["content"][0]["text"], "indexed once");
                }
            }
        }
        assert_eq!(
            calls, 1,
            "only the valid tools/call may reach the application"
        );
    }

    #[test]
    fn http_modern_rejects_missing_mismatched_and_duplicate_headers_before_dispatch() {
        let mut server = HttpServer::bind(0).unwrap();
        let address = server.address();
        let valid = modern_post(
            address,
            &modern_request("tools/call").to_string(),
            "tools/call",
        );
        let version = format!("MCP-Protocol-Version: {}\r\n", mcp_protocol::MODERN_VERSION);
        for wire in [
            valid.replace(&version, ""),
            valid.replace("Mcp-Method: tools/call\r\n", ""),
            valid.replace("Mcp-Name: index\r\n", ""),
            valid.replace("Mcp-Method: tools/call", "Mcp-Method: tools/list"),
            valid.replace("Mcp-Name: index", "Mcp-Name: search"),
            valid.replace(
                &version,
                &format!("MCP-Protocol-Version: {PROTOCOL_VERSION}\r\n"),
            ),
            valid.replace(&version, &format!("{version}{version}")),
            valid.replace(
                "Mcp-Method: tools/call",
                "Mcp-Method: tools/call\r\nMcp-Method: tools/call",
            ),
            valid.replace("Mcp-Name: index", "Mcp-Name: index\r\nMcp-Name: index"),
            valid.replace("Mcp-Name: index", "Mcp-Name: =?base64?!!!!?="),
        ] {
            let response = exchange(address, wire.into_bytes());
            assert_eq!(response.status, 400, "{}", response.body);
            let response: Value = serde_json::from_str(&response.body).unwrap();
            assert_eq!(response["id"], "modern-1");
            assert_eq!(response["error"]["code"], -32020);
            assert!(matches!(
                server.requests.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
    }

    #[test]
    fn http_modern_rejects_unsupported_malformed_and_notification_requests_before_dispatch() {
        let mut server = HttpServer::bind(0).unwrap();
        let address = server.address();
        let unsupported = modern_request("tools/call")
            .to_string()
            .replace(mcp_protocol::MODERN_VERSION, "2099-01-01");
        let wire = modern_post(address, &unsupported, "tools/call")
            .replace(mcp_protocol::MODERN_VERSION, "2099-01-01");
        let response = exchange(address, wire.into_bytes());
        assert_eq!(response.status, 400);
        let response: Value = serde_json::from_str(&response.body).unwrap();
        assert_eq!(response["error"]["code"], -32022);
        assert_eq!(
            response["error"]["data"]["supported"],
            serde_json::json!(SUPPORTED_VERSIONS)
        );
        assert_eq!(response["error"]["data"]["requested"], "2099-01-01");

        let mut missing_id = modern_request("tools/call");
        missing_id.as_object_mut().unwrap().remove("id");
        let mut null_id = modern_request("tools/call");
        null_id["id"] = Value::Null;
        let mut fractional_id = modern_request("tools/call");
        fractional_id["id"] = serde_json::json!(1.5);
        let mut missing_meta = modern_request("tools/call");
        missing_meta["params"]
            .as_object_mut()
            .unwrap()
            .remove("_meta");
        let mut missing_capabilities = modern_request("tools/call");
        missing_capabilities["params"]["_meta"]
            .as_object_mut()
            .unwrap()
            .remove(mcp_protocol::CAPABILITIES_KEY);
        let mut invalid_arguments = modern_request("tools/call");
        invalid_arguments["params"]["arguments"] = serde_json::json!([]);
        for (body, code, echo_id) in [
            ("{broken".to_string(), -32700, false),
            ("[]".to_string(), -32600, false),
            (missing_id.to_string(), -32600, false),
            (null_id.to_string(), -32600, false),
            (fractional_id.to_string(), -32600, false),
            (missing_meta.to_string(), -32602, true),
            (missing_capabilities.to_string(), -32602, true),
            (invalid_arguments.to_string(), -32602, true),
        ] {
            let response = exchange(
                address,
                modern_post(address, &body, "tools/call").into_bytes(),
            );
            assert_eq!(response.status, 400, "{}", response.body);
            let response: Value = serde_json::from_str(&response.body).unwrap();
            assert_eq!(response["error"]["code"], code, "{response}");
            assert_eq!(response.get("id").is_some(), echo_id, "{response}");
            assert!(matches!(
                server.requests.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
    }

    #[test]
    fn http_modern_dispatcher_failure_preserves_request_identity() {
        let mut server = HttpServer::bind(0).unwrap();
        let address = server.address();
        let wire = modern_post(
            address,
            &modern_request("tools/call").to_string(),
            "tools/call",
        );
        let client = std::thread::spawn(move || exchange(address, wire.into_bytes()));
        drop(next_request(&mut server));
        let response = client.join().unwrap();
        assert_eq!(response.status, 503);
        let response: Value = serde_json::from_str(&response.body).unwrap();
        assert_eq!(response["id"], "modern-1");
        assert_eq!(response["error"]["code"], -32603);
        assert_eq!(response["error"]["data"]["retryable"], true);
    }

    #[test]
    fn http_rejects_untrusted_headers_and_unsupported_requests_before_dispatch() {
        let mut server = HttpServer::bind(0).unwrap();
        let address = server.address();
        let valid = String::from_utf8(post(address, "{}")).unwrap();
        let cases = [
            (
                valid.replace(&format!("Host: {address}"), "Host: attacker.example"),
                403,
            ),
            (
                valid.replace(
                    "Content-Type:",
                    "Origin: https://attacker.example\r\nContent-Type:",
                ),
                403,
            ),
            (
                valid.replace("Content-Type:", "Origin: null\r\nContent-Type:"),
                403,
            ),
            (
                valid.replace(
                    "Content-Type:",
                    &format!("Host: {address}\r\nContent-Type:"),
                ),
                403,
            ),
            (
                valid.replace("application/json\r\nAccept:", "text/plain\r\nAccept:"),
                415,
            ),
            (
                valid.replace("application/json, text/event-stream", "application/json"),
                406,
            ),
            (
                valid.replace(
                    "application/json, text/event-stream",
                    "application/json, text/event-stream;q=0",
                ),
                406,
            ),
            (
                valid.replace(
                    "application/json, text/event-stream",
                    "application/json;q=0, */*",
                ),
                406,
            ),
            (valid.replace(PROTOCOL_VERSION, "2099-01-01"), 400),
            (valid.replace("POST /mcp", "POST /elsewhere"), 404),
            (valid.replace("POST /mcp", "GET /mcp"), 405),
            (valid.replace("POST /mcp", "DELETE /mcp"), 405),
        ];
        for (wire, status) in cases {
            let response = exchange(address, wire.into_bytes());
            assert_eq!(response.status, status, "{}", response.body);
            if status == 405 {
                assert!(response.headers.contains("allow: post"));
            }
            assert!(matches!(
                server.requests.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
    }

    #[test]
    fn http_checks_chunked_body_limits_and_rejects_broken_framing() {
        let mut server = HttpServer::bind(0).unwrap();
        let address = server.address();
        let prefix = format!(
            "POST /mcp HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: {PROTOCOL_VERSION}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
        );
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let valid = format!("{prefix}{:x}\r\n{body}\r\n0\r\n\r\n", body.len());
        let client = std::thread::spawn(move || exchange(address, valid.into_bytes()));
        let request = next_request(&mut server);
        assert_eq!(request.body, body);
        finish(request, 200, Some("{}"));
        assert_eq!(client.join().unwrap().status, 200);

        let oversized = "x".repeat(MAX_REQUEST_BYTES + 1);
        let wire = format!("{prefix}{:x}\r\n{oversized}\r\n0\r\n\r\n", oversized.len());
        assert_eq!(exchange(address, wire.into_bytes()).status, 413);
        let wire = format!("{prefix}not-a-chunk-size\r\n");
        assert_eq!(exchange(address, wire.into_bytes()).status, 400);
        let wire = format!(
            "POST /mcp HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\n\r\n",
            MAX_REQUEST_BYTES + 1,
        );
        assert_eq!(exchange(address, wire.into_bytes()).status, 413);
        assert!(matches!(
            server.requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn http_stalled_body_and_idle_client_do_not_block_other_requests() {
        let limits = Limits {
            header_timeout: Duration::from_millis(500),
            body_timeout: Duration::from_millis(500),
            ..Limits::default()
        };
        let mut server = HttpServer::bind_with_limits(0, limits).unwrap();
        let address = server.address();
        let mut idle = connect(address);
        let mut stalled = connect(address);
        let headers = format!(
            "POST /mcp HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: 100\r\n\r\nx"
        );
        stalled.write_all(headers.as_bytes()).unwrap();
        let good = post(address, "{}");
        let client = std::thread::spawn(move || exchange(address, good));
        finish(next_request(&mut server), 200, Some("{}"));
        assert_eq!(client.join().unwrap().status, 200);
        assert_eq!(read_response(&mut stalled).status, 408);
        let mut byte = [0];
        assert_eq!(idle.read(&mut byte).unwrap(), 0, "idle headers must expire");
        assert!(matches!(
            server.requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn http_full_queue_refuses_without_later_dispatch() {
        let limits = Limits {
            queue: 1,
            queue_timeout: Duration::from_millis(100),
            ..Limits::default()
        };
        let mut server = HttpServer::bind_with_limits(0, limits).unwrap();
        let address = server.address();
        let first = post(address, r#"{"id":1}"#);
        let client = std::thread::spawn(move || exchange(address, first));
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.requests.is_empty() {
            assert!(Instant::now() < deadline, "first request must fill queue");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(exchange(address, post(address, r#"{"id":2}"#)).status, 503);
        let modern = modern_post(
            address,
            &modern_request("tools/call").to_string(),
            "tools/call",
        );
        let rejected = exchange(address, modern.into_bytes());
        assert_eq!(rejected.status, 503);
        let rejected: Value = serde_json::from_str(&rejected.body).unwrap();
        assert_eq!(rejected["id"], "modern-1");
        assert_eq!(rejected["error"]["code"], -32603);
        assert_eq!(rejected["error"]["data"]["retryable"], true);
        let request = next_request(&mut server);
        assert!(request.body.contains("1"));
        finish(request, 200, Some("{}"));
        assert_eq!(client.join().unwrap().status, 200);
        assert!(matches!(
            server.requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}
