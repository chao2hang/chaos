//! Backup and restore: create / list / download / restore system backups (admin only).

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use axum::body::{Body, Bytes};
use axum::extract::Path as AxumPath;
use axum::extract::State;
use axum::http::header;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
use sqlx::{Connection, SqlitePool};
use tokio::io::AsyncReadExt;

use crate::auth::AdminUser;
use crate::error::ApiError;
use crate::locale::RequestLocale;
use crate::state::AppState;

#[derive(Debug, Serialize)]
pub struct BackupInfo {
    pub name: String,
    pub path: String,
    pub bytes: u64,
    pub created_at: String,
}

#[derive(Debug, Serialize)]
pub struct ListBackupsResponse {
    pub backups: Vec<BackupInfo>,
}

#[derive(Debug, Serialize)]
pub struct CreateBackupResponse {
    pub backup: BackupInfo,
}

#[derive(Debug, Deserialize)]
pub struct RestoreRequest {
    /// Backup file name under the backup directory (e.g. chaos_backup_….tar.gz).
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct RestoreResponse {
    pub ok: bool,
    pub message: String,
}

fn backup_dir() -> PathBuf {
    std::env::var("CHAOS_BACKUP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("./data/backups"))
}

pub(crate) fn db_path() -> PathBuf {
    std::env::var("CHAOS_DATABASE_URL")
        .ok()
        .and_then(|url| url.strip_prefix("sqlite:").map(String::from))
        .map(|p| p.split('?').next().unwrap_or(&p).to_string())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("./data/chaos.db"))
}

fn dae_work_dir() -> PathBuf {
    std::env::var("CHAOS_DAE_WORK_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("./data/dae"))
}

fn is_safe_backup_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && (name.ends_with(".tar.gz") || name.ends_with(".tgz") || name.ends_with(".tar"))
}

/// Whether `path` is a plain file — not a symlink, not a directory.
///
/// `Path::is_file()` follows symlinks, so a backup archive whose `chaos.db`
/// member is a symlink to `/etc/passwd` passed the old check and the restore
/// copied that file over the live database. A `config.dae` member that is a
/// symlink is worse: `fs::copy` writes through the link and the following
/// `chmod` changes the mode of the target.
fn is_plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_file())
        .unwrap_or(false)
}

/// Reserve a timestamped archive path that no concurrent backup can take.
///
/// The old `%Y%m%d_%H%M%S` name has one-second resolution and `tar -czf`
/// truncates its output, so concurrent `POST /backups` calls (or two calls in
/// the same second) destroyed each other's archives while every response still
/// reported success. The name is now claimed with `create_new`, which is atomic
/// on the filesystem; a loser simply takes the next suffix.
fn reserve_backup_path(dir: &Path) -> std::io::Result<(PathBuf, String)> {
    let now = chrono::Utc::now();
    let stem = now.format("chaos_backup_%Y%m%d_%H%M%S_%9f").to_string();
    let mut n = 1u32;
    loop {
        let name = if n == 1 {
            format!("{stem}.tar.gz")
        } else {
            format!("{stem}_{n}.tar.gz")
        };
        let path = dir.join(&name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok((path, name)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                n += 1;
                if n > 1000 {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
}

/// SQLite's on-disk magic. A restore that replaces `chaos.db` with anything
/// else leaves a service that cannot start: `migrate()` fails with
/// `(code: 26) file is not a database` and systemd restart-loops.
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

fn is_sqlite_database(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 16];
    file.read_exact(&mut header).is_ok() && &header == SQLITE_MAGIC
}

/// Sidecar files SQLite keeps next to the main database. A restore that swaps
/// only `chaos.db` leaves the previous generation's journal/WAL behind, and the
/// next open replays it into the restored file: a hot `-journal` rolls the
/// restore back, and a stale `-wal` resurrects every row written after the
/// backup was taken.
fn remove_sqlite_sidecars(db: &Path) {
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = Path::new(&format!("{}{suffix}", db.display())).to_path_buf();
        if sidecar.is_file() {
            if let Err(error) = std::fs::remove_file(&sidecar) {
                tracing::warn!(path = %sidecar.display(), %error, "failed to remove sqlite sidecar");
            }
        }
    }
}

/// Move the SQLite sidecars of `from` next to `to`, so a rollback copy stays
/// openable with everything that was still sitting in its WAL/journal.
fn move_sqlite_sidecars(from: &Path, to: &Path) {
    for suffix in ["-wal", "-shm", "-journal"] {
        let src = Path::new(&format!("{}{suffix}", from.display())).to_path_buf();
        if !src.is_file() {
            continue;
        }
        let dst = Path::new(&format!("{}{suffix}", to.display())).to_path_buf();
        if let Err(error) = std::fs::rename(&src, &dst) {
            tracing::warn!(from = %src.display(), to = %dst.display(), %error, "failed to move sqlite sidecar");
        }
    }
}

/// Copy `src` over `dest` through a temporary file in the same directory, so a
/// failure never leaves a half-written database/config behind, and a symlink at
/// `dest` is replaced instead of written through.
fn replace_file_atomically(src: &Path, dest: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = dest.with_extension(format!(
        "{}.tmp",
        dest.extension()
            .and_then(|e| e.to_str())
            .unwrap_or("restore")
    ));
    std::fs::copy(src, &tmp)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    std::fs::rename(&tmp, dest)?;
    Ok(())
}

/// List available backups.
async fn list_backups(_admin: AdminUser) -> Result<Json<ListBackupsResponse>, ApiError> {
    let dir = backup_dir();
    let mut backups = Vec::new();

    if dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if !is_safe_backup_name(&name) {
                    continue;
                }
                let metadata = std::fs::metadata(&path).ok();
                backups.push(BackupInfo {
                    name: name.clone(),
                    path: path.display().to_string(),
                    bytes: metadata.as_ref().map(|m| m.len()).unwrap_or(0),
                    created_at: metadata
                        .and_then(|m| m.modified().ok())
                        .map(|t| {
                            chrono::DateTime::<chrono::Utc>::from(t)
                                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                        })
                        .unwrap_or_default(),
                });
            }
        }
    }

    backups.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(Json(ListBackupsResponse { backups }))
}

