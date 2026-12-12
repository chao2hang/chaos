//! Self-update: check GitHub releases, install packages, restart, and roll back on failure.

use std::fs;
use std::future::Future;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::auth::AdminUser;
use crate::error::ApiError;
use crate::locale::RequestLocale;
use crate::state::AppState;

use super::backup::{snapshot_database, PrivateDir};

const GITHUB_REPO: &str = "chao2hang/chaos";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const USER_AGENT: &str = "chaos-self-update";

/// Shared clients for the release API / checksums and for the package download.
/// Both were rebuilt per call, discarding the connection pool and TLS cache.
static GITHUB_CLIENT: std::sync::LazyLock<Option<reqwest::Client>> =
    std::sync::LazyLock::new(|| crate::http::build_client(HTTP_TIMEOUT, USER_AGENT));
static DOWNLOAD_CLIENT: std::sync::LazyLock<Option<reqwest::Client>> =
    std::sync::LazyLock::new(|| crate::http::build_client(DOWNLOAD_TIMEOUT, USER_AGENT));
const UPDATE_DIR: &str = "/var/lib/chaos/updates";
pub(super) const STATUS_FILE: &str = "/var/lib/chaos/update-status.json";
const SERVICE_NAME: &str = "chaos.service";
const UPDATE_UNIT: &str = "chaos-self-update.service";

