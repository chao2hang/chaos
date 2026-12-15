//! Config import/export: dae config download plus portable subscription/node bundles.

use std::collections::{HashMap, HashSet};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chaos_i18n::Locale;
use serde::{Deserialize, Serialize};

use chaos_core::config_render::{render_dae_config_with_network, NodeForConfig};
use chaos_core::orchestration::{
    FlowNodeKind, GroupSource, OrchestrationDocument, ORCHESTRATION_VERSION,
};

use crate::auth::AdminUser;
use crate::error::ApiError;
use crate::locale::RequestLocale;
use crate::routes::groups::GROUP_POLICIES;
use crate::routes::network::load_network_config;
use crate::routes::orchestration::{
    check_document_limits, normalize_document, read_persisted_document,
};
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

const CONFIG_BUNDLE_FORMAT: &str = "chaos-config";
const CONFIG_BUNDLE_VERSION: u32 = 2;
const MAX_CONFIG_BUNDLE_BYTES: usize = 32 * 1024 * 1024;
const MAX_BUNDLE_SUBSCRIPTIONS: usize = 2_000;
const MAX_BUNDLE_NODES: usize = 50_000;
const MAX_BUNDLE_GROUPS: usize = 5_000;
const MAX_BUNDLE_GROUP_MEMBERS: usize = 200_000;
const MAX_BUNDLE_ID_CHARS: usize = 200;
const MAX_BUNDLE_NAME_CHARS: usize = 512;
const MAX_BUNDLE_LINK_CHARS: usize = 8_192;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigBundle {
    pub format: String,
    pub version: u32,
    #[serde(default)]
    pub exported_at: Option<String>,
    #[serde(default)]
    pub app_version: Option<String>,
    pub subscriptions: Vec<ConfigBundleSubscription>,
    pub nodes: Vec<ConfigBundleNode>,
    #[serde(default)]
    pub groups: Vec<ConfigBundleGroup>,
    #[serde(default)]
    pub orchestration: Option<OrchestrationDocument>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigBundleSubscription {
    pub id: String,
    #[serde(default)]
    pub tag: Option<String>,
    pub url: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub refresh_interval_hours: i64,
    #[serde(default)]
    pub last_refreshed_at: Option<String>,
    #[serde(default)]
    pub next_refresh_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigBundleNode {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub tag: Option<String>,
    pub link: String,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default)]
    pub subscription_id: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub country_code: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigBundleGroup {
    pub id: String,
    pub name: String,
    #[serde(default = "default_group_policy")]
    pub policy: String,
    #[serde(default)]
    pub filter_tag: Option<String>,
    #[serde(default)]
    pub sort_order: i64,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub members: Vec<ConfigBundleGroupMember>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigBundleGroupMember {
    pub node_id: String,
    #[serde(default = "default_group_member_weight")]
    pub weight: i64,
    #[serde(default)]
    pub sort_order: i64,
}

fn default_group_policy() -> String {
    "min_moving_avg".to_string()
}

fn default_group_member_weight() -> i64 {
    1
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ImportConfigBundleResponse {
    pub ok: bool,
    pub subscriptions_imported: usize,
    pub nodes_imported: usize,
    pub groups_imported: usize,
    pub orchestration_imported: bool,
    pub needs_republish: bool,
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

fn invalid_bundle(locale: Locale) -> ApiError {
    ApiError::bad_request("invalid_config_bundle", locale)
}

fn normalized_optional(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn valid_bundle_id(value: &str) -> bool {
    !value.is_empty() && value.chars().count() <= MAX_BUNDLE_ID_CHARS
}

fn valid_subscription_url(value: &str) -> bool {
    reqwest::Url::parse(value).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

fn normalize_required_timestamp(value: &mut String, locale: Locale) -> Result<(), ApiError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        *value = chaos_store::now_rfc3339();
        return Ok(());
    }
    if chrono::DateTime::parse_from_rfc3339(trimmed).is_err() {
        return Err(invalid_bundle(locale));
    }
    *value = trimmed.to_string();
    Ok(())
}

fn normalize_optional_timestamp(
    value: &mut Option<String>,
    locale: Locale,
) -> Result<(), ApiError> {
    *value = normalized_optional(value.take());
    if value
        .as_deref()
        .is_some_and(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).is_err())
    {
        return Err(invalid_bundle(locale));
    }
    Ok(())
}

/// Validate and normalize a portable config bundle before writing anything.
///
/// The bundle is a merge/upsert format: identifiers are preserved so nodes keep
/// their subscription link, latency results and group membership. Entry limits
/// and the request body limit bound the work done by a single import.
fn validate_config_bundle(
    mut bundle: ConfigBundle,
    locale: Locale,
) -> Result<ConfigBundle, ApiError> {
    if bundle.format != CONFIG_BUNDLE_FORMAT
        || !(1..=CONFIG_BUNDLE_VERSION).contains(&bundle.version)
    {
        return Err(invalid_bundle(locale));
    }
    if bundle.subscriptions.len() > MAX_BUNDLE_SUBSCRIPTIONS
        || bundle.nodes.len() > MAX_BUNDLE_NODES
        || bundle.groups.len() > MAX_BUNDLE_GROUPS
    {
        return Err(invalid_bundle(locale));
    }

    let mut subscription_ids = HashSet::new();
    for subscription in &mut bundle.subscriptions {
        subscription.id = subscription.id.trim().to_string();
        if !valid_bundle_id(&subscription.id) || !subscription_ids.insert(subscription.id.clone()) {
            return Err(invalid_bundle(locale));
        }
        subscription.tag = normalized_optional(subscription.tag.take());
        if subscription
            .tag
            .as_deref()
            .is_some_and(|tag| tag.chars().count() > MAX_BUNDLE_NAME_CHARS)
        {
            return Err(invalid_bundle(locale));
        }
        subscription.url = subscription.url.trim().to_string();
        if !valid_subscription_url(&subscription.url) {
            return Err(invalid_bundle(locale));
        }
        subscription.status = subscription.status.trim().to_string();
        if subscription.status.is_empty() {
            subscription.status = "ok".to_string();
        }
        if subscription.status.chars().count() > MAX_BUNDLE_NAME_CHARS {
            return Err(invalid_bundle(locale));
        }
        normalize_required_timestamp(&mut subscription.updated_at, locale)?;
        normalize_optional_timestamp(&mut subscription.last_refreshed_at, locale)?;
        normalize_optional_timestamp(&mut subscription.next_refresh_at, locale)?;
        if !(0..=8760).contains(&subscription.refresh_interval_hours) {
            return Err(invalid_bundle(locale));
        }
    }

    let mut node_ids = HashSet::new();
    for node in &mut bundle.nodes {
        node.id = node.id.trim().to_string();
        if !valid_bundle_id(&node.id) || !node_ids.insert(node.id.clone()) {
            return Err(invalid_bundle(locale));
        }
        node.name = node.name.trim().to_string();
        if node.name.is_empty() || node.name.chars().count() > MAX_BUNDLE_NAME_CHARS {
            return Err(invalid_bundle(locale));
        }
        node.tag = normalized_optional(node.tag.take());
        if node
            .tag
            .as_deref()
            .is_some_and(|tag| tag.chars().count() > MAX_BUNDLE_NAME_CHARS)
        {
            return Err(invalid_bundle(locale));
        }
        node.link = node.link.trim().to_string();
        if node.link.is_empty() || node.link.chars().count() > MAX_BUNDLE_LINK_CHARS {
            return Err(invalid_bundle(locale));
        }
        // Re-derive these from the link so an edited bundle cannot leave a
        // stale protocol/address pair behind.
        node.protocol = chaos_core::link::detect_protocol(&node.link);
        if node.protocol.is_none() {
            return Err(invalid_bundle(locale));
        }
        node.address = chaos_core::link::detect_address(&node.link);
        node.subscription_id = normalized_optional(node.subscription_id.take());
        if node
            .subscription_id
            .as_deref()
            .is_some_and(|id| !valid_bundle_id(id))
        {
            return Err(invalid_bundle(locale));
        }
        normalize_required_timestamp(&mut node.created_at, locale)?;
        node.country_code =
            normalized_optional(node.country_code.take()).map(|code| code.to_ascii_uppercase());
        if node.country_code.as_deref().is_some_and(|code| {
            code.chars().count() != 2 || !code.chars().all(|ch| ch.is_ascii_alphabetic())
        }) {
            return Err(invalid_bundle(locale));
        }
    }

    let mut group_ids = HashSet::new();
    let mut group_names = HashSet::new();
    let mut member_count = 0usize;
    for group in &mut bundle.groups {
        group.id = group.id.trim().to_string();
        if !valid_bundle_id(&group.id) || !group_ids.insert(group.id.clone()) {
            return Err(invalid_bundle(locale));
        }
        group.name = group.name.trim().to_string();
        if group.name.is_empty() || group.name.chars().count() > MAX_BUNDLE_NAME_CHARS {
            return Err(invalid_bundle(locale));
        }
        let normalized_name = chaos_core::config_render::normalized_dae_identifier(&group.name)
            .ok_or_else(|| invalid_bundle(locale))?;
        if chaos_core::config_render::is_reserved_dae_identifier(&normalized_name)
            || !group_names.insert(normalized_name.to_ascii_lowercase())
        {
            return Err(invalid_bundle(locale));
        }
        group.policy = group.policy.trim().to_string();
        if !GROUP_POLICIES.contains(&group.policy.as_str()) {
            return Err(invalid_bundle(locale));
        }
        group.filter_tag = normalized_optional(group.filter_tag.take());
        if group.filter_tag.as_deref().is_some_and(|tag| {
            tag.len() > 128
                || tag
                    .chars()
                    .any(|character| matches!(character, '\r' | '\n' | '(' | ')' | ','))
        }) {
            return Err(invalid_bundle(locale));
        }
        normalize_required_timestamp(&mut group.created_at, locale)?;

        let mut member_node_ids = HashSet::new();
        for member in &mut group.members {
            member.node_id = member.node_id.trim().to_string();
            if !valid_bundle_id(&member.node_id)
                || !member_node_ids.insert(member.node_id.clone())
                || !(1..=99).contains(&member.weight)
            {
                return Err(invalid_bundle(locale));
            }
        }
        member_count = member_count.saturating_add(group.members.len());
        if member_count > MAX_BUNDLE_GROUP_MEMBERS {
            return Err(invalid_bundle(locale));
        }
    }

    if let Some(document) = bundle.orchestration.take() {
        if document.version == 0 || document.version > ORCHESTRATION_VERSION {
            return Err(invalid_bundle(locale));
        }
        let document = normalize_document(document);
        check_document_limits(&document, locale).map_err(|_| invalid_bundle(locale))?;
        // The orchestration is imported as a draft. Drafts may be incomplete or
        // fail publish-time validation (the editor saves them for later), so only
        // the structural limits above apply; publishing validates them again.
        bundle.orchestration = Some(document);
    }

    Ok(bundle)
}

/// Export every subscription and node as a portable JSON bundle.
async fn export_config_bundle(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
) -> Result<Json<ConfigBundle>, ApiError> {
    // Node refresh and publish read/write nodes and subscriptions while holding
    // this lock, so holding it here gives the bundle a single consistent view.
    let _runtime_guard = state.runtime_lock.lock().await;
    if state.database_replaced() {
        return Err(ApiError::conflict("database_restart_required", locale));
    }

    let mut subscriptions: Vec<ConfigBundleSubscription> =
        chaos_store::list_subscriptions(&state.pool)
            .await?
            .into_iter()
            .map(|subscription| ConfigBundleSubscription {
                id: subscription.id,
                tag: subscription.tag,
                url: subscription.url,
                updated_at: subscription.updated_at,
                status: subscription.status,
                refresh_interval_hours: subscription.refresh_interval_hours,
                last_refreshed_at: subscription.last_refreshed_at,
                next_refresh_at: subscription.next_refresh_at,
            })
            .collect();
    let mut nodes: Vec<ConfigBundleNode> = chaos_store::list_nodes(&state.pool)
        .await?
        .into_iter()
        .map(|node| ConfigBundleNode {
            id: node.id,
            name: node.name,
            tag: node.tag,
            link: node.link,
            protocol: node.protocol,
            address: node.address,
            subscription_id: node.subscription_id,
            created_at: node.created_at,
            country_code: node.country_code,
        })
        .collect();
    subscriptions.sort_by(|left, right| left.id.cmp(&right.id));
    nodes.sort_by(|left, right| left.id.cmp(&right.id));

    let members = chaos_store::list_all_group_members(&state.pool).await?;
    let mut members_by_group: HashMap<String, Vec<ConfigBundleGroupMember>> = HashMap::new();
    for member in members {
        members_by_group
            .entry(member.group_id)
            .or_default()
            .push(ConfigBundleGroupMember {
                node_id: member.node_id,
                weight: member.weight,
                sort_order: member.sort_order,
            });
    }
    let mut groups: Vec<ConfigBundleGroup> = chaos_store::list_groups(&state.pool)
        .await?
        .into_iter()
        .map(|group| {
            let members = members_by_group.remove(&group.id).unwrap_or_default();
            ConfigBundleGroup {
                id: group.id,
                name: group.name,
                policy: group.policy,
                filter_tag: group.filter_tag,
                sort_order: group.sort_order,
                created_at: group.created_at,
                members,
            }
        })
        .collect();
    for group in &mut groups {
        group.members.sort_by(|left, right| {
            left.sort_order
                .cmp(&right.sort_order)
                .then_with(|| left.node_id.cmp(&right.node_id))
        });
    }
    groups.sort_by(|left, right| left.id.cmp(&right.id));

    let orchestration = export_effective_orchestration(&state, locale).await?;

    Ok(Json(ConfigBundle {
        format: CONFIG_BUNDLE_FORMAT.to_string(),
        version: CONFIG_BUNDLE_VERSION,
        exported_at: Some(chrono::Utc::now().to_rfc3339()),
        app_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        subscriptions,
        nodes,
        groups,
        orchestration,
    }))
}

async fn export_effective_orchestration(
    state: &AppState,
    locale: Locale,
) -> Result<Option<OrchestrationDocument>, ApiError> {
    if let Some(raw) =
        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT).await?
    {
        return Ok(Some(normalize_document(read_persisted_document(
            &raw, "draft", locale,
        )?)));
    }
    if let Some(published) = crate::routes::runtime::load_published_graph(state, locale).await? {
        return Ok(Some(normalize_document(published.document)));
    }
    if let Some(raw) =
        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW).await?
    {
        let (document, _) = crate::routes::runtime::compile_published_document(&raw, locale)?;
        return Ok(Some(normalize_document(document)));
    }
    if let Some(raw) =
        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW_LEGACY).await?
    {
        return Ok(Some(normalize_document(read_persisted_document(
            &raw, "legacy", locale,
        )?)));
    }
    Ok(None)
}

