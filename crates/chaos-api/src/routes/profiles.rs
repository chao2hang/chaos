//! Config profiles: list / create / update / delete / activate.

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::auth::{AdminUser, AuthUser};
use crate::error::ApiError;
use crate::locale::RequestLocale;
use crate::routes::orchestration::{check_document_limits, normalize_document, DocumentPayload};
use crate::state::AppState;

#[derive(Debug, Serialize)]
pub struct ProfileDto {
    pub id: String,
    pub name: String,
    pub description: String,
    pub is_active: bool,
    pub created_at: String,
    pub updated_at: String,
}

impl From<chaos_store::ConfigProfile> for ProfileDto {
    fn from(p: chaos_store::ConfigProfile) -> Self {
        Self {
            id: p.id,
            name: p.name,
            description: p.description,
            is_active: p.is_active != 0,
            created_at: p.created_at,
            updated_at: p.updated_at,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ListProfilesResponse {
    pub profiles: Vec<ProfileDto>,
}

#[derive(Debug, Deserialize)]
pub struct CreateProfileRequest {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// OrchestrationDocument JSON. If omitted, snapshots the current draft.
    pub document: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreateProfileResponse {
    pub profile: ProfileDto,
}

#[derive(Debug, Deserialize)]
pub struct UpdateProfileRequest {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub document: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct UpdateProfileResponse {
    pub profile: ProfileDto,
}

#[derive(Debug, Serialize)]
pub struct DeleteProfileResponse {
    pub deleted: bool,
}

#[derive(Debug, Serialize)]
pub struct ActivateProfileResponse {
    pub profile: ProfileDto,
}

/// Parse an operator-supplied profile document and reject anything that could
/// not be published later.
///
/// Profiles used to be opaque strings: `POST /profiles` accepted `"not json"`,
/// and `POST /profiles/{id}/activate` then wrote it straight over the published
/// graph. That left `orchestration.flow.v2` unparseable, and every write path
/// that reads it (`PATCH/DELETE /nodes`, `POST /nodes`, group PATCH/DELETE)
/// answered 500 with `expected ident at line 1 column 2` — including the draft
/// save and publish that would have repaired it.
fn parse_profile_document(
    raw: &str,
    locale: chaos_i18n::Locale,
) -> Result<chaos_core::orchestration::OrchestrationDocument, ApiError> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|_| ApiError::bad_request("invalid_document", locale))?;
    // Go through the same envelope parser the publish path uses: a profile whose
    // document is `{"nodes":[]}` used to be accepted, normalized to the
    // start/end/direct skeleton, and then written over the operator's draft on
    // activation. Parsing it directly also skipped the newer-version guard.
    let document = DocumentPayload::new(value).into_document(locale)?;
    let document = normalize_document(document);
    check_document_limits(&document, locale)?;
    Ok(document)
}

async fn list_profiles(
    _user: AuthUser,
    State(state): State<AppState>,
) -> Result<Json<ListProfilesResponse>, ApiError> {
    let profiles = chaos_store::list_profiles(&state.pool).await?;
    Ok(Json(ListProfilesResponse {
        profiles: profiles.into_iter().map(ProfileDto::from).collect(),
    }))
}

async fn create_profile(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    Json(body): Json<CreateProfileRequest>,
) -> Result<Json<CreateProfileResponse>, ApiError> {
    let name = body.name.trim();
    if name.is_empty() {
        return Err(ApiError::bad_request("name_required", locale));
    }

    // The comment below always claimed "snapshot the current draft"; the code
    // read the published graph instead. With an unsaved draft in the editor,
    // "save as profile" therefore captured the *live* configuration and threw
    // the operator's work away. Draft first, published graph as the fallback.
    let document = match body.document {
        Some(doc) => {
            let parsed = parse_profile_document(doc.trim(), locale)?;
            serde_json::to_string(&parsed)
                .map_err(|error| ApiError::internal_logged(locale, error))?
        }
        None => chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT)
            .await?
            .or(chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW).await?)
            .unwrap_or_else(|| "{}".to_string()),
    };

    let profile = chaos_store::create_profile(&state.pool, name, &body.description, &document)
        .await
        .map_err(|e| {
            if e.to_string().contains("UNIQUE") {
                ApiError::conflict("profile_name_exists", locale)
            } else {
                ApiError::internal_logged(locale, e)
            }
        })?;

    Ok(Json(CreateProfileResponse {
        profile: ProfileDto::from(profile),
    }))
}

async fn update_profile(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    Path(id): Path<String>,
    Json(body): Json<UpdateProfileRequest>,
) -> Result<Json<UpdateProfileResponse>, ApiError> {
    let name = body.name.trim();
    if name.is_empty() {
        return Err(ApiError::bad_request("name_required", locale));
    }

    // Get existing profile to preserve document if not provided.
    let existing = chaos_store::get_profile(&state.pool, &id)
        .await?
        .ok_or_else(|| ApiError::not_found("not_found", locale))?;

    let document = match body.document {
        Some(doc) => {
            let parsed = parse_profile_document(doc.trim(), locale)?;
            serde_json::to_string(&parsed)
                .map_err(|error| ApiError::internal_logged(locale, error))?
        }
        None => existing.document,
    };

    let profile = chaos_store::update_profile(&state.pool, &id, name, &body.description, &document)
        .await
        .map_err(|e| {
            if e.to_string().contains("UNIQUE") {
                ApiError::conflict("profile_name_exists", locale)
            } else {
                ApiError::internal_logged(locale, e)
            }
        })?
        .ok_or_else(|| ApiError::not_found("not_found", locale))?;

    Ok(Json(UpdateProfileResponse {
        profile: ProfileDto::from(profile),
    }))
}

async fn delete_profile(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    Path(id): Path<String>,
) -> Result<Json<DeleteProfileResponse>, ApiError> {
    let deleted = chaos_store::delete_profile(&state.pool, &id).await?;
    if !deleted {
        return Err(ApiError::not_found("not_found", locale));
    }
    Ok(Json(DeleteProfileResponse { deleted: true }))
}

async fn activate_profile(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    Path(id): Path<String>,
) -> Result<Json<ActivateProfileResponse>, ApiError> {
    let existing = chaos_store::get_profile(&state.pool, &id)
        .await?
        .ok_or_else(|| ApiError::not_found("not_found", locale))?;
    // Refuse to activate a document that could not be published. The old code
    // wrote the raw string over the published graph without parsing it, so a
    // single bad profile turned every later node/group write into a 500.
    let parsed = parse_profile_document(existing.document.trim(), locale)?;
    let document =
        serde_json::to_string(&parsed).map_err(|error| ApiError::internal_logged(locale, error))?;

    let _runtime_guard = state.runtime_lock.lock().await;
    let profile = chaos_store::activate_profile(&state.pool, &id)
        .await?
        .ok_or_else(|| ApiError::not_found("not_found", locale))?;

    // Activate loads the profile into the editor, not into the data plane.
    // Writing `META_ORCHESTRATION_FLOW` here skipped validation *and*
    // publication: `config.dae` kept the previously published graph while
    // `GET /orchestration` reported the new one, so "apply" silently refused
    // (needs_republish) or pushed a graph nobody published. The draft is the
    // key the editor reads and the publish path replaces; write that.
    chaos_store::set_meta(
        &state.pool,
        chaos_store::META_ORCHESTRATION_DRAFT,
        &document,
    )
    .await?;

    Ok(Json(ActivateProfileResponse {
        profile: ProfileDto::from(profile),
    }))
}

pub fn profiles_router() -> Router<AppState> {
    Router::new()
        .route("/profiles", get(list_profiles).post(create_profile))
        .route(
            "/profiles/{id}",
            get(|user, state, locale, Path(id): Path<String>| async move {
                get_profile(user, state, locale, Path(id)).await
            })
            .put(update_profile)
            .delete(delete_profile),
        )
        .route("/profiles/{id}/activate", post(activate_profile))
}

async fn get_profile(
    _user: AuthUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    Path(id): Path<String>,
) -> Result<Json<ProfileDto>, ApiError> {
    let profile = chaos_store::get_profile(&state.pool, &id)
        .await?
        .ok_or_else(|| ApiError::not_found("not_found", locale))?;
    Ok(Json(ProfileDto::from(profile)))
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
            .nest("/api/v1", profiles_router())
            .with_state(state.clone());
        (app, state)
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

    async fn json_body(res: axum::response::Response) -> serde_json::Value {
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn graph(group_name: &str) -> String {
        serde_json::json!({
            "version": 5,
            "nodes": [
                {"id": "start", "type": "start", "position": {"x": 0, "y": 0}, "data": {}},
                {"id": "rule", "type": "rule", "position": {"x": 200, "y": 0}, "data": {
                    "matchers": [{"kind": "domain_suffix", "pattern": "example.com", "invert": false}],
                    "combinator": "any", "priority": 1}},
                {"id": "g", "type": "node_group", "position": {"x": 400, "y": 0}, "data": {
                    "name": group_name, "policy": "min", "sources": []}},
                {"id": "direct", "type": "builtin", "position": {"x": 600, "y": 200}, "data": {"builtin": "direct"}},
                {"id": "end", "type": "end", "position": {"x": 800, "y": 0}, "data": {}}
            ],
            "edges": [
                {"id": "e1", "source": "start", "target": "rule"},
                {"id": "e2", "source": "rule", "target": "g"},
                {"id": "e3", "source": "end", "target": "g"}
            ],
            "viewport": {"x": 0.0, "y": 0.0, "zoom": 1.0}
        })
        .to_string()
    }

    fn create_body(name: &str, document: &str) -> String {
        serde_json::json!({
            "name": name,
            "description": "",
            "document": document,
        })
        .to_string()
    }

    /// Activating a profile must load the graph into the editor draft. It must
    /// never write `orchestration.flow.v2`: that key means "last successfully
    /// published graph", and the runtime only consumes it after a publish.
    #[tokio::test]
    async fn activate_writes_the_draft_and_leaves_the_published_graph_alone() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();

        let published = graph("published_grp");
        let draft = graph("draft_grp");
        let profile = graph("profile_grp");
        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_FLOW,
            &published,
        )
        .await
        .unwrap();
        chaos_store::set_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT, &draft)
            .await
            .unwrap();

