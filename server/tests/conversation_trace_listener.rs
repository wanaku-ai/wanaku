//! Exercise conversation trace outcomes through the live Pingora listener.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::Value;

const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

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

impl TestServer {
    fn start(config_dir: &tempfile::TempDir) -> Self {
        let [mcp, management] = [(); 2].map(|()| TcpListener::bind("127.0.0.1:0").unwrap());
        let listener_config = config_dir.path().join("pipeline.yaml");
        let mut config: serde_yaml::Value =
            serde_yaml::from_str(include_str!("../src/default.yaml")).unwrap();
        let listeners = config["listeners"].as_sequence_mut().unwrap();
        listeners.retain(|listener| listener["name"].as_str() == Some("mcp"));
        let mcp_address = mcp.local_addr().unwrap();
        let management_address = management.local_addr().unwrap();
        listeners[0]["address"] = serde_yaml::Value::String(mcp_address.to_string());
        listeners[0]["downstream_read_timeout_ms"] = 250.into();
        std::fs::write(&listener_config, serde_yaml::to_string(&config).unwrap()).unwrap();
        drop((mcp, management));

        let child = Command::new(env!("CARGO_BIN_EXE_wanaku-server"))
            .arg("--pipeline-config")
            .arg(listener_config)
            .current_dir(config_dir.path())
            .env("WANAKU_MGMT_LISTEN", management_address.to_string())
            .env("WANAKU_PERSIST_BACKEND", "none")
            .env("WANAKU_TRACE_MAX_SPANS", "32")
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

    async fn span(&self, conversation_id: &str) -> Value {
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
                    return timeline["data"]["spans"][0].clone();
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
    let config_dir = tempfile::tempdir().unwrap();
    let mut server = TestServer::start(&config_dir);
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
        let span = server.span(conversation).await;
        assert_eq!(span["category"], "mcp_request");
        assert_eq!(span["status"], span_status, "{conversation}");
        assert_eq!(span["attributes"]["http_status"], http_status);
    }
}
