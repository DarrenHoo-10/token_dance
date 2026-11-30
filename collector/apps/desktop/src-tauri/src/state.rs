use std::collections::HashMap;

#[cfg(test)]
#[path = "review3_state_probes.rs"]
mod review3_state_probes;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use acquisition::SecretResolver;
use adapter_grok_build::{hook_auth_token, write_session_end_hook};
use adapter_sdk::{ConfigMutation, SetupPlan};
use chrono::Utc;
use collector_service::local_store::pipeline::adapters::{ANTIGRAVITY_ID, ANTIGRAVITY_STREAM_KEY};
use collector_service::{
    detect_local, grok_user_home, start_listener, AppPaths, DetectionSnapshot, InstanceLock,
    ProductionService,
};
use config_executor::{EncryptedBackupStore, SemanticVerifier, SetupPlanExecutor};
use protocol::EventEnvelope;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;
use wal_spool::InjectedKeyProvider;
use wal_spool::{AckPayload, KeyProvider, WalStore};

use crate::autostart::{AutostartProvider, SystemAutostartManager};
use crate::local_store::pipeline::{event_pipeline_v2_client_enabled, Grain};
use crate::local_store::{LeasedBatch, LocalStore, PipelineRuntime, PipelineStore, PipelineWriter};
use crate::usage_ledger::{AgentUsageSnapshot, DayUsage, HourUsage, DISPLAY_DAYS};

const COLLECTOR_VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) fn beijing_today() -> chrono::NaiveDate {
    beijing_date_at(Utc::now())
}

fn beijing_date_at(now: chrono::DateTime<Utc>) -> chrono::NaiveDate {
    now
        .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).expect("UTC+8"))
        .date_naive()
}

#[cfg(test)]
mod beijing_day_tests {
    use super::beijing_date_at;

