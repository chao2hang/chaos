//! Persisted V2 drag-and-drop orchestration graph and atomic publication.

use std::collections::{HashMap, HashSet};

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chaos_core::orchestration::{
    FlowNode, FlowNodeKind, GroupSource, OrchestrationDocument, RouteProbe, RouteSimulation,
    ValidationReport, MAX_RULE_MATCHERS, ORCHESTRATION_VERSION,
};
use chaos_store::{PublishedGroup, PublishedOrchestrationPlan, PublishedRoutingRule};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::ExternalUser;
use crate::error::ApiError;
use crate::locale::RequestLocale;
use crate::routes::runtime::ApplyResponse;
use crate::state::AppState;

const MAX_FLOW_NODES: usize = 500;
const MAX_FLOW_EDGES: usize = 1_500;
const MAX_FLOW_SOURCES: usize = 10_000;

#[derive(Debug, Serialize)]
struct PublishResponse {
    document: OrchestrationDocument,
    applied: ApplyResponse,
    /// Issues the graph still has after the apply succeeded. None of them block
    /// publication — an error would have aborted it — but they are exactly what
    /// the operator has to see, or nobody ever learns that the only healthy member
    /// of a group has no failover.
    warnings: Vec<PlanIssue>,
}

#[derive(Debug, Serialize)]
struct OrchestrationResponse {
    #[serde(flatten)]
    document: OrchestrationDocument,
    needs_republish: bool,
}

#[derive(Debug)]
struct PublishIssue {
    code: &'static str,
    node_id: String,
}

#[derive(Debug)]
enum PrepareError {
    Validation(ValidationReport),
    Resource(PublishIssue),
    Serialization(serde_json::Error),
}

#[derive(Debug, Default)]
struct SourceCatalog {
    node_ids: HashSet<String>,
    subscription_ids: HashSet<String>,
    nodes_by_subscription: HashMap<String, Vec<String>>,
    group_ids: HashSet<String>,
    members_by_group: HashMap<String, Vec<(String, u32)>>,
}

impl SourceCatalog {
    async fn load(state: &AppState) -> Result<Self, ApiError> {
        let (nodes, subscriptions, groups, members) = tokio::join!(
            chaos_store::list_nodes(&state.pool),
            chaos_store::list_subscriptions(&state.pool),
            chaos_store::list_groups(&state.pool),
            chaos_store::list_all_group_members(&state.pool),
        );
        let nodes = nodes?;
        let subscriptions = subscriptions?;
        let groups = groups?;
        let members = members?;
        let node_ids = nodes.iter().map(|node| node.id.clone()).collect();
        let mut nodes_by_subscription: HashMap<String, Vec<String>> = HashMap::new();
        for node in &nodes {
            if let Some(subscription_id) = &node.subscription_id {
                nodes_by_subscription
                    .entry(subscription_id.clone())
                    .or_default()
                    .push(node.id.clone());
            }
        }
        let mut members_by_group: HashMap<String, Vec<(String, u32)>> = HashMap::new();
        for member in members {
            members_by_group.entry(member.group_id).or_default().push((
                member.node_id,
                u32::try_from(member.weight.clamp(1, 99)).unwrap_or(1),
            ));
        }
        for group in &groups {
            if members_by_group
                .get(&group.id)
                .is_some_and(|members| !members.is_empty())
            {
                continue;
            }
            if let Some(tag) = group
                .filter_tag
                .as_deref()
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
            {
                let tagged = nodes
                    .iter()
                    .filter(|node| node.tag.as_deref() == Some(tag))
                    .map(|node| (node.id.clone(), 1))
                    .collect::<Vec<_>>();
                if !tagged.is_empty() {
                    members_by_group.insert(group.id.clone(), tagged);
                }
            }
        }
        Ok(Self {
            node_ids,
            subscription_ids: subscriptions
                .into_iter()
                .map(|subscription| subscription.id)
                .collect(),
            nodes_by_subscription,
            group_ids: groups.into_iter().map(|group| group.id).collect(),
            members_by_group,
        })
    }
}

pub fn orchestration_router() -> Router<AppState> {
    Router::new()
        .route(
            "/orchestration",
            get(get_orchestration).put(put_orchestration),
        )
        .route("/orchestration/validate", post(validate_document))
        .route("/orchestration/publish", post(publish_document))
        .route("/orchestration/simulate", post(simulate_document))
        .route("/orchestration/plan", post(plan_document))
        .route("/orchestration/capabilities", get(capabilities))
}

#[derive(Debug, Serialize)]
struct CapabilitiesResponse {
    api_version: &'static str,
    document_version: u32,
    authentication: Vec<&'static str>,
    operations: Vec<&'static str>,
    publish_requires: Vec<&'static str>,
    validation_rules: Vec<&'static str>,
}

async fn capabilities(
    user: ExternalUser,
    RequestLocale(locale): RequestLocale,
) -> Result<Json<CapabilitiesResponse>, ApiError> {
    user.require_scope("orchestration:read", locale)?;
    Ok(Json(CapabilitiesResponse {
        api_version: "v1",
        document_version: ORCHESTRATION_VERSION,
        authentication: vec!["Bearer JWT", "Bearer chaos_sk_<secret>"],
        operations: vec!["validate", "simulate", "plan", "publish"],
        publish_requires: vec![
            "admin user",
            "orchestration:publish scope",
            "healthy outbound",
        ],
        validation_rules: vec![
            "graph structure and matcher syntax",
            "resource references and expanded group membership",
            "known dead nodes cannot be the only members of a group",
            "a single healthy member is allowed but reported as degraded",
        ],
    }))
}

/// Request body for `simulate`: the graph plus an optional probe.
///
/// Kept as the raw value so the document goes through the same
/// [`DocumentPayload`] guard as `validate` / `publish`. Serde-level parsing made
/// `{ "document": {} }` look like a valid (all-default) document and answered
/// 200 instead of the documented 400, and it turned a bad `probe` into a
/// 422 `text/plain` with Rust type names in it.
#[derive(Debug, Deserialize)]
#[serde(transparent)]
struct SimulateRequest(serde_json::Value);

impl SimulateRequest {
    fn into_parts(
        self,
        locale: chaos_i18n::Locale,
    ) -> Result<(OrchestrationDocument, RouteProbe), ApiError> {
        let value = self.0;
        let probe = match value.get("probe") {
            Some(raw) => serde_json::from_value::<RouteProbe>(raw.clone())
                .map_err(|_| ApiError::bad_request("invalid_probe", locale))?,
            None => RouteProbe::default(),
        };
        let document = DocumentPayload(value).into_document(locale)?;
        Ok((document, probe))
    }
}

async fn simulate_document(
    user: ExternalUser,
    RequestLocale(locale): RequestLocale,
    Json(body): Json<SimulateRequest>,
) -> Result<Json<RouteSimulation>, ApiError> {
    user.require_scope("orchestration:simulate", locale)?;
    let (document, probe) = body.into_parts(locale)?;
    let document = normalize_document(document);
    check_document_limits(&document, locale)?;
    let compiled = document.compile().map_err(|report| {
        tracing::debug!(issues = ?report.issues, "simulate rejected invalid document");
        ApiError::bad_request("orchestration_invalid", locale)
    })?;
    Ok(Json(compiled.simulate(&probe)))
}

async fn get_orchestration(
    user: ExternalUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
) -> Result<Json<OrchestrationResponse>, ApiError> {
    user.require_scope("orchestration:read", locale)?;
    // A fallback is only safe when there is no draft. Serving a published
    // graph on draft read errors lets the next Save overwrite a newer or
    // corrupted draft which the operator never saw.
    let document = if let Some(draft) = load_draft(&state, locale).await? {
        draft
    } else if let Some(published) =
        crate::routes::runtime::load_published_graph(&state, locale).await?
    {
        normalize_document(published.document)
    } else if let Some(raw) =
        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW).await?
    {
        // Read an unmarked flow for the editor, but never promote it to a
        // runtime publication: older profile activation also wrote this row.
        let (document, _) = crate::routes::runtime::compile_published_document(&raw, locale)?;
        normalize_document(document)
    } else if let Some(raw) =
        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW_LEGACY).await?
    {
        normalize_document(read_persisted_document(&raw, "legacy", locale)?)
    } else {
        OrchestrationDocument::default()
    };
    let needs_republish =
        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_NEEDS_REPUBLISH)
            .await?
            .as_deref()
            == Some("true");
    Ok(Json(OrchestrationResponse {
        document,
        needs_republish,
    }))
}

async fn load_draft(
    state: &AppState,
    locale: chaos_i18n::Locale,
) -> Result<Option<OrchestrationDocument>, ApiError> {
    chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT)
        .await?
        .map(|raw| read_persisted_document(&raw, "draft", locale).map(normalize_document))
        .transpose()
}

pub(crate) fn read_persisted_document(
    raw: &str,
    source: &str,
    locale: chaos_i18n::Locale,
) -> Result<OrchestrationDocument, ApiError> {
    let unreadable = || ApiError::conflict("orchestration_document_unreadable", locale);
    let document: OrchestrationDocument = serde_json::from_str(raw).map_err(|error| {
        tracing::error!(source, error = %error, "invalid persisted orchestration document");
        unreadable()
    })?;
    if document.version > ORCHESTRATION_VERSION {
        tracing::error!(
            source,
            version = document.version,
            "persisted orchestration document is newer than this build"
        );
        return Err(ApiError::conflict("unsupported_version", locale));
    }
    if document.nodes.is_empty() {
        tracing::error!(source, "stored orchestration document has no nodes");
        return Err(unreadable());
    }
    let document = chaos_core::orchestration::migrate_orchestration_document(document);
    check_document_limits(&document, locale).map_err(|error| {
        tracing::error!(
            source,
            code = error.code,
            "stored orchestration exceeds document limits"
        );
        unreadable()
    })?;
    Ok(document)
}

async fn put_orchestration(
    admin: ExternalUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    Json(payload): Json<DocumentPayload>,
) -> Result<Json<OrchestrationDocument>, ApiError> {
    admin.require_admin(locale)?;
    // `require_admin` is satisfied by *any* API key, because only administrators
    // can mint one — the key inherits its owner's role. Scopes are what keeps a
    // read-only automation key from writing: without this check a key created
    // with just `diagnostics:read` could replace (or blank) the operator's draft.
    // Saving a draft is part of the publish workflow, so it takes the publish
    // scope; JWT callers are unaffected (`has_scope` is always true for them).
    admin.require_scope("orchestration:publish", locale)?;
    let _runtime_guard = state.runtime_lock.lock().await;
    load_draft(&state, locale).await?;
    // Same hazard as publish: `{}` deserializes to an all-default document, and
    // normalizing it then stores the start/end/direct skeleton over whatever the
    // operator had in the editor. Reuse the shared envelope parser so an empty
    // body is a 400 instead of a silent draft wipe.
    let document = normalize_document(payload.into_document(locale)?);
    check_document_limits(&document, locale)?;
    let raw = serde_json::to_string(&document)
        .map_err(|error| ApiError::internal_logged(locale, error))?;
    chaos_store::set_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT, &raw).await?;
    Ok(Json(document))
}

