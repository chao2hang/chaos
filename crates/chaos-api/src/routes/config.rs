//! Config import/export: download current dae config or import an existing one.

use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use chaos_core::config_render::{render_dae_config_with_network, NodeForConfig};

use crate::auth::AdminUser;
use crate::error::ApiError;
use crate::locale::RequestLocale;
use crate::routes::network::load_network_config;
use crate::routes::runtime::load_config_plane;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct ImportConfigRequest {
    /// Raw dae config content to parse and import.
    pub content: String,
}

#[derive(Debug, Serialize)]
pub struct ImportConfigResponse {
    pub ok: bool,
    pub nodes_imported: usize,
    pub message: String,
}

/// Export the currently published dae configuration plane (same path as apply).
async fn export_config(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
) -> Result<Response, ApiError> {
    // Rendering reads nodes, the published plan, DNS and the network document as
    // separate queries. Without the lock a publish/apply can commit between
    // them, so the file the operator downloads is a mixture of two generations
    // and does not match anything that ever ran.
    let _runtime_guard = state.runtime_lock.lock().await;
    // After a restore the pool answers from the previous inode, so this export
    // would hand out the pre-restore config with a fresh filename.
    if state.database_replaced() {
        return Err(ApiError::conflict("database_restart_required", locale));
    }
    let nodes = chaos_store::nodes::list_nodes(&state.pool).await?;
    let for_config: Vec<NodeForConfig> = nodes
        .iter()
        .map(|n| NodeForConfig {
            id: n.id.clone(),
            name: n.name.clone(),
            link: n.link.clone(),
        })
        .collect();

    let plane = load_config_plane(&state, locale).await?;
    let network = load_network_config(&state).await?;
    let content = render_dae_config_with_network(&for_config, &plane, &network);

    let filename = format!(
        "chaos_config_{}.dae",
        chrono::Utc::now().format("%Y%m%d_%H%M%S")
    );

    Ok((
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                &format!("attachment; filename=\"{filename}\""),
            ),
        ],
        content,
    )
        .into_response())
}

/// Import is not implemented yet — return 501 instead of a false success.
async fn import_config(
    _admin: AdminUser,
    RequestLocale(locale): RequestLocale,
    Json(body): Json<ImportConfigRequest>,
) -> Result<Json<ImportConfigResponse>, ApiError> {
    let content = body.content.trim();
    if content.is_empty() {
        return Err(ApiError::bad_request("empty_config", locale));
    }

    Err(ApiError::not_implemented("not_implemented", locale))
}

pub fn config_router() -> Router<AppState> {
    Router::new()
        .route("/config/export", get(export_config))
        .route("/config/import", post(import_config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use chaos_store::{connect, migrate};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use crate::auth::{auth_router, issue_token};

    async fn test_app() -> (Router, AppState) {
        let pool = connect("sqlite::memory:").await.unwrap();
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
        let app = Router::new()
            .nest("/api/v1/auth", auth_router())
            .nest("/api/v1", config_router())
            .with_state(state.clone());
        (app, state)
    }

    /// Export renders nodes + published plan + DNS + network from four separate
    /// reads; a publish landing between them yields a file that matches no
    /// generation that ever ran. It must hold the runtime lock.
    #[tokio::test]
    async fn export_waits_for_the_runtime_lock() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        let guard = state.runtime_lock.clone().lock_owned().await;

        let pending = tokio::spawn(
            app.oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/config/export")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            ),
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), pending)
                .await
                .is_err(),
            "GET /config/export completed while the runtime lock was held"
        );
        drop(guard);
    }

    /// After a restore the pool answers from the previous inode: an export would
    /// hand out the pre-restore config under a fresh filename.
    #[tokio::test]
    async fn export_after_a_restore_requires_a_restart() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        state.mark_database_replaced();

        let res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/config/export")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "database_restart_required");
    }
}
