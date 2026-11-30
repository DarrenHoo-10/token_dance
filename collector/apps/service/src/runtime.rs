use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uploader::{
    DeviceSigner, HttpTelemetryV2, InMemoryDeviceSigner, RegistrationClient, TelemetryV2Transport,
    V2UploadAuth,
};
use wal_spool::{KeyError, KeyProvider, OsKeyProvider, WalStore};

use acquisition::DriverBatch;
use adapter_grok_build::{hook_auth_token, write_session_end_hook, HOOK_SOURCE_ID};

use crate::detect::{
    default_jsonl_limit, detect_local, detected_adapter_ids, grok_history_limit,
    list_grok_history_files, list_jsonl_files,
};
use crate::grok_hook::{grok_sessions_root, grok_user_home, start_listener, take_hook_frames};
use crate::local_store::pipeline::{PipelineRuntime, PipelineStore, PipelineWriter};
use crate::ownership::{self, CollectorOwner, YIELD_EXIT_CODE};
use crate::platform::{self, AppPaths, InstanceLock};
use crate::quotas;
use crate::upload::UploadPipeline;
use crate::upload_pipeline::{UploadConsumer, UploadCredentials};
use crate::{adapter_id, DecodedSourceBatch, DetectionSnapshot, ProductionService};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CollectReport {
    pub files_scanned: usize,
    pub accepted_events: usize,
    pub errors: Vec<String>,
}

struct FileSecrets;
impl acquisition::SecretResolver for FileSecrets {
    fn resolve(&self, _secret_ref: &str) -> Result<Vec<u8>, String> {
        Err("secret_not_configured".into())
    }
}

pub fn collector_data_root() -> PathBuf {
    AppPaths::production()
        .map(|paths| paths.collector)
        .unwrap_or_else(|_| PathBuf::from("."))
}

pub fn append_log(root: &Path, message: &str) {
    let path = match AppPaths::production() {
        Ok(paths) if root == paths.collector || root == paths.logs => paths.log_file(),
        _ => root.join("daemon.log"),
    };
    platform::append_rotated_log(&path, message);
}

pub fn acquire_instance_lock(root: &Path) -> Result<InstanceLock, String> {
    let paths = AppPaths::for_root(root.to_path_buf());
    InstanceLock::acquire(&paths)
}

pub async fn collect_tick(
    service: &mut ProductionService,
    snapshot: &DetectionSnapshot,
    historical: bool,
) -> CollectReport {
    let mut report = CollectReport::default();
    for (agent, source_id, config) in snapshot.iter_sources() {
        let Some(path) = config.path.as_ref() else {
            continue;
        };
        let adapter = adapter_id(agent);
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("sqlite")
                    || ext.eq_ignore_ascii_case("vscdb")
                    || ext.eq_ignore_ascii_case("db")
            })
        {
            match service.poll_sqlite(adapter, source_id).await {
                Ok(count) => report.accepted_events += count,
                Err(error) => report
                    .errors
                    .push(format!("{adapter}/{source_id}: {error}")),
            }
            continue;
        }
        let files = if source_id == adapter_grok_build::HISTORY_SOURCE_ID {
            list_grok_history_files(path, grok_history_limit())
        } else if historical && adapter == adapter_codex::ADAPTER_ID {
            list_jsonl_files(path, 128)
        } else {
            list_jsonl_files(path, default_jsonl_limit())
        };
        for file in files {
            report.files_scanned += 1;
            match service
                .ingest_jsonl_path(adapter, source_id, &file, historical)
                .await
            {
                Ok(count) => report.accepted_events += count,
                Err(error) => report
                    .errors
                    .push(format!("{adapter}/{source_id} {}: {error}", file.display())),
            }
        }
    }
    if let Some(sessions_root) = grok_sessions_root() {
        let frames = take_hook_frames(
            service.collector.installation_id(),
            &service.grok_hooks,
            &sessions_root,
        );
        for frame in frames {
            let batch = DriverBatch {
                frames: vec![frame],
                cursor: String::new(),
                driver_checkpoint: None,
            };
            match service
                .ingest_driver_batch(adapter_grok_build::ADAPTER_ID, HOOK_SOURCE_ID, batch, false)
                .await
            {
                Ok(count) => report.accepted_events += count,
                Err(error) => report.errors.push(format!("grok-hook: {error}")),
            }
        }
    }
    report
}