        let created = app
            .clone()
            .oneshot(authed(
                "POST",
                "/api/v1/profiles",
                &token,
                &create_body("p1", &profile),
            ))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::OK);
        let id = json_body(created).await["profile"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let activated = app
            .oneshot(authed(
                "POST",
                &format!("/api/v1/profiles/{id}/activate"),
                &token,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(activated.status(), StatusCode::OK);

        let flow = chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW)
            .await
            .unwrap()
            .unwrap();
        let stored_draft =
            chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(flow, published, "activation replaced the published graph");
        assert!(
            stored_draft.contains("profile_grp"),
            "draft not replaced: {stored_draft}"
        );
    }

    /// A profile whose document is not JSON used to be stored and activated
    /// verbatim, which made `orchestration.flow.v2` unparseable and turned every
    /// node/group write into a 500.
    #[tokio::test]
    async fn a_profile_document_that_is_not_a_graph_is_rejected() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();

        let created = app
            .clone()
            .oneshot(authed(
                "POST",
                "/api/v1/profiles",
                &token,
                &create_body("bad", "this is not json"),
            ))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            json_body(created).await["error"]["code"],
            "invalid_document"
        );

        // A structurally-valid JSON value that is not a document is refused too.
        let wrong_shape = app
            .clone()
            .oneshot(authed(
                "POST",
                "/api/v1/profiles",
                &token,
                &create_body("bad2", r#"{"nodes":"nope"}"#),
            ))
            .await
            .unwrap();
        assert_eq!(wrong_shape.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            json_body(wrong_shape).await["error"]["code"],
            "invalid_document"
        );
    }

    /// The old row was written before validation existed (or hand-edited in the
    /// database). Activation must refuse it instead of poisoning the graph.
    #[tokio::test]
    async fn activating_a_legacy_broken_profile_fails_without_touching_the_graph() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();

        let published = graph("published_grp");
        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_FLOW,
            &published,
        )
        .await
        .unwrap();
        let profile = chaos_store::create_profile(&state.pool, "legacy", "", "not json")
            .await
            .unwrap();

        let activated = app
            .oneshot(authed(
                "POST",
                &format!("/api/v1/profiles/{}/activate", profile.id),
                &token,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(activated.status(), StatusCode::BAD_REQUEST);

        let flow = chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(flow, published);
        assert!(
            chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT)
                .await
                .unwrap()
                .is_none(),
            "a refused activation still wrote a draft"
        );
        assert_eq!(
            chaos_store::get_profile(&state.pool, &profile.id)
                .await
                .unwrap()
                .unwrap()
                .is_active,
            0,
            "a refused activation still flagged the profile active"
        );
    }

    /// "Snapshot the current configuration" must capture what the editor shows:
    /// the draft. It used to read the published graph, so an operator who had
    /// unsaved edits saved a profile of the previous configuration instead.
    #[tokio::test]
    async fn creating_a_profile_without_a_document_snapshots_the_draft() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();

        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_FLOW,
            &graph("published_grp"),
        )
        .await
        .unwrap();
        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_DRAFT,
            &graph("draft_grp"),
        )
        .await
        .unwrap();

        let created = app
            .oneshot(authed(
                "POST",
                "/api/v1/profiles",
                &token,
                r#"{"name":"snap","description":""}"#,
            ))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::OK);
        let id = json_body(created).await["profile"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let stored = chaos_store::get_profile(&state.pool, &id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            stored.document.contains("draft_grp"),
            "profile captured: {}",
            stored.document
        );
    }

    /// With no draft, the published graph is the right fallback.
    #[tokio::test]
    async fn creating_a_profile_without_a_draft_falls_back_to_the_published_graph() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();

        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_FLOW,
            &graph("published_grp"),
        )
        .await
        .unwrap();

        let created = app
            .oneshot(authed(
                "POST",
                "/api/v1/profiles",
                &token,
                r#"{"name":"snap2","description":""}"#,
            ))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::OK);
        let id = json_body(created).await["profile"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let stored = chaos_store::get_profile(&state.pool, &id)
            .await
            .unwrap()
            .unwrap();
        assert!(stored.document.contains("published_grp"));
    }
}
