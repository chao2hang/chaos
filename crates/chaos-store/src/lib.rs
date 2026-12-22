//! chaos-store — SQLite pool, migrations, and row models.

#[cfg(not(unix))]
compile_error!(
    "chaos-store is Unix-only: chaos is a Linux dae control plane. Windows support \
     was removed in 0.1.27."
);

pub mod api_keys;
pub mod config_plane;
pub mod config_profiles;
pub mod latency;
mod models;
pub mod nodes;
pub mod subscriptions;
pub mod users;

pub use api_keys::{
    create_api_key, find_active_api_key, list_api_keys, revoke_api_key, touch_api_key, ApiKey,
};
pub use config_plane::{
    add_group_member, clear_groups, delete_group, delete_meta, ensure_config_defaults, get_meta,
    insert_group, list_all_group_members, list_dns_hosts, list_dns_rules, list_dns_upstreams,
    list_group_members, list_groups, list_routing_rules, publish_orchestration_v2,
    remove_group_member, replace_dns, replace_dns_hosts, replace_group_members,
    replace_routing_rules, restore_orchestration_publication,
    set_member_weight, set_meta, snapshot_orchestration_publication, update_group,
    OrchestrationPublicationSnapshot, PublishedGroup, PublishedOrchestration,
    PublishedOrchestrationPlan, PublishedRoutingRule, META_DNS_FALLBACK, META_NETWORK_DOCUMENT,
    META_ORCHESTRATION_DRAFT, META_ORCHESTRATION_FLOW, META_ORCHESTRATION_FLOW_LEGACY,
    META_ORCHESTRATION_NEEDS_REPUBLISH, META_ORCHESTRATION_PENDING, META_ORCHESTRATION_PLAN,
    META_ORCHESTRATION_V2_INITIALIZED, META_ROUTING_FALLBACK,
};
pub use config_profiles::{
    activate_profile, create_profile, delete_profile, get_active_profile, get_profile,
    list_profiles, update_profile, ConfigProfile,
};
pub use latency::{list_latency_results, list_latency_results_for_ids, upsert_latency_result};
pub use models::{
    now_rfc3339, parse_rfc3339, DnsHost, DnsRule, DnsUpstream, Group, GroupMember, LatencyResult,
    Node, RoutingRule, Subscription, User,
};
pub use nodes::{
    delete_node, get_node, insert_node, insert_node_with_id, list_nodes, update_node,
    update_node_country_code, NewNode, UpdateNode,
};
pub use subscriptions::{
    delete_subscription, get_subscription, insert_subscription, list_subscriptions,
    list_subscriptions_due_for_refresh, mark_subscription_refreshed, replace_subscription_nodes,
    set_subscription_refresh_schedule, update_subscription_meta, NewSubscriptionNode,
};
pub use users::{
    count_users, create_admin_user, create_first_admin_user, create_user, create_user_with_role,
    delete_user, find_user_by_id, find_user_by_username, list_users, update_user_password,
};

use anyhow::{Context, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// Connect to SQLite using `database_url` (e.g. `sqlite:./data/chaos.db?mode=rwc`
/// or `sqlite::memory:`). Creates the parent directory for file-backed URLs.
pub async fn connect(database_url: &str) -> Result<SqlitePool> {
    let options = SqliteConnectOptions::from_str(database_url)
        .with_context(|| format!("invalid database URL: {database_url}"))?
        .create_if_missing(true)
        .foreign_keys(true);
    let in_memory = database_url.split_once('?').is_some_and(|(_, query)| {
        form_urlencoded::parse(query.as_bytes())
            .any(|(key, value)| key == "mode" && value == "memory")
    });
    if let Some(parent) = options
        .get_filename()
        .parent()
        .filter(|p| !in_memory && !p.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).with_context(|| {
            format!("failed to create database directory: {}", parent.display())
        })?;
    }

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await
        .with_context(|| format!("failed to connect to database: {database_url}"))?;

    if let Some(path) = database_file(&pool).await? {
        secure_database_paths(&path)?;
    }

    Ok(pool)
}

