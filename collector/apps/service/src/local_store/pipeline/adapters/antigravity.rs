//! Usage and activity from Antigravity desktop and CLI generated conversation transcripts.
//!
//! Decodes `session_started` (including subagent `parent_session_key` from sibling
//! `conversation_summaries.db`), `turn_started`, `turn_completed`, `model_usage_recorded`
//! (with paired authoritative `activity.duration_ms` for TPS, `cache_read_tokens`,
//! `cache_write_tokens`, `reasoning_tokens`, and `usage_identity`), `tool_invoked`,
//! `skill_invoked`, and `code_changed`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};

use super::common::{
    emit_activity_fact, emit_code_fact, emit_skill_fact, emit_usage_fact, json_obj,
    parse_json_record, parse_timestamp, remember_source_time, resolve_record_time, str_field,
    u64_field, SkillBook, UsageFactArgs,
};
use super::identity::{session_key as sess_hmac, source_key, TypedNativeKey};
use super::jsonl_io::read_jsonl_source;
use crate::local_store::pipeline::runner::*;
use crate::local_store::pipeline::types::{CursorKind, SourceKind, UsageIdentityMeta};

pub const HARNESS_ID: &str = "antigravity";
pub const STREAM_KEY: &str = "antigravity-transcript";
const TRANSCRIPT: &str = ".system_generated/logs/transcript.jsonl";
const MAX_REQUEST_DURATION_MS: u64 = 3_600_000;

pub struct AntigravityStrategy {
    secret: Vec<u8>,
    roots: Vec<PathBuf>,
    model_allocator: Option<ModelAllocator>,
    skill_book: SkillBook,
    skill_allocator: Option<Arc<dyn Fn([u8; 32], &str) -> i64 + Send + Sync>>,
}

impl AntigravityStrategy {
    #[allow(dead_code)]
    pub fn new(secret: Vec<u8>, roots: Vec<PathBuf>) -> Self {
        Self {
            secret,
            roots,
            model_allocator: None,
            skill_book: SkillBook::new(),
            skill_allocator: None,
        }
    }

