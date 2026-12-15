//! Backup and restore: create / list / download / restore system backups (admin only).

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use axum::body::{Body, Bytes};
use axum::extract::Path as AxumPath;
use axum::extract::State;
use axum::http::header;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::SqlitePool;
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
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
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

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Fresh private scratch space, created with restrictive permissions from the
/// outset. `keep` deliberately leaves recovery artifacts on disk.
pub(super) struct PrivateDir {
    path: PathBuf,
    keep: bool,
}

impl PrivateDir {
    pub(super) fn new(parent: &Path, prefix: &str) -> io::Result<Self> {
        let path = parent.join(format!("{prefix}{}", uuid::Uuid::new_v4().simple()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self { path, keep: false })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn copy_private(src: &Path, dest: &Path) -> io::Result<()> {
    let mut src = fs::File::open(src)?;
    let mut dest = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)?;
    io::copy(&mut src, &mut dest)?;
    dest.sync_all()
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

    let staging = PrivateDir::new(&dir, ".staging-")
        .map_err(|error| ApiError::internal_logged(locale, format!("create staging: {error}")))?;
    if chaos_store::database_file(&state.pool)
        .await
        .map_err(|error| ApiError::internal_logged(locale, error))?
        .is_some()
    {
        snapshot_database(&state.pool, &staging.path().join("chaos.db"))
            .await
            .map_err(|error| ApiError::internal_logged(locale, error))?;
    }

    let config_path = dae_work_dir().join("config.dae");
    if config_path.is_file() {
        tokio::fs::copy(&config_path, staging.path().join("config.dae"))
            .await
            .map_err(|error| {
                ApiError::internal_logged(locale, format!("copy config.dae for backup: {error}"))
            })?;
    }

    // Gzipping the archive is a blocking call that can take seconds on a large
    // database, so keep it off the async worker threads.
    tokio::task::spawn_blocking(move || archive_backup(&dir, staging.path(), locale))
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
    let path = dest.to_str().ok_or("snapshot path is not UTF-8")?;
    sqlx::query("VACUUM INTO ?")
        .bind(path)
        .execute(pool)
        .await
        .map_err(|error| format!("snapshot database: {error}"))?;
    fs::set_permissions(dest, fs::Permissions::from_mode(0o600))
        .and_then(|()| fs::File::open(dest)?.sync_all())
        .map_err(|error| format!("secure/sync database snapshot: {error}"))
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
            let _ = std::fs::remove_file(&backup_path);
            return Err(ApiError::internal_logged(
                locale,
                format!("run tar: {error}"),
            ));
        }
    };

