//! chaos-api — REST JSON API on 0.0.0.0:2030.

#[cfg(not(unix))]
compile_error!(
    "chaos-api is Unix-only: it drives the dae data plane through POSIX process and \
     network primitives. Windows support was removed in 0.1.27."
);

mod auth;
mod error;
mod health;
mod http;
mod locale;
mod routes;
mod state;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use tower::ServiceExt;
use tower_http::compression::predicate::{NotForContentType, Predicate, SizeAbove};
use tower_http::compression::CompressionLayer;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;

use auth::{auth_router, load_or_create_jwt_secret};
use health::health_router;
use routes::backup::backup_router;
use routes::config::config_router;
use routes::dns::dns_router;
use routes::groups::groups_router;
use routes::latency::latency_router;
use routes::network::network_router;
use routes::nodes::nodes_router;
use routes::orchestration::orchestration_router;
use routes::profiles::profiles_router;
use routes::routing::routing_router;
use routes::runtime::runtime_router;
use routes::subscriptions::subscriptions_router;
use routes::update::update_router;
use routes::users::users_router;
use state::AppState;

/// Handle `--version` / `--help` without starting the server. Without this,
/// running `chaos-api --version` boots the whole process and then fails with
/// `Address already in use` whenever a server is already running.
fn handle_cli_flags() -> Option<i32> {
    let arg = std::env::args().nth(1)?;
    match arg.as_str() {
        "-V" | "--version" => {
            println!("chaos {}", env!("CARGO_PKG_VERSION"));
            Some(0)
        }
        "-h" | "--help" => {
            println!(
                "chaos-api {version}

USAGE:
    chaos-api [OPTIONS]

OPTIONS:
    -h, --help       Print this help
    -V, --version    Print version

ENVIRONMENT:
    CHAOS_BIND               Listen address (default 0.0.0.0:2030)
    CHAOS_DATABASE_URL       SQLite URL (default sqlite:./data/chaos.db?mode=rwc)
    CHAOS_WEB_DIR            Directory of the packaged web UI
    CHAOS_DAE_LOG_LEVEL      dae log level (trace|debug|info|warn|error|fatal)
    CHAOS_DAE_LOG_MAX_BYTES  dae.log rotation threshold in bytes
    CHAOS_DAE_ALLOW_SUDO     Allow dae to manage sudo-backed operations
    RUST_LOG                 tracing filter (default info)",
                version = env!("CARGO_PKG_VERSION")
            );
            Some(0)
        }
        _ => None,
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if let Some(code) = handle_cli_flags() {
        std::process::exit(code);
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let database_url = std::env::var("CHAOS_DATABASE_URL")
        .unwrap_or_else(|_| "sqlite:./data/chaos.db?mode=rwc".to_string());

    let pool = chaos_store::connect(&database_url).await?;
    chaos_store::migrate(&pool).await?;

    let jwt_secret = load_or_create_jwt_secret()?;
    // Hash the dummy password used by the login timing defence now, so the
    // first login of the process does not pay for it and stand out.
    auth::warm_password_verifier();
    let state = AppState::new(pool, jwt_secret);
    routes::orchestration::recover_pending_publication(&state).await?;
    // dae FATALs at startup when routing rules reference geoip()/geosite() and
    // the datasets are absent; make sure they exist before autostarting dae.
    routes::runtime::ensure_geo_datasets().await;
    routes::runtime::restore_persisted_runtime().await;

    let mut app = Router::new()
        .nest("/api/v1/auth", auth_router())
        .nest(
            "/api/v1",
            health_router()
                .merge(nodes_router())
                .merge(subscriptions_router())
                .merge(latency_router())
                .merge(runtime_router())
                .merge(groups_router())
                .merge(routing_router())
                .merge(orchestration_router())
                .merge(dns_router())
                .merge(network_router())
                // Admin ops: backup/restore + config export. Profiles available for multi-config API.
                .merge(profiles_router())
                .merge(backup_router())
                .merge(config_router())
                .merge(users_router())
                .merge(update_router()),
        )
        .layer(TraceLayer::new_for_http())
        .with_state(state.clone());

    // Release installs set CHAOS_WEB_DIR to the packaged SvelteKit static build.
    if let Some(web_dir) = std::env::var_os("CHAOS_WEB_DIR").map(PathBuf::from) {
        if web_dir.is_dir() {
            tracing::info!(path = %web_dir.display(), "serving web UI");
            app = app.fallback(move |req: Request<Body>| {
                let web_dir = web_dir.clone();
                async move { serve_web_ui(web_dir, req).await }
            });
        } else {
            tracing::warn!(
                path = %web_dir.display(),
                "CHAOS_WEB_DIR is set but is not a directory; UI will not be served"
            );
        }
    }

    // The SvelteKit bundle is 620 KB of JS split over ~50 chunks and every page
    // navigates to a fresh set; without this, a cold load ships ~280 KB of
    // uncompressed JavaScript on a LAN-only box and far more over the tunnel.
    // Skip already-compressed archives (backup download is application/gzip) and
    // image/SSE/gRPC responses, which gain nothing or break.
    let compressible = SizeAbove::new(1024)
        .and(NotForContentType::GRPC)
        .and(NotForContentType::IMAGES)
        .and(NotForContentType::SSE)
        .and(NotForContentType::const_new("application/gzip"));
    app = app.layer(CompressionLayer::new().compress_when(compressible));

    // Spawn background subscription auto-refresh task.
    spawn_subscription_refresh_task(state);

    let addr: SocketAddr = std::env::var("CHAOS_BIND")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 2030)));

    tracing::info!("listening on http://{addr}");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    // `ConnectInfo` gives handlers the peer socket address, which the login
    // rate limiter uses to key attempts by client IP instead of by username.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// Cache policy for one packaged asset.