/// Request body for the endpoints that take a whole document.
///
/// `validate` / `publish` take a bare document while `plan` / `simulate` take
/// `{ "document": … }`. A caller that guessed the wrong envelope used to
/// deserialize into an all-default document, which `normalize_document` then
/// filled with the start/end/direct skeleton — so the publish succeeded and
/// silently replaced a working config with "everything goes direct".
///
/// Accept both shapes and refuse anything that is neither, so the mistake
/// surfaces as a 400 instead of destroying the live configuration.
#[derive(Debug, Deserialize)]
#[serde(transparent)]
pub(crate) struct DocumentPayload(serde_json::Value);

/// How much graph a body object carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraphPresence {
    /// At least one node or edge.
    Graph,
    /// The keys exist but every array is empty: `{}`, `{"nodes":[]}`,
    /// `{"edges":[]}`, `{"document":{"nodes":[]}}` — all of these used to pass a
    /// key-presence test, normalize into the start/end/direct skeleton, and let
    /// `publish` replace a working routing table with "everything goes direct"
    /// (`PUT /orchestration` blanked the draft the same way).
    Empty,
    /// A graph key holds something that is not an array — let serde report it as
    /// `invalid_document` rather than pretending the body is merely empty.
    Malformed,
}

fn graph_presence(map: &serde_json::Map<String, serde_json::Value>) -> GraphPresence {
    let mut presence = GraphPresence::Empty;
    for key in ["nodes", "edges"] {
        match map.get(key) {
            None => {}
            Some(serde_json::Value::Array(items)) if items.is_empty() => {}
            Some(serde_json::Value::Array(_)) => return GraphPresence::Graph,
            Some(_) => presence = GraphPresence::Malformed,
        }
    }
    presence
}

impl DocumentPayload {
    pub(crate) fn new(value: serde_json::Value) -> Self {
        Self(value)
    }

    pub(crate) fn into_document(
        self,
        locale: chaos_i18n::Locale,
    ) -> Result<OrchestrationDocument, ApiError> {
        let value = self.0;
        let map = match value {
            serde_json::Value::Object(ref map) => map,
            _ => return Err(ApiError::bad_request("invalid_document", locale)),
        };
        // Envelope form wins when present; otherwise the payload must at least
        // carry the graph so an accidental `{}` cannot pass as a document.
        let doc_value = match map.get("document") {
            // The envelope form carries the same hazard as the bare form: an
            // empty inner object has no graph, and normalizing it publishes the
            // start/end/direct skeleton over a working config. Check the inner
            // value, not just the presence of the key.
            Some(inner) => match inner.as_object() {
                Some(inner_map)
                    if inner_map.contains_key("nodes") || inner_map.contains_key("edges") =>
                {
                    inner.clone()
                }
                Some(_) => return Err(ApiError::bad_request("empty_document", locale)),
                None => return Err(ApiError::bad_request("invalid_document", locale)),
            },
            // A graph key that is present but empty is the same hazard as a
            // missing one: `{"nodes":[]}` normalized into the start/end/direct
            // skeleton and published, and `PUT /orchestration` with it wiped the
            // operator's draft. Presence alone is not enough.
            None => value,
        };
        match doc_value
            .as_object()
            .map(graph_presence)
            .unwrap_or(GraphPresence::Malformed)
        {
            GraphPresence::Graph => {}
            GraphPresence::Empty => return Err(ApiError::bad_request("empty_document", locale)),
            GraphPresence::Malformed => {
                return Err(ApiError::bad_request("invalid_document", locale))
            }
        }
        let document: OrchestrationDocument = serde_json::from_value(doc_value)
            .map_err(|_| ApiError::bad_request("invalid_document", locale))?;
        // `normalize_document` migrates every older version up to the current
        // one, which is what keeps old drafts and clients working. It also
        // rewrote a *newer* version down, so a v6 client's document was
        // validated as v5 and its unknown fields silently dropped. Refuse those
        // instead: this server cannot know what a future schema means.
        if document.version > ORCHESTRATION_VERSION {
            return Err(ApiError::bad_request("unsupported_version", locale));
        }
        Ok(document)
    }
}

async fn validate_document(
    user: ExternalUser,
    RequestLocale(locale): RequestLocale,
    Json(payload): Json<DocumentPayload>,
) -> Result<Json<ValidationReport>, ApiError> {
    user.require_scope("orchestration:validate", locale)?;
    let document = normalize_document(payload.into_document(locale)?);
    check_document_limits(&document, locale)?;
    Ok(Json(document.validate()))
}

/// Request body for `plan`: the graph plus the optional degraded-group opt-in.
///
/// Raw value for the same reason as [`SimulateRequest`]: the document must pass
/// the shared empty-document guard, and the opt-in has to work in both the bare
/// and the wrapped shape (`allow_degraded_groups` used to be dropped silently
/// whenever the caller sent the graph unwrapped).
#[derive(Debug, Deserialize)]
#[serde(transparent)]
struct PlanRequest(serde_json::Value);

impl PlanRequest {
    fn into_parts(
        self,
        locale: chaos_i18n::Locale,
    ) -> Result<(OrchestrationDocument, bool), ApiError> {
        let value = self.0;
        let allow_degraded_groups = value
            .get("allow_degraded_groups")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let document = DocumentPayload(value).into_document(locale)?;
        Ok((document, allow_degraded_groups))
    }
}

#[derive(Debug, Serialize)]
struct GroupPlan {
    node_id: String,
    name: String,
    policy: String,
    member_count: usize,
    healthy_member_count: usize,
    unknown_member_count: usize,
    members: Vec<GroupMemberPlan>,
}

#[derive(Debug, Serialize)]
struct GroupMemberPlan {
    node_id: String,
    name: Option<String>,
    alive: Option<bool>,
    latency_ms: Option<i64>,
    tested_at: Option<String>,
}

#[derive(Debug, Serialize)]
struct PlanIssue {
    severity: &'static str,
    code: &'static str,
    node_id: Option<String>,
    message: String,
}

#[derive(Debug, Serialize)]
struct PlanResponse {
    document: OrchestrationDocument,
    validation: ValidationReport,
    fallback: String,
    groups: Vec<GroupPlan>,
    issues: Vec<PlanIssue>,
    publishable: bool,
    requires_confirmation: bool,
}

async fn plan_document(
    user: ExternalUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    Json(body): Json<PlanRequest>,
) -> Result<Json<PlanResponse>, ApiError> {
    user.require_scope("orchestration:plan", locale)?;
    let (document, allow_degraded_groups) = body.into_parts(locale)?;
    let document = normalize_document(document);
    check_document_limits(&document, locale)?;
    let validation = document.validate();
    let catalog = SourceCatalog::load(&state).await?;
    let node_names: HashMap<String, String> = chaos_store::list_nodes(&state.pool)
        .await?
        .into_iter()
        .map(|node| (node.id, node.name))
        .collect();
    let latency: HashMap<String, chaos_store::LatencyResult> =
        chaos_store::list_latency_results(&state.pool)
            .await?
            .into_iter()
            .map(|result| (result.node_id.clone(), result))
            .collect();
    let analysis = analyze_document(
        &document,
        &catalog,
        &node_names,
        &latency,
        allow_degraded_groups,
    );
    let graph_ok = validation.valid && validation.dae_compatible;
    let has_error = analysis
        .issues
        .iter()
        .any(|issue| issue.severity == "error");
    let has_degraded = analysis
        .issues
        .iter()
        .any(|issue| issue.code == "group_no_redundancy");
    let requires_confirmation = has_degraded
        || analysis.issues.iter().any(|issue| {
            matches!(
                issue.code,
                "group_health_unknown" | "fallback_proxies_private_destinations"
            )
        });
    Ok(Json(PlanResponse {
        document,
        validation,
        fallback: analysis.fallback,
        groups: analysis.groups,
        issues: analysis.issues,
        publishable: graph_ok && !has_error,
        requires_confirmation,
    }))
}

/// Everything `plan_document` reports about a graph, computed in one place so
/// the plan endpoint and the publish endpoint can never disagree.
#[derive(Debug, Default)]
struct PlanAnalysis {
    fallback: String,
    groups: Vec<GroupPlan>,
    issues: Vec<PlanIssue>,
}