fn secure_database_paths(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for candidate in [
        path.to_path_buf(),
        Path::new(&format!("{}-wal", path.display())).to_path_buf(),
        Path::new(&format!("{}-shm", path.display())).to_path_buf(),
    ] {
        if candidate.exists() {
            std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("chmod database file {}", candidate.display()))?;
        }
    }
    Ok(())
}

/// Resolve the actual main database opened by SQLite, not a second parsing of
/// its URL (which can contain percent escapes, URI parameters, or a relative
/// filename). An empty filename is SQLite's representation of a non-file DB.
/// A file-backed database that cannot be resolved is an error, not a memory DB.
pub async fn database_file(pool: &SqlitePool) -> Result<Option<PathBuf>> {
    let path: String =
        sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
            .fetch_one(pool)
            .await
            .context("locate SQLite main database")?;
    if path.is_empty() {
        return Ok(None);
    }
    let path = tokio::fs::canonicalize(&path)
        .await
        .with_context(|| format!("resolve SQLite database file {path}"))?;
    if !tokio::fs::metadata(&path).await?.is_file() {
        anyhow::bail!("SQLite database path is not a file: {}", path.display());
    }
    Ok(Some(path))
}

/// Migrations compiled into this binary. Kept in one place so `migrate()` and
/// [`schema_version`] can never disagree about what this build understands.
static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Run embedded migrations from `./migrations` (relative to this crate).
pub async fn migrate(pool: &SqlitePool) -> Result<()> {
    match MIGRATOR.run(pool).await {
        Ok(()) => {}
        // A downgrade (or a database restored from a newer release) hits this:
        // sqlx refuses to open a schema that has applied migrations it does not
        // ship. The raw error names only the version number, so say what to do
        // with it — systemd will retry this binary forever otherwise.
        Err(error @ sqlx::migrate::MigrateError::VersionMissing(version))
            if version > schema_version() =>
        {
            return Err(error).with_context(|| {
                format!(
                    "database schema is at migration {version}, newer than this build (max {}); \
                     this binary cannot serve that database — deploy the newer chaos release, or \
                     restore the database backup taken before the upgrade",
                    schema_version()
                )
            });
        }
        Err(error) => {
            return Err(error).context("failed to run database migrations");
        }
    }
    ensure_config_defaults(pool)
        .await
        .context("failed to seed config defaults")?;
    Ok(())
}

pub async fn preflight_migrations(pool: &SqlitePool) -> Result<()> {
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(pool)
            .await?;
    if let Some(version) = versions.last().copied().filter(|&v| v > schema_version()) {
        return Err(sqlx::migrate::MigrateError::VersionMissing(version).into());
    }
    // SQLx can replay a missing idempotent migration, hiding a gap in the backup's history.
    if versions.is_empty()
        || !MIGRATOR
            .iter()
            .filter(|migration| !migration.migration_type.is_down_migration())
            .map(|migration| migration.version)
            .take(versions.len())
            .eq(versions)
    {
        anyhow::bail!("backup migration history is not a prefix of the embedded migrations");
    }
    migrate(pool).await
}

/// Highest migration version this binary knows. A database that has applied a
/// *newer* migration cannot be served by this build: sqlx aborts with
/// `VersionMissing` and the service crash-loops on start. Callers that import a
/// database written elsewhere (backup restore) compare against this.
pub fn schema_version() -> i64 {
    MIGRATOR
        .migrations
        .iter()
        .map(|migration| migration.version)
        .max()
        .unwrap_or(0)
}

