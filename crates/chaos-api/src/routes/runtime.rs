//! Runtime: dae status, apply (render+reload), stop, logs.

use std::convert::Infallible;
use std::io::SeekFrom;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use axum::extract::{Query, State};
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use chaos_core::config_render::{
    render_dae_config_with_network, ConfigPlane, DnsHostForConfig, DnsRuleForConfig,
    DnsUpstreamForConfig, GroupForConfig, GroupMemberForConfig, NodeForConfig,
    RoutingRuleForConfig,
};
use chaos_core::orchestration::{CompiledRouting, OrchestrationDocument};
use chaos_dae::{dae_bin_ok, resolve_dae_bin, DaeManager, ReloadOutcome};
use chaos_i18n::Locale;
use futures_util::stream::Stream;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, BufReader};

use crate::auth::{AdminUser, AuthUser, ExternalUser};
use crate::error::ApiError;
use crate::locale::RequestLocale;
use crate::routes::network::load_network_config;
use crate::state::AppState;

#[derive(Debug, Serialize)]
pub struct RuntimeStatus {
    pub running: bool,
    pub dae_binary: Option<String>,
    pub dae_binary_ok: bool,
    pub work_dir: String,
    pub config_exists: bool,
    pub needs_republish: bool,
    pub data_plane: &'static str,
    pub data_plane_ready: bool,
    pub geoip_data: GeoIpDataStatus,
    pub geosite_data: GeoIpDataStatus,
}

#[derive(Debug, Serialize)]
pub struct GeoIpDataStatus {
    pub path: String,
    pub exists: bool,
    pub bytes: u64,
    /// Set when dae refused to reload after the dataset was written: the file on
    /// disk is newer than the data the running generation actually uses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reload_warning: Option<String>,
}

const GEOIP_DATA_URL: &str = "https://github.com/v2fly/geoip/releases/latest/download/geoip.dat";
const GEOSITE_DATA_URL: &str =
    "https://github.com/v2fly/domain-list-community/releases/latest/download/dlc.dat";
const MAX_GEO_DATA_BYTES: u64 = 64 * 1024 * 1024;

/// Geo datasets run to tens of megabytes, so the shared download client gets a
/// generous timeout. The previous code used `reqwest::Client::new()`, which
/// applies no timeout at all and could pin a request indefinitely. This is a
/// whole-request deadline, so it does impose a floor of roughly
/// `MAX_GEO_DATA_BYTES / GEO_DOWNLOAD_TIMEOUT_SECS` (~220 KB/s) on throughput.
const GEO_DOWNLOAD_TIMEOUT_SECS: u64 = 300;
static GEO_DATA_CLIENT: std::sync::LazyLock<Option<reqwest::Client>> =
    std::sync::LazyLock::new(|| {
        crate::http::build_client(
            std::time::Duration::from_secs(GEO_DOWNLOAD_TIMEOUT_SECS),
            "chaos-api/0.1",
        )
    });

/// Where the .deb / Docker image ships the GeoIP/GeoSite datasets that dae
/// requires at startup. chaos copies them into the dae work dir when the
/// work-dir copy is missing (see [`ensure_geo_datasets`]).
const PACKAGED_GEO_DIR: &str = "/usr/share/chaos";

#[derive(Debug, Serialize)]
pub struct ApplyResponse {
    pub ok: bool,
    pub running: bool,
    pub config_path: String,
    pub nodes: usize,
    pub needs_republish: bool,
    pub data_plane: &'static str,
    /// How the config was applied: "hot" (zero-downtime reload), "cold" (restart),
    /// or "cold_start" (dae was not running).
    pub reload_method: &'static str,
    /// Post-reload dataplane health probe result. `None` when probing is
    /// skipped (non-linux data plane, or verification disabled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health_check: Option<HealthCheckReport>,
}