/// Issues a document has right now, independent of when it is submitted.
///
/// Planning reports them before the fact and publishing reports whatever
/// survived into its response, so an operator always sees the same verdict for
/// the same graph.
fn analyze_document(
    document: &OrchestrationDocument,
    catalog: &SourceCatalog,
    node_names: &HashMap<String, String>,
    latency: &HashMap<String, chaos_store::LatencyResult>,
    allow_degraded_groups: bool,
) -> PlanAnalysis {
    let mut issues = Vec::new();
    let mut groups = Vec::new();
    let mut fallback = "direct".to_string();
    // Groups that can actually carry traffic: the target of a compiled rule, or
    // the fallback. `ensure_publish_health` only rejects a dead group in this
    // set, so an all-dead group nobody routes to must not turn `publishable`
    // false either — otherwise `plan` says "no" for a graph `publish` accepts.
    let mut active_outbounds: std::collections::HashSet<String> = std::collections::HashSet::new();

    if let Ok(compiled) = document.compile() {
        fallback = compiled.fallback.clone();
        active_outbounds = compiled
            .conditions
            .iter()
            .map(|route| route.outbound.clone())
            .collect();
        active_outbounds.insert(fallback.clone());
        // A fallback that leaves through a proxy group also takes the router's
        // own management traffic (panel, SSH, DNS over TCP) upstream, which
        // cuts the session that publishes the graph. Say so before publishing.
        if chaos_core::orchestration::private_destinations_leave_via_fallback(&compiled) {
            issues.push(PlanIssue {
                severity: "warning",
                code: "fallback_proxies_private_destinations",
                node_id: None,
                message: "fallback is a proxy group and no private-network direct rule \
                          covers 10/8, 172.16/12, 192.168/16 and 169.254/16; traffic to \
                          the router's own LAN address (panel, SSH) will leave through \
                          the proxy. Add a destination-cidr rule for each private range \
                          pointing at direct before publishing."
                    .into(),
            });
        }
    }
    match expand_document_groups(document, catalog) {
        Ok(expanded) => {
            for node in document
                .nodes
                .iter()
                .filter(|node| node.kind == FlowNodeKind::NodeGroup)
            {
                let members = expanded.get(&node.id).cloned().unwrap_or_default();
                let details = members
                    .iter()
                    .map(|(node_id, _)| {
                        let result = latency.get(node_id);
                        GroupMemberPlan {
                            node_id: node_id.clone(),
                            name: node_names.get(node_id).cloned(),
                            alive: result.map(|r| r.alive != 0),
                            latency_ms: result.and_then(|r| r.latency_ms),
                            tested_at: result.map(|r| r.tested_at.clone()),
                        }
                    })
                    .collect::<Vec<_>>();
                let healthy = details.iter().filter(|m| m.alive == Some(true)).count();
                let unknown = details.iter().filter(|m| m.alive.is_none()).count();
                if details.is_empty() {
                    issues.push(PlanIssue {
                        severity: "error",
                        code: "group_source_empty",
                        node_id: Some(node.id.clone()),
                        message: "node group expands to no nodes".into(),
                    });
                } else if healthy == 0 && unknown == 0 {
                    let active = active_outbounds
                        .contains(&chaos_core::config_render::dae_identifier(&node.data.name));
                    issues.push(PlanIssue {
                        // An unused group with dead members is worth telling the
                        // operator about, but it cannot take down traffic, and
                        // publishing it is not blocked. Keeping it an error made
                        // `publishable` disagree with what `publish` does.
                        severity: if active { "error" } else { "warning" },
                        code: if active {
                            "group_all_members_dead"
                        } else {
                            "group_all_members_dead_unused"
                        },
                        node_id: Some(node.id.clone()),
                        message: if active {
                            "all expanded members failed the latest health test".into()
                        } else {
                            "all expanded members failed the latest health test, but no rule \
                             routes to this group"
                                .into()
                        },
                    });
                } else if healthy == 1 && unknown == 0 && !allow_degraded_groups {
                    issues.push(PlanIssue {
                        severity: "warning",
                        code: "group_no_redundancy",
                        node_id: Some(node.id.clone()),
                        message: "only one healthy member; failover is unavailable".into(),
                    });
                } else if unknown > 0 {
                    issues.push(PlanIssue {
                        severity: "warning",
                        code: "group_health_unknown",
                        node_id: Some(node.id.clone()),
                        message: "one or more members have no recorded health result".into(),
                    });
                }
                groups.push(GroupPlan {
                    node_id: node.id.clone(),
                    name: node.data.name.clone(),
                    policy: node.data.policy.clone(),
                    member_count: details.len(),
                    healthy_member_count: healthy,
                    unknown_member_count: unknown,
                    members: details,
                });
            }
        }
        Err(issue) => issues.push(PlanIssue {
            severity: "error",
            code: issue.code,
            node_id: Some(issue.node_id),
            message: "group source cannot be expanded from current resources".into(),
        }),
    }
    PlanAnalysis {
        fallback,
        groups,
        issues,
    }
}

async fn publish_document(
    admin: ExternalUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    Json(payload): Json<DocumentPayload>,
) -> Result<Json<PublishResponse>, ApiError> {
    admin.require_admin(locale)?;
    admin.require_scope("orchestration:publish", locale)?;
    let document = normalize_document(payload.into_document(locale)?);
    check_document_limits(&document, locale)?;
    // Publication commits the new plan before applying it to dae. A client that
    // disconnects or hits its request timeout must not cancel the handler
    // between those steps: dropping the future skips the rollback and leaves
    // the pending marker behind, which blocked every later publish.
    let task_state = state.clone();
    match tokio::spawn(async move { publish_document_locked(task_state, document, locale).await })
        .await
    {
        Ok(result) => result.map(Json),
        Err(error) => {
            tracing::error!(error = %error, "orchestration publish task failed");
            Err(ApiError::internal(locale))
        }
    }
}

async fn publish_document_locked(
    state: AppState,
    document: OrchestrationDocument,
    locale: chaos_i18n::Locale,
) -> Result<PublishResponse, ApiError> {
    let _runtime_guard = state.runtime_lock.lock().await;
    load_draft(&state, locale).await?;
    // Recover a marker left by an interrupted publication before taking a new
    // snapshot. Without this the commit below fails on the config_meta primary
    // key and answers 500 on every attempt until the service restarts.
    recover_pending_publication_locked(&state)
        .await
        .map_err(ApiError::from)?;
    let catalog = SourceCatalog::load(&state).await?;
    let (document, plan) = prepare_publish_plan(document, &catalog)
        .map_err(|error| map_prepare_error(error, locale))?;
    let latency: HashMap<String, chaos_store::LatencyResult> =
        chaos_store::list_latency_results(&state.pool)
            .await?
            .into_iter()
            .map(|result| (result.node_id.clone(), result))
            .collect();
    ensure_publish_health(&plan, &latency, locale)?;
    // Same analysis the plan endpoint shows, so anything the operator chose to
    // ignore there comes back attached to the publication that ignored it.
    let warnings: Vec<PlanIssue> =
        analyze_document(&document, &catalog, &HashMap::new(), &latency, false)
            .issues
            .into_iter()
            .filter(|issue| issue.severity == "warning")
            .collect();
    let snapshot = chaos_store::snapshot_orchestration_publication(&state.pool).await?;
    chaos_store::config_plane::publish_orchestration_v2_pending(&state.pool, &plan, &snapshot)
        .await?;
    let applied = match crate::routes::runtime::apply_current_config_locked(&state, locale).await {
        Ok(applied) => applied,
        Err(error) => {
            let restored = chaos_store::restore_orchestration_publication(
                &state.pool,
                &snapshot,
                &plan.document,
            )
            .await;
            if let Err(restore_error) = &restored {
                tracing::error!(error = %restore_error, "failed to restore orchestration publication");
            }
            return Err(if restored.is_ok() {
                error.with_draft_saved()
            } else {
                error
            });
        }
    };
    chaos_store::delete_meta(&state.pool, chaos_store::META_ORCHESTRATION_PENDING).await?;
    Ok(PublishResponse {
        document,
        applied,
        warnings,
    })
}

pub(crate) async fn recover_pending_publication(state: &AppState) -> anyhow::Result<()> {
    let _runtime_guard = state.runtime_lock.lock().await;
    recover_pending_publication_locked(state).await
}

async fn recover_pending_publication_locked(state: &AppState) -> anyhow::Result<()> {
    let Some(raw) =
        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_PENDING).await?
    else {
        return Ok(());
    };
    let snapshot: chaos_store::OrchestrationPublicationSnapshot = serde_json::from_str(&raw)?;
    let current_flow =
        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW).await?;
    // Old releases wrote the marker before committing. In that format compare
    // the expanded plan as well as the graph: the same graph may now select
    // different group members or weights.
    if !snapshot.committed && current_flow == snapshot.flow {
        let current_plan =
            chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_PLAN).await?;
        if current_plan == snapshot.plan {
            chaos_store::delete_meta(&state.pool, chaos_store::META_ORCHESTRATION_PENDING).await?;
            return Ok(());
        }
    }

    tracing::warn!("recovering interrupted orchestration publication");
    match crate::routes::runtime::apply_current_config_locked(state, chaos_i18n::Locale::En).await {
        Ok(_) => {
            chaos_store::delete_meta(&state.pool, chaos_store::META_ORCHESTRATION_PENDING).await?;
            tracing::info!("interrupted orchestration publication applied successfully");
        }
        Err(error) => {
            tracing::error!(code = error.code, message = %error.message, "pending publication apply failed; restoring previous snapshot");
            let failed_draft =
                chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT)
                    .await?
                    .or(current_flow)
                    .or_else(|| snapshot.draft.clone())
                    .unwrap_or_else(|| {
                        serde_json::to_string(&OrchestrationDocument::default()).unwrap()
                    });
            chaos_store::restore_orchestration_publication(&state.pool, &snapshot, &failed_draft)
                .await?;
            if let Err(restore_apply_error) =
                crate::routes::runtime::apply_current_config_locked(state, chaos_i18n::Locale::En)
                    .await
            {
                tracing::error!(
                    code = restore_apply_error.code,
                    message = %restore_apply_error.message,
                    "failed to re-apply the restored orchestration snapshot"
                );
            }
        }
    }
    Ok(())
}

fn prepare_publish_plan(
    mut document: OrchestrationDocument,
    catalog: &SourceCatalog,
) -> Result<(OrchestrationDocument, PublishedOrchestrationPlan), PrepareError> {
    let compiled = document.compile().map_err(PrepareError::Validation)?;
    let expanded = expand_document_groups(&document, catalog).map_err(PrepareError::Resource)?;
    assign_runtime_group_ids(&mut document);

    let groups: Vec<PublishedGroup> = document
        .nodes
        .iter()
        .filter(|node| node.kind == FlowNodeKind::NodeGroup)
        .map(|node| PublishedGroup {
            node_id: node.id.clone(),
            id: node
                .data
                .runtime_group_id
                .clone()
                .expect("runtime group id assigned"),
            name: node.data.name.trim().to_string(),
            policy: node.data.policy.trim().to_string(),
            members: expanded
                .get(&node.id)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|(node_id, weight)| (node_id, i64::from(weight)))
                .collect(),
        })
        .collect();

    let document_json = serde_json::to_string(&document).map_err(PrepareError::Serialization)?;
    let routing = compiled
        .conditions
        .into_iter()
        .map(|route| PublishedRoutingRule {
            expression: route.condition,
            outbound: route.outbound,
        })
        .collect();
    Ok((
        document,
        PublishedOrchestrationPlan {
            document: document_json,
            groups,
            routing,
        },
    ))
}

