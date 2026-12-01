//! Read-only quota queries through a short-lived local CLI.
use super::{
    classify_codex_minutes, codex_home, user_home, AgentQuotaSnapshot, QuotaWindow,
    MAX_HTTP_RESPONSE_BYTES,
};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::{sleep, timeout};

const MAX_RPC_LINE: usize = 1024 * 1024;
const CODEX_TIMEOUT: Duration = Duration::from_secs(5);
const AGY_TIMEOUT: Duration = Duration::from_secs(12);
const AGY_QUOTA_PATH: &str =
    "/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary";

fn executable(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    if let Some(home) = user_home() {
        dirs.extend([
            home.join(".local/bin"),
            home.join(".bun/bin"),
            home.join("bin"),
        ]);
    }
    if cfg!(target_os = "macos") {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    }
    if let Some(app_data) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        dirs.extend([
            app_data.join("Microsoft/WinGet/Links"),
            app_data.join("Programs/OpenAI/Codex/bin"),
        ]);
    }
    let mut filenames = vec![format!("{name}{}", std::env::consts::EXE_SUFFIX)];
    if cfg!(windows) {
        filenames.push(format!("{name}.cmd"));
    }
    dirs.into_iter()
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| filenames.iter().map(move |filename| dir.join(filename)))
        .chain(
            (cfg!(target_os = "macos") && name == "codex").then_some(PathBuf::from(
                "/Applications/Codex.app/Contents/Resources/codex",
            )),
        )
        .chain(
            (cfg!(target_os = "macos") && name == "codex").then_some(PathBuf::from(
                "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex",
            )),
        )
        .find(|path| path.is_file())
}

struct LocalRpc {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl LocalRpc {
    fn start(command: &mut Command, cwd: &Path) -> Option<Self> {
        command
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = command.spawn().ok()?;
        let input = child.stdin.take()?;
        let output = BufReader::new(child.stdout.take()?);
        Some(Self {
            child,
            input,
            output,
        })
    }

    async fn send(&mut self, message: Value) -> Option<()> {
        let mut bytes = serde_json::to_vec(&message).ok()?;
        bytes.push(b'\n');
        self.input.write_all(&bytes).await.ok()
    }

    async fn read_line(&mut self, line: &mut Vec<u8>) -> Option<()> {
        line.clear();
        loop {
            let bytes = self.output.fill_buf().await.ok()?;
            if bytes.is_empty() {
                return None;
            }
            let end = bytes.iter().position(|&byte| byte == b'\n');
            let size = end.map_or(bytes.len(), |i| i + 1);
            if line.len() + size > MAX_RPC_LINE {
                return None;
            }
            line.extend_from_slice(&bytes[..size]);
            self.output.consume(size);
            if end.is_some() {
                return Some(());
            }
        }
    }

    async fn call(&mut self, message: Value) -> Option<Value> {
        let id = message["id"].as_i64()?;
        self.send(message).await?;
        let mut line = Vec::new();
        loop {
            self.read_line(&mut line).await?;
            let Ok(reply) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if reply["id"].as_i64() == Some(id) {
                return reply.get("result").cloned();
            }
        }
    }

