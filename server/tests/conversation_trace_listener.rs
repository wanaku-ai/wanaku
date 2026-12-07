//! Exercise conversation trace outcomes through the live Pingora listener.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::Value;

const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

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
        tokio::time::timeout(SOCKET_TIMEOUT, async {
            loop {
                assert!(self.child.try_wait().unwrap().is_none(), "server exited");
                if TcpStream::connect(self.mcp).is_ok()
                    && TcpStream::connect(self.management).is_ok()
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
        let mut stream = connect(self.mcp);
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
                let mut stream = connect(self.management);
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

fn connect(address: SocketAddr) -> TcpStream {
    let stream = TcpStream::connect_timeout(&address, SOCKET_TIMEOUT).unwrap();
    stream.set_read_timeout(Some(SOCKET_TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(SOCKET_TIMEOUT)).unwrap();
    stream
}

#[tokio::test]
async fn retains_upload_timeout_and_rejected_upload_outcomes() {
    let config_dir = tempfile::tempdir().unwrap();
    let mut server = TestServer::start(&config_dir);
    server.wait_until_ready().await;

    assert_eq!(server.request_status("stalled-upload", 64, "{"), 408);
    let stalled = server.span("stalled-upload").await;
    assert_eq!(stalled["category"], "mcp_request");
    assert_eq!(stalled["status"], "timeout");
    assert_eq!(stalled["attributes"]["http_status"], 408);

    assert_eq!(
        server.request_status("oversized-upload", 64 * 1024 * 1024, ""),
        413
    );
    let oversized = server.span("oversized-upload").await;
    assert_eq!(oversized["category"], "mcp_request");
    assert_eq!(oversized["status"], "rejected");
    assert_eq!(oversized["attributes"]["http_status"], 413);
}

#[tokio::test]
async fn retains_the_default_unsupported_method_outcome() {
    let config_dir = tempfile::tempdir().unwrap();
    let mut server = TestServer::start(&config_dir);
    server.wait_until_ready().await;

    let request = r#"{"jsonrpc":"2.0","method":"unrecognized/method","id":1}"#;
    assert_eq!(
        server.request_status("unsupported-method", request.len(), request),
        200
    );
    let span = server.span("unsupported-method").await;
    assert_eq!(span["category"], "mcp_request");
    assert_eq!(span["status"], "error");
    assert_eq!(span["attributes"]["http_status"], 200);
}