    pub fn with_skills(
        secret: Vec<u8>,
        roots: Vec<PathBuf>,
        skill_book: SkillBook,
        skill_allocator: Arc<dyn Fn([u8; 32], &str) -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            secret,
            roots,
            model_allocator: None,
            skill_book,
            skill_allocator: Some(skill_allocator),
        }
    }

    fn transcripts(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.roots
            .iter()
            .filter_map(|root| fs::read_dir(root).ok())
            .flatten()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|ty| ty.is_dir()))
            .filter_map(|entry| {
                let path = entry.path().join(TRANSCRIPT);
                (conversation_id(&path).is_some() && path.is_file()).then_some(path)
            })
    }

    fn maybe_emit_session_started(
        &self,
        state: &mut DecoderState,
        locator: &str,
        session: &str,
        occurred_at: i64,
        time_source: TimeSource,
        out: &mut Vec<FactDraft>,
    ) {
        if state.json["antigravity_session_started"].as_bool() == Some(true) {
            return;
        }
        state.json["antigravity_session_started"] = json!(true);
        let mut fact = emit_activity_fact(
            &self.secret,
            HARNESS_ID,
            session,
            TypedNativeKey::Str(format!("session:{session}")),
            "session_started",
            occurred_at,
            time_source,
            session,
            None,
            json!({}),
        );
        if state.json["ag_parent_checked"] != true {
            state.json["ag_parent_checked"] = json!(true);
            if let Some(parent_id) = lookup_parent_conversation_id(Path::new(locator), session) {
                let parent_key = sess_hmac(&self.secret, HARNESS_ID, &parent_id);
                let encoded = URL_SAFE_NO_PAD.encode(parent_key);
                state.json["ag_parent_key"] = json!(encoded);
            }
        }
        if let Some(parent_key) = state.json["ag_parent_key"].as_str() {
            fact.payload_sections["context"] = json!({ "parent_session_key": parent_key });
        }
        out.push(fact);
    }

    fn emit_tool_effects(
        &self,
        session: &str,
        turn: Option<&str>,
        native_prefix: &str,
        tool_name: &str,
        args: &Value,
        success: Option<bool>,
        duration_ms: Option<u64>,
        occurred_at: i64,
        time_source: TimeSource,
        out: &mut Vec<FactDraft>,
    ) {
        let mut activity = json!({
            "tool_category": classify_tool_category(tool_name),
        });
        if let Some(ok) = success {
            activity["success"] = json!(ok);
        }
        if let Some(dur) = duration_ms.filter(|d| *d > 0 && *d <= MAX_REQUEST_DURATION_MS) {
            activity["duration_ms"] = json!(dur);
        }
        out.push(emit_activity_fact(
            &self.secret,
            HARNESS_ID,
            session,
            TypedNativeKey::Str(format!("tool:{native_prefix}")),
            "tool_invoked",
            occurred_at,
            time_source,
            session,
            turn,
            activity,
        ));

        let lower = tool_name.to_ascii_lowercase();
        let succeeded = success.unwrap_or(true);
        if succeeded {
            if matches!(
                lower.as_str(),
                "read_file" | "view_file" | "read" | "open_file"
            ) {
                if let Some(path) = extract_str_arg(
                    args,
                    &[
                        "Path",
                        "path",
                        "AbsolutePath",
                        "file_path",
                        "filePath",
                        "target_file",
                    ],
                ) {
                    let norm = path.replace('\\', "/");
                    if norm
                        .rsplit('/')
                        .next()
                        .is_some_and(|name| name.eq_ignore_ascii_case("SKILL.md"))
                    {
                        if let Some(alloc) = &self.skill_allocator {
                            let mut skill = emit_skill_fact(
                                &self.secret,
                                HARNESS_ID,
                                session,
                                TypedNativeKey::Str(format!("skill:{native_prefix}")),
                                occurred_at,
                                time_source,
                                &norm,
                                &self.skill_book,
                                &**alloc,
                                Some(session),
                            );
                            skill.accuracy = TokenAccuracy::Correlated;
                            skill.payload_sections = json!({ "activity": { "success": true } });
                            out.push(skill);
                        }
                    }
                }
            }
            if let Some(code) = extract_code_payload(&lower, args) {
                let mut fact = emit_code_fact(
                    &self.secret,
                    HARNESS_ID,
                    session,
                    TypedNativeKey::Str(format!("code:{native_prefix}")),
                    occurred_at,
                    time_source,
                    Some(session),
                    0,
                    0,
                );
                fact.payload_sections = json!({ "code": code });
                out.push(fact);
            }
        }
    }

    /// Each DONE user input starts a turn; the next user input closes the previous open
    /// turn so snapshot replays stay deterministic and deduplicated by step key.
    fn decode_user_input(
        &self,
        value: &Value,
        fields: &Map<String, Value>,
        state: &mut DecoderState,
        locator: &str,
        session: &str,
    ) -> Result<DecodeOutcome, RunnerError> {
        if let Some(status) = fields.get("status").and_then(Value::as_str) {
            if status != "DONE" {
                return Ok(DecodeOutcome::ContextOnly);
            }
        }
        let (Some(step), Some(Ok(at))) = (
            value["step_index"].as_i64().filter(|step| *step >= 0),
            parse_timestamp(fields.get("created_at")),
        ) else {
            return Ok(DecodeOutcome::ContextOnly);
        };
        remember_source_time(state, at, true);
        let stamp = snapshot_stamp(Path::new(locator));
        if state.json["antigravity_snapshot"] != stamp {
            state.json["antigravity_snapshot"] = stamp;
            state.json["antigravity_open_turn"] = json!(null);
        }
        let mut facts = Vec::new();
        self.maybe_emit_session_started(
            state,
            locator,
            session,
            at,
            TimeSource::SourceRecord,
            &mut facts,
        );
        if let Some(previous) = state.json["antigravity_open_turn"].as_i64() {
            facts.push(emit_activity_fact(
                &self.secret,
                HARNESS_ID,
                session,
                TypedNativeKey::I64(previous),
                "turn_completed",
                at,
                TimeSource::SourceRecord,
                session,
                Some(&previous.to_string()),
                json!({"success": true}),
            ));
        }
        let trigger = match fields.get("source").and_then(Value::as_str) {
            None | Some("USER_EXPLICIT") => "user",
            Some(_) => "system",
        };
        facts.push(emit_activity_fact(
            &self.secret,
            HARNESS_ID,
            session,
            TypedNativeKey::I64(step),
            "turn_started",
            at,
            TimeSource::SourceRecord,
            session,
            Some(&step.to_string()),
            json!({"trigger": trigger}),
        ));
        state.json["antigravity_open_turn"] = json!(step);
        Ok(DecodeOutcome::Emit(facts))
    }
}