/// Create a portable archive with relative members: `chaos.db` and optional `config.dae`.
///
/// The database member is produced with `VACUUM INTO` rather than `fs::copy`. A
/// byte copy taken while the service keeps writing can catch a torn page mid
/// checkpoint, and copying the main file alone silently drops every transaction
/// still sitting in the write-ahead log.
async fn create_backup(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
) -> Result<Json<CreateBackupResponse>, ApiError> {
    // The archive pairs a database snapshot with the current `config.dae`. A
    // publish/apply running between those two steps produces an archive whose
    // database says one graph and whose config renders another; restoring it
    // leaves the panel and the data plane disagreeing. Serialize with the
    // lifecycle that writes both.
    let _runtime_lock = state.runtime_lock.lock().await;
    // `VACUUM INTO` still succeeds against the pool after `POST /restore`
    // swapped the file, because it reads the *old* inode: the archive would
    // silently hold the pre-restore database while being named "now". Refuse
    // until the process reconnects.
    if state.database_replaced() {
        return Err(ApiError::conflict("database_restart_required", locale));
    }
    let dir = backup_dir();
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| ApiError::internal_logged(locale, format!("create backup dir: {e}")))?;

    let staging = tempfile_dir(&dir, locale)?;
    if db_path().is_file() {
        let snapshot = staging.join("chaos.db");
        if let Err(error) = snapshot_database(&state.pool, &snapshot).await {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            return Err(ApiError::internal_logged(locale, error));
        }
    }

    let config_path = dae_work_dir().join("config.dae");
    if config_path.is_file() {
        if let Err(error) = tokio::fs::copy(&config_path, staging.join("config.dae")).await {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            return Err(ApiError::internal_logged(
                locale,
                format!("copy config.dae for backup: {error}"),
            ));
        }
    }

    // Gzipping the archive is a blocking call that can take seconds on a large
    // database, so keep it off the async worker threads.
    tokio::task::spawn_blocking(move || archive_backup(&dir, &staging, locale))
        .await
        .map_err(|error| {
            ApiError::internal_logged(locale, format!("backup task failed: {error}"))
        })?
}

/// Write a consistent snapshot of the live database to `dest`.
///
/// Also used by the self-update path: a release that applies a migration and
/// then fails its health check is rolled back to the previous binary, which
/// cannot open the migrated database (`VersionMissing`). The update script
/// therefore needs a pre-upgrade snapshot to restore alongside the binaries.
pub(crate) async fn snapshot_database(pool: &SqlitePool, dest: &Path) -> Result<(), String> {
    // `VACUUM INTO` refuses to overwrite an existing file; the staging directory
    // is freshly created, so `dest` never exists here.
    let path = dest.to_string_lossy().to_string();
    sqlx::query("VACUUM INTO ?")
        .bind(path)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|error| format!("snapshot database: {error}"))
}

fn archive_backup(
    dir: &Path,
    staging: &Path,
    locale: chaos_i18n::Locale,
) -> Result<Json<CreateBackupResponse>, ApiError> {
    let mut members: Vec<String> = Vec::new();
    if staging.join("chaos.db").is_file() {
        members.push("chaos.db".into());
    }
    if staging.join("config.dae").is_file() {
        members.push("config.dae".into());
    }
    if members.is_empty() {
        let _ = std::fs::remove_dir_all(staging);
        return Err(ApiError::bad_request("nothing_to_backup", locale));
    }

    let (backup_path, backup_name) = reserve_backup_path(dir)
        .map_err(|e| ApiError::internal_logged(locale, format!("reserve backup name: {e}")))?;
    let status = std::process::Command::new("tar")
        .arg("-czf")
        .arg(&backup_path)
        .arg("-C")
        .arg(staging)
        .args(&members)
        .status();
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            let _ = std::fs::remove_dir_all(staging);
            let _ = std::fs::remove_file(&backup_path);
            return Err(ApiError::internal_logged(
                locale,
                format!("run tar: {error}"),
            ));
        }
    };

    let _ = std::fs::remove_dir_all(staging);

    if !status.success() {
        let _ = std::fs::remove_file(&backup_path);
        return Err(ApiError::internal_logged(locale, "tar command failed"));
    }

    // The archive contains the user table (Argon2 hashes) and every node link
    // (proxy passwords). The live database is 0600 but `tar` inherited the
    // umask, so on a stock systemd unit (UMask=0022) every backup was 0644 and
    // readable by any local account.
    if let Err(error) =
        std::fs::set_permissions(&backup_path, std::fs::Permissions::from_mode(0o600))
    {
        tracing::warn!(path = %backup_path.display(), %error, "failed to tighten backup archive mode");
    }

    let metadata = std::fs::metadata(&backup_path)
        .map_err(|e| ApiError::internal_logged(locale, format!("stat backup: {e}")))?;

    Ok(Json(CreateBackupResponse {
        backup: BackupInfo {
            name: backup_name,
            path: backup_path.display().to_string(),
            bytes: metadata.len(),
            created_at: chrono::Utc::now().to_rfc3339(),
        },
    }))
}