/// Result of a post-apply dataplane verification probe.
#[derive(Debug, Serialize)]
pub struct HealthCheckReport {
    /// True when enough probes succeeded through the proxy.
    pub ok: bool,
    /// Number of probes attempted.
    pub attempts: u32,
    /// Number of probes that completed successfully.
    pub successes: u32,
    /// Per-attempt outcome (truncated to the most recent few).
    pub results: Vec<HealthProbeResult>,
    /// Human-readable reason when `ok` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct HealthProbeResult {
    pub target: String,
    pub ok: bool,
    /// Round-trip time in milliseconds when the probe succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    /// HTTP status code when a response was received.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Short error description on failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Probe targets used to verify the transparent proxy actually forwards traffic.
/// HTTP (not HTTPS) is used so a TLS `bad record mac` surfaces as a clean
/// transport error rather than an opaque TLS alert, making failures detectable.
/// IP literals keep verification independent of the device's DNS upstream,
/// which may itself be routed through the proxy or fail during a reload
/// handoff, and they are non-CN anycast edges so they traverse the proxy
/// instead of silently bypassing via `geoip:cn -> direct`.
const HEALTH_PROBE_TARGETS: &[&str] = &[
    "http://1.1.1.1/",
    "http://1.0.0.1/",
    "http://208.67.222.222/",
];
const HEALTH_PROBE_ATTEMPTS: u32 = 6;
const HEALTH_PROBE_REQUIRED_OK: u32 = 2;
const HEALTH_PROBE_SETTLE_MS: u64 = 2000;
const HEALTH_PROBE_TIMEOUT_SECS: u64 = 4;
const HEALTH_PROBE_RETRY_DELAY_MS: u64 = 400;

/// Shared client for the data-plane health probes. It must not pool idle
/// connections: a keep-alive socket established through the previous dae
/// generation can outlive a reload and report success while the new generation
/// cannot forward new connections at all.
static HEALTH_PROBE_CLIENT: std::sync::LazyLock<Option<reqwest::Client>> =
    std::sync::LazyLock::new(|| {
        crate::http::build_ephemeral_client(
            std::time::Duration::from_secs(HEALTH_PROBE_TIMEOUT_SECS),
            "chaos-api/0.1",
        )
    });

fn dae_work_dir() -> std::path::PathBuf {
    std::env::var("CHAOS_DAE_WORK_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("./data/dae"))
}

/// Start the last successfully rendered dae configuration after a service
/// restart. This is opt-in so development runs never unexpectedly alter host
/// networking; the packaged systemd unit enables it explicitly.
pub async fn restore_persisted_runtime() {
    if !env_flag("CHAOS_AUTOSTART_DAE") {
        return;
    }
    let backend = chaos_dae::data_plane_status();
    if !backend.ready {
        tracing::warn!(reason = backend.reason, "dae autostart skipped");
        return;
    }

    let manager = manager_for_status_or_stop();
    if manager.is_running() {
        tracing::info!("dae is already running; keeping existing runtime");
        return;
    }
    if !manager.config_path().is_file() {
        tracing::info!("no saved dae configuration to restore");
        return;
    }

    if let Err(error) = manager.validate_config().await {
        tracing::error!(error = %error, "saved dae configuration is invalid; autostart skipped");
        return;
    }
    match manager.reload().await {
        Ok(()) => tracing::info!("restored dae runtime from saved configuration"),
        Err(error) => tracing::error!(error = %error, "failed to restore dae runtime"),
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
        .unwrap_or(false)
}

fn manager_or_missing(locale: Locale) -> Result<DaeManager, ApiError> {
    if !chaos_dae::data_plane_status().ready {
        return Err(ApiError::coded(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "dae_binary_missing",
            locale,
        ));
    }
    let Some(bin) = resolve_dae_bin() else {
        return Err(ApiError::coded(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "dae_binary_missing",
            locale,
        ));
    };
    if !dae_bin_ok(&bin) {
        return Err(ApiError::coded(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "dae_binary_missing",
            locale,
        ));
    }
    Ok(DaeManager::new(bin, dae_work_dir()))
}

fn manager_for_status_or_stop() -> DaeManager {
    let bin = resolve_dae_bin()
        .unwrap_or_else(|| std::path::PathBuf::from("third_party/dae/current/dae"));
    DaeManager::new(bin, dae_work_dir())
}

async fn get_runtime(
    _user: AuthUser,
    State(state): State<AppState>,
) -> Result<Json<RuntimeStatus>, ApiError> {
    let bin = resolve_dae_bin();
    let work_dir = dae_work_dir();
    let data_plane = chaos_dae::data_plane_status();
    let bin_ok = bin.as_ref().map(|p| dae_bin_ok(p)).unwrap_or(false);
    let running = manager_for_status_or_stop().is_running();
    let config_exists = work_dir.join("config.dae").is_file();
    let geoip_data = geo_data_status(&work_dir, "geoip.dat");
    let geosite_data = geo_data_status(&work_dir, "geosite.dat");
    let needs_republish = orchestration_needs_republish(&state).await?;
    Ok(Json(RuntimeStatus {
        running,
        dae_binary: bin.map(|p| p.display().to_string()),
        dae_binary_ok: bin_ok,
        work_dir: work_dir.display().to_string(),
        config_exists,
        needs_republish,
        data_plane: data_plane.kind,
        data_plane_ready: data_plane.ready,
        geoip_data,
        geosite_data,
    }))
}

fn geo_data_status(work_dir: &std::path::Path, filename: &str) -> GeoIpDataStatus {
    let path = work_dir.join(filename);
    let metadata = std::fs::metadata(&path).ok();
    GeoIpDataStatus {
        path: path.display().to_string(),
        exists: metadata.is_some(),
        bytes: metadata.map(|metadata| metadata.len()).unwrap_or_default(),
        reload_warning: None,
    }
}

async fn download_geo_dataset(
    url: &str,
    too_large_code: &'static str,
    locale: Locale,
) -> Result<Vec<u8>, ApiError> {
    let Some(client) = &*GEO_DATA_CLIENT else {
        return Err(ApiError::internal_logged(
            locale,
            "geo data http client unavailable",
        ));
    };
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| {
            ApiError::internal_logged(locale, format!("download geo data from {url}: {error}"))
        })?
        .error_for_status()
        .map_err(|error| {
            ApiError::internal_logged(locale, format!("download geo data status {url}: {error}"))
        })?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_GEO_DATA_BYTES)
    {
        return Err(ApiError::bad_request(too_large_code, locale));
    }
    let data = response.bytes().await.map_err(|error| {
        ApiError::internal_logged(locale, format!("read geo data from {url}: {error}"))
    })?;
    if u64::try_from(data.len()).unwrap_or(u64::MAX) > MAX_GEO_DATA_BYTES {
        return Err(ApiError::bad_request(too_large_code, locale));
    }
    Ok(data.to_vec())
}

/// Whether startup may download a missing geo dataset from the network.
/// `CHAOS_GEO_DATA_AUTO_FETCH=0` disables the download fallback (the packaged
/// copy in `PACKAGED_GEO_DIR` is still used when present).
fn geo_data_auto_fetch_enabled() -> bool {
    !matches!(
        std::env::var("CHAOS_GEO_DATA_AUTO_FETCH")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Ensure the dae GeoIP/GeoSite datasets exist before dae is (auto)started.
///
/// Priority, per dataset:
/// 1. an existing work-dir copy wins (keeps user-updated data);
/// 2. otherwise copy the copy bundled in `/usr/share/chaos` (new packages);
/// 3. otherwise download the canonical v2fly dataset, unless
///    `CHAOS_GEO_DATA_AUTO_FETCH=0`.
///
/// All failures are logged as actionable warnings and never crash the API: a
/// missing dataset only makes dae routing rules that reference geoip()/
/// geosite() fail with the dae startup FATAL described in the packaging issue.
pub(crate) async fn ensure_geo_datasets() {
    let manager = manager_for_status_or_stop();
    for (filename, url) in [
        ("geoip.dat", GEOIP_DATA_URL),
        ("geosite.dat", GEOSITE_DATA_URL),
    ] {
        if manager.work_dir.join(filename).is_file() {
            continue;
        }

        let packaged = PathBuf::from(PACKAGED_GEO_DIR).join(filename);
        if packaged.is_file() {
            match tokio::fs::copy(&packaged, manager.work_dir.join(filename)).await {
                Ok(_) => {
                    tracing::info!(
                        filename,
                        from = %packaged.display(),
                        "copied bundled geo dataset"
                    );
                    continue;
                }
                Err(error) => {
                    tracing::warn!(filename, error = %error, "failed to copy bundled geo dataset");
                }
            }
        }

        if !geo_data_auto_fetch_enabled() {
            tracing::warn!(
                filename,
                "missing geo dataset and CHAOS_GEO_DATA_AUTO_FETCH is disabled; \
                 use the dashboard (GeoIP/GeoSite update) before applying routing rules"
            );
            continue;
        }

        match download_geo_dataset(url, "geoip_data_too_large", Locale::En).await {
            Ok(data) => {
                let result = match filename {
                    "geoip.dat" => manager.write_geoip_data(&data).await,
                    _ => manager.write_geosite_data(&data).await,
                };
                match result {
                    Ok(_) => tracing::info!(filename, "downloaded geo dataset at startup"),
                    Err(error) => {
                        tracing::warn!(
                            filename,
                            error = %error,
                            "failed to write downloaded geo dataset"
                        );
                    }
                }
            }
            Err(api_error) => {
                tracing::warn!(
                    filename,
                    error = %api_error.message,
                    "failed to download geo dataset at startup; \
                     use the dashboard (GeoIP/GeoSite update) to retry"
                );
            }
        }
    }
}

async fn update_geoip_data(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
) -> Result<Json<GeoIpDataStatus>, ApiError> {
    let _runtime_guard = state.runtime_lock.lock().await;
    let manager = manager_for_status_or_stop();
    let data = download_geo_dataset(GEOIP_DATA_URL, "geoip_data_too_large", locale).await?;
    manager
        .write_geoip_data(&data)
        .await
        .map_err(|error| ApiError::internal_logged(locale, format!("write geoip data: {error}")))?;
    let reload_warning = reload_after_geo_update(&manager, "geoip").await.err();
    Ok(Json(geo_status_with_reload(
        &manager,
        "geoip.dat",
        reload_warning,
    )))
}

async fn update_geosite_data(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
) -> Result<Json<GeoIpDataStatus>, ApiError> {
    let _runtime_guard = state.runtime_lock.lock().await;
    let manager = manager_for_status_or_stop();
    let data = download_geo_dataset(GEOSITE_DATA_URL, "geosite_data_too_large", locale).await?;
    manager.write_geosite_data(&data).await.map_err(|error| {
        ApiError::internal_logged(locale, format!("write geosite data: {error}"))
    })?;
    let reload_warning = reload_after_geo_update(&manager, "geosite").await.err();
    Ok(Json(geo_status_with_reload(
        &manager,
        "geosite.dat",
        reload_warning,
    )))
}

/// Reload dae so a freshly written dataset actually takes effect.
///
/// dae reads `geoip.dat`/`geosite.dat` at load time; writing the file alone
/// leaves the running generation on the old data while the dashboard claims the
/// datasets are current. The dataset on disk is still the newer one, so a
/// refusal is reported to the caller instead of being fatal.
async fn reload_after_geo_update(manager: &DaeManager, dataset: &str) -> Result<(), String> {
    if !manager.is_running() {
        return Ok(());
    }
    match manager.hot_reload().await {
        Ok(ReloadOutcome::Rejected(detail)) => {
            tracing::warn!(
                dataset,
                detail = %detail,
                "dae refused to reload the updated geo dataset; the running generation keeps the old data"
            );
            Err(detail)
        }
        Ok(outcome) => {
            tracing::info!(
                dataset,
                outcome = ?outcome,
                "reloaded dae with the updated geo dataset"
            );
            Ok(())
        }
        Err(error) => {
            tracing::warn!(
                dataset,
                error = %error,
                "failed to reload dae after geo dataset update; the new data applies on the next reload"
            );
            Err(error.to_string())
        }
    }
}

/// Attach the reload verdict to a freshly written dataset status.
fn geo_status_with_reload(
    manager: &DaeManager,
    filename: &str,
    reload_warning: Option<String>,
) -> GeoIpDataStatus {
    let mut status = geo_data_status(&manager.work_dir, filename);
    status.reload_warning =
        reload_warning.map(|detail| truncate_detail(&redact_runtime_detail(&detail), 800));
    status
}

async fn apply_runtime(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
) -> Result<Json<ApplyResponse>, ApiError> {
    // The apply writes a new config, reloads dae and verifies traffic. A client
    // timeout or disconnect must not drop that future mid-flight and leave dae
    // stopped or a half-applied config behind.
    let task_state = state.clone();
    match tokio::spawn(async move { apply_current_config(&task_state, locale).await }).await {
        Ok(result) => result.map(Json),
        Err(error) => {
            tracing::error!(error = %error, "runtime apply task failed");
            Err(ApiError::internal(locale))
        }
    }
}

pub(crate) async fn apply_current_config(
    state: &AppState,
    locale: Locale,
) -> Result<ApplyResponse, ApiError> {
    let _runtime_guard = state.runtime_lock.lock().await;
    apply_current_config_locked(state, locale).await
}

/// Apply while the caller already owns `runtime_lock` (publication path).
pub(crate) async fn apply_current_config_locked(
    state: &AppState,
    locale: Locale,
) -> Result<ApplyResponse, ApiError> {
    // After a restore the pool still reads the previous inode. Rendering from it
    // would push the pre-restore graph onto the freshly restored data plane and
    // silently revert half the restore. Only a restart fixes the pool.
    if state.database_replaced() {
        return Err(ApiError::conflict("database_restart_required", locale));
    }
    if orchestration_needs_republish(state).await? {
        return Err(ApiError::conflict("orchestration_needs_republish", locale));
    }
    let mgr = manager_or_missing(locale)?;
    let nodes = chaos_store::nodes::list_nodes(&state.pool).await?;
    let for_config: Vec<NodeForConfig> = nodes
        .iter()
        .map(|n| NodeForConfig {
            id: n.id.clone(),
            name: n.name.clone(),
            link: n.link.clone(),
        })
        .collect();
    let plane = load_config_plane(state, locale).await?;
    let network = load_network_config(state).await?;
    let content = render_dae_config_with_network(&for_config, &plane, &network);
    let previous_config = tokio::fs::read_to_string(mgr.config_path()).await.ok();
    let config_path = mgr
        .write_config(&content)
        .await
        .map_err(|e| ApiError::internal_logged(locale, format!("write config: {e}")))?;
    if let Err(error) = mgr.validate_config().await {
        if let Some(previous) = previous_config.clone() {
            let _ = mgr.write_config(&previous).await;
        } else {
            let _ = tokio::fs::remove_file(mgr.config_path()).await;
        }
        return Err(map_dae_reload_error(locale, &error.to_string()));
    }
    // Prefer zero-downtime hot reload; fall back to cold restart on failure.
    let log_path = mgr.work_dir.join("dae.log");
    let log_offset = log_size(&log_path).await;
    let outcome = match mgr.hot_reload().await {
        Ok(outcome) => outcome,
        Err(error) => {
            // A failed reload must not leave the previous daemon/config dead.
            if let Some(previous) = previous_config {
                if let Err(restore_error) = mgr.write_config(&previous).await {
                    tracing::error!(error = %restore_error, "failed to restore previous dae config");
                } else if let Err(restore_error) = mgr.reload().await {
                    tracing::error!(error = %restore_error, "failed to restart dae with restored config");
                }
            } else {
                let _ = tokio::fs::remove_file(mgr.config_path()).await;
            }
            return Err(map_dae_reload_error(locale, &error.to_string()));
        }
    };

    // `dae reload` exits 0 even when the daemon refuses the staged cutover and
    // keeps the previous generation running. Since dae 2.0 the daemon publishes
    // its verdict in a progress file; older releases only say so in the log, so
    // that check stays as a fallback.
    let rejection = match &outcome {
        ReloadOutcome::Rejected(detail) => Some(detail.clone()),
        ReloadOutcome::Hot => {
            tokio::time::sleep(std::time::Duration::from_millis(RELOAD_LOG_SETTLE_MS)).await;
            let appended = read_log_since(&log_path, log_offset, RELOAD_LOG_WINDOW_BYTES).await;
            staged_reload_failure(&appended)
        }
        ReloadOutcome::ColdStart | ReloadOutcome::ColdFallback => None,
    };
    if let Some(detail) = rejection {
        tracing::error!(detail = %detail, "dae refused the staged reload; restoring previous config");
        if let Some(previous) = previous_config {
            if let Err(restore_error) = mgr.write_config(&previous).await {
                tracing::error!(error = %restore_error, "failed to restore previous dae config");
            }
            // dae never switched generations, so the old config is still live in
            // the data plane: restarting here would only add an outage. Only the
            // file on disk needs to match what is actually running.
        }
        return Err(dae_reload_not_applied(locale, &detail));
    }
    let reload_method = match outcome {
        ReloadOutcome::Hot => "hot",
        ReloadOutcome::ColdStart => "cold_start",
        ReloadOutcome::ColdFallback => "cold",
        // Returned above: the daemon kept the previous generation.
        ReloadOutcome::Rejected(_) => "rejected",
    };

    // Verify the new data plane actually forwards traffic. On failure the
    // previous config is restored and dae is cold-restarted, so we never
    // silently leave a broken transparent proxy in place.
    let health_check = match verify_or_rollback(&mgr, previous_config, locale).await {
        Ok(report) => report,
        Err(api_error) => return Err(api_error),
    };

    Ok(ApplyResponse {
        ok: true,
        running: mgr.is_running(),
        config_path: config_path.display().to_string(),
        nodes: for_config.len(),
        needs_republish: false,
        data_plane: chaos_dae::DATA_PLANE_KIND,
        reload_method,
        health_check: Some(health_check),
    })
}

// ---------------------------------------------------------------------------
// Post-apply dataplane health verification
// ---------------------------------------------------------------------------

/// Whether post-reload health verification should run. Can be disabled via
/// `CHAOS_VERIFY_DATAPLANE=0` for environments without a usable probe target.
fn dataplane_verification_enabled() -> bool {
    !matches!(
        std::env::var("CHAOS_VERIFY_DATAPLANE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Probe the transparent proxy a few times after a reload/cold start.
///
/// The daemon's staged cutover takes a moment, so we settle briefly then issue
/// short HEAD/GET requests through the proxy. A healthy data plane must
/// complete at least [`HEALTH_PROBE_REQUIRED_OK`] of
/// [`HEALTH_PROBE_ATTEMPTS`] probes without transport errors.
async fn probe_dataplane() -> HealthCheckReport {
    // Give the staged same-port handoff time to finish binding.
    tokio::time::sleep(std::time::Duration::from_millis(HEALTH_PROBE_SETTLE_MS)).await;

    let Some(client) = &*HEALTH_PROBE_CLIENT else {
        return HealthCheckReport {
            ok: false,
            attempts: 0,
            successes: 0,
            results: vec![],
            error: Some("probe http client unavailable".into()),
        };
    };

    let mut results: Vec<HealthProbeResult> = Vec::new();
    let mut successes = 0u32;
    for attempt in 0..HEALTH_PROBE_ATTEMPTS {
        let target = HEALTH_PROBE_TARGETS[(attempt as usize) % HEALTH_PROBE_TARGETS.len()];
        let started = std::time::Instant::now();
        let result = match client.get(target).send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                let latency_ms = started.elapsed().as_millis() as u64;
                // 2xx/3xx/4xx all mean the bytes actually traversed the proxy
                // intact; only a transport-level failure indicates corruption.
                let ok = (200..500).contains(&status);
                if ok {
                    successes += 1;
                }
                HealthProbeResult {
                    target: target.to_string(),
                    ok,
                    latency_ms: Some(latency_ms),
                    status: Some(status),
                    error: ok.then_some(String::new).and(None),
                }
            }
            Err(error) => HealthProbeResult {
                target: target.to_string(),
                ok: false,
                latency_ms: None,
                status: None,
                error: Some(probe_error_summary(&error)),
            },
        };
        results.push(result);
        // Stop early once we have enough successes.
        if successes >= HEALTH_PROBE_REQUIRED_OK {
            break;
        }
        if attempt + 1 < HEALTH_PROBE_ATTEMPTS {
            // The staged handoff can reject connections for a moment while the
            // old control plane drains; space retries out instead of burning
            // every attempt inside that window.
            tokio::time::sleep(std::time::Duration::from_millis(
                HEALTH_PROBE_RETRY_DELAY_MS,
            ))
            .await;
        }
    }

    let ok = successes >= HEALTH_PROBE_REQUIRED_OK;
    let error = if ok {
        None
    } else {
        Some(format!(
            "only {successes}/{attempts} probes succeeded through the proxy",
            attempts = results.len()
        ))
    };
    HealthCheckReport {
        ok,
        attempts: results.len() as u32,
        successes,
        results,
        error,
    }
}

/// Reduce a reqwest error to a short, log-safe classification.
fn probe_error_summary(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "timeout".to_string();
    }
    if error.is_connect() {
        return "connect error".to_string();
    }
    if error.is_body() || error.is_decode() {
        return "data corruption".to_string();
    }
    // Lower-level source (e.g. "bad record mac" from OpenSSL).
    let mut source = std::error::Error::source(error);
    while let Some(err) = source {
        let text = err.to_string().to_ascii_lowercase();
        if text.contains("bad record mac") {
            return "bad record mac".to_string();
        }
        if text.contains("connection reset") {
            return "connection reset".to_string();
        }
        if text.contains("broken pipe") {
            return "broken pipe".to_string();
        }
        source = err.source();
    }
    "request failed".to_string()
}

/// Verify the freshly applied config; on failure restore `previous_config` and
/// cold-restart dae so we never leave a broken data plane live.
async fn verify_or_rollback(
    mgr: &DaeManager,
    previous_config: Option<String>,
    _locale: Locale,
) -> Result<HealthCheckReport, ApiError> {
    if !dataplane_verification_enabled() {
        return Ok(HealthCheckReport {
            ok: true,
            attempts: 0,
            successes: 0,
            results: vec![],
            error: None,
        });
    }
    let report = probe_dataplane().await;
    if report.ok {
        return Ok(report);
    }

    tracing::warn!(
        successes = report.successes,
        attempts = report.attempts,
        "dataplane health check failed after apply; rolling back"
    );

    match previous_config {
        Some(previous) => {
            if let Err(error) = mgr.write_config(&previous).await {
                tracing::error!(error = %error, "failed to restore previous dae config");
            } else if let Err(error) = mgr.reload().await {
                tracing::error!(error = %error, "failed to cold-restart dae with restored config");
            }
            Err(ApiError::new(
                axum::http::StatusCode::BAD_GATEWAY,
                "dataplane_verify_failed",
                report
                    .error
                    .clone()
                    .unwrap_or_else(|| "dataplane health check failed".to_string()),
            ))
        }
        None => {
            // No prior config to restore; surface the failure but leave the
            // daemon running so the operator can inspect/fix it.
            Err(ApiError::new(
                axum::http::StatusCode::BAD_GATEWAY,
                "dataplane_verify_failed",
                report
                    .error
                    .clone()
                    .unwrap_or_else(|| "dataplane health check failed".to_string()),
            ))
        }
    }
}

async fn stop_runtime(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
) -> Result<Json<RuntimeStatus>, ApiError> {
    let _runtime_guard = state.runtime_lock.lock().await;
    manager_for_status_or_stop()
        .stop()
        .await
        .map_err(|e| ApiError::internal_logged(locale, format!("stop dae: {e}")))?;
    let bin = resolve_dae_bin();
    let work_dir = dae_work_dir();
    let needs_republish = orchestration_needs_republish(&state).await?;
    let bin_ok = bin.as_ref().map(|p| dae_bin_ok(p)).unwrap_or(false);
    Ok(Json(RuntimeStatus {
        running: false,
        dae_binary: bin.map(|p| p.display().to_string()),
        dae_binary_ok: bin_ok,
        work_dir: work_dir.display().to_string(),
        config_exists: work_dir.join("config.dae").is_file(),
        needs_republish,
        data_plane: chaos_dae::DATA_PLANE_KIND,
        data_plane_ready: bin_ok,
        geoip_data: geo_data_status(&work_dir, "geoip.dat"),
        geosite_data: geo_data_status(&work_dir, "geosite.dat"),
    }))
}

async fn orchestration_needs_republish(state: &AppState) -> Result<bool, ApiError> {
    Ok(
        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_NEEDS_REPUBLISH)
            .await?
            .as_deref()
            == Some("true"),
    )
}

/// Report that dae read the new config and refused to switch to it.
///
/// The daemon's own message is the only actionable part — it names the offending
/// config line — so it is appended verbatim after the localized summary.
fn dae_reload_not_applied(locale: Locale, detail: &str) -> ApiError {
    let detail = truncate_detail(&redact_runtime_detail(detail), 800);
    if detail.is_empty() {
        return ApiError::coded(
            axum::http::StatusCode::CONFLICT,
            "dae_reload_not_applied",
            locale,
        );
    }
    ApiError::new(
        axum::http::StatusCode::CONFLICT,
        "dae_reload_not_applied",
        format!(
            "{}\n{detail}",
            chaos_i18n::error_message(locale, "dae_reload_not_applied")
        ),
    )
}

fn map_dae_reload_error(locale: Locale, msg: &str) -> ApiError {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("missing") || lower.contains("not a file") {
        return ApiError::coded(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "dae_binary_missing",
            locale,
        );
    }
    if lower.contains("permission")
        || lower.contains("operation not permitted")
        || lower.contains("capabilities")
        || lower.contains("cap_net")
        || lower.contains("requires the file is not writable")
        || lower.contains("too open")
    {
        // Prefer concrete dae diagnostics over a generic localized line when present.
        let detail = truncate_detail(&redact_runtime_detail(msg), 800);
        return ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "dae_permission_denied",
            detail,
        );
    }
    // Surface start/log excerpt so the UI can show why dae died.
    let detail = truncate_detail(&redact_runtime_detail(msg), 1200);
    ApiError::new(
        axum::http::StatusCode::BAD_GATEWAY,
        "dae_start_failed",
        detail,
    )
}

fn truncate_detail(msg: &str, max: usize) -> String {
    let cleaned = msg.trim();
    if cleaned.chars().count() <= max {
        return cleaned.to_string();
    }
    let mut out: String = cleaned.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn redact_runtime_detail(message: &str) -> String {
    const PROXY_SCHEMES: [&str; 8] = [
        "ss://",
        "ssr://",
        "vmess://",
        "vless://",
        "trojan://",
        "hysteria://",
        "hysteria2://",
        "tuic://",
    ];
    message
        .lines()
        .map(|line| {
            PROXY_SCHEMES
                .iter()
                .filter_map(|scheme| line.find(scheme))
                .min()
                .map_or_else(
                    || line.to_string(),
                    |index| format!("{}[redacted proxy URL]", &line[..index]),
                )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) async fn load_config_plane(
    state: &AppState,
    locale: Locale,
) -> Result<ConfigPlane, ApiError> {
    let (mut groups, routing_rules, routing_fallback) =
        load_published_or_legacy_routing(state, locale).await?;
    let latency: std::collections::HashMap<String, chaos_store::LatencyResult> =
        chaos_store::list_latency_results(&state.pool)
            .await?
            .into_iter()
            .map(|result| (result.node_id.clone(), result))
            .collect();
    filter_dead_group_members(&mut groups, &latency);
    let dns_upstreams = chaos_store::list_dns_upstreams(&state.pool).await?;
    let dns_rules = chaos_store::list_dns_rules(&state.pool).await?;
    let dns_hosts = chaos_store::list_dns_hosts(&state.pool).await?;
    let dns_fallback = chaos_store::get_meta(&state.pool, chaos_store::META_DNS_FALLBACK)
        .await?
        .unwrap_or_else(|| "alidns".into());

    Ok(ConfigPlane {
        groups,
        routing_rules,
        routing_fallback,
        dns_upstreams: dns_upstreams
            .into_iter()
            .map(|u| DnsUpstreamForConfig {
                name: u.name,
                address: u.address,
            })
            .collect(),
        dns_rules: dns_rules
            .into_iter()
            .map(|r| DnsRuleForConfig {
                expression: r.expression,
                upstream: r.upstream,
                enabled: r.enabled != 0,
            })
            .collect(),
        dns_fallback,
        dns_hosts: dns_hosts
            .into_iter()
            .map(|h| DnsHostForConfig {
                pattern: h.pattern,
                ip: h.ip,
                ttl: h
                    .ttl
                    .clamp(1, chaos_core::dns_hosts::MAX_DNS_HOST_TTL as i64)
                    as u32,
                enabled: h.enabled != 0,
            })
            .collect(),
        dns_hosts_addr: Some(state.dns_hosts_addr.clone()),
    })
}

/// Leave group members with a failed latest health test out of the rendered
/// config while the group still has a healthy member.
///
/// dae starts freshly loaded dialers optimistically with zero sorting latency
/// and only marks a dead one unavailable after repeated health checks. Under
/// `min_moving_avg` that dead member wins every new connection for minutes
/// after each apply, so the proxy and the post-apply probe fail. Unknown
/// members are kept, and a group with no healthy member is left unchanged so
/// the real failure stays visible instead of silently rewriting the graph.
fn filter_dead_group_members(
    groups: &mut [GroupForConfig],
    latency: &std::collections::HashMap<String, chaos_store::LatencyResult>,
) {
    for group in groups {
        if group.members.len() < 2 {
            continue;
        }
        let has_healthy = group.members.iter().any(|member| {
            latency
                .get(&member.node_id)
                .is_some_and(|result| result.alive != 0)
        });
        if !has_healthy {
            continue;
        }
        let before = group.members.len();
        group.members.retain(|member| {
            latency
                .get(&member.node_id)
                .is_none_or(|result| result.alive != 0)
        });
        if group.members.len() != before {
            tracing::warn!(
                group = %group.name,
                removed = before - group.members.len(),
                "skipping dead group members while rendering dae config"
            );
        }
    }
}

/// Compile the last published V2 graph on every apply. Drafts and mutable
/// legacy tables are not active runtime configuration after V2 is initialized.
async fn load_published_or_legacy_routing(
    state: &AppState,
    locale: Locale,
) -> Result<(Vec<GroupForConfig>, Vec<RoutingRuleForConfig>, String), ApiError> {
    let Some(published) = load_published_graph(state, locale).await? else {
        return load_legacy_config_plane(state).await;
    };
    let PublishedGraph {
        raw,
        document,
        compiled,
        groups,
    } = published;
    let published_groups = match groups {
        Some(groups) => groups,
        None => recover_legacy_v2_plan(state, raw, &document, &compiled, locale).await?,
    };
    let node_ids: std::collections::HashSet<String> = chaos_store::list_nodes(&state.pool)
        .await?
        .into_iter()
        .map(|node| node.id)
        .collect();
    let mut groups = Vec::with_capacity(published_groups.len());
    for group in published_groups {
        if group.members.is_empty() || group.members.iter().any(|(id, _)| !node_ids.contains(id)) {
            return Err(ApiError::coded(
                axum::http::StatusCode::CONFLICT,
                "orchestration_stale",
                locale,
            ));
        }
        groups.push(GroupForConfig {
            name: group.name,
            policy: group.policy,
            filter_tag: None,
            members: group
                .members
                .into_iter()
                .map(|(node_id, weight)| GroupMemberForConfig {
                    node_id,
                    weight: u32::try_from(weight.clamp(1, 99)).unwrap_or(1),
                })
                .collect(),
        });
    }
    let rules = compiled
        .conditions
        .into_iter()
        .map(|route| RoutingRuleForConfig {
            expression: route.condition,
            outbound: route.outbound,
            enabled: true,
        })
        .collect();
    Ok((groups, rules, compiled.fallback))
}

pub(crate) struct PublishedGraph {
    raw: String,
    pub(crate) document: OrchestrationDocument,
    pub(crate) compiled: CompiledRouting,
    groups: Option<Vec<chaos_store::PublishedGroup>>,
}

/// Shared by Apply and read models. Only Apply may reconstruct and persist a
/// missing expanded plan for databases published before that plan was stored.
pub(crate) async fn load_published_graph(
    state: &AppState,
    locale: Locale,
) -> Result<Option<PublishedGraph>, ApiError> {
    let (raw, groups) = if let Some(raw) =
        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_PLAN).await?
    {
        let plan: chaos_store::PublishedOrchestrationPlan =
            serde_json::from_str(&raw).map_err(|error| {
                tracing::error!(%error, "invalid published orchestration plan");
                ApiError::conflict("orchestration_document_unreadable", locale)
            })?;
        (plan.document, Some(plan.groups))
    } else if chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_V2_INITIALIZED)
        .await?
        .as_deref()
        == Some("true")
    {
        let raw = chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW)
            .await?
            .ok_or_else(|| ApiError::conflict("orchestration_not_published", locale))?;
        (raw, None)
    } else {
        // Older profile activation could populate FLOW without publishing.
        // Only an initialized config plane can recover a pre-plan publication.
        return Ok(None);
    };
    let (document, compiled) = compile_published_document(&raw, locale)?;
    Ok(Some(PublishedGraph {
        raw,
        document,
        compiled,
        groups,
    }))
}

pub(crate) fn compile_published_document(
    raw: &str,
    locale: Locale,
) -> Result<(OrchestrationDocument, CompiledRouting), ApiError> {
    let document = super::orchestration::read_persisted_document(raw, "published", locale)?;
    let compiled = document.compile().map_err(|report| {
        tracing::error!(issues = ?report.issues, "published orchestration no longer compiles");
        ApiError::conflict("orchestration_invalid", locale)
    })?;
    Ok((document, compiled))
}

async fn load_legacy_config_plane(
    state: &AppState,
) -> Result<(Vec<GroupForConfig>, Vec<RoutingRuleForConfig>, String), ApiError> {
    let groups = chaos_store::list_groups(&state.pool).await?;
    let all_members = chaos_store::list_all_group_members(&state.pool).await?;
    let mut members_by_group: std::collections::HashMap<String, Vec<GroupMemberForConfig>> =
        std::collections::HashMap::new();
    for member in all_members {
        members_by_group
            .entry(member.group_id)
            .or_default()
            .push(GroupMemberForConfig {
                node_id: member.node_id,
                weight: u32::try_from(member.weight.max(1)).unwrap_or(1),
            });
    }
    let groups = groups
        .into_iter()
        .map(|group| GroupForConfig {
            members: members_by_group.remove(&group.id).unwrap_or_default(),
            name: group.name,
            policy: group.policy,
            filter_tag: group.filter_tag,
        })
        .collect();
    let rules = chaos_store::list_routing_rules(&state.pool)
        .await?
        .into_iter()
        .map(|rule| RoutingRuleForConfig {
            expression: rule.expression,
            outbound: rule.outbound,
            enabled: rule.enabled != 0,
        })
        .collect();
    let fallback = chaos_store::get_meta(&state.pool, chaos_store::META_ROUTING_FALLBACK)
        .await?
        .unwrap_or_else(|| "proxy".into());
    Ok((groups, rules, fallback))
}

async fn recover_legacy_v2_plan(
    state: &AppState,
    raw_document: String,
    document: &OrchestrationDocument,
    compiled: &CompiledRouting,
    locale: Locale,
) -> Result<Vec<chaos_store::PublishedGroup>, ApiError> {
    let groups = chaos_store::list_groups(&state.pool).await?;
    let members = chaos_store::list_all_group_members(&state.pool).await?;
    let mut members_by_group: std::collections::HashMap<String, Vec<(String, i64)>> =
        std::collections::HashMap::new();
    for member in members {
        members_by_group
            .entry(member.group_id)
            .or_default()
            .push((member.node_id, member.weight.clamp(1, 99)));
    }
    let group_by_id: std::collections::HashMap<_, _> = groups
        .into_iter()
        .map(|group| (group.id.clone(), group))
        .collect();
    let mut published_groups = Vec::new();
    for node in document
        .nodes
        .iter()
        .filter(|node| node.kind == chaos_core::orchestration::FlowNodeKind::NodeGroup)
    {
        let runtime_id = node.data.runtime_group_id.as_deref().ok_or_else(|| {
            ApiError::coded(
                axum::http::StatusCode::CONFLICT,
                "orchestration_stale",
                locale,
            )
        })?;
        let group = group_by_id.get(runtime_id).ok_or_else(|| {
            ApiError::coded(
                axum::http::StatusCode::CONFLICT,
                "orchestration_stale",
                locale,
            )
        })?;
        let members = members_by_group
            .get(runtime_id)
            .cloned()
            .unwrap_or_default();
        if members.is_empty() {
            return Err(ApiError::coded(
                axum::http::StatusCode::CONFLICT,
                "orchestration_stale",
                locale,
            ));
        }
        published_groups.push(chaos_store::PublishedGroup {
            node_id: node.id.clone(),
            id: runtime_id.to_string(),
            name: node.data.name.trim().to_string(),
            policy: node.data.policy.trim().to_string(),
            members,
        });
        let _ = group;
    }
    let plan = chaos_store::PublishedOrchestrationPlan {
        document: raw_document,
        groups: published_groups,
        routing: compiled
            .conditions
            .iter()
            .map(|route| chaos_store::PublishedRoutingRule {
                expression: route.condition.clone(),
                outbound: route.outbound.clone(),
            })
            .collect(),
    };
    let serialized =
        serde_json::to_string(&plan).map_err(|error| ApiError::internal_logged(locale, error))?;
    chaos_store::set_meta(
        &state.pool,
        chaos_store::META_ORCHESTRATION_PLAN,
        &serialized,
    )
    .await?;
    Ok(plan.groups)
}

/// Hot-reload the running dae process without re-rendering config.
///
/// Useful when the config file was already written (e.g. by a profile switch)
/// and only a reload signal is needed.
async fn reload_runtime(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
) -> Result<Json<ApplyResponse>, ApiError> {
    let _runtime_guard = state.runtime_lock.lock().await;
    let mgr = manager_or_missing(locale)?;
    let config_path = mgr.config_path();
    if !config_path.is_file() {
        return Err(ApiError::bad_request("no_config_to_reload", locale));
    }
    let outcome = mgr
        .hot_reload()
        .await
        .map_err(|e| map_dae_reload_error(locale, &e.to_string()))?;
    if let ReloadOutcome::Rejected(detail) = &outcome {
        // The daemon is still serving the file that is already on disk, so there
        // is nothing to roll back — only the refusal to report.
        return Err(dae_reload_not_applied(locale, detail));
    }
    let reload_method = match outcome {
        ReloadOutcome::Hot => "hot",
        ReloadOutcome::ColdStart => "cold_start",
        ReloadOutcome::ColdFallback => "cold",
        ReloadOutcome::Rejected(_) => "rejected",
    };

    // Same post-reload verification as apply. There is no previous-config
    // backup here because the file was not changed, so a failure is reported
    // (and the daemon left running) rather than rolled back.
    let health_check = if dataplane_verification_enabled() {
        let report = probe_dataplane().await;
        if !report.ok {
            return Err(ApiError::new(
                axum::http::StatusCode::BAD_GATEWAY,
                "dataplane_verify_failed",
                report
                    .error
                    .clone()
                    .unwrap_or_else(|| "dataplane health check failed".to_string()),
            ));
        }
        Some(report)
    } else {
        None
    };

    Ok(Json(ApplyResponse {
        ok: true,
        running: mgr.is_running(),
        config_path: config_path.display().to_string(),
        nodes: 0,
        needs_republish: false,
        data_plane: chaos_dae::DATA_PLANE_KIND,
        reload_method,
        health_check,
    }))
}

// ---------------------------------------------------------------------------
// Logs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct LogsQuery {
    /// Number of trailing lines to return (default 100, max 5000).
    #[serde(default = "default_log_lines")]
    pub lines: usize,
}