    if !status.success() {
        let _ = std::fs::remove_file(&backup_path);
        return Err(ApiError::internal_logged(locale, "tar command failed"));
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
    // Once started, finish the operation even if the HTTP client disconnects.
    tokio::spawn(restore_archive(
        state,
        body.name,
        Path::new(super::update::STATUS_FILE),
        locale,
        super::update::update_unit_idle,
    ))
    .await
    .map_err(|error| ApiError::internal_logged(locale, format!("restore task failed: {error}")))?
}

async fn restore_archive<F: std::future::Future<Output = bool>>(
    state: AppState,
    name: String,
    status_path: &Path,
    locale: chaos_i18n::Locale,
    unit_idle: impl FnOnce() -> F,
) -> Result<Json<RestoreResponse>, ApiError> {
    // Same lock order as update: operation first, then runtime (apply/publish).
    let _operation = state
        .update_lock
        .try_lock()
        .map_err(|_| ApiError::conflict("update_in_progress", locale))?;
    super::update::require_idle_status(status_path, locale, unit_idle).await?;
    let _runtime = state.runtime_lock.lock().await;
    if state.database_replaced() {
        return Err(ApiError::conflict("database_restart_required", locale));
    }

    let archive = tokio::task::spawn_blocking(move || stage_backup_archive(name, locale))
        .await
        .map_err(|error| {
            ApiError::internal_logged(locale, format!("extract task failed: {error}"))
        })??;
    if let Some(source) = &archive.db {
        inspect_staged_database(source, locale).await?;
    }
    let db_dest = if archive.db.is_some() {
        Some(
            chaos_store::database_file(&state.pool)
                .await
                .map_err(|error| ApiError::internal_logged(locale, error))?
                .ok_or_else(|| ApiError::bad_request("invalid_request", locale))?,
        )
    } else {
        None
    };
    let prepared = tokio::task::spawn_blocking(move || prepare_restore(archive, db_dest))
        .await
        .map_err(|error| ApiError::internal_logged(locale, error))?
        .map_err(|error| ApiError::internal_logged(locale, format!("stage restore: {error}")))?;

    let restart_required = prepared.db.is_some();
    if restart_required {
        // Drain SQLite before renaming anything: a checked-out connection could
        // otherwise checkpoint or reopen a sidecar at the live pathname. A
        // restart is required even if a subsequent install error rolls back.
        state.mark_database_replaced();
        state.pool.close().await;
    }
    let restored = match tokio::task::spawn_blocking(move || prepared.install()).await {
        Ok(Ok(restored)) => restored,
        result => {
            tracing::error!(?result, "restore installation failed");
            return Err(if restart_required {
                ApiError::conflict("database_restart_required", locale)
            } else {
                ApiError::internal(locale)
            });
        }
    };
    let next = if restart_required {
        "Restart chaos-api (systemctl restart chaos) to reload the database pool, then Apply if needed."
    } else {
        "Apply if needed."
    };
    Ok(Json(RestoreResponse {
        ok: true,
        message: format!("Restored {}. {next}", restored.join(", ")),
    }))
}

/// An extracted backup that has passed the structural checks, waiting for the
/// database to be validated and installed.
struct StagedArchive {
    _dir: PrivateDir,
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

    let dir = PrivateDir::new(&backup_dir(), ".staging-")
        .map_err(|error| ApiError::internal_logged(locale, format!("create staging: {error}")))?;
    // The archive can set permissions on its extraction root via a `.`
    // member. Keep the private outer directory out of tar's reach.
    let payload = dir.path().join("payload");
    fs::create_dir(&payload).map_err(|error| {
        ApiError::internal_logged(locale, format!("create payload dir: {error}"))
    })?;
    let status = std::process::Command::new("tar")
        .args(["--no-same-owner", "--no-same-permissions", "-xf"])
        .arg(&archive)
        .arg("-C")
        .arg(&payload)
        .status()
        .map_err(|error| ApiError::internal_logged(locale, format!("extract backup: {error}")))?;
    if !status.success() {
        return Err(ApiError::internal_logged(locale, "tar extract failed"));
    }

    let member = |name, validate: fn(&Path) -> bool| {
        let path = payload.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) if is_plain_file(&path) && validate(&path) => Ok(Some(path)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            _ => Err(ApiError::bad_request("invalid_backup_archive", locale)),
        }
    };
    let db = member("chaos.db", is_sqlite_database)?;
    let cfg = member("config.dae", is_sane_dae_config)?;
    if db.is_none() && cfg.is_none() {
        return Err(ApiError::bad_request("invalid_backup_archive", locale));
    }
    Ok(StagedArchive { _dir: dir, db, cfg })
}