fn tempfile_dir(parent: &Path, locale: chaos_i18n::Locale) -> Result<PathBuf, ApiError> {
    let name = format!(
        ".staging_{}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    );
    let path = parent.join(name);
    std::fs::create_dir_all(&path)
        .map_err(|e| ApiError::internal_logged(locale, format!("create staging: {e}")))?;
    // The staging copy holds the same password hashes and node credentials as
    // the database; keep it closed to other local accounts.
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
    Ok(path)
}

/// Download a backup archive by safe file name.
async fn download_backup(
    _admin: AdminUser,
    RequestLocale(locale): RequestLocale,
    AxumPath(name): AxumPath<String>,
) -> Result<Response, ApiError> {
    if !is_safe_backup_name(&name) {
        return Err(ApiError::bad_request("invalid_request", locale));
    }
    let path = backup_dir().join(&name);
    if !path.is_file() {
        return Err(ApiError::not_found("not_found", locale));
    }

    // Stream the archive instead of reading it into memory: an archive can be
    // tens of megabytes, and buffering it doubles peak memory for a transfer
    // that is bound by the network anyway.
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|e| ApiError::internal_logged(locale, format!("open backup: {e}")))?;
    let body = Body::from_stream(async_stream::stream! {
        let mut file = file;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match file.read(&mut buf).await {
                Ok(0) => break,
                Ok(read) => yield Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(&buf[..read])),
                Err(error) => {
                    yield Err(error);
                    break;
                }
            }
        }
    });

    Response::builder()
        .header(header::CONTENT_TYPE, "application/gzip")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}\""),
        )
        .body(body)
        .map_err(|e| ApiError::internal_logged(locale, format!("build download response: {e}")))
}

/// Restore DB and/or dae config from a backup archive.
/// Caller should restart chaos-api after restore so SQLite pool reloads the file.
async fn restore_backup(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    Json(body): Json<RestoreRequest>,
) -> Result<Json<RestoreResponse>, ApiError> {
    // A concurrent `Apply` renders `config.dae` from the *current* database and
    // then hot-reloads dae; a restore replacing that file mid-apply would leave
    // the data plane running a config that is no longer on disk. Serialize with
    // the same lock the apply/publish paths use.
    let _runtime_guard = state.runtime_lock.lock().await;
    // `tar -xzf` and the file replacements below are blocking, so run them off
    // the async worker threads. The archive is staged, then its database is
    // inspected asynchronously (sqlx), then installed: a database written by a
    // newer release must be refused *before* it replaces the live file.
    let staged = tokio::task::spawn_blocking(move || stage_backup_archive(body.name, locale))
        .await
        .map_err(|error| {
            ApiError::internal_logged(locale, format!("restore task failed: {error}"))
        })??;
    if let Some(db) = staged.db.clone() {
        if let Err(error) = inspect_staged_database(&db, locale).await {
            let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&staged.dir)).await;
            return Err(error);
        }
    }
    let response = tokio::task::spawn_blocking(move || install_staged_archive(staged, locale))
        .await
        .map_err(|error| {
            ApiError::internal_logged(locale, format!("restore task failed: {error}"))
        })??;
    // The pool still holds the pre-restore inode: every later read answers from
    // the old database, so `apply` would render that stale graph into
    // `config.dae` and undo the restore on the data plane. Flag it and refuse
    // until the process restarts.
    state.mark_database_replaced();
    Ok(response)
}

/// An extracted backup that has passed the structural checks, waiting for the
/// database to be validated and installed.
struct StagedArchive {
    dir: PathBuf,
    db: Option<PathBuf>,
    cfg: Option<PathBuf>,
}

