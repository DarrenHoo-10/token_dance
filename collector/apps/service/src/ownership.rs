//! Collector ownership coordination between embedded NexBot collector sidecar
//! (primary) and standalone TokenDance Desktop (secondary).
//!
//! Coexistence invariant:
//! - Both processes use the exact same data directory (`AppPaths::production()`),
//!   `installation-id`, and `event-pipeline-v3.sqlite3`.
//! - Only one process may hold `collector.lock` at any time.
//! - NexBot has higher priority than standalone TokenDance Desktop: when NexBot's
//!   collector sidecar starts while standalone TokenDance Desktop holds the lock,
//!   NexBot sends an authenticated `POST /control/yield` to TokenDance's loopback
//!   control port so TokenDance flushes, releases `collector.lock`, and yields.
//!   When TokenDance starts while NexBot is already active, TokenDance yields and
//!   does not preempt NexBot.

use std::fs;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;
use uuid::Uuid;

use crate::platform::{self, AppPaths};

/// Exit code emitted by a secondary (`tokendance`) collector process when it
/// gracefully yields to the primary (`nexbot`) collector.
pub const YIELD_EXIT_CODE: i32 = 75;

const MAX_HTTP_REQUEST_BYTES: usize = 8 * 1024;
const COLLECTOR_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CollectorOwner {
    Tokendance,
    Nexbot,
}

