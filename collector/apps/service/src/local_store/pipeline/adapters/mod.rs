//! P3 harness adapters: HarnessStrategy implementations + capability matrix.
//!
//! Strategies own discover / read / decode / native_identity. Public runner
//! (P2) owns lease, budget, admission, and checkpoint CAS.

mod antigravity;
mod capability;
mod claude_desktop;
mod claude_desktop_store;
mod codex;
mod common;
mod cursor;
mod cursor_usage;
mod doubao;
mod doubao_storage;
mod droid;
mod identity;
mod jsonl_harness;
mod jsonl_io;
mod native_jsonl;
mod nexbot_timing;
mod opencode;
mod qoder;
mod registry;
mod zcode;
mod zstd_jsonl;

#[cfg(test)]
mod tests;

pub use antigravity::{
    brain_roots as antigravity_brain_roots, HARNESS_ID as ANTIGRAVITY_ID,
    STREAM_KEY as ANTIGRAVITY_STREAM_KEY,
};
pub use capability::{
    for_harness, should_throttle, stream_level, CapabilityLevel, HarnessCapability,
    StreamCapability, ALL as CAPABILITY_ALL, CLAUDE as CAP_CLAUDE, CODEX as CAP_CODEX,
    CURSOR as CAP_CURSOR, DEEPSEEK as CAP_DEEPSEEK, DOUBAO as CAP_DOUBAO, DROID as CAP_DROID,
    GROK as CAP_GROK, OPENCODE as CAP_OPENCODE, PI as CAP_PI, QODER as CAP_QODER,
    WORKBUDDY as CAP_WORKBUDDY, ZCODE as CAP_ZCODE,
};
pub use codex::{decode_otlp_cumulative_for_test, CodexStrategy, HARNESS_ID as CODEX_ID};
pub use common::SkillBook;
pub use cursor::{CursorStrategy, HARNESS_ID as CURSOR_ID};
pub use cursor_usage::CursorUsagePaths;
pub use droid::{DroidStrategy, HARNESS_ID as DROID_ID};
pub use identity::{
    content_hash, event_id, fact_key, session_key, skill_key, source_key, turn_key, TypedNativeKey,
};
pub use jsonl_harness::{
    JsonlHarnessStrategy, JsonlProfile, CLAUDE, DEEPSEEK, DOUBAO, GROK, PI, WORKBUDDY,
};
pub use opencode::{OpenCodeStrategy, HARNESS_ID as OPENCODE_ID};
pub use qoder::{QoderStrategy, HARNESS_ID as QODER_ID};
pub use registry::{AdapterRoots, HarnessRegistry, SkillAllocator};
pub use zcode::{ZcodeStrategy, HARNESS_ID as ZCODE_ID};

#[cfg(test)]
pub(crate) use zcode::SQL_CODE as ZCODE_SQL_CODE;

#[cfg(test)]
mod coverage_audit;