pub fn brain_roots(home: &Path) -> Vec<PathBuf> {
    ["antigravity", "antigravity-cli"]
        .map(|client| home.join(".gemini").join(client).join("brain"))
        .to_vec()
}

fn conversation_id(path: &Path) -> Option<&str> {
    let id = path.parent()?.parent()?.parent()?.file_name()?.to_str()?;
    uuid::Uuid::parse_str(id).ok()?;
    Some(id)
}

fn snapshot_stamp(path: &Path) -> Value {
    fs::metadata(path)
        .ok()
        .map(|meta| {
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
            json!([
                meta.len(),
                modified.map(|duration| duration.as_nanos().to_string())
            ])
        })
        .unwrap_or_default()
}

/// Look up whether an Antigravity conversation is a subagent child conversation
/// from the sibling `conversation_summaries.db` (read-only, best effort).
fn lookup_parent_conversation_id(transcript_path: &Path, conv_id: &str) -> Option<String> {
    // .../<client>/brain/<conv_id>/.system_generated/logs/transcript.jsonl
    let client_dir = transcript_path
        .parent()? // logs
        .parent()? // .system_generated
        .parent()? // <conv_id>
        .parent()? // brain
        .parent()?; // <client>
    let db_path = client_dir.join("conversation_summaries.db");
    if !db_path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    const QUERIES: [&str; 4] = [
        "SELECT parent_conversation_id FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
        "SELECT parent_id FROM conversation_summaries WHERE id = ?1 LIMIT 1",
        "SELECT parent_conversation_id FROM conversations WHERE id = ?1 LIMIT 1",
        "SELECT parent_id FROM conversations WHERE conversation_id = ?1 LIMIT 1",
    ];
    for sql in QUERIES {
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(Some(parent)) = stmt.query_row([conv_id], |row| row.get::<_, Option<String>>(0))
            {
                let trimmed = parent.trim();
                if !trimmed.is_empty() && trimmed != conv_id {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

fn extract_authoritative_duration_ms(fields: &Map<String, Value>) -> Option<u64> {
    for key in [
        "duration_ms",
        "durationMs",
        "latency_ms",
        "latencyMs",
        "elapsed_ms",
        "elapsedMs",
        "generation_time_ms",
        "generationTimeMs",
    ] {
        if let Some(ms) = u64_field(fields, key) {
            if ms > 0 && ms <= MAX_REQUEST_DURATION_MS {
                return Some(ms);
            }
        }
    }
    let started = fields
        .get("started_at")
        .or_else(|| fields.get("startedAt"))
        .and_then(|v| parse_timestamp(Some(v)))
        .and_then(Result::ok);
    let ended = fields
        .get("completed_at")
        .or_else(|| fields.get("completedAt"))
        .or_else(|| fields.get("finished_at"))
        .or_else(|| fields.get("finishedAt"))
        .and_then(|v| parse_timestamp(Some(v)))
        .and_then(Result::ok);
    if let (Some(s), Some(e)) = (started, ended) {
        if e > s {
            let diff = (e - s) as u64;
            if diff <= MAX_REQUEST_DURATION_MS {
                return Some(diff);
            }
        }
    }
    None
}

fn extract_str_arg<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = args.get(*key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Some(s);
        }
    }
    None
}

fn classify_tool_category(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.contains("command")
        || lower.contains("shell")
        || lower.contains("bash")
        || lower.contains("exec")
        || lower.contains("terminal")
    {
        "shell"
    } else if lower.contains("edit")
        || lower.contains("write")
        || lower.contains("replace")
        || lower.contains("patch")
    {
        "edit"
    } else if lower.contains("read")
        || lower.contains("view")
        || lower.contains("list")
        || lower.contains("find")
        || lower.contains("grep")
        || lower.contains("search")
    {
        "read"
    } else if lower.contains("browser") || lower.contains("web") || lower.contains("url") {
        "web"
    } else if lower.contains("subagent") || lower.contains("agent") || lower.contains("swarm") {
        "subagent"
    } else if lower.contains("mcp") {
        "mcp"
    } else {
        "other"
    }
}

fn extract_code_payload(lower_tool: &str, args: &Value) -> Option<Value> {
    let lines = |s: &str| s.lines().count() as u64;
    match lower_tool {
        "edit_file" | "edit" | "replace_file_content" | "str_replace" | "search_replace" => {
            let old = extract_str_arg(
                args,
                &["Target", "TargetContent", "old_string", "oldString", "oldText"],
            )?;
            let new = extract_str_arg(
                args,
                &[
                    "Replacement",
                    "ReplacementContent",
                    "new_string",
                    "newString",
                    "newText",
                ],
            )?;
            if old == new {
                return None;
            }
            Some(json!({
                "generated": lines(new),
                "added": lines(new),
                "removed": lines(old),
                "file_touch_count": 1,
            }))
        }
        "multi_replace_file_content" => {
            let chunks = args.get("ReplacementChunks")?.as_array()?;
            let (mut added, mut removed) = (0u64, 0u64);
            for chunk in chunks {
                let old = extract_str_arg(chunk, &["TargetContent", "old_string"]).unwrap_or("");
                let new =
                    extract_str_arg(chunk, &["ReplacementContent", "new_string"]).unwrap_or("");
                if old != new {
                    added = added.saturating_add(lines(new));
                    removed = removed.saturating_add(lines(old));
                }
            }
            (added > 0 || removed > 0).then(|| {
                json!({
                    "generated": added,
                    "added": added,
                    "removed": removed,
                    "file_touch_count": 1,
                })
            })
        }
        "write_file" | "write_to_file" | "write" => {
            let content = extract_str_arg(args, &["Content", "CodeContent", "content", "contents"])?;
            if content.is_empty() {
                return None;
            }
            Some(json!({
                "generated": lines(content),
                "added": lines(content),
                "file_touch_count": 1,
            }))
        }
        _ => None,
    }
}

fn sanitize_model_name(raw: Option<&str>) -> Option<&str> {
    raw.filter(|model| {
        !model.is_empty()
            && model.len() <= 128
            && model.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/')
            })
    })
}