/// Extract the archive into a private staging directory and run the checks that
/// need no SQLite engine: safe member name, plain files, SQLite magic, dae config
/// shape.
fn stage_backup_archive(
    name: String,
    locale: chaos_i18n::Locale,
) -> Result<StagedArchive, ApiError> {
    if !is_safe_backup_name(&name) {
        return Err(ApiError::bad_request("invalid_request", locale));
    }
    let archive = backup_dir().join(&name);
    if !archive.is_file() {
        return Err(ApiError::not_found("not_found", locale));
    }

    let extract_dir = tempfile_dir(&backup_dir(), locale)?;
    let status = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(&extract_dir)
        .status()
        .map_err(|e| {
            let _ = std::fs::remove_dir_all(&extract_dir);
            ApiError::internal_logged(locale, format!("extract backup: {e}"))
        })?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&extract_dir);
        return Err(ApiError::internal_logged(locale, "tar extract failed"));
    }

    // Validate the payload before touching anything live. The old code copied
    // whatever `chaos.db` member the archive held straight over the live
    // database: a symlinked member wrote /etc/passwd over it and the service
    // refused to boot afterwards, and an archive from another product wiped the
    // schema outright.
    let mut staged_db: Option<std::path::PathBuf> = None;
    let db_member = extract_dir.join("chaos.db");
    if db_member.exists() {
        if !is_plain_file(&db_member) {
            let _ = std::fs::remove_dir_all(&extract_dir);
            return Err(ApiError::bad_request("invalid_backup_archive", locale));
        }
        if !is_sqlite_database(&db_member) {
            let _ = std::fs::remove_dir_all(&extract_dir);
            return Err(ApiError::bad_request("invalid_backup_archive", locale));
        }
        staged_db = Some(db_member);
    }

    let mut staged_cfg: Option<std::path::PathBuf> = None;
    let cfg_member = extract_dir.join("config.dae");
    if cfg_member.exists() {
        if !is_plain_file(&cfg_member) {
            let _ = std::fs::remove_dir_all(&extract_dir);
            return Err(ApiError::bad_request("invalid_backup_archive", locale));
        }
        if !is_sane_dae_config(&cfg_member) {
            let _ = std::fs::remove_dir_all(&extract_dir);
            return Err(ApiError::bad_request("invalid_backup_archive", locale));
        }
        staged_cfg = Some(cfg_member);
    }

    if staged_db.is_none() && staged_cfg.is_none() {
        let _ = std::fs::remove_dir_all(&extract_dir);
        return Err(ApiError::bad_request("invalid_backup_archive", locale));
    }

    Ok(StagedArchive {
        dir: extract_dir,
        db: staged_db,
        cfg: staged_cfg,
    })
}

/// Highest migration version this binary understands.
fn supported_schema_version() -> i64 {
    chaos_store::schema_version()
}

/// Refuse a staged database this build cannot serve.
///
/// sqlx aborts `migrate()` with `VersionMissing` when the file has applied a
/// migration the binary does not ship, so restoring a backup taken on a newer
/// release and then restarting leaves chaos crash-looping with no API to undo
/// it. Checking here turns that into a 409 the operator can read.
///
/// A SQLite file with a `_sqlx_migrations` table but without chaos's core tables
/// is likewise rejected: `migrate()` would treat it as an empty database and
/// re-run migration 001 against unrelated tables.
async fn inspect_staged_database(path: &Path, locale: chaos_i18n::Locale) -> Result<(), ApiError> {
    let options = SqliteConnectOptions::new().filename(path).read_only(true);
    let mut conn = SqliteConnection::connect_with(&options)
        .await
        .map_err(|error| {
            ApiError::internal_logged(locale, format!("open staged database: {error}"))
        })?;

    let tables: Vec<(String,)> =
        sqlx::query_as("SELECT name FROM sqlite_master WHERE type = 'table'")
            .fetch_all(&mut conn)
            .await
            .map_err(|error| {
                ApiError::internal_logged(locale, format!("read staged schema: {error}"))
            })?;
    let tables: Vec<String> = tables.into_iter().map(|row| row.0).collect();

    if !tables.iter().any(|table| table == "_sqlx_migrations") {
        return Err(ApiError::bad_request("invalid_backup_archive", locale));
    }
    let missing: Vec<&str> = chaos_store::CORE_TABLES
        .iter()
        .copied()
        .filter(|table| !tables.iter().any(|found| found == table))
        .collect();
    if !missing.is_empty() {
        tracing::warn!(tables = ?missing, "staged database is not a chaos database");
        return Err(ApiError::bad_request("invalid_backup_archive", locale));
    }

    let (applied,): (Option<i64>,) = sqlx::query_as("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(&mut conn)
        .await
        .map_err(|error| {
            ApiError::internal_logged(locale, format!("read staged migrations: {error}"))
        })?;
    let applied = applied.unwrap_or(0);
    let supported = supported_schema_version();
    if applied > supported {
        tracing::warn!(
            backup_schema = applied,
            supported,
            "refusing to restore a backup written by a newer chaos release"
        );
        return Err(ApiError::coded(
            axum::http::StatusCode::CONFLICT,
            "backup_schema_newer",
            locale,
        ));
    }
    Ok(())
}

/// Replace the live database / dae config with the staged (and already
/// validated) copies.
fn install_staged_archive(
    staged: StagedArchive,
    locale: chaos_i18n::Locale,
) -> Result<Json<RestoreResponse>, ApiError> {
    let StagedArchive {
        dir: extract_dir,
        db: staged_db,
        cfg: staged_cfg,
    } = staged;
    let mut restored = Vec::new();

    if let Some(staged) = staged_db {
        let dest = db_path();
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ApiError::internal_logged(locale, format!("mkdir db parent: {e}")))?;
        }

        // Keep one generation of the pre-restore database. `rename` of the live
        // file is atomic and leaves the pool's open descriptor untouched, so the
        // rollback copy is a true snapshot of what was serving before.
        if dest.is_file() {
            let rollback = dest.with_extension("db.pre-restore");
            let _ = std::fs::remove_file(&rollback);
            std::fs::rename(&dest, &rollback).map_err(|e| {
                ApiError::internal_logged(locale, format!("stage pre-restore db: {e}"))
            })?;
            move_sqlite_sidecars(&dest, &rollback);
        }

        // The pool keeps writing to the old inode; the restored file starts a
        // new generation, so every stale sidecar has to go before it is opened.
        remove_sqlite_sidecars(&dest);

        replace_file_atomically(&staged, &dest, 0o600)
            .map_err(|e| ApiError::internal_logged(locale, format!("replace db: {e}")))?;
        remove_sqlite_sidecars(&dest);
        restored.push("chaos.db");
    }

    if let Some(staged) = staged_cfg {
        let work = dae_work_dir();
        std::fs::create_dir_all(&work)
            .map_err(|e| ApiError::internal_logged(locale, format!("mkdir dae work: {e}")))?;
        let dest = work.join("config.dae");
        replace_file_atomically(&staged, &dest, 0o600)
            .map_err(|e| ApiError::internal_logged(locale, format!("restore config.dae: {e}")))?;
        restored.push("config.dae");
    }

    let _ = std::fs::remove_dir_all(&extract_dir);

    Ok(Json(RestoreResponse {
        ok: true,
        message: format!(
            "Restored {}. Restart chaos-api (systemctl restart chaos) to reload the database pool, then Apply if needed.",
            restored.join(", ")
        ),
    }))
}

