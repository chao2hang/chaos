//! Node list / import / update / delete routes (auth required).

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use chaos_i18n::error_message;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use chaos_store::{
    delete_node, get_node, insert_node_with_id, list_nodes, update_node, NewNode, Node, UpdateNode,
};

use crate::auth::{AdminUser, AuthUser};
use crate::error::ApiError;
use crate::locale::RequestLocale;
use crate::routes::orchestration::{
    active_plan_references_any_node, mark_republish_if_published_node_added,
    mark_republish_if_published_source_changed, orchestration_references_source,
    published_tag_group_membership_changed,
};
use crate::state::AppState;

#[derive(Debug, Serialize)]
pub struct NodeDto {
    pub id: String,
    pub name: String,
    pub tag: Option<String>,
    pub link: String,
    pub protocol: Option<String>,
    pub address: Option<String>,
    pub subscription_id: Option<String>,
    pub created_at: String,
    pub country_code: Option<String>,
    /// Non-empty only on import / edit responses for links whose parameters
    /// the bundled dae silently drops (e.g. hysteria2 salamander obfs).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<ImportWarning>,
}

impl From<Node> for NodeDto {
    fn from(n: Node) -> Self {
        Self {
            id: n.id,
            name: n.name,
            tag: n.tag,
            link: n.link,
            protocol: n.protocol,
            address: n.address,
            subscription_id: n.subscription_id,
            created_at: n.created_at,
            country_code: n.country_code,
            warnings: Vec::new(),
        }
    }
}

/// A compatibility warning attached to an imported/edited node: the link
/// parses, but carries parameters the bundled dae ignores.
#[derive(Debug, Clone, Serialize)]
pub struct ImportWarning {
    pub code: String,
    pub message: String,
}

/// Localized warnings for parameters the bundled dae silently drops.
pub(crate) fn compatibility_warnings(locale: chaos_i18n::Locale, link: &str) -> Vec<ImportWarning> {
    chaos_core::link::link_compatibility_warnings(link)
        .into_iter()
        .map(|code| ImportWarning {
            code: code.to_string(),
            message: chaos_i18n::t(locale, &format!("warning.{code}")),
        })
        .collect()
}

#[derive(Debug, Serialize)]
pub struct ListNodesResponse {
    pub nodes: Vec<NodeDto>,
}

#[derive(Debug, Deserialize)]
pub struct ImportNodesRequest {
    pub links: Vec<ImportLink>,
}

