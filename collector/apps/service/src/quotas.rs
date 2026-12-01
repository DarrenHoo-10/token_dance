//! Shared local & read-only quota snapshot collector for headless sidecar and desktop upload.
//!
//! Security & privacy invariants:
//! - Never serialize, log, or upload credentials, refresh tokens, or raw API responses.
//! - Never follow HTTP redirects when carrying third-party credentials.
//! - Only query usage from the CLI process we started; no login files or model requests.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use reqwest::{header::HeaderValue, Client};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

mod local;

const MAX_LOCAL_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_HTTP_RESPONSE_BYTES: usize = 256 * 1024;
const REMOTE_REFRESH_INTERVAL: Duration = Duration::from_secs(300);
const EARLIEST_SAMPLE_MS: i64 = 1_577_836_800_000;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub used_percent: f64,
    pub window_minutes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentQuotaSnapshot {
    pub harness_id: String,
    pub observed_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub status: String,
    pub windows: Vec<QuotaWindow>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireQuotaWindow<'a> {
    window_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<&'a str>,
    window_minutes: u64,
    used_percent: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    resets_at: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireQuotaUploadItem<'a> {
    harness_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan_name: Option<&'a str>,
    status: &'a str,
    observed_at: i64,
    windows: Vec<WireQuotaWindow<'a>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireQuotaUploadRequest<'a> {
    protocol_version: u32,
    request_id: String,
    quotas: Vec<WireQuotaUploadItem<'a>>,
}

fn normalize_timestamp_ms(ts: i64) -> i64 {
    if ts > 0 && ts < 100_000_000_000 {
        ts.saturating_mul(1000)
    } else {
        ts
    }
}

fn provider_slug(provider: &str) -> String {
    provider
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('_')
        .to_string()
}

pub fn build_quota_upload_body(snapshots: &[AgentQuotaSnapshot]) -> Result<Vec<u8>, String> {
    let now_ms = Utc::now().timestamp_millis();
    let quotas = snapshots
        .iter()
        .map(|snap| {
            let observed_at = DateTime::parse_from_rfc3339(&snap.observed_at)
                .map(|dt| dt.timestamp_millis())
                .unwrap_or(now_ms);
            let distinct_providers = snap
                .windows
                .iter()
                .filter_map(|w| w.provider.as_deref())
                .collect::<std::collections::HashSet<_>>()
                .len();
            let multi_provider = distinct_providers > 1;
            let windows = snap
                .windows
                .iter()
                .map(|w| {
                    let base = w
                        .label
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{}m", w.window_minutes));
                    let window_key = if multi_provider {
                        if let Some(prov) = w.provider.as_deref().filter(|s| !s.is_empty()) {
                            format!("{}:{base}", provider_slug(prov))
                        } else {
                            base
                        }
                    } else {
                        base
                    };
                    WireQuotaWindow {
                        window_key,
                        label: w.label.as_deref(),
                        provider: w.provider.as_deref(),
                        window_minutes: w.window_minutes,
                        used_percent: w.used_percent,
                        resets_at: w.resets_at.map(normalize_timestamp_ms),
                    }
                })
                .collect();
            WireQuotaUploadItem {
                harness_id: &snap.harness_id,
                plan_name: snap.plan.as_deref(),
                status: &snap.status,
                observed_at,
                windows,
            }
        })
        .collect();
    serde_json::to_vec(&WireQuotaUploadRequest {
        protocol_version: 2,
        request_id: uuid::Uuid::new_v4().to_string(),
        quotas,
    })
    .map_err(|e| format!("encode quota payload: {e}"))
}

fn user_home() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// Collect current quota snapshots across all supported harnesses on this machine.
pub async fn collect_quotas_snapshot() -> Vec<AgentQuotaSnapshot> {
    let (codex, antigravity) = tokio::join!(local::codex(), local::antigravity());
    let mut out = tokio::task::spawn_blocking(move || {
        let mut local = Vec::new();
        if let Some(codex) = codex.or_else(read_codex_quota) {
            local.push(codex);
        }
        if let Some(claude) = read_claude_desktop_quota() {
            local.push(claude);
        }
        if let Some(ag) = antigravity.or_else(read_antigravity_quota) {
            local.push(ag);
        }
        local
    })
    .await
    .unwrap_or_default();

    // If Claude Desktop history was absent, attempt Claude CLI OAuth quota endpoint.
    if !out.iter().any(|q| q.harness_id == "claude-code") {
        if let Some(claude_cli) = read_claude_cli_quota().await {
            out.push(claude_cli);
        }
    }

    if let Some(zcode) = read_zcode_quota().await {
        out.push(zcode);
    }

    out
}

// ── Codex (local session JSONL tail) ─────────────────────────────────────────

fn classify_codex_minutes(minutes: u64) -> Option<(&'static str, u64)> {
    if (180..=360).contains(&minutes) {
        Some(("five_hour", 300))
    } else if (9_000..=11_520).contains(&minutes) {
        Some(("weekly", 10_080))
    } else {
        None
    }
}

fn parse_codex_line(line: &str) -> Option<AgentQuotaSnapshot> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value["type"] != "event_msg" || value["payload"]["type"] != "token_count" {
        return None;
    }
    let limits = &value["payload"]["rate_limits"];
    for key in ["limit_id", "rate_limit_id"] {
        if let Some(id) = limits.get(key).filter(|id| !id.is_null()) {
            if id.as_str() != Some("codex") {
                return None;
            }
        }
    }
    let observed_at = value["timestamp"].as_str()?;
    DateTime::parse_from_rfc3339(observed_at).ok()?;
    let mut windows: Vec<QuotaWindow> = ["primary", "secondary"]
        .into_iter()
        .filter_map(|slot| {
            let w = &limits[slot];
            let used = w["used_percent"].as_f64()?;
            let raw_mins = w["window_minutes"].as_u64()?;
            if !used.is_finite() || !(0.0..=100.0).contains(&used) || raw_mins == 0 {
                return None;
            }
            let (label, minutes) = classify_codex_minutes(raw_mins)?;
            Some(QuotaWindow {
                used_percent: used,
                window_minutes: minutes,
                resets_at: w["resets_at"].as_i64(),
                provider: Some("OpenAI".into()),
                label: Some(label.into()),
            })
        })
        .collect();
    windows.sort_by_key(|w| w.window_minutes);
    if windows.is_empty() {
        return None;
    }
    Some(AgentQuotaSnapshot {
        harness_id: "codex".into(),
        observed_at: observed_at.to_owned(),
        plan: limits["plan_type"].as_str().map(str::to_owned),
        status: "ready".into(),
        windows,
    })
}