#[derive(Debug, Clone, Serialize)]
pub struct VersionInfo {
    pub current: String,
    pub latest: Option<String>,
    pub update_available: bool,
    pub release_url: Option<String>,
    pub download_url: Option<String>,
    pub asset_name: Option<String>,
    pub dae_version: Option<String>,
    /// Non-empty when the update check could not reach GitHub. Present so the
    /// UI can show "version unknown / check unavailable" instead of an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub phase: String,
    pub target_version: Option<String>,
    pub message: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

impl Default for UpdateStatus {
    fn default() -> Self {
        Self {
            phase: "idle".into(),
            target_version: None,
            message: None,
            started_at: None,
            finished_at: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CheckUpdateResponse {
    pub version: VersionInfo,
    pub status: UpdateStatus,
}

#[derive(Debug, Deserialize, Default)]
pub struct ApplyUpdateRequest {
    #[serde(default)]
    pub component: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ApplyUpdateResponse {
    pub ok: bool,
    pub message: String,
    pub restart_required: bool,
    pub status: UpdateStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

/// Last successful release check, cached on disk so a transient GitHub outage
/// (or a firewall/GFW blocking api.github.com) degrades to stale data instead
/// of a 500.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedRelease {
    fetched_at_unix: u64,
    release: GithubRelease,
}

/// Where the last successful release check is cached. Overridable via
/// `CHAOS_UPDATE_CACHE_FILE` (used by tests).
const UPDATE_CACHE_FILE: &str = "/var/lib/chaos/update-check-cache.json";
/// A cached release older than this is not served.
const UPDATE_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// `CHAOS_DISABLE_RELEASE_CHECK=1` turns off all outbound GitHub release
/// checks (for fully offline / firewalled deployments).
fn release_check_disabled() -> bool {
    matches!(
        std::env::var("CHAOS_DISABLE_RELEASE_CHECK")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    )
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn update_cache_path() -> PathBuf {
    std::env::var_os("CHAOS_UPDATE_CACHE_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(UPDATE_CACHE_FILE))
}

fn write_cached_release(release: &GithubRelease) {
    let cached = CachedRelease {
        fetched_at_unix: unix_now(),
        release: release.clone(),
    };
    let path = update_cache_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&cached) {
        let _ = std::fs::write(path, bytes);
    }
}

/// Read the cached release if it is fresh enough to serve. `None` when absent,
/// stale, or unreadable.
async fn read_cached_release() -> Option<GithubRelease> {
    let (fetched_at_unix, release) = read_cached_release_any_age().await?;
    (unix_now().saturating_sub(fetched_at_unix) <= UPDATE_CACHE_TTL.as_secs()).then_some(release)
}

/// Read the cached release regardless of age, with its fetch timestamp.
///
/// Uses `tokio::fs` rather than `std::fs`: this runs on every `/update/check`
/// poll, which means on a request-handling worker thread. (The matching write
/// still uses `std::fs` because it happens once per refresh, not per request.)
async fn read_cached_release_any_age() -> Option<(u64, GithubRelease)> {
    let raw = tokio::fs::read_to_string(update_cache_path()).await.ok()?;
    let cached: CachedRelease = serde_json::from_str(&raw).ok()?;
    Some((cached.fetched_at_unix, cached.release))
}

pub fn update_router() -> Router<AppState> {
    Router::new()
        .route("/update/check", get(check_update))
        .route("/update/apply", post(apply_update))
        .route("/update/status", get(update_status))
}

/// Query for `/update/check`. The console's explicit "Check for updates"
/// button asks for `force`, because the automatic call on page load serves the
/// cache — without an escape hatch a release published since the last fetch
/// would keep reporting "up to date" for [`UPDATE_CACHE_TTL`].
#[derive(Debug, Deserialize)]
pub struct CheckUpdateQuery {
    /// Accepts `1`/`true`/`yes`/`on` rather than only serde's `true`/`false`,
    /// so a hand-written URL cannot turn the request into a confusing 400.
    #[serde(default, deserialize_with = "deserialize_flag")]
    force: bool,
}

fn deserialize_flag<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let raw = String::deserialize(deserializer)?;
    Ok(matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    ))
}

async fn check_update(
    _user: AdminUser,
    RequestLocale(locale): RequestLocale,
    State(state): State<AppState>,
    Query(query): Query<CheckUpdateQuery>,
) -> Result<Json<CheckUpdateResponse>, ApiError> {
    if release_check_disabled() {
        return Ok(Json(CheckUpdateResponse {
            version: version_info(None, None, (None, None), read_dae_version_offloaded().await),
            status: read_status(&state, locale).await?,
        }));
    }

    // Serve a fresh cached result before calling GitHub: the unauthenticated
    // release API allows only 60 requests per hour per address, and this
    // endpoint is polled from the console. A stale entry is still better than
    // nothing when the network is blocked, so it is the fallback on failure.
    let fresh_cache = if query.force {
        None
    } else {
        read_cached_release().await
    };
    let (latest, error) = match fresh_cache {
        Some(cached) => (Some(cached), None),
        None => match fetch_latest_release(locale).await {
            Ok(release) => {
                write_cached_release(&release);
                (Some(release), None)
            }
            Err(failure) => match read_cached_release_any_age().await {
                Some((_, cached)) => (
                    Some(cached),
                    Some("update check failed; showing cached result".to_string()),
                ),
                None => (None, Some(format!("update check unavailable: {failure}"))),
            },
        },
    };

    Ok(Json(CheckUpdateResponse {
        version: version_info(
            latest.as_ref(),
            error,
            latest
                .as_ref()
                .map(|release| select_asset(&release.assets))
                .unwrap_or((None, None)),
            read_dae_version_offloaded().await,
        ),
        status: read_status(&state, locale).await?,
    }))
}

/// `dae version` forks a process, so keep it off the async worker threads.
/// A failed task only costs the displayed version, so it is logged, not raised.
async fn read_dae_version_offloaded() -> Option<String> {
    match tokio::task::spawn_blocking(read_dae_version).await {
        Ok(version) => version,
        Err(error) => {
            tracing::warn!(%error, "dae version probe task failed");
            None
        }
    }
}

/// Build a `VersionInfo` from an optional fetched release. When `release` is
/// `None` the result reports "version unknown" (no update available).
fn version_info(
    release: Option<&GithubRelease>,
    error: Option<String>,
    (download_url, asset_name): (Option<String>, Option<String>),
    dae_version: Option<String>,
) -> VersionInfo {
    let latest_version =
        release.map(|release| release.tag_name.trim_start_matches('v').to_string());
    VersionInfo {
        current: CURRENT_VERSION.to_string(),
        latest: latest_version.clone(),
        update_available: latest_version
            .as_deref()
            .is_some_and(|version| newer_version(version, CURRENT_VERSION)),
        release_url: release.map(|release| release.html_url.clone()),
        download_url,
        asset_name,
        dae_version,
        error,
    }
}

async fn update_status(
    _user: AdminUser,
    RequestLocale(locale): RequestLocale,
    State(state): State<AppState>,
) -> Result<Json<UpdateStatus>, ApiError> {
    Ok(Json(read_status(&state, locale).await?))
}

async fn apply_update(
    _user: AdminUser,
    RequestLocale(locale): RequestLocale,
    State(state): State<AppState>,
    Json(body): Json<ApplyUpdateRequest>,
) -> Result<Json<ApplyUpdateResponse>, ApiError> {
    if body
        .component
        .as_deref()
        .is_some_and(|c| !c.eq_ignore_ascii_case("chaos"))
    {
        return Err(ApiError::bad_request(
            "unsupported_update_component",
            locale,
        ));
    }
    // Do not strand the status or release the operation lock if the client
    // disconnects while downloading or while handing off to systemd.
    tokio::spawn(start_update(state, body, locale))
        .await
        .map_err(|error| {
            ApiError::internal_logged(locale, format!("update task failed: {error}"))
        })?
}

async fn start_update(
    state: AppState,
    body: ApplyUpdateRequest,
    locale: chaos_i18n::Locale,
) -> Result<Json<ApplyUpdateResponse>, ApiError> {
    // Same lock order as restore. Check for a stale pool only after obtaining
    // the shared operation lock, so restore cannot slip between the two.
    let _operation = state
        .update_lock
        .try_lock()
        .map_err(|_| ApiError::conflict("update_in_progress", locale))?;
    if state.database_replaced() {
        return Err(ApiError::conflict("database_restart_required", locale));
    }
    if !cfg!(target_os = "linux") || !systemd_available() {
        return Err(ApiError::bad_request("update_requires_systemd", locale));
    }
    require_idle_status(Path::new(STATUS_FILE), locale, update_unit_idle).await?;

    let release = fetch_latest_release(locale).await?;
    let latest_version = release.tag_name.trim_start_matches('v').to_string();
    let target = body.version.unwrap_or_else(|| latest_version.clone());
    if !target.is_empty() && target != latest_version {
        return Err(ApiError::bad_request("update_version_not_found", locale));
    }
    if !newer_version(&target, CURRENT_VERSION) {
        return Err(ApiError::bad_request("update_not_available", locale));
    }

    let (download_url, asset_name) = match select_asset(&release.assets) {
        (Some(url), Some(name)) => (url, name),
        _ => return Err(ApiError::bad_request("update_asset_not_found", locale)),
    };
    let checksum_url = select_checksum(&release.assets);
    let mut status = UpdateStatus {
        phase: "downloading".into(),
        target_version: Some(target.clone()),
        message: Some(format!("Downloading {asset_name}")),
        started_at: Some(chaos_store::now_rfc3339()),
        finished_at: None,
    };
    write_status(Path::new(STATUS_FILE), &status)
        .map_err(|error| ApiError::internal_logged(locale, error))?;

    let result = async {
        fs::create_dir_all(UPDATE_DIR)
            .map_err(|error| format!("create update directory: {error}"))?;
        let mut attempt = PrivateDir::new(Path::new(UPDATE_DIR), "attempt-")
            .map_err(|error| format!("create update attempt: {error}"))?;
        // No path or shell source is derived from release asset names.
        let package = attempt.path().join("package.deb");
        download_file(&download_url, &package).await?;
        if let Some(url) = checksum_url {
            verify_checksum(&package, &asset_name, &url).await?;
        }

        let _runtime = state.runtime_lock.lock().await;
        let db = prepare_update_snapshot(&state.pool, attempt.path()).await?;
        let script = attempt.path().join("apply-update.sh");
        fs::write(&script, UPDATE_SCRIPT)
            .map_err(|error| format!("write update helper: {error}"))?;
        let target_json = serde_json::to_string(&target).map_err(|error| error.to_string())?;
        let start_json =
            serde_json::to_string(&status.started_at).map_err(|error| error.to_string())?;
        write_helper_inputs(attempt.path(), db.as_deref(), &target_json, &start_json)?;
        status.phase = "installing".into();
        status.message = Some("Installing update and restarting service".into());
        write_status(Path::new(STATUS_FILE), &status)?;
        spawn_update_service(&script, attempt.path()).await?;
        // The helper now owns these files. Keep them if installation/rollback
        // fails so an operator can recover manually.
        attempt.keep();
        Ok::<_, String>(())
    }
    .await;

    if let Err(error) = result {
        status.phase = "failed".into();
        status.message = Some(error.clone());
        status.finished_at = Some(chaos_store::now_rfc3339());
        write_status(Path::new(STATUS_FILE), &status)
            .map_err(|err| ApiError::internal_logged(locale, err))?;
        return Err(ApiError::internal_logged(locale, error));
    }

    Ok(Json(ApplyUpdateResponse {
        ok: true,
        message: "Update started; chaos will restart shortly.".into(),
        restart_required: true,
        status,
    }))
}

async fn fetch_latest_release(locale: chaos_i18n::Locale) -> Result<GithubRelease, ApiError> {
    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let Some(client) = &*GITHUB_CLIENT else {
        return Err(ApiError::update_check_failed(
            locale,
            "http client unavailable".to_string(),
        ));
    };
    let response = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|err| ApiError::update_check_failed(locale, format!("fetch release: {err}")))?;
    if !response.status().is_success() {
        return Err(ApiError::update_check_failed(
            locale,
            format!("GitHub release API returned {}", response.status()),
        ));
    }
    response
        .json()
        .await
        .map_err(|err| ApiError::update_check_failed(locale, format!("parse release: {err}")))
}

fn select_asset(assets: &[GithubAsset]) -> (Option<String>, Option<String>) {
    let wanted = match std::env::consts::ARCH {
        "x86_64" => "_amd64.deb",
        "aarch64" => "_arm64.deb",
        other => {
            tracing::warn!(arch = other, "unsupported self-update architecture");
            return (None, None);
        }
    };
    assets
        .iter()
        .find(|a| a.name.ends_with(wanted))
        .map(|a| (Some(a.browser_download_url.clone()), Some(a.name.clone())))
        .unwrap_or((None, None))
}

fn select_checksum(assets: &[GithubAsset]) -> Option<String> {
    assets
        .iter()
        .find(|a| a.name == "SHA256SUMS")
        .map(|a| a.browser_download_url.clone())
}

async fn verify_checksum(path: &Path, asset_name: &str, url: &str) -> Result<(), String> {
    let Some(client) = &*GITHUB_CLIENT else {
        return Err("http client unavailable".into());
    };
    let body = client
        .get(url)
        .send()
        .await
        .map_err(|err| format!("download checksums: {err}"))?
        .text()
        .await
        .map_err(|err| format!("read checksums: {err}"))?;
    let expected = parse_checksum_line(&body, asset_name)
        .ok_or_else(|| format!("checksum missing for {asset_name}"))?;

    let bytes = tokio::fs::read(path)
        .await
        .map_err(|err| format!("read package: {err}"))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        return Err(format!(
            "checksum mismatch for {asset_name}: expected {expected}, got {actual}"
        ));
    }
    Ok(())
}

fn parse_checksum_line(body: &str, asset_name: &str) -> Option<String> {
    body.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let digest = parts.next()?;
        let file = parts.next()?.trim_start_matches('*');
        (file == asset_name).then_some(digest.to_ascii_lowercase())
    })
}