/// Tables every chaos database carries, at any migration version (created by
/// migrations 001–003 and never dropped). A SQLite file that lacks one of them
/// is not a chaos database, even if it happens to hold a `_sqlx_migrations`
/// table.
pub const CORE_TABLES: &[&str] = &[
    "users",
    "subscriptions",
    "nodes",
    "latency_results",
    "groups",
    "routing_rules",
    "dns_upstreams",
    "dns_rules",
    "config_meta",
    "group_members",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn database_file_uses_sqlite_main_filename_not_the_url() {
        use std::os::unix::fs::PermissionsExt;

        let relative = PathBuf::from(format!("target/chaos-db-path-{}", uuid::Uuid::new_v4()));
        let dir = relative.join("data space");
        let db = dir.join("a b?#.db");
        let pool = connect(&format!(
            "sqlite://{}/data%20space/a%20b%3F%23.db?mode=rwc",
            relative.display()
        ))
        .await
        .unwrap();
        assert_eq!(
            database_file(&pool).await.unwrap(),
            Some(db.canonicalize().unwrap())
        );
        assert_eq!(db.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        // A path that is no longer a database file is an error, not an in-memory
        // database. A directory keeps this deterministic: the pool may recreate a
        // deleted file via `create_if_missing` when it replaces a failed connection.
        std::fs::rename(&db, dir.join("moved.db")).unwrap();
        std::fs::create_dir(&db).unwrap();
        assert!(database_file(&pool).await.is_err());
        pool.close().await;
        std::fs::remove_dir_all(&relative).unwrap();

        let named_memory = format!(
            "sqlite://{}/named?mode=m%65mory&cache=shared",
            relative.display()
        );
        for url in ["sqlite::memory:", named_memory.as_str()] {
            let pool = connect(url).await.unwrap();
            assert_eq!(database_file(&pool).await.unwrap(), None);
        }
        assert!(!relative.exists());
    }

    #[tokio::test]
    async fn migrate_creates_users_table() {
        let pool = connect("sqlite::memory:").await.unwrap();
        migrate(&pool).await.unwrap();
        let n: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n.0, 0);
    }

    /// Upgrade path: a database created by the release *before* `009_api_keys`
    /// must keep every row and pick up the new table, without
    /// `ensure_config_defaults` re-seeding a group or routing rule over what the
    /// operator already had.
    #[tokio::test]
    async fn migrate_upgrades_a_pre_api_keys_database() {
        let dir = std::env::temp_dir().join(format!("chaos-store-upgrade-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Rebuild the 0.1.36 schema (migrations 001–008) with sqlx itself, so the
        // checksums recorded in `_sqlx_migrations` match the files this binary
        // ships and the upgrade only has to apply 009.
        let old = [
            ("001_init.sql", include_str!("../migrations/001_init.sql")),
            (
                "002_groups_routing_dns.sql",
                include_str!("../migrations/002_groups_routing_dns.sql"),
            ),
            (
                "003_group_members.sql",
                include_str!("../migrations/003_group_members.sql"),
            ),
            (
                "004_user_role.sql",
                include_str!("../migrations/004_user_role.sql"),
            ),
            (
                "005_node_country_code.sql",
                include_str!("../migrations/005_node_country_code.sql"),
            ),
            (
                "006_subscription_schedule.sql",
                include_str!("../migrations/006_subscription_schedule.sql"),
            ),
            (
                "007_config_profiles.sql",
                include_str!("../migrations/007_config_profiles.sql"),
            ),
            (
                "008_traffic_stats.sql",
                include_str!("../migrations/008_traffic_stats.sql"),
            ),
        ];
        let migrations_dir = dir.join("migrations");
        std::fs::create_dir_all(&migrations_dir).unwrap();
        for (name, sql) in old {
            std::fs::write(migrations_dir.join(name), sql).unwrap();
        }

        let db = dir.join("chaos.db");
        let pool = connect(&format!("sqlite:{}", db.display())).await.unwrap();
        sqlx::migrate::Migrator::new(migrations_dir.as_path())
            .await
            .unwrap()
            .run(&pool)
            .await
            .unwrap();

        // Data an operator would have at 0.1.36: an admin, a node, a group with a
        // member, and a hand-written routing rule.
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at, role)
             VALUES ('u1', 'admin', 'hash', '2026-11-01T00:00:00Z', 'admin')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO nodes (id, name, link, subscription_id, created_at)
             VALUES ('n1', 'Tokyo', 'trojan://u@1.2.3.4:443', NULL, '2026-11-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO groups (id, name, policy, filter_tag, sort_order, created_at)
             VALUES ('g1', 'proxy', 'min_moving_avg', NULL, 0, '2026-11-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO group_members (group_id, node_id, weight, sort_order)
             VALUES ('g1', 'n1', 3, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO routing_rules (id, expression, outbound, sort_order, enabled)
             VALUES ('r1', 'domain(suffix: example.com)', 'proxy', 0, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO config_meta (key, value) VALUES
                ('routing.fallback', 'direct'),
                ('dns.fallback', 'alidns')",
        )
        .execute(&pool)
        .await
        .unwrap();

        // The upgrade under test.
        migrate(&pool).await.unwrap();

        let (keys,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'api_keys'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(keys, 1, "migration 009 must run on an old database");

        let users: Vec<(String, String)> = sqlx::query_as("SELECT id, role FROM users ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(users, vec![("u1".into(), "admin".into())]);

        let nodes: Vec<(String, String)> = sqlx::query_as("SELECT id, name FROM nodes")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(nodes, vec![("n1".into(), "Tokyo".into())]);

        let members: Vec<(String, String, i64)> =
            sqlx::query_as("SELECT group_id, node_id, weight FROM group_members")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            members,
            vec![("g1".into(), "n1".into(), 3)],
            "node weights and membership must survive the upgrade"
        );

        let rules: Vec<(String, String, String)> =
            sqlx::query_as("SELECT id, expression, outbound FROM routing_rules")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            rules,
            vec![(
                "r1".into(),
                "domain(suffix: example.com)".into(),
                "proxy".into()
            )],
            "an upgrade must not re-seed or rewrite the operator's routing rules"
        );
        assert_eq!(
            get_meta(&pool, "routing.fallback")
                .await
                .unwrap()
                .as_deref(),
            Some("direct")
        );

        let groups = list_groups(&pool).await.unwrap();
        assert_eq!(groups.len(), 1, "no duplicate `proxy` group after upgrade");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A database from a newer release (or from a manual downgrade) must fail
    /// with an actionable message instead of sqlx's bare `VersionMissing(9)`.
    #[tokio::test]
    async fn migrate_explains_a_schema_from_a_newer_release() {
        let pool = connect("sqlite::memory:").await.unwrap();
        migrate(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
             VALUES (9999, 'from-the-future', 1, x'00', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let error = migrate(&pool)
            .await
            .expect_err("newer schema must be refused");
        let message = format!("{error:#}");
        assert!(message.contains("9999"), "message: {message}");
        assert!(
            message.contains("newer than this build"),
            "message: {message}"
        );
    }

    #[tokio::test]
    async fn migrate_creates_all_tables() {
        let pool = connect("sqlite::memory:").await.unwrap();
        migrate(&pool).await.unwrap();

        for table in [
            "users",
            "subscriptions",
            "nodes",
            "latency_results",
            "groups",
            "routing_rules",
            "dns_upstreams",
            "dns_rules",
            "config_meta",
            "api_keys",
        ] {
            let n: (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&pool)
                .await
                .unwrap_or_else(|e| panic!("table {table} missing: {e}"));
            if matches!(
                table,
                "users" | "subscriptions" | "nodes" | "latency_results"
            ) {
                assert_eq!(n.0, 0, "expected empty {table}");
            }
        }
        let groups = list_groups(&pool).await.unwrap();
        assert_eq!(groups[0].name, "proxy");
    }
}