/// Exercise the same migration runner as startup, on a disposable copy of
/// just the database member. Archive sidecars must not affect validation of
/// the file we install, and a successful trial must not modify that file.
async fn inspect_staged_database(path: &Path, locale: chaos_i18n::Locale) -> Result<(), ApiError> {
    let source = path.to_path_buf();
    let (trial, copy) = tokio::task::spawn_blocking(move || {
        let dir = PrivateDir::new(
            source.parent().expect("staged file has a parent"),
            ".check-",
        )?;
        let copy = dir.path().join("chaos.db");
        copy_private(&source, &copy)?;
        Ok::<_, io::Error>((dir, copy))
    })
    .await
    .map_err(|error| ApiError::internal_logged(locale, error))?
    .map_err(|error| {
        ApiError::internal_logged(locale, format!("copy database for preflight: {error}"))
    })?;

    let invalid = |error: &dyn std::fmt::Display| {
        tracing::warn!(%error, "restore database preflight failed");
        ApiError::bad_request("invalid_backup_archive", locale)
    };
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(copy)
            .foreign_keys(true)
            .pragma("trusted_schema", "OFF"),
    )
    .await
    .map_err(|error| invalid(&error))?;
    let result = async {
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_list WHERE schema = 'main' AND type = 'table'",
        )
        .fetch_all(&pool)
        .await
        .map_err(|error| invalid(&error))?;
        if !["_sqlx_migrations"]
            .iter()
            .chain(chaos_store::CORE_TABLES)
            .all(|name| tables.iter().any(|table| table == name))
        {
            return Err(invalid(&"missing chaos schema tables"));
        }
        if let Err(error) = chaos_store::preflight_migrations(&pool).await {
            let migration = error.downcast_ref::<sqlx::migrate::MigrateError>();
            if matches!(migration, Some(sqlx::migrate::MigrateError::VersionMissing(v)) if *v > chaos_store::schema_version()) {
                return Err(ApiError::conflict("backup_schema_newer", locale));
            }
            return Err(invalid(&error));
        }
        Ok(())
    }
    .await;
    pool.close().await;
    drop(trial);
    result
}

const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

struct RestoreFile {
    dir: PrivateDir,
    dest: PathBuf,
    saved: Vec<&'static str>,
    installed: bool,
}