fn ensure_publish_health(
    plan: &PublishedOrchestrationPlan,
    results: &HashMap<String, chaos_store::LatencyResult>,
    locale: chaos_i18n::Locale,
) -> Result<(), ApiError> {
    let document: OrchestrationDocument = serde_json::from_str(&plan.document)
        .map_err(|error| ApiError::internal_logged(locale, error))?;
    let compiled = document
        .compile()
        .map_err(|_| ApiError::bad_request("orchestration_invalid", locale))?;
    let fallback_outbound = compiled.fallback.clone();
    let mut active_outbounds: HashSet<String> = compiled
        .conditions
        .into_iter()
        .map(|route| route.outbound)
        .collect();
    active_outbounds.insert(fallback_outbound);
    let active_group_nodes: HashSet<String> = document
        .nodes
        .iter()
        .filter(|node| node.kind == FlowNodeKind::NodeGroup)
        .filter(|node| {
            active_outbounds.contains(&chaos_core::config_render::dae_identifier(&node.data.name))
        })
        .map(|node| node.id.clone())
        .collect();
    for group in &plan.groups {
        if !active_group_nodes.contains(&group.node_id) {
            continue;
        }
        if group.members.is_empty() {
            continue;
        }
        let known = group
            .members
            .iter()
            .filter_map(|(node_id, _)| results.get(node_id))
            .count();
        let healthy = group
            .members
            .iter()
            .filter_map(|(node_id, _)| results.get(node_id))
            .filter(|result| result.alive != 0)
            .count();
        if known == group.members.len() && healthy == 0 {
            tracing::warn!(
                node_id = group.node_id,
                "orchestration health gate rejected publication"
            );
            return Err(ApiError::bad_request("orchestration_unhealthy", locale));
        }
    }
    Ok(())
}

fn expand_document_groups(
    document: &OrchestrationDocument,
    catalog: &SourceCatalog,
) -> Result<HashMap<String, Vec<(String, u32)>>, PublishIssue> {
    let flow_groups: HashMap<String, &FlowNode> = document
        .nodes
        .iter()
        .filter(|node| node.kind == FlowNodeKind::NodeGroup)
        .map(|node| (node.id.clone(), node))
        .collect();
    let mut references: HashMap<String, String> = flow_groups
        .keys()
        .map(|id| (id.clone(), id.clone()))
        .collect();
    for group in flow_groups.values() {
        if let Some(runtime_id) = group.data.runtime_group_id.as_deref() {
            references.insert(runtime_id.to_string(), group.id.clone());
        }
    }

    let mut cache = HashMap::new();
    let mut visiting = HashSet::new();
    for group_id in flow_groups.keys() {
        resolve_flow_group(
            group_id,
            &flow_groups,
            &references,
            catalog,
            &mut cache,
            &mut visiting,
        )?;
    }

    Ok(cache)
}

fn resolve_flow_group(
    group_id: &str,
    flow_groups: &HashMap<String, &FlowNode>,
    references: &HashMap<String, String>,
    catalog: &SourceCatalog,
    cache: &mut HashMap<String, Vec<(String, u32)>>,
    visiting: &mut HashSet<String>,
) -> Result<Vec<(String, u32)>, PublishIssue> {
    if let Some(cached) = cache.get(group_id) {
        return Ok(cached.clone());
    }
    if !visiting.insert(group_id.to_string()) {
        return Err(PublishIssue {
            code: "group_source_cycle",
            node_id: group_id.to_string(),
        });
    }
    let Some(group) = flow_groups.get(group_id) else {
        visiting.remove(group_id);
        return Err(PublishIssue {
            code: "source_missing",
            node_id: group_id.to_string(),
        });
    };

    let result = (|| {
        let members = expand_sources_recursive(
            &group.data.sources,
            group,
            flow_groups,
            references,
            catalog,
            cache,
            visiting,
        )?;
        if members.is_empty() {
            return Err(resource_issue("group_source_empty", group));
        }
        Ok(members)
    })();
    visiting.remove(group_id);
    if let Ok(members) = &result {
        cache.insert(group_id.to_string(), members.clone());
    }
    result
}

fn expand_sources_recursive(
    sources: &[GroupSource],
    owner: &FlowNode,
    flow_groups: &HashMap<String, &FlowNode>,
    references: &HashMap<String, String>,
    catalog: &SourceCatalog,
    cache: &mut HashMap<String, Vec<(String, u32)>>,
    visiting: &mut HashSet<String>,
) -> Result<Vec<(String, u32)>, PublishIssue> {
    let mut members = Vec::<(String, u32)>::new();
    let mut member_indexes = HashMap::<String, usize>::new();
    for source in sources {
        let source_members = match source {
            GroupSource::Node { id, weight } => {
                if !catalog.node_ids.contains(id) {
                    return Err(resource_issue("source_missing", owner));
                }
                vec![(id.clone(), *weight)]
            }
            GroupSource::Subscription { id, weight } => {
                if !catalog.subscription_ids.contains(id) {
                    return Err(resource_issue("source_missing", owner));
                }
                catalog
                    .nodes_by_subscription
                    .get(id)
                    .into_iter()
                    .flatten()
                    .map(|node_id| (node_id.clone(), *weight))
                    .collect()
            }
            GroupSource::Group { id, weight } => {
                let nested = if let Some(flow_group_id) = references.get(id) {
                    resolve_flow_group(
                        flow_group_id,
                        flow_groups,
                        references,
                        catalog,
                        cache,
                        visiting,
                    )?
                } else {
                    if !catalog.group_ids.contains(id) {
                        return Err(resource_issue("source_missing", owner));
                    }
                    catalog
                        .members_by_group
                        .get(id)
                        .cloned()
                        .unwrap_or_default()
                };
                nested
                    .into_iter()
                    .map(|(node_id, nested_weight)| {
                        (node_id, nested_weight.saturating_mul(*weight).clamp(1, 99))
                    })
                    .collect()
            }
        };
        for (node_id, weight) in source_members {
            if !catalog.node_ids.contains(&node_id) {
                return Err(resource_issue("source_missing", owner));
            }
            merge_member(&mut members, &mut member_indexes, node_id, weight);
        }
    }
    Ok(members)
}

fn merge_member(
    members: &mut Vec<(String, u32)>,
    indexes: &mut HashMap<String, usize>,
    node_id: String,
    weight: u32,
) {
    let weight = weight.clamp(1, 99);
    if let Some(index) = indexes.get(&node_id).copied() {
        members[index].1 = members[index].1.saturating_add(weight).min(99);
        return;
    }
    indexes.insert(node_id.clone(), members.len());
    members.push((node_id, weight));
}

fn resource_issue(code: &'static str, group: &FlowNode) -> PublishIssue {
    PublishIssue {
        code,
        node_id: group.id.clone(),
    }
}

fn assign_runtime_group_ids(document: &mut OrchestrationDocument) {
    let mut used = HashSet::new();
    for node in &mut document.nodes {
        if node.kind != FlowNodeKind::NodeGroup {
            continue;
        }
        let candidate = node
            .data
            .runtime_group_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let runtime_id = match candidate {
            Some(id) if used.insert(id.clone()) => id,
            _ => loop {
                let id = Uuid::new_v4().to_string();
                if used.insert(id.clone()) {
                    break id;
                }
            },
        };
        node.data.runtime_group_id = Some(runtime_id);
    }
}

pub(crate) fn normalize_document(mut document: OrchestrationDocument) -> OrchestrationDocument {
    document = chaos_core::orchestration::migrate_orchestration_document(document);
    let runtime_refs: HashMap<String, String> = document
        .nodes
        .iter()
        .filter(|node| node.kind == FlowNodeKind::NodeGroup)
        .filter_map(|node| {
            node.data
                .runtime_group_id
                .as_ref()
                .map(|runtime_id| (runtime_id.clone(), node.id.clone()))
        })
        .collect();
    for node in &mut document.nodes {
        if node.kind == FlowNodeKind::NodeGroup {
            for source in &mut node.data.sources {
                rewrite_group_ref(source, &runtime_refs);
            }
        }
    }
    document
}

fn rewrite_group_ref(source: &mut GroupSource, runtime_refs: &HashMap<String, String>) {
    if let GroupSource::Group { id, .. } = source {
        if let Some(flow_node_id) = runtime_refs.get(id) {
            *id = flow_node_id.clone();
        }
    }
}

fn map_prepare_error(error: PrepareError, locale: chaos_i18n::Locale) -> ApiError {
    match error {
        PrepareError::Validation(report) => {
            tracing::warn!(issues = ?report.issues, "orchestration publication rejected");
            ApiError::bad_request("orchestration_invalid", locale)
        }
        PrepareError::Resource(issue) => {
            tracing::warn!(
                code = issue.code,
                node_id = issue.node_id,
                "orchestration resources rejected"
            );
            ApiError::bad_request("orchestration_invalid", locale)
        }
        PrepareError::Serialization(error) => ApiError::internal_logged(locale, error),
    }
}

pub(crate) fn check_document_limits(
    document: &OrchestrationDocument,
    locale: chaos_i18n::Locale,
) -> Result<(), ApiError> {
    let source_count: usize = document
        .nodes
        .iter()
        .map(|node| node.data.sources.len() + node.data.hops.len())
        .sum();
    if document.version != ORCHESTRATION_VERSION
        || document.nodes.len() > MAX_FLOW_NODES
        || document.edges.len() > MAX_FLOW_EDGES
        || source_count > MAX_FLOW_SOURCES
    {
        return Err(ApiError::coded(
            StatusCode::PAYLOAD_TOO_LARGE,
            "document_too_large",
            locale,
        ));
    }
    let oversized_node = document.nodes.iter().any(|node| {
        node.id.len() > 128
            || node.data.name.len() > 256
            || node.data.policy.len() > 64
            || node.data.matchers.len() > MAX_RULE_MATCHERS
            || node
                .data
                .matchers
                .iter()
                .any(|matcher| matcher.pattern.len() > 4_096)
            || node
                .data
                .runtime_group_id
                .as_ref()
                .is_some_and(|id| id.len() > 128)
            || node
                .data
                .sources
                .iter()
                .any(|source| source.id().len() > 128)
            || node.data.hops.iter().any(|hop| hop.id().len() > 128)
    });
    let oversized_edge = document
        .edges
        .iter()
        .any(|edge| edge.id.len() > 128 || edge.source.len() > 128 || edge.target.len() > 128);
    if oversized_node || oversized_edge {
        return Err(ApiError::coded(
            StatusCode::PAYLOAD_TOO_LARGE,
            "document_too_large",
            locale,
        ));
    }
    Ok(())
}

pub(crate) async fn orchestration_references_source(
    state: &AppState,
    kind: &str,
    id: &str,
) -> Result<bool, ApiError> {
    documents_reference_source(
        state,
        &[
            chaos_store::META_ORCHESTRATION_DRAFT,
            chaos_store::META_ORCHESTRATION_FLOW,
        ],
        kind,
        id,
    )
    .await
}

