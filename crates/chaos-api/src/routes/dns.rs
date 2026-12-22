//! DNS document GET/PUT (auth required).

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::auth::{AdminUser, AuthUser};
use crate::error::ApiError;
use crate::locale::RequestLocale;
use crate::state::AppState;

#[derive(Debug, Serialize, Deserialize)]
pub struct DnsUpstreamDto {
    pub name: String,
    pub address: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DnsRuleDto {
    pub expression: String,
    pub upstream: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DnsHostDto {
    pub pattern: String,
    pub ip: String,
    #[serde(default = "default_host_ttl")]
    pub ttl: u32,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

fn default_host_ttl() -> u32 {
    chaos_core::dns_hosts::DEFAULT_DNS_HOST_TTL
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DnsDocument {
    pub upstreams: Vec<DnsUpstreamDto>,
    pub rules: Vec<DnsRuleDto>,
    pub fallback: String,
    #[serde(default)]
    pub hosts: Option<Vec<DnsHostDto>>,
}

pub fn dns_router() -> Router<AppState> {
    Router::new().route("/dns", get(get_dns).put(put_dns))
}

async fn get_dns(
    _user: AuthUser,
    State(state): State<AppState>,
) -> Result<Json<DnsDocument>, ApiError> {
    let _runtime_guard = state.runtime_lock.lock().await;
    let upstreams = chaos_store::list_dns_upstreams(&state.pool).await?;
    let rules = chaos_store::list_dns_rules(&state.pool).await?;
    let hosts = chaos_store::list_dns_hosts(&state.pool).await?;
    let fallback = chaos_store::get_meta(&state.pool, chaos_store::META_DNS_FALLBACK)
        .await?
        .unwrap_or_else(|| "alidns".into());
    Ok(Json(DnsDocument {
        upstreams: upstreams
            .into_iter()
            .map(|u| DnsUpstreamDto {
                name: u.name,
                address: u.address,
            })
            .collect(),
        rules: rules
            .into_iter()
            .map(|r| DnsRuleDto {
                expression: r.expression,
                upstream: r.upstream,
                enabled: r.enabled != 0,
            })
            .collect(),
        fallback,
        hosts: Some(
            hosts
                .into_iter()
                .map(|h| DnsHostDto {
                    pattern: h.pattern,
                    ip: h.ip,
                    ttl: h
                        .ttl
                        .clamp(1, chaos_core::dns_hosts::MAX_DNS_HOST_TTL as i64)
                        as u32,
                    enabled: h.enabled != 0,
                })
                .collect(),
        ),
    }))
}

async fn put_dns(
    _admin: AdminUser,
    State(state): State<AppState>,
    RequestLocale(locale): RequestLocale,
    Json(body): Json<DnsDocument>,
) -> Result<Json<DnsDocument>, ApiError> {
    // `apply` renders `config.dae` from a *sequence* of independent reads
    // (`list_dns_upstreams`, `list_dns_rules`, `dns.fallback`). Replacing those
    // rows while a render is in flight let it observe the new upstream list with
    // the old rule list, or a fallback that is not in the upstream block at all,
    // and the render then references an upstream name dae cannot resolve. Take
    // the same lock the render path takes so a write never straddles it.
    let _runtime_guard = state.runtime_lock.lock().await;
    if body.upstreams.is_empty() {
        return Err(ApiError::bad_request("invalid_request", locale));
    }
    let mut upstream_names = std::collections::HashMap::<String, String>::new();
    let mut ups = Vec::with_capacity(body.upstreams.len());
    for (index, upstream) in body.upstreams.iter().enumerate() {
        let raw_name = upstream.name.trim();
        let name = chaos_core::config_render::normalized_dae_identifier(raw_name)
            .ok_or_else(|| ApiError::bad_request("invalid_request", locale))?;
        let key = name.to_ascii_lowercase();
        if key == chaos_core::dns_hosts::CHAOS_HOSTS_UPSTREAM_NAME {
            return Err(ApiError::bad_request("invalid_request", locale));
        }
        if upstream_names.insert(key, name.clone()).is_some() {
            return Err(ApiError::conflict("invalid_request", locale));
        }
        let address = upstream.address.trim();
        if address.is_empty()
            || address.len() > 2048
            || address
                .chars()
                .any(|character| matches!(character, '\r' | '\n'))
        {
            return Err(ApiError::bad_request("invalid_request", locale));
        }
        ups.push((name, address.to_string(), index as i64));
    }

    let fallback = chaos_core::config_render::normalized_dae_identifier(body.fallback.trim())
        .ok_or_else(|| ApiError::bad_request("invalid_request", locale))?;
    if !upstream_names.contains_key(&fallback.to_ascii_lowercase()) {
        return Err(ApiError::bad_request("invalid_request", locale));
    }

    let mut rules = Vec::with_capacity(body.rules.len());
    for (index, rule) in body.rules.iter().enumerate() {
        let expression = rule.expression.trim();
        let upstream = chaos_core::config_render::normalized_dae_identifier(rule.upstream.trim())
            .ok_or_else(|| ApiError::bad_request("invalid_request", locale))?;
        if expression.is_empty()
            || expression.len() > 4096
            || expression
                .chars()
                .any(|character| matches!(character, '\r' | '\n'))
            || !upstream_names.contains_key(&upstream.to_ascii_lowercase())
        {
            return Err(ApiError::bad_request("invalid_request", locale));
        }
        // `dae validate` does not parse the DNS section, so an expression dae
        // cannot parse only shows up as a staged-reload failure at apply time
        // (dae keeps the previous generation running). Reject it up front.
        if !chaos_core::config_render::dns_request_expression_supported(expression) {
            return Err(ApiError::bad_request("dns_expression_unsupported", locale));
        }
        rules.push((expression.to_string(), upstream, index as i64, rule.enabled));
    }
    let validated_hosts = match body.hosts {
        Some(host_dtos) => {
            let mut parsed = Vec::with_capacity(host_dtos.len());
            for (index, host) in host_dtos.into_iter().enumerate() {
                let pattern = chaos_core::dns_hosts::normalize_host_pattern(&host.pattern)
                    .ok_or_else(|| ApiError::bad_request("invalid_request", locale))?;
                let ip: std::net::IpAddr = host
                    .ip
                    .trim()
                    .parse()
                    .map_err(|_| ApiError::bad_request("invalid_request", locale))?;
                let ttl = if host.ttl == 0 {
                    chaos_core::dns_hosts::DEFAULT_DNS_HOST_TTL
                } else {
                    host.ttl.min(chaos_core::dns_hosts::MAX_DNS_HOST_TTL)
                };
                parsed.push((
                    pattern,
                    ip.to_string(),
                    ttl as i64,
                    index as i64,
                    host.enabled,
                ));
            }
            Some(parsed)
        }
        None => None,
    };

    let (saved_ups, saved_rules) =
        chaos_store::replace_dns(&state.pool, &ups, &rules, &fallback).await?;
    let saved_hosts = match validated_hosts {
        Some(host_rows) => {
            let saved = chaos_store::replace_dns_hosts(&state.pool, &host_rows).await?;
            let compiled = crate::dns_server::records_from_rows(&saved);
            *state.dns_hosts.write().await = compiled;
            saved
        }
        None => chaos_store::list_dns_hosts(&state.pool).await?,
    };
    Ok(Json(DnsDocument {
        upstreams: saved_ups
            .into_iter()
            .map(|u| DnsUpstreamDto {
                name: u.name,
                address: u.address,
            })
            .collect(),
        rules: saved_rules
            .into_iter()
            .map(|r| DnsRuleDto {
                expression: r.expression,
                upstream: r.upstream,
                enabled: r.enabled != 0,
            })
            .collect(),
        fallback,
        hosts: Some(
            saved_hosts
                .into_iter()
                .map(|h| DnsHostDto {
                    pattern: h.pattern,
                    ip: h.ip,
                    ttl: h
                        .ttl
                        .clamp(1, chaos_core::dns_hosts::MAX_DNS_HOST_TTL as i64)
                        as u32,
                    enabled: h.enabled != 0,
                })
                .collect(),
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use chaos_store::{connect, migrate};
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
            .nest("/api/v1", dns_router())
            .with_state(state.clone());
        (app, state)
    }

    /// `PUT /dns` rewrites the upstream/rule/fallback set that `apply` reads in
    /// three separate queries. Without the runtime lock a save can commit
    /// between them and the resulting `config.dae` references an upstream that
    /// no longer exists in the rendered `upstream {}` block.
    #[tokio::test]
    async fn put_dns_waits_for_the_runtime_lock() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        let guard = state.runtime_lock.clone().lock_owned().await;

        let request = Request::builder()
            .method("PUT")
            .uri("/api/v1/dns")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"upstreams":[{"name":"alidns","address":"https://dns.alidns.com/dns-query"}],"rules":[],"fallback":"alidns"}"#,
            ))
            .unwrap();
        let pending = tokio::spawn(app.oneshot(request));
        let too_early = tokio::time::timeout(std::time::Duration::from_millis(300), pending).await;
        assert!(
            too_early.is_err(),
            "PUT /dns completed while the runtime lock was held"
        );
        drop(guard);
    }

    /// A save is refused when it would leave a rule pointing at an upstream that
    /// is not in the same document; the renderer would otherwise emit a
    /// dangling `-> name`.
    #[tokio::test]
    async fn put_dns_rejects_a_rule_for_an_unknown_upstream() {
        let (app, state) = test_app().await;
        let token = issue_token("u1", "admin", &state.jwt_secret).unwrap();
        let res = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/dns")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"upstreams":[{"name":"alidns","address":"https://dns.alidns.com/dns-query"}],"rules":[{"expression":"suffix: example.com","upstream":"gone"}],"fallback":"alidns"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }
}