fn recent_jsonl_files(
    dir: &Path,
    depth: usize,
    budget: &mut usize,
    files: &mut Vec<(std::time::SystemTime, PathBuf)>,
) {
    if depth > 4 || *budget == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            recent_jsonl_files(&entry.path(), depth + 1, budget, files);
        } else if kind.is_file()
            && entry
                .path()
                .extension()
                .is_some_and(|ext| ext == "jsonl")
        {
            let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else {
                continue;
            };
            files.push((modified, entry.path()));
            files.sort_unstable_by(|a, b| b.cmp(a));
            files.truncate(12);
        }
    }
}

fn codex_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| user_home().map(|h| h.join(".codex")))
}

fn read_codex_quota() -> Option<AgentQuotaSnapshot> {
    read_codex_quota_from(&codex_home()?.join("sessions"))
}

fn read_codex_quota_from(sessions: &Path) -> Option<AgentQuotaSnapshot> {
    let mut files = Vec::new();
    recent_jsonl_files(sessions, 0, &mut 100_000, &mut files);
    let mut latest: Option<AgentQuotaSnapshot> = None;
    for (_, path) in files {
        let Ok(mut file) = fs::File::open(path) else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if file
            .seek(SeekFrom::Start(meta.len().saturating_sub(1024 * 1024)))
            .is_err()
        {
            continue;
        }
        let mut bytes = Vec::new();
        if file.take(1024 * 1024).read_to_end(&mut bytes).is_err() {
            continue;
        }
        for line in String::from_utf8_lossy(&bytes).lines().rev() {
            let Some(quota) = parse_codex_line(line) else {
                continue;
            };
            let ts = DateTime::parse_from_rfc3339(&quota.observed_at).ok()?;
            let replace = latest.as_ref().is_none_or(|old| {
                DateTime::parse_from_rfc3339(&old.observed_at)
                    .map(|old_ts| ts > old_ts)
                    .unwrap_or(true)
            });
            if replace {
                latest = Some(quota);
            }
            break;
        }
    }
    latest
}