#[derive(Debug, Default)]
pub struct LocalCollectOutcome {
    pub report: CollectReport,
    pub batches: Vec<DecodedSourceBatch>,
}

/// Decode a bounded collect tick without writing the upload spool.
/// Desktop persists SQLite first, then enqueues upload separately.
pub async fn collect_decoded(
    service: &mut ProductionService,
    snapshot: &DetectionSnapshot,
    historical: bool,
) -> LocalCollectOutcome {
    let mut outcome = LocalCollectOutcome::default();
    for (agent, source_id, config) in snapshot.iter_sources() {
        let Some(path) = config.path.as_ref() else {
            continue;
        };
        let adapter = adapter_id(agent);
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("sqlite")
                    || ext.eq_ignore_ascii_case("vscdb")
                    || ext.eq_ignore_ascii_case("db")
            })
        {
            match service.decode_sqlite(adapter, source_id).await {
                Ok(batch) => {
                    outcome.report.accepted_events += batch.accepted_events;
                    outcome.batches.push(batch);
                }
                Err(error) => outcome
                    .report
                    .errors
                    .push(format!("{adapter}/{source_id}: {error}")),
            }
            continue;
        }
        let files = if source_id == adapter_grok_build::HISTORY_SOURCE_ID {
            list_grok_history_files(path, grok_history_limit())
        } else if historical && adapter == adapter_codex::ADAPTER_ID {
            list_jsonl_files(path, 128)
        } else {
            list_jsonl_files(path, default_jsonl_limit())
        };
        for file in files {
            outcome.report.files_scanned += 1;
            match service
                .decode_jsonl_path(adapter, source_id, &file, historical)
                .await
            {
                Ok(batch) => {
                    outcome.report.accepted_events += batch.accepted_events;
                    outcome.batches.push(batch);
                }
                Err(error) => outcome
                    .report
                    .errors
                    .push(format!("{adapter}/{source_id} {}: {error}", file.display())),
            }
        }
    }
    outcome
}

pub fn wal_key_provider(root: &Path) -> Result<Arc<dyn KeyProvider>, String> {
    // WAL remains the transitional upload queue. Do not mint a replacement key
    // when encrypted spool frames already exist; the event-pipeline writer will
    // retire this key together with the spool.
    let spool = root.join("spool");
    let create = !wal_spool::spool_has_data(&spool);
    let provider = OsKeyProvider::wal_key(create);
    match provider.data_key() {
        Ok(_) => Ok(Arc::new(provider)),
        Err(KeyError::NotFound) => Err(
            "encrypted collector data exists but the OS keystore entry is missing; refusing to mint a replacement key".into(),
        ),
        Err(error) => Err(error.to_string()),
    }
}

pub async fn assemble_local_service(
    root: &Path,
) -> Result<(DetectionSnapshot, ProductionService), String> {
    platform::create_private_dir(root)?;
    let snapshot = detect_local();
    let key_provider = wal_key_provider(root)?;
    let key = key_provider.data_key().map_err(|error| error.to_string())?;
    let wal =
        WalStore::open(root.join("spool"), key_provider).map_err(|error| error.to_string())?;
    let installation_id = load_or_create_installation_id(root)?;
    let service = ProductionService::assemble(
        installation_id,
        &key,
        &snapshot,
        std::sync::Arc::new(FileSecrets),
        wal,
    )
    .await
    .map_err(|error| error.to_string())?;
    if let Some(home) = grok_user_home() {
        let _ = write_session_end_hook(&home, &key);
        let _ = start_listener(hook_auth_token(&key), service.grok_hooks.clone());
    }
    Ok((snapshot, service))
}