/// Minimal sanity check on an imported `config.dae`: it has to look like dae's
/// config grammar and stay small, so a random or huge file cannot be installed
/// as the data-plane configuration. Full validation happens in `apply`, where
/// `dae validate` runs against a real binary.
fn is_sane_dae_config(path: &Path) -> bool {
    const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if meta.len() == 0 || meta.len() > MAX_CONFIG_BYTES {
        return false;
    }
    let Ok(content) = std::fs::read_to_string(path) else {
        return false;
    };
    content.contains("global {")
}

pub fn backup_router() -> Router<AppState> {
    Router::new()
        .route("/backups", get(list_backups).post(create_backup))
        .route("/backups/{name}/download", get(download_backup))
        .route("/backups/restore", post(restore_backup))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The backup handlers read `CHAOS_BACKUP_DIR` / `CHAOS_DATABASE_URL` /
    /// `CHAOS_DAE_WORK_DIR` from the process environment, so every test that
    /// touches them has to share one lock.
    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    use chaos_store::migrate;
    use sqlx::sqlite::SqliteConnectOptions;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    /// Open a pool on a real file, bypassing `sqlite:` URL parsing.
    async fn open_file(path: &Path) -> SqlitePool {
        SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true),
        )
        .await
        .unwrap()
    }

    /// The archive must hold every committed transaction, including rows that a
    /// byte copy of the main database file would miss while they sit in the
    /// write-ahead log.
    #[tokio::test]
    async fn snapshot_database_captures_committed_rows() {
        let dir =
            std::env::temp_dir().join(format!("chaos-backup-snapshot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let pool = open_file(&dir.join("live.db")).await;
        migrate(&pool).await.unwrap();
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

        let snapshot = dir.join("snapshot.db");
        snapshot_database(&pool, &snapshot).await.unwrap();

        // The snapshot stands alone: it needs no `-wal` sidecar sitting next to it.
        let copy = open_file(&snapshot).await;
        let (users,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
            .fetch_one(&copy)
            .await
            .unwrap();
        assert_eq!(users, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End-to-end `POST /api/v1/backups`: the handler snapshots the live
    /// database, archives it, and reports the result. The member names inside
    /// the archive must stay relative, because that is what `restore_backup`
    /// extracts.
    #[tokio::test]
    async fn create_backup_archives_the_live_database() {
        // The paths below come from process-global environment variables, so
        // this test must not run next to another one that changes them. The lock
        // is async-aware because the request under test is awaited while held.
        let _guard = ENV_LOCK.lock().await;

        let dir = std::env::temp_dir().join(format!("chaos-backup-create-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backups = dir.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let db = dir.join("chaos.db");

        let pool = open_file(&db).await;
        migrate(&pool).await.unwrap();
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
        let app = backup_router().with_state(state);

        std::env::set_var("CHAOS_BACKUP_DIR", &backups);
        std::env::set_var("CHAOS_DATABASE_URL", format!("sqlite:{}", db.display()));
        std::env::set_var("CHAOS_DAE_WORK_DIR", dir.join("dae"));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/backups")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        std::env::remove_var("CHAOS_BACKUP_DIR");
        std::env::remove_var("CHAOS_DATABASE_URL");
        std::env::remove_var("CHAOS_DAE_WORK_DIR");

        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::OK, "body: {body}");

        let name = body["backup"]["name"].as_str().expect("backup name");
        assert!(
            body["backup"]["bytes"].as_u64().unwrap_or(0) > 0,
            "archive is empty: {body}"
        );
        let archive = backups.join(name);
        assert!(archive.is_file(), "archive missing: {}", archive.display());

        let listing = std::process::Command::new("tar")
            .arg("-tzf")
            .arg(&archive)
            .output()
            .expect("run tar");
        let listing = String::from_utf8_lossy(&listing.stdout);
        assert!(
            listing.lines().any(|line| line == "chaos.db"),
            "archive members: {listing}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After `POST /backups/restore` the pool still reads the previous inode, so
    /// `VACUUM INTO` happily archives the *pre-restore* database under a fresh
    /// timestamp. The operator would keep a "latest" archive that is a copy of
    /// the data they just replaced.
    #[tokio::test]
    async fn create_backup_after_a_restore_requires_a_restart() {
        let _guard = ENV_LOCK.lock().await;
        let dir =
            std::env::temp_dir().join(format!("chaos-backup-after-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backups = dir.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let db = dir.join("chaos.db");

        let pool = open_file(&db).await;
        migrate(&pool).await.unwrap();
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
        let app = backup_router().with_state(state.clone());

        std::env::set_var("CHAOS_BACKUP_DIR", &backups);
        std::env::set_var("CHAOS_DATABASE_URL", format!("sqlite:{}", db.display()));
        std::env::set_var("CHAOS_DAE_WORK_DIR", dir.join("dae"));

        state.mark_database_replaced();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/backups")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        std::env::remove_var("CHAOS_BACKUP_DIR");
        std::env::remove_var("CHAOS_DATABASE_URL");
        std::env::remove_var("CHAOS_DAE_WORK_DIR");

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "database_restart_required");
        assert!(
            std::fs::read_dir(&backups).unwrap().next().is_none(),
            "no archive may be written from the stale inode"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two backups requested in the same second must not share a file name:
    /// `tar -czf` truncates the output, so the collision destroyed archives
    /// while both responses still reported success.
    #[test]
    fn backup_names_do_not_collide_within_one_second() {
        let dir = std::env::temp_dir().join(format!("chaos-backup-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let (first_path, _first) = reserve_backup_path(&dir).unwrap();
        // The reserved file already exists on disk, so the next call must pick a
        // different name even when the clock has not advanced.
        let (_, second) = reserve_backup_path(&dir).unwrap();
        let (_, third) = reserve_backup_path(&dir).unwrap();
        assert!(first_path.is_file());

        assert_ne!(second, third);
        assert!(second.ends_with(".tar.gz"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The archive carries Argon2 hashes and every proxy credential, so it must
    /// never inherit the process umask (systemd's default is 0022 → 0644).
    #[tokio::test]
    async fn create_backup_writes_a_private_archive() {
        let _guard = ENV_LOCK.lock().await;

        let dir = std::env::temp_dir().join(format!("chaos-backup-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backups = dir.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let db = dir.join("chaos.db");

        let pool = open_file(&db).await;
        migrate(&pool).await.unwrap();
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
        let app = backup_router().with_state(state);

        std::env::set_var("CHAOS_BACKUP_DIR", &backups);
        std::env::set_var("CHAOS_DATABASE_URL", format!("sqlite:{}", db.display()));
        std::env::set_var("CHAOS_DAE_WORK_DIR", dir.join("dae"));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/backups")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        std::env::remove_var("CHAOS_BACKUP_DIR");
        std::env::remove_var("CHAOS_DATABASE_URL");
        std::env::remove_var("CHAOS_DAE_WORK_DIR");

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let name = body["backup"]["name"].as_str().expect("backup name");
        let mode = std::fs::metadata(backups.join(name))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "archive mode {mode:o}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A restored database must not be reverted by a stale journal, and must not
    /// be merged with rows that only ever existed in a WAL the old process left
    /// behind. Both happen when only `chaos.db` is swapped.
    #[test]
    fn restore_removes_sqlite_sidecars() {
        let dir = std::env::temp_dir().join(format!("chaos-backup-sidecar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("chaos.db");

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let pool = open_file(&db).await;
            migrate(&pool).await.unwrap();
            pool.close().await;
        });

        for suffix in ["-wal", "-shm", "-journal"] {
            std::fs::write(dir.join(format!("chaos.db{suffix}")), b"stale").unwrap();
        }
        remove_sqlite_sidecars(&db);

        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(
                !dir.join(format!("chaos.db{suffix}")).exists(),
                "sidecar {suffix} survived"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn symlinked_and_foreign_members_are_not_plain_sqlite_files() {
        let dir = std::env::temp_dir().join(format!("chaos-backup-member-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let real = dir.join("real.db");
        std::fs::write(&real, b"SQLite format 3\0rest").unwrap();
        let link = dir.join("link.db");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let foreign = dir.join("foreign.db");
        std::fs::write(&foreign, b"not a database at all").unwrap();

        assert!(is_plain_file(&real));
        assert!(!is_plain_file(&link), "a symlinked member must be rejected");
        assert!(is_sqlite_database(&real));
        assert!(!is_sqlite_database(&foreign));
        assert!(!is_sqlite_database(&dir), "a directory is not a database");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The restore path must leave the previous database reachable for rollback
    /// and must not write through a symlink planted at the destination.
    #[test]
    fn replace_file_atomically_replaces_symlinks_and_sets_mode() {
        let dir = std::env::temp_dir().join(format!("chaos-backup-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let src = dir.join("src");
        std::fs::write(&src, b"new").unwrap();
        let victim = dir.join("victim");
        std::fs::write(&victim, b"untouched").unwrap();
        let dest = dir.join("dest");
        std::os::unix::fs::symlink(&victim, &dest).unwrap();

        replace_file_atomically(&src, &dest, 0o600).unwrap();

        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        assert!(!std::fs::symlink_metadata(&dest)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End-to-end through the handler: an archive whose `chaos.db` member is a
    /// symlink must be rejected and the live database left untouched.
    #[tokio::test]
    async fn restore_rejects_a_symlinked_database_member() {
        let _guard = ENV_LOCK.lock().await;

        let dir = std::env::temp_dir().join(format!("chaos-backup-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backups = dir.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let db = dir.join("chaos.db");

        let pool = open_file(&db).await;
        migrate(&pool).await.unwrap();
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
        let token = {
            let state = AppState::new(pool.clone(), "test-secret-key-for-jwt-hs256".to_string());
            crate::auth::issue_token("u1", "admin", &state.jwt_secret).unwrap()
        };

        // Archive whose chaos.db is a symlink to a harmless file.
        let staging = dir.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        std::os::unix::fs::symlink(dir.join("victim"), staging.join("chaos.db")).unwrap();
        std::fs::write(dir.join("victim"), b"SQLite format 3\0not really").unwrap();
        std::process::Command::new("tar")
            .arg("-czf")
            .arg(backups.join("evil.tar.gz"))
            .arg("-C")
            .arg(&staging)
            .arg("chaos.db")
            .status()
            .expect("tar");

        std::env::set_var("CHAOS_BACKUP_DIR", &backups);
        std::env::set_var("CHAOS_DATABASE_URL", format!("sqlite:{}", db.display()));
        std::env::set_var("CHAOS_DAE_WORK_DIR", dir.join("dae"));

        let app = backup_router().with_state(AppState::new(
            pool.clone(),
            "test-secret-key-for-jwt-hs256".to_string(),
        ));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/backups/restore")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"evil.tar.gz"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        std::env::remove_var("CHAOS_BACKUP_DIR");
        std::env::remove_var("CHAOS_DATABASE_URL");
        std::env::remove_var("CHAOS_DAE_WORK_DIR");

        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert_eq!(body["error"]["code"], "invalid_backup_archive");

        // The live database must still be a working chaos database.
        let (users,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(users, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A restore renames the live database away; SQLite then refuses writes with
    /// sqlx aborts `migrate()` with `VersionMissing` when the database carries a
    /// migration this binary does not ship. Restoring such an archive used to
    /// succeed, then the required restart left chaos crash-looping with no API
    /// to undo it. It has to be refused while the live database is still intact.
    #[tokio::test]
    async fn restore_refuses_a_database_from_a_newer_release() {
        let _guard = ENV_LOCK.lock().await;

        let dir = std::env::temp_dir().join(format!("chaos-backup-newer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backups = dir.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let db = dir.join("chaos.db");

        let pool = open_file(&db).await;
        migrate(&pool).await.unwrap();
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
        let token = {
            let state = AppState::new(pool.clone(), "test-secret-key-for-jwt-hs256".to_string());
            crate::auth::issue_token("u1", "admin", &state.jwt_secret).unwrap()
        };

        // A "backup" written by a future release: same chaos tables, one applied
        // migration this build has never heard of.
        let newer = dir.join("newer.db");
        sqlx::query("VACUUM INTO ?")
            .bind(newer.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        let newer_pool = open_file(&newer).await;
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
             VALUES (9999, 'from-the-future', 1, x'00', 0)",
        )
        .execute(&newer_pool)
        .await
        .unwrap();
        newer_pool.close().await;

        let staging = dir.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::copy(&newer, staging.join("chaos.db")).unwrap();
        std::process::Command::new("tar")
            .arg("-czf")
            .arg(backups.join("newer.tar.gz"))
            .arg("-C")
            .arg(&staging)
            .arg("chaos.db")
            .status()
            .expect("tar");

        let before = std::fs::read(&db).unwrap();

        std::env::set_var("CHAOS_BACKUP_DIR", &backups);
        std::env::set_var("CHAOS_DATABASE_URL", format!("sqlite:{}", db.display()));
        std::env::set_var("CHAOS_DAE_WORK_DIR", dir.join("dae"));

        let app = backup_router().with_state(AppState::new(
            pool.clone(),
            "test-secret-key-for-jwt-hs256".to_string(),
        ));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/backups/restore")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"newer.tar.gz"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        std::env::remove_var("CHAOS_BACKUP_DIR");
        std::env::remove_var("CHAOS_DATABASE_URL");
        std::env::remove_var("CHAOS_DAE_WORK_DIR");

        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
        assert_eq!(body["error"]["code"], "backup_schema_newer");
        assert_eq!(
            std::fs::read(&db).unwrap(),
            before,
            "the live database must not be replaced by an archive this build cannot serve"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The other direction: a backup taken *before* the current release
    /// (schema 8, no `api_keys`) must still restore. Rejecting it would make
    /// every backup older than the running build useless.
    #[tokio::test]
    async fn restore_accepts_a_database_from_an_older_release() {
        let _guard = ENV_LOCK.lock().await;

        let dir = std::env::temp_dir().join(format!("chaos-backup-older-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backups = dir.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let db = dir.join("chaos.db");

        let pool = open_file(&db).await;
        migrate(&pool).await.unwrap();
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
        let token = {
            let state = AppState::new(pool.clone(), "test-secret-key-for-jwt-hs256".to_string());
            crate::auth::issue_token("u1", "admin", &state.jwt_secret).unwrap()
        };

        // Roll the snapshot back to schema 8 by dropping the newest migration's
        // table and its ledger row.
        let older = dir.join("older.db");
        sqlx::query("VACUUM INTO ?")
            .bind(older.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        let older_pool = open_file(&older).await;
        sqlx::query("DROP TABLE api_keys")
            .execute(&older_pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 9")
            .execute(&older_pool)
            .await
            .unwrap();
        older_pool.close().await;

        let staging = dir.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::copy(&older, staging.join("chaos.db")).unwrap();
        std::process::Command::new("tar")
            .arg("-czf")
            .arg(backups.join("older.tar.gz"))
            .arg("-C")
            .arg(&staging)
            .arg("chaos.db")
            .status()
            .expect("tar");

        std::env::set_var("CHAOS_BACKUP_DIR", &backups);
        std::env::set_var("CHAOS_DATABASE_URL", format!("sqlite:{}", db.display()));
        std::env::set_var("CHAOS_DAE_WORK_DIR", dir.join("dae"));

        // The schema check runs before anything is installed.
        inspect_staged_database(&older, chaos_i18n::Locale::En)
            .await
            .expect("an older chaos database must be restorable");

        let app = backup_router().with_state(AppState::new(
            pool.clone(),
            "test-secret-key-for-jwt-hs256".to_string(),
        ));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/backups/restore")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"older.tar.gz"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        std::env::remove_var("CHAOS_BACKUP_DIR");
        std::env::remove_var("CHAOS_DATABASE_URL");
        std::env::remove_var("CHAOS_DAE_WORK_DIR");

        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        assert_eq!(status, StatusCode::OK, "body: {body}");

        // And the restored file upgrades cleanly on the next boot.
        let restored = open_file(&db).await;
        migrate(&restored).await.unwrap();
        let (has_keys,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'api_keys'",
        )
        .fetch_one(&restored)
        .await
        .unwrap();
        assert_eq!(
            has_keys, 1,
            "migration 009 must run after restoring an old backup"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A SQLite file that holds `_sqlx_migrations` but none of chaos's tables
    /// (another product's database, or a truncated copy) must be rejected:
    /// `migrate()` would treat it as empty and re-run migration 001 into it.
    #[tokio::test]
    async fn staged_database_must_carry_chaos_core_tables() {
        let dir = std::env::temp_dir().join(format!("chaos-backup-foreign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("chaos.db");

        // Another product's SQLite file: a migration ledger plus unrelated
        // tables. `is_sqlite_database` accepts it, the schema check must not.
        let pool = open_file(&db).await;
        sqlx::query(
            "CREATE TABLE _sqlx_migrations (
                 version BIGINT PRIMARY KEY,
                 description TEXT NOT NULL,
                 installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                 success BOOLEAN NOT NULL,
                 checksum BLOB NOT NULL,
                 execution_time BIGINT NOT NULL
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
             VALUES (1, 'someone-else', 1, x'00', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("CREATE TABLE invoices (id INTEGER PRIMARY KEY, amount INTEGER)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let error = inspect_staged_database(&db, chaos_i18n::Locale::En)
            .await
            .expect_err("foreign database must be rejected");
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.code, "invalid_backup_archive");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// SQLITE_READONLY_DBMOVED (1032). That must surface as a conflict telling
    /// the operator to restart, not as an opaque 500.
    #[tokio::test]
    async fn write_after_database_swap_reports_restart_required() {
        let dir = std::env::temp_dir().join(format!("chaos-backup-dbmoved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("chaos.db");

        let pool = open_file(&db).await;
        migrate(&pool).await.unwrap();

        // Give the live file a new generation, exactly like a restore does.
        let rollback = dir.join("chaos.db.pre-restore");
        std::fs::rename(&db, &rollback).unwrap();
        let fresh = dir.join("fresh.db");
        std::fs::write(&fresh, std::fs::read(&rollback).unwrap()).unwrap();
        std::fs::rename(&fresh, &db).unwrap();

        let error = sqlx::query("INSERT INTO users (id, username, password_hash, created_at, role) VALUES ('x','x','x','x','admin')")
            .execute(&pool)
            .await
            .expect_err("write must fail after the database file was replaced");
        let converted: ApiError = error.into();
        assert_eq!(converted.status, StatusCode::CONFLICT);
        assert_eq!(converted.code, "database_restart_required");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