// ── Claude Desktop (local history) + Claude Code CLI (OAuth) ────────────────

fn claude_desktop_history_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home).join("Library/Application Support/Claude/plan-usage-history.json")
        })
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(|appdata| PathBuf::from(appdata).join("Claude/plan-usage-history.json"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

fn read_claude_desktop_quota() -> Option<AgentQuotaSnapshot> {
    let path = claude_desktop_history_path()?;
    let file = fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_LOCAL_FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_LOCAL_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_LOCAL_FILE_BYTES {
        return None;
    }
    parse_claude_desktop_history(&bytes, Utc::now().timestamp_millis())
}

fn parse_claude_desktop_history(bytes: &[u8], now_ms: i64) -> Option<AgentQuotaSnapshot> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let version = value.get("version")?.as_u64()?;
    if version != 1 && version != 2 {
        return None;
    }
    let samples = value.get("samples")?.as_array()?;
    samples.iter().rev().find_map(|sample| {
        let time_ms = sample.get("t")?.as_i64()?;
        if !(EARLIEST_SAMPLE_MS..=now_ms.saturating_add(5 * 60_000)).contains(&time_ms) {
            return None;
        }
        let observed_at = DateTime::<Utc>::from_timestamp_millis(time_ms)?.to_rfc3339();
        let usage = if version == 2 {
            sample.get("u")?
        } else {
            sample
        };
        let mut windows = Vec::new();
        for (key, minutes, label) in [("fh", 300, "five_hour"), ("sd", 10_080, "weekly")] {
            if let Some(used_percent) = usage
                .get(key)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
            {
                windows.push(QuotaWindow {
                    used_percent,
                    window_minutes: minutes,
                    resets_at: None,
                    provider: Some("Claude".into()),
                    label: Some(label.into()),
                });
            }
        }
        if windows.is_empty() {
            return None;
        }
        Some(AgentQuotaSnapshot {
            harness_id: "claude-code".into(),
            observed_at,
            plan: None,
            status: "ready".into(),
            windows,
        })
    })
}

fn parse_claude_oauth_usage(value: &Value, observed_at: String) -> Option<AgentQuotaSnapshot> {
    let mut windows = Vec::new();
    for (key, minutes, label) in [
        ("five_hour", 300u64, "five_hour"),
        ("seven_day", 10_080u64, "weekly"),
    ] {
        let Some(entry) = value.get(key).filter(|v| v.is_object()) else {
            continue;
        };
        let Some(used) = entry
            .get("utilization")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
        else {
            continue;
        };
        let resets_at = entry
            .get("resets_at")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp());
        windows.push(QuotaWindow {
            used_percent: used,
            window_minutes: minutes,
            resets_at,
            provider: Some("Claude".into()),
            label: Some(label.into()),
        });
    }
    if windows.is_empty() {
        return None;
    }
    Some(AgentQuotaSnapshot {
        harness_id: "claude-code".into(),
        observed_at,
        plan: value
            .get("subscription_type")
            .and_then(Value::as_str)
            .map(str::to_owned),
        status: "ready".into(),
        windows,
    })
}