fn default_log_lines() -> usize {
    100
}

#[derive(Debug, Serialize)]
pub struct LogsResponse {
    pub path: String,
    pub exists: bool,
    pub lines: Vec<String>,
}

/// Return the last N lines of dae.log (redacted).
async fn get_logs(
    _user: AuthUser,
    Query(params): Query<LogsQuery>,
) -> Result<Json<LogsResponse>, ApiError> {
    let work_dir = dae_work_dir();
    let log_path = work_dir.join("dae.log");
    if !log_path.is_file() {
        return Ok(Json(LogsResponse {
            path: log_path.display().to_string(),
            exists: false,
            lines: vec![],
        }));
    }
    let lines = params.lines.clamp(1, 5000);
    let tail: Vec<String> = read_log_tail(&log_path, lines)
        .await
        .unwrap_or_default()
        .iter()
        .map(|l| redact_runtime_detail(l))
        .collect();
    Ok(Json(LogsResponse {
        path: log_path.display().to_string(),
        exists: true,
        lines: tail,
    }))
}

/// Read at most the last `max_lines` lines of a log file.
///
/// Only a trailing byte window is read and decoded, so the cost of this call
/// tracks the number of lines requested rather than the total size of the log
/// (which grows by tens of megabytes a day on a busy data plane). The window
/// is capped in [`chaos_core::logtail`].
///
/// Returns `None` when the file is missing or unreadable.
async fn read_log_tail(path: &std::path::Path, max_lines: usize) -> Option<Vec<String>> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let len = file.metadata().await.ok()?.len();
    let window = chaos_core::logtail::tail_window_bytes(max_lines);
    let start = len.saturating_sub(window);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).await.ok()?;
    }
    let mut buf = Vec::with_capacity(window.min(len) as usize);
    file.read_to_end(&mut buf).await.ok()?;
    Some(chaos_core::logtail::tail_lines_from_bytes(
        &buf,
        max_lines,
        start > 0,
    ))
}