/// Merge a portable config bundle into the database.
///
/// Rows are upserted by id in one immediate transaction; rows missing from the
/// bundle are never deleted, so importing a partial bundle cannot break routing
/// groups or latency history.
async fn import_config_bundle(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    body: Bytes,
) -> Result<Json<ImportConfigBundleResponse>, ApiError> {
    let raw: ConfigBundle = serde_json::from_slice(&body).map_err(|_| invalid_bundle(locale))?;
    let mut bundle = validate_config_bundle(raw, locale)?;

    let _runtime_guard = state.runtime_lock.lock().await;
    if state.database_replaced() {
        return Err(ApiError::conflict("database_restart_required", locale));
    }

    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await?;
    let mut known_subscriptions: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT id FROM subscriptions")
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    for subscription in &bundle.subscriptions {
        known_subscriptions.insert(subscription.id.clone());
    }
    for node in &bundle.nodes {
        if node
            .subscription_id
            .as_deref()
            .is_some_and(|id| !known_subscriptions.contains(id))
        {
            return Err(invalid_bundle(locale));
        }
    }

    let mut known_node_ids: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT id FROM nodes")
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    for node in &bundle.nodes {
        known_node_ids.insert(node.id.clone());
    }
    let existing_groups: Vec<(String, String)> = sqlx::query_as("SELECT id, name FROM groups")
        .fetch_all(&mut *tx)
        .await?;
    for group in &bundle.groups {
        if group
            .members
            .iter()
            .any(|member| !known_node_ids.contains(&member.node_id))
        {
            return Err(invalid_bundle(locale));
        }
    }

    // Group identifiers are local to an installation, while group names are the
    // portable identity: every install seeds its own `proxy` group with a fresh
    // UUID. Resolve an imported group to the existing row when the names match,
    // and rewrite orchestration references to the resolved identifier.
    let existing_id_by_name: HashMap<String, String> = existing_groups
        .iter()
        .filter_map(|(id, name)| {
            chaos_core::config_render::normalized_dae_identifier(name)
                .map(|name| (name.to_ascii_lowercase(), id.clone()))
        })
        .collect();
    let mut group_id_map: HashMap<String, String> = HashMap::new();
    let mut target_group_ids: HashSet<String> = HashSet::new();
    for group in &bundle.groups {
        let normalized = chaos_core::config_render::normalized_dae_identifier(&group.name)
            .ok_or_else(|| invalid_bundle(locale))?
            .to_ascii_lowercase();
        let by_id = existing_groups.iter().any(|(id, _)| id == &group.id);
        let target_id = if by_id {
            if let Some(existing_id) = existing_id_by_name.get(&normalized) {
                if existing_id != &group.id {
                    return Err(invalid_bundle(locale));
                }
            }
            group.id.clone()
        } else if let Some(existing_id) = existing_id_by_name.get(&normalized) {
            existing_id.clone()
        } else {
            group.id.clone()
        };
        if !target_group_ids.insert(target_id.clone()) {
            return Err(invalid_bundle(locale));
        }
        group_id_map.insert(group.id.clone(), target_id);
    }
    // A rename must not collide with a group that this bundle is not updating.
    for group in &bundle.groups {
        let normalized = chaos_core::config_render::normalized_dae_identifier(&group.name)
            .ok_or_else(|| invalid_bundle(locale))?;
        if existing_groups.iter().any(|(id, name)| {
            !target_group_ids.contains(id)
                && chaos_core::config_render::normalized_dae_identifier(name)
                    .is_some_and(|name| name.eq_ignore_ascii_case(&normalized))
        }) {
            return Err(invalid_bundle(locale));
        }
    }
    let mut known_group_ids: HashSet<String> =
        existing_groups.iter().map(|(id, _)| id.clone()).collect();
    for group in &bundle.groups {
        known_group_ids.insert(
            group_id_map
                .get(&group.id)
                .cloned()
                .unwrap_or_else(|| group.id.clone()),
        );
    }
    if let Some(document) = bundle.orchestration.as_mut() {
        remap_group_ids(document, &group_id_map);
    }
    if let Some(document) = &bundle.orchestration {
        if !orchestration_references_exist(
            document,
            &known_node_ids,
            &known_subscriptions,
            &known_group_ids,
        ) {
            return Err(invalid_bundle(locale));
        }
    }

    for subscription in &bundle.subscriptions {
        sqlx::query(
            r#"
            INSERT INTO subscriptions (
                id, tag, url, updated_at, status,
                refresh_interval_hours, last_refreshed_at, next_refresh_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            ON CONFLICT(id) DO UPDATE SET
                tag = excluded.tag,
                url = excluded.url,
                updated_at = excluded.updated_at,
                status = excluded.status,
                refresh_interval_hours = excluded.refresh_interval_hours,
                last_refreshed_at = excluded.last_refreshed_at,
                next_refresh_at = excluded.next_refresh_at
            "#,
        )
        .bind(&subscription.id)
        .bind(&subscription.tag)
        .bind(&subscription.url)
        .bind(&subscription.updated_at)
        .bind(&subscription.status)
        .bind(subscription.refresh_interval_hours)
        .bind(&subscription.last_refreshed_at)
        .bind(&subscription.next_refresh_at)
        .execute(&mut *tx)
        .await?;
    }

    for node in &bundle.nodes {
        sqlx::query(
            r#"
            INSERT INTO nodes (
                id, name, tag, link, protocol, address,
                subscription_id, created_at, country_code
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                tag = excluded.tag,
                link = excluded.link,
                protocol = excluded.protocol,
                address = excluded.address,
                subscription_id = excluded.subscription_id,
                created_at = excluded.created_at,
                country_code = CASE
                    WHEN address IS excluded.address THEN excluded.country_code
                    ELSE NULL
                END
            "#,
        )
        .bind(&node.id)
        .bind(&node.name)
        .bind(&node.tag)
        .bind(&node.link)
        .bind(&node.protocol)
        .bind(&node.address)
        .bind(&node.subscription_id)
        .bind(&node.created_at)
        .bind(&node.country_code)
        .execute(&mut *tx)
        .await?;
    }

    for group in &bundle.groups {
        let target_id = group_id_map
            .get(&group.id)
            .cloned()
            .unwrap_or_else(|| group.id.clone());
        sqlx::query(
            r#"
            INSERT INTO groups (id, name, policy, filter_tag, sort_order, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                policy = excluded.policy,
                filter_tag = excluded.filter_tag,
                sort_order = excluded.sort_order
            "#,
        )
        .bind(&target_id)
        .bind(&group.name)
        .bind(&group.policy)
        .bind(&group.filter_tag)
        .bind(group.sort_order)
        .bind(&group.created_at)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM group_members WHERE group_id = ?")
            .bind(&target_id)
            .execute(&mut *tx)
            .await?;
        for member in &group.members {
            sqlx::query(
                "INSERT INTO group_members (group_id, node_id, weight, sort_order)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .bind(&target_id)
            .bind(&member.node_id)
            .bind(member.weight)
            .bind(member.sort_order)
            .execute(&mut *tx)
            .await?;
        }
    }

    if let Some(document) = &bundle.orchestration {
        let raw = serde_json::to_string(document)
            .map_err(|error| ApiError::internal_logged(locale, error))?;
        sqlx::query(
            "INSERT INTO config_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(chaos_store::META_ORCHESTRATION_DRAFT)
        .bind(raw)
        .execute(&mut *tx)
        .await?;
    }

    let has_published_flow =
        sqlx::query_scalar::<_, String>("SELECT value FROM config_meta WHERE key = ?1")
            .bind(chaos_store::META_ORCHESTRATION_FLOW)
            .fetch_optional(&mut *tx)
            .await?
            .is_some();
    let orchestration_imported = bundle.orchestration.is_some();
    let needs_republish = orchestration_imported
        || (has_published_flow
            && (!bundle.subscriptions.is_empty()
                || !bundle.nodes.is_empty()
                || !bundle.groups.is_empty()));
    if needs_republish {
        sqlx::query(
            "INSERT INTO config_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(chaos_store::META_ORCHESTRATION_NEEDS_REPUBLISH)
        .bind("true")
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    Ok(Json(ImportConfigBundleResponse {
        ok: true,
        subscriptions_imported: bundle.subscriptions.len(),
        nodes_imported: bundle.nodes.len(),
        groups_imported: bundle.groups.len(),
        orchestration_imported,
        needs_republish,
    }))
}

fn remap_group_ids(document: &mut OrchestrationDocument, mapping: &HashMap<String, String>) {
    if mapping.is_empty() {
        return;
    }
    let canvas_group_ids: HashSet<String> = document
        .nodes
        .iter()
        .filter(|node| node.kind == FlowNodeKind::NodeGroup)
        .map(|node| node.id.clone())
        .collect();
    for node in &mut document.nodes {
        if node.kind == FlowNodeKind::NodeGroup {
            if let Some(runtime_id) = node.data.runtime_group_id.as_mut() {
                if let Some(mapped) = mapping.get(runtime_id) {
                    *runtime_id = mapped.clone();
                }
            }
        }
        for source in node
            .data
            .sources
            .iter_mut()
            .chain(node.data.hops.iter_mut())
        {
            if let GroupSource::Group { id, .. } = source {
                if !canvas_group_ids.contains(id) {
                    if let Some(mapped) = mapping.get(id) {
                        *id = mapped.clone();
                    }
                }
            }
        }
    }
}

fn orchestration_references_exist(
    document: &OrchestrationDocument,
    known_nodes: &HashSet<String>,
    known_subscriptions: &HashSet<String>,
    known_groups: &HashSet<String>,
) -> bool {
    let canvas_groups: HashSet<&str> = document
        .nodes
        .iter()
        .filter(|node| node.kind == FlowNodeKind::NodeGroup)
        .flat_map(|node| {
            std::iter::once(node.id.as_str()).chain(node.data.runtime_group_id.as_deref())
        })
        .collect();
    let source_exists = |source: &GroupSource| match source {
        GroupSource::Node { id, .. } => known_nodes.contains(id),
        GroupSource::Subscription { id, .. } => known_subscriptions.contains(id),
        GroupSource::Group { id, .. } => {
            canvas_groups.contains(id.as_str()) || known_groups.contains(id)
        }
    };
    document.nodes.iter().all(|node| {
        node.data
            .sources
            .iter()
            .chain(node.data.hops.iter())
            .all(&source_exists)
    })
}

pub fn config_router() -> Router<AppState> {
    Router::new()
        .route("/config/export", get(export_config))
        .route("/config/import", post(import_config))
        .route("/config/bundle/export", get(export_config_bundle))
        .route(
            "/config/bundle/import",
            post(import_config_bundle).layer(DefaultBodyLimit::max(MAX_CONFIG_BUNDLE_BYTES)),
        )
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

    fn sample_bundle() -> ConfigBundle {
        ConfigBundle {
            format: CONFIG_BUNDLE_FORMAT.to_string(),
            version: CONFIG_BUNDLE_VERSION,
            exported_at: Some("2026-01-01T00:00:00+00:00".to_string()),
            app_version: Some("0.1.45".to_string()),
            subscriptions: vec![ConfigBundleSubscription {
                id: "sub-1".to_string(),
                tag: Some("main".to_string()),
                url: "https://example.com/subscription".to_string(),
                updated_at: "2026-01-01T00:00:00+00:00".to_string(),
                status: "ok".to_string(),
                refresh_interval_hours: 6,
                last_refreshed_at: Some("2026-01-01T00:00:00+00:00".to_string()),
                next_refresh_at: Some("2026-01-01T06:00:00+00:00".to_string()),
            }],
            nodes: vec![ConfigBundleNode {
                id: "node-1".to_string(),
                name: "Example".to_string(),
                tag: Some("us".to_string()),
                link: "trojan://secret@example.com:443#Example".to_string(),
                protocol: Some("trojan".to_string()),
                address: Some("example.com:443".to_string()),
                subscription_id: Some("sub-1".to_string()),
                created_at: "2026-01-01T00:00:00+00:00".to_string(),
                country_code: Some("US".to_string()),
            }],
            groups: vec![ConfigBundleGroup {
                id: "group-1".to_string(),
                name: "HK".to_string(),
                policy: "min_moving_avg".to_string(),
                filter_tag: None,
                sort_order: 1,
                created_at: "2026-01-01T00:00:00+00:00".to_string(),
                members: vec![ConfigBundleGroupMember {
                    node_id: "node-1".to_string(),
                    weight: 2,
                    sort_order: 0,
                }],
            }],
            orchestration: Some(sample_orchestration()),
        }
    }

    fn sample_orchestration() -> OrchestrationDocument {
        let mut document = OrchestrationDocument::default();
        let group = document
            .nodes
            .iter_mut()
            .find(|node| node.kind == FlowNodeKind::NodeGroup)
            .expect("default orchestration has a group");
        group.data.sources.push(GroupSource::Node {
            id: "node-1".to_string(),
            weight: 1,
        });
        document
    }

    async fn post_bundle(app: &Router, token: &str, bundle: &ConfigBundle) -> Response {
        app.clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/config/bundle/import")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(bundle).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn json_body<T: serde::de::DeserializeOwned>(res: Response) -> T {
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn bundle_export_includes_all_subscriptions_and_nodes() {
        let (app, state) = test_app().await;
        let subscription = chaos_store::insert_subscription(
            &state.pool,
            Some("main"),
            "https://example.com/sub",
            "ok",
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE subscriptions
             SET refresh_interval_hours = 12, last_refreshed_at = ?1, next_refresh_at = ?2
             WHERE id = ?3",
        )
        .bind("2026-01-01T00:00:00+00:00")
        .bind("2026-01-01T12:00:00+00:00")
        .bind(&subscription.id)
        .execute(&state.pool)
        .await
        .unwrap();
        let node = chaos_store::insert_node_with_id(
            &state.pool,
            Some("node-1".to_string()),
            chaos_store::NewNode {
                name: "HK 01",
                tag: Some("hk"),
                link: "trojan://secret@example.com:443#HK",
                protocol: Some("trojan"),
                address: Some("example.com:443"),
                subscription_id: Some(&subscription.id),
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE nodes SET country_code = 'HK' WHERE id = ?1")
            .bind(&node.id)
            .execute(&state.pool)
            .await
            .unwrap();
        let group = chaos_store::insert_group(&state.pool, "HK", "min_moving_avg", None, 1)
            .await
            .unwrap();
        chaos_store::replace_group_members(&state.pool, &group.id, &[(node.id.clone(), 2, 0)])
            .await
            .unwrap();
        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_DRAFT,
            &serde_json::to_string(&sample_orchestration()).unwrap(),
        )
        .await
        .unwrap();
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();

        let res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/config/bundle/export")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bundle: ConfigBundle = json_body(res).await;
        assert_eq!(bundle.format, CONFIG_BUNDLE_FORMAT);
        assert_eq!(bundle.version, CONFIG_BUNDLE_VERSION);
        assert_eq!(
            bundle.app_version.as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert!(bundle.exported_at.is_some());
        assert_eq!(bundle.subscriptions.len(), 1);
        let exported_subscription = &bundle.subscriptions[0];
        assert_eq!(exported_subscription.id, subscription.id);
        assert_eq!(exported_subscription.tag.as_deref(), Some("main"));
        assert_eq!(exported_subscription.url, "https://example.com/sub");
        assert_eq!(exported_subscription.status, "ok");
        assert_eq!(exported_subscription.refresh_interval_hours, 12);
        assert_eq!(
            exported_subscription.last_refreshed_at.as_deref(),
            Some("2026-01-01T00:00:00+00:00")
        );
        assert_eq!(bundle.nodes.len(), 1);
        let exported_node = &bundle.nodes[0];
        assert_eq!(exported_node.id, "node-1");
        assert_eq!(exported_node.name, "HK 01");
        assert_eq!(exported_node.tag.as_deref(), Some("hk"));
        assert_eq!(exported_node.link, "trojan://secret@example.com:443#HK");
        assert_eq!(exported_node.protocol.as_deref(), Some("trojan"));
        assert_eq!(exported_node.address.as_deref(), Some("example.com:443"));
        assert_eq!(
            exported_node.subscription_id.as_deref(),
            Some(subscription.id.as_str())
        );
        assert_eq!(exported_node.country_code.as_deref(), Some("HK"));
        assert_eq!(bundle.groups.len(), 2);
        let exported_group = bundle
            .groups
            .iter()
            .find(|item| item.id == group.id)
            .expect("exported group");
        assert_eq!(exported_group.id, group.id);
        assert_eq!(exported_group.name, "HK");
        assert_eq!(exported_group.policy, "min_moving_avg");
        assert_eq!(exported_group.members.len(), 1);
        assert_eq!(exported_group.members[0].node_id, "node-1");
        assert_eq!(exported_group.members[0].weight, 2);
        assert_eq!(bundle.orchestration, Some(sample_orchestration()));
    }

    #[tokio::test]
    async fn bundle_import_creates_and_updates_subscriptions_and_nodes() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        chaos_store::set_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW, "{}")
            .await
            .unwrap();
        let mut bundle = sample_bundle();

        let res = post_bundle(&app, &token, &bundle).await;
        assert_eq!(res.status(), StatusCode::OK);
        let imported: ImportConfigBundleResponse = json_body(res).await;
        assert!(imported.ok);
        assert_eq!(imported.subscriptions_imported, 1);
        assert_eq!(imported.nodes_imported, 1);
        assert_eq!(imported.groups_imported, 1);
        assert!(imported.orchestration_imported);
        assert!(imported.needs_republish);

        let subscription = chaos_store::get_subscription(&state.pool, "sub-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(subscription.tag.as_deref(), Some("main"));
        assert_eq!(subscription.url, "https://example.com/subscription");
        assert_eq!(subscription.refresh_interval_hours, 6);
        assert_eq!(
            subscription.next_refresh_at.as_deref(),
            Some("2026-01-01T06:00:00+00:00")
        );
        let node = chaos_store::get_node(&state.pool, "node-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(node.name, "Example");
        assert_eq!(node.protocol.as_deref(), Some("trojan"));
        assert_eq!(node.address.as_deref(), Some("example.com:443"));
        assert_eq!(node.subscription_id.as_deref(), Some("sub-1"));
        assert_eq!(node.country_code.as_deref(), Some("US"));
        let groups = chaos_store::list_groups(&state.pool).await.unwrap();
        assert_eq!(groups.len(), 2);
        let imported_group = groups
            .iter()
            .find(|item| item.id == "group-1")
            .expect("imported group");
        assert_eq!(imported_group.policy, "min_moving_avg");
        let members = chaos_store::list_all_group_members(&state.pool)
            .await
            .unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].node_id, "node-1");
        assert_eq!(members[0].weight, 2);
        let draft: OrchestrationDocument = serde_json::from_str(
            &chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(draft, sample_orchestration());
        assert_eq!(
            chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_NEEDS_REPUBLISH)
                .await
                .unwrap()
                .as_deref(),
            Some("true")
        );

        bundle.subscriptions[0].tag = Some("renamed".to_string());
        bundle.subscriptions[0].refresh_interval_hours = 24;
        bundle.nodes[0].name = "Renamed".to_string();
        bundle.nodes[0].tag = Some("jp".to_string());
        bundle.groups[0].name = "Renamed Group".to_string();
        bundle.groups[0].members[0].weight = 3;
        bundle.groups[0].members.push(ConfigBundleGroupMember {
            node_id: "node-2".to_string(),
            weight: 1,
            sort_order: 1,
        });
        bundle.nodes.push(ConfigBundleNode {
            id: "node-2".to_string(),
            name: "Second".to_string(),
            tag: None,
            link: "trojan://secret@example.net:443#Second".to_string(),
            protocol: Some("trojan".to_string()),
            address: Some("example.net:443".to_string()),
            subscription_id: Some("sub-1".to_string()),
            created_at: "2026-01-01T00:00:00+00:00".to_string(),
            country_code: None,
        });
        let res = post_bundle(&app, &token, &bundle).await;
        assert_eq!(res.status(), StatusCode::OK);
        let imported: ImportConfigBundleResponse = json_body(res).await;
        assert_eq!(imported.subscriptions_imported, 1);
        assert_eq!(imported.nodes_imported, 2);
        assert_eq!(imported.groups_imported, 1);

        let subscriptions = chaos_store::list_subscriptions(&state.pool).await.unwrap();
        assert_eq!(subscriptions.len(), 1);
        assert_eq!(subscriptions[0].tag.as_deref(), Some("renamed"));
        assert_eq!(subscriptions[0].refresh_interval_hours, 24);
        let nodes = chaos_store::list_nodes(&state.pool).await.unwrap();
        assert_eq!(nodes.len(), 2);
        let first = nodes.iter().find(|node| node.id == "node-1").unwrap();
        assert_eq!(first.name, "Renamed");
        assert_eq!(first.tag.as_deref(), Some("jp"));
        let groups = chaos_store::list_groups(&state.pool).await.unwrap();
        assert_eq!(groups.len(), 2);
        let imported_group = groups
            .iter()
            .find(|item| item.id == "group-1")
            .expect("imported group");
        assert_eq!(imported_group.name, "Renamed Group");
        let members = chaos_store::list_all_group_members(&state.pool)
            .await
            .unwrap();
        assert_eq!(members.len(), 2);
        let first_member = members
            .iter()
            .find(|member| member.node_id == "node-1")
            .unwrap();
        assert_eq!(first_member.weight, 3);
        assert!(members.iter().any(|member| member.node_id == "node-2"));
    }

    #[tokio::test]
    async fn bundle_import_rejects_invalid_bundles() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();

        let mut wrong_format = sample_bundle();
        wrong_format.format = "something-else".to_string();
        let mut wrong_version = sample_bundle();
        wrong_version.version = 99;
        let mut duplicate_subscription = sample_bundle();
        duplicate_subscription
            .subscriptions
            .push(duplicate_subscription.subscriptions[0].clone());
        let mut duplicate_node = sample_bundle();
        duplicate_node.nodes.push(duplicate_node.nodes[0].clone());
        let mut orphan = sample_bundle();
        orphan.nodes[0].subscription_id = Some("missing".to_string());
        let mut bad_url = sample_bundle();
        bad_url.subscriptions[0].url = "ftp://example.com/sub".to_string();
        let mut bad_link = sample_bundle();
        bad_link.nodes[0].link = "not-a-link".to_string();
        let mut bad_schedule = sample_bundle();
        bad_schedule.subscriptions[0].refresh_interval_hours = 100_000;
        let mut bad_country = sample_bundle();
        bad_country.nodes[0].country_code = Some("USA".to_string());
        let mut duplicate_group = sample_bundle();
        duplicate_group
            .groups
            .push(duplicate_group.groups[0].clone());
        let mut bad_policy = sample_bundle();
        bad_policy.groups[0].policy = "round_robin".to_string();
        let mut duplicate_member = sample_bundle();
        let repeated = duplicate_member.groups[0].members[0].clone();
        duplicate_member.groups[0].members.push(repeated);
        let mut orphan_member = sample_bundle();
        orphan_member.groups[0].members[0].node_id = "missing".to_string();
        let mut dangling_orchestration_source = sample_bundle();
        {
            let document = dangling_orchestration_source
                .orchestration
                .as_mut()
                .unwrap();
            let group = document
                .nodes
                .iter_mut()
                .find(|node| node.kind == FlowNodeKind::NodeGroup)
                .unwrap();
            group.data.sources[0] = GroupSource::Node {
                id: "missing".to_string(),
                weight: 1,
            };
        }

        for bundle in [
            wrong_format,
            wrong_version,
            duplicate_subscription,
            duplicate_node,
            orphan,
            bad_url,
            bad_link,
            bad_schedule,
            bad_country,
            duplicate_group,
            bad_policy,
            duplicate_member,
            orphan_member,
            dangling_orchestration_source,
        ] {
            let res = post_bundle(&app, &token, &bundle).await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
            let body: serde_json::Value = json_body(res).await;
            assert_eq!(body["error"]["code"], "invalid_config_bundle");
        }
        assert!(chaos_store::list_subscriptions(&state.pool)
            .await
            .unwrap()
            .is_empty());
        assert!(chaos_store::list_nodes(&state.pool)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn bundle_import_accepts_v1_and_leaves_orchestration_untouched() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_DRAFT,
            r#"{"version":5,"nodes":[],"edges":[]}"#,
        )
        .await
        .unwrap();
        let mut bundle = sample_bundle();
        bundle.version = 1;
        bundle.groups.clear();
        bundle.orchestration = None;

        let res = post_bundle(&app, &token, &bundle).await;
        assert_eq!(res.status(), StatusCode::OK);
        let imported: ImportConfigBundleResponse = json_body(res).await;
        assert_eq!(imported.groups_imported, 0);
        assert!(!imported.orchestration_imported);
        assert_eq!(
            chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT)
                .await
                .unwrap()
                .as_deref(),
            Some(r#"{"version":5,"nodes":[],"edges":[]}"#)
        );
    }

    #[tokio::test]
    async fn bundle_import_accepts_an_incomplete_orchestration_draft() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        let mut bundle = sample_bundle();
        let mut document = sample_orchestration();
        document
            .nodes
            .retain(|node| node.kind != FlowNodeKind::Start);
        assert!(!document.validate().valid);
        bundle.orchestration = Some(document);

        let res = post_bundle(&app, &token, &bundle).await;
        assert_eq!(res.status(), StatusCode::OK);
        let imported: ImportConfigBundleResponse = json_body(res).await;
        assert!(imported.orchestration_imported);
        let stored: OrchestrationDocument = serde_json::from_str(
            &chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert!(stored
            .nodes
            .iter()
            .all(|node| node.kind != FlowNodeKind::Start));
    }

    #[tokio::test]
    async fn bundle_import_merges_groups_that_match_by_name() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        let existing = chaos_store::insert_group(&state.pool, "HK", "min_moving_avg", None, 0)
            .await
            .unwrap();
        let mut bundle = sample_bundle();
        bundle.orchestration = Some({
            let mut document = sample_orchestration();
            let group = document
                .nodes
                .iter_mut()
                .find(|node| node.kind == FlowNodeKind::NodeGroup)
                .expect("default orchestration has a group");
            group.data.runtime_group_id = Some("group-1".to_string());
            document
        });

        let res = post_bundle(&app, &token, &bundle).await;
        assert_eq!(res.status(), StatusCode::OK);
        let groups = chaos_store::list_groups(&state.pool).await.unwrap();
        assert_eq!(groups.len(), 2);
        assert!(groups.iter().all(|group| group.id != "group-1"));
        let merged = groups
            .iter()
            .find(|group| group.id == existing.id)
            .expect("existing group is updated in place");
        assert_eq!(merged.name, "HK");
        let members = chaos_store::list_all_group_members(&state.pool)
            .await
            .unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].group_id, existing.id);
        assert_eq!(members[0].node_id, "node-1");
        let draft: OrchestrationDocument = serde_json::from_str(
            &chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let group = draft
            .nodes
            .iter()
            .find(|node| node.kind == FlowNodeKind::NodeGroup)
            .unwrap();
        assert_eq!(
            group.data.runtime_group_id.as_deref(),
            Some(existing.id.as_str())
        );
    }

    #[tokio::test]
    async fn bundle_import_rejects_group_renames_that_collide() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        chaos_store::insert_group(&state.pool, "HK", "min_moving_avg", None, 0)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO groups (id, name, policy, filter_tag, sort_order, created_at)
             VALUES ('group-1', 'Other', 'min_moving_avg', NULL, 0, '2026-01-01T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap();

        let res = post_bundle(&app, &token, &sample_bundle()).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value = json_body(res).await;
        assert_eq!(body["error"]["code"], "invalid_config_bundle");
    }

    #[tokio::test]
    async fn bundle_import_after_a_restore_requires_a_restart() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        state.mark_database_replaced();

        let res = post_bundle(&app, &token, &sample_bundle()).await;
        assert_eq!(res.status(), StatusCode::CONFLICT);
        let body: serde_json::Value = json_body(res).await;
        assert_eq!(body["error"]["code"], "database_restart_required");
    }
}