///
/// `/_app/immutable/*` filenames carry a content hash, so they can never change
/// under the same URL — cache them forever. HTML references those hashes, so it
/// must revalidate, otherwise a deploy leaves browsers holding markup that
/// points at chunks the new build no longer ships. Everything else (favicon,
/// robots.txt) gets a short TTL.
fn static_cache_policy(path: &str) -> &'static str {
    if path.starts_with("/_app/immutable/") {
        "public, max-age=31536000, immutable"
    } else if path.ends_with(".html") || path == "/" {
        "no-cache"
    } else {
        "public, max-age=300"
    }
}

fn with_static_cache(path: &str, mut response: Response) -> Response {
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static(static_cache_policy(path)),
    );
    response
}

/// Serve packaged SvelteKit static assets.
/// Maps extensionless routes like `/dashboard` → `dashboard.html`, then SPA fallback.
async fn serve_web_ui(web_dir: PathBuf, req: Request<Body>) -> Response {
    let path = req.uri().path().to_string();
    let index = web_dir.join("index.html");

    // Never SPA-fallback API paths (or they look like 200 HTML success).
    if path == "/api" || path.starts_with("/api/") {
        return StatusCode::NOT_FOUND.into_response();
    }

    // SvelteKit's default is `trailingSlash: 'never'`, and the prerendered
    // files reference their assets relative (`./_app/...`), so serving
    // `dashboard.html` at `/dashboard/` makes the browser look for
    // `/dashboard/_app/...` and 404 the entire bundle. Redirect instead of
    // serving, or a pasted `/nodes/` link dies on a blank page.
    if path.len() > 1 && path.ends_with('/') {
        let trimmed = path.trim_end_matches('/');
        if web_dir
            .join(format!("{}.html", trimmed.trim_start_matches('/')))
            .is_file()
        {
            let query = req
                .uri()
                .query()
                .map(|q| format!("?{q}"))
                .unwrap_or_default();
            let location = format!("{trimmed}{query}");
            return Response::builder()
                .status(StatusCode::PERMANENT_REDIRECT)
                .header(axum::http::header::LOCATION, location)
                .header(axum::http::header::CACHE_CONTROL, "public, max-age=300")
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
    }

    // Extensionless app routes: try sibling `.html` first (adapter-static prerender).
    let route_path = path.clone();
    if route_path != "/"
        && !route_path.ends_with('/')
        && !Path::new(&route_path)
            .extension()
            .is_some_and(|ext| !ext.is_empty())
    {
        let html_uri = format!("{route_path}.html");
        if let Ok(uri) = html_uri.parse::<Uri>() {
            let mut html_req = Request::builder()
                .method(req.method().clone())
                .uri(uri)
                .body(Body::empty())
                .unwrap_or_else(|_| Request::new(Body::empty()));
            *html_req.headers_mut() = req.headers().clone();
            let dir = ServeDir::new(&web_dir);
            // ServeDir::oneshot is infallible (Infallible error type).
            let res = dir
                .oneshot(html_req)
                .await
                .unwrap_or_else(|never| match never {});
            if res.status() != StatusCode::NOT_FOUND {
                let served = format!("{route_path}.html");
                return with_static_cache(&served, res.into_response());
            }
        }
    }

    // Exact file / directory / assets
    let dir = ServeDir::new(&web_dir).append_index_html_on_directories(true);
    let res = dir
        .oneshot(req)
        .await
        .unwrap_or_else(|never| match never {});
    if res.status() != StatusCode::NOT_FOUND {
        return with_static_cache(&path, res.into_response());
    }

    // Hashed build assets are immutable and must never resolve to the HTML
    // shell: a stale tab asking for a chunk that the last deploy removed would
    // otherwise get `200 text/html`, which the browser refuses as a module (MIME
    // check) and the page dies with a bare "500 Internal Error" and no hint that
    // a reload fixes it. A plain 404 lets `import()` fail fast and keeps the
    // devtools/network panel honest.
    if path.starts_with("/_app/") || path.starts_with("/assets/") {
        return StatusCode::NOT_FOUND.into_response();
    }

    // SPA fallback shell.
    //
    // Every app route is prerendered to its own `.html` (13 of them), so a path
    // that reaches here has no page behind it: serve the shell anyway so the
    // client router can render the localized error page, but say 404. Returning
    // 200 made `/favicon.ico` and any typo look like a healthy page to uptime
    // checks and crawlers.
    if index.is_file() {
        let file = ServeFile::new(index);
        let res = file
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap_or_else(|never| match never {});
        let mut response = with_static_cache("/", res.into_response());
        *response.status_mut() = StatusCode::NOT_FOUND;
        return response;
    }

    StatusCode::NOT_FOUND.into_response()
}

/// Background task that checks for subscriptions due for auto-refresh every 5 minutes.
fn spawn_subscription_refresh_task(state: AppState) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
        // Skip the first immediate tick.
        interval.tick().await;
        loop {
            interval.tick().await;
            if let Err(e) = refresh_due_subscriptions(&state).await {
                tracing::warn!(error = %e, "subscription auto-refresh cycle failed");
            }
        }
    });
}

