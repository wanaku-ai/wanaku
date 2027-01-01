//! Check the request identity boundary through the live listeners.
//!
//! Each test sends the same identity headers from loopback. The configuration
//! decides whether loopback is the trusted proxy or a caller that forges them.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const ISSUER: &str = "https://idp.example/realms/wanaku";
const ACTOR: &str = "https://idp.example/realms/wanaku#user-1";
const TIMEOUT: Duration = Duration::from_secs(10);
const LISTENERS: [&str; 3] = ["mcp", "inference", "a2a"];

/// Each test releases its reserved ports before the server binds them. Run one
/// test at a time, so that another test cannot take a released port.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Server {
    child: Child,
    addresses: [SocketAddr; 4],
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    async fn start(trusted_proxy: &str, required: &[&str], upstream: &MockServer) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let sockets = [(); 4].map(|()| TcpListener::bind("127.0.0.1:0").unwrap());
        let addresses = sockets
            .each_ref()
            .map(|socket| socket.local_addr().unwrap());
        write_pipeline(&dir, &addresses, upstream);
        write_config(&dir, trusted_proxy, required, upstream);
        drop(sockets);
        let child = Command::new(env!("CARGO_BIN_EXE_wanaku-server"))
            .args(["--pipeline-config", "pipeline.yaml"])
            .current_dir(dir.path())
            .env("WANAKU_MGMT_LISTEN", addresses[3].to_string())
            .env("WANAKU_AUTH_BOUNDARY", "trusted_proxy")
            .env("WANAKU_FORWARD_HEADERS", "x-forwarded-user")
            .env("WANAKU_PERSIST_BACKEND", "none")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Self {
            child,
            addresses,
            _dir: dir,
        };
        server.wait_until_ready().await;
        server
    }

    async fn wait_until_ready(&mut self) {
        tokio::time::timeout(TIMEOUT, async {
            while !self
                .addresses
                .iter()
                .all(|address| TcpStream::connect(address).is_ok())
            {
                assert!(self.child.try_wait().unwrap().is_none(), "server exited");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("server readiness");
    }

    /// Send one request and return the status and the JSON body.
    async fn send(
        &self,
        listener: &str,
        target: (&str, &str),
        headers: &str,
        body: &Value,
    ) -> (u16, Value) {
        let index = LISTENERS.iter().position(|name| *name == listener);
        let address = self.addresses[index.unwrap_or(3)];
        let body = if target.0 == "GET" {
            String::new()
        } else {
            body.to_string()
        };
        let request = format!(
            "{} {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n{headers}\r\n{body}",
            target.0,
            target.1,
            body.len()
        );
        tokio::task::spawn_blocking(move || exchange(address, &request))
            .await
            .unwrap()
    }

    async fn manage(&self, method: &str, path: &str, body: &Value) -> Value {
        let (status, response) = self
            .send("management", (method, path), &identity_headers(), body)
            .await;
        assert_eq!(status, 200, "{method} {path}: {response}");
        response["data"].clone()
    }
}

fn exchange(address: SocketAddr, request: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head.split_ascii_whitespace().nth(1).unwrap();
    // A chunked body has its size on the line before the JSON document.
    let json = body.lines().find(|line| line.starts_with(['{', '[']));
    (
        status.parse().unwrap(),
        json.and_then(|line| serde_json::from_str(line).ok())
            .unwrap_or(Value::Null),
    )
}

fn write_pipeline(dir: &tempfile::TempDir, addresses: &[SocketAddr; 4], upstream: &MockServer) {
    let yaml = include_str!("../src/default.yaml")
        .replace("127.0.0.1:11434", &upstream.address().to_string());
    let mut config: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
    for listener in config["listeners"].as_sequence_mut().unwrap() {
        let index = LISTENERS
            .iter()
            .position(|name| listener["name"].as_str() == Some(name))
            .unwrap();
        listener["address"] = addresses[index].to_string().into();
    }
    let yaml = serde_yaml::to_string(&config).unwrap();
    std::fs::write(dir.path().join("pipeline.yaml"), yaml).unwrap();
}

fn write_config(
    dir: &tempfile::TempDir,
    trusted_proxy: &str,
    required: &[&str],
    upstream: &MockServer,
) {
    let config = json!({
        "identity": {
            "issuer": ISSUER,
            "trusted_proxies": [trusted_proxy],
            "required_listeners": required,
            "workload_claim": "azp",
            "claims": ["department"],
        },
        "namespaces": [{"name": "secure", "auth_required": true}],
        "forwards": [{
            "name": "tools",
            "address": format!("{}/mcp", upstream.uri()),
            "namespace": "secure",
        }],
        "governance": {"default": {"no_match": "allow"}},
    });
    let yaml = serde_yaml::to_string(&config).unwrap();
    std::fs::write(dir.path().join("wanaku.yaml"), yaml).unwrap();
}

/// The headers that oauth2-proxy sets, with the verified token.
fn identity_headers() -> String {
    let claims = json!({"iss": ISSUER, "sub": "user-1", "azp": "agent-7", "department": "x"});
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    format!(
        "X-Forwarded-User: user-1\r\nX-Forwarded-Groups: role:admin\r\n\
         X-Auth-Request-User: forged\r\nAuthorization: Bearer e30.{payload}.sig\r\n"
    )
}

fn upstream_reply(request: &Request) -> ResponseTemplate {
    let body: Value = request.body_json().unwrap_or_default();
    let result = match body["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "upstream", "version": "1.0"},
        }),
        Some("notifications/initialized") => return ResponseTemplate::new(202),
        Some("tools/list") => json!({"tools": [
            {"name": "echo", "description": "echo", "inputSchema": {"type": "object"}}
        ]}),
        Some("resources/list") => json!({"resources": []}),
        Some("resources/templates/list") => json!({"resourceTemplates": []}),
        Some("prompts/list") => json!({"prompts": []}),
        _ => json!({"content": [{"type": "text", "text": "done"}]}),
    };
    ResponseTemplate::new(200)
        .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
}