fn newer_version(candidate: &str, current: &str) -> bool {
    parse_version(candidate)
        .zip(parse_version(current))
        .map(|(c, cur)| c > cur)
        .unwrap_or(false)
}

fn parse_version(version: &str) -> Option<(u64, u64, u64)> {
    let core = version
        .trim()
        .trim_start_matches('v')
        .split(['-', '+'])
        .next()
        .unwrap_or(version);
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

/// Stream the package to `dest` instead of buffering it: the .deb is tens of
/// megabytes, and holding a second copy in memory while the first is written
/// only adds peak RSS pressure on a small host.
async fn download_file(url: &str, dest: &Path) -> Result<(), String> {
    let Some(client) = &*DOWNLOAD_CLIENT else {
        return Err("http client unavailable".into());
    };
    match stream_to_file(client, url, dest).await {
        Ok(()) => Ok(()),
        Err(error) => {
            // A truncated .deb must not be left behind: the install step would
            // find a file of plausible size, and only the checksum (computed
            // later, from the same directory) would catch it.
            let _ = tokio::fs::remove_file(dest).await;
            Err(error)
        }
    }
}

async fn stream_to_file(client: &reqwest::Client, url: &str, dest: &Path) -> Result<(), String> {
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|err| format!("download package: {err}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "download package failed: HTTP {}",
            response.status()
        ));
    }

    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|err| format!("create {}: {err}", dest.display()))?;
    let mut written: u64 = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| format!("read package: {err}"))?
    {
        file.write_all(&chunk)
            .await
            .map_err(|err| format!("write package: {err}"))?;
        written += u64::try_from(chunk.len()).unwrap_or(u64::MAX);
    }
    file.flush()
        .await
        .map_err(|err| format!("flush package: {err}"))?;
    if written < 1024 {
        return Err("downloaded package is too small".into());
    }
    Ok(())
}

async fn load_status(path: &Path) -> io::Result<UpdateStatus> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(UpdateStatus::default()),
        Err(error) => Err(error),
    }
}

impl UpdateStatus {
    fn is_idle(&self) -> bool {
        matches!(
            self.phase.as_str(),
            "idle" | "failed" | "rolled_back" | "completed"
        )
    }