pub async fn run_headless() -> Result<(), String> {
    let root = collector_data_root();
    let _lock = acquire_instance_lock(&root)?;
    append_log(
        &root,
        &format!("collector start pid={}", std::process::id()),
    );
    let (snapshot, mut service) = assemble_local_service(&root).await?;
    append_log(
        &root,
        &format!(
            "detected adapters: {}",
            detected_adapter_ids(&snapshot).join(", ")
        ),
    );
    let mut upload = UploadPipeline::new(service.collector.installation_id().to_string())?;
    let mut historical = true;
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                append_log(&root, "collector stopping on ctrl-c");
                break;
            }
            _ = interval.tick() => {
                let report = collect_tick(&mut service, &snapshot, historical).await;
                historical = false;
                append_log(
                    &root,
                    &format!(
                        "tick files={} events={} pending={} errors={}",
                        report.files_scanned,
                        report.accepted_events,
                        service.wal.unacked_count(),
                        report.errors.len()
                    ),
                );
                for error in report.errors.iter().take(8) {
                    append_log(&root, &format!("collect error: {error}"));
                }
                match upload.flush(&mut service.wal, &root).await {
                    Ok(flush) => append_log(
                        &root,
                        &format!(
                            "upload batches={} acked={} dead={} retries={} pending={}",
                            flush.batches,
                            flush.acked_events,
                            flush.dead_letters,
                            flush.retries,
                            service.wal.unacked_count()
                        ),
                    ),
                    Err(error) => append_log(&root, &format!("upload failed: {error}")),
                }
            }
        }
    }
    Ok(())
}

pub fn load_or_create_installation_id(root: &Path) -> Result<String, String> {
    let path = root.join("installation-id");
    if path.exists() {
        return fs::read_to_string(path)
            .map(|value| value.trim().to_string())
            .map_err(|error| error.to_string());
    }
    let id = wal_spool::new_prefixed_id("ins");
    platform::write_private_file(&path, &id)?;
    Ok(id)
}