async fn refresh_due_subscriptions(state: &AppState) -> anyhow::Result<()> {
    let due = chaos_store::list_subscriptions_due_for_refresh(&state.pool).await?;
    if due.is_empty() {
        return Ok(());
    }
    tracing::info!(count = due.len(), "auto-refreshing subscriptions");

    for sub in due {
        // Subscription URLs embed their access token in the path, so log a
        // redacted form (host only) instead of the credential-bearing URL.
        tracing::info!(
            id = %sub.id,
            url = %chaos_core::subscription::redact_subscription_url_for_log(&sub.url),
            "refreshing subscription"
        );
        match fetch_and_replace_subscription(state, &sub).await {
            Ok(node_count) => {
                tracing::info!(id = %sub.id, node_count, "subscription refreshed");
            }
            Err(e) => {
                tracing::warn!(id = %sub.id, error = %e, "subscription refresh failed");
                let _ =
                    chaos_store::update_subscription_meta(&state.pool, &sub.id, "refresh_failed")
                        .await;
            }
        }
        // Mark as refreshed (or failed) and schedule next.
        let _ = chaos_store::mark_subscription_refreshed(&state.pool, &sub.id).await;
    }
    Ok(())
}

/// Refresh one subscription. Delegates to the same store+guard logic as the
/// manual refresh endpoint: unchanged links keep their node ids (so group and
/// plan references survive), and a refresh that would delete nodes still
/// referenced by the published plan, an orchestration document, or a source
/// group fails closed instead of silently dropping configured members.
async fn fetch_and_replace_subscription(
    state: &AppState,
    sub: &chaos_store::Subscription,
) -> anyhow::Result<usize> {
    let (_, nodes) = crate::routes::subscriptions::fetch_and_replace_nodes(
        state,
        &sub.id,
        sub.tag.as_deref(),
        &sub.url,
        chaos_i18n::Locale::En,
    )
    .await?;
    Ok(nodes.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests share one process, so each case needs its own copy of the build
    /// output or they delete each other's fixture mid-assert.
    fn web_dir(case: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("chaos-web-{}-{case}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("_app/immutable/chunks")).unwrap();
        std::fs::write(
            dir.join("index.html"),
            "<!doctype html><html><body>shell</body></html>",
        )
        .unwrap();
        std::fs::write(
            dir.join("dashboard.html"),
            "<!doctype html><body>board</body>",
        )
        .unwrap();
        std::fs::write(
            dir.join("_app/immutable/chunks/live.js"),
            "export const x = 1;\n",
        )
        .unwrap();
        dir
    }

    async fn get(dir: &Path, uri: &str) -> (StatusCode, String, String) {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let res = serve_web_ui(dir.to_path_buf(), req).await;
        let status = res.status();
        let content_type = res
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            content_type,
            String::from_utf8_lossy(&bytes).to_string(),
        )
    }

    #[tokio::test]
    async fn missing_hashed_asset_is_not_spa_fallback() {
        // A tab left open across a deploy asks for a chunk the build no longer
        // ships. Returning the HTML shell with 200 makes the browser refuse the
        // module on the MIME check and the page shows "500 Internal Error"; a
        // 404 lets the import fail as a plain network error.
        let dir = web_dir("missing-asset");
        let (status, content_type, _) = get(&dir, "/_app/immutable/chunks/gone.js").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(content_type.is_empty() || !content_type.contains("text/html"));
    }

    #[tokio::test]
    async fn live_asset_and_prerendered_page_still_serve() {
        let dir = web_dir("live-asset");
        let (status, content_type, body) = get(&dir, "/_app/immutable/chunks/live.js").await;
        assert_eq!(status, StatusCode::OK);
        assert!(content_type.contains("javascript"));
        assert!(body.contains("export const x"));

        let (status, _, body) = get(&dir, "/dashboard").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("board"));
    }

    #[tokio::test]
    async fn hashed_assets_are_immutable_and_markup_revalidates() {
        // Without this a browser keeps a cached HTML shell pointing at the
        // previous build's chunk hashes and every page load after a deploy dies
        // on a module that no longer exists.
        let dir = web_dir("cache-headers");
        let req = Request::builder()
            .uri("/_app/immutable/chunks/live.js")
            .body(Body::empty())
            .unwrap();
        let res = serve_web_ui(dir.clone(), req).await;
        assert_eq!(
            res.headers()
                .get(axum::http::header::CACHE_CONTROL)
                .unwrap(),
            "public, max-age=31536000, immutable"
        );

        let (status, _, _) = get(&dir, "/dashboard").await;
        assert_eq!(status, StatusCode::OK);
        let req = Request::builder()
            .uri("/dashboard")
            .body(Body::empty())
            .unwrap();
        let res = serve_web_ui(dir, req).await;
        assert_eq!(
            res.headers()
                .get(axum::http::header::CACHE_CONTROL)
                .unwrap(),
            "no-cache"
        );
    }

    #[tokio::test]
    async fn trailing_slash_redirects_to_the_prerendered_page() {
        // Serving `dashboard.html` at `/dashboard/` breaks every relative
        // `./_app/...` asset URL in it (the browser requests
        // `/dashboard/_app/...`), so the request must be redirected before the
        // build output is ever handed over.
        let dir = web_dir("trailing-slash");
        let req = Request::builder()
            .uri("/dashboard/")
            .body(Body::empty())
            .unwrap();
        let res = serve_web_ui(dir.clone(), req).await;
        assert_eq!(res.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(
            res.headers().get(axum::http::header::LOCATION).unwrap(),
            "/dashboard"
        );

        let req = Request::builder()
            .uri("/dashboard/?x=1")
            .body(Body::empty())
            .unwrap();
        let res = serve_web_ui(dir, req).await;
        assert_eq!(
            res.headers().get(axum::http::header::LOCATION).unwrap(),
            "/dashboard?x=1"
        );
    }

    #[tokio::test]
    async fn unknown_client_route_gets_the_shell_but_says_404() {
        // The shell has to reach the browser so the client router can render the
        // localized error page, but the status must not claim success: uptime
        // checks and crawlers read the status, not the React tree.
        let dir = web_dir("client-route");
        let (status, _, body) = get(&dir, "/definitely-not-a-page").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("shell"));
    }
}