    fn is_in_progress(&self) -> bool {
        matches!(
            self.phase.as_str(),
            "downloading" | "installing" | "restarting" | "verifying"
        )
    }
}

async fn read_status(
    state: &AppState,
    locale: chaos_i18n::Locale,
) -> Result<UpdateStatus, ApiError> {
    let path = Path::new(STATUS_FILE);
    let status = load_status(path).await.map_err(|error| {
        ApiError::internal_logged(locale, format!("read update status: {error}"))
    })?;
    if !status.is_in_progress() {
        return Ok(status);
    }
    let Ok(_operation) = state.update_lock.try_lock() else {
        return Ok(status);
    };
    reconcile_status(path, update_unit_idle)
        .await
        .map_err(|error| ApiError::internal_logged(locale, error))
}

pub(super) async fn require_idle_status<F: Future<Output = bool>>(
    path: &Path,
    locale: chaos_i18n::Locale,
    unit_idle: impl FnOnce() -> F,
) -> Result<(), ApiError> {
    let status = reconcile_status(path, unit_idle)
        .await
        .map_err(|error| ApiError::internal_logged(locale, error))?;
    if !status.is_idle() {
        return Err(ApiError::conflict("update_in_progress", locale));
    }
    Ok(())
}

// The caller holds update_lock, so only the systemd helper could still own an in-progress status.
async fn reconcile_status<F: Future<Output = bool>>(
    path: &Path,
    unit_idle: impl FnOnce() -> F,
) -> Result<UpdateStatus, String> {
    let mut status = load_status(path)
        .await
        .map_err(|error| format!("read update status: {error}"))?;
    if status.is_in_progress() && unit_idle().await {
        let current = load_status(path)
            .await
            .map_err(|error| format!("re-read update status: {error}"))?;
        if current != status {
            return Ok(current);
        }
        status.phase = "failed".into();
        status.message =
            Some("Previous update was interrupted; no update service is running.".into());
        status.finished_at = Some(chaos_store::now_rfc3339());
        write_status(path, &status)?;
    }
    Ok(status)
}

pub(super) fn write_status(path: &Path, status: &UpdateStatus) -> Result<(), String> {
    let write = || -> io::Result<()> {
        let parent = path.parent().expect("status file has a parent");
        fs::create_dir_all(parent)?;
        let stage = PrivateDir::new(parent, ".update-status-")?;
        let tmp = stage.path().join("status.json");
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        serde_json::to_writer(&mut file, status)?;
        file.sync_all()?;
        fs::rename(tmp, path)?;
        fs::File::open(parent)?.sync_all()
    };
    write().map_err(|error| format!("persist update status: {error}"))
}

/// A file-backed database always requires its own successful snapshot. The
/// caller must not launch systemd if resolving, creating or securing it fails.
async fn prepare_update_snapshot(
    pool: &sqlx::SqlitePool,
    attempt: &Path,
) -> Result<Option<PathBuf>, String> {
    let db = chaos_store::database_file(pool)
        .await
        .map_err(|error| format!("{error:#}"))?;
    if db.is_some() {
        snapshot_database(pool, &attempt.join("pre-update.db")).await?;
    }
    Ok(db)
}

fn systemd_available() -> bool {
    Path::new("/usr/bin/systemd-run").is_file() && Path::new("/usr/bin/systemctl").is_file()
}

pub(super) async fn update_unit_idle() -> bool {
    let mut command = tokio::process::Command::new("/usr/bin/systemctl");
    command
        .args([
            "--system",
            "show",
            "-p",
            "ActiveState",
            "-p",
            "Job",
            UPDATE_UNIT,
        ])
        .kill_on_drop(true);
    let result = tokio::time::timeout(Duration::from_secs(3), command.output()).await;
    match result {
        Ok(Ok(output)) if output.status.success() => {
            inactive_update_unit(&String::from_utf8_lossy(&output.stdout))
        }
        _ => false,
    }
}

fn inactive_update_unit(status: &str) -> bool {
    status.lines().any(|line| line == "Job=")
        && status
            .lines()
            .any(|line| matches!(line, "ActiveState=inactive" | "ActiveState=failed"))
}

// systemd can expand `$` in ExecStart arguments (and Debian 12 predates
// --expand-environment=no). Pass only fixed and generated safe arguments;
// the helper reads these values as data, never as shell source.
fn write_helper_inputs(
    attempt: &Path,
    db: Option<&Path>,
    target_json: &str,
    start_json: &str,
) -> Result<(), String> {
    let mut db_path = db
        .map(|path| path.as_os_str().as_bytes().to_vec())
        .unwrap_or_default();
    // Trailing sentinel preserves even trailing newlines in shell command substitution.
    db_path.push(b'.');
    fs::write(attempt.join("database-path"), db_path)
        .and_then(|()| fs::write(attempt.join("target.json"), target_json))
        .and_then(|()| fs::write(attempt.join("started.json"), start_json))
        .map_err(|error| format!("write update helper inputs: {error}"))
}