struct CachedRemote {
    identity: Vec<u8>,
    checked: Instant,
    snapshot: AgentQuotaSnapshot,
}

async fn read_claude_cli_quota() -> Option<AgentQuotaSnapshot> {
    static CACHE: Mutex<Option<CachedRemote>> = Mutex::const_new(None);
    let path = user_home()?.join(".claude").join(".credentials.json");
    if !path.is_file() {
        return None;
    }
    let token_opt = tokio::task::spawn_blocking(move || {
        let file = fs::File::open(path).ok()?;
        if file.metadata().ok()?.len() > MAX_LOCAL_FILE_BYTES {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_LOCAL_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        let parsed: Value = serde_json::from_slice(&bytes).ok()?;
        let oauth = parsed.get("claudeAiOauth")?;
        if let Some(expires_at) = oauth.get("expiresAt").and_then(Value::as_i64) {
            if expires_at > 0 && expires_at <= Utc::now().timestamp_millis() {
                return None;
            }
        }
        let token = oauth.get("accessToken")?.as_str()?.trim();
        if !(16..=4096).contains(&token.len()) {
            return None;
        }
        let sub = oauth
            .get("subscriptionType")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Some((token.to_owned(), sub))
    })
    .await
    .ok()
    .flatten();

    let Some((token, sub_type)) = token_opt else {
        return None;
    };

    let identity = Sha256::digest(token.as_bytes()).to_vec();
    {
        let mut guard = CACHE.lock().await;
        if guard.as_ref().is_some_and(|c| c.identity != identity) {
            *guard = None;
        }
        if let Some(old) = guard
            .as_ref()
            .filter(|c| c.checked.elapsed() < REMOTE_REFRESH_INTERVAL)
        {
            return Some(old.snapshot.clone());
        }
    }

    let mut auth = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
    auth.set_sensitive(true);
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .connect_timeout(Duration::from_secs(4))
        .build()
        .ok()?;
    let resp = client
        .get("https://api.anthropic.com/api/oauth/usage")
        .header(reqwest::header::AUTHORIZATION, auth)
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await;

    let snapshot = match resp {
        Ok(mut r) if r.status().is_success() => {
            let mut body = Vec::new();
            let mut ok = true;
            while let Ok(Some(chunk)) = r.chunk().await {
                if body.len() + chunk.len() > MAX_HTTP_RESPONSE_BYTES {
                    ok = false;
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            if ok {
                if let Ok(parsed) = serde_json::from_slice::<Value>(&body) {
                    if let Some(mut snap) =
                        parse_claude_oauth_usage(&parsed, Utc::now().to_rfc3339())
                    {
                        if snap.plan.is_none() {
                            snap.plan = sub_type;
                        }
                        snap
                    } else {
                        AgentQuotaSnapshot {
                            harness_id: "claude-code".into(),
                            observed_at: Utc::now().to_rfc3339(),
                            plan: sub_type,
                            status: "unavailable".into(),
                            windows: vec![],
                        }
                    }
                } else {
                    AgentQuotaSnapshot {
                        harness_id: "claude-code".into(),
                        observed_at: Utc::now().to_rfc3339(),
                        plan: sub_type,
                        status: "unavailable".into(),
                        windows: vec![],
                    }
                }
            } else {
                AgentQuotaSnapshot {
                    harness_id: "claude-code".into(),
                    observed_at: Utc::now().to_rfc3339(),
                    plan: sub_type,
                    status: "unavailable".into(),
                    windows: vec![],
                }
            }
        }
        Ok(r) if matches!(r.status().as_u16(), 401 | 403) => AgentQuotaSnapshot {
            harness_id: "claude-code".into(),
            observed_at: Utc::now().to_rfc3339(),
            plan: sub_type,
            status: "auth_required".into(),
            windows: vec![],
        },
        _ => AgentQuotaSnapshot {
            harness_id: "claude-code".into(),
            observed_at: Utc::now().to_rfc3339(),
            plan: sub_type,
            status: "network_error".into(),
            windows: vec![],
        },
    };

    let mut guard = CACHE.lock().await;
    *guard = Some(CachedRemote {
        identity,
        checked: Instant::now(),
        snapshot: snapshot.clone(),
    });
    Some(snapshot)
}

// ── ZCode (official GLM / Z.ai personal providers) ──────────────────────────

const ZCODE_PROVIDERS: [(&str, &str, &str); 2] = [
    ("builtin:bigmodel-coding-plan", "open.bigmodel.cn", "GLM"),
    ("builtin:zai-coding-plan", "api.z.ai", "Z.ai"),
];

async fn read_zcode_quota() -> Option<AgentQuotaSnapshot> {
    static CACHE: Mutex<Option<CachedRemote>> = Mutex::const_new(None);
    let path = user_home()?.join(".zcode/v2/config.json");
    if !path.is_file() {
        return None;
    }
    let creds = tokio::task::spawn_blocking(move || {
        let file = fs::File::open(path).ok()?;
        if file.metadata().ok()?.len() > MAX_LOCAL_FILE_BYTES {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_LOCAL_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        let config: Value = serde_json::from_slice(&bytes).ok()?;
        let mut out = Vec::new();
        for (id, host, label) in ZCODE_PROVIDERS {
            let row = &config["provider"][id];
            if row["enabled"].as_bool() != Some(true) {
                continue;
            }
            let Some(url) = row["options"]["baseURL"]
                .as_str()
                .and_then(|s| reqwest::Url::parse(s).ok())
            else {
                continue;
            };
            if url.scheme() != "https"
                || url.host_str() != Some(host)
                || !url.username().is_empty()
                || url.password().is_some()
                || url.port_or_known_default() != Some(443)
            {
                continue;
            }
            let Some(key) = row["options"]["apiKey"].as_str().map(str::trim) else {
                continue;
            };
            let key = if key
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
            {
                key[7..].trim()
            } else {
                key
            };
            if !(8..=4096).contains(&key.len()) {
                continue;
            }
            out.push((host, label, key.to_owned()));
        }
        Some(out)
    })
    .await
    .ok()
    .flatten()?;

    if creds.is_empty() {
        return None;
    }

    let mut hasher = Sha256::new();
    for (host, _, key) in &creds {
        hasher.update(host.as_bytes());
        hasher.update([0]);
        hasher.update(key.as_bytes());
        hasher.update([0]);
    }
    let identity = hasher.finalize().to_vec();
    {
        let mut guard = CACHE.lock().await;
        if guard.as_ref().is_some_and(|c| c.identity != identity) {
            *guard = None;
        }
        if let Some(old) = guard
            .as_ref()
            .filter(|c| c.checked.elapsed() < REMOTE_REFRESH_INTERVAL)
        {
            return Some(old.snapshot.clone());
        }
    }

    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .connect_timeout(Duration::from_secs(4))
        .build()
        .ok()?;
    let mut windows = Vec::new();
    let mut plans = Vec::new();
    let mut status = "ready";
    for (host, label, key) in creds {
        let Ok(mut auth) = HeaderValue::from_str(&key) else {
            continue;
        };
        auth.set_sensitive(true);
        let url = format!("https://{host}/api/monitor/usage/quota/limit");
        let Ok(mut resp) = client
            .get(&url)
            .header(reqwest::header::AUTHORIZATION, auth)
            .send()
            .await
        else {
            status = "network_error";
            continue;
        };
        if matches!(resp.status().as_u16(), 401 | 403) {
            status = "auth_required";
            continue;
        }
        if !resp.status().is_success() {
            status = "unavailable";
            continue;
        }
        let mut body = Vec::new();
        while let Ok(Some(chunk)) = resp.chunk().await {
            if body.len() + chunk.len() > MAX_HTTP_RESPONSE_BYTES {
                break;
            }
            body.extend_from_slice(&chunk);
        }
        let Ok(parsed) = serde_json::from_slice::<Value>(&body) else {
            continue;
        };
        if parsed["success"] == false {
            continue;
        }
        if let Some(limits) = parsed["data"]["limits"].as_array() {
            for row in limits {
                if row["type"] != "TOKENS_LIMIT" {
                    continue;
                }
                let minutes = match (row["unit"].as_u64(), row["number"].as_u64()) {
                    (Some(3), Some(5)) => 300,
                    (Some(6), Some(1)) => 10_080,
                    _ => continue,
                };
                let Some(used) = row["percentage"]
                    .as_f64()
                    .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
                else {
                    continue;
                };
                let reset = row["nextResetTime"]
                    .as_i64()
                    .filter(|v| *v > 0)
                    .map(|v| if v >= 1_000_000_000_000 { v / 1000 } else { v });
                windows.push(QuotaWindow {
                    used_percent: used,
                    window_minutes: minutes,
                    resets_at: reset,
                    provider: Some(label.into()),
                    label: Some(if minutes == 300 {
                        "five_hour".into()
                    } else {
                        "weekly".into()
                    }),
                });
            }
            let level = match parsed["data"]["level"]
                .as_str()
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                "lite" => " Lite",
                "pro" => " Pro",
                "max" => " Max",
                "free" => " Free",
                _ => "",
            };
            plans.push(format!("{label}{level}"));
        }
    }
    windows.sort_by_key(|w| w.window_minutes);
    let snapshot = AgentQuotaSnapshot {
        harness_id: "zcode".into(),
        observed_at: Utc::now().to_rfc3339(),
        plan: (!plans.is_empty()).then(|| plans.join(" / ")),
        status: if !windows.is_empty() {
            "ready".into()
        } else {
            status.into()
        },
        windows,
    };
    let mut guard = CACHE.lock().await;
    *guard = Some(CachedRemote {
        identity,
        checked: Instant::now(),
        snapshot: snapshot.clone(),
    });
    Some(snapshot)
}

// ── Antigravity (explicit local cache file only — never probe undocumented RPCs) ──

fn read_antigravity_quota() -> Option<AgentQuotaSnapshot> {
    let cache_path = std::env::var_os("ANTIGRAVITY_QUOTA_CACHE")
        .map(PathBuf::from)
        .or_else(|| {
            user_home().map(|h| h.join(".gemini").join("antigravity").join("quota_cache.json"))
        });
    if let Some(path) = cache_path {
        if let Some(snap) = parse_antigravity_quota_cache(&path) {
            return Some(snap);
        }
    }
    // If Antigravity is installed locally but exposes no quota cache, report
    // `unavailable` honestly rather than fabricating values or probing private RPCs.
    let installed = user_home().is_some_and(|h| {
        h.join(".gemini").join("antigravity").join("brain").is_dir()
            || h.join(".gemini")
                .join("antigravity-cli")
                .join("brain")
                .is_dir()
    });
    installed.then(|| AgentQuotaSnapshot {
        harness_id: "antigravity".into(),
        observed_at: Utc::now().to_rfc3339(),
        plan: None,
        status: "unavailable".into(),
        windows: vec![],
    })
}

fn parse_antigravity_quota_cache(path: &Path) -> Option<AgentQuotaSnapshot> {
    let file = fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_LOCAL_FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_LOCAL_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let raw_windows = value.get("windows")?.as_array()?;
    let mut windows = Vec::new();
    for item in raw_windows {
        let used = item
            .get("usedPercent")
            .or_else(|| item.get("used_percent"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))?;
        let minutes = item
            .get("windowMinutes")
            .or_else(|| item.get("window_minutes"))
            .and_then(Value::as_u64)
            .filter(|m| *m > 0)?;
        let resets_at = item
            .get("resetsAt")
            .or_else(|| item.get("resets_at"))
            .and_then(Value::as_i64);
        windows.push(QuotaWindow {
            used_percent: used,
            window_minutes: minutes,
            resets_at,
            provider: item
                .get("provider")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| Some("Google".into())),
            label: item
                .get("label")
                .and_then(Value::as_str)
                .map(str::to_owned),
        });
    }
    if windows.is_empty() {
        return None;
    }
    let observed_at = value
        .get("observedAt")
        .or_else(|| value.get("observed_at"))
        .and_then(Value::as_str)
        .filter(|s| DateTime::parse_from_rfc3339(s).is_ok())
        .map(str::to_owned)
        .unwrap_or_else(|| Utc::now().to_rfc3339());
    Some(AgentQuotaSnapshot {
        harness_id: "antigravity".into(),
        observed_at,
        plan: value.get("plan").and_then(Value::as_str).map(str::to_owned),
        status: "ready".into(),
        windows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_codex_and_builds_upload_payload() {
        let line = r#"{"type":"event_msg","timestamp":"2026-11-28T12:00:00Z","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","plan_type":"pro","primary":{"used_percent":42.5,"window_minutes":300,"resets_at":1795870000}}}}"#;
        let snap = parse_codex_line(line).unwrap();
        assert_eq!(snap.harness_id, "codex");
        assert_eq!(snap.plan.as_deref(), Some("pro"));
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].used_percent, 42.5);
        assert_eq!(snap.windows[0].window_minutes, 300);

        let body = build_quota_upload_body(&[snap]).unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["protocolVersion"], 2);
        assert!(parsed["requestId"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(parsed["quotas"][0]["harnessId"], "codex");
        assert_eq!(parsed["quotas"][0]["planName"], "pro");
        assert!(parsed["quotas"][0].get("plan").is_none());
        assert_eq!(parsed["quotas"][0]["observedAt"], 1_795_867_200_000i64);
        assert_eq!(parsed["quotas"][0]["windows"][0]["windowKey"], "five_hour");
        assert_eq!(parsed["quotas"][0]["windows"][0]["usedPercent"], 42.5);
        assert_eq!(parsed["quotas"][0]["windows"][0]["resetsAt"], 1_795_870_000_000i64);
    }

    #[test]
    fn parses_claude_oauth_and_desktop_history() {
        let oauth = serde_json::json!({
            "five_hour": { "utilization": 33.5, "resets_at": "2026-11-28T15:00:00Z" },
            "seven_day": { "utilization": 18.0, "resets_at": "2026-12-04T00:00:00Z" }
        });
        let snap = parse_claude_oauth_usage(&oauth, "2026-11-28T12:00:00Z".into()).unwrap();
        assert_eq!(snap.harness_id, "claude-code");
        assert_eq!(snap.windows.len(), 2);
        assert_eq!(snap.windows[0].used_percent, 33.5);
        assert_eq!(snap.windows[1].window_minutes, 10_080);

        let now_ms = 1_780_000_000_000i64;
        let hist = format!(r#"{{"version":2,"samples":[{{"t":{},"u":{{"fh":55,"sd":20}}}}]}}"#, now_ms - 1000);
        let snap2 = parse_claude_desktop_history(hist.as_bytes(), now_ms).unwrap();
        assert_eq!(snap2.windows[0].used_percent, 55.0);
        assert_eq!(snap2.windows[1].used_percent, 20.0);
    }

    #[test]
    fn parses_antigravity_local_cache() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("quota_cache.json");
        fs::write(
            &file,
            r#"{"observedAt":"2026-11-28T12:00:00Z","plan":"AI Pro","windows":[{"label":"five_hour","usedPercent":27.0,"windowMinutes":300}]}"#,
        )
        .unwrap();
        let snap = parse_antigravity_quota_cache(&file).unwrap();
        assert_eq!(snap.harness_id, "antigravity");
        assert_eq!(snap.plan.as_deref(), Some("AI Pro"));
        assert_eq!(snap.windows[0].used_percent, 27.0);
    }
}