async fn upstream() -> MockServer {
    let upstream = MockServer::start().await;
    Mock::given(any())
        .respond_with(upstream_reply)
        .mount(&upstream)
        .await;
    upstream
}

fn tool_call() -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "echo", "arguments": {}}})
}

fn agent_call() -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "message/send",
        "params": {"message": {"kind": "message", "messageId": "m1", "role": "user",
            "parts": [{"kind": "text", "text": "hi"}]}}})
}

const TOOLS: (&str, &str) = ("POST", "/secure/mcp");
const AGENT: (&str, &str) = ("POST", "/secure/a2a/worker");
const INFERENCE: (&str, &str) = ("POST", "/v1/chat/completions");
const EVENTS: (&str, &str) = ("GET", "/api/v1/audit/events");

async fn register_agent(server: &Server, upstream: &MockServer) {
    let agent = json!({"name": "worker", "namespace": "secure",
        "address": format!("{}/rpc", upstream.uri())});
    server.manage("POST", "/api/v1/agents", &agent).await;
}

/// The requests that an upstream received after discovery.
async fn proxied_requests(upstream: &MockServer) -> Vec<Request> {
    let requests = upstream.received_requests().await.unwrap();
    requests
        .into_iter()
        .filter(|request| {
            let body: Value = request.body_json().unwrap_or_default();
            request.url.path() != "/mcp" || body["method"] == "tools/call"
        })
        .collect()
}