/// Start a service on the system manager, not a process/session/scope in
/// chaos.service's cgroup. The *old* package's prerm stops chaos.service.
/// Do not wait for the helper to finish, only for systemd to start it.
async fn spawn_update_service(script: &Path, attempt: &Path) -> Result<(), String> {
    let output = tokio::process::Command::new("/usr/bin/systemd-run")
        .arg("--system")
        .arg(format!("--unit={UPDATE_UNIT}"))
        .args(["--collect", "--property=Type=exec", "--", "/bin/sh"])
        .arg(script)
        .arg(attempt)
        .arg(STATUS_FILE)
        .arg(SERVICE_NAME)
        .arg("/usr/lib/chaos")
        .arg("/usr/share/chaos/web")
        .output()
        .await
        .map_err(|error| format!("launch update service: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "launch update service: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

const UPDATE_SCRIPT: &str = r#"#!/bin/sh
set -eu
umask 077
ATTEMPT=$1
STATUS_FILE=$2
SERVICE=$3
PKG_DIR=$4
WEB_DIR=$5
DB_PATH=''
TARGET_JSON=null
START_JSON=null
DEB="$ATTEMPT/package.deb"
BACKUP_DIR="$ATTEMPT/backup"
DB_SNAPSHOT="$ATTEMPT/pre-update.db"
DB_STAGE=''
FINAL_PHASE=failed
FINAL_MESSAGE='Update helper failed; see the systemd journal'

write_status() {
  # Only fixed strings and already encoded JSON go into this document. The
  # temp file is under ATTEMPT, on the same filesystem as the status file.
  printf '{"phase":"%s","target_version":%s,"message":"%s","started_at":%s,"finished_at":%s}\n' \
    "$1" "$TARGET_JSON" "$2" "$START_JSON" "$3" > "$ATTEMPT/status.tmp" &&
    mv -f -- "$ATTEMPT/status.tmp" "$STATUS_FILE"
}

finish() {
  result=$?
  trap - EXIT
  if [ -n "$DB_STAGE" ]; then rm -f -- "$DB_STAGE" || true; fi
  finished=$(date -Iseconds) || finished='unknown'
  if ! write_status "$FINAL_PHASE" "$FINAL_MESSAGE" "\"$finished\""; then
    exit 1
  fi
  if [ "$FINAL_PHASE" = completed ]; then rm -rf -- "$ATTEMPT"; fi
  exit "$result"
}
trap finish EXIT

restore_database() {
  [ -n "$DB_PATH" ] || return 0
  # Stage beside the destination so installation is a same-filesystem rename.
  # Never open the destination or remove its sidecars if copying fails.
  DB_STAGE=$(mktemp -- "${DB_PATH}.rollback.XXXXXXXX") &&
    cat -- "$DB_SNAPSHOT" > "$DB_STAGE" &&
    rm -f -- "$DB_PATH-wal" "$DB_PATH-shm" "$DB_PATH-journal" &&
    mv -fT -- "$DB_STAGE" "$DB_PATH" || return 1
  DB_STAGE=''
}

restore_backup() {
  cp -a -- "$BACKUP_DIR/lib/." "$PKG_DIR/" &&
    rm -rf -- "$WEB_DIR" && cp -a -- "$BACKUP_DIR/web" "$WEB_DIR"
}

rollback() {
  echo "$1; rolling back" >&2
  # Remain busy during rollback, including while the old service starts.
  write_status "restarting" "Rolling back update" null || true
  if ! systemctl stop "$SERVICE"; then
    FINAL_MESSAGE='Rollback could not stop chaos; recovery files retained'
  elif ! restore_backup || ! restore_database; then
    FINAL_MESSAGE='Rollback could not restore files; recovery files retained'
  elif ! systemctl restart "$SERVICE"; then
    FINAL_MESSAGE='Previous files restored, but chaos could not restart'
  else
    FINAL_PHASE=rolled_back
    FINAL_MESSAGE='Update failed; previous version restored and restarted'
  fi
  exit 1
}

DB_PATH=$(cat -- "$ATTEMPT/database-path")
DB_PATH=${DB_PATH%.}
TARGET_JSON=$(cat -- "$ATTEMPT/target.json")
START_JSON=$(cat -- "$ATTEMPT/started.json")
write_status "installing" "Backing up current installation" null
# No package changes before every rollback input is available.
if [ -n "$DB_PATH" ] && ! test -s "$DB_SNAPSHOT"; then
  FINAL_MESSAGE='Required pre-update database snapshot is missing'
  exit 1
fi
mkdir -- "$BACKUP_DIR"
cp -a -- "$PKG_DIR" "$BACKUP_DIR/lib"
cp -a -- "$WEB_DIR" "$BACKUP_DIR/web"

write_status "installing" "Installing package" null
if ! dpkg -i "$DEB"; then
  rollback 'Package installation failed'
fi

# Status writes after dpkg starts are best effort: a status I/O error must
# not skip restart or rollback, and the last durable phase is still busy.
write_status "restarting" "Restarting chaos service" null || true
if ! systemctl restart "$SERVICE"; then
  rollback 'Updated service could not restart'
fi

write_status "verifying" "Waiting for health check" null || true
i=0
while [ "$i" -lt 20 ]; do
  i=$((i + 1))
  sleep 2
  if health=$(curl -fsS --max-time 3 "http://127.0.0.1:2030/api/v1/health" 2>/dev/null); then
    case "$health" in
      *"\"api_version\":$TARGET_JSON"*)
        FINAL_PHASE=completed
        FINAL_MESSAGE='Update completed and health check passed'
        exit 0
        ;;
    esac
  fi
done
rollback 'Updated service failed its health check'
"#;

fn read_dae_version() -> Option<String> {
    let bin = chaos_dae::resolve_dae_bin()?;
    let output = std::process::Command::new(bin)
        .arg("version")
        .output()
        .ok()?;
    if output.status.success() {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .map(|line| line.trim().to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    #[test]
    fn parses_versions() {
        assert_eq!(parse_version("v0.1.4"), Some((0, 1, 4)));
        assert_eq!(parse_version("0.2.0-beta"), Some((0, 2, 0)));
        assert!(newer_version("0.1.5", "0.1.4"));
        assert!(!newer_version("0.1.4", "0.1.4"));
    }

    #[test]
    fn selects_deb_asset_for_architecture() {
        let assets = vec![
            GithubAsset {
                name: "chaos_0.1.4_arm64.deb".into(),
                browser_download_url: "https://example/arm64".into(),
            },
            GithubAsset {
                name: "chaos_0.1.4_amd64.deb".into(),
                browser_download_url: "https://example/amd64".into(),
            },
        ];
        let (url, name) = select_asset(&assets);
        let expected_suffix = match std::env::consts::ARCH {
            "x86_64" => "amd64.deb",
            "aarch64" => "arm64.deb",
            other => panic!("unsupported arch {other}"),
        };
        assert!(name.unwrap().ends_with(expected_suffix));
        assert!(url.unwrap().starts_with("https://example/"));
    }

    #[tokio::test]
    async fn update_snapshot_is_private_per_attempt_and_errors_for_file_databases() {
        use std::os::unix::fs::PermissionsExt;

        let dir = PrivateDir::new(&std::env::temp_dir(), "chaos-update-snapshot-").unwrap();
        let db = dir.path().join("live.db");
        let pool = sqlx::SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&db)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        let first = PrivateDir::new(dir.path(), "attempt-").unwrap();
        let second = PrivateDir::new(dir.path(), "attempt-").unwrap();
        assert_ne!(first.path(), second.path());
        assert_eq!(
            prepare_update_snapshot(&pool, first.path()).await.unwrap(),
            Some(db.canonicalize().unwrap())
        );
        let snapshot = first.path().join("pre-update.db");
        assert_eq!(
            fs::metadata(snapshot).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(first.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let collision = second.path().join("pre-update.db");
        fs::write(&collision, b"stale snapshot").unwrap();
        assert!(prepare_update_snapshot(&pool, second.path()).await.is_err());
        assert_eq!(fs::read(collision).unwrap(), b"stale snapshot");
        pool.close().await;

        let memory = chaos_store::connect("sqlite://ephemeral?mode=memory")
            .await
            .unwrap();
        assert_eq!(
            prepare_update_snapshot(&memory, second.path())
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn corrupt_status_does_not_unlock_update_or_restore() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "chaos-update-status-").unwrap();
        let path = dir.path().join("status.json");
        let locale = chaos_i18n::Locale::En;
        require_idle_status(&path, locale, || std::future::ready(true))
            .await
            .unwrap();
        fs::write(&path, b"{").unwrap();
        assert!(
            require_idle_status(&path, locale, || std::future::ready(true))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn recovers_interrupted_updates_only_when_the_unit_is_idle() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "chaos-interrupted-update-").unwrap();
        let path = dir.path().join("status.json");
        let locale = chaos_i18n::Locale::En;
        for phase in ["downloading", "installing", "restarting", "verifying"] {
            let original = UpdateStatus {
                phase: phase.into(),
                target_version: Some("0.1.27".into()),
                started_at: Some("2026-09-22T00:52:50Z".into()),
                ..Default::default()
            };
            write_status(&path, &original).unwrap();
            let error = require_idle_status(&path, locale, || std::future::ready(false))
                .await
                .unwrap_err();
            assert_eq!(error.code, "update_in_progress");
            assert_eq!(load_status(&path).await.unwrap(), original);

            require_idle_status(&path, locale, || std::future::ready(true))
                .await
                .unwrap();
            let recovered = load_status(&path).await.unwrap();
            assert_eq!(recovered.phase, "failed");
            assert_eq!(recovered.target_version, original.target_version);
            assert_eq!(recovered.started_at, original.started_at);
            assert!(recovered.finished_at.is_some());
        }
    }

    #[tokio::test]
    async fn reconciliation_keeps_the_helpers_final_status() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "chaos-update-finishing-").unwrap();
        let path = dir.path().join("status.json");
        let busy = UpdateStatus {
            phase: "verifying".into(),
            ..Default::default()
        };
        write_status(&path, &busy).unwrap();
        let completed = UpdateStatus {
            phase: "completed".into(),
            ..busy
        };
        let status = reconcile_status(&path, || {
            write_status(&path, &completed).unwrap();
            std::future::ready(true)
        })
        .await
        .unwrap();
        assert_eq!(status, completed);
        assert_eq!(load_status(&path).await.unwrap(), completed);
    }

    #[test]
    fn only_inactive_units_without_jobs_allow_recovery() {
        for state in ["inactive", "failed"] {
            assert!(inactive_update_unit(&format!(
                "ActiveState={state}\nJob=\n"
            )));
        }
        for state in ["active", "activating", "deactivating", "reloading"] {
            assert!(!inactive_update_unit(&format!(
                "ActiveState={state}\nJob=\n"
            )));
        }
        assert!(!inactive_update_unit("ActiveState=inactive\nJob=42\n"));
        assert!(!inactive_update_unit("ActiveState=inactive\n"));
        assert!(!inactive_update_unit("Job=\n"));
    }

    #[test]
    fn update_script_handles_restart_install_and_snapshot_failures_without_live_services() {
        for (scenario, expected_phase) in [
            ("new_restart_fails", "rolled_back"),
            ("dpkg_fails", "rolled_back"),
            ("old_restart_fails", "failed"),
            ("missing_snapshot", "failed"),
            ("health_fails", "rolled_back"),
            ("healthy", "completed"),
        ] {
            let dir = PrivateDir::new(&std::env::temp_dir(), "chaos-update-script-").unwrap();
            let attempt = PrivateDir::new(dir.path(), "attempt-").unwrap();
            let scripts = dir.path().join("scripts");
            let pkg = dir.path().join("package");
            let web = dir.path().join("web");
            let status = dir.path().join("status.json");
            let events = dir.path().join("events");
            // Literal shell metacharacters and a trailing newline must survive
            // the handoff without ever being interpreted as shell code.
            let db = dir.path().join("state $(untrusted) $var %n\n");
            for folder in [&scripts, &pkg, &web] {
                fs::create_dir(folder).unwrap();
            }
            fs::write(pkg.join("api"), b"old api").unwrap();
            fs::write(web.join("index"), b"old web").unwrap();
            fs::write(&db, b"old database").unwrap();
            let mut sidecar = db.as_os_str().to_os_string();
            sidecar.push("-wal");
            let sidecar = PathBuf::from(sidecar);
            let script = attempt.path().join("apply-update.sh");
            fs::write(&script, UPDATE_SCRIPT).unwrap();
            if scenario != "missing_snapshot" {
                fs::write(attempt.path().join("pre-update.db"), b"old database").unwrap();
            }
            write_helper_inputs(
                attempt.path(),
                Some(&db),
                r#""0.2.0""#,
                r#""2026-01-01T00:00:00Z""#,
            )
            .unwrap();
            // Test only the actual shell helper, using fake package/service
            // commands and a temp installation. No real systemd or dpkg calls.
            for (name, body) in [
                (
                    "dpkg",
                    r#"printf 'dpkg\n' >> "$EVENTS"
printf 'new api' > "$PKG/api"
printf 'new web' > "$WEB/index"
printf 'new database' > "$DB"
printf 'stale WAL' > "$DB-wal"
[ "$SCENARIO" != dpkg_fails ]"#,
                ),
                (
                    "systemctl",
                    r#"printf '%s\n' "$1" >> "$EVENTS"
if [ "$1" = restart ]; then
  if [ "$SCENARIO" = old_restart_fails ]; then exit 1; fi
  if [ "$SCENARIO" = new_restart_fails ] && [ "$(cat "$PKG/api")" = 'new api' ]; then exit 1; fi
fi"#,
                ),
                (
                    "curl",
                    r#"[ "$SCENARIO" != health_fails ] || exit 1
printf '{"api_version":"0.2.0"}\n'"#,
                ),
                ("sleep", "exit 0"),
            ] {
                use std::os::unix::fs::PermissionsExt;
                let fake = scripts.join(name);
                fs::write(&fake, format!("#!/bin/sh\n{body}\n")).unwrap();
                fs::set_permissions(fake, fs::Permissions::from_mode(0o700)).unwrap();
            }
            let path = std::env::join_paths(
                std::iter::once(scripts)
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap();
            let result = std::process::Command::new("/bin/sh")
                .arg(script)
                .arg(attempt.path())
                .arg(&status)
                .arg(SERVICE_NAME)
                .arg(&pkg)
                .arg(&web)
                .env("PATH", path)
                .env("EVENTS", &events)
                .env("PKG", &pkg)
                .env("WEB", &web)
                .env("DB", &db)
                .env("SCENARIO", scenario)
                .output()
                .unwrap();
            let status: UpdateStatus = serde_json::from_slice(&fs::read(status).unwrap()).unwrap();
            assert_eq!(status.phase, expected_phase, "{scenario}: {:?}", result);
            assert_eq!(result.status.success(), scenario == "healthy");
            assert_eq!(attempt.path().exists(), scenario != "healthy");
            if scenario == "missing_snapshot" {
                assert!(!events.exists(), "must not invoke dpkg or systemctl");
            } else if scenario == "healthy" {
                assert_eq!(fs::read(&db).unwrap(), b"new database");
            } else {
                assert_eq!(fs::read(&db).unwrap(), b"old database");
                assert_eq!(fs::read(pkg.join("api")).unwrap(), b"old api");
                assert_eq!(fs::read(web.join("index")).unwrap(), b"old web");
                assert!(!sidecar.exists());
                assert!(fs::read_to_string(events)
                    .unwrap()
                    .ends_with("stop\nrestart\n"));
            }
        }
    }

    #[test]
    fn version_comparison_respects_semver_ordering() {
        // Higher patch / minor / major is newer.
        assert!(newer_version("0.1.5", "0.1.4"));
        assert!(newer_version("0.2.0", "0.1.9"));
        assert!(newer_version("1.0.0", "0.9.9"));
        // Equal or older is not newer.
        assert!(!newer_version("0.1.4", "0.1.4"));
        assert!(!newer_version("0.1.3", "0.1.4"));
        // Leading v and pre-release suffixes are tolerated.
        assert!(newer_version("v0.2.0", "0.1.0"));
        assert!(newer_version("0.2.0-rc1", "0.1.0"));
        // Garbage versions never count as newer (fail safe: no update).
        assert!(!newer_version("latest", "0.1.4"));
        assert!(!newer_version("", "0.1.4"));
    }

    #[test]
    fn parse_checksum_line_supports_binary_and_text_modes() {
        let body = "deadbeef  chaos_0.1.5_amd64.deb\ncafebabe *chaos_0.1.5_arm64.deb\n";
        assert_eq!(
            parse_checksum_line(body, "chaos_0.1.5_amd64.deb").as_deref(),
            Some("deadbeef")
        );
        // GNU coreutils prepends '*' for binary mode.
        assert_eq!(
            parse_checksum_line(body, "chaos_0.1.5_arm64.deb").as_deref(),
            Some("cafebabe")
        );
        assert_eq!(parse_checksum_line(body, "missing.deb"), None);
    }

    #[test]
    fn select_checksum_finds_sha256sums_asset() {
        let assets = vec![
            GithubAsset {
                name: "chaos_0.1.5_amd64.deb".into(),
                browser_download_url: "https://example/deb".into(),
            },
            GithubAsset {
                name: "SHA256SUMS".into(),
                browser_download_url: "https://example/sums".into(),
            },
        ];
        assert_eq!(
            select_checksum(&assets).as_deref(),
            Some("https://example/sums")
        );
    }

    /// After `POST /backups/restore` the pre-update database snapshot would be
    /// taken from the previous inode, so a failed update would `cp -a` the
    /// pre-restore data back over the freshly restored database. Refuse until
    /// the process has reconnected.
    #[tokio::test]
    async fn update_apply_after_a_restore_requires_a_restart() {
        let pool = chaos_store::connect("sqlite::memory:").await.unwrap();
        chaos_store::migrate(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at, role) VALUES (?, ?, ?, ?, ?)",
        )
        .bind("u1")
        .bind("admin")
        .bind("test-hash")
        .bind("now")
        .bind("admin")
        .execute(&pool)
        .await
        .unwrap();
        let state = AppState::new(pool, "test-secret-key-for-jwt-hs256".to_string());
        let token = crate::auth::issue_token("u1", "admin", &state.jwt_secret).unwrap();
        state.mark_database_replaced();

        let app = update_router().with_state(state);
        let res = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/update/apply")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::CONFLICT);
    }

    // ------------------------------------------------------------------
    // Update-check degradation: cache + disable switch + version_info
    // ------------------------------------------------------------------

    // Serialize env-mutating tests (set_var/remove_var are global). This is an
    // async-aware lock because some of them await the code under test while
    // holding it; a std guard across an await would be the wrong primitive and
    // trips `clippy::await_holding_lock`.
    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn sample_release() -> GithubRelease {
        GithubRelease {
            tag_name: "v0.2.0".into(),
            html_url: "https://github.com/chao2hang/chaos/releases/tag/v0.2.0".into(),
            assets: vec![
                GithubAsset {
                    name: "chaos_0.2.0_amd64.deb".into(),
                    browser_download_url: "https://example/amd64.deb".into(),
                },
                GithubAsset {
                    name: "SHA256SUMS".into(),
                    browser_download_url: "https://example/SHA256SUMS".into(),
                },
            ],
        }
    }

    fn cache_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("chaos-update-cache-{}", std::process::id()))
    }

    #[tokio::test]
    async fn cached_release_round_trips() {
        let _guard = ENV_LOCK.lock().await;
        let dir = cache_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cache.json");
        std::env::set_var("CHAOS_UPDATE_CACHE_FILE", &path);

        write_cached_release(&sample_release());
        let cached = read_cached_release()
            .await
            .expect("fresh cache should be served");
        assert_eq!(cached.tag_name, "v0.2.0");
        assert_eq!(cached.assets.len(), 2);

        std::env::remove_var("CHAOS_UPDATE_CACHE_FILE");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stale_cache_is_not_served() {
        let _guard = ENV_LOCK.lock().await;
        let dir = cache_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stale.json");
        std::env::set_var("CHAOS_UPDATE_CACHE_FILE", &path);

        let stale = CachedRelease {
            fetched_at_unix: unix_now().saturating_sub(UPDATE_CACHE_TTL.as_secs() + 1),
            release: sample_release(),
        };
        std::fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();
        assert!(read_cached_release().await.is_none());

        std::env::remove_var("CHAOS_UPDATE_CACHE_FILE");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn release_check_disabled_honors_env() {
        let _guard = ENV_LOCK.lock().await;
        for value in ["1", "true", "yes", "TRUE"] {
            std::env::set_var("CHAOS_DISABLE_RELEASE_CHECK", value);
            assert!(release_check_disabled(), "value {value} should disable");
        }
        for value in ["0", "false", ""] {
            std::env::set_var("CHAOS_DISABLE_RELEASE_CHECK", value);
            assert!(
                !release_check_disabled(),
                "value {value:?} should not disable"
            );
        }
        std::env::remove_var("CHAOS_DISABLE_RELEASE_CHECK");
        assert!(!release_check_disabled());
    }

    #[test]
    fn check_update_query_parses_the_force_flag() {
        // `?force=1` is what the console's explicit "Check for updates" button
        // sends; the automatic call omits it and must serve the cache.
        for forced in ["1", "true", "TRUE", "yes", "on"] {
            let uri: axum::http::Uri = format!("/api/v1/update/check?force={forced}")
                .parse()
                .unwrap();
            let Query(query) = Query::<CheckUpdateQuery>::try_from_uri(&uri)
                .unwrap_or_else(|_| panic!("force={forced} should parse"));
            assert!(query.force, "force={forced} should force a live check");
        }

        for plain in ["", "?force=0", "?force=false", "?force=no"] {
            let uri: axum::http::Uri = format!("/api/v1/update/check{plain}").parse().unwrap();
            let Query(query) = Query::<CheckUpdateQuery>::try_from_uri(&uri).unwrap();
            assert!(!query.force, "{plain} should serve the cached result");
        }
    }

    #[test]
    fn version_info_reports_unknown_when_check_fails() {
        let info = version_info(None, Some("network down".into()), (None, None), None);
        assert!(info.latest.is_none());
        assert!(!info.update_available);
        assert_eq!(info.error.as_deref(), Some("network down"));
    }

    #[test]
    fn version_info_reports_update_from_release() {
        let release = sample_release();
        let (url, name) = select_asset(&release.assets);
        let info = version_info(Some(&release), None, (url, name), Some("v0.2.2".into()));
        assert_eq!(info.latest.as_deref(), Some("0.2.0"));
        assert!(info.update_available);
        assert!(info.error.is_none());
        assert_eq!(
            info.download_url.as_deref(),
            Some("https://example/amd64.deb")
        );
        assert_eq!(info.dae_version.as_deref(), Some("v0.2.2"));
    }

    #[tokio::test]
    async fn cached_release_is_served_only_while_fresh() {
        let _guard = ENV_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!("chaos-update-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = dir.join("release.json");
        std::env::set_var("CHAOS_UPDATE_CACHE_FILE", &cache);

        // Nothing cached yet.
        assert!(read_cached_release().await.is_none());
        assert!(read_cached_release_any_age().await.is_none());

        // A just-written entry is served without calling GitHub.
        let release = sample_release();
        write_cached_release(&release);
        assert!(read_cached_release().await.is_some());
        let (fetched_at, cached) = read_cached_release_any_age()
            .await
            .expect("entry written above");
        assert_eq!(cached.tag_name, release.tag_name);
        assert!(unix_now().saturating_sub(fetched_at) < 5);

        // A stale entry is not served as fresh, but remains available as the
        // fallback when the release check fails.
        let stale = CachedRelease {
            fetched_at_unix: unix_now() - UPDATE_CACHE_TTL.as_secs() - 60,
            release,
        };
        std::fs::write(&cache, serde_json::to_vec(&stale).unwrap()).unwrap();
        assert!(read_cached_release().await.is_none());
        assert!(read_cached_release_any_age().await.is_some());

        std::env::remove_var("CHAOS_UPDATE_CACHE_FILE");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