pub(crate) async fn orchestration_references_any_source(
    state: &AppState,
    kind: &str,
    ids: &HashSet<String>,
) -> Result<bool, ApiError> {
    if ids.is_empty() {
        return Ok(false);
    }
    // Read and parse each document once, then test every id against it. The
    // previous shape re-read and re-parsed both documents once per id, so
    // checking N nodes cost 2N reads and 2N parses.
    let documents = load_orchestration_documents(
        state,
        &[
            chaos_store::META_ORCHESTRATION_DRAFT,
            chaos_store::META_ORCHESTRATION_FLOW,
        ],
    )
    .await?;
    Ok(documents.iter().any(|document| {
        ids.iter()
            .any(|id| document_references_source(document, kind, id))
    }))
}

/// Load and parse the orchestration documents stored under `keys`, skipping any
/// that are absent.
async fn load_orchestration_documents(
    state: &AppState,
    keys: &[&str],
) -> Result<Vec<OrchestrationDocument>, ApiError> {
    let mut documents = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(raw) = chaos_store::get_meta(&state.pool, key).await? else {
            continue;
        };
        let document: OrchestrationDocument = serde_json::from_str(&raw)
            .map_err(|error| ApiError::internal_logged(chaos_i18n::Locale::En, error))?;
        documents.push(document);
    }
    Ok(documents)
}

async fn documents_reference_source(
    state: &AppState,
    keys: &[&str],
    kind: &str,
    id: &str,
) -> Result<bool, ApiError> {
    Ok(load_orchestration_documents(state, keys)
        .await?
        .iter()
        .any(|document| document_references_source(document, kind, id)))
}

fn source_kind_label(source: &GroupSource) -> &'static str {
    match source {
        GroupSource::Node { .. } => "node",
        GroupSource::Subscription { .. } => "subscription",
        GroupSource::Group { .. } => "group",
    }
}

fn document_references_source(document: &OrchestrationDocument, kind: &str, id: &str) -> bool {
    document.nodes.iter().any(|node| match node.kind {
        FlowNodeKind::NodeGroup => node
            .data
            .sources
            .iter()
            .any(|source| source_kind_label(source) == kind && source.id() == id),
        // Chain is V3-only and stripped by migration; ignore if present in raw legacy docs.
        FlowNodeKind::Chain => false,
        _ => false,
    })
}

pub(crate) async fn mark_republish_if_published_source_changed(
    state: &AppState,
    kind: &str,
    id: &str,
) -> Result<bool, ApiError> {
    let referenced =
        documents_reference_source(state, &[chaos_store::META_ORCHESTRATION_FLOW], kind, id)
            .await?;
    if referenced {
        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_NEEDS_REPUBLISH,
            "true",
        )
        .await?;
    }
    Ok(referenced)
}

pub(crate) async fn mark_republish_if_published_node_added(
    state: &AppState,
    node_id: &str,
    subscription_id: Option<&str>,
    tag: Option<&str>,
) -> Result<bool, ApiError> {
    let Some(raw) =
        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW).await?
    else {
        return Ok(false);
    };
    let document: OrchestrationDocument = serde_json::from_str(&raw)
        .map_err(|error| ApiError::internal_logged(chaos_i18n::Locale::En, error))?;
    let groups = chaos_store::list_groups(&state.pool).await?;
    let group_filters: HashMap<String, Option<String>> = groups
        .into_iter()
        .map(|group| (group.id, group.filter_tag))
        .collect();
    let source_matches = |source: &GroupSource| match source {
        GroupSource::Node { id, .. } => id == node_id,
        GroupSource::Subscription { id, .. } => subscription_id == Some(id.as_str()),
        GroupSource::Group { id, .. } => group_filters
            .get(id)
            .and_then(|filter| filter.as_deref())
            .zip(tag)
            .is_some_and(|(filter, node_tag)| filter == node_tag),
    };
    let affected = document.nodes.iter().any(|node| match node.kind {
        FlowNodeKind::NodeGroup => node.data.sources.iter().any(source_matches),
        FlowNodeKind::Chain => false,
        _ => false,
    });
    if affected {
        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_NEEDS_REPUBLISH,
            "true",
        )
        .await?;
    }
    Ok(affected)
}

/// Whether a node is still selected by a *tag-filtered* source group that the
/// published graph references.
///
/// Tag-filtered groups have no `group_members` rows: their membership is
/// recomputed from `nodes.tag` on every read. A `PATCH /nodes/{id}` that only
/// changes `tag` therefore changes what the live group contains, while the
/// published plan keeps the old member list. Nothing else in the update path
/// notices, because the reference checks all match on ids.
pub(crate) async fn published_tag_group_membership_changed(
    state: &AppState,
    tags: &[Option<&str>],
) -> Result<bool, ApiError> {
    let candidate_tags: HashSet<&str> = tags
        .iter()
        .flatten()
        .map(|tag| tag.trim())
        .filter(|tag| !tag.is_empty())
        .collect();
    if candidate_tags.is_empty() {
        return Ok(false);
    }
    let Some(raw) =
        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW).await?
    else {
        return Ok(false);
    };
    let document: OrchestrationDocument = serde_json::from_str(&raw)
        .map_err(|error| ApiError::internal_logged(chaos_i18n::Locale::En, error))?;
    let groups = chaos_store::list_groups(&state.pool).await?;
    // `SourceCatalog` only derives members from `filter_tag` when the group has
    // no explicit membership rows; a group that lists its members explicitly
    // ignores the tag entirely, so a retag there is not a configuration change.
    let mut explicit: HashSet<String> = HashSet::new();
    for member in chaos_store::list_all_group_members(&state.pool).await? {
        explicit.insert(member.group_id);
    }
    let tag_groups: HashSet<String> = groups
        .into_iter()
        .filter(|group| !explicit.contains(&group.id))
        .filter(|group| {
            group
                .filter_tag
                .as_deref()
                .map(str::trim)
                .is_some_and(|filter| candidate_tags.contains(filter))
        })
        .map(|group| group.id)
        .collect();
    if tag_groups.is_empty() {
        return Ok(false);
    }
    Ok(document.nodes.iter().any(|node| {
        node.kind == FlowNodeKind::NodeGroup
            && node.data.sources.iter().any(|source| match source {
                GroupSource::Group { id, .. } => tag_groups.contains(id),
                _ => false,
            })
    }))
}