#[derive(Debug, Clone)]
pub struct SidecarConfig {
    pub owner: CollectorOwner,
    pub api_base: Option<String>,
    pub bootstrap_file: Option<PathBuf>,
    pub data_root: Option<PathBuf>,
    pub quota_interval_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SidecarBootstrap {
    #[serde(default)]
    api_base_url: Option<String>,
    session_bearer: String,
    #[serde(default)]
    device_grant_token: Option<String>,
    #[serde(default)]
    binding_status_version: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SidecarSession {
    api_base_url: String,
    session_bearer: String,
    #[serde(default)]
    device_grant_token: Option<String>,
    binding_status_version: u64,
    #[serde(default)]
    registered_installation_id: Option<String>,
}

fn load_sidecar_session(paths: &AppPaths) -> Option<SidecarSession> {
    let raw = fs::read_to_string(paths.sidecar_session_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_sidecar_session(paths: &AppPaths, session: &SidecarSession) -> Result<(), String> {
    let encoded = serde_json::to_vec_pretty(session).map_err(|e| e.to_string())?;
    platform::write_private_file(&paths.sidecar_session_path(), &encoded)
}

fn consume_bootstrap_file(
    paths: &AppPaths,
    bootstrap_path: &Path,
    default_api_base: Option<&str>,
    existing: Option<&SidecarSession>,
) -> Option<SidecarSession> {
    let raw = fs::read_to_string(bootstrap_path).ok()?;
    let parsed: SidecarBootstrap = serde_json::from_str(&raw).ok()?;
    let _ = fs::remove_file(bootstrap_path);
    let bearer = parsed.session_bearer.trim();
    if bearer.is_empty() {
        return existing.cloned();
    }
    let api_base = parsed
        .api_base_url
        .filter(|s| !s.trim().is_empty())
        .or_else(|| default_api_base.map(str::to_owned))
        .or_else(|| existing.map(|s| s.api_base_url.clone()))
        .unwrap_or_else(|| "http://127.0.0.1:8080".into());
    let session = SidecarSession {
        api_base_url: api_base.trim_end_matches('/').to_string(),
        session_bearer: bearer.to_string(),
        device_grant_token: parsed
            .device_grant_token
            .filter(|s| !s.trim().is_empty()),
        binding_status_version: parsed
            .binding_status_version
            .filter(|v| *v > 0)
            .or_else(|| existing.map(|s| s.binding_status_version))
            .unwrap_or(1),
        registered_installation_id: existing.and_then(|s| s.registered_installation_id.clone()),
    };
    let _ = save_sidecar_session(paths, &session);
    Some(session)
}

/// Loads the sidecar Ed25519 signing seed. Returns `(seed, minted_new_seed)`.
///
/// Prefers an existing 0600 `device-seed.bin` when present (avoiding macOS Keychain
/// ACL collisions when standalone TokenDance Desktop previously created a Keychain
/// item under a different code signature), then tries `OsKeyProvider::device_seed`.
/// If the OS keyring is unavailable or ACL-denied, mints a 0600 `device-seed.bin`
/// and returns `minted_new_seed = true` so the sidecar re-registers cleanly.
fn load_or_create_sidecar_seed(
    paths: &AppPaths,
    create_if_missing: bool,
) -> Result<([u8; 32], bool), String> {
    let seed_path = paths.collector.join("device-seed.bin");
    if seed_path.is_file() {
        let bytes = fs::read(&seed_path).map_err(|e| e.to_string())?;
        if bytes.len() == 32 {
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            return Ok((out, false));
        }
    }
    match OsKeyProvider::device_seed(create_if_missing).data_key() {
        Ok(seed) => Ok((seed, false)),
        Err(err) => {
            append_log(
                &paths.collector,
                &format!(
                    "v3 sidecar keyring seed unavailable ({err}); minting fallback device-seed.bin"
                ),
            );
            let u1 = uuid::Uuid::new_v4();
            let u2 = uuid::Uuid::new_v4();
            let mut seed = [0u8; 32];
            seed[..16].copy_from_slice(u1.as_bytes());
            seed[16..].copy_from_slice(u2.as_bytes());
            platform::write_private_file(&seed_path, &seed)?;
            Ok((seed, true))
        }
    }
}

fn load_or_create_pipeline_identity_key(paths: &AppPaths) -> Result<Vec<u8>, String> {
    if let Ok(provider) = wal_key_provider(&paths.collector) {
        if let Ok(key) = provider.data_key() {
            return Ok(key.to_vec());
        }
    }
    let key_path = paths.collector.join("pipeline-identity.key");
    if key_path.is_file() {
        let bytes = fs::read(&key_path).map_err(|e| e.to_string())?;
        if bytes.len() == 32 {
            return Ok(bytes);
        }
    }
    let u1 = uuid::Uuid::new_v4();
    let u2 = uuid::Uuid::new_v4();
    let mut key = [0u8; 32];
    key[..16].copy_from_slice(u1.as_bytes());
    key[16..].copy_from_slice(u2.as_bytes());
    platform::write_private_file(&key_path, &key)?;
    Ok(key.to_vec())
}

/// Run the standalone v3 Event Pipeline + Quota Uploader sidecar with NexBot/TokenDance
/// ownership coordination. NexBot is primary; returns exit code `0` on normal shutdown
/// or `75` (`YIELD_EXIT_CODE`) when a secondary `tokendance` process gracefully yields
/// ownership to NexBot.
pub async fn run_v3_sidecar(config: SidecarConfig) -> Result<i32, String> {
    let paths = match &config.data_root {
        Some(root) => AppPaths::for_root(root.clone()),
        None => AppPaths::production()?,
    };
    paths.ensure()?;

    if config.owner == CollectorOwner::Tokendance && ownership::is_primary_active(&paths).await {
        append_log(
            &paths.collector,
            "tokendance sidecar: NexBot primary active, yielding (exit 75)",
        );
        return Ok(YIELD_EXIT_CODE);
    }
    if config.owner == CollectorOwner::Nexbot {
        let _ = ownership::request_yield_to_primary(&paths).await;
    }

    let lock = match InstanceLock::acquire(&paths) {
        Ok(lock) => lock,
        Err(err) if config.owner == CollectorOwner::Tokendance => {
            append_log(
                &paths.collector,
                &format!("tokendance sidecar: collector lock held ({err}), yielding (exit 75)"),
            );
            return Ok(YIELD_EXIT_CODE);
        }
        Err(err) => return Err(err),
    };

    let mut installation_id = load_or_create_installation_id(&paths.collector)?;
    let (yield_tx, mut yield_rx) = tokio::sync::watch::channel(false);
    let (owner_record, control_handle) = ownership::start_control_server(
        &paths,
        config.owner,
        installation_id.clone(),
        yield_tx,
    )
    .await?;

    append_log(
        &paths.collector,
        &format!(
            "v3 sidecar start owner={} pid={} installation={} control_port={}",
            owner_record.owner.as_str(),
            owner_record.pid,
            installation_id,
            owner_record.control_port
        ),
    );

    let mut session = load_sidecar_session(&paths);
    if let Some(bootstrap_path) = config.bootstrap_file.as_deref() {
        if bootstrap_path.is_file() {
            session = consume_bootstrap_file(
                &paths,
                bootstrap_path,
                config.api_base.as_deref(),
                session.as_ref(),
            );
        }
    }

    let identity_key = load_or_create_pipeline_identity_key(&paths)?;
    let detection = detect_local();
    let store = PipelineStore::open(&paths.collector).map_err(|e| e.to_string())?;
    let writer = Arc::new(PipelineWriter::start(store));
    let runtime = Arc::new(PipelineRuntime::start(
        Arc::clone(&writer),
        identity_key,
        &detection,
    ));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let mut worker_handles = Vec::new();
    for _ in 0..2 {
        let rt = Arc::clone(&runtime);
        let stop = Arc::clone(&stop_flag);
        worker_handles.push(tokio::spawn(async move {
            while !stop.load(Ordering::Acquire) {
                let rt_blocking = Arc::clone(&rt);
                let did_work = tokio::task::spawn_blocking(move || rt_blocking.acquire_one())
                    .await
                    .unwrap_or(false);
                if !did_work {
                    tokio::select! {
                        _ = rt.work_available.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                }
            }
        }));
    }
    {
        let rt = Arc::clone(&runtime);
        let stop = Arc::clone(&stop_flag);
        worker_handles.push(tokio::spawn(async move {
            while !stop.load(Ordering::Acquire) {
                let rt_blocking = Arc::clone(&rt);
                let applied = tokio::task::spawn_blocking(move || rt_blocking.drain_metrics())
                    .await
                    .unwrap_or(0);
                if applied == 0 {
                    tokio::select! {
                        _ = rt.metrics_available.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                }
            }
        }));
    }

    let create_seed = !paths.device_registered_path().exists();
    let (seed, minted_new_seed) = load_or_create_sidecar_seed(&paths, create_seed)?;
    let mut force_register = minted_new_seed;
    let signer: Arc<dyn DeviceSigner> = Arc::new(InMemoryDeviceSigner::from_seed(seed));
    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;

    let mut upload_consumer: Option<(String, String, Arc<HttpTelemetryV2>, UploadConsumer)> = None;
    let mut binding_generation: u64 = 1;
    let mut logged_empty_quotas = false;

    let mut tick_interval = tokio::time::interval(Duration::from_secs(5));
    let quota_secs = config.quota_interval_secs.max(30);
    let mut quota_interval = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(8),
        Duration::from_secs(quota_secs),
    );
    let mut exit_code: i32 = 0;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                append_log(&paths.collector, "v3 sidecar stopping on ctrl-c");
                break;
            }
            changed = yield_rx.changed() => {
                if changed.is_ok() && *yield_rx.borrow() {
                    append_log(&paths.collector, "v3 sidecar received yield signal; releasing ownership");
                    exit_code = YIELD_EXIT_CODE;
                    break;
                }
            }
            _ = tick_interval.tick() => {
                // Re-check bootstrap file in case parent refreshed credentials.
                if let Some(bootstrap_path) = config.bootstrap_file.as_deref() {
                    if bootstrap_path.is_file() {
                        session = consume_bootstrap_file(
                            &paths,
                            bootstrap_path,
                            config.api_base.as_deref(),
                            session.as_ref(),
                        );
                        binding_generation = binding_generation.saturating_add(1);
                    }
                }

                let rt = Arc::clone(&runtime);
                let stats = tokio::task::spawn_blocking(move || rt.tick())
                    .await
                    .unwrap_or_default();
                if stats.discovered > 0 || stats.acquired > 0 || stats.metrics > 0 {
                    append_log(
                        &paths.collector,
                        &format!(
                            "v3 tick sources={} discovered={} acquired={} metrics={} backlog={}",
                            stats.sources, stats.discovered, stats.acquired, stats.metrics, stats.backlog
                        ),
                    );
                }

                if let Some(sess) = session.as_mut() {
                    let api_base = config
                        .api_base
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(sess.api_base_url.as_str())
                        .trim_end_matches('/')
                        .to_string();

                    let needs_register = force_register
                        || !paths.device_registered_path().exists()
                        || sess.registered_installation_id.as_deref() != Some(installation_id.as_str());
                    if needs_register {
                        let reg_token = sess
                            .device_grant_token
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(sess.session_bearer.as_str())
                            .to_string();
                        if let Ok(identity) = platform::protocol_identity() {
                            match RegistrationClient::new(api_base.clone(), http_client.clone(), reg_token)
                                .register_with_installation(
                                    Arc::clone(&signer),
                                    identity.os,
                                    identity.arch,
                                    env!("CARGO_PKG_VERSION"),
                                    Some(installation_id.clone()),
                                )
                                .await
                            {
                                Ok(registered) => {
                                    let server_id = registered.registration.installation_id;
                                    if !server_id.is_empty() && server_id != installation_id {
                                        let _ = platform::write_private_file(
                                            &paths.installation_id_path(),
                                            &server_id,
                                        );
                                        installation_id = server_id;
                                        ownership::update_owner_installation_id(
                                            &paths,
                                            owner_record.pid,
                                            &installation_id,
                                        );
                                        upload_consumer = None;
                                    }
                                    let _ = platform::write_private_file(
                                        &paths.device_registered_path(),
                                        b"1",
                                    );
                                    force_register = false;
                                    sess.registered_installation_id = Some(installation_id.clone());
                                    sess.device_grant_token = None;
                                    let _ = save_sidecar_session(&paths, sess);
                                    append_log(
                                        &paths.collector,
                                        &format!("v3 sidecar registered installation {installation_id}"),
                                    );
                                }
                                Err(err) => {
                                    append_log(
                                        &paths.collector,
                                        &format!("v3 sidecar device registration deferred: {err}"),
                                    );
                                }
                            }
                        }
                    }

                    if upload_consumer
                        .as_ref()
                        .is_none_or(|(base, inst, _, _)| base != &api_base || inst != &installation_id)
                    {
                        let http_v2 = Arc::new(HttpTelemetryV2::new(
                            api_base.clone(),
                            http_client.clone(),
                            installation_id.clone(),
                            Arc::clone(&signer),
                        ));
                        let transport: Arc<dyn TelemetryV2Transport> = Arc::clone(&http_v2) as _;
                        let consumer = UploadConsumer::new(Arc::clone(&writer), transport);
                        upload_consumer = Some((api_base, installation_id.clone(), http_v2, consumer));
                    }

                    if let Some((_, _, _, consumer)) = upload_consumer.as_mut() {
                        let creds = UploadCredentials {
                            session_bearer: sess.session_bearer.clone(),
                            binding_status_version: sess.binding_status_version.max(1),
                            binding_generation,
                        };
                        if let Err(err) = consumer.tick(Some(&creds)).await {
                            append_log(&paths.collector, &format!("v3 upload tick error: {err}"));
                        }
                    }
                }
            }
            _ = quota_interval.tick() => {
                if let (Some(sess), Some((_, _, http_v2, _))) = (session.as_ref(), upload_consumer.as_ref()) {
                    let snapshots = quotas::collect_quotas_snapshot().await;
                    if snapshots.is_empty() {
                        if !logged_empty_quotas {
                            logged_empty_quotas = true;
                            append_log(&paths.collector, "v3 quotas upload skipped: no local quota snapshots");
                        }
                    } else {
                        logged_empty_quotas = false;
                        match quotas::build_quota_upload_body(&snapshots) {
                            Ok(body) => {
                                let auth = V2UploadAuth {
                                    session_bearer: sess.session_bearer.clone(),
                                    binding_status_version: sess.binding_status_version.max(1),
                                };
                                match http_v2.upload_quotas(&auth, &body).await {
                                    Ok(_) => append_log(
                                        &paths.collector,
                                        &format!("v3 quotas uploaded count={}", snapshots.len()),
                                    ),
                                    Err(err) => append_log(
                                        &paths.collector,
                                        &format!("v3 quotas upload skipped: {err}"),
                                    ),
                                }
                            }
                            Err(err) => append_log(
                                &paths.collector,
                                &format!("v3 quotas encode error: {err}"),
                            ),
                        }
                    }
                }
            }
        }
    }

    stop_flag.store(true, Ordering::Release);
    runtime.work_available.notify_waiters();
    runtime.metrics_available.notify_waiters();
    if let Some((_, _, _, mut consumer)) = upload_consumer {
        let _ = tokio::time::timeout(Duration::from_secs(2), consumer.finish_in_flight()).await;
    }
    for handle in worker_handles {
        handle.abort();
    }
    control_handle.abort();
    ownership::clear_owner_record_if_pid(&paths, std::process::id());
    drop(lock);
    Ok(exit_code)
}