/// How long to wait for the daemon to log its reload verdict.
const RELOAD_LOG_SETTLE_MS: u64 = 250;
/// Upper bound on the log bytes inspected for a reload verdict.
const RELOAD_LOG_WINDOW_BYTES: u64 = 256 * 1024;

/// Current size of the dae log, or 0 when it does not exist yet.
async fn log_size(path: &std::path::Path) -> u64 {
    tokio::fs::metadata(path)
        .await
        .map(|meta| meta.len())
        .unwrap_or(0)
}

/// Text appended to `path` after `offset`, capped for runaway logs.
async fn read_log_since(path: &std::path::Path, offset: u64, max_bytes: u64) -> String {
    let Ok(mut file) = tokio::fs::File::open(path).await else {
        return String::new();
    };
    if file.seek(SeekFrom::Start(offset)).await.is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    let _ = file.take(max_bytes).read_to_end(&mut buf).await;
    String::from_utf8_lossy(&buf).into_owned()
}

/// The daemon's reason for refusing a staged reload, if it refused one.
///
/// `dae reload <pid>` exits 0 in this case — the daemon logs
/// "Failed to prepare staged reload; keeping current generation active" and
/// keeps serving the previous generation — so the log line is the only signal
/// that the config on disk was never adopted. The newest reload verdict in the
/// window decides, which keeps a stale failure from poisoning a later success.
fn staged_reload_failure(appended: &str) -> Option<String> {
    for line in appended.lines().rev() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("failed to prepare staged reload")
            || lower.contains("keeping current generation active")
        {
            return Some(line.trim().to_string());
        }
        if lower.contains("reload: finished")
            || lower.contains("reload: retiring old control plane")
        {
            return None;
        }
    }
    None
}