#[tokio::test]
async fn forged_identity_headers_are_rejected_on_every_listener() {
    let _serial = SERIAL.lock().await;
    let upstream = upstream().await;
    let required = ["management", "inference", "a2a"];
    let server = Server::start("192.0.2.1", &required, &upstream).await;
    let headers = identity_headers();

    let (status, response) = server.send("mcp", TOOLS, &headers, &tool_call()).await;
    assert_eq!(status, 200);
    assert_eq!(response["error"]["code"], -32001, "{response}");
    for (listener, target, body) in [
        ("a2a", AGENT, agent_call()),
        ("inference", INFERENCE, json!({"messages": []})),
        ("management", EVENTS, Value::Null),
    ] {
        let (status, response) = server.send(listener, target, &headers, &body).await;
        assert_eq!(status, 401, "{listener}: {response}");
    }
    assert!(proxied_requests(&upstream).await.is_empty());

    let health = ("GET", "/healthz");
    let (status, _) = server.send("management", health, "", &Value::Null).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn forged_identity_is_ignored_and_stripped_on_public_paths() {
    let _serial = SERIAL.lock().await;
    let upstream = upstream().await;
    let server = Server::start("192.0.2.1", &[], &upstream).await;
    let agent = json!({"name": "worker", "namespace": "default",
        "address": format!("{}/rpc", upstream.uri())});
    server.manage("POST", "/api/v1/agents", &agent).await;
    let headers = identity_headers();

    let inference = json!({"messages": []});
    for (listener, target, body) in [
        ("a2a", ("POST", "/default/a2a/worker"), agent_call()),
        ("inference", INFERENCE, inference),
    ] {
        let (status, response) = server.send(listener, target, &headers, &body).await;
        assert_eq!(status, 200, "{listener}: {response}");
    }
    let mut call = tool_call();
    call["params"]["name"] = "absent".into();
    let target = ("POST", "/default/mcp");
    server.send("mcp", target, &headers, &call).await;

    assert_no_identity_headers(&proxied_requests(&upstream).await, 2);
    let revision = put_policy(&server).await;
    assert!(revision["actor"].is_null(), "{revision}");
    let events = server.manage(EVENTS.0, EVENTS.1, &Value::Null).await;
    let events = events["events"].as_array().unwrap();
    assert!(!events.is_empty());
    assert!(events.iter().all(|event| event.get("actor").is_none()));
}

/// Activation restores a revision, so each feature records two of them.
async fn assert_revision_actors(server: &Server) {
    for feature in ["action-policies", "evaluators"] {
        let path = format!("/api/v1/{feature}/revisions");
        server
            .manage("POST", &format!("{path}/1/activate"), &json!({}))
            .await;
        let revisions = server.manage("GET", &path, &Value::Null).await;
        let revisions = revisions.as_array().unwrap();
        assert_eq!(revisions.len(), 2, "{feature}");
        assert!(
            revisions.iter().all(|revision| revision["actor"] == ACTOR),
            "{revisions:?}"
        );
    }
}

#[tokio::test]
async fn trusted_proxy_identity_reaches_every_listener() {
    let _serial = SERIAL.lock().await;
    let upstream = upstream().await;
    let required = ["management", "inference", "a2a", "mcp"];
    let server = Server::start("127.0.0.1", &required, &upstream).await;
    register_agent(&server, &upstream).await;
    put_policy(&server).await;
    let evaluators = json!({"evaluators": []});
    server
        .manage("PUT", "/api/v1/evaluators", &evaluators)
        .await;
    assert_revision_actors(&server).await;

    let headers = identity_headers();
    for (listener, target, body) in [
        ("mcp", TOOLS, tool_call()),
        ("a2a", AGENT, agent_call()),
        ("inference", INFERENCE, json!({"messages": []})),
    ] {
        let (status, response) = server.send(listener, target, &headers, &body).await;
        assert_eq!(status, 200, "{listener}: {response}");
        assert!(response.get("error").is_none(), "{listener}: {response}");
    }
    assert_no_identity_headers(&proxied_requests(&upstream).await, 3);
    assert_attributed(&server, "tools/call").await;
    assert_attributed(&server, "SendMessage").await;
    assert_attributed(&server, "evaluator.update").await;
}

/// A trusted proxy without a user, for example on a public route.
#[tokio::test]
async fn trusted_proxy_without_a_user_reaches_only_public_routes() {
    let _serial = SERIAL.lock().await;
    let upstream = upstream().await;
    let required = ["management", "inference", "mcp"];
    let server = Server::start("127.0.0.1", &required, &upstream).await;
    let forged = "X-Auth-Request-User: user-1\r\nX-Forwarded-Email: a@example.com\r\n";
    for (listener, target, expected) in [
        ("mcp", TOOLS, 401),
        ("inference", INFERENCE, 401),
        ("management", EVENTS, 401),
        (
            "mcp",
            ("GET", "/.well-known/oauth-protected-resource/secure/mcp"),
            200,
        ),
        (
            "inference",
            ("GET", "/.well-known/openid-configuration"),
            401,
        ),
    ] {
        let (status, response) = server.send(listener, target, forged, &tool_call()).await;
        assert_eq!(status, expected, "{listener} {target:?}: {response}");
    }
    let preflight = "Origin: https://ui.example\r\nAccess-Control-Request-Method: POST\r\n";
    let target = ("OPTIONS", "/secure/mcp");
    let (status, _) = server.send("mcp", target, preflight, &Value::Null).await;
    assert!((200..300).contains(&status), "preflight: {status}");
}

async fn put_policy(server: &Server) -> Value {
    let policy = json!({"policy": {"rules": [
        {"id": "allow", "effect": "allow", "selectors": {"operation": "tools/call"}}
    ]}});
    let response = server
        .manage("PUT", "/api/v1/action-policies", &policy)
        .await;
    response["revision"].clone()
}

fn assert_no_identity_headers(requests: &[Request], expected: usize) {
    assert_eq!(requests.len(), expected);
    for request in requests {
        let names = wanaku_types::identity::identity_header_names(&request.headers);
        assert!(names.is_empty(), "{}: {names:?}", request.url);
    }
}

async fn assert_attributed(server: &Server, operation: &str) {
    let path = format!("/api/v1/audit/events?operation={operation}");
    let page = server.manage("GET", &path, &Value::Null).await;
    let events = page["events"].as_array().unwrap();
    assert!(!events.is_empty(), "{operation}");
    for event in events {
        assert_eq!(event["actor"], ACTOR, "{event}");
        assert_eq!(event["workload"], "agent-7", "{event}");
    }
}