impl CollectorOwner {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tokendance" | "desktop" | "primary" => Ok(Self::Tokendance),
            "nexbot" | "nex_bot" | "sidecar" => Ok(Self::Nexbot),
            other => Err(format!("invalid collector owner: {other}")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tokendance => "tokendance",
            Self::Nexbot => "nexbot",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerRecord {
    pub owner: CollectorOwner,
    pub pid: u32,
    pub control_port: u16,
    pub started_at: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation_id: Option<String>,
}

pub fn read_owner_record(paths: &AppPaths) -> Option<OwnerRecord> {
    let raw = fs::read_to_string(paths.owner_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn clear_owner_record_if_pid(paths: &AppPaths, pid: u32) {
    if let Some(record) = read_owner_record(paths) {
        if record.pid == pid {
            let _ = fs::remove_file(paths.owner_path());
        }
    }
}

pub fn update_owner_installation_id(paths: &AppPaths, pid: u32, installation_id: &str) {
    if let Some(mut record) = read_owner_record(paths) {
        if record.pid == pid {
            record.installation_id = Some(installation_id.to_string());
            if let Ok(encoded) = serde_json::to_vec_pretty(&record) {
                let _ = platform::write_private_file(&paths.owner_path(), &encoded);
            }
        }
    }
}

fn generate_ipc_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Bind a loopback-only control server (`GET /status`, `POST /control/yield`),
/// write `ipc.token` and `collector-owner.json` privately, and return the server handle.
pub async fn start_control_server(
    paths: &AppPaths,
    owner: CollectorOwner,
    installation_id: String,
    yield_tx: watch::Sender<bool>,
) -> Result<(OwnerRecord, tokio::task::JoinHandle<()>), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("bind collector control server: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("control server addr: {e}"))?
        .port();

    let token = generate_ipc_token();
    platform::write_private_file(&paths.ipc_token_path(), token.as_bytes())?;

    let record = OwnerRecord {
        owner,
        pid: std::process::id(),
        control_port: port,
        started_at: Utc::now().to_rfc3339(),
        version: COLLECTOR_VERSION.to_string(),
        installation_id: Some(installation_id.clone()),
    };
    let encoded = serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())?;
    platform::write_private_file(&paths.owner_path(), &encoded)?;

    let started = Instant::now();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let expected_token = token.clone();
            let inst_id = installation_id.clone();
            let tx = yield_tx.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; MAX_HTTP_REQUEST_BYTES];
                let n = match tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
                    .await
                {
                    Ok(Ok(n)) if n > 0 => n,
                    _ => return,
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let mut lines = req.lines();
                let Some(request_line) = lines.next() else {
                    return;
                };
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");

                let mut auth_bearer: Option<String> = None;
                for line in lines {
                    if line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("authorization") {
                            if let Some(rest) = v.trim().strip_prefix("Bearer ") {
                                auth_bearer = Some(rest.trim().to_string());
                            }
                        }
                    }
                }

                let (status, body) = match (method, path) {
                    ("GET", "/status") => (
                        "200 OK",
                        serde_json::json!({
                            "owner": owner.as_str(),
                            "pid": std::process::id(),
                            "installationId": inst_id,
                            "version": COLLECTOR_VERSION,
                            "uptimeSecs": started.elapsed().as_secs(),
                        })
                        .to_string(),
                    ),
                    ("POST", "/control/yield") => {
                        let authorized = auth_bearer
                            .as_deref()
                            .is_some_and(|got| constant_time_eq(got.as_bytes(), expected_token.as_bytes()));
                        if !authorized {
                            ("401 Unauthorized", r#"{"error":"unauthorized"}"#.to_string())
                        } else if owner == CollectorOwner::Nexbot {
                            (
                                "409 Conflict",
                                r#"{"yielding":false,"reason":"primary_owner"}"#.to_string(),
                            )
                        } else {
                            let _ = tx.send(true);
                            ("200 OK", r#"{"yielding":true}"#.to_string())
                        }
                    }
                    _ => ("404 Not Found", r#"{"error":"not_found"}"#.to_string()),
                };

                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    Ok((record, handle))
}

/// Returns true if the primary NexBot collector sidecar currently owns the
/// collector directory and responds healthily on its loopback control port.
pub async fn is_primary_active(paths: &AppPaths) -> bool {
    let Some(record) = read_owner_record(paths) else {
        return false;
    };
    if record.owner != CollectorOwner::Nexbot || record.control_port == 0 {
        return false;
    }
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(800))
        .build()
    else {
        return false;
    };
    let url = format!("http://127.0.0.1:{}/status", record.control_port);
    let Ok(resp) = client.get(&url).send().await else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    let Ok(body) = resp.json::<serde_json::Value>().await else {
        return false;
    };
    body.get("owner").and_then(|v| v.as_str()) == Some("nexbot")
}

/// Called by the primary NexBot collector sidecar before acquiring `InstanceLock`.
/// If standalone TokenDance Desktop currently holds the lock, requests a graceful
/// yield and waits up to 3 seconds for it to release ownership.
pub async fn request_yield_to_primary(paths: &AppPaths) -> bool {
    let Some(record) = read_owner_record(paths) else {
        return false;
    };
    if record.owner != CollectorOwner::Tokendance || record.control_port == 0 {
        return false;
    }
    let Ok(token) = fs::read_to_string(paths.ipc_token_path()) else {
        return false;
    };
    let token = token.trim();
    if token.is_empty() {
        return false;
    }
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return false;
    };
    let url = format!("http://127.0.0.1:{}/control/yield", record.control_port);
    let Ok(resp) = client
        .post(&url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .send()
        .await
    else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match read_owner_record(paths) {
            None => return true,
            Some(current) if current.pid != record.pid => return true,
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tokendance_yields_to_nexbot_primary_with_valid_token() {
        let dir = tempfile::tempdir().unwrap();
        let paths = AppPaths::for_root(dir.path().to_path_buf());
        paths.ensure().unwrap();

        let (tx, mut rx) = watch::channel(false);
        let (record, handle) = start_control_server(
            &paths,
            CollectorOwner::Tokendance,
            "ins_test_yield".into(),
            tx,
        )
        .await
        .unwrap();
        assert_eq!(record.owner, CollectorOwner::Tokendance);
        assert!(record.control_port > 0);
        assert!(!is_primary_active(&paths).await);

        // Unauthorized request must not trigger yield.
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let bad = client
            .post(format!("http://127.0.0.1:{}/control/yield", record.control_port))
            .header(reqwest::header::AUTHORIZATION, "Bearer wrong-token")
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status().as_u16(), 401);
        assert!(!*rx.borrow());

        // Simulate TokenDance clearing owner file once yield signal fires.
        let paths_clone = paths.clone();
        let watcher = tokio::spawn(async move {
            rx.changed().await.unwrap();
            assert!(*rx.borrow());
            clear_owner_record_if_pid(&paths_clone, std::process::id());
        });

        let yielded = request_yield_to_primary(&paths).await;
        assert!(yielded);
        watcher.await.unwrap();
        assert!(read_owner_record(&paths).is_none());
        handle.abort();
    }

    #[tokio::test]
    async fn nexbot_primary_reports_active_and_refuses_yield() {
        let dir = tempfile::tempdir().unwrap();
        let paths = AppPaths::for_root(dir.path().to_path_buf());
        paths.ensure().unwrap();

        let (tx, rx) = watch::channel(false);
        let (record, handle) = start_control_server(
            &paths,
            CollectorOwner::Nexbot,
            "ins_primary".into(),
            tx,
        )
        .await
        .unwrap();
        assert!(is_primary_active(&paths).await);

        let token = fs::read_to_string(paths.ipc_token_path()).unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .post(format!("http://127.0.0.1:{}/control/yield", record.control_port))
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", token.trim()),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 409);
        assert!(!*rx.borrow());
        clear_owner_record_if_pid(&paths, std::process::id());
        handle.abort();
    }
}