#[derive(Debug, Deserialize)]
pub struct ImportLink {
    pub link: String,
    pub tag: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ImportNodesResponse {
    pub results: Vec<ImportItemResult>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum ImportItemResult {
    Ok {
        ok: bool,
        node: NodeDto,
    },
    Err {
        ok: bool,
        link: String,
        error: ImportErrorBody,
    },
}

#[derive(Debug, Serialize)]
pub struct ImportErrorBody {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct DeleteNodeResponse {
    pub deleted: bool,
}

#[derive(Debug, Deserialize)]
pub struct UpdateNodeRequest {
    /// Optional display name override. When omitted (or blank), name is derived from link tag / protocol.
    pub name: Option<String>,
    /// Optional tag. When omitted, derived from the link fragment when present.
    pub tag: Option<String>,
    /// Replacement share link (required).
    pub link: String,
}

pub fn nodes_router() -> Router<AppState> {
    Router::new()
        .route("/nodes", get(list_nodes_handler).post(import_nodes))
        .route(
            "/nodes/{id}",
            axum::routing::patch(update_node_handler).delete(delete_node_handler),
        )
}

async fn list_nodes_handler(
    _user: AuthUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
) -> Result<Json<ListNodesResponse>, ApiError> {
    let nodes = list_nodes(&state.pool).await?;
    Ok(Json(ListNodesResponse {
        nodes: nodes
            .into_iter()
            .map(|node| {
                let mut dto = NodeDto::from(node);
                // Nodes also arrive through subscription sync, which has no
                // per-node response of its own the user ever reads — the list
                // is where a permanently-broken node must carry its warning.
                dto.warnings = compatibility_warnings(locale, &dto.link);
                dto
            })
            .collect(),
    }))
}

async fn import_nodes(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    Json(body): Json<ImportNodesRequest>,
) -> Result<Json<ImportNodesResponse>, ApiError> {
    if body.links.is_empty() {
        return Err(ApiError::bad_request("invalid_request", locale));
    }

    let _runtime_guard = state.runtime_lock.lock().await;

    let mut results = Vec::with_capacity(body.links.len());

    for item in body.links {
        let raw = item.link.trim();
        if raw.is_empty() {
            results.push(ImportItemResult::Err {
                ok: false,
                link: item.link,
                error: ImportErrorBody {
                    code: "link_required",
                    message: error_message(locale, "link_required"),
                },
            });
            continue;
        }

        let protocol = chaos_core::link::detect_protocol(raw);
        // Require a recognizable scheme for manual imports (MVP).
        if protocol.is_none() {
            results.push(ImportItemResult::Err {
                ok: false,
                link: raw.to_string(),
                error: ImportErrorBody {
                    code: "unrecognized_scheme",
                    message: error_message(locale, "unrecognized_scheme"),
                },
            });
            continue;
        }

        let address = chaos_core::link::detect_address(raw);
        // Manual import: user-supplied tag wins, else extract from link fragment.
        let tag_owned: Option<String> = item
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|s| s.to_string())
            .or_else(|| chaos_core::link::detect_tag(raw));

        let id = Uuid::new_v4().to_string();
        // No subscription-level tag for manual imports.
        let name =
            chaos_core::link::node_name(tag_owned.as_deref(), None, protocol.as_deref(), &id);

        match insert_node_with_id(
            &state.pool,
            Some(id),
            NewNode {
                name: &name,
                tag: tag_owned.as_deref(),
                link: raw,
                protocol: protocol.as_deref(),
                address: address.as_deref(),
                subscription_id: None,
            },
        )
        .await
        {
            Ok(node) => {
                let _ = mark_republish_if_published_node_added(
                    &state,
                    &node.id,
                    node.subscription_id.as_deref(),
                    node.tag.as_deref(),
                )
                .await?;
                let mut dto = NodeDto::from(node);
                dto.warnings = compatibility_warnings(locale, raw);
                results.push(ImportItemResult::Ok {
                    ok: true,
                    node: dto,
                });
            }
            Err(e) => {
                tracing::error!(?e, "insert node failed");
                // A restore replaces the database file under the live pool; the
                // write then fails with SQLITE_READONLY_DBMOVED (1032). Say so
                // instead of the useless "Database error", which the UI shows
                // for every failed link.
                let restart_required = matches!(
                    &e,
                    sqlx::Error::Database(db) if db.code().as_deref() == Some("1032")
                );
                let (code, message) = if restart_required {
                    (
                        "database_restart_required",
                        error_message(locale, "database_restart_required"),
                    )
                } else {
                    ("database_error", error_message(locale, "database_error"))
                };
                results.push(ImportItemResult::Err {
                    ok: false,
                    link: raw.to_string(),
                    error: ImportErrorBody { code, message },
                });
            }
        }
    }

    // GeoIP: look up country codes for successfully imported nodes.
    let geo_pairs: Vec<(String, String)> = results
        .iter()
        .filter_map(|r| match r {
            ImportItemResult::Ok { node, .. } => {
                node.address.as_ref().map(|a| (node.id.clone(), a.clone()))
            }
            _ => None,
        })
        .collect();

    drop(_runtime_guard);

    if chaos_core::geoip::enabled() && !geo_pairs.is_empty() {
        let geo = chaos_core::geoip::batch_lookup_country(&geo_pairs).await;
        for (node_id, cc) in &geo {
            let _ = chaos_store::update_node_country_code(&state.pool, node_id, cc).await;
        }
        // Patch country_code into response DTOs.
        for r in &mut results {
            if let ImportItemResult::Ok { node, .. } = r {
                if let Some(cc) = geo.get(&node.id) {
                    node.country_code = Some(cc.clone());
                }
            }
        }
    }

    Ok(Json(ImportNodesResponse { results }))
}

async fn update_node_handler(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    Path(id): Path<String>,
    Json(body): Json<UpdateNodeRequest>,
) -> Result<Json<NodeDto>, ApiError> {
    let raw = body.link.trim();
    if raw.is_empty() {
        return Err(ApiError::bad_request("link_required", locale));
    }

    let protocol = chaos_core::link::detect_protocol(raw)
        .ok_or_else(|| ApiError::bad_request("unrecognized_scheme", locale))?;
    let address = chaos_core::link::detect_address(raw);

    let existing = get_node(&state.pool, &id)
        .await?
        .ok_or_else(|| ApiError::not_found("not_found", locale))?;

    let explicit_name = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let explicit_tag = body
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    // Prefer explicit tag, else link fragment, else keep previous tag.
    let tag_owned: Option<String> = explicit_tag
        .or_else(|| chaos_core::link::detect_tag(raw))
        .or_else(|| existing.tag.clone());

    let name = if let Some(name) = explicit_name {
        name
    } else {
        chaos_core::link::node_name(tag_owned.as_deref(), None, Some(protocol.as_str()), &id)
    };

    let address_changed = existing.address.as_deref() != address.as_deref();
    let link_changed = existing.link != raw;
    let previous_tag = existing.tag.clone();
    let tag_changed = previous_tag.as_deref() != tag_owned.as_deref();

    let _runtime_guard = state.runtime_lock.lock().await;

    let node = update_node(
        &state.pool,
        &id,
        UpdateNode {
            name: &name,
            tag: tag_owned.as_deref(),
            link: raw,
            protocol: Some(protocol.as_str()),
            address: address.as_deref(),
            clear_country_code: address_changed,
        },
    )
    .await?
    .ok_or_else(|| ApiError::not_found("not_found", locale))?;

    let mut dto = NodeDto::from(node);
    dto.warnings = compatibility_warnings(locale, raw);

    if link_changed {
        let _ = mark_republish_if_published_source_changed(&state, "node", &id).await?;
        let _ = mark_republish_if_published_node_added(
            &state,
            &dto.id,
            dto.subscription_id.as_deref(),
            dto.tag.as_deref(),
        )
        .await?;
    } else if tag_changed {
        // A tag-only edit has no link change to trip the block above, but a
        // tag-filtered source group selects its members from `nodes.tag`: the
        // published plan keeps the old member list, so the node can silently
        // leave (or join) a live group. Republishing is required either way.
        let touched = published_tag_group_membership_changed(
            &state,
            &[previous_tag.as_deref(), dto.tag.as_deref()],
        )
        .await?;
        if touched {
            chaos_store::set_meta(
                &state.pool,
                chaos_store::META_ORCHESTRATION_NEEDS_REPUBLISH,
                "true",
            )
            .await?;
        }
    }

    drop(_runtime_guard);

    if address_changed && chaos_core::geoip::enabled() {
        if let Some(addr) = dto.address.clone() {
            let geo = chaos_core::geoip::batch_lookup_country(&[(dto.id.clone(), addr)]).await;
            if let Some(cc) = geo.get(&dto.id) {
                let _ = chaos_store::update_node_country_code(&state.pool, &dto.id, cc).await;
                dto.country_code = Some(cc.clone());
            }
        }
    }

    Ok(Json(dto))
}

async fn delete_node_handler(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    Path(id): Path<String>,
) -> Result<Json<DeleteNodeResponse>, ApiError> {
    let _runtime_guard = state.runtime_lock.lock().await;
    // `group_members` cascades on node delete, so dropping a node that a source
    // group lists silently strips that member from the group — and, if the
    // group is what the flow references, the graph quietly stops expanding.
    // Subscription refresh has always failed closed on exactly this
    // (`ensure_removed_nodes_unreferenced`); this path did not, so the same
    // deletion was refused through one endpoint and allowed through the other.
    let group_member = chaos_store::list_all_group_members(&state.pool)
        .await?
        .iter()
        .any(|member| member.node_id == id);
    if group_member
        || orchestration_references_source(&state, "node", &id).await?
        || active_plan_references_any_node(&state, &std::iter::once(id.clone()).collect()).await?
    {
        return Err(ApiError::conflict("resource_in_use", locale));
    }
    let deleted = delete_node(&state.pool, &id).await?;
    if !deleted {
        return Err(ApiError::not_found("not_found", locale));
    }
    Ok(Json(DeleteNodeResponse { deleted: true }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use chaos_store::{connect, migrate};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use crate::auth::{auth_router, issue_token, issue_token_role};

    async fn test_app() -> (Router, AppState) {
        let pool = connect("sqlite::memory:").await.unwrap();
        migrate(&pool).await.unwrap();
        // `AdminUser` reads the role from the users table rather than the token,
        // so the non-admin case needs a real row to exist.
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
        let app = Router::new()
            .nest("/api/v1/auth", auth_router())
            .nest("/api/v1", nodes_router())
            .with_state(state.clone());
        (app, state)
    }

    async fn json_body(res: axum::response::Response) -> serde_json::Value {
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn authed(method: &str, uri: &str, token: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn nodes_require_auth() {
        let (app, _) = test_app().await;
        let res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/nodes")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn import_list_update_delete_nodes() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();

        let import = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/nodes")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"links":[{"link":"trojan://example@1.2.3.4:443?sni=x#test","tag":"n1"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(import.status(), StatusCode::OK);
        let body = json_body(import).await;
        assert_eq!(body["results"][0]["ok"], true);
        assert_eq!(body["results"][0]["node"]["name"], "n1");
        assert_eq!(body["results"][0]["node"]["protocol"], "trojan");
        assert_eq!(body["results"][0]["node"]["address"], "1.2.3.4:443");
        let id = body["results"][0]["node"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let list = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/nodes")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list.status(), StatusCode::OK);
        let listed = json_body(list).await;
        assert_eq!(listed["nodes"].as_array().unwrap().len(), 1);

        let patch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/api/v1/nodes/{id}"))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"name":"renamed","tag":"sg","link":"hysteria2://u@9.9.9.9:8443#sg"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch.status(), StatusCode::OK);
        let patched = json_body(patch).await;
        assert_eq!(patched["id"], id);
        assert_eq!(patched["name"], "renamed");
        assert_eq!(patched["tag"], "sg");
        assert_eq!(patched["protocol"], "hysteria2");
        assert_eq!(patched["address"], "9.9.9.9:8443");
        assert_eq!(patched["link"], "hysteria2://u@9.9.9.9:8443#sg");
        // Plain links carry no warnings; absent from the JSON entirely.
        assert!(patched.get("warnings").is_none());

        let del = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/nodes/{id}"))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del.status(), StatusCode::OK);
        assert_eq!(json_body(del).await["deleted"], true);
    }

    /// A tag-filtered source group has no `group_members` rows: its membership
    /// is recomputed from `nodes.tag` on every read. Re-tagging a node therefore
    /// changes what the live group contains while the published plan keeps the
    /// old member list, so the graph must be marked for republish.
    #[tokio::test]
    async fn retagging_a_node_in_a_published_tag_group_requires_republish() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();

        let group = chaos_store::insert_group(&state.pool, "bytag", "min", Some("edge"), 0)
            .await
            .unwrap();
        insert_node_with_id(
            &state.pool,
            Some("n-tagged".into()),
            NewNode {
                name: "edge1",
                tag: Some("edge"),
                link: "trojan://pw@10.9.9.1:443#edge1",
                protocol: Some("trojan"),
                address: Some("10.9.9.1:443"),
                subscription_id: None,
            },
        )
        .await
        .unwrap();
        let document = serde_json::json!({
            "version": 5,
            "nodes": [
                {"id": "start", "type": "start", "position": {"x": 0, "y": 0}, "data": {}},
                {"id": "g", "type": "node_group", "position": {"x": 400, "y": 0}, "data": {
                    "name": "bytagflow", "policy": "min",
                    "sources": [{"kind": "group", "id": group.id}]}},
                {"id": "direct", "type": "builtin", "position": {"x": 600, "y": 200}, "data": {"builtin": "direct"}},
                {"id": "end", "type": "end", "position": {"x": 800, "y": 0}, "data": {}}
            ],
            "edges": [{"id": "e3", "source": "end", "target": "g"}],
            "viewport": {"x": 0.0, "y": 0.0, "zoom": 1.0}
        })
        .to_string();
        chaos_store::set_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW, &document)
            .await
            .unwrap();

        // Link unchanged, tag moved out of the filter: no id changes, only the
        // recomputed membership.
        let patched = app
            .oneshot(authed(
                "PATCH",
                "/api/v1/nodes/n-tagged",
                &token,
                r#"{"name":"edge1","tag":"retired","link":"trojan://pw@10.9.9.1:443#edge1"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(patched.status(), StatusCode::OK);

        let marker =
            chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_NEEDS_REPUBLISH)
                .await
                .unwrap();
        assert_eq!(marker.as_deref(), Some("true"));
    }

    /// A tag edit on a node that no tag-filtered group selects is not a
    /// configuration change and must not force a republish.
    #[tokio::test]
    async fn retagging_an_unrelated_node_does_not_require_republish() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();

        insert_node_with_id(
            &state.pool,
            Some("n-plain".into()),
            NewNode {
                name: "plain",
                tag: Some("plain"),
                link: "trojan://pw@10.9.9.2:443#plain",
                protocol: Some("trojan"),
                address: Some("10.9.9.2:443"),
                subscription_id: None,
            },
        )
        .await
        .unwrap();
        let document = serde_json::json!({
            "version": 5,
            "nodes": [
                {"id": "start", "type": "start", "position": {"x": 0, "y": 0}, "data": {}},
                {"id": "direct", "type": "builtin", "position": {"x": 600, "y": 200}, "data": {"builtin": "direct"}},
                {"id": "end", "type": "end", "position": {"x": 800, "y": 0}, "data": {}}
            ],
            "edges": [{"id": "e3", "source": "end", "target": "direct"}],
            "viewport": {"x": 0.0, "y": 0.0, "zoom": 1.0}
        })
        .to_string();
        chaos_store::set_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW, &document)
            .await
            .unwrap();

        let patched = app
            .oneshot(authed(
                "PATCH",
                "/api/v1/nodes/n-plain",
                &token,
                r#"{"name":"plain","tag":"elsewhere","link":"trojan://pw@10.9.9.2:443#plain"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(patched.status(), StatusCode::OK);

        let marker =
            chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_NEEDS_REPUBLISH)
                .await
                .unwrap();
        assert!(marker.is_none(), "unrelated tag edit set {marker:?}");
    }

    /// A group with explicit members ignores its `filter_tag` when the publish
    /// path expands it, so a retag there changes nothing and must not force a
    /// republish.
    #[tokio::test]
    async fn retagging_a_node_selected_by_an_explicit_group_does_not_require_republish() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();

        let group = chaos_store::insert_group(&state.pool, "explicit", "min", Some("edge"), 0)
            .await
            .unwrap();
        insert_node_with_id(
            &state.pool,
            Some("n-explicit".into()),
            NewNode {
                name: "ex",
                tag: Some("edge"),
                link: "trojan://pw@10.9.9.4:443#ex",
                protocol: Some("trojan"),
                address: Some("10.9.9.4:443"),
                subscription_id: None,
            },
        )
        .await
        .unwrap();
        chaos_store::add_group_member(&state.pool, &group.id, "n-explicit", 1)
            .await
            .unwrap();
        let document = serde_json::json!({
            "version": 5,
            "nodes": [
                {"id": "start", "type": "start", "position": {"x": 0, "y": 0}, "data": {}},
                {"id": "g", "type": "node_group", "position": {"x": 400, "y": 0}, "data": {
                    "name": "explicitflow", "policy": "min",
                    "sources": [{"kind": "group", "id": group.id}]}},
                {"id": "direct", "type": "builtin", "position": {"x": 600, "y": 200}, "data": {"builtin": "direct"}},
                {"id": "end", "type": "end", "position": {"x": 800, "y": 0}, "data": {}}
            ],
            "edges": [{"id": "e3", "source": "end", "target": "g"}],
            "viewport": {"x": 0.0, "y": 0.0, "zoom": 1.0}
        })
        .to_string();
        chaos_store::set_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW, &document)
            .await
            .unwrap();

        let patched = app
            .oneshot(authed(
                "PATCH",
                "/api/v1/nodes/n-explicit",
                &token,
                r#"{"name":"ex","tag":"retired","link":"trojan://pw@10.9.9.4:443#ex"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(patched.status(), StatusCode::OK);

        let marker =
            chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_NEEDS_REPUBLISH)
                .await
                .unwrap();
        assert!(marker.is_none(), "explicit-member retag set {marker:?}");
    }

    /// `group_members` cascades on node delete. Dropping a member this way used
    /// to be refused for subscription refresh but allowed here, which quietly
    /// stripped the member from every group that listed it.
    #[tokio::test]
    async fn deleting_a_group_member_is_refused() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();

        let group = chaos_store::insert_group(&state.pool, "g1", "min", None, 0)
            .await
            .unwrap();
        insert_node_with_id(
            &state.pool,
            Some("n-member".into()),
            NewNode {
                name: "m",
                tag: None,
                link: "trojan://pw@10.9.9.3:443#m",
                protocol: Some("trojan"),
                address: Some("10.9.9.3:443"),
                subscription_id: None,
            },
        )
        .await
        .unwrap();
        chaos_store::add_group_member(&state.pool, &group.id, "n-member", 1)
            .await
            .unwrap();

        let deleted = app
            .oneshot(authed("DELETE", "/api/v1/nodes/n-member", &token, ""))
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::CONFLICT);
        assert_eq!(json_body(deleted).await["error"]["code"], "resource_in_use");
        assert!(
            chaos_store::get_node(&state.pool, "n-member")
                .await
                .unwrap()
                .is_some(),
            "the node was deleted anyway"
        );
    }

    #[tokio::test]
    async fn non_admin_cannot_write_nodes() {
        let (app, state) = test_app().await;
        let token = issue_token_role("u2", "viewer", "user", &state.jwt_secret).unwrap();

        let import = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/nodes")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"links":[{"link":"trojan://example@1.2.3.4:443?sni=x#test","tag":"n1"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(import.status(), StatusCode::FORBIDDEN);
        assert_eq!(json_body(import).await["error"]["code"], "admin_required");

        // Reads stay available to any authenticated user.
        let list = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/nodes")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list.status(), StatusCode::OK);

        // Deleting is admin-only too. The rejection happens while extracting
        // the caller, so a non-existent id is never reached.
        let delete = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/nodes/does-not-exist")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(delete.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn list_carries_obfs_warning_for_nodes_synced_from_a_subscription() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();

        // Nodes that arrive via subscription sync never pass through the
        // import endpoint, so the list itself has to carry the warning —
        // otherwise a permanently-broken node looks perfectly healthy.
        for (id, link) in [
            (
                "n-obfs",
                "hysteria2://u@9.9.9.9:8443/?obfs=salamander&obfs-password=pw#obfs",
            ),
            (
                "n-range",
                "hysteria2://u@9.9.9.9:30000-30049/?insecure=1#range",
            ),
        ] {
            sqlx::query(
                "INSERT INTO nodes (id, name, link, protocol, address, created_at) VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(id)
            .bind(link)
            .bind("hysteria2")
            .bind("9.9.9.9:8443")
            .bind("now")
            .execute(&state.pool)
            .await
            .unwrap();
        }

        let res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/nodes")
                    .header("authorization", format!("Bearer {token}"))
                    .header("accept-language", "zh-CN")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = json_body(res).await;
        let nodes = body["nodes"].as_array().unwrap();

        let obfs = nodes.iter().find(|n| n["id"] == "n-obfs").unwrap();
        let warnings = obfs["warnings"]
            .as_array()
            .expect("obfs node must carry warnings in the list");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0]["code"], "hysteria2_obfs_unsupported");

        // The hop-range node is supported by the bundled dae: no warning, and
        // the field stays out of the payload entirely.
        let range = nodes.iter().find(|n| n["id"] == "n-range").unwrap();
        assert!(range["warnings"].is_null());
    }

    #[tokio::test]
    async fn import_obfs_link_warns_instead_of_dropping_silently() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        let import = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/nodes")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .header("accept-language", "zh-CN")
                    .body(Body::from(
                        r#"{"links":[{"link":"hysteria2://u@9.9.9.9:8443/?obfs=salamander&obfs-password=pw&insecure=1&sni=9.9.9.9#obfs"},{"link":"hysteria2://u@9.9.9.9:30000-30049/?insecure=1#range"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(import.status(), StatusCode::OK);
        let body = json_body(import).await;

        // obfs link imports fine but must carry an explicit warning.
        assert_eq!(body["results"][0]["ok"], true);
        let warnings = body["results"][0]["node"]["warnings"]
            .as_array()
            .expect("obfs import must carry warnings");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0]["code"], "hysteria2_obfs_unsupported");
        assert!(warnings[0]["message"].as_str().unwrap().contains("dae"));

        // Port-range links are supported by the bundled dae: no warnings.
        assert_eq!(body["results"][1]["ok"], true);
        assert!(body["results"][1]["node"]["warnings"].is_null());
    }

