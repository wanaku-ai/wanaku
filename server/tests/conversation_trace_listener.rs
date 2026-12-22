//! Exercise conversation trace outcomes through the live Pingora listener.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use opentelemetry::trace::{SpanId, TraceId};
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::trace::v1::{Span, span::SpanKind};
use prost::Message as _;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);
static LISTENER_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct TestServer {
    child: Child,
    mcp: SocketAddr,
    management: SocketAddr,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_pipeline_config(
    config_dir: &tempfile::TempDir,
    mcp_address: SocketAddr,
    otlp_endpoint: Option<&str>,
) -> std::path::PathBuf {
    let listener_config = config_dir.path().join("pipeline.yaml");
    let mut config: serde_yaml::Value =
        serde_yaml::from_str(include_str!("../src/default.yaml")).unwrap();
    let listeners = config["listeners"].as_sequence_mut().unwrap();
    listeners.retain(|listener| listener["name"].as_str() == Some("mcp"));
    listeners[0]["address"] = serde_yaml::Value::String(mcp_address.to_string());
    listeners[0]["downstream_read_timeout_ms"] = 250.into();
    if let Some(endpoint) = otlp_endpoint {
        config["telemetry"] = serde_yaml::Value::Mapping(serde_yaml::Mapping::from_iter([
            ("otlp_endpoint".into(), endpoint.into()),
            ("batch_interval_secs".into(), 1.into()),
            ("sampling_rate".into(), 1.0.into()),
        ]));
    }
    std::fs::write(&listener_config, serde_yaml::to_string(&config).unwrap()).unwrap();
    listener_config
}

impl TestServer {
    fn start(config_dir: &tempfile::TempDir, otlp_endpoint: Option<&str>) -> Self {
        let [mcp, management] = [(); 2].map(|()| TcpListener::bind("127.0.0.1:0").unwrap());
        let mcp_address = mcp.local_addr().unwrap();
        let management_address = management.local_addr().unwrap();
        let listener_config = write_pipeline_config(config_dir, mcp_address, otlp_endpoint);
        drop((mcp, management));

        let child = Command::new(env!("CARGO_BIN_EXE_wanaku-server"))
            .arg("--pipeline-config")
            .arg(listener_config)
            .current_dir(config_dir.path())
            .env("WANAKU_MGMT_LISTEN", management_address.to_string())
            .env("WANAKU_PERSIST_BACKEND", "none")
            .env("WANAKU_TRACE_MAX_SPANS", "32")
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")
            .env("RUST_LOG", "info")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        Self {
            child,
            mcp: mcp_address,
            management: management_address,
        }
    }

    async fn wait_until_ready(&mut self) {
        let ping = r#"{"jsonrpc":"2.0","method":"ping","id":1}"#;
        let mcp_probe = format!(
            "POST /default/mcp HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{ping}",
            ping.len()
        );
        let management_probe =
            b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
        tokio::time::timeout(STARTUP_TIMEOUT, async {
            loop {
                assert!(self.child.try_wait().unwrap().is_none(), "server exited");
                if probe(self.mcp, mcp_probe.as_bytes()).unwrap_or(false)
                    && probe(self.management, management_probe).unwrap_or(false)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("server readiness");
    }

    fn request_status(&self, conversation_id: &str, content_length: usize, body: &str) -> u16 {
        let mut stream = connect(self.mcp, SOCKET_TIMEOUT).expect("connect to MCP listener");
        write!(
            stream,
            "POST /default/mcp HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {content_length}\r\n\
             X-Conversation-Id: {conversation_id}\r\n\r\n{body}"
        )
        .unwrap();

        // Keep the upload connection open until the proxy sends its status.
        let mut status_line = String::new();
        BufReader::new(stream).read_line(&mut status_line).unwrap();
        status_line
            .split_ascii_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap()
    }

    async fn timeline(&self, conversation_id: &str) -> Value {
        tokio::time::timeout(SOCKET_TIMEOUT, async {
            loop {
                let mut stream = connect(self.management, SOCKET_TIMEOUT)
                    .expect("connect to management listener");
                write!(
                    stream,
                    "GET /api/v1/conversations/{conversation_id} HTTP/1.1\r\n\
                     Host: localhost\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).unwrap();
                if response.starts_with("HTTP/1.1 200 ") {
                    let (_, body) = response.split_once("\r\n\r\n").unwrap();
                    let timeline: Value = serde_json::from_str(body).unwrap();
                    return timeline["data"].clone();
                }
                assert!(response.starts_with("HTTP/1.1 404 "), "{response}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("retained request span")
    }
}

fn probe(address: SocketAddr, request: &[u8]) -> io::Result<bool> {
    let mut stream = connect(address, PROBE_TIMEOUT)?;
    stream.write_all(request)?;
    let mut status_line = String::new();
    BufReader::new(stream).read_line(&mut status_line)?;
    Ok(status_line.split_ascii_whitespace().nth(1) == Some("200"))
}

fn connect(address: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&address, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}

#[tokio::test]
async fn retains_timeout_rejected_upload_and_unsupported_method_outcomes() {
    let _listener = LISTENER_TESTS.lock().await;
    let config_dir = tempfile::tempdir().unwrap();
    let mut server = TestServer::start(&config_dir, None);
    server.wait_until_ready().await;

    let unsupported = r#"{"jsonrpc":"2.0","method":"unrecognized/method","id":1}"#;
    for (conversation, length, request, http_status, span_status) in [
        ("stalled-upload", 64, "{", 408, "timeout"),
        ("oversized-upload", 64 * 1024 * 1024, "", 413, "rejected"),
        (
            "unsupported-method",
            unsupported.len(),
            unsupported,
            200,
            "error",
        ),
    ] {
        assert_eq!(
            server.request_status(conversation, length, request),
            http_status,
            "{conversation}"
        );
        let timeline = server.timeline(conversation).await;
        let span = &timeline["spans"][0];
        assert_eq!(span["category"], "mcp_request");
        assert_eq!(span["status"], span_status, "{conversation}");
        assert_eq!(span["attributes"]["http_status"], http_status);
    }
}

const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const CLIENT_PARENT: &str = "00f067aa0ba902b7";
const CONVERSATION: &str = "listener-otel-session";
const OTLP_TRACE_PATH: &str = "/opentelemetry.proto.collector.trace.v1.TraceService/Export";

async fn mock_mcp_and_collector() -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp_reply)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path(OTLP_TRACE_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .append_header("content-type", "application/grpc")
                .append_header("grpc-status", "0")
                .set_body_bytes([0; 5]),
        )
        .mount(&mock)
        .await;
    mock
}

fn mcp_reply(request: &Request) -> ResponseTemplate {
    let body: Value = request.body_json().unwrap();
    let result = match body["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "test-mcp", "version": "1.0"},
        }),
        Some("notifications/initialized") => return ResponseTemplate::new(202),
        Some("tools/list") => json!({
            "tools": [{"name": "echo", "description": "Test tool", "inputSchema": {"type": "object"}}],
        }),
        Some("resources/list") => json!({"resources": []}),
        Some("resources/templates/list") => json!({"resourceTemplates": []}),
        Some("prompts/list") => json!({"prompts": []}),
        Some("tools/call") => json!({"content": [{"type": "text", "text": "forwarded"}]}),
        _ => return ResponseTemplate::new(400),
    };
    ResponseTemplate::new(200)
        .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
}

fn write_mcp_config(dir: &tempfile::TempDir, mock: &MockServer) {
    let processor = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../features/evaluator/tests/fixtures/pass.wat");
    let config = json!({
        "forwards": [{"name": "listener-test", "address": format!("{}/mcp", mock.uri())}],
        "governance": {"default": {"no_match": "allow"}},
        "evaluators": [{
            "name": "listener-test",
            "trigger": {"method": "tools/call"},
            "engine": {"type": "passthrough"},
            "processor": {"path": processor},
        }],
    });
    std::fs::write(
        dir.path().join("wanaku.yaml"),
        serde_yaml::to_string(&config).unwrap(),
    )
    .unwrap();
}

fn invoke_traced_tool(server: &TestServer) {
    // The tool body supplies no trace context. The actual HTTP listener must
    // extract the client context before evaluating and forwarding the call.
    let body =
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo","arguments":{}}}"#;
    let mut stream = connect(server.mcp, SOCKET_TIMEOUT).expect("connect to MCP listener");
    write!(
        stream,
        "POST /default/mcp HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\
         X-Conversation-Id: {CONVERSATION}\r\ntraceparent: 00-{TRACE_ID}-{CLIENT_PARENT}-01\r\n\r\n{body}",
        body.len(),
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    let reply: Value = serde_json::from_str(body).unwrap();
    assert_eq!(
        reply["result"]["content"][0]["text"], "forwarded",
        "{reply}"
    );
}

async fn forwarded_traceparent(mock: &MockServer) -> String {
    let tool_call = mock
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/mcp")
        .map(|request| request.body_json::<Value>().unwrap())
        .find(|body| body["method"] == "tools/call")
        .expect("forwarded MCP request");
    let meta = &tool_call["params"]["_meta"];
    meta["traceparent"]
        .as_str()
        .expect("forwarded MCP traceparent")
        .to_owned()
}

fn read_exports(requests: Vec<Request>) -> Vec<Span> {
    let trace_id = TraceId::from_hex(TRACE_ID).unwrap().to_bytes();
    requests
        .into_iter()
        .filter(|request| request.url.path() == OTLP_TRACE_PATH)
        .flat_map(|request| decode_export(&request.body).resource_spans)
        .flat_map(|resource| resource.scope_spans)
        .flat_map(|scope| scope.spans)
        .filter(|span| span.trace_id == trace_id)
        .collect()
}

fn decode_export(frame: &[u8]) -> ExportTraceServiceRequest {
    let (header, message) = frame.split_at_checked(5).expect("gRPC frame header");
    assert_eq!(header.first(), Some(&0), "uncompressed gRPC message");
    let length = u32::from_be_bytes(header[1..].try_into().unwrap());
    assert_eq!(message.len(), usize::try_from(length).unwrap());
    ExportTraceServiceRequest::decode(message).expect("OTLP protobuf request")
}

async fn exported_trace(mock: &MockServer) -> Vec<Span> {
    let remote_parent = SpanId::from_hex(CLIENT_PARENT).unwrap().to_bytes();
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            let spans = read_exports(mock.received_requests().await.unwrap());
            if spans.iter().any(|span| {
                span.kind == SpanKind::Server as i32 && span.parent_span_id == remote_parent
            }) && ["evaluator.execute", "mcp.forward_tool"]
                .iter()
                .all(|name| spans.iter().any(|span| span.name == *name))
            {
                break spans;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect(
        "listener exports its HTTP request, evaluator, and forwarding spans in the inbound trace",
    )
}

fn descends_from(spans: &[Span], child: &Span, ancestor: &Span) -> bool {
    let mut parent = child.parent_span_id.as_slice();
    for _ in spans {
        if parent == ancestor.span_id {
            return true;
        }
        let Some(span) = spans.iter().find(|span| span.span_id == parent) else {
            return false;
        };
        parent = &span.parent_span_id;
    }
    false
}

fn check_exported_ancestry(spans: &[Span], timeline: &Value, traceparent: &str) {
    let remote_parent = SpanId::from_hex(CLIENT_PARENT).unwrap().to_bytes();
    let request = spans
        .iter()
        .find(|span| span.kind == SpanKind::Server as i32 && span.parent_span_id == remote_parent)
        .expect("exported Praxis HTTP request span");
    for name in ["evaluator.execute", "mcp.forward_tool"] {
        let exported = spans.iter().find(|span| span.name == name).unwrap();
        assert!(
            descends_from(spans, exported, request),
            "{name} should descend from the Praxis HTTP request span"
        );
        let retained = timeline["spans"]
            .as_array()
            .unwrap()
            .iter()
            .find(|span| span["name"] == name)
            .unwrap();
        assert_eq!(retained["trace_id"], TRACE_ID);
        assert_eq!(
            SpanId::from_hex(retained["span_id"].as_str().unwrap())
                .unwrap()
                .to_bytes(),
            exported.span_id.as_slice(),
        );
        if name == "mcp.forward_tool" {
            let forwarding_id = retained["span_id"].as_str().unwrap();
            assert_eq!(traceparent, format!("00-{TRACE_ID}-{forwarding_id}-01"));
        }
    }
}

#[tokio::test]
async fn listener_exports_evaluator_and_propagates_forwarded_mcp_in_the_http_trace() {
    let _listener = LISTENER_TESTS.lock().await;
    let mock = mock_mcp_and_collector().await;
    let config_dir = tempfile::tempdir().unwrap();
    write_mcp_config(&config_dir, &mock);
    let mut server = TestServer::start(&config_dir, Some(&mock.uri()));
    server.wait_until_ready().await;

    invoke_traced_tool(&server);
    let outbound = forwarded_traceparent(&mock).await;
    let timeline = server.timeline(CONVERSATION).await;
    let spans = exported_trace(&mock).await;
    check_exported_ancestry(&spans, &timeline, &outbound);
}