pub(crate) async fn active_plan_references_any_node(
    state: &AppState,
    node_ids: &HashSet<String>,
) -> Result<bool, ApiError> {
    let Some(raw) =
        chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_PLAN).await?
    else {
        return Ok(false);
    };
    let plan: PublishedOrchestrationPlan = serde_json::from_str(&raw)
        .map_err(|error| ApiError::internal_logged(chaos_i18n::Locale::En, error))?;
    Ok(plan.groups.iter().any(|group| {
        group
            .members
            .iter()
            .any(|(node_id, _)| node_ids.contains(node_id))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chaos_core::orchestration::{
        BuiltinKind, FlowEdge, FlowNodeData, FlowPosition, FlowViewport, RuleMatcher,
        RuleMatcherKind,
    };
    use chaos_i18n::Locale;

    fn group_node(id: &str, name: &str, sources: Vec<GroupSource>) -> FlowNode {
        FlowNode {
            id: id.into(),
            kind: FlowNodeKind::NodeGroup,
            position: FlowPosition { x: 400.0, y: 0.0 },
            data: FlowNodeData {
                name: name.into(),
                sources,
                ..FlowNodeData::default()
            },
        }
    }

    fn start_node() -> FlowNode {
        FlowNode {
            id: "start".into(),
            kind: FlowNodeKind::Start,
            position: FlowPosition { x: -200.0, y: 0.0 },
            data: FlowNodeData::default(),
        }
    }

    fn end_node() -> FlowNode {
        FlowNode {
            id: "end".into(),
            kind: FlowNodeKind::End,
            position: FlowPosition { x: 900.0, y: 0.0 },
            data: FlowNodeData::default(),
        }
    }

    fn rule_node(target_pattern: &str) -> FlowNode {
        FlowNode {
            id: "rule".into(),
            kind: FlowNodeKind::Rule,
            position: FlowPosition { x: 0.0, y: 0.0 },
            data: FlowNodeData {
                matchers: vec![RuleMatcher {
                    kind: RuleMatcherKind::DomainSuffix,
                    pattern: target_pattern.into(),
                    invert: false,
                }],
                priority: Some(1),
                ..FlowNodeData::default()
            },
        }
    }

    fn direct_node() -> FlowNode {
        FlowNode {
            id: "direct".into(),
            kind: FlowNodeKind::Builtin,
            position: FlowPosition { x: 700.0, y: 0.0 },
            data: FlowNodeData {
                builtin: Some(BuiltinKind::Direct),
                ..FlowNodeData::default()
            },
        }
    }

    fn chain_node(id: &str, name: &str, hops: Vec<GroupSource>) -> FlowNode {
        FlowNode {
            id: id.into(),
            kind: FlowNodeKind::Chain,
            position: FlowPosition { x: 500.0, y: 100.0 },
            data: FlowNodeData {
                name: name.into(),
                hops,
                ..FlowNodeData::default()
            },
        }
    }

    /// v3 topology anchors + start→rule + end→direct; rule→target supplied by caller edges.
    fn publishable_doc(
        mut extra_nodes: Vec<FlowNode>,
        mut rule_target_edges: Vec<FlowEdge>,
    ) -> OrchestrationDocument {
        let mut nodes = vec![
            start_node(),
            rule_node("example.com"),
            direct_node(),
            end_node(),
        ];
        nodes.append(&mut extra_nodes);
        let mut edges = vec![
            FlowEdge::new("start-rule", "start", "rule"),
            FlowEdge::new("end-direct", "end", "direct"),
        ];
        edges.append(&mut rule_target_edges);
        OrchestrationDocument {
            version: ORCHESTRATION_VERSION,
            nodes,
            edges,
            viewport: FlowViewport::default(),
        }
    }

    #[test]
    fn accepts_incomplete_drafts() {
        assert!(check_document_limits(&OrchestrationDocument::default(), Locale::En).is_ok());
    }

    #[test]
    fn rejects_oversized_documents() {
        let mut document = OrchestrationDocument::default();
        let seed = document.nodes[0].clone();
        document.nodes = (0..=MAX_FLOW_NODES)
            .map(|index| FlowNode {
                id: format!("node-{index}"),
                ..seed.clone()
            })
            .collect();
        assert!(check_document_limits(&document, Locale::En).is_err());
    }

    #[test]
    fn normalizes_v3_chain_documents_before_publish() {
        let catalog = SourceCatalog {
            node_ids: ["n1"].into_iter().map(str::to_string).collect(),
            ..SourceCatalog::default()
        };
        let document = OrchestrationDocument {
            version: 3,
            nodes: vec![
                start_node(),
                rule_node("example.com"),
                group_node(
                    "group",
                    "Proxy",
                    vec![GroupSource::Node {
                        id: "n1".into(),
                        weight: 1,
                    }],
                ),
                chain_node(
                    "chain-1",
                    "Via",
                    vec![GroupSource::Group {
                        id: "group".into(),
                        weight: 1,
                    }],
                ),
                direct_node(),
                end_node(),
            ],
            edges: vec![
                FlowEdge::new("start-rule", "start", "rule"),
                FlowEdge::new("rule-chain", "rule", "chain-1"),
                FlowEdge::new("end-direct", "end", "direct"),
            ],
            viewport: FlowViewport::default(),
        };
        let normalized = normalize_document(document);
        assert_eq!(normalized.version, ORCHESTRATION_VERSION);
        assert!(!normalized
            .nodes
            .iter()
            .any(|n| n.kind == FlowNodeKind::Chain));
        assert!(normalized
            .edges
            .iter()
            .any(|e| e.source == "rule" && e.target == "group"));
        let (document, plan) = prepare_publish_plan(normalized, &catalog).unwrap();
        assert_eq!(plan.routing[0].outbound, "Proxy");
        assert!(!document.nodes.iter().any(|n| n.kind == FlowNodeKind::Chain));
    }

    fn group_document(members: &[&str]) -> OrchestrationDocument {
        OrchestrationDocument {
            version: ORCHESTRATION_VERSION,
            nodes: vec![
                start_node(),
                rule_node("example.com"),
                group_node(
                    "group",
                    "Proxy",
                    members
                        .iter()
                        .map(|id| GroupSource::Node {
                            id: (*id).into(),
                            weight: 1,
                        })
                        .collect(),
                ),
                direct_node(),
                end_node(),
            ],
            edges: vec![
                FlowEdge::new("start-rule", "start", "rule"),
                FlowEdge::new("rule-group", "rule", "group"),
                FlowEdge::new("end-direct", "end", "direct"),
            ],
            viewport: FlowViewport::default(),
        }
    }

    fn latency_of(id: &str) -> (String, chaos_store::LatencyResult) {
        (
            id.to_string(),
            chaos_store::LatencyResult {
                node_id: id.to_string(),
                latency_ms: Some(42),
                alive: 1,
                tested_at: "2026-12-08T00:00:00Z".into(),
                message: None,
            },
        )
    }

    fn issue_codes(analysis: &PlanAnalysis) -> Vec<&str> {
        analysis
            .issues
            .iter()
            .map(|issue| issue.code)
            .collect::<Vec<_>>()
    }

    #[test]
    fn analysis_reports_members_without_health_results() {
        // One tested member and one never tested: the publication is allowed to
        // proceed, but the operator has to be told the group has no verified
        // failover rather than being shown a clean success.
        let catalog = SourceCatalog {
            node_ids: ["n1", "n2"].into_iter().map(str::to_string).collect(),
            ..SourceCatalog::default()
        };
        let document = group_document(&["n1", "n2"]);
        let latency = HashMap::from([latency_of("n1")]);

        let analysis = analyze_document(&document, &catalog, &HashMap::new(), &latency, false);

        assert!(
            issue_codes(&analysis).contains(&"group_health_unknown"),
            "{:?}",
            issue_codes(&analysis)
        );
    }

    #[test]
    fn confirming_a_degraded_group_silences_its_warning() {
        let catalog = SourceCatalog {
            node_ids: ["n1"].into_iter().map(str::to_string).collect(),
            ..SourceCatalog::default()
        };
        let document = group_document(&["n1"]);
        let latency = HashMap::from([latency_of("n1")]);

        let unconfirmed = analyze_document(&document, &catalog, &HashMap::new(), &latency, false);
        let confirmed = analyze_document(&document, &catalog, &HashMap::new(), &latency, true);

        assert!(issue_codes(&unconfirmed).contains(&"group_no_redundancy"));
        assert!(!issue_codes(&confirmed).contains(&"group_no_redundancy"));
        // The confirmation only covers the redundancy warning; a group that is
        // entirely dead or empty stays an error either way.
        assert!(!confirmed
            .issues
            .iter()
            .any(|issue| issue.severity == "error"));
    }

    /// `publishable` must predict what `publish` does. An all-dead group that
    /// no rule routes to does not block publishing (`ensure_publish_health`
    /// skips it), so it must not fail the plan either — the two endpoints used
    /// to disagree for exactly that graph.
    #[test]
    fn unused_dead_group_is_a_warning_not_a_publish_blocker() {
        let catalog = SourceCatalog {
            node_ids: ["n1", "n2"].into_iter().map(str::to_string).collect(),
            ..SourceCatalog::default()
        };
        let mut document = group_document(&["n1"]);
        document.nodes.push(group_node(
            "unused",
            "Unused",
            vec![GroupSource::Node {
                id: "n2".into(),
                weight: 1,
            }],
        ));
        // n1 is routed to and healthy; n2 belongs only to the unused group and
        // is dead.
        let mut latency = HashMap::from([latency_of("n1")]);
        latency.insert(
            "n2".into(),
            chaos_store::LatencyResult {
                node_id: "n2".into(),
                latency_ms: None,
                alive: 0,
                tested_at: "2026-12-08T00:00:00Z".into(),
                message: None,
            },
        );

        let analysis = analyze_document(&document, &catalog, &HashMap::new(), &latency, false);
        assert!(
            !analysis
                .issues
                .iter()
                .any(|issue| issue.severity == "error"),
            "{:?}",
            analysis.issues
        );
        assert!(
            analysis
                .issues
                .iter()
                .any(|issue| issue.code == "group_all_members_dead_unused"),
            "{:?}",
            analysis.issues
        );
    }

    #[test]
    fn prepares_compiled_routing_and_flattens_all_source_kinds() {
        let catalog = SourceCatalog {
            node_ids: ["n1", "n2", "n3"].into_iter().map(str::to_string).collect(),
            subscription_ids: ["sub"].into_iter().map(str::to_string).collect(),
            nodes_by_subscription: HashMap::from([("sub".into(), vec!["n2".into(), "n3".into()])]),
            group_ids: ["legacy"].into_iter().map(str::to_string).collect(),
            members_by_group: HashMap::from([("legacy".into(), vec![("n3".into(), 4)])]),
        };
        let base = group_node(
            "base",
            "Base",
            vec![
                GroupSource::Node {
                    id: "n1".into(),
                    weight: 2,
                },
                GroupSource::Subscription {
                    id: "sub".into(),
                    weight: 3,
                },
            ],
        );
        let combined = group_node(
            "combined",
            "Combined Group",
            vec![
                GroupSource::Group {
                    id: "base".into(),
                    weight: 2,
                },
                GroupSource::Group {
                    id: "legacy".into(),
                    weight: 2,
                },
            ],
        );
        let document = publishable_doc(
            vec![base, combined],
            vec![FlowEdge::new("rule-combined", "rule", "combined")],
        );

        let (document, plan) = prepare_publish_plan(document, &catalog).unwrap();
        assert_eq!(plan.routing[0].expression, "domain(suffix: example.com)");
        assert_eq!(plan.routing[0].outbound, "Combined_Group");
        let combined_group = plan
            .groups
            .iter()
            .find(|g| g.node_id == "combined")
            .expect("combined group");
        assert_eq!(
            combined_group.members,
            vec![("n1".into(), 4), ("n2".into(), 6), ("n3".into(), 14)]
        );
        assert!(document
            .nodes
            .iter()
            .filter(|node| node.kind == FlowNodeKind::NodeGroup)
            .all(|node| node
                .data
                .runtime_group_id
                .as_deref()
                .is_some_and(|id| !id.is_empty())));
        let persisted: serde_json::Value = serde_json::from_str(&plan.document).unwrap();
        assert_eq!(persisted["version"], ORCHESTRATION_VERSION);
        assert!(persisted["edges"]
            .as_array()
            .unwrap()
            .iter()
            .all(|edge| edge.get("data").is_none()));
    }

    #[test]
    fn rejects_missing_sources_during_publication() {
        let document = publishable_doc(
            vec![group_node(
                "group",
                "Proxy",
                vec![GroupSource::Node {
                    id: "missing".into(),
                    weight: 1,
                }],
            )],
            vec![FlowEdge::new("rule-group", "rule", "group")],
        );
        let error = prepare_publish_plan(document, &SourceCatalog::default()).unwrap_err();
        assert!(matches!(
            error,
            PrepareError::Resource(PublishIssue {
                code: "source_missing",
                ..
            })
        ));
    }

    #[test]
    fn normalizes_legacy_documents_to_current_version() {
        let document = OrchestrationDocument {
            version: 2,
            nodes: vec![
                rule_node("example.com"),
                group_node(
                    "group",
                    "Proxy",
                    vec![GroupSource::Node {
                        id: "n1".into(),
                        weight: 1,
                    }],
                ),
                direct_node(),
            ],
            edges: vec![FlowEdge::new("rule-group", "rule", "group")],
            viewport: FlowViewport::default(),
        };
        let normalized = normalize_document(document);
        assert_eq!(normalized.version, ORCHESTRATION_VERSION);
        assert!(normalized
            .nodes
            .iter()
            .any(|node| node.kind == FlowNodeKind::Start));
        assert!(normalized
            .nodes
            .iter()
            .any(|node| node.kind == FlowNodeKind::End));
        assert!(normalized
            .edges
            .iter()
            .any(|edge| edge.source == "start" && edge.target == "rule"));
        assert!(check_document_limits(&normalized, Locale::En).is_ok());
    }

    #[tokio::test]
    async fn detects_draft_node_references_and_marks_changed_published_sources() {
        let pool = chaos_store::connect("sqlite::memory:").await.unwrap();
        chaos_store::migrate(&pool).await.unwrap();
        let state = AppState::new(pool, "test-secret".into());

        let draft = OrchestrationDocument {
            version: ORCHESTRATION_VERSION,
            nodes: vec![
                start_node(),
                end_node(),
                group_node(
                    "draft-group",
                    "Draft",
                    vec![GroupSource::Node {
                        id: "draft-node".into(),
                        weight: 1,
                    }],
                ),
                direct_node(),
            ],
            edges: vec![FlowEdge::new("end-direct", "end", "direct")],
            viewport: FlowViewport::default(),
        };
        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_DRAFT,
            &serde_json::to_string(&draft).unwrap(),
        )
        .await
        .unwrap();
        assert!(orchestration_references_any_source(
            &state,
            "node",
            &HashSet::from(["draft-node".to_string()]),
        )
        .await
        .unwrap());

        let published = OrchestrationDocument {
            version: ORCHESTRATION_VERSION,
            nodes: vec![
                start_node(),
                end_node(),
                group_node(
                    "published-group",
                    "Published",
                    vec![GroupSource::Subscription {
                        id: "subscription-1".into(),
                        weight: 1,
                    }],
                ),
                direct_node(),
            ],
            edges: vec![FlowEdge::new("end-direct", "end", "direct")],
            viewport: FlowViewport::default(),
        };
        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_FLOW,
            &serde_json::to_string(&published).unwrap(),
        )
        .await
        .unwrap();
        assert!(mark_republish_if_published_source_changed(
            &state,
            "subscription",
            "subscription-1",
        )
        .await
        .unwrap());
        assert_eq!(
            chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_NEEDS_REPUBLISH,)
                .await
                .unwrap()
                .as_deref(),
            Some("true")
        );

        chaos_store::delete_meta(&state.pool, chaos_store::META_ORCHESTRATION_NEEDS_REPUBLISH)
            .await
            .unwrap();
        let catalog_group =
            chaos_store::insert_group(&state.pool, "Tagged", "fixed", Some("edge"), 0)
                .await
                .unwrap();
        let tagged_source = OrchestrationDocument {
            version: ORCHESTRATION_VERSION,
            nodes: vec![
                start_node(),
                end_node(),
                group_node(
                    "tagged-source",
                    "Tagged Source",
                    vec![GroupSource::Group {
                        id: catalog_group.id,
                        weight: 1,
                    }],
                ),
                direct_node(),
            ],
            edges: vec![FlowEdge::new("end-direct", "end", "direct")],
            viewport: FlowViewport::default(),
        };
        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_FLOW,
            &serde_json::to_string(&tagged_source).unwrap(),
        )
        .await
        .unwrap();
        assert!(
            mark_republish_if_published_node_added(&state, "new-node", None, Some("edge"),)
                .await
                .unwrap()
        );
    }

    fn legacy_pending_marker(snapshot: &chaos_store::OrchestrationPublicationSnapshot) -> String {
        let mut value = serde_json::to_value(snapshot).unwrap();
        value.as_object_mut().unwrap().remove("committed");
        value.to_string()
    }

    #[tokio::test]
    async fn startup_clears_pending_marker_when_publication_never_committed() {
        let pool = chaos_store::connect("sqlite::memory:").await.unwrap();
        chaos_store::migrate(&pool).await.unwrap();
        let state = AppState::new(pool, "test-secret".into());
        let snapshot = chaos_store::snapshot_orchestration_publication(&state.pool)
            .await
            .unwrap();
        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_PENDING,
            &legacy_pending_marker(&snapshot),
        )
        .await
        .unwrap();

        recover_pending_publication(&state).await.unwrap();
        assert!(
            chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_PENDING)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn startup_recovers_same_graph_publications() {
        // A transactional marker proves commit even if the expanded plan also
        // happens to be identical; legacy markers have to compare the plan.
        for (legacy_marker, changed_members) in [(false, false), (false, true), (true, true)] {
            let pool = chaos_store::connect("sqlite::memory:").await.unwrap();
            chaos_store::migrate(&pool).await.unwrap();
            let state = AppState::new(pool, "test-secret".into());
            let catalog = SourceCatalog {
                node_ids: HashSet::from(["n1".to_string()]),
                ..SourceCatalog::default()
            };
            let (_, mut plan) = prepare_publish_plan(group_document(&["n1"]), &catalog).unwrap();
            chaos_store::publish_orchestration_v2(&state.pool, &plan)
                .await
                .unwrap();
            let snapshot = chaos_store::snapshot_orchestration_publication(&state.pool)
                .await
                .unwrap();
            if changed_members {
                plan.groups[0].members.push(("n2".into(), 1));
            }
            if legacy_marker {
                chaos_store::set_meta(
                    &state.pool,
                    chaos_store::META_ORCHESTRATION_PENDING,
                    &legacy_pending_marker(&snapshot),
                )
                .await
                .unwrap();
                chaos_store::publish_orchestration_v2(&state.pool, &plan)
                    .await
                    .unwrap();
            } else {
                chaos_store::config_plane::publish_orchestration_v2_pending(
                    &state.pool,
                    &plan,
                    &snapshot,
                )
                .await
                .unwrap();
            }
            let current = chaos_store::snapshot_orchestration_publication(&state.pool)
                .await
                .unwrap();
            assert_eq!(current.flow, snapshot.flow);
            assert_eq!(current.plan != snapshot.plan, changed_members);

            // Force recovery's apply to fail without attempting to invoke dae.
            state.mark_database_replaced();
            recover_pending_publication(&state).await.unwrap();
            let restored = chaos_store::snapshot_orchestration_publication(&state.pool)
                .await
                .unwrap();
            assert_eq!(
                restored.plan, snapshot.plan,
                "legacy marker: {legacy_marker}"
            );
            assert_eq!(restored.draft.as_deref(), Some(plan.document.as_str()));
            assert!(
                chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_PENDING)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn publish_recovers_a_stale_pending_marker_instead_of_500() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let (app, state, key) =
            app_with_api_key(&["orchestration:read", "orchestration:publish"]).await;
        let document = OrchestrationDocument {
            version: ORCHESTRATION_VERSION,
            nodes: vec![start_node(), direct_node(), end_node()],
            edges: vec![FlowEdge::new("end-direct", "end", "direct")],
            viewport: FlowViewport::default(),
        };
        let plan = PublishedOrchestrationPlan {
            document: serde_json::to_string(&document).unwrap(),
            groups: vec![],
            routing: vec![],
        };
        chaos_store::publish_orchestration_v2(&state.pool, &plan)
            .await
            .unwrap();
        let snapshot = chaos_store::snapshot_orchestration_publication(&state.pool)
            .await
            .unwrap();
        // Publication interrupted after its commit: the pending marker is still
        // there, so committing again collides on config_meta's primary key.
        chaos_store::config_plane::publish_orchestration_v2_pending(&state.pool, &plan, &snapshot)
            .await
            .unwrap();

        // Fail the apply fast without touching a host data plane.
        state.mark_database_replaced();

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orchestration/publish")
                    .header("authorization", format!("Bearer {key}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&document).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "database_restart_required");
        assert!(
            chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_PENDING)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// A body that carries neither the graph nor a `document` envelope must be
    /// rejected. Accepting it would normalize an empty document into the
    /// start/end/direct skeleton and publish that, silently replacing a working
    /// proxy config with "everything goes direct".
    #[test]
    fn document_payload_rejects_bodies_without_a_graph() {
        for empty in [
            "{}",
            r#"{"version":5}"#,
            r#"{"allow_degraded_groups":true}"#,
            // The envelope form must be judged by its inner value: `{"document":{}}`
            // deserializes into an all-default document, which normalization then
            // fills with the skeleton and publishes "everything goes direct".
            r#"{"document":{}}"#,
            r#"{"document":{"version":5}}"#,
        ] {
            let payload: DocumentPayload = serde_json::from_str(empty).unwrap();
            let err = payload.into_document(Locale::En).unwrap_err();
            assert_eq!(err.code, "empty_document", "body {empty} must be rejected");
        }

        // Non-object payloads are invalid, not empty.
        for malformed in ["[]", r#"{"document":[]}"#] {
            let payload: DocumentPayload = serde_json::from_str(malformed).unwrap();
            assert_eq!(
                payload.into_document(Locale::En).unwrap_err().code,
                "invalid_document",
                "body {malformed} must be invalid"
            );
        }
    }

    /// Both envelopes must produce the same document, so a caller that guessed
    /// the wrong one cannot end up publishing something else.
    #[test]
    fn document_payload_accepts_bare_and_wrapped_shapes() {
        let doc = OrchestrationDocument {
            version: ORCHESTRATION_VERSION,
            nodes: vec![start_node(), end_node()],
            edges: vec![FlowEdge::new("end-direct", "end", "direct")],
            viewport: FlowViewport::default(),
        };
        let bare = serde_json::to_value(&doc).unwrap();
        let wrapped = serde_json::json!({ "document": bare.clone() });

        let from_bare: DocumentPayload = serde_json::from_value(bare).unwrap();
        let from_wrapped: DocumentPayload = serde_json::from_value(wrapped).unwrap();

        assert_eq!(
            from_bare.into_document(Locale::En).unwrap(),
            from_wrapped.into_document(Locale::En).unwrap()
        );
    }

    /// `plan` / `simulate` must accept the same two shapes, otherwise a client
    /// has to remember a different body per endpoint.
    #[test]
    fn plan_and_simulate_accept_both_shapes() {
        let doc = OrchestrationDocument {
            version: ORCHESTRATION_VERSION,
            nodes: vec![start_node(), end_node()],
            edges: vec![FlowEdge::new("end-direct", "end", "direct")],
            viewport: FlowViewport::default(),
        };
        let bare = serde_json::to_value(&doc).unwrap();
        let mut bare_with_flag = bare.clone();
        bare_with_flag["allow_degraded_groups"] = serde_json::json!(true);
        let wrapped =
            serde_json::json!({ "document": bare.clone(), "allow_degraded_groups": true });

        let plan_bare: PlanRequest = serde_json::from_value(bare.clone()).unwrap();
        let plan_bare_flag: PlanRequest = serde_json::from_value(bare_with_flag).unwrap();
        let plan_wrapped: PlanRequest = serde_json::from_value(wrapped.clone()).unwrap();
        assert_eq!(plan_bare.0, plan_wrapped.0["document"]);
        // The opt-in must work in the bare shape too: it used to be dropped
        // there, so the same document planned differently depending on whether
        // the caller wrapped it.
        assert!(!plan_bare.into_parts(Locale::En).unwrap().1);
        assert!(plan_bare_flag.into_parts(Locale::En).unwrap().1);
        assert!(plan_wrapped.into_parts(Locale::En).unwrap().1);

        let mut bare_probe = bare.clone();
        bare_probe["probe"] = serde_json::json!({ "domain": "example.com" });
        let sim_bare: SimulateRequest = serde_json::from_value(bare_probe).unwrap();
        let sim_wrapped: SimulateRequest = serde_json::from_value(wrapped).unwrap();
        let (bare_doc, bare_probe) = sim_bare.into_parts(Locale::En).unwrap();
        let (wrapped_doc, wrapped_probe) = sim_wrapped.into_parts(Locale::En).unwrap();
        assert_eq!(bare_doc, wrapped_doc);
        // A probe sent alongside a bare graph is the answer the caller wants.
        // Dropping it silently turned "matches netflix" into "matches nothing".
        assert_eq!(bare_probe.domain.as_deref(), Some("example.com"));
        assert_eq!(wrapped_probe, RouteProbe::default());
    }

    #[test]
    fn plan_and_simulate_reject_a_probe_that_is_not_an_object() {
        let doc = OrchestrationDocument {
            version: ORCHESTRATION_VERSION,
            nodes: vec![start_node(), end_node()],
            edges: vec![FlowEdge::new("end-direct", "end", "direct")],
            viewport: FlowViewport::default(),
        };
        let mut body = serde_json::to_value(&doc).unwrap();
        body["probe"] = serde_json::json!("netflix");
        let request: SimulateRequest = serde_json::from_value(body).unwrap();
        let err = request.into_parts(Locale::En).unwrap_err();
        assert_eq!(err.code, "invalid_probe");
    }

    /// Every `code` the plan/publish warnings can carry must exist in both
    /// catalogs: the UI renders `t('flow.planIssue.' + code)` and silently
    /// falls back to the raw key when the entry is missing.
    #[test]
    fn plan_issue_codes_are_localized() {
        for code in [
            "fallback_proxies_private_destinations",
            "group_source_empty",
            "group_all_members_dead",
            "group_all_members_dead_unused",
            "group_no_redundancy",
            "group_health_unknown",
            "source_missing",
        ] {
            let key = format!("flow.planIssue.{code}");
            for locale in [Locale::En, Locale::ZhCn] {
                assert_ne!(chaos_i18n::t(locale, &key), key, "{key} missing");
            }
        }
    }

    /// An empty array is not a graph. `{"nodes":[]}` used to pass the guard,
    /// normalize into the start/end/direct skeleton, and publish "everything
    /// goes direct" over a working config (`PUT /orchestration` blanked the
    /// draft the same way).
    #[test]
    fn document_payload_rejects_empty_graph_arrays() {
        for empty in [
            r#"{"nodes":[],"edges":[]}"#,
            r#"{"nodes":[]}"#,
            r#"{"edges":[]}"#,
            r#"{"document":{"nodes":[],"edges":[]}}"#,
            r#"{"document":{"nodes":[]}}"#,
        ] {
            let payload: DocumentPayload = serde_json::from_str(empty).unwrap();
            assert_eq!(
                payload.into_document(Locale::En).unwrap_err().code,
                "empty_document",
                "body {empty} must be rejected"
            );
        }

        // A caller that sends real nodes keeps working, and the extra option
        // keys in the same object are ignored rather than counted as a graph.
        let with_flag: DocumentPayload =
            serde_json::from_str(r#"{"nodes":[{"id":"start","type":"start","position":{"x":0,"y":0}}],"allow_degraded_groups":true}"#).unwrap();
        assert!(with_flag.into_document(Locale::En).is_ok());
    }

    /// Migrating an old document up is intentional; accepting a *newer* one is
    /// not. A v6 client's graph was normalized down to v5 and validated as v5,
    /// so unknown-to-us fields were silently judged by v5 rules.
    #[test]
    fn document_payload_rejects_a_newer_document_version() {
        let body = format!(
            r#"{{"version":{},"nodes":[{{"id":"start","type":"start","position":{{"x":0,"y":0}}}}],"edges":[]}}"#,
            ORCHESTRATION_VERSION + 1
        );
        let payload: DocumentPayload = serde_json::from_str(&body).unwrap();
        assert_eq!(
            payload.into_document(Locale::En).unwrap_err().code,
            "unsupported_version"
        );

        let older = format!(
            r#"{{"version":{},"nodes":[{{"id":"start","type":"start","position":{{"x":0,"y":0}}}}],"edges":[]}}"#,
            ORCHESTRATION_VERSION - 1
        );
        let payload: DocumentPayload = serde_json::from_str(&older).unwrap();
        assert!(payload.into_document(Locale::En).is_ok());
    }

    // --- API-key scope enforcement on the draft write ---------------------

    async fn app_with_api_key(scopes: &[&str]) -> (Router, AppState, String) {
        use chaos_store::{connect, migrate};
        use sha2::{Digest, Sha256};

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

        let secret = format!("chaos_sk_{}", "a".repeat(64));
        let hash = Sha256::digest(secret.as_bytes());
        let scopes_json = serde_json::to_string(&scopes).unwrap();
        chaos_store::create_api_key(
            &pool,
            "u1",
            "test",
            &secret[..17],
            &hex::encode(hash),
            &scopes_json,
        )
        .await
        .unwrap();

        let state = AppState::new(pool, "test-secret-key-for-jwt-hs256".to_string());
        let app = Router::new()
            .nest("/api/v1", orchestration_router())
            .with_state(state.clone());
        (app, state, secret)
    }

    async fn put_draft_with_key(
        body: serde_json::Value,
        scopes: &[&str],
    ) -> (StatusCode, serde_json::Value) {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let (app, _state, key) = app_with_api_key(scopes).await;
        let res = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/orchestration")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {key}"))
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[tokio::test]
    async fn unreadable_draft_blocks_editor_and_cannot_be_overwritten_by_save_or_publish() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let (app, state, key) =
            app_with_api_key(&["orchestration:read", "orchestration:publish"]).await;
        let published = serde_json::to_string(&group_document(&["n1"])).unwrap();
        chaos_store::set_meta(
            &state.pool,
            chaos_store::META_ORCHESTRATION_FLOW,
            &published,
        )
        .await
        .unwrap();

        for (stored, expected_code) in [
            ("not json", "orchestration_document_unreadable"),
            ("{}", "orchestration_document_unreadable"),
            (
                r#"{"version":99,"nodes":[],"edges":[]}"#,
                "unsupported_version",
            ),
        ] {
            chaos_store::set_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT, stored)
                .await
                .unwrap();
            for (method, uri) in [
                ("GET", "/api/v1/orchestration"),
                ("PUT", "/api/v1/orchestration"),
                ("POST", "/api/v1/orchestration/publish"),
            ] {
                let res = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(uri)
                            .header("authorization", format!("Bearer {key}"))
                            .header("content-type", "application/json")
                            .body(Body::from(published.clone()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = res.status();
                let bytes = res.into_body().collect().await.unwrap().to_bytes();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(status, StatusCode::CONFLICT, "{method}: {body}");
                assert_eq!(body["error"]["code"], expected_code);
            }
            assert_eq!(
                chaos_store::get_meta(&state.pool, chaos_store::META_ORCHESTRATION_DRAFT)
                    .await
                    .unwrap()
                    .as_deref(),
                Some(stored)
            );
        }
    }

    /// A stored document this build cannot parse must come back as an explicit
    /// 409, never as the default start/end/direct skeleton. Answering 200 with a
    /// blank graph makes the editor look healthy after a rollback: the operator
    /// sees no rules, `needs_republish` is false, and the next Publish replaces
    /// the live routing with "everything direct".
    #[tokio::test]
    async fn get_orchestration_refuses_an_unreadable_or_newer_document() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        for (stored, expected_code) in [
            // A node kind this build does not know: exactly what a document
            // written by a newer release looks like after a downgrade.
            (
                r#"{"version":5,"nodes":[{"id":"start","type":"start","position":{"x":0.0,"y":0.0}},{"id":"future","type":"quantum_rule","position":{"x":0.0,"y":0.0}}],"edges":[]}"#,
                "orchestration_document_unreadable",
            ),
            // Valid JSON, unreadable shape (truncated/edited row from an old DB).
            (
                r#"{"version":5,"nodes":"not-an-array"}"#,
                "orchestration_document_unreadable",
            ),
            // Parses, but declares a schema newer than this binary understands.
            (
                r#"{"version":99,"nodes":[],"edges":[]}"#,
                "unsupported_version",
            ),
        ] {
            let (app, state, key) = app_with_api_key(&["orchestration:read"]).await;
            // The *published* graph is what the runtime actually renders, so a
            // bad row here is the unrecoverable case.
            chaos_store::set_meta(&state.pool, chaos_store::META_ORCHESTRATION_FLOW, stored)
                .await
                .unwrap();

            let res = app
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/orchestration")
                        .header("authorization", format!("Bearer {key}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = res.status();
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            let body: serde_json::Value =
                serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            assert_eq!(
                status,
                StatusCode::CONFLICT,
                "stored document {stored} must not be replaced by a blank graph: {body}"
            );
            assert_eq!(body["error"]["code"], expected_code, "stored: {stored}");
        }
    }

    /// A key minted for read-only monitoring must not be able to replace the
    /// draft: `require_admin` alone passes for every API key (only admins can
    /// create one), so the scope check is the only thing that stops it.
    #[tokio::test]
    async fn draft_write_requires_the_publish_scope_for_api_keys() {
        use axum::http::StatusCode;
        let doc = serde_json::json!({
            "version": ORCHESTRATION_VERSION,
            "nodes": [
                {"id": "start", "type": "start", "position": {"x": 0.0, "y": 0.0}},
                {"id": "end", "type": "end", "position": {"x": 0.0, "y": 0.0}},
                {"id": "direct", "type": "builtin", "position": {"x": 0.0, "y": 0.0},
                 "data": {"builtin": "direct"}}
            ],
            "edges": [{"id": "end-direct", "source": "end", "target": "direct"}]
        });
        let (status, body) = put_draft_with_key(doc.clone(), &["diagnostics:read"]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "body: {body}");
        assert_eq!(body["error"]["code"], "api_key_scope_required");

        let (status, body) = put_draft_with_key(doc.clone(), &["orchestration:read"]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "body: {body}");

        let (status, body) = put_draft_with_key(doc, &["orchestration:publish"]).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
    }

    /// `{}` used to deserialize to an all-default document and then wipe the
    /// stored draft with the start/end/direct skeleton — the same failure the
    /// publish path already guards against.
    #[tokio::test]
    async fn draft_write_rejects_an_empty_document() {
        use axum::http::StatusCode;
        let (status, body) =
            put_draft_with_key(serde_json::json!({}), &["orchestration:publish"]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert_eq!(body["error"]["code"], "empty_document");

        let (status, body) = put_draft_with_key(
            serde_json::json!({"document": {}}),
            &["orchestration:publish"],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert_eq!(body["error"]["code"], "empty_document");
    }
}