fn existing_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() || meta.file_type().is_symlink() => Ok(true),
        Ok(_) => Err(io::Error::other(format!(
            "not a replaceable file: {}",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

impl RestoreFile {
    fn stage(source: &Path, dest: PathBuf, sidecars: &[&str]) -> io::Result<Self> {
        let parent = dest.parent().expect("restore target has a parent");
        let _ = existing_file(&dest)?;
        for suffix in sidecars {
            let _ = existing_file(&with_suffix(&dest, suffix))?;
        }
        let dir = PrivateDir::new(parent, ".pre-restore-")?;
        fs::create_dir(dir.path().join("previous"))?;
        copy_private(source, &dir.path().join("new"))?;
        Ok(Self {
            dir,
            dest,
            saved: Vec::new(),
            installed: false,
        })
    }

    fn previous(&self, suffix: &str) -> PathBuf {
        with_suffix(
            &self
                .dir
                .path()
                .join("previous")
                .join(self.dest.file_name().expect("restore target filename")),
            suffix,
        )
    }

    fn install(&mut self, sidecars: &[&'static str]) -> io::Result<()> {
        // Move sidecars first; never leave any from the old generation at the
        // pathname where SQLite will open the new database.
        for suffix in sidecars.iter().copied().chain([""]) {
            let path = with_suffix(&self.dest, suffix);
            if existing_file(&path)? {
                fs::rename(&path, self.previous(suffix))?;
                self.saved.push(suffix);
            }
        }
        fs::rename(self.dir.path().join("new"), &self.dest)?;
        self.installed = true;
        Ok(())
    }

    fn rollback(&mut self) -> io::Result<()> {
        // Restore the main file before its sidecars. If that fails don't put
        // the old WAL next to a new database. Retain the recovery directory.
        if self.installed && !self.saved.contains(&"") {
            fs::remove_file(&self.dest)?;
        }
        for suffix in self.saved.iter().rev() {
            fs::rename(self.previous(suffix), with_suffix(&self.dest, suffix))?;
        }
        Ok(())
    }
}

struct PreparedRestore {
    db: Option<RestoreFile>,
    cfg: Option<RestoreFile>,
}

fn prepare_restore(
    archive: StagedArchive,
    db_dest: Option<PathBuf>,
) -> io::Result<PreparedRestore> {
    let db = match archive.db.as_deref() {
        Some(source) => {
            let dest =
                db_dest.ok_or_else(|| io::Error::other("missing restore database target"))?;
            Some(RestoreFile::stage(source, dest, &SIDECARS)?)
        }
        None => None,
    };
    let cfg = archive
        .cfg
        .as_deref()
        .map(|source| {
            let work = dae_work_dir();
            fs::create_dir_all(&work)?;
            let dest = fs::canonicalize(work)?.join("config.dae");
            if let Some(db) = &db {
                if SIDECARS
                    .iter()
                    .copied()
                    .chain([""])
                    .any(|suffix| with_suffix(&db.dest, suffix) == dest)
                {
                    return Err(io::Error::other("restore targets overlap"));
                }
            }
            RestoreFile::stage(source, dest, &[])
        })
        .transpose()?;
    Ok(PreparedRestore { db, cfg })
}

impl PreparedRestore {
    fn install(mut self) -> io::Result<Vec<&'static str>> {
        let mut restored = Vec::new();
        let result = (|| {
            if let Some(db) = &mut self.db {
                db.install(&SIDECARS)?;
                restored.push("chaos.db");
            }
            if let Some(cfg) = &mut self.cfg {
                cfg.install(&[])?;
                restored.push("config.dae");
            }
            Ok(())
        })();
        if let Err(error) = result {
            let mut failures = Vec::new();
            for file in [&mut self.cfg, &mut self.db].into_iter().flatten() {
                if let Err(rollback) = file.rollback() {
                    file.dir.keep();
                    failures.push(format!("{} ({rollback})", file.dir.path().display()));
                }
            }
            if failures.is_empty() {
                return Err(error);
            }
            return Err(io::Error::other(format!(
                "{error}; rollback failed; recovery files retained in {}",
                failures.join(", ")
            )));
        }
        if let Some(db) = &mut self.db {
            db.dir.keep();
            tracing::info!(path = %db.dir.path().display(), "retained pre-restore database and sidecars");
        }
        Ok(restored)
    }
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

    /// The backup handlers read `CHAOS_BACKUP_DIR` and `CHAOS_DAE_WORK_DIR`
    /// from the process environment, so every test that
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

        let source = dir.join("incoming.db");
        fs::write(&source, b"replacement").unwrap();
        let before = fs::read(&db).unwrap();
        for suffix in SIDECARS {
            fs::write(with_suffix(&db, suffix), suffix).unwrap();
        }
        let mut target = RestoreFile::stage(&source, db.clone(), &SIDECARS).unwrap();
        target.install(&SIDECARS).unwrap();

        assert_eq!(fs::read(&db).unwrap(), b"replacement");
        assert_eq!(fs::read(target.previous("")).unwrap(), before);
        for suffix in SIDECARS {
            assert!(
                !with_suffix(&db, suffix).exists(),
                "sidecar {suffix} survived"
            );
            assert_eq!(
                fs::read(target.previous(suffix)).unwrap(),
                suffix.as_bytes()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_rolls_back_both_targets_when_second_install_fails() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "chaos-restore-rollback-").unwrap();
        let db = dir.path().join("live.db");
        let cfg = dir.path().join("config.dae");
        let payload = dir.path().join("incoming");
        fs::write(&db, b"old database").unwrap();
        fs::write(&cfg, b"old config").unwrap();
        fs::write(&payload, b"new payload").unwrap();
        for suffix in SIDECARS {
            fs::write(with_suffix(&db, suffix), suffix).unwrap();
        }
        let db_file = RestoreFile::stage(&payload, db.clone(), &SIDECARS).unwrap();
        let cfg_file = RestoreFile::stage(&payload, cfg.clone(), &[]).unwrap();
        // Fail the second rename after both old targets have been saved.
        fs::remove_file(cfg_file.dir.path().join("new")).unwrap();
        assert!(PreparedRestore {
            db: Some(db_file),
            cfg: Some(cfg_file)
        }
        .install()
        .is_err());
        assert_eq!(fs::read(&db).unwrap(), b"old database");
        assert_eq!(fs::read(&cfg).unwrap(), b"old config");
        for suffix in SIDECARS {
            assert_eq!(
                fs::read(with_suffix(&db, suffix)).unwrap(),
                suffix.as_bytes()
            );
        }
    }

    #[tokio::test]
    async fn restore_honors_shared_lock_and_persisted_update_status() {
        use super::super::update::{write_status, UpdateStatus};

        let dir = PrivateDir::new(&std::env::temp_dir(), "chaos-restore-lock-").unwrap();
        let status = dir.path().join("status.json");
        let pool = chaos_store::connect("sqlite::memory:").await.unwrap();
        let state = AppState::new(pool, "test-secret".into());
        let guard = state.update_lock.clone().lock_owned().await;
        let restore = |unit_idle| {
            restore_archive(
                state.clone(),
                "invalid name".into(),
                &status,
                chaos_i18n::Locale::En,
                move || std::future::ready(unit_idle),
            )
        };
        assert_eq!(restore(true).await.unwrap_err().code, "update_in_progress");
        write_status(
            &status,
            &UpdateStatus {
                phase: "restarting".into(),
                ..Default::default()
            },
        )
        .unwrap();
        drop(guard);
        assert_eq!(restore(false).await.unwrap_err().code, "update_in_progress");
        assert_eq!(restore(true).await.unwrap_err().code, "invalid_request");
    }

    #[tokio::test]
    async fn preflight_rejects_dirty_unknown_and_mismatched_migrations() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "chaos-restore-migrations-").unwrap();
        for (i, mutation) in [
            "UPDATE _sqlx_migrations SET success = 0 WHERE version = 1",
            "UPDATE _sqlx_migrations SET version = 0 WHERE version = 1",
            "UPDATE _sqlx_migrations SET checksum = x'00' WHERE version = 1",
            // History omissions can pass version/checksum checks but fail to
            // apply the missing migration against the existing table.
            "DELETE FROM _sqlx_migrations WHERE version = 1",
        ]
        .into_iter()
        .enumerate()
        {
            let db = dir.path().join(format!("case-{i}.db"));
            let pool = open_file(&db).await;
            migrate(&pool).await.unwrap();
            sqlx::query(mutation).execute(&pool).await.unwrap();
            pool.close().await;
            let before = fs::read(&db).unwrap();
            let error = inspect_staged_database(&db, chaos_i18n::Locale::En)
                .await
                .expect_err(mutation);
            assert_eq!(error.code, "invalid_backup_archive", "{mutation}");
            assert_eq!(
                fs::read(&db).unwrap(),
                before,
                "preflight modified {mutation}"
            );
        }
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
    fn restore_replaces_symlinks_and_sets_mode() {
        let dir = std::env::temp_dir().join(format!("chaos-backup-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let src = dir.join("src");
        std::fs::write(&src, b"new").unwrap();
        let victim = dir.join("victim");
        std::fs::write(&victim, b"untouched").unwrap();
        let dest = dir.join("dest");
        std::os::unix::fs::symlink(&victim, &dest).unwrap();

        let mut target = RestoreFile::stage(&src, dest.clone(), &[]).unwrap();
        target.install(&[]).unwrap();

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

    /// SQLx aborts `migrate()` with `VersionMissing` when the database carries a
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
    /// (schema 8, no `api_keys`, no password-rotation stamp) must still
    /// restore. Rejecting it would make every backup older than the running
    /// build useless.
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

        // Roll the snapshot back to schema 8 by undoing the two newest
        // migrations — dropping `api_keys`, dropping the users password-change
        // column — and their ledger rows. Extending this rollback with every
        // new migration is what keeps the fixture an honest older release.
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
        sqlx::query("ALTER TABLE users DROP COLUMN password_changed_at")
            .execute(&older_pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version IN (9, 10)")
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
        std::env::set_var("CHAOS_DAE_WORK_DIR", dir.join("dae"));

        // The trial can replay migrations 009 and 010 onto the copy, but must
        // not change the input.
        let archived = fs::read(&older).unwrap();
        inspect_staged_database(&older, chaos_i18n::Locale::En)
            .await
            .expect("an older chaos database must be restorable");
        assert_eq!(fs::read(&older).unwrap(), archived);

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
        std::env::remove_var("CHAOS_DAE_WORK_DIR");

        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        assert_eq!(status, StatusCode::OK, "body: {body}");

        assert!(
            pool.is_closed(),
            "the old pool must not reopen SQLite sidecars"
        );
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