/// Identity of the log file, used to notice truncation or replacement.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FileStamp {
    len: u64,
    dev: u64,
    ino: u64,
}

impl FileStamp {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        Self {
            len: meta.len(),
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }

    /// True when both stamps describe the same inode, i.e. the path still
    /// refers to the file we already have open (as opposed to a replacement
    /// written by a rotation or a fresh `File::create`).
    fn same_file(&self, other: &Self) -> bool {
        self.dev == other.dev && self.ino == other.ino
    }
}

/// Open the log and stamp it. `from_end` seeks past existing content, which is
/// what a live tail wants on first attach; a re-open after truncation instead
/// reads the fresh content from byte zero.
async fn open_log_reader(
    path: &std::path::Path,
    from_end: bool,
) -> Option<(BufReader<tokio::fs::File>, FileStamp)> {
    let file = tokio::fs::File::open(path).await.ok()?;
    let stamp = FileStamp::from_metadata(&file.metadata().await.ok()?);
    let mut reader = BufReader::new(file);
    if from_end {
        let _ = reader.seek(SeekFrom::End(0)).await;
    }
    Some((reader, stamp))
}

/// SSE stream that tails dae.log in real time.
async fn stream_logs(_user: AuthUser) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let work_dir = dae_work_dir();
    let log_path = work_dir.join("dae.log");

    let stream = async_stream::stream! {
        // Open the file (or wait for it to appear), tailing from the end.
        let (mut reader, mut stamp) = loop {
            match open_log_reader(&log_path, true).await {
                Some(pair) => break pair,
                None => {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            }
        };
        let mut line_buf = String::new();
        loop {
            line_buf.clear();
            match reader.read_line(&mut line_buf).await {
                Ok(0) => {
                    // EOF. The file can be replaced under us — chaos rotates
                    // `dae.log` once it passes the rotation threshold, and an
                    // operator may move it aside — which leaves this handle
                    // positioned past the new end of file, so `read_line` would
                    // then return 0 forever and the stream would silently stop
                    // delivering lines right when a restart makes them
                    // interesting. So detect truncation/replacement and
                    // re-attach.
                    let position = reader.stream_position().await.unwrap_or(0);
                    let replaced = match tokio::fs::metadata(&log_path).await {
                        Ok(meta) => {
                            let current = FileStamp::from_metadata(&meta);
                            !current.same_file(&stamp) || current.len < position
                        }
                        // Removed: keep polling until it comes back.
                        Err(_) => false,
                    };
                    if replaced {
                        if let Some((next_reader, next_stamp)) =
                            open_log_reader(&log_path, false).await
                        {
                            reader = next_reader;
                            stamp = next_stamp;
                            continue;
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                Ok(_) => {
                    let redacted = redact_runtime_detail(line_buf.trim_end());
                    yield Ok(Event::default().data(redacted));
                }
                Err(_) => break,
            }
        }
    };

    Sse::new(stream)
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticsResponse {
    pub kernel_version: String,
    pub kernel_ok: bool,
    /// True when the kernel is >= 6.6, where TC `bpf_sk_assign()` supports
    /// `SO_REUSEPORT` tproxy listeners (older 6.1 vendor kernels return
    /// `-ESOCKTNOSUPPORT` with stock dae v2.x).
    pub kernel_bpf_sk_assign_ok: bool,
    pub ebpf_supported: bool,
    pub cgroup2_mounted: bool,
    pub bpf_fs_mounted: bool,
    pub ip_forward: bool,
    /// Value of `net.ipv4.conf.default.rp_filter`; values != 0 can cause
    /// `dae0peer` inside `daens` to drop proxied IPv4 packets on older kernels.
    pub default_rp_filter: Option<i32>,
    /// Active dae0 virtual link driver (`"netkit"` or `"veth"`), when running.
    pub dataplane_mode: Option<String>,
    pub interfaces: Vec<String>,
    pub dae_binary_version: Option<String>,
    pub permissions: DiagnosticsPermissions,
    pub virtualization: Option<String>,
    pub compat: DiagnosticsCompat,
    /// Read-only NIC offload state for non-loopback interfaces. Used to surface
    /// the KVM/virtio + checksum/GSO corruption hazard without auto-changing it.
    pub offloads: Vec<InterfaceOffload>,
    /// True when a virtualized NIC still has risky offloads enabled.
    pub offload_warning: bool,
    /// One copyable command for the physical host fallback.
    pub host_command: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticsCompat {
    pub tcp_relay_offload_disabled: bool,
    pub quic_go_gso_disabled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct InterfaceOffload {
    pub name: String,
    pub tx_checksum_ip_generic: Option<bool>,
    pub tso: Option<bool>,
    pub gso: Option<bool>,
    pub gro: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct OffloadFixResponse {
    /// True when no risky offload remains on interfaces that chaos can control.
    pub ok: bool,
    pub changed: Vec<String>,
    pub failed: Vec<String>,
    pub diagnostics: DiagnosticsResponse,
    /// A single command for the physical host. A guest cannot reliably change
    /// the host NIC, so this is always returned as the final fallback.
    pub host_command: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticsPermissions {
    pub root: bool,
    pub cap_net_admin: bool,
    pub cap_bpf: bool,
}

/// Diagnostics fork `ethtool` once per interface plus `dae version`, and the
/// console fetches them on page load, so a short TTL keeps a polling UI from
/// re-running those probes on every request.
const DIAGNOSTICS_TTL: std::time::Duration = std::time::Duration::from_secs(15);

static DIAGNOSTICS_CACHE: std::sync::LazyLock<
    std::sync::Mutex<Option<(std::time::Instant, DiagnosticsResponse)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// Check system environment for dae requirements.
async fn get_diagnostics(
    user: ExternalUser,
    RequestLocale(locale): RequestLocale,
) -> Result<Json<DiagnosticsResponse>, ApiError> {
    // The scope exists in the key UI, so honour it here instead of rejecting
    // every API-key caller with `invalid_token`: `AuthUser` only decodes JWTs,
    // which made `diagnostics:read` a scope that could be granted and never used.
    user.require_scope("diagnostics:read", locale)?;
    Ok(Json(
        read_diagnostics_within(DIAGNOSTICS_TTL, locale).await?,
    ))
}

/// Run the diagnostics probes on a blocking thread, reusing a result younger
/// than `max_age` when one is cached. A zero `max_age` forces a fresh probe.
async fn read_diagnostics_within(
    max_age: std::time::Duration,
    locale: Locale,
) -> Result<DiagnosticsResponse, ApiError> {
    if !max_age.is_zero() {
        let cached = DIAGNOSTICS_CACHE
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        if let Some((stamp, diagnostics)) = cached {
            if stamp.elapsed() < max_age {
                return Ok(diagnostics);
            }
        }
    }

    let fresh = tokio::task::spawn_blocking(read_diagnostics)
        .await
        .map_err(|error| {
            ApiError::internal_logged(locale, format!("diagnostics task failed: {error}"))
        })?;
    if let Ok(mut guard) = DIAGNOSTICS_CACHE.lock() {
        *guard = Some((std::time::Instant::now(), fresh.clone()));
    }
    Ok(fresh)
}

fn read_diagnostics() -> DiagnosticsResponse {
    let kernel_version = read_kernel_version();
    let kernel_ok = check_kernel_version(&kernel_version);
    let kernel_bpf_sk_assign_ok = check_kernel_at_least(&kernel_version, 6, 6);
    let ebpf_supported = kernel_ok; // eBPF requires kernel >= 5.17
    let cgroup2_mounted = std::path::Path::new("/sys/fs/cgroup/cgroup.controllers").exists();
    let bpf_fs_mounted = std::path::Path::new("/sys/fs/bpf").is_dir();
    let ip_forward = read_ip_forward();
    let default_rp_filter = read_default_rp_filter();
    let dataplane_mode = read_dataplane_mode();
    let interfaces = list_interfaces();
    let dae_binary_version = read_dae_version();
    let permissions = check_permissions();
    let virtualization = detect_virtualization();
    let compat = read_compat_flags();
    let offloads = read_interface_offloads(&interfaces);
    let offload_warning = has_offload_warning(virtualization.as_deref(), &offloads);

    DiagnosticsResponse {
        kernel_version,
        kernel_ok,
        kernel_bpf_sk_assign_ok,
        ebpf_supported,
        cgroup2_mounted,
        bpf_fs_mounted,
        ip_forward,
        default_rp_filter,
        dataplane_mode,
        interfaces,
        dae_binary_version,
        permissions,
        virtualization,
        compat,
        offloads,
        offload_warning,
        host_command: host_offload_command(),
    }
}

fn has_offload_warning(virtualization: Option<&str>, offloads: &[InterfaceOffload]) -> bool {
    virtualization.is_some()
        && offloads.iter().any(|o| {
            is_physical_nic(&o.name)
                && (o.tx_checksum_ip_generic.unwrap_or(false)
                    || o.tso.unwrap_or(false)
                    || o.gso.unwrap_or(false)
                    || o.gro.unwrap_or(false))
        })
}

/// Try to disable risky offloads on the current machine. In a VM this changes
/// the guest vNIC only; the returned host command is still needed when the
/// warning persists because the physical NIC belongs to the host.
async fn fix_offloads(_admin: AdminUser) -> Result<Json<OffloadFixResponse>, ApiError> {
    // Both the probes and the `ethtool -K` calls fork processes, so run them
    // off the async worker threads.
    let (changed, failed) = tokio::task::spawn_blocking(disable_risky_offloads)
        .await
        .map_err(|error| {
            ApiError::internal_logged(Locale::En, format!("offload fix task failed: {error}"))
        })?;

    // Force a fresh probe: a cached result would still describe the pre-fix NIC.
    let diagnostics = read_diagnostics_within(std::time::Duration::ZERO, Locale::En).await?;
    let host_command = diagnostics.host_command.clone();
    let ok = !diagnostics.offload_warning;
    Ok(Json(OffloadFixResponse {
        ok,
        changed,
        failed,
        diagnostics,
        host_command,
    }))
}

/// Disable the risky offloads on every physical NIC. Returns the interfaces
/// that changed and the ones that failed.
fn disable_risky_offloads() -> (Vec<String>, Vec<String>) {
    let before = read_diagnostics();
    let candidates: Vec<String> = before
        .offloads
        .iter()
        .filter(|o| {
            is_physical_nic(&o.name)
                && (o.tx_checksum_ip_generic.unwrap_or(false)
                    || o.tso.unwrap_or(false)
                    || o.gso.unwrap_or(false)
                    || o.gro.unwrap_or(false))
        })
        .map(|o| o.name.clone())
        .collect();

    let mut changed = Vec::new();
    let mut failed = Vec::new();
    for name in candidates {
        let result = std::process::Command::new("ethtool")
            .args([
                "-K",
                &name,
                "tx-checksum-ip-generic",
                "off",
                "tso",
                "off",
                "gso",
                "off",
                "gro",
                "off",
            ])
            .output();
        match result {
            Ok(output) if output.status.success() => changed.push(name),
            Ok(output) => {
                tracing::warn!(interface = %name, stderr = %String::from_utf8_lossy(&output.stderr), "failed to disable NIC offloads");
                failed.push(name);
            }
            Err(err) => {
                tracing::warn!(interface = %name, error = %err, "failed to execute ethtool");
                failed.push(name);
            }
        }
    }
    (changed, failed)
}

fn host_offload_command() -> String {
    "iface=$(ip -o route show default | awk 'NR==1{print $5}'); sudo ethtool -K \"$iface\" tx-checksum-ip-generic off tso off gso off gro off".to_string()
}

/// Best-effort virtualization detection ("kvm", "vmware", etc.) or `None` on
/// bare metal / when it cannot be determined.
fn detect_virtualization() -> Option<String> {
    if let Ok(value) = std::fs::read_to_string("/sys/class/dmi/id/sys_vendor") {
        let value = value.trim().to_ascii_lowercase();
        if value.contains("qemu") || value.contains("bochs") {
            return Some("kvm".to_string());
        }
        if value.contains("vmware") {
            return Some("vmware".to_string());
        }
        if value.contains("microsoft") {
            return Some("hyper-v".to_string());
        }
        if value.contains("innotek") || value.contains("virtualbox") {
            return Some("virtualbox".to_string());
        }
        if value.contains("amazon") || value.contains("google") || value.contains("digitalocean") {
            return Some("cloud-virt".to_string());
        }
    }
    if std::path::Path::new("/sys/devices/virtual/dmi/id/product_name").exists() {
        if let Ok(value) = std::fs::read_to_string("/sys/devices/virtual/dmi/id/product_name") {
            let value = value.trim().to_ascii_lowercase();
            if value.contains("kvm") || value.contains("qemu") || value.contains("virtual") {
                return Some("kvm".to_string());
            }
        }
    }
    // Virtio net devices strongly imply a KVM guest.
    if std::path::Path::new("/sys/bus/virtio").exists() {
        return Some("kvm".to_string());
    }
    None
}

fn read_compat_flags() -> DiagnosticsCompat {
    let disabled = |key: &str| match std::env::var(key) {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        ),
        Err(_) => {
            // Fall back to the CHAOS_ override namespace used by the manager.
            match std::env::var(format!("CHAOS_{key}")) {
                Ok(value) => {
                    matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes"
                    )
                }
                Err(_) => false,
            }
        }
    };
    DiagnosticsCompat {
        tcp_relay_offload_disabled: disabled("DAE_DISABLE_TCP_RELAY_OFFLOAD"),
        quic_go_gso_disabled: disabled("QUIC_GO_DISABLE_GSO"),
    }
}

fn read_interface_offloads(interfaces: &[String]) -> Vec<InterfaceOffload> {
    let mut out = Vec::new();
    for name in interfaces {
        let output = match std::process::Command::new("ethtool")
            .args(["-k", name])
            .output()
        {
            Ok(output) if output.status.success() => output,
            _ => continue,
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let get = |key: &str| -> Option<bool> {
            let needle = format!("{key}:");
            for line in stdout.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix(&needle) {
                    let rest = rest.trim();
                    return Some(rest.starts_with("on"));
                }
            }
            None
        };
        out.push(InterfaceOffload {
            name: name.clone(),
            tx_checksum_ip_generic: get("tx-checksum-ip-generic"),
            tso: get("tcp-segmentation-offload"),
            gso: get("generic-segmentation-offload"),
            gro: get("generic-receive-offload"),
        });
    }
    out
}

fn read_kernel_version() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// dae requires kernel >= 5.17 for eBPF features.
fn check_kernel_version(version: &str) -> bool {
    check_kernel_at_least(version, 5, 17)
}

fn check_kernel_at_least(version: &str, min_major: u32, min_minor: u32) -> bool {
    let parts: Vec<u32> = version
        .split('.')
        .take(2)
        .filter_map(|p| p.parse().ok())
        .collect();
    match parts.as_slice() {
        [major, minor] => *major > min_major || (*major == min_major && *minor >= min_minor),
        [major] => *major > min_major,
        _ => false,
    }
}

fn read_ip_forward() -> bool {
    std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward")
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
}

fn read_default_rp_filter() -> Option<i32> {
    std::fs::read_to_string("/proc/sys/net/ipv4/conf/default/rp_filter")
        .ok()
        .and_then(|v| v.trim().parse().ok())
}

fn read_dataplane_mode() -> Option<String> {
    if !std::path::Path::new("/sys/class/net/dae0").exists() {
        return None;
    }
    let output = std::process::Command::new("ethtool")
        .args(["-i", "dae0"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_ethtool_driver(&String::from_utf8_lossy(&output.stdout))
}

fn parse_ethtool_driver(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        if let Some(rest) = line.trim().strip_prefix("driver:") {
            let driver = rest.trim();
            if !driver.is_empty() {
                return Some(driver.to_string());
            }
        }
    }
    None
}

fn list_interfaces() -> Vec<String> {
    std::fs::read_dir("/sys/class/net")
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|name| name != "lo")
                .collect()
        })
        .unwrap_or_default()
}

/// Whether an interface looks like a physical NIC whose offload settings can
/// corrupt dae's userspace relay. Excludes dae-created virtual interfaces
/// (`dae0`, `chaos`), loopback, bridges, bonds, tunnels, and the `docker`/
/// `veth`/`br-` devices that have no real NIC checksum path.
fn is_physical_nic(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("ens")
        || lower.starts_with("enp")
        || lower.starts_with("enx")
        || lower.starts_with("end")
        || lower.starts_with("eth")
        || lower.starts_with("eno")
    {
        // A matching /sys device symlink confirms a backing PCI/physical device.
        let path = format!("/sys/class/net/{name}/device");
        return std::path::Path::new(&path).exists();
    }
    false
}

fn read_dae_version() -> Option<String> {
    let bin = resolve_dae_bin()?;
    let output = std::process::Command::new(&bin)
        .arg("version")
        .output()
        .ok()?;
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        // dae version output is like "dae version v0.2.2" or just "v0.2.2"
        stdout.lines().next().map(|l| l.trim().to_string())
    } else {
        None
    }
}

fn check_permissions() -> DiagnosticsPermissions {
    let root = running_as_root();
    // Check capabilities by reading /proc/self/status
    let (cap_net_admin, cap_bpf) = read_capabilities();
    DiagnosticsPermissions {
        root,
        cap_net_admin: root || cap_net_admin,
        cap_bpf: root || cap_bpf,
    }
}

/// Whether this process runs as uid 0.
fn running_as_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

fn read_capabilities() -> (bool, bool) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let mut cap_net_admin = false;
    let mut cap_bpf = false;
    for line in status.lines() {
        if let Some(caps) = line.strip_prefix("CapEff:") {
            if let Ok(cap_hex) = u64::from_str_radix(caps.trim(), 16) {
                // CAP_NET_ADMIN = 12, CAP_BPF = 39
                cap_net_admin = (cap_hex >> 12) & 1 == 1;
                cap_bpf = (cap_hex >> 39) & 1 == 1;
            }
            break;
        }
    }
    (cap_net_admin, cap_bpf)
}

// ---------------------------------------------------------------------------
// Connections (parsed from dae.log)
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct ConnectionsResponse {
    pub connections: Vec<chaos_core::traffic::ActiveConnection>,
}

/// Return active connections parsed from recent dae.log entries.
async fn get_connections(_user: AuthUser) -> Json<ConnectionsResponse> {
    let work_dir = dae_work_dir();
    let log_path = work_dir.join("dae.log");

    // Only the newest lines are needed; read a bounded tail rather than the
    // whole (unbounded, tens-of-megabytes) log.
    let Some(lines) = read_log_tail(&log_path, 500).await else {
        return Json(ConnectionsResponse {
            connections: Vec::new(),
        });
    };

    // Parse recent log lines for connection events
    let mut connections: Vec<chaos_core::traffic::ActiveConnection> = Vec::new();

    for line in lines.iter() {
        if let Some(entry) = chaos_core::traffic::parse_dae_log_line(line) {
            if let Some(conn) = entry.connection {
                if conn.action == chaos_core::traffic::ConnectionAction::Open {
                    connections.push(chaos_core::traffic::ActiveConnection {
                        id: format!("{}-{}", conn.source, conn.destination),
                        source: conn.source,
                        destination: conn.destination,
                        outbound: conn.outbound,
                        protocol: conn.protocol,
                        started_at: entry.timestamp,
                        duration_secs: 0,
                        bytes_up: 0,
                        bytes_down: 0,
                    });
                }
            }
        }
    }

    // Keep the most recent 100. The lines arrive oldest-first, so trimming
    // from the front is what actually discards the stale entries — truncating
    // the tail kept the oldest connections and dropped the newest.
    if connections.len() > 100 {
        let excess = connections.len() - 100;
        connections.drain(..excess);
    }
    Json(ConnectionsResponse { connections })
}

pub fn runtime_router() -> Router<AppState> {
    Router::new()
        .route("/runtime", get(get_runtime))
        .route("/runtime/apply", post(apply_runtime))
        .route("/runtime/reload", post(reload_runtime))
        .route("/runtime/logs", get(get_logs))
        .route("/runtime/logs/stream", get(stream_logs))
        .route("/runtime/diagnostics", get(get_diagnostics))
        .route("/runtime/diagnostics/offloads/fix", post(fix_offloads))
        .route("/runtime/connections", get(get_connections))
        .route("/runtime/geoip/update", post(update_geoip_data))
        .route("/runtime/geosite/update", post(update_geosite_data))
        .route("/runtime/stop", post(stop_runtime))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use crate::auth::{auth_router, issue_token, issue_token_role};

    async fn state() -> AppState {
        let pool = chaos_store::connect("sqlite::memory:").await.unwrap();
        chaos_store::migrate(&pool).await.unwrap();
        AppState::new(pool, "test-secret-key-for-jwt-hs256".to_string())
    }

    async fn test_app() -> (axum::Router, AppState) {
        let pool = chaos_store::connect("sqlite::memory:").await.unwrap();
        chaos_store::migrate(&pool).await.unwrap();
        for (id, username, role) in [("u1", "admin", "admin"), ("u2", "viewer", "user")] {
            sqlx::query(
                "INSERT INTO users (id, username, password_hash, created_at, role) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(username)
            .bind("test-hash")
            .bind("now")
            .bind(role)
            .execute(&pool)
            .await
            .unwrap();
        }
        let state = AppState::new(pool, "test-secret-key-for-jwt-hs256".to_string());
        let app = axum::Router::new()
            .nest("/api/v1/auth", auth_router())
            .nest(
                "/api/v1",
                runtime_router().merge(crate::routes::routing::routing_router()),
            )
            .with_state(state.clone());
        (app, state)
    }

    async fn json_body(res: axum::response::Response) -> serde_json::Value {
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// A restore swaps the database file under the live pool; every read after that
    /// answers from the previous inode. Applying then renders the pre-restore graph
    /// into `config.dae` and pushes it to the data plane, undoing the restore.
    #[tokio::test]
    async fn apply_after_a_database_restore_requires_a_restart() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        state.mark_database_replaced();

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/runtime/apply")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        assert_eq!(
            json_body(res).await["error"]["code"],
            "database_restart_required"
        );
    }

    #[tokio::test]
    async fn apply_rejects_non_admin() {
        let (app, state) = test_app().await;
        let token = issue_token_role("u2", "viewer", "user", &state.jwt_secret).unwrap();
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/runtime/apply")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let body = json_body(res).await;
        assert_eq!(body["error"]["code"], "admin_required");
    }

    #[tokio::test]
    async fn stop_rejects_non_admin() {
        let (app, state) = test_app().await;
        let token = issue_token_role("u2", "viewer", "user", &state.jwt_secret).unwrap();
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/runtime/stop")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(json_body(res).await["error"]["code"], "admin_required");
    }

    #[tokio::test]
    async fn get_runtime_allows_non_admin() {
        let (app, state) = test_app().await;
        let token = issue_token_role("u2", "viewer", "user", &state.jwt_secret).unwrap();
        let res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/runtime")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let _ = issue_token("u1", "admin", &state.jwt_secret);
    }

    async fn api_key_token(state: &AppState, scopes: &[&str]) -> String {
        use sha2::{Digest, Sha256};
        let secret = format!("chaos_sk_{}", "b".repeat(64));
        let hash = Sha256::digest(secret.as_bytes());
        chaos_store::create_api_key(
            &state.pool,
            "u1",
            "test",
            &secret[..17],
            &hex::encode(hash),
            &serde_json::to_string(&scopes).unwrap(),
        )
        .await
        .unwrap();
        secret
    }

    /// `diagnostics:read` is offered in the key UI, so the endpoint has to accept
    /// an API key that carries it. It used to extract `AuthUser` (JWT only) and
    /// answer every API-key caller `401 invalid_token`.
    #[tokio::test]
    async fn diagnostics_accepts_a_key_with_the_diagnostics_scope() {
        let (app, state) = test_app().await;
        let key = api_key_token(&state, &["diagnostics:read"]).await;
        let res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/runtime/diagnostics")
                    .header("authorization", format!("Bearer {key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = json_body(res).await;
        assert!(body.get("kernel_version").is_some());
    }

    #[tokio::test]
    async fn diagnostics_rejects_a_key_without_the_diagnostics_scope() {
        let (app, state) = test_app().await;
        let key = api_key_token(&state, &["orchestration:read"]).await;
        let res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/runtime/diagnostics")
                    .header("authorization", format!("Bearer {key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let body = json_body(res).await;
        assert_eq!(body["error"]["code"], "api_key_scope_required");
    }

    #[tokio::test]
    async fn apply_plane_recompiles_the_published_document() {
        let state = state().await;
        let document = r#"{"version":2,"nodes":[{"id":"direct","type":"builtin","position":{"x":0,"y":0},"data":{"builtin":"direct"}}],"edges":[],"viewport":{"x":0,"y":0,"zoom":1}}"#;
        let plan = chaos_store::PublishedOrchestrationPlan {
            document: document.to_string(),
            groups: vec![],
            // A stale cache must not be consumed by Apply.
            routing: vec![chaos_store::PublishedRoutingRule {
                expression: "domain(suffix: stale.example)".into(),
                outbound: "block".into(),
            }],
        };
        chaos_store::publish_orchestration_v2(&state.pool, &plan)
            .await
            .unwrap();

        let (groups, rules, fallback) = load_published_or_legacy_routing(&state, Locale::En)
            .await
            .unwrap();
        assert!(groups.is_empty());
        assert!(rules.is_empty());
        assert_eq!(fallback, "direct");
    }

    #[tokio::test]
    async fn apply_and_routing_share_published_graph_validation() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        let mut direct = OrchestrationDocument::default();
        direct
            .nodes
            .retain(|node| node.kind != chaos_core::orchestration::FlowNodeKind::NodeGroup);
        let complete = serde_json::to_string(&direct).unwrap();
        direct.edges.clear();
        let incomplete = serde_json::to_string(&direct).unwrap();
        for (document, expected) in [
            (r#"{"version":99}"#, Some("unsupported_version")),
            (
                r#"{"version":5,"nodes":[{"id":"x","type":"teleport_rule","position":{"x":0,"y":0}}],"edges":[]}"#,
                Some("orchestration_document_unreadable"),
            ),
            ("{}", Some("orchestration_document_unreadable")),
            (
                r#"{"version":2,"nodes":[],"edges":[]}"#,
                Some("orchestration_document_unreadable"),
            ),
            (&incomplete, Some("orchestration_invalid")),
            (&complete, None),
        ] {
            let plan = chaos_store::PublishedOrchestrationPlan {
                document: document.to_string(),
                groups: vec![],
                routing: vec![],
            };
            chaos_store::publish_orchestration_v2(&state.pool, &plan)
                .await
                .unwrap();
            // Exercise both the plan path and the pre-plan V2 recovery path.
            for has_plan in [true, false] {
                if !has_plan {
                    chaos_store::delete_meta(&state.pool, chaos_store::META_ORCHESTRATION_PLAN)
                        .await
                        .unwrap();
                }
                let res = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri("/api/v1/routing")
                            .header("authorization", format!("Bearer {token}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = res.status();
                let body = json_body(res).await;
                if !has_plan {
                    assert!(
                        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_PLAN)
                            .await
                            .unwrap()
                            .is_none(),
                        "GET must not write a plan"
                    );
                }
                let runtime = load_published_or_legacy_routing(&state, Locale::En).await;
                if let Some(code) = expected {
                    assert_eq!(status, StatusCode::CONFLICT, "document: {document}: {body}");
                    assert_eq!(body["error"]["code"], code);
                    let error = runtime.unwrap_err();
                    assert_eq!(error.status, status);
                    assert_eq!(error.code, code);
                } else {
                    assert_eq!(status, StatusCode::OK);
                    assert_eq!(body["fallback"], "direct");
                    assert_eq!(body["rules"], serde_json::json!([]));
                    let (groups, rules, fallback) = runtime.unwrap();
                    assert!(groups.is_empty() && rules.is_empty());
                    assert_eq!(fallback, "direct");
                }
            }
        }
    }

    #[tokio::test]
    async fn apply_plane_does_not_promote_an_unmarked_flow_to_a_publication() {
        let state = state().await;
        // Old profile activation wrote to this key even on installations still
        // using legacy routing. It must not silently become the applied graph.
        chaos_store::set_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW, "{}")
            .await
            .unwrap();
        let (_, rules, fallback) = load_published_or_legacy_routing(&state, Locale::En)
            .await
            .unwrap();
        assert!(!rules.is_empty());
        assert_eq!(fallback, "proxy");
    }

    #[tokio::test]
    async fn apply_plane_rejects_missing_published_members() {
        let state = state().await;
        let document = r#"{"version":2,"nodes":[{"id":"group","type":"node_group","position":{"x":0,"y":0},"data":{"name":"proxy","policy":"min_moving_avg","sources":[{"kind":"node","id":"missing","weight":1}],"runtime_group_id":"runtime-group"}},{"id":"direct","type":"builtin","position":{"x":0,"y":0},"data":{"builtin":"direct"}}],"edges":[],"viewport":{"x":0,"y":0,"zoom":1}}"#;
        let plan = chaos_store::PublishedOrchestrationPlan {
            document: document.to_string(),
            groups: vec![chaos_store::PublishedGroup {
                node_id: "group".into(),
                id: "runtime-group".into(),
                name: "proxy".into(),
                policy: "min_moving_avg".into(),
                members: vec![("missing".into(), 1)],
            }],
            routing: vec![],
        };
        chaos_store::publish_orchestration_v2(&state.pool, &plan)
            .await
            .unwrap();

        let error = load_published_or_legacy_routing(&state, Locale::En)
            .await
            .unwrap_err();
        assert_eq!(error.code, "orchestration_stale");
    }

    #[test]
    fn verification_enabled_defaults_true_and_honors_disable() {
        let prev = std::env::var("CHAOS_VERIFY_DATAPLANE").ok();
        std::env::remove_var("CHAOS_VERIFY_DATAPLANE");
        assert!(dataplane_verification_enabled());
        std::env::set_var("CHAOS_VERIFY_DATAPLANE", "0");
        assert!(!dataplane_verification_enabled());
        std::env::set_var("CHAOS_VERIFY_DATAPLANE", "false");
        assert!(!dataplane_verification_enabled());
        std::env::set_var("CHAOS_VERIFY_DATAPLANE", "1");
        assert!(dataplane_verification_enabled());
        match prev {
            Some(v) => std::env::set_var("CHAOS_VERIFY_DATAPLANE", v),
            None => std::env::remove_var("CHAOS_VERIFY_DATAPLANE"),
        }
    }

    #[test]
    fn dead_group_members_are_filtered_only_when_a_healthy_member_exists() {
        let member = |id: &str| GroupMemberForConfig {
            node_id: id.into(),
            weight: 1,
        };
        let result = |id: &str, alive: i64| {
            (
                id.to_string(),
                chaos_store::LatencyResult {
                    node_id: id.into(),
                    latency_ms: None,
                    alive,
                    tested_at: "now".into(),
                    message: None,
                },
            )
        };
        let group = |name: &str, members: Vec<GroupMemberForConfig>| GroupForConfig {
            name: name.into(),
            policy: "min_moving_avg".into(),
            filter_tag: None,
            members,
        };
        let mut groups = vec![
            group(
                "proxy",
                vec![member("live"), member("dead"), member("unknown")],
            ),
            group("single", vec![member("dead")]),
            group("all_dead", vec![member("dead"), member("dead2")]),
        ];
        let latency = std::collections::HashMap::from([
            result("live", 1),
            result("dead", 0),
            result("dead2", 0),
        ]);

        filter_dead_group_members(&mut groups, &latency);

        let ids = |index: usize| -> Vec<String> {
            groups[index]
                .members
                .iter()
                .map(|member| member.node_id.clone())
                .collect()
        };
        assert_eq!(ids(0), ["live", "unknown"]);
        assert_eq!(ids(1), ["dead"]);
        assert_eq!(ids(2), ["dead", "dead2"]);
    }

    #[test]
    fn probe_report_ok_threshold() {
        // Sanity-check the constants so tuning doesn't silently make the
        // probe impossible to satisfy or trivially pass.
        const {
            assert!(HEALTH_PROBE_REQUIRED_OK >= 1);
            assert!(HEALTH_PROBE_REQUIRED_OK <= HEALTH_PROBE_ATTEMPTS);
        }
        assert!(!HEALTH_PROBE_TARGETS.is_empty());
        // Each attempt targets a URL; ensure all are HTTP so TLS corruption
        // surfaces as a transport error we can classify, and IP literals so a
        // broken DNS upstream cannot fail the data plane check by itself.
        for target in HEALTH_PROBE_TARGETS {
            assert!(
                target.starts_with("http://"),
                "target must be plain HTTP: {target}"
            );
            let host = target
                .trim_start_matches("http://")
                .split('/')
                .next()
                .unwrap_or_default();
            assert!(
                host.chars().all(|c| c.is_ascii_digit() || c == '.'),
                "target must use an IP literal: {target}"
            );
        }
    }

    #[test]
    fn kernel_version_thresholds_detect_ebpf_and_bpf_sk_assign_support() {
        assert!(!check_kernel_version("5.15.0"));
        assert!(check_kernel_version("5.17.0"));
        assert!(check_kernel_version("6.1.115-vendor-rk35xx"));
        assert!(!check_kernel_at_least("6.1.115-vendor-rk35xx", 6, 6));
        assert!(check_kernel_at_least("6.6.0", 6, 6));
        assert!(check_kernel_at_least("7.3.8-edge-rockchip64", 6, 6));
    }

    #[test]
    fn parse_ethtool_driver_extracts_netkit_or_veth() {
        assert_eq!(
            parse_ethtool_driver("driver: netkit\nversion: 7.3.8\n"),
            Some("netkit".into())
        );
        assert_eq!(
            parse_ethtool_driver("driver: veth\nversion: 1.0\n"),
            Some("veth".into())
        );
        assert_eq!(parse_ethtool_driver("version: 1.0\n"), None);
    }
}