    #[test]
    fn desktop_today_rolls_over_at_the_collector_day_boundary() {
        let before = chrono::DateTime::parse_from_rfc3339("2026-09-27T15:59:59Z")
            .unwrap().to_utc();
        let after = chrono::DateTime::parse_from_rfc3339("2026-09-27T16:00:00Z")
            .unwrap().to_utc();
        assert_eq!(beijing_date_at(before).to_string(), "2026-09-27");
        assert_eq!(beijing_date_at(after).to_string(), "2026-09-28");
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OperationAck<T> {
    pub operation_id: String,
    pub accepted_at: String,
    pub status: String,
    pub state: T,
}

impl<T> OperationAck<T> {
    fn acknowledged(state: T) -> Self {
        Self {
            operation_id: format!("op_{}", Uuid::new_v4().simple()),
            accepted_at: Utc::now().to_rfc3339(),
            status: "ACKNOWLEDGED".into(),
            state,
        }
    }

    fn pending(state: T) -> Self {
        Self {
            operation_id: format!("op_{}", Uuid::new_v4().simple()),
            accepted_at: Utc::now().to_rfc3339(),
            status: "PENDING".into(),
            state,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentConfig {
    pub id: String,
    pub name: String,
    pub adapter_id: String,
    pub adapter_version: String,
    pub status: String,
    pub setup_plan_status: String,
    pub enabled: bool,
    pub accuracy: String,
    pub sources: Vec<String>,
    pub capabilities: Vec<String>,
    pub today_tokens: u64,
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub daily_usage: Vec<DayUsage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hourly_usage: Vec<HourUsage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_usage: Vec<crate::local_store::pipeline::ModelUsage>,
    pub total_costs: std::collections::BTreeMap<String, u64>,
    pub pricing: crate::pricing::CostCoverage,
    pub history_start: Option<String>,
    pub last_active: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CollectorDevice {
    pub id: String,
    pub installation_id: String,
    pub name: String,
    pub platform: String,
    pub os_version: String,
    pub collector_version: String,
    pub key_fingerprint: String,
    pub status: String,
    pub last_sync_at: String,
    pub pending_events: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConfigSnapshot {
    pub agent_toggles: HashMap<String, bool>,
    pub metric_toggles: HashMap<String, bool>,
    pub global_paused: bool,
    pub autostart_enabled: bool,
    pub is_public_leaderboard: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConfigBackup {
    pub id: String,
    pub created_at: String,
    pub version_tag: String,
    pub description: String,
    pub snapshot: ConfigSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OutboxEnvelope {
    pub id: String,
    pub event_id: String,
    pub adapter_id: String,
    pub adapter_version: String,
    pub agent_id: String,
    pub occurred_at: String,
    pub event_type: String,
    pub delivery_status: String,
    pub accuracy: String,
    pub payload_summary: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UploadBatchPreview {
    pub batch_id: String,
    pub installation_id: String,
    pub created_at: String,
    pub event_count: usize,
    pub events: Vec<serde_json::Value>,
    pub redaction_applied: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatus {
    pub status: String,
    pub global_paused: bool,
    pub pid: u32,
    pub uptime_secs: u64,
    pub collector_version: String,
    pub events_collected: u64,
    pub events_pending: usize,
    pub events_uploaded: u64,
    pub memory_rss_bytes: u64,
    pub cpu_usage_pct: f32,
    pub wal_spool_bytes: u64,
    pub active_adapters_count: usize,
    pub total_adapters_count: usize,
    pub autostart_enabled: bool,
    pub last_heartbeat_at: String,
    pub sync_status: String,
    pub last_sync_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CollectorMetrics {
    pub events_per_second: f32,
    pub total_bytes_spooled: u64,
    pub total_bytes_uploaded: u64,
    pub last_sync_timestamp: Option<String>,
    pub error_count: u32,
    pub active_agent_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AutostartStatus {
    Enabled,
    Disabled,
    RequiresApproval,
    Unavailable,
}

impl AutostartStatus {
    pub fn from_enabled(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }

    pub fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AutostartInfo {
    pub enabled: bool,
    #[serde(default = "default_autostart_status")]
    pub status: AutostartStatus,
    pub platform: String,
    pub method: String,
    pub target_path: String,
    pub details: String,
}

fn default_autostart_status() -> AutostartStatus {
    AutostartStatus::Disabled
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DataDeletionResponse {
    pub requested_at: String,
    pub purged_events: u64,
    pub status: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SyncRequestState {
    pub queued_events: usize,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedControl {
    global_paused: bool,
    agent_toggles: HashMap<String, bool>,
    metric_toggles: HashMap<String, bool>,
    is_public_leaderboard: bool,
    devices: Vec<CollectorDevice>,
    config_backups: Vec<ConfigBackup>,
    events_uploaded: u64,
    last_sync_time: Option<String>,
    /// When the Qoder token-exposure variable was auto-enabled (epoch ms).
    /// Drives the one-time panel notice; clearing it dismisses the notice.
    #[serde(default)]
    qoder_env_enabled_at: Option<i64>,
}

impl PersistedControl {
    fn initial(installation_id: &str, _autostart_enabled: bool) -> Self {
        let agent_toggles = agent_metadata()
            .into_iter()
            .map(|(id, _, _)| (id.to_string(), true))
            .collect();
        let metric_toggles = [
            "tokens",
            "sessions",
            "turns",
            "tools",
            "skills",
            "code",
            "cost",
            "subagents",
        ]
        .into_iter()
        .map(|metric| (metric.to_string(), true))
        .collect();
        let devices = vec![CollectorDevice {
            id: "current-device".into(),
            installation_id: installation_id.into(),
            name: "Current Collector".into(),
            platform: std::env::consts::OS.into(),
            os_version: std::env::consts::OS.into(),
            collector_version: COLLECTOR_VERSION.into(),
            key_fingerprint: "OS_KEYSTORE_MANAGED".into(),
            status: "ACTIVE".into(),
            last_sync_at: "NEVER".into(),
            pending_events: 0,
        }];
        Self {
            global_paused: false,
            agent_toggles,
            metric_toggles,
            is_public_leaderboard: false,
            devices,
            config_backups: Vec::new(),
            events_uploaded: 0,
            last_sync_time: None,
            qoder_env_enabled_at: None,
        }
    }

    fn snapshot(&self, autostart_enabled: bool) -> ConfigSnapshot {
        ConfigSnapshot {
            agent_toggles: self.agent_toggles.clone(),
            metric_toggles: self.metric_toggles.clone(),
            global_paused: self.global_paused,
            autostart_enabled,
            is_public_leaderboard: self.is_public_leaderboard,
        }
    }
}

pub(crate) struct EmptySecrets;
impl SecretResolver for EmptySecrets {
    fn resolve(&self, _secret_ref: &str) -> Result<Vec<u8>, String> {
        Err("secret_not_configured".into())
    }
}

#[derive(Default)]
pub(crate) struct MemoryBackupStore {
    values: HashMap<String, Vec<u8>>,
}

impl EncryptedBackupStore for MemoryBackupStore {
    type Handle = String;

    fn save_encrypted(
        &mut self,
        plan_id: &str,
        path: &Path,
        before_hash: &str,
        plaintext: &[u8],
    ) -> Result<Self::Handle, String> {
        let handle = format!("{plan_id}:{}:{before_hash}", path.display());
        self.values.insert(handle.clone(), plaintext.to_vec());
        Ok(handle)
    }

    fn restore_decrypted(&mut self, handle: &Self::Handle) -> Result<Vec<u8>, String> {
        self.values
            .get(handle)
            .cloned()
            .ok_or_else(|| "configuration rollback backup missing".into())
    }
}

#[derive(Clone)]
pub struct AppState {
    pub service: Arc<Mutex<ProductionService>>,
    pub detection: Arc<DetectionSnapshot>,
    pub sync_status: Arc<RwLock<String>>,
    control: Arc<RwLock<PersistedControl>>,
    control_dir: Arc<PathBuf>,
    start_time: Instant,
    autostart: Arc<dyn AutostartProvider>,
    shutting_down: Arc<StdMutex<bool>>,
    local_store: Arc<StdMutex<LocalStore>>,
    /// Event-pipeline v3 writer (P1/P7). Independent of legacy LocalStore aggregates.
    pipeline_writer: Arc<StdMutex<Option<Arc<PipelineWriter>>>>,
    /// Discovery + acquisition + metrics drain when workers are allowed.
    pipeline_runtime: Arc<StdMutex<Option<Arc<PipelineRuntime>>>>,
    storage_error: Arc<StdMutex<Option<String>>>,
    rebuilding: Arc<StdMutex<bool>>,
    logs_dir: Arc<PathBuf>,
    instance_lock: Arc<StdMutex<Option<InstanceLock>>>,
    yielded_to_primary: Arc<AtomicBool>,
}

impl AppState {
    pub async fn production() -> Result<Self, String> {
        let paths = AppPaths::production()?;
        paths.ensure()?;
        // NexBot has higher priority than standalone TokenDance Desktop.
        // If NexBot's collector sidecar is already active, run Desktop in passive
        // mode without stealing `collector.lock` or preempting NexBot.
        let nexbot_primary = collector_service::ownership::is_primary_active(&paths).await;
        let lock = if nexbot_primary {
            None
        } else {
            match InstanceLock::acquire(&paths) {
                Ok(lock) => Some(lock),
                Err(_) if collector_service::ownership::is_primary_active(&paths).await => None,
                Err(err) => return Err(err),
            }
        };
        let yielded_initially = lock.is_none();
        collector_service::platform::maybe_migrate_macos_home_dir(&paths)?;
        let key_provider: Arc<dyn KeyProvider> = if crate::local_test::enabled() {
            Arc::new(InjectedKeyProvider::new(crate::local_test::data_key(
                &paths.collector,
            )?))
        } else {
            collector_service::runtime::wal_key_provider(&paths.collector)?
        };
        let state = Self::build(
            paths.collector.clone(),
            paths.logs.clone(),
            key_provider,
            Arc::new(SystemAutostartManager::new("TokenDance")),
            false,
        )
        .await?;
        state
            .yielded_to_primary
            .store(yielded_initially, Ordering::Release);
        *state.instance_lock.lock().expect("instance lock") = lock;
        if !yielded_initially {
            let (yield_tx, mut yield_rx) = tokio::sync::watch::channel(false);
            let installation_id = load_or_create_installation_id(&paths.collector)?;
            match collector_service::ownership::start_control_server(
                &paths,
                collector_service::ownership::CollectorOwner::Tokendance,
                installation_id,
                yield_tx,
            )
            .await
            {
                Ok((record, control_handle)) => {
                    let yield_flag = Arc::clone(&state.yielded_to_primary);
                    let lock_slot = Arc::clone(&state.instance_lock);
                    let paths_clone = paths.clone();
                    tokio::spawn(async move {
                        if yield_rx.changed().await.is_ok() && *yield_rx.borrow() {
                            yield_flag.store(true, Ordering::Release);
                            *lock_slot.lock().expect("instance lock") = None;
                            collector_service::ownership::clear_owner_record_if_pid(
                                &paths_clone,
                                record.pid,
                            );
                            control_handle.abort();
                            collector_service::runtime::append_log(
                                &paths_clone.collector,
                                "tokendance desktop yielded collector ownership to NexBot primary",
                            );
                        }
                    });
                }
                Err(error) => {
                    eprintln!("collector ownership control server unavailable: {error}");
                }
            }
        } else {
            collector_service::runtime::append_log(
                &paths.collector,
                "tokendance desktop started in passive mode (NexBot primary active)",
            );
        }
        Ok(state)
    }

    /// Isolated test sources; never install hooks in the user home.
    #[cfg(any(test, debug_assertions))]
    pub(crate) async fn test(
        root: PathBuf,
        autostart: Arc<dyn AutostartProvider>,
    ) -> Result<Self, String> {
        Self::build(
            root.clone(),
            root,
            Arc::new(InjectedKeyProvider::new([0x61; 32])),
            autostart,
            true,
        )
        .await
    }

    async fn build(
        root: PathBuf,
        logs: PathBuf,
        key_provider: Arc<dyn KeyProvider>,
        autostart: Arc<dyn AutostartProvider>,
        fixture: bool,
    ) -> Result<Self, String> {
        fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let key = key_provider.data_key().map_err(|error| error.to_string())?;
        let wal =
            WalStore::open(root.join("spool"), key_provider).map_err(|error| error.to_string())?;
        let installation_id = load_or_create_installation_id(&root)?;
        // Open the local store before assembly: schema migrations (which can
        // request source rescans) run here, and the markers must be drained
        // after the drivers are built but before the first poll.
        let mut local_store = LocalStore::open(&root)?;
        let rescan_sources = local_store.pending_rescan_sources();
        let detection = if fixture {
            DetectionSnapshot::default()
        } else {
            detect_local()
        };
        let mut service = ProductionService::assemble(
            installation_id.clone(),
            &key,
            &detection,
            Arc::new(EmptySecrets),
            wal,
        )
        .await
        .map_err(|error| error.to_string())?;
        // Migrations that reset checkpoints must also rewind the assembled
        // drivers: the WAL still holds the old cursors and would otherwise
        // resume past the rows the rescan is meant to re-read.
        for source_id in &rescan_sources {
            service.driver_registry.reset_source(source_id);
        }
        local_store.clear_rescan_markers(&rescan_sources)?;
        if !fixture && !crate::local_test::enabled() {
            if let Some(home) = grok_user_home() {
                let _ = write_session_end_hook(&home, &key);
                let _ = start_listener(hook_auth_token(&key), service.grok_hooks.clone());
            }
        }
        // Qoder token exposure: auto-apply the adapter's setup plan once, on
        // real machines only (design doc §4.3 — notify, never ask).
        let mut qoder_env_applied = false;
        if !fixture && !crate::local_test::enabled() {
            let outcome = crate::qoder_setup::ensure_exposed(&mut service, &detection).await;
            qoder_env_applied = outcome == crate::qoder_setup::QoderEnvOutcome::Applied;
            if !matches!(
                outcome,
                crate::qoder_setup::QoderEnvOutcome::NotDetected
                    | crate::qoder_setup::QoderEnvOutcome::AlreadyEnabled
            ) {
                eprintln!("qoder env setup: {outcome:?}");
            }
        }
        let existing_control = load_control(&root)?;
        let first_launch = existing_control.is_none();
        let autostart_enabled = autostart.is_enabled()?;
        let mut control = existing_control
            .unwrap_or_else(|| PersistedControl::initial(&installation_id, autostart_enabled));
        if qoder_env_applied && control.qoder_env_enabled_at.is_none() {
            control.qoder_env_enabled_at = Some(Utc::now().timestamp_millis());
        }
        if first_launch {
            apply_default_autostart(autostart.as_ref());
        }
        let pipeline_writer = match PipelineStore::open(&root) {
            Ok(mut store) => {
                if !cfg!(test) {
                    store
                        .with_connection(|c| {
                            crate::local_store::pipeline::reconstruction::ensure(
                                c,
                                env!("CARGO_PKG_VERSION"),
                            )
                        })
                        .map_err(|e| e.to_string())?;
                }
                match store.workers_allowed() {
                    Ok(true) => Some(Arc::new(PipelineWriter::start(store))),
                    Ok(false) => {
                        eprintln!(
                            "event pipeline workers paused (flag off or init incomplete); store kept"
                        );
                        None
                    }
                    Err(error) => {
                        eprintln!("event pipeline worker gate error: {error}");
                        None
                    }
                }
            }
            Err(error) => {
                eprintln!("event pipeline store unavailable: {error}");
                None
            }
        };
        let pipeline_runtime = pipeline_writer.as_ref().map(|writer| {
            Arc::new(if fixture {
                PipelineRuntime::from_roots(
                    Arc::clone(writer),
                    crate::local_store::pipeline::runtime::adapter_roots_for_fixture(key.to_vec(), &root),
                )
            } else {
                PipelineRuntime::start(Arc::clone(writer), key.to_vec(), &detection)
            })
        });
        let state = Self {
            service: Arc::new(Mutex::new(service)),
            detection: Arc::new(detection),
            sync_status: Arc::new(RwLock::new("LOGIN_REQUIRED".into())),
            control: Arc::new(RwLock::new(control)),
            control_dir: Arc::new(root.clone()),
            start_time: Instant::now(),
            autostart,
            shutting_down: Arc::new(StdMutex::new(false)),
            local_store: Arc::new(StdMutex::new(local_store)),
            pipeline_writer: Arc::new(StdMutex::new(pipeline_writer)),
            pipeline_runtime: Arc::new(StdMutex::new(pipeline_runtime)),
            storage_error: Arc::new(StdMutex::new(None)),
            rebuilding: Arc::new(StdMutex::new(false)),
            logs_dir: Arc::new(logs),
            instance_lock: Arc::new(StdMutex::new(None)),
            yielded_to_primary: Arc::new(AtomicBool::new(false)),
        };
        state.apply_saved_agent_controls().await?;
        state.persist_control().await?;
        Ok(state)
    }

    pub fn control_dir_path(&self) -> PathBuf {
        (*self.control_dir).clone()
    }

    /// Epoch ms when Qoder token exposure was auto-enabled, if the one-time
    /// panel notice is still pending.
    pub async fn qoder_env_notice(&self) -> Option<i64> {
        self.control.read().await.qoder_env_enabled_at
    }

    /// Dismiss the Qoder env notice (the variable itself stays enabled).
    pub async fn dismiss_qoder_env_notice(&self) -> Result<(), String> {
        {
            let mut control = self.control.write().await;
            control.qoder_env_enabled_at = None;
        }
        self.persist_control().await
    }

    pub fn log_dir_path(&self) -> PathBuf {
        (*self.logs_dir).clone()
    }

    pub fn onboarding_complete_path(&self) -> PathBuf {
        self.control_dir.join(".onboarding-complete")
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutting_down.lock().expect("shutdown lock")
    }

    pub fn is_yielded_to_primary(&self) -> bool {
        self.yielded_to_primary.load(Ordering::Acquire)
    }

    pub async fn retry_runtime_init(&self) -> Result<(), String> {
        if crate::local_test::enabled() {
            crate::local_test::data_key(&self.control_dir)?;
        } else {
            wal_spool::OsKeyProvider::wal_key(false)
                .data_key()
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub(crate) fn lock_store(&self) -> std::sync::MutexGuard<'_, LocalStore> {
        self.local_store.lock().expect("local store poisoned")
    }

    pub fn pipeline_writer(&self) -> Option<Arc<PipelineWriter>> {
        self.pipeline_writer
            .lock()
            .expect("pipeline writer poisoned")
            .clone()
    }

    pub fn pipeline_runtime(&self) -> Option<Arc<PipelineRuntime>> {
        self.pipeline_runtime
            .lock()
            .expect("pipeline runtime poisoned")
            .clone()
    }

    pub fn set_storage_error(&self, error: &str) {
        *self.storage_error.lock().expect("storage error poisoned") = Some(error.to_string());
    }

    pub fn clear_storage_error(&self) {
        *self.storage_error.lock().expect("storage error poisoned") = None;
    }

    pub fn set_rebuilding(&self, rebuilding: bool) {
        *self.rebuilding.lock().expect("rebuild flag poisoned") = rebuilding;
    }

    pub fn pending_sync_count(&self) -> usize {
        if let Some(writer) = self.pipeline_writer() {
            return writer.pending_upload_count().unwrap_or(0).max(0) as usize;
        }
        self.lock_store().aggregate_pending_count()
    }

    pub async fn activate_sync_account(&self, account_id: &str) -> Result<String, String> {
        let installation = self
            .service
            .lock()
            .await
            .collector
            .installation_id()
            .to_string();
        self.lock_store()
            .activate_account(account_id, &installation)
    }

    pub fn deactivate_sync_account(&self) -> Result<(), String> {
        self.lock_store().deactivate_account()
    }

    pub fn lease_sync_batch(&self, lease_id: &str, limit: usize) -> Result<LeasedBatch, String> {
        self.lock_store().lease_batch(lease_id, limit)
    }

    pub fn ack_sync_batch(
        &self,
        target_id: &str,
        lease_id: &str,
        event_ids: &[String],
    ) -> Result<usize, String> {
        self.lock_store().ack_leased(target_id, lease_id, event_ids)
    }

    pub fn isolate_sync_events(
        &self,
        target_id: &str,
        event_ids: &[String],
        error: &str,
    ) -> Result<(), String> {
        self.lock_store()
            .isolate_events(target_id, event_ids, error)
    }

    pub fn retry_sync_events(
        &self,
        target_id: &str,
        lease_id: &str,
        event_ids: &[String],
        error: &str,
        delay_secs: i64,
    ) -> Result<(), String> {
        self.lock_store()
            .retry_events(target_id, lease_id, event_ids, error, delay_secs)
    }

    pub fn release_sync_lease(&self, target_id: &str, lease_id: &str) -> Result<(), String> {
        self.lock_store().release_lease(target_id, lease_id)
    }

    pub fn sync_enabled(&self) -> bool {
        self.lock_store().sync_enabled()
    }

    pub async fn backfill_local_prices(&self) {
        let mut store = self.local_store.lock().expect("local store poisoned");
        if let Err(error) = store.reprice() {
            collector_service::runtime::append_log(
                &self.control_dir_path(),
                &format!("pricing reprice failed: {error}"),
            );
        }
    }
    pub async fn refresh_local_prices(&self) {
        if self
            .local_store
            .lock()
            .expect("local store poisoned")
            .catalog()
            .fresh()
        {
            return;
        }
        match crate::pricing::Catalog::fetch().await {
            Ok(catalog) => {
                let mut store = self.local_store.lock().expect("local store poisoned");
                let status = if store.apply_prices(catalog).is_ok() {
                    "OpenRouter pricing updated"
                } else {
                    "OpenRouter pricing save failed"
                };
                collector_service::runtime::append_log(&self.control_dir_path(), status);
            }
            Err(code) => collector_service::runtime::append_log(
                &self.control_dir_path(),
                &format!("OpenRouter prices unavailable; keeping cache: {code}"),
            ),
        }
    }
    /// Server-published model folding rules land in the shared control
    /// directory, where the pipeline store picks them up on its next alias
    /// read — a rules update folds without a release.
    pub async fn refresh_model_aliases(&self) {
        let path = self
            .control_dir_path()
            .join(collector_service::model_aliases::CACHE_FILE_NAME);
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(config) = serde_json::from_slice::<collector_service::model_aliases::AliasConfig>(&bytes) {
                if config.fresh() {
                    return;
                }
            }
        }
        match collector_service::model_aliases::AliasConfig::fetch().await {
            Ok(config) => {
                let status = match serde_json::to_vec(&config)
                    .map_err(|e| e.to_string())
                    .and_then(|bytes| std::fs::write(&path, bytes).map_err(|e| e.to_string()))
                {
                    Ok(()) => "model alias rules updated",
                    Err(_) => "model alias rules save failed",
                };
                collector_service::runtime::append_log(&self.control_dir_path(), status);
            }
            Err(code) => collector_service::runtime::append_log(
                &self.control_dir_path(),
                &format!("model alias rules unavailable; keeping cache: {code}"),
            ),
        }
    }
    pub fn commit_local(
        &self,
        events: &[EventEnvelope],
        checkpoints: &[wal_spool::SourceCheckpoint],
    ) -> Result<bool, String> {
        self.local_store
            .lock()
            .expect("local store poisoned")
            .commit_batch(events, checkpoints)
    }
    pub fn record_usage(&self, events: &[EventEnvelope]) -> bool {
        match self.commit_local(events, &[]) {
            Ok(changed) => changed,
            Err(error) => {
                collector_service::runtime::append_log(
                    &self.control_dir_path(),
                    &format!("存储异常: {error}"),
                );
                false
            }
        }
    }

    async fn apply_saved_agent_controls(&self) -> Result<(), String> {
        let toggles = self.control.read().await.agent_toggles.clone();
        let mut service = self.service.lock().await;
        for (id, _, adapter_id) in agent_metadata() {
            let enabled = toggles.get(id).copied().unwrap_or(true);
            if id != ANTIGRAVITY_ID {
                if enabled {
                    service.collector.enable(adapter_id)
                } else {
                    service.collector.disable(adapter_id)
                }
                .map_err(|error| error.to_string())?;
            }
            if let Some(runtime) = self.pipeline_runtime() {
                runtime.set_harness_enabled(id, enabled);
            }
        }
        Ok(())
    }

    /// Lightweight worker gate; does not query legacy stores or take the service lock.
    pub async fn collection_paused(&self) -> bool {
        self.control.read().await.global_paused
    }

    pub async fn get_daemon_status(&self) -> DaemonStatus {
        let control = self.control.read().await;
        let sync_status = self.sync_status.read().await.clone();
        let service = self.service.lock().await;
        let runtimes = service.collector.runtimes();
        let active = runtimes
            .iter()
            .filter(|runtime| runtime.enabled && runtime.detected)
            .count();
        let wal_spool_bytes = service.wal.spool_bytes();
        let total_adapters_count = runtimes.len();
        drop(service);
        let pipeline_enabled = event_pipeline_v2_client_enabled();
        let antigravity_active = pipeline_enabled
            && control.agent_toggles.get(ANTIGRAVITY_ID).copied().unwrap_or(true)
            && self.pipeline_runtime().and_then(|r| r.collection_status(ANTIGRAVITY_ID))
                == Some("ACTIVE");
        let store = self.lock_store();
        let pending = store.aggregate_pending_count();
        let collected = store.event_count();
        let rebuilding =
            *self.rebuilding.lock().expect("rebuild flag poisoned") || store.rebuild_in_progress();
        drop(store);
        let storage_error = self
            .storage_error
            .lock()
            .expect("storage error poisoned")
            .is_some();
        let collection_status = if control.global_paused {
            "PAUSED"
        } else if storage_error {
            "STORAGE_ERROR"
        } else if rebuilding {
            "REBUILDING"
        } else {
            "RUNNING"
        };
        DaemonStatus {
            status: collection_status.into(),
            global_paused: control.global_paused,
            pid: std::process::id(),
            uptime_secs: self.start_time.elapsed().as_secs(),
            collector_version: COLLECTOR_VERSION.into(),
            events_collected: collected,
            events_pending: pending,
            events_uploaded: control.events_uploaded,
            memory_rss_bytes: 0,
            cpu_usage_pct: 0.0,
            wal_spool_bytes,
            active_adapters_count: active + usize::from(antigravity_active),
            total_adapters_count: total_adapters_count + usize::from(pipeline_enabled),
            autostart_enabled: self.autostart.is_enabled().unwrap_or(false),
            last_heartbeat_at: Utc::now().to_rfc3339(),
            sync_status,
            last_sync_at: control.last_sync_time.clone(),
            init_error: None,
        }
    }

    pub async fn is_global_paused(&self) -> bool {
        self.control.read().await.global_paused
    }

    pub async fn set_global_pause(
        &self,
        paused: bool,
    ) -> Result<OperationAck<DaemonStatus>, String> {
        self.control.write().await.global_paused = paused;
        self.persist_control().await?;
        Ok(OperationAck::acknowledged(self.get_daemon_status().await))
    }

    pub async fn toggle_global_pause(&self) -> Result<OperationAck<DaemonStatus>, String> {
        let paused = !self.control.read().await.global_paused;
        self.set_global_pause(paused).await
    }

    pub async fn get_agents(&self) -> Vec<AgentConfig> {
        let control = self.control.read().await;
        let service = self.service.lock().await;
        let pipeline_enabled = event_pipeline_v2_client_enabled();
        let pipeline = self.pipeline_writer();
        let today = beijing_today();
        let legacy = if pipeline_enabled {
            None
        } else {
            Some(self.lock_store())
        };
        let hourly = legacy
            .as_ref()
            .map(|store| store.today_hourly(today))
            .unwrap_or_default();
        agent_metadata()
            .into_iter()
            .filter_map(|(id, name, adapter_id)| {
                let runtime = service.collector.runtime(adapter_id);
                if runtime.is_none() && (id != ANTIGRAVITY_ID || !pipeline_enabled) {
                    return None;
                }
                let enabled = control
                    .agent_toggles
                    .get(id)
                    .copied()
                    .unwrap_or_else(|| runtime.is_none_or(|runtime| runtime.enabled));
                let pipeline_status = if pipeline_enabled
                    && (runtime.is_none() || (enabled && !control.global_paused))
                {
                    self.pipeline_runtime().and_then(|r| r.collection_status(id))
                } else {
                    None
                };
                let detected = runtime.map_or_else(
                    || matches!(pipeline_status, Some("ACTIVE" | "DETECTED")),
                    |runtime| runtime.detected,
                );
                let (usage, hourly_usage, model_usage) = if pipeline_enabled {
                    pipeline
                        .as_ref()
                        .and_then(|writer| pipeline_agent_usage(writer, id, today))
                        .map(|pipe| (Some(pipe.usage), pipe.hourly_usage, pipe.model_usage))
                        .unwrap_or_default()
                } else {
                    (
                        legacy
                            .as_ref()
                            .and_then(|store| store.agent_usage(id, today)),
                        hourly.get(id).cloned().unwrap_or_default(),
                        Vec::new(),
                    )
                };
                let (accuracy, today_tokens, total_tokens, daily_usage) = match &usage {
                    Some(usage) => (
                        usage.accuracy.clone(),
                        usage.today_tokens,
                        usage.total_tokens,
                        usage.daily_usage.clone(),
                    ),
                    None => ("unknown".to_string(), 0, 0, Vec::new()),
                };
                Some(AgentConfig {
                    id: id.into(),
                    name: name.into(),
                    adapter_id: adapter_id.into(),
                    adapter_version: runtime.map(|r| r.adapter_version.clone()).unwrap_or_default(),
                    status: runtime_status(runtime, pipeline_status, control.global_paused, enabled),
                    setup_plan_status: runtime
                        .and_then(|r| r.setup_plan_status)
                        .map(|status| format!("{status:?}").to_uppercase())
                        .unwrap_or_else(|| "UNCONFIGURED".into()),
                    enabled,
                    accuracy,
                    sources: runtime.map_or_else(
                        || if detected { vec![ANTIGRAVITY_STREAM_KEY.into()] } else { Vec::new() },
                        |r| r.sources.iter().map(|source| source.id().to_string()).collect(),
                    ),
                    capabilities: Vec::new(),
                    today_tokens,
                    total_tokens,
                    daily_usage,
                    hourly_usage,
                    model_usage,
                    total_costs: usage
                        .as_ref()
                        .map(|item| item.total_costs.clone())
                        .unwrap_or_default(),
                    pricing: usage
                        .as_ref()
                        .map(|u| u.pricing.clone())
                        .unwrap_or_default(),
                    history_start: usage.as_ref().map(|item| item.history_start.clone()),
                    last_active: if detected {
                        "DETECTED"
                    } else {
                        "UNDETECTED"
                    }
                    .into(),
                    version: runtime
                        .and_then(|r| r.agent_version.clone())
                        .unwrap_or_else(|| "unknown".into()),
                })
            })
            .collect()
    }

    pub fn get_usage_summary(&self, local_date: chrono::NaiveDate) -> crate::orb::UsageSummary {
        if event_pipeline_v2_client_enabled() {
            let writer = self.pipeline_writer();
            return pipeline_orb_usage_summary(writer.as_deref(), local_date);
        }
        let ledger = self.lock_store();
        let ids = agent_metadata().map(|(id, _, _)| id);
        crate::orb::from_ledger(
            &*ledger,
            local_date,
            &ids,
            chrono::Utc::now().timestamp_millis(),
        )
    }

    pub fn orb_today_sources(&self) -> Vec<crate::orb::TodaySourceTotal> {
        if event_pipeline_v2_client_enabled() {
            let writer = self.pipeline_writer();
            let today = beijing_today();
            return pipeline_orb_today_sources(writer.as_deref(), today);
        }
        let ledger = self.lock_store();
        crate::orb::today_source_totals(
            &*ledger,
            beijing_today(),
            crate::orb::CATALOG_AGENTS,
        )
    }

    pub async fn set_agent_status(
        &self,
        agent_id: &str,
        enabled: bool,
    ) -> Result<OperationAck<AgentConfig>, String> {
        let (_, _, adapter_id) = agent_metadata()
            .into_iter()
            .find(|(id, _, _)| *id == agent_id)
            .ok_or_else(|| format!("Agent '{agent_id}' not found"))?;
        if agent_id != ANTIGRAVITY_ID {
            let mut service = self.service.lock().await;
            if enabled {
                service.collector.enable(adapter_id)
            } else {
                service.collector.disable(adapter_id)
            }
            .map_err(|error| error.to_string())?;
        }
        if let Some(runtime) = self.pipeline_runtime() {
            runtime.set_harness_enabled(agent_id, enabled);
        }
        self.control
            .write()
            .await
            .agent_toggles
            .insert(agent_id.into(), enabled);
        self.persist_control().await?;
        let agent = self
            .get_agents()
            .await
            .into_iter()
            .find(|agent| agent.id == agent_id)
            .ok_or_else(|| "agent state readback failed".to_string())?;
        Ok(OperationAck::acknowledged(agent))
    }

    pub async fn toggle_agent(&self, agent_id: &str) -> Result<OperationAck<AgentConfig>, String> {
        let enabled = self
            .control
            .read()
            .await
            .agent_toggles
            .get(agent_id)
            .copied()
            .ok_or_else(|| format!("Agent '{agent_id}' not found"))?;
        self.set_agent_status(agent_id, !enabled).await
    }

    pub async fn preview_upload_batch(&self) -> OperationAck<UploadBatchPreview> {
        let installation_id = self
            .service
            .lock()
            .await
            .collector
            .installation_id()
            .to_string();
        let events = self
            .lock_store()
            .peek_pending_events(100)
            .into_iter()
            .filter_map(|event| serde_json::to_value(event).ok())
            .collect::<Vec<_>>();
        OperationAck::acknowledged(UploadBatchPreview {
            batch_id: format!("preview_{}", Uuid::new_v4().simple()),
            installation_id,
            created_at: Utc::now().to_rfc3339(),
            event_count: events.len(),
            events,
            redaction_applied: true,
        })
    }

    pub async fn get_outbox(&self) -> Vec<OutboxEnvelope> {
        self.lock_store()
            .pending_outbox(100)
            .into_iter()
            .filter_map(|(event, status)| {
                let value = serde_json::to_value(&event).ok()?;
                let event_id = value.get("eventId")?.as_str()?.to_string();
                let payload = value.get("payload").cloned().unwrap_or_default();
                let event_type = payload
                    .get("type")
                    .and_then(|item| item.as_str())
                    .unwrap_or("event")
                    .to_string();
                Some(OutboxEnvelope {
                    id: event_id.clone(),
                    event_id,
                    adapter_id: event.adapter_id,
                    adapter_version: event.adapter_version,
                    agent_id: event.agent_id,
                    occurred_at: event.occurred_at,
                    event_type,
                    delivery_status: status.to_uppercase(),
                    accuracy: format!("{:?}", event.accuracy).to_lowercase(),
                    payload_summary: "privacy-filtered event".into(),
                    payload,
                })
            })
            .collect()
    }

    pub async fn trigger_sync_now(&self) -> Result<OperationAck<SyncRequestState>, String> {
        Err("Manual sync was replaced by automatic sync after sign-in.".into())
    }

    pub async fn acknowledge_auto_sync(&self, ack: AckPayload) -> Result<(), String> {
        let count = ack.acked_event_ids.len() as u64;
        let server_time = ack.server_acked_at.clone();
        {
            let mut control = self.control.write().await;
            control.events_uploaded = control.events_uploaded.saturating_add(count);
            control.last_sync_time = Some(server_time);
        }
        self.persist_control().await
    }

    pub async fn create_config_backup(
        &self,
        description: Option<String>,
    ) -> Result<ConfigBackup, String> {
        let autostart = self.autostart.is_enabled()?;
        let mut control = self.control.write().await;
        let backup = ConfigBackup {
            id: format!("backup_{}", Uuid::new_v4().simple()),
            created_at: Utc::now().to_rfc3339(),
            version_tag: format!("v{}", control.config_backups.len() + 1),
            description: description.unwrap_or_else(|| "Collector control snapshot".into()),
            snapshot: control.snapshot(autostart),
        };
        control.config_backups.insert(0, backup.clone());
        drop(control);
        self.persist_control().await?;
        Ok(backup)
    }

    pub async fn restore_config_backup(
        &self,
        backup_id: &str,
    ) -> Result<OperationAck<ConfigSnapshot>, String> {
        let snapshot = self
            .control
            .read()
            .await
            .config_backups
            .iter()
            .find(|backup| backup.id == backup_id)
            .map(|backup| backup.snapshot.clone())
            .ok_or_else(|| format!("Backup snapshot '{backup_id}' not found"))?;
        if snapshot.autostart_enabled {
            self.autostart.enable()?;
        } else {
            self.autostart.disable()?;
        }
        {
            let mut control = self.control.write().await;
            control.global_paused = snapshot.global_paused;
            control.agent_toggles = snapshot.agent_toggles.clone();
            control.metric_toggles = snapshot.metric_toggles.clone();
            control.is_public_leaderboard = snapshot.is_public_leaderboard;
        }
        self.apply_saved_agent_controls().await?;
        self.persist_control().await?;
        let readback = self
            .control
            .read()
            .await
            .snapshot(self.autostart.is_enabled()?);
        Ok(OperationAck::acknowledged(readback))
    }

    pub async fn list_config_backups(&self) -> Vec<ConfigBackup> {
        self.control.read().await.config_backups.clone()
    }

    pub async fn list_devices(&self) -> Vec<CollectorDevice> {
        let pending = self.pending_sync_count() as u32;
        let mut devices = self.control.read().await.devices.clone();
        if let Some(current) = devices.first_mut() {
            current.pending_events = pending;
        }
        devices
    }

    pub async fn revoke_device(
        &self,
        device_id: &str,
    ) -> Result<OperationAck<CollectorDevice>, String> {
        let device = {
            let mut control = self.control.write().await;
            let device = control
                .devices
                .iter_mut()
                .find(|device| device.id == device_id)
                .ok_or_else(|| format!("Device '{device_id}' not found"))?;
            device.status = "REVOCATION_PENDING".into();
            device.clone()
        };
        self.persist_control().await?;
        Ok(OperationAck::pending(device))
    }

    pub async fn request_data_deletion(
        &self,
    ) -> Result<OperationAck<DataDeletionResponse>, String> {
        let state = DataDeletionResponse {
            requested_at: Utc::now().to_rfc3339(),
            purged_events: 0,
            status: "DELETION_PENDING".into(),
            message:
                "Remote deletion confirmation is pending; local WAL remains intact until confirmed."
                    .into(),
        };
        Ok(OperationAck::pending(state))
    }

    pub async fn purge_local_queue(&self) -> Result<OperationAck<u64>, String> {
        let count = self.ack_all_local("local-purge").await?;
        Ok(OperationAck::acknowledged(count))
    }

    async fn ack_all_local(&self, reason: &str) -> Result<u64, String> {
        let mut service = self.service.lock().await;
        let ids = service
            .wal
            .unacked_events()
            .into_iter()
            .map(|event| event.event_id.to_string())
            .collect::<Vec<_>>();
        if !ids.is_empty() {
            service
                .wal
                .append_ack(AckPayload {
                    batch_id: format!("{reason}_{}", Uuid::new_v4().simple()),
                    acked_event_ids: ids.clone(),
                    server_acked_at: Utc::now().to_rfc3339(),
                })
                .map_err(|error| error.to_string())?;
            service.wal.compact().map_err(|error| error.to_string())?;
        }
        Ok(ids.len() as u64)
    }

    pub async fn get_collector_metrics(&self) -> CollectorMetrics {
        let control = self.control.read().await;
        let service = self.service.lock().await;
        CollectorMetrics {
            events_per_second: 0.0,
            total_bytes_spooled: service.wal.spool_bytes(),
            total_bytes_uploaded: 0,
            last_sync_timestamp: control.last_sync_time.clone(),
            error_count: service.wal.isolated_segments().len() as u32,
            active_agent_ids: service
                .collector
                .runtimes()
                .into_iter()
                .filter(|runtime| runtime.enabled && runtime.detected)
                .map(|runtime| runtime.adapter_id.clone())
                .collect(),
        }
    }

    pub fn get_autostart_status(&self) -> Result<AutostartInfo, String> {
        self.autostart.get_info()
    }

    pub fn set_autostart(&self, enabled: bool) -> Result<AutostartInfo, String> {
        if enabled {
            self.autostart.enable()
        } else {
            self.autostart.disable()
        }
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        {
            let mut shutting_down = self
                .shutting_down
                .lock()
                .map_err(|_| "shutdown lock poisoned")?;
            if *shutting_down {
                return Ok(());
            }
            *shutting_down = true;
        }
        self.persist_control().await?;
        let mut service = self.service.lock().await;
        service.wal.snapshot().map_err(|error| error.to_string())?;
        service.wal.compact().map_err(|error| error.to_string())?;
        Ok(())
    }

    async fn persist_control(&self) -> Result<(), String> {
        let control = self.control.read().await.clone();
        let patch = serde_json::to_value(control).map_err(|error| error.to_string())?;
        let plan = SetupPlan {
            plan_id: format!("desktop-control-{}", Uuid::new_v4().simple()),
            adapter_id: "desktop-control".into(),
            summary: "Persist desktop collector control state".into(),
            mutations: vec![ConfigMutation::JsonMergePatch {
                path_template: "${ControlRoot}/control.json".into(),
                patch,
            }],
            required_permissions: Vec::new(),
            verify: Vec::new(),
            rollback: Vec::new(),
        };
        let mut roots = HashMap::new();
        roots.insert("ControlRoot".into(), self.control_dir.as_ref().clone());
        let mut executor = SetupPlanExecutor::new(
            roots,
            MemoryBackupStore::default(),
            SemanticVerifier::default(),
        );
        executor.approve(&plan).map_err(|error| error.to_string())?;
        executor.apply(&plan).map_err(|error| error.to_string())?;
        Ok(())
    }
}

struct PipelineAgentUsageView {
    usage: AgentUsageSnapshot,
    hourly_usage: Vec<HourUsage>,
    model_usage: Vec<crate::local_store::pipeline::ModelUsage>,
}

fn beijing_bounds_for_date(date: chrono::NaiveDate) -> (i64, i64) {
    use chrono::{FixedOffset, TimeZone};
    let tz = FixedOffset::east_opt(8 * 3600).expect("UTC+8");
    let start = tz
        .from_local_datetime(&date.and_hms_opt(0, 0, 0).expect("midnight"))
        .single()
        .expect("beijing local")
        .timestamp_millis();
    (start, start + 86_400_000)
}

fn pipeline_agent_usage(
    writer: &PipelineWriter,
    harness_id: &str,
    today: chrono::NaiveDate,
) -> Option<PipelineAgentUsageView> {
    let (today_start, range_end) = beijing_bounds_for_date(today);
    let history = writer
        .query_harness_usage_history(harness_id, today_start, range_end)
        .ok()?;
    if history.days.is_empty() && history.hours.is_empty() {
        return None;
    }
    let mut by_day = HashMap::new();
    let mut total_tokens = 0u64;
    let mut total_costs = std::collections::BTreeMap::<String, u64>::new();
    let mut pricing = crate::pricing::CostCoverage::default();
    let mut known = false;
    let mut has_derived = false;
    let history_start = history
        .days
        .first()
        .and_then(|day| chrono::DateTime::from_timestamp_millis(day.bucket_start))
        .map(|t| {
            t.with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_default();
    for day in history.days {
        let tokens = day.exact_tokens.saturating_add(day.derived_tokens).max(0) as u64;
        known |= day.token_known_count > 0;
        has_derived |= day.derived_tokens > 0;
        total_tokens = total_tokens.saturating_add(tokens);
        let mut costs = std::collections::BTreeMap::new();
        let mut coverage = crate::pricing::CostCoverage {
            detailed_tokens: tokens,
            ..Default::default()
        };
        for cost in day.costs {
            if cost.reported_request_count > 0
                || cost.reported_cost_units > 0
                || (cost.cost_known_count > 0 && cost.calculated_request_count == 0)
            {
                costs.insert(
                    cost.currency.clone(),
                    cost.reported_cost_units.max(0) as u64,
                );
            }
            if cost.calculated_request_count > 0 || cost.calculated_cost_units > 0 {
                coverage.estimated_costs.insert(
                    cost.currency.clone(),
                    cost.calculated_cost_units.max(0) as u64,
                );
                if cost.currency == "USD" {
                    coverage.estimated_usd = cost.calculated_cost_units.max(0) as u64;
                }
            }
            coverage.estimated_requests += cost.calculated_request_count.max(0) as u64;
            coverage.unpriced_requests += cost.unpriced_request_count.max(0) as u64;
        }
        for (currency, amount) in &costs {
            let total = total_costs.entry(currency.clone()).or_default();
            *total = total.saturating_add(*amount);
        }
        pricing.add(&coverage);
        by_day.insert(day.bucket_start, (tokens, costs, coverage));
    }
    let daily_usage: Vec<DayUsage> = (0..DISPLAY_DAYS)
        .rev()
        .map(|offset| {
            let date = today - chrono::Duration::days(offset);
            let (tokens, costs, pricing) = by_day
                .remove(&beijing_bounds_for_date(date).0)
                .unwrap_or_default();
            DayUsage {
                date: date.format("%Y-%m-%d").to_string(),
                tokens,
                costs,
                pricing,
            }
        })
        .collect();
    let today_tokens = daily_usage.last().map_or(0, |day| day.tokens);
    let hourly_usage = history
        .hours
        .into_iter()
        .filter_map(|(bucket, tokens)| {
            let hour = (bucket - today_start) / 3_600_000;
            (0..24).contains(&hour).then_some(HourUsage {
                hour: hour as u8,
                tokens: tokens.max(0) as u64,
            })
        })
        .collect();
    Some(PipelineAgentUsageView {
        usage: AgentUsageSnapshot {
            today_tokens,
            total_tokens,
            daily_usage,
            total_costs,
            pricing,
            history_start,
            accuracy: if !known {
                "unknown"
            } else if has_derived {
                "derived"
            } else {
                "exact"
            }
            .into(),
        },
        hourly_usage,
        model_usage: history.models,
    })
}

fn pipeline_orb_usage_summary(
    writer: Option<&PipelineWriter>,
    local_date: chrono::NaiveDate,
) -> crate::orb::UsageSummary {
    let ids: Vec<&str> = agent_metadata().map(|(id, _, _)| id).to_vec();
    let mut totals = Vec::new();
    for id in &ids {
        if let Some(tokens) = writer.and_then(|w| pipeline_today_token_value(w, id, local_date)) {
            totals.push(tokens);
        }
    }
    crate::orb::UsageSummary {
        local_date: local_date.format("%Y-%m-%d").to_string(),
        state: if totals.is_empty() {
            crate::orb::UsageState::Unknown
        } else {
            crate::orb::UsageState::Known
        },
        today_tokens: (!totals.is_empty()).then(|| {
            totals
                .iter()
                .map(|v| u128::from(*v))
                .sum::<u128>()
                .to_string()
        }),
        known_source_count: totals.len() as u32,
        has_unmeasured_sources: totals.len() < ids.len(),
        captured_at_ms: chrono::Utc::now().timestamp_millis(),
        last_recorded_change_at_ms: None,
    }
}

fn pipeline_orb_today_sources(
    writer: Option<&PipelineWriter>,
    local_date: chrono::NaiveDate,
) -> Vec<crate::orb::TodaySourceTotal> {
    crate::orb::CATALOG_AGENTS
        .iter()
        .map(|(id, name)| crate::orb::TodaySourceTotal {
            agent_id: (*id).to_string(),
            agent_name: (*name).to_string(),
            today_tokens: writer
                .and_then(|w| pipeline_today_token_value(w, id, local_date))
                .map(|tokens| u128::from(tokens).to_string()),
        })
        .collect()
}

fn pipeline_today_token_value(
    writer: &PipelineWriter,
    harness_id: &str,
    local_date: chrono::NaiveDate,
) -> Option<u64> {
    let (start, end) = beijing_bounds_for_date(local_date);
    let summary = writer
        .query_usage_summary(Grain::Day, start, end, Some(harness_id))
        .ok()?;
    summary.total_tokens.value.map(|v| v.max(0) as u64)
}

pub(crate) fn app_data_root() -> PathBuf {
    // The explicit local-test identity takes precedence over older partial
    // test overrides, so no helper can accidentally reuse production state.
    if !crate::local_test::enabled() {
        if let Some(path) = std::env::var_os("TOKENDANCE_DATA_DIR").filter(|p| !p.is_empty()) {
            return PathBuf::from(path);
        }
    }
    AppPaths::production()
        .map(|paths| paths.collector)
        .unwrap_or_else(|_| PathBuf::from("."))
}

pub(crate) fn crash_log_path() -> PathBuf {
    AppPaths::production()
        .map(|paths| paths.crash_log_file())
        .unwrap_or_else(|_| app_data_root().join("crash.log"))
}

fn load_or_create_installation_id(root: &Path) -> Result<String, String> {
    let path = root.join("installation-id");
    if path.exists() {
        return fs::read_to_string(path)
            .map(|value| value.trim().to_string())
            .map_err(|error| error.to_string());
    }
    let id = format!("ins_{}", ulid::Ulid::new());
    collector_service::platform::write_private_file(&path, &id)?;
    Ok(id)
}

fn apply_default_autostart(autostart: &dyn AutostartProvider) {
    if crate::local_test::enabled() {
        return;
    }
    if let Err(error) = autostart.enable() {
        eprintln!("first-launch autostart enable failed: {error}");
    }
}

fn load_control(root: &Path) -> Result<Option<PersistedControl>, String> {
    let path = root.join("control.json");
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(path).map_err(|error| error.to_string())?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| error.to_string())
}

fn agent_metadata() -> [(&'static str, &'static str, &'static str); 13] {
    [
        ("codex", "Codex", "dev.tokenshow.adapter.codex"),
        ("claude-code", "Claude", "dev.tokenshow.adapter.claude"),
        (
            "grok-build",
            "Grok Build",
            "dev.tokenshow.adapter.grok-build",
        ),
        ("cursor", "Cursor", "dev.tokenshow.adapter.cursor"),
        ("zcode", "ZCode", "dev.tokenshow.adapter.zcode"),
        ("pi", "Pi", "dev.tokenshow.adapter.pi"),
        (
            "deepseek-harness",
            "DeepSeek Harness",
            "dev.tokenshow.adapter.deepseek-harness",
        ),
        ("opencode", "OpenCode", "dev.tokenshow.adapter.opencode"),
        ("workbuddy", "WorkBuddy", "dev.tokenshow.adapter.workbuddy"),
        (
            "doubao-work",
            "Doubao Work",
            "dev.tokenshow.adapter.doubao-work",
        ),
        ("droid", "Droid", "dev.tokenshow.adapter.droid"),
        ("qoder", "Qoder", crate::qoder_setup::QODER_ADAPTER_ID),
        (ANTIGRAVITY_ID, "Antigravity", "dev.tokenshow.adapter.antigravity"),
    ]
}

fn runtime_status(
    runtime: Option<&collector_core::AdapterRuntime>,
    pipeline_status: Option<&str>,
    paused: bool,
    enabled: bool,
) -> String {
    if !enabled {
        "DISABLED".into()
    } else if paused {
        "PAUSED".into()
    } else {
        pipeline_status.map(str::to_owned).unwrap_or_else(|| {
            runtime
                .map(|r| format!("{:?}", r.status).to_uppercase())
                .unwrap_or_else(|| "UNDETECTED".into())
        })
    }
}