    /// A link whose host cannot be written as a dae matcher still imports, but
    /// it must carry a warning: without that advice the operator only sees the
    /// node time out (no bypass rule → the dialer loops through the proxy).
    #[tokio::test]
    async fn import_link_without_renderable_host_warns() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        let import = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/nodes")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"links":[{"link":"ss://YWVzLTI1Ni1nY206cGFzc0AxLjIuMy40OjgzODg="}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(import.status(), StatusCode::OK);
        let body = json_body(import).await;
        assert_eq!(body["results"][0]["ok"], true);
        let warnings = body["results"][0]["node"]["warnings"]
            .as_array()
            .expect("unrenderable host must warn");
        assert_eq!(warnings[0]["code"], "node_bypass_unavailable");
    }

    #[tokio::test]
    async fn import_invalid_link_localizes() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        let import = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/nodes")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .header("accept-language", "zh-CN")
                    .body(Body::from(
                        r#"{"links":[{"link":"not-a-valid-share-link"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(import.status(), StatusCode::OK);
        let body = json_body(import).await;
        assert_eq!(body["results"][0]["ok"], false);
        assert_eq!(body["results"][0]["error"]["code"], "unrecognized_scheme");
        assert_eq!(
            body["results"][0]["error"]["message"],
            "无法识别分享链接协议"
        );
    }
}