impl HarnessStrategy for AntigravityStrategy {
    fn harness_id(&self) -> &str {
        HARNESS_ID
    }

    fn set_model_allocator(&mut self, allocator: ModelAllocator) {
        self.model_allocator = Some(allocator);
    }

    fn collection_status(&self) -> Option<&'static str> {
        if self.transcripts().next().is_some() {
            Some("ACTIVE")
        } else if self.roots.iter().any(|root| root.is_dir()) {
            Some("DETECTED")
        } else {
            Some("UNDETECTED")
        }
    }

    fn discover(&self, budget: DiscoveryBudget) -> Result<Vec<SourceSpec>, RunnerError> {
        let mut paths: Vec<String> = self
            .transcripts()
            .filter_map(|path| path.into_os_string().into_string().ok())
            .collect();
        paths.sort_unstable();
        paths.dedup();
        if let Some(after) = budget.resume_after {
            let start = paths.partition_point(|path| path <= &after);
            if start < paths.len() {
                paths.rotate_left(start);
            }
        }
        Ok(paths
            .into_iter()
            .take(budget.max_sources)
            .map(|path| SourceSpec {
                harness_id: HARNESS_ID.into(),
                source_key: source_key(&self.secret, HARNESS_ID, &path),
                source_kind: SourceKind::Jsonl,
                locator_ref: path,
                stream_key: STREAM_KEY.into(),
                cursor_kind: CursorKind::ByteOffset,
                initial_cursor_json: json!({"offset": 0}),
                initial_decoder_state_json: json!({}),
                observed_boundary_json: json!({}),
            })
            .collect())
    }

    fn read(
        &self,
        locator: &str,
        _: &str,
        committed: &CheckpointView,
        budget: ReadBudget,
    ) -> Result<RawBatch, RunnerError> {
        let path = Path::new(locator);
        // Generated transcripts are snapshots. Their offsets are valid for one file version.
        // A rewrite may grow the file or update rows in place. Stable step IDs make replay safe.
        let stamp = snapshot_stamp(path);
        let mut checkpoint = committed.clone();
        if checkpoint.observed_boundary_json["snapshot"] != stamp {
            checkpoint.cursor_json = json!({"offset": 0});
            checkpoint.observed_boundary_json = json!({});
        }
        let mut batch = read_jsonl_source(path, &checkpoint, budget)?;
        batch.next_observed_boundary_json["snapshot"] = stamp;
        Ok(batch)
    }

    fn decode(
        &self,
        record: &RawRecord,
        state: &mut DecoderState,
        locator: &str,
    ) -> Result<DecodeOutcome, RunnerError> {
        let value = match parse_json_record(record) {
            Ok(value) => value,
            Err(outcome) => return Ok(outcome),
        };
        let Some(fields) = json_obj(&value) else {
            return Ok(DecodeOutcome::Ignore(IgnoreCode::MalformedRecord));
        };
        let Some(session) = conversation_id(Path::new(locator)) else {
            return Ok(DecodeOutcome::ContextOnly);
        };
        let kind = str_field(fields, "type").unwrap_or_default();
        let step_opt = value["step_index"].as_i64().filter(|step| *step >= 0);

        let mut out = Vec::new();

        match kind.as_str() {
            "USER_INPUT" => self.decode_user_input(&value, fields, state, locator, session),
            "TOOL_CALL" | "TOOL_RESULT" | "TOOL_EXECUTION" => {
                let (at, time_source, is_native) = match resolve_record_time(
                    fields,
                    state,
                    record,
                    &["created_at", "completed_at", "timestamp", "ts"],
                ) {
                    Ok(t) => t,
                    Err(code) => return Ok(DecodeOutcome::Ignore(code)),
                };
                remember_source_time(state, at, is_native);
                self.maybe_emit_session_started(state, locator, session, at, time_source, &mut out);
                let tool_name = str_field(fields, "tool_name")
                    .or_else(|| str_field(fields, "name"))
                    .or_else(|| str_field(fields, "tool"))
                    .unwrap_or_default();
                if !tool_name.is_empty() {
                    let call_id = str_field(fields, "call_id")
                        .or_else(|| str_field(fields, "id"))
                        .or_else(|| step_opt.map(|s| format!("step:{s}")))
                        .unwrap_or_else(|| {
                            format!("offset:{}", record.byte_start.unwrap_or(record.ordinal))
                        });
                    let args = fields
                        .get("arguments")
                        .or_else(|| fields.get("args"))
                        .or_else(|| fields.get("input"))
                        .unwrap_or(&Value::Null);
                    let success = fields
                        .get("success")
                        .and_then(Value::as_bool)
                        .or_else(|| match str_field(fields, "status").as_deref() {
                            Some("DONE" | "COMPLETED" | "SUCCESS" | "completed" | "success") => {
                                Some(true)
                            }
                            Some("ERROR" | "FAILED" | "error" | "failed") => Some(false),
                            _ => None,
                        });
                    let dur = extract_authoritative_duration_ms(fields);
                    let active_turn = state.json["antigravity_open_turn"]
                        .as_i64()
                        .map(|t| t.to_string());
                    self.emit_tool_effects(
                        session,
                        active_turn.as_deref(),
                        &call_id,
                        &tool_name,
                        args,
                        success,
                        dur,
                        at,
                        time_source,
                        &mut out,
                    );
                }
                Ok(if out.is_empty() {
                    DecodeOutcome::ContextOnly
                } else {
                    DecodeOutcome::Emit(out)
                })
            }
            "PLANNER_RESPONSE" => {
                if value["status"] != "DONE" {
                    return Ok(DecodeOutcome::ContextOnly);
                }
                let (Some(input), Some(output)) = (
                    value["input_tokens"].as_u64(),
                    value["output_tokens"].as_u64(),
                ) else {
                    return Ok(DecodeOutcome::ContextOnly);
                };
                let cache = match fields.get("cache_read_tokens") {
                    Some(raw) if raw.as_u64().is_none() => {
                        return Ok(DecodeOutcome::Ignore(IgnoreCode::MalformedRecord))
                    }
                    value => value.and_then(|raw| raw.as_u64()),
                };
                let cache_write = u64_field(fields, "cache_write_tokens")
                    .or_else(|| u64_field(fields, "cache_creation_input_tokens"));
                let reasoning = u64_field(fields, "reasoning_tokens")
                    .or_else(|| u64_field(fields, "thought_tokens"))
                    .or_else(|| u64_field(fields, "thinking_tokens"));
                let Some(context) = input
                    .checked_add(cache.unwrap_or(0))
                    .and_then(|v| v.checked_add(cache_write.unwrap_or(0)))
                else {
                    return Ok(DecodeOutcome::Ignore(IgnoreCode::MalformedRecord));
                };
                let Some(total) = context
                    .checked_add(output)
                    .filter(|total| *total <= i64::MAX as u64)
                else {
                    return Ok(DecodeOutcome::Ignore(IgnoreCode::MalformedRecord));
                };
                if total == 0 {
                    return Ok(DecodeOutcome::ContextOnly);
                }
                let (Some(step), Some(Ok(at))) =
                    (step_opt, parse_timestamp(fields.get("created_at")))
                else {
                    return Ok(DecodeOutcome::Ignore(IgnoreCode::MalformedRecord));
                };
                remember_source_time(state, at, true);
                self.maybe_emit_session_started(
                    state,
                    locator,
                    session,
                    at,
                    TimeSource::SourceRecord,
                    &mut out,
                );

                let mut fact = emit_usage_fact(UsageFactArgs {
                    secret: &self.secret,
                    harness: HARNESS_ID,
                    scope: session,
                    native: TypedNativeKey::I64(step),
                    fact_kind: "model_usage_recorded",
                    occurred_at: at,
                    time_source: TimeSource::SourceRecord,
                    token_total: total,
                    input_tokens: context,
                    output_tokens: output,
                    accuracy: TokenAccuracy::Exact,
                    session_id: Some(session),
                    turn_id: None,
                    skill_id: None,
                    skill_key: None,
                    model_key: 0,
                    cache_read_tokens: cache,
                    reasoning_tokens: reasoning,
                });
                if let Some(cw) = cache_write {
                    fact.payload_sections["usage"]["cache_write_tokens"] = json!(cw);
                }
                if let Some(dur) = extract_authoritative_duration_ms(fields) {
                    fact.payload_sections["activity"] = json!({ "duration_ms": dur });
                }
                fact.usage_identity = Some(UsageIdentityMeta {
                    session: session.to_owned(),
                    message: format!("step:{step}"),
                    ssh_mirror: false,
                });
                if let Some(model) = sanitize_model_name(value["model"].as_str()) {
                    if let Some(allocate) = &self.model_allocator {
                        fact.model_key = allocate(HARNESS_ID, model)?;
                    }
                    fact.model_identity = Some((HARNESS_ID.into(), model.into()));
                }
                out.push(fact);

                let active_turn = state.json["antigravity_open_turn"]
                    .as_i64()
                    .map(|t| t.to_string());
                if let Some(calls) = fields.get("tool_calls").and_then(Value::as_array) {
                    for (idx, call) in calls.iter().enumerate() {
                        let Some(call_obj) = call.as_object() else {
                            continue;
                        };
                        let tool_name = str_field(call_obj, "name")
                            .or_else(|| str_field(call_obj, "tool_name"))
                            .or_else(|| str_field(call_obj, "tool"))
                            .unwrap_or_default();
                        if tool_name.is_empty() {
                            continue;
                        }
                        let call_id = str_field(call_obj, "id")
                            .unwrap_or_else(|| format!("step:{step}:{idx}"));
                        let args = call_obj
                            .get("arguments")
                            .or_else(|| call_obj.get("args"))
                            .or_else(|| call_obj.get("input"))
                            .unwrap_or(&Value::Null);
                        let success = call_obj.get("success").and_then(Value::as_bool).or(Some(true));
                        let dur = extract_authoritative_duration_ms(call_obj);
                        self.emit_tool_effects(
                            session,
                            active_turn.as_deref(),
                            &call_id,
                            &tool_name,
                            args,
                            success,
                            dur,
                            at,
                            TimeSource::SourceRecord,
                            &mut out,
                        );
                    }
                }

                Ok(DecodeOutcome::Emit(out))
            }
            _ => Ok(DecodeOutcome::ContextOnly),
        }
    }

    fn native_identity(&self, _: &RawRecord, fact: &FactDraft) -> NativeFactKey {
        NativeFactKey {
            fact_key: fact.fact_key,
            fact_revision: fact.fact_revision,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_record(line: &str, ordinal: u64) -> RawRecord {
        RawRecord {
            ordinal,
            byte_start: Some(ordinal * 100),
            byte_end: Some((ordinal + 1) * 100),
            native_rowid: None,
            payload: line.as_bytes().to_vec(),
            file_mtime_ms: Some(1_780_000_000_000),
        }
    }

    #[test]
    fn decodes_session_parent_tps_tools_skills_and_code() {
        let dir = tempfile::tempdir().unwrap();
        let client_dir = dir.path().join(".gemini").join("antigravity");
        let parent_uuid = "11111111-1111-4111-8111-111111111111";
        let child_uuid = "22222222-2222-4222-8222-222222222222";
        let transcript = client_dir
            .join("brain")
            .join(child_uuid)
            .join(TRANSCRIPT);
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, "").unwrap();

        let db = Connection::open(client_dir.join("conversation_summaries.db")).unwrap();
        db.execute(
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, parent_conversation_id TEXT)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2)",
            [child_uuid, parent_uuid],
        )
        .unwrap();
        drop(db);

        let book = SkillBook::new();
        let strat = AntigravityStrategy::with_skills(
            b"test-secret".to_vec(),
            vec![client_dir.join("brain")],
            book,
            Arc::new(|_, _| 42),
        );
        let mut state = DecoderState::default();
        let locator = transcript.to_str().unwrap();

        let user_line = r#"{"type":"USER_INPUT","status":"DONE","source":"USER_EXPLICIT","step_index":0,"created_at":"2026-11-28T10:00:00Z"}"#;
        let DecodeOutcome::Emit(facts) = strat
            .decode(&raw_record(user_line, 0), &mut state, locator)
            .unwrap()
        else {
            panic!("expected Emit for USER_INPUT");
        };
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[0].event_type, "session_started");
        assert!(facts[0]
            .payload_sections
            .pointer("/context/parent_session_key")
            .and_then(Value::as_str)
            .is_some());
        assert_eq!(facts[1].event_type, "turn_started");

        let planner_line = json!({
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "step_index": 1,
            "created_at": "2026-11-28T10:00:05Z",
            "model": "gemini-2.5-pro",
            "input_tokens": 1000,
            "cache_read_tokens": 800,
            "cache_write_tokens": 200,
            "output_tokens": 400,
            "thought_tokens": 150,
            "duration_ms": 4000,
            "tool_calls": [
                {
                    "id": "call-1",
                    "name": "read_file",
                    "arguments": { "Path": "C:/skills/code-review/SKILL.md" }
                },
                {
                    "id": "call-2",
                    "name": "edit_file",
                    "arguments": { "Target": "a\nb", "Replacement": "a\nb\nc\nd" }
                }
            ]
        })
        .to_string();
        let DecodeOutcome::Emit(facts) = strat
            .decode(&raw_record(&planner_line, 1), &mut state, locator)
            .unwrap()
        else {
            panic!("expected Emit for PLANNER_RESPONSE");
        };
        let usage = facts
            .iter()
            .find(|f| f.event_type == "model_usage_recorded")
            .expect("usage fact");
        assert_eq!(
            usage.payload_sections.pointer("/activity/duration_ms").and_then(Value::as_u64),
            Some(4000)
        );
        assert_eq!(
            usage.payload_sections.pointer("/usage/cache_write_tokens").and_then(Value::as_u64),
            Some(200)
        );
        assert_eq!(
            usage.payload_sections.pointer("/usage/reasoning_tokens").and_then(Value::as_u64),
            Some(150)
        );
        assert!(usage.usage_identity.is_some());
        assert_eq!(
            facts.iter().filter(|f| f.event_type == "tool_invoked").count(),
            2
        );
        assert_eq!(
            facts.iter().filter(|f| f.event_type == "skill_invoked").count(),
            1
        );
        assert_eq!(
            facts.iter().filter(|f| f.event_type == "code_changed").count(),
            1
        );

        let user2_line = r#"{"type":"USER_INPUT","status":"DONE","source":"USER_EXPLICIT","step_index":3,"created_at":"2026-11-28T10:00:09Z"}"#;
        let DecodeOutcome::Emit(facts2) = strat
            .decode(&raw_record(user2_line, 2), &mut state, locator)
            .unwrap()
        else {
            panic!("expected Emit for second USER_INPUT");
        };
        assert!(facts2.iter().any(|f| f.event_type == "turn_completed"));
        assert!(facts2.iter().any(|f| f.event_type == "turn_started"));
    }
}