    async fn stop(self) {
        let Self {
            mut child, input, ..
        } = self;
        drop(input);
        if timeout(Duration::from_millis(500), child.wait())
            .await
            .is_err()
        {
            #[cfg(windows)]
            if let Some(pid) = child.id() {
                let _ = timeout(
                    Duration::from_secs(1),
                    Command::new("taskkill.exe")
                        .args(["/T", "/F", "/PID", &pid.to_string()])
                        .creation_flags(0x0800_0000)
                        .stderr(Stdio::null())
                        .stdout(Stdio::null())
                        .kill_on_drop(true)
                        .status(),
                )
                .await;
            }
            let _ = child.kill().await;
        }
    }
}

pub(super) async fn codex() -> Option<AgentQuotaSnapshot> {
    let home = codex_home()?;
    if !home.is_dir() {
        return None;
    }
    let cli = executable("codex")?;
    let scratch = tempfile::tempdir().ok()?;
    let mut command = Command::new(cli);
    command.arg("app-server").env("CODEX_HOME", home);
    let mut rpc = LocalRpc::start(&mut command, scratch.path())?;
    let result = timeout(CODEX_TIMEOUT, query_codex(&mut rpc))
        .await
        .ok()
        .flatten();
    rpc.stop().await;
    result
}

async fn query_codex(rpc: &mut LocalRpc) -> Option<AgentQuotaSnapshot> {
    rpc.call(json!({
        "id": 1, "method": "initialize",
        "params": {"clientInfo": {"name": "tokendance", "version": "1"}}
    }))
    .await?;
    rpc.send(json!({"method": "initialized"})).await?;
    let result = rpc
        .call(json!({"id": 2, "method": "account/rateLimits/read",
                                    "params": {"excludeResetCreditDetails": true}}))
        .await?;
    parse_codex_limits(&result, Utc::now())
}

fn parse_codex_limits(value: &Value, now: DateTime<Utc>) -> Option<AgentQuotaSnapshot> {
    let bucket = value["rateLimitsByLimitId"]
        .get("codex")
        .filter(|v| v.is_object())
        .or_else(|| {
            value.get("rateLimits").filter(|v| {
                v.is_object() && matches!(v["limitId"].as_str().unwrap_or(""), "" | "codex")
            })
        })?;
    let mut windows: Vec<_> = ["primary", "secondary"]
        .into_iter()
        .filter_map(|slot| {
            let raw = &bucket[slot];
            let used = raw["usedPercent"]
                .as_f64()
                .filter(|n| (0.0..=100.0).contains(n))?;
            let (label, minutes) = classify_codex_minutes(raw["windowDurationMins"].as_u64()?)?;
            Some(QuotaWindow {
                used_percent: used,
                window_minutes: minutes,
                resets_at: raw["resetsAt"].as_i64(),
                provider: Some("OpenAI".into()),
                label: Some(label.into()),
            })
        })
        .collect();
    windows.sort_by_key(|window| window.window_minutes);
    (!windows.is_empty()).then(|| AgentQuotaSnapshot {
        harness_id: "codex".into(),
        observed_at: now.to_rfc3339(),
        plan: bucket["planType"].as_str().map(str::to_owned),
        status: "ready".into(),
        windows,
    })
}

pub(super) async fn antigravity() -> Option<AgentQuotaSnapshot> {
    let cli = executable("agy")?;
    let scratch = tempfile::tempdir().ok()?;
    let log = scratch.path().join("native.log");
    let mut command = Command::new(cli);
    command
        .args(["acp", "--log-file"])
        .arg(&log)
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    let mut rpc = LocalRpc::start(&mut command, scratch.path())?;
    let result = timeout(AGY_TIMEOUT, async {
        let init = rpc
            .call(json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": 1, "clientCapabilities": {},
                           "clientInfo": {"name": "tokendance", "version": "1"}}
            }))
            .await?;
        if init["protocolVersion"] != 1 {
            return None;
        }
        let port = match native_port(&log).await {
            Some(port) => port,
            None => {
                // Some versions start the native service only on the first read.
                rpc.call(
                    json!({"jsonrpc": "2.0", "id": 2, "method": "session/list", "params": {}}),
                )
                .await?;
                loop {
                    if let Some(port) = native_port(&log).await {
                        break port;
                    }
                    sleep(Duration::from_millis(50)).await;
                }
            }
        };
        query_agy_quota(port).await
    })
    .await
    .ok()
    .flatten();
    rpc.stop().await;
    result
}

async fn query_agy_quota(port: u16) -> Option<AgentQuotaSnapshot> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let mut response = client
        .post(format!("http://127.0.0.1:{port}{AGY_QUOTA_PATH}"))
        .header("Connect-Protocol-Version", "1")
        .json(&json!({"request": {"forceRefresh": false}}))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > MAX_HTTP_RESPONSE_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    parse_agy_quota(&serde_json::from_slice(&bytes).ok()?, Utc::now())
}

async fn native_port(log: &Path) -> Option<u16> {
    // The port comes from the isolated log of this CLI process, never from a session or user setting.
    let file = tokio::fs::File::open(log).await.ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_RPC_LINE as u64)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    String::from_utf8_lossy(&bytes).lines().find_map(|line| {
        let (_, suffix) = line.split_once("random port at ")?;
        let (port, _) = suffix.split_once(" for HTTP")?;
        port.parse::<u16>().ok().filter(|port| *port > 0)
    })
}

