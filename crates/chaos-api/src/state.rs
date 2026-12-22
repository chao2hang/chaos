//! Shared application state.

use sqlx::SqlitePool;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use tokio::sync::{Mutex, OwnedMutexGuard};

type SubscriptionRefreshLocks = Mutex<HashMap<String, Weak<Mutex<()>>>>;

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub jwt_secret: Arc<String>,
    /// Path to the `chaos-prober` binary for real proxy latency tests.
    /// `None` = prober unavailable, fall back to TCP connect probes.
    pub prober_bin: Option<PathBuf>,
    /// Serialize apply/stop/publish lifecycle operations. The runtime is a
    /// single process with one config and pid file, so concurrent requests are
    /// not independent operations.
    pub runtime_lock: Arc<Mutex<()>>,
    /// Serialize self-update operations.
    pub update_lock: Arc<Mutex<()>>,
    subscription_refreshes: Arc<SubscriptionRefreshLocks>,
    /// Set when `POST /backups/restore` replaced the database file underneath the
    /// live pool. Every read then still answers from the previous database inode,
    /// so rendering `config.dae` from it would push the pre-restore graph onto the
    /// restored data plane. Only a restart reconnects the pool.
    db_replaced: Arc<AtomicBool>,
    /// Compiled in-memory static DNS host records served on `dns_hosts_addr`.
    pub dns_hosts: crate::dns_server::SharedDnsHosts,
    /// Listen address (`host:port`) of the embedded local DNS hosts responder.
    pub dns_hosts_addr: String,
}

impl AppState {
    pub fn new(pool: SqlitePool, jwt_secret: String) -> Self {
        Self {
            pool,
            jwt_secret: Arc::new(jwt_secret),
            prober_bin: resolve_prober_bin(std::env::current_exe().ok()),
            runtime_lock: Arc::new(Mutex::new(())),
            update_lock: Arc::new(Mutex::new(())),
            subscription_refreshes: Arc::default(),
            db_replaced: Arc::new(AtomicBool::new(false)),
            dns_hosts: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            dns_hosts_addr: crate::dns_server::resolve_dns_hosts_addr(),
        }
    }

    pub(crate) async fn lock_subscription_refresh(&self, id: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut active = self.subscription_refreshes.lock().await;
            active.retain(|_, lock| lock.strong_count() > 0);
            if let Some(lock) = active.get(id).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(Mutex::new(()));
                active.insert(id.to_string(), Arc::downgrade(&lock));
                lock
            }
        };
        lock.lock_owned().await
    }

    /// Record that the database file was swapped by a restore.
    pub fn mark_database_replaced(&self) {
        self.db_replaced.store(true, Ordering::SeqCst);
    }

    /// Whether a restore replaced the database file in this process lifetime.
    pub fn database_replaced(&self) -> bool {
        self.db_replaced.load(Ordering::SeqCst)
    }
}

/// Resolve the path to the `chaos-prober` binary.
///
/// Order:
/// 1. `CHAOS_PROBER_BIN` environment variable
/// 2. `chaos-prober` next to the running `chaos-api` executable (installed package layout)
/// 3. `/usr/lib/chaos/bin/chaos-prober`
/// 4. `third_party/chaos-prober` relative to cwd (development layout)
fn resolve_prober_bin(current_exe: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CHAOS_PROBER_BIN") {
        let path = path.to_string_lossy();
        let path = path.trim();
        if !path.is_empty() {
            let p = PathBuf::from(path);
            if p.is_file() {
                return Some(p);
            }
        }
    }

    let candidates = [
        current_exe
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .map(|dir| dir.join("chaos-prober")),
        Some(PathBuf::from("/usr/lib/chaos/bin/chaos-prober")),
        Some(PathBuf::from("third_party/chaos-prober")),
    ];

    candidates.into_iter().flatten().find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex as StdMutex;

    static ENV_LOCK: StdMutex<()> = StdMutex::new(());

    /// Every test here reads or writes the process-global `CHAOS_PROBER_BIN`,
    /// so all of them run under `ENV_LOCK` and clear the variable first.
    fn with_clean_prober_env<T>(body: impl FnOnce() -> T) -> T {
        let guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        // SAFETY: serialized by ENV_LOCK while process-global env is mutated.
        unsafe { std::env::remove_var("CHAOS_PROBER_BIN") };
        let value = body();
        unsafe { std::env::remove_var("CHAOS_PROBER_BIN") };
        drop(guard);
        value
    }

    #[test]
    fn resolves_prober_next_to_api_binary() {
        let dir = std::env::temp_dir().join(format!("chaos-prober-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let prober = dir.join("chaos-prober");
        fs::write(&prober, b"").unwrap();

        let resolved = with_clean_prober_env(|| resolve_prober_bin(Some(dir.join("chaos-api"))));
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(resolved.as_deref(), Some(prober.as_path()));
    }

    #[test]
    fn env_override_takes_precedence() {
        let dir =
            std::env::temp_dir().join(format!("chaos-prober-env-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let sibling = dir.join("chaos-prober");
        let override_path = dir.join("custom-prober");
        fs::write(&sibling, b"sibling").unwrap();
        fs::write(&override_path, b"override").unwrap();

        let resolved = with_clean_prober_env(|| {
            // SAFETY: serialized by ENV_LOCK while process-global env is mutated.
            unsafe { std::env::set_var("CHAOS_PROBER_BIN", &override_path) };
            resolve_prober_bin(Some(dir.join("chaos-api")))
        });

        let _ = fs::remove_dir_all(&dir);
        assert_eq!(resolved.as_deref(), Some(override_path.as_path()));
    }
}
