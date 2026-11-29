//! NexBot local stream-timing adapter: ingests per-request streaming decode duration
//! and TTFT records appended by NexBot's built-in loopback SSE observer & ACP runtime.
//!
//! Emits `model_timing_recorded` events ONLY (never touches token totals, request counts,
//! or costs), eliminating any possibility of double-counting with native transcript files.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::common::{json_obj, str_field, u64_field};
use super::identity::{event_id, fact_key, session_key, source_key, TypedNativeKey};
use super::jsonl_io::read_jsonl_source;
use crate::local_store::pipeline::runner::{
    CheckpointView, DecodeOutcome, DecoderState, DiscoveryBudget, FactDraft, HarnessStrategy,
    IgnoreCode, ModelAllocator, NativeFactKey, RawBatch, RawRecord, ReadBudget, RunnerError,
    SourceSpec, TimeSource, TokenAccuracy,
};
use crate::local_store::pipeline::types::{CursorKind, SourceKind};

pub const STREAM_KEY: &str = "nexbot-timing";

const MIN_OUTPUT_TOKENS: u64 = 16;
const MIN_DECODE_MS: u64 = 300;
const MAX_DURATION_MS: u64 = 3_600_000;

pub struct NexbotTimingStrategy {
    harness_id: &'static str,
    identity_secret: Vec<u8>,
    file_path: PathBuf,
    model_allocator: Option<ModelAllocator>,
}

impl NexbotTimingStrategy {
    pub fn new(harness_id: &'static str, identity_secret: Vec<u8>, file_path: PathBuf) -> Self {
        Self {
            harness_id,
            identity_secret,
            file_path,
            model_allocator: None,
        }
    }

    fn matches_path(&self, locator_ref: &str) -> bool {
        Path::new(locator_ref) == self.file_path.as_path()
    }
}

impl HarnessStrategy for NexbotTimingStrategy {
    fn set_model_allocator(&mut self, allocator: ModelAllocator) {
        self.model_allocator = Some(allocator);
    }

    fn harness_id(&self) -> &str {
        self.harness_id
    }

    fn owns_source(&self, locator_ref: &str) -> bool {
        self.matches_path(locator_ref)
    }

    fn discover(&self, _budget: DiscoveryBudget) -> Result<Vec<SourceSpec>, RunnerError> {
        if !self.file_path.is_file() {
            return Ok(vec![]);
        }
        let locator = self.file_path.to_string_lossy().into_owned();
        let sk = source_key(&self.identity_secret, self.harness_id, &locator);
        Ok(vec![SourceSpec {
            harness_id: self.harness_id.to_string(),
            source_key: sk,
            source_kind: SourceKind::Jsonl,
            locator_ref: locator,
            stream_key: STREAM_KEY.to_string(),
            cursor_kind: CursorKind::ByteOffset,
            initial_cursor_json: json!({ "offset": 0, "skipping_oversized": false }),
            initial_decoder_state_json: json!({}),
            observed_boundary_json: json!({}),
        }])
    }

    fn read(
        &self,
        locator_ref: &str,
        stream_key: &str,
        committed: &CheckpointView,
        budget: ReadBudget,
    ) -> Result<RawBatch, RunnerError> {
        if stream_key != STREAM_KEY || !self.matches_path(locator_ref) {
            return Err(RunnerError::InvalidArgument(format!(
                "unexpected nexbot timing stream {stream_key}"
            )));
        }
        read_jsonl_source(Path::new(locator_ref), committed, budget)
    }

    fn decode(
        &self,
        record: &RawRecord,
        _state: &mut DecoderState,
        logical_scope: &str,
    ) -> Result<DecodeOutcome, RunnerError> {
        let value: Value = match serde_json::from_slice(&record.payload) {
            Ok(v) => v,
            Err(_) => return Ok(DecodeOutcome::Ignore(IgnoreCode::MalformedRecord)),
        };
        let Some(o) = json_obj(&value) else {
            return Ok(DecodeOutcome::Ignore(IgnoreCode::MalformedRecord));
        };

        let Some(ts) = u64_field(o, "ts").and_then(|v| i64::try_from(v).ok()) else {
            return Ok(DecodeOutcome::Ignore(IgnoreCode::MissingEventTime));
        };
        if ts <= 0 {
            return Ok(DecodeOutcome::Ignore(IgnoreCode::MissingEventTime));
        }

        let Some(output_tokens) = u64_field(o, "output_tokens") else {
            return Ok(DecodeOutcome::Ignore(IgnoreCode::UnsupportedStructure));
        };
        let Some(decode_ms) = u64_field(o, "decode_duration_ms") else {
            return Ok(DecodeOutcome::Ignore(IgnoreCode::UnsupportedStructure));
        };
        if output_tokens < MIN_OUTPUT_TOKENS
            || decode_ms < MIN_DECODE_MS
            || decode_ms > MAX_DURATION_MS
        {
            return Ok(DecodeOutcome::Ignore(IgnoreCode::UnsupportedStructure));
        }

        let model = str_field(o, "model")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "unknown".into());
        let provider = str_field(o, "provider")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.harness_id.into());
        let native_id = str_field(o, "id")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                format!("offset:{}", record.byte_start.unwrap_or(record.ordinal))
            });

        let fk = fact_key(
            &self.identity_secret,
            self.harness_id,
            logical_scope,
            &TypedNativeKey::Str(native_id),
            "model_timing_recorded",
        );
        let eid = event_id(&self.identity_secret, &fk, 1);

        let mut activity = json!({
            "decode_duration_ms": decode_ms,
        });
        if let Some(ttft) = u64_field(o, "ttft_ms").filter(|v| *v > 0 && *v <= 300_000) {
            activity["ttft_ms"] = json!(ttft);
        }
        if let Some(dur) = u64_field(o, "duration_ms").filter(|v| *v > 0 && *v <= MAX_DURATION_MS) {
            activity["duration_ms"] = json!(dur);
        }

        let accuracy = match str_field(o, "accuracy").as_deref() {
            Some("derived") => TokenAccuracy::Derived,
            _ => TokenAccuracy::Exact,
        };
        let sess_key = str_field(o, "session_id")
            .filter(|s| !s.trim().is_empty())
            .map(|sid| session_key(&self.identity_secret, self.harness_id, &sid));

        let mut model_key = 0;
        if let Some(allocate) = &self.model_allocator {
            model_key = allocate(&provider, &model)?;
        }

        let draft = FactDraft {
            event_id: eid,
            fact_key: fk,
            fact_revision: 1,
            schema_version: 2,
            metric_semantics_version: 1,
            event_type: "model_timing_recorded".into(),
            occurred_at: ts,
            time_source: TimeSource::SourceRecord,
            model_key,
            model_identity: Some((provider, model)),
            skill_id: None,
            skill_key: None,
            session_key: sess_key,
            turn_key: None,
            cost_scope_key: None,
            accuracy,
            usage_identity: None,
            payload_sections: json!({
                "usage": {
                    "output_tokens": output_tokens,
                },
                "activity": activity,
            }),
        };
        Ok(DecodeOutcome::Emit(vec![draft]))
    }

    fn native_identity(&self, _record: &RawRecord, fact: &FactDraft) -> NativeFactKey {
        NativeFactKey {
            fact_key: fact.fact_key,
            fact_revision: fact.fact_revision,
        }
    }
}