fn agy_minutes(bucket: &Value) -> Option<u64> {
    let window = bucket["window"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if window == "daily" {
        return Some(1440);
    }
    if window == "weekly" {
        return Some(10080);
    }
    if let Some((i, unit)) = window.char_indices().next_back() {
        if let Ok(amount) = window[..i].parse::<f64>() {
            let minutes = amount
                * match unit {
                    's' => 1.0 / 60.0,
                    'm' => 1.0,
                    'h' => 60.0,
                    'd' => 1440.0,
                    'w' => 10080.0,
                    _ => 0.0,
                };
            if minutes.is_finite()
                && minutes > 0.0
                && (minutes.round() - minutes).abs() < 1e-8
                && minutes <= 525_600.0
            {
                return Some(minutes.round() as u64);
            }
        }
    }
    let id = bucket["bucketId"]
        .as_str()?
        .to_ascii_lowercase()
        .replace('_', "-");
    if id.contains("five-hour") || id.contains("fivehour") || id.split('-').any(|word| word == "5h")
    {
        Some(300)
    } else if id.contains("weekly") || id.split('-').any(|word| matches!(word, "week" | "7d")) {
        Some(10080)
    } else {
        None
    }
}

fn parse_agy_quota(value: &Value, now: DateTime<Utc>) -> Option<AgentQuotaSnapshot> {
    let summary = value.get("response")?.as_object()?;
    let groups = summary
        .get("groups")
        .map(Value::as_array)
        .unwrap_or(Some(&EMPTY))?;
    let top = summary
        .get("buckets")
        .map(Value::as_array)
        .unwrap_or(Some(&EMPTY))?;
    let mut seen = HashSet::new();
    let mut windows = Vec::new();
    let bucket_groups = std::iter::once((top, "")).chain(groups.iter().filter_map(|group| {
        Some((
            group["buckets"].as_array()?,
            group["displayName"].as_str().unwrap_or(""),
        ))
    }));
    for (buckets, group) in bucket_groups {
        for bucket in buckets {
            if bucket["disabled"].as_bool() == Some(true) {
                continue;
            }
            let (Some(minutes), Some(remaining)) =
                (agy_minutes(bucket), bucket["remainingFraction"].as_f64())
            else {
                continue;
            };
            let reset = bucket["resetTime"]
                .as_str()
                .and_then(|time| DateTime::parse_from_rfc3339(time).ok());
            if reset
                .as_ref()
                .is_some_and(|time| time.timestamp_millis() <= now.timestamp_millis())
            {
                continue;
            }
            let model = bucket["modelId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(group);
            let provider: String = if model.trim().is_empty() {
                "Google".into()
            } else {
                model.chars().take(64).collect()
            };
            if !seen.insert((minutes, provider.clone())) {
                continue;
            }
            windows.push(QuotaWindow {
                used_percent: ((1.0 - remaining) * 100.0).clamp(0.0, 100.0),
                window_minutes: minutes,
                resets_at: reset.map(|time| time.timestamp()),
                provider: Some(provider),
                label: Some(match minutes {
                    300 => "five_hour".into(),
                    1440 => "daily".into(),
                    10080 => "weekly".into(),
                    _ => format!("{minutes}m"),
                }),
            });
        }
    }
    windows.sort_by_key(|window| window.window_minutes);
    Some(AgentQuotaSnapshot {
        harness_id: "antigravity".into(),
        observed_at: now.to_rfc3339(),
        plan: None,
        status: if windows.is_empty() {
            "unavailable"
        } else {
            "ready"
        }
        .into(),
        windows,
    })
}

static EMPTY: Vec<Value> = Vec::new();

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Write};

    #[test]
    fn fake_codex_process() {
        let Ok(mode) = std::env::var("TOKENDANCE_QUOTA_TEST_CHILD") else {
            return;
        };
        let input = std::io::stdin().lock();
        let mut output = std::io::stdout().lock();
        let mut methods = Vec::new();
        for line in input.lines() {
            let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
            let method = message["method"].as_str().unwrap();
            methods.push(method.to_owned());
            if mode == "timeout" {
                continue;
            }
            let result = match method {
                "initialize" => json!({}),
                "initialized" => continue,
                "account/rateLimits/read" => {
                    assert_eq!(message["params"]["excludeResetCreditDetails"], true);
                    json!({"rateLimits":{"planType":"pro","primary":{"usedPercent":57,"windowDurationMins":10080}}})
                }
                _ => panic!("unexpected CLI request: {method}"),
            };
            writeln!(output, "{}", json!({"id":message["id"], "result":result})).unwrap();
            output.flush().unwrap();
        }
        if mode != "timeout" {
            assert_eq!(
                methods,
                ["initialize", "initialized", "account/rateLimits/read"]
            );
        }
    }

    #[tokio::test]
    async fn codex_stdio_queries_quota_without_creating_a_thread_and_times_out() {
        let scratch = tempfile::tempdir().unwrap();
        for mode in ["ready", "timeout"] {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "quotas::local::tests::fake_codex_process",
                    "--nocapture",
                ])
                .env("TOKENDANCE_QUOTA_TEST_CHILD", mode);
            let mut rpc = LocalRpc::start(&mut command, scratch.path()).unwrap();
            let budget = if mode == "ready" {
                CODEX_TIMEOUT
            } else {
                Duration::from_millis(100)
            };
            let outcome = timeout(budget, query_codex(&mut rpc)).await;
            rpc.stop().await;
            if mode == "ready" {
                assert_eq!(outcome.unwrap().unwrap().windows[0].used_percent, 57.0);
            } else {
                assert!(outcome.is_err());
            }
        }
    }

    #[tokio::test]
    async fn antigravity_requests_the_native_cached_summary() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let fake = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert!(line.starts_with(&format!("POST {AGY_QUOTA_PATH} ")));
            let mut length = 0;
            loop {
                line.clear();
                assert!(socket.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut request = vec![0; length];
            socket.read_exact(&mut request).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&request).unwrap(),
                json!({"request":{"forceRefresh":false}})
            );
            let body = r#"{"response":{"buckets":[{"window":"5h","remainingFraction":0.75}]}}"#;
            socket
                .get_mut()
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        };
        let (_, quota) = timeout(AGY_TIMEOUT, async {
            tokio::join!(fake, query_agy_quota(port))
        })
        .await
        .unwrap();
        assert_eq!(quota.unwrap().windows[0].used_percent, 25.0);
    }

    #[test]
    fn codex_live_precedes_secondary_buckets_and_preserves_observation() {
        let now = DateTime::parse_from_rfc3339("2026-12-01T02:00:00Z")
            .unwrap()
            .to_utc();
        let data = json!({
            "accountId": "not-uploaded",
            "rateLimits": {"limitId": "other", "primary": {"usedPercent": 99, "windowDurationMins": 300}},
            "rateLimitsByLimitId": {"codex": {"planType": "pro", "secondary": {
                "usedPercent": 57, "windowDurationMins": 10080, "resetsAt": 1796297951
            }}}
        });
        let snapshot = parse_codex_limits(&data, now).unwrap();
        assert_eq!(snapshot.observed_at, now.to_rfc3339());
        assert_eq!(snapshot.plan.as_deref(), Some("pro"));
        assert_eq!(snapshot.windows[0].used_percent, 57.0);
        assert!(parse_codex_limits(&json!({"rateLimits": data["rateLimits"]}), now).is_none());
    }

    #[test]
    fn antigravity_keeps_groups_and_ignores_reset_or_disabled_windows() {
        let now = DateTime::parse_from_rfc3339("2026-12-01T02:00:00Z")
            .unwrap()
            .to_utc();
        let data = json!({"response": {"groups": [
            {"displayName": "Gemini", "buckets": [
                {"window": "18000s", "remainingFraction": 0.75, "resetTime": "2026-12-01T05:00:00Z"},
                {"window": "weekly", "remainingFraction": 0.9, "resetTime": "2026-12-01T02:00:00Z"}
            ]},
            {"displayName": "Other models", "buckets": [
                {"bucketId": "legacy_5h", "remainingFraction": 0.5},
                {"window": "weekly", "remainingFraction": 0.1, "disabled": true}
            ]}
        ]}});
        let snapshot = parse_agy_quota(&data, now).unwrap();
        let groups: Vec<_> = snapshot
            .windows
            .iter()
            .map(|window| {
                (
                    window.provider.as_deref().unwrap(),
                    window.window_minutes,
                    window.used_percent,
                )
            })
            .collect();
        assert_eq!(
            groups,
            vec![("Gemini", 300, 25.0), ("Other models", 300, 50.0)]
        );
        assert_eq!(
            parse_agy_quota(&json!({"response":{"groups":[]}}), now)
                .unwrap()
                .status,
            "unavailable"
        );
    }
}
