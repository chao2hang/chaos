//! dae config rendering from nodes + groups + routing + DNS.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

pub const MAX_DAE_IDENTIFIER_LENGTH: usize = 128;

/// Log levels dae accepts in its `global { log_level }` setting.
const DAE_LOG_LEVELS: [&str; 6] = ["trace", "debug", "info", "warn", "error", "fatal"];

/// Log level written into dae's `global { log_level }` section.
///
/// `info` is the default because the console's connection view is derived from
/// dae's per-connection `INFO` lines. On a busy data plane those lines are
/// almost the entire log — tens of megabytes a day — so an operator who does
/// not need that view can set `CHAOS_DAE_LOG_LEVEL=warn` to silence them. The
/// log is rotated regardless (see `CHAOS_DAE_LOG_MAX_BYTES`), so a lower level
/// is about signal-to-noise rather than disk safety.
///
/// Unrecognised values fall back to `info` rather than being written through:
/// dae refuses to start on an invalid level, and a typo in an environment file
/// should not take the data plane down.
pub fn dae_log_level() -> &'static str {
    let Ok(raw) = std::env::var("CHAOS_DAE_LOG_LEVEL") else {
        return "info";
    };
    let normalized = raw.trim().to_ascii_lowercase();
    match DAE_LOG_LEVELS
        .into_iter()
        .find(|level| *level == normalized)
    {
        Some(level) => level,
        None => {
            tracing::warn!(
                value = %raw,
                "ignoring invalid CHAOS_DAE_LOG_LEVEL (expected one of trace, debug, info, warn, error, fatal); using info"
            );
            "info"
        }
    }
}

/// Host network binding for dae `global {}` (WAN / LAN / kernel params).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkConfig {
    /// WAN interfaces to bind (proxy localhost). Use `"auto"` to detect.
    pub wan_interfaces: Vec<String>,
    /// LAN interfaces to bind (proxy LAN traffic). Empty = omit `lan_interface`.
    pub lan_interfaces: Vec<String>,
    /// Whether dae should auto-configure kernel parameters (ip_forward, etc.).
    pub auto_config_kernel_parameter: bool,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            wan_interfaces: vec!["auto".into()],
            lan_interfaces: vec![],
            auto_config_kernel_parameter: true,
        }
    }
}

/// Normalize a single interface token. Returns `None` if empty or illegal.
/// The special value `auto` is lowercased; other names keep case.
pub fn normalize_interface_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 64 {
        return None;
    }
    if name.eq_ignore_ascii_case("auto") {
        return Some("auto".into());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
    {
        return None;
    }
    Some(name.to_string())
}

/// Trim, drop invalid/empty, lowercase `auto`, and dedupe preserving order.
pub fn normalize_interface_list(raw: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let Some(name) = normalize_interface_name(item) else {
            continue;
        };
        if !out.iter().any(|existing| existing == &name) {
            out.push(name);
        }
    }
    out
}

/// Node fields needed to render a dae `node { ... }` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeForConfig {
    pub id: String,
    pub name: String,
    pub link: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupMemberForConfig {
    /// Original node id from store; mapped to rendered dae key at render time.
    pub node_id: String,
    pub weight: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupForConfig {
    pub name: String,
    pub policy: String,
    /// When set, emits `filter: subtag(tag)` style filter (legacy).
    pub filter_tag: Option<String>,
    /// Explicit members: when non-empty, emit `filter: name(node.a, node.b)` and
    /// `policy: fixed(node.a, node.b)` (names match the `node.<key>:` dialer tags).
    pub members: Vec<GroupMemberForConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingRuleForConfig {
    pub expression: String,
    pub outbound: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsUpstreamForConfig {
    pub name: String,
    pub address: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsRuleForConfig {
    pub expression: String,
    pub upstream: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsHostForConfig {
    pub pattern: String,
    pub ip: String,
    pub ttl: u32,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPlane {
    pub groups: Vec<GroupForConfig>,
    pub routing_rules: Vec<RoutingRuleForConfig>,
    pub routing_fallback: String,
    pub dns_upstreams: Vec<DnsUpstreamForConfig>,
    pub dns_rules: Vec<DnsRuleForConfig>,
    pub dns_fallback: String,
    pub dns_hosts: Vec<DnsHostForConfig>,
    /// Listen address (`host:port`) of the embedded local DNS hosts responder.
    pub dns_hosts_addr: Option<String>,
}

impl Default for ConfigPlane {
    fn default() -> Self {
        Self {
            groups: vec![GroupForConfig {
                name: "proxy".into(),
                policy: "min_moving_avg".into(),
                filter_tag: None,
                members: vec![],
            }],
            routing_rules: vec![RoutingRuleForConfig {
                expression: "pname(NetworkManager, systemd-resolved, systemd-timesyncd, dnsmasq)"
                    .into(),
                outbound: "must_direct".into(),
                enabled: true,
            }],
            routing_fallback: "proxy".into(),
            dns_upstreams: vec![
                DnsUpstreamForConfig {
                    name: "alidns".into(),
                    address: "udp://223.5.5.5:53".into(),
                },
                DnsUpstreamForConfig {
                    name: "googledns".into(),
                    address: "tcp+udp://8.8.8.8:53".into(),
                },
            ],
            dns_rules: vec![DnsRuleForConfig {
                expression: "qname(geosite:cn)".into(),
                upstream: "alidns".into(),
                enabled: true,
            }],
            dns_fallback: "googledns".into(),
            dns_hosts: vec![],
            dns_hosts_addr: None,
        }
    }
}

/// Render a full dae config from nodes + config plane (default network binding).
pub fn render_dae_config(nodes: &[NodeForConfig], plane: &ConfigPlane) -> String {
    render_dae_config_with_network(nodes, plane, &NetworkConfig::default())
}

/// Render a full dae config with host network binding (WAN / LAN / kernel).
pub fn render_dae_config_with_network(
    nodes: &[NodeForConfig],
    plane: &ConfigPlane,
    network: &NetworkConfig,
) -> String {
    let mut out = String::with_capacity(1024 + nodes.len() * 64);
    let mut used_keys: HashSet<String> = HashSet::new();

    let wan_list = normalize_interface_list(&network.wan_interfaces);
    let wan = if wan_list.is_empty() {
        "auto".to_string()
    } else {
        wan_list.join(",")
    };
    let lan_list = normalize_interface_list(&network.lan_interfaces);
    // `auto` is WAN-only; strip it from LAN at render time as a safety net.
    let lan_list: Vec<String> = lan_list.into_iter().filter(|name| name != "auto").collect();

    // Global section
    out.push_str("global {\n");
    out.push_str("  log_level: ");
    out.push_str(dae_log_level());
    out.push('\n');
    out.push_str("  tproxy_port: 12345\n");
    out.push_str("  so_mark_from_dae: 256\n");
    out.push_str("  allow_insecure: false\n");
    out.push_str("  wan_interface: ");
    out.push_str(&wan);
    out.push('\n');
    out.push_str("  auto_config_kernel_parameter: ");
    out.push_str(if network.auto_config_kernel_parameter {
        "true"
    } else {
        "false"
    });
    out.push('\n');
    if !lan_list.is_empty() {
        out.push_str("  lan_interface: ");
        out.push_str(&lan_list.join(","));
        out.push('\n');
    }
    out.push_str("}\n\n");

    // DNS section
    let active_host_exprs: Vec<String> = plane
        .dns_hosts
        .iter()
        .filter(|h| h.enabled && !h.pattern.trim().is_empty())
        .filter_map(|h| crate::dns_hosts::pattern_to_dae_expression(&h.pattern))
        .collect();
    let hosts_upstream = crate::dns_hosts::CHAOS_HOSTS_UPSTREAM_NAME;
    let has_hosts_upstream = plane
        .dns_upstreams
        .iter()
        .filter_map(|u| normalized_dae_identifier(&u.name))
        .any(|name| name.eq_ignore_ascii_case(hosts_upstream));

    out.push_str("dns {\n  upstream {\n");

    for u in &plane.dns_upstreams {
        let Some(name) = normalized_dae_identifier(&u.name) else {
            continue;
        };
        out.push_str("    ");
        out.push_str(&name);
        out.push_str(": '");
        out.push_str(&escape_single_quotes(&u.address));
        out.push_str("'\n");
    }
    if !active_host_exprs.is_empty() && !has_hosts_upstream {
        let addr = plane
            .dns_hosts_addr
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(crate::dns_hosts::DEFAULT_DNS_HOSTS_ADDR);
        out.push_str("    ");
        out.push_str(hosts_upstream);
        out.push_str(": 'udp://");
        out.push_str(&escape_single_quotes(addr));
        out.push_str("'\n");
    }

    out.push_str(
        "  }\n\
         \x20\x20routing {\n\
         \x20\x20\x20\x20request {\n",
    );
    let mut emitted_host_exprs = std::collections::HashSet::new();
    for expr in &active_host_exprs {
        if !emitted_host_exprs.insert(expr.as_str()) {
            continue;
        }
        out.push_str("      ");
        out.push_str(expr);
        out.push_str(" -> ");
        out.push_str(hosts_upstream);
        out.push('\n');
    }
    for r in plane.dns_rules.iter().filter(|r| r.enabled) {
        if r.expression.trim().is_empty() {
            continue;
        }
        out.push_str("      ");
        out.push_str(r.expression.trim());
        out.push_str(" -> ");
        out.push_str(
            normalized_dae_identifier(&r.upstream)
                .as_deref()
                .unwrap_or("__chaos_invalid_dns__"),
        );
        out.push('\n');
    }
    out.push_str("      fallback: ");
    out.push_str(
        normalized_dae_identifier(&plane.dns_fallback)
            .as_deref()
            .unwrap_or("__chaos_invalid_dns__"),
    );
    out.push_str(
        "\n\
         \x20\x20\x20\x20}\n\
         \x20\x20}\n\
         }\n\
         \n\
         subscription {\n\
         }\n\
         \n\
         node {\n",
    );

    for n in nodes {
        let key = unique_node_key(&n.name, &n.id, &mut used_keys);
        let link = escape_single_quotes(&n.link);
        out.push_str("  node.");
        out.push_str(&key);
        out.push_str(": '");
        out.push_str(&link);
        out.push_str("'\n");
    }

    // Map node id -> rendered dialer name used by group filters.
    // Node lines are emitted as `node.<key>: 'link'`. dae stores that as
    // KeyableString `node.<key>:link`, so Property.Name becomes `node.<key>`.
    // `filter: name(...)` must match that full name, not the bare `<key>`.
    let mut id_to_filter_name: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    {
        let mut used_keys2: HashSet<String> = HashSet::new();
        for n in nodes {
            let key = unique_node_key(&n.name, &n.id, &mut used_keys2);
            id_to_filter_name.insert(n.id.clone(), format!("node.{key}"));
        }
    }

    // Collect node server endpoints so their own connections bypass the proxy.
    // Without this, dae tproxy hijacks the proxy's own outbound connection,
    // creating a routing loop where every connection (including the proxy
    // tunnel itself) is sent back through the proxy and times out.
    let node_bypass_rules = build_node_bypass_rules(nodes);

    out.push_str("}\n\ngroup {\n");
    for g in &plane.groups {
        let Some(gname) = normalized_dae_identifier(&g.name) else {
            continue;
        };
        out.push_str("  ");
        out.push_str(&gname);
        out.push_str(" {\n");

        // Prefer explicit members; fall back to subtag filter.
        let member_names: Vec<(String, u32)> = g
            .members
            .iter()
            .filter_map(|m| {
                id_to_filter_name
                    .get(&m.node_id)
                    .cloned()
                    .map(|name| (name, m.weight.max(1)))
            })
            .collect();

        if !member_names.is_empty() {
            out.push_str("    filter: name(");
            for (i, (name, _)) in member_names.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(name);
            }
            out.push_str(")\n");
            let policy = g.policy.trim();
            // Weighted fixed/random: repeat dialer names by weight → fixed(a, a, b).
            if policy == "fixed" || policy == "random" {
                out.push_str("    policy: ");
                out.push_str(policy);
                out.push('(');
                let mut first = true;
                for (name, w) in &member_names {
                    for _ in 0..*w {
                        if !first {
                            out.push_str(", ");
                        }
                        first = false;
                        out.push_str(name);
                    }
                }
                out.push_str(")\n");
            } else {
                out.push_str("    policy: ");
                out.push_str(policy);
                out.push('\n');
            }
        } else {
            if !g.members.is_empty() {
                // Explicit groups must fail closed. Missing member ids must never
                // degrade into an unfiltered group that can select every node.
                out.push_str("    filter: name(__chaos_missing_member__)\n");
            }
            if let Some(tag) = g
                .filter_tag
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                out.push_str("    filter: subtag(");
                out.push_str(&sanitize_ident(tag));
                out.push_str(")\n");
            }
            out.push_str("    policy: ");
            out.push_str(g.policy.trim());
            out.push('\n');
        }
        out.push_str("  }\n");
    }
    out.push_str("}\n\nrouting {\n");
    for rule in &node_bypass_rules {
        out.push_str("  ");
        out.push_str(rule);
        out.push_str(" -> must_direct\n");
    }
    for r in plane.routing_rules.iter().filter(|r| r.enabled) {
        if r.expression.trim().is_empty() {
            continue;
        }
        out.push_str("  ");
        out.push_str(r.expression.trim());
        out.push_str(" -> ");
        out.push_str(
            normalized_dae_identifier(&r.outbound)
                .as_deref()
                .unwrap_or("direct"),
        );
        out.push('\n');
    }
    out.push_str("  fallback: ");
    out.push_str(
        normalized_dae_identifier(&plane.routing_fallback)
            .as_deref()
            .unwrap_or("direct"),
    );
    out.push_str("\n}\n");

    out
}

/// Backward-compatible helper: nodes only + default plane.
pub fn render_minimal_dae_config(nodes: &[NodeForConfig]) -> String {
    render_dae_config(nodes, &ConfigPlane::default())
}

fn unique_node_key(name: &str, id: &str, used: &mut HashSet<String>) -> String {
    let base = sanitize_node_name(name, id);
    if used.insert(base.clone()) {
        return base;
    }
    let suffix = short_id_suffix(id);
    let mut candidate = format!("{base}_{suffix}");
    let mut n = 2u32;
    while !used.insert(candidate.clone()) {
        candidate = format!("{base}_{suffix}_{n}");
        n += 1;
    }
    candidate
}

fn short_id_suffix(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    if cleaned.is_empty() {
        "x".into()
    } else {
        cleaned
    }
}

/// Keep only `[A-Za-z0-9_]`; empty results fall back to sanitized `id` or `node`.
fn sanitize_node_name(name: &str, id: &str) -> String {
    let from_name = sanitize_ident(name);
    if !from_name.is_empty() {
        return from_name;
    }
    let from_id = sanitize_ident(id);
    if !from_id.is_empty() {
        return from_id;
    }
    "node".to_string()
}

/// Render a dae identifier consistently for group definitions and routing targets.
///
/// The renderer keeps ASCII letters and digits and folds every other character
/// into a single underscore. Callers that need a stable outbound name should use
/// this helper rather than reproducing the transformation.
pub fn dae_identifier(s: &str) -> String {
    sanitize_ident(s)
}

/// Return the stable dae identifier for a user-provided name when it is safe
/// to use as a config key. The caller may still preserve the original label for
/// display, but runtime references should use this normalized value.
pub fn normalized_dae_identifier(s: &str) -> Option<String> {
    let identifier = dae_identifier(s);
    if identifier.is_empty() || identifier.len() > MAX_DAE_IDENTIFIER_LENGTH {
        None
    } else {
        Some(identifier)
    }
}

pub fn is_reserved_dae_identifier(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "direct" | "must_direct" | "block"
    )
}

/// Matcher functions dae accepts inside `dns { routing { request { .. } } }`.
///
/// dae renamed the DNS request matcher: older builds spelled it `domain(...)`,
/// current builds only know `qname(...)` and answer anything else with
/// `unknown function`. That failure is invisible to `dae validate` — which does
/// not parse this section — and to the reload exit status, so a graph that uses
/// the old spelling is reported as published while dae keeps the previous
/// generation running, i.e. the DNS rules silently never take effect.
pub const DNS_REQUEST_FUNCTIONS: [&str; 3] = ["qname", "qtype", "qclass"];

/// Leading function name of a DNS request expression (`qname(x)` -> `qname`).
///
/// Returns `None` when the expression has no `function(...)` shape at all.
pub fn dns_request_function(expression: &str) -> Option<&str> {
    let trimmed = expression.trim();
    let open = trimmed.find('(')?;
    let name = trimmed[..open].trim().trim_start_matches('!').trim();
    if name.is_empty() {
        return None;
    }
    Some(name)
}

/// Whether dae's DNS request parser accepts this expression.
pub fn dns_request_expression_supported(expression: &str) -> bool {
    match dns_request_function(expression) {
        Some(name) => DNS_REQUEST_FUNCTIONS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(name)),
        None => false,
    }
}

fn sanitize_ident(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_us = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_us = false;
        } else if !last_us {
            out.push('_');
            last_us = true;
        }
    }
    while out.starts_with('_') {
        out.remove(0);
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        out.insert_str(0, "id_");
    }
    out
}

/// Make `s` safe inside a dae single-quoted string literal.
///
/// dae's lexer treats `\'` as an escaped quote and a trailing `\\` as a line
/// continuation, so a share link that ends in a backslash would either swallow
/// the following lines (dropping the group/routing sections from a config that
/// still validates) or fail to parse. Percent-encoding both characters keeps
/// the value URL-correct and the grammar intact; `%27`/`%5C` are what the link
/// would have carried if it were a well-formed URL.
fn escape_single_quotes(s: &str) -> String {
    s.replace('\\', "%5C")
        .replace(['\r', '\n'], " ")
        .replace('\'', "%27")
}

/// Split an endpoint string into a host and an optional port spec.
///
/// Endpoints come from [`crate::link::detect_address`] and may be:
///   - IPv4 + port:      `1.2.3.4:443`
///   - bracketed IPv6:   `[2001:db8::1]:443` (port optional)
///   - bare IPv6:        `2001:db8::1` (no port; the whole string parses as an address)
///   - bare IPv6 + port: `2001:db8::0:1:443` (unusual; the last colon splits the port)
///   - hostname:         `example.com` / `example.com:443`
///
/// The port may also be a hop range / union (`30000-30049` or
/// `30000-30049,31000-31049`) as used by hysteria2 port-hopping links; those
/// are returned verbatim so the routing renderer can emit `dport(<range>)`.
fn split_host_port(addr: &str) -> Option<(String, Option<String>)> {
    let addr = addr.trim();
    if let Some(rest) = addr.strip_prefix('[') {
        // Bracketed IPv6 (possibly with `:port`).
        let (host, tail) = rest.split_once(']')?;
        let host = host.trim();
        if host.is_empty() {
            return None;
        }
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':')?.to_string())
        };
        return Some((host.to_string(), port));
    }
    // A bare IPv6 literal parses as an address and carries no port.
    if addr.parse::<std::net::IpAddr>().is_ok() {
        return Some((addr.to_string(), None));
    }
    // IPv4 / hostname with a trailing port (or port range).
    match addr.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => Some((host.to_string(), Some(port.to_string()))),
        _ => Some((addr.to_string(), None)),
    }
}

/// Hostname shape dae's `domain()` matcher accepts without quoting.
///
/// The grammar only knows `domain(<literal>)`; a host containing any other
/// character (an IDN label, a stray `)`, a comma, whitespace) is a parse error
/// for the whole config, so a single bad share link would block every publish.
/// Labels are capped at 63 bytes and the name at 253, matching DNS.
fn is_dae_domain_literal(host: &str) -> bool {
    let name = host.strip_suffix('.').unwrap_or(host);
    if name.is_empty() || name.len() > 253 {
        return false;
    }
    name.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// Hostname to write into `domain(...)`, or `None` when no legal rendering exists.
///
/// Plain ASCII names are used as-is; an IDN (`\u{4f8b}\u{5b50}.\u{4e2d}\u{56fd}`) is converted to
/// its A-label form (`xn--fsqu00a.xn--fiqs8s`), which dae accepts and which is
/// what the dialect actually resolves at handshake time. Anything that survives
/// neither check is junk from a malformed share link.
fn dae_domain_literal(host: &str) -> Option<String> {
    if is_dae_domain_literal(host) {
        return Some(host.to_string());
    }
    let ascii = idna::domain_to_ascii(host).ok()?;
    if is_dae_domain_literal(&ascii) {
        Some(ascii)
    } else {
        None
    }
}

fn normalize_bypass_ports(spec: &str, port_hopping: bool) -> Option<String> {
    let port = |part: &str| -> Option<u16> {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse::<u16>().ok().filter(|&port| port != 0)
    };
    if !port_hopping {
        return Some(port(spec)?.to_string());
    }
    let mut ports = Vec::new();
    for part in spec.split(',') {
        if let Some((a, b)) = part.split_once('-') {
            let (a, b) = (port(a)?, port(b)?);
            ports.push(format!("{}-{}", a.min(b), a.max(b)));
        } else {
            ports.push(port(part)?.to_string());
        }
    }
    Some(ports.join(","))
}

/// Routing expression that keeps one node's own server endpoint out of the
/// proxy, or `None` when the link has no endpoint the dae grammar can express.
///
/// In tproxy mode every outbound connection is intercepted, so without this
/// rule the connection to the proxy server itself is routed back into the
/// proxy and forms a loop that times out every request through that node.
///
/// IPv6 addresses must be quoted (`dip("2001:db8::1")`): `:` is not a legal
/// character in a bare literal in dae's config grammar, so an unquoted IPv6
/// fails to parse with `no viable alternative at input 'dip(2605:'`.
pub fn node_bypass_rule(link: &str) -> Option<String> {
    let addr = crate::link::detect_address(link)?;
    let (host, port) = split_host_port(&addr)?;
    // A zone id (`fe80::1%eth0`) is not part of the address dae matches on.
    let address = host.split('%').next().unwrap_or(&host);
    let target = match address.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(_)) => format!("dip({address})"),
        Ok(std::net::IpAddr::V6(_)) => format!("dip(\"{address}\")"),
        // Hostnames are pasted into the config grammar verbatim: only emit one
        // that parses as a plain DNS name (IDNs get their A-label form). Share
        // links carry base64 blobs and other junk; a rejected rule takes the
        // whole config (and every publish) down with it.
        Err(_) => {
            let name = dae_domain_literal(&host)?;
            format!("domain({name})")
        }
    };
    Some(match port {
        Some(port) => {
            let port_hopping = crate::link::detect_protocol(link).as_deref() == Some("hysteria2");
            let port = normalize_bypass_ports(&port, port_hopping)?;
            format!("{target} && dport({port})")
        }
        None => target,
    })
}

fn build_node_bypass_rules(nodes: &[NodeForConfig]) -> Vec<String> {
    let mut rules: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for node in nodes {
        let Some(expr) = node_bypass_rule(&node.link) else {
            if crate::link::detect_address(&node.link).is_some() {
                tracing::warn!(
                    node = %node.name,
                    "skipping node bypass rule: the share link has no endpoint dae can match"
                );
            }
            continue;
        };
        if seen.insert(expr.clone()) {
            rules.push(expr);
        }
    }

    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `dae_log_level` reads process-global environment, so tests that touch it
    /// must not interleave with each other.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn dae_log_level_defaults_to_info_and_ignores_invalid_values() {
        let _guard = ENV_LOCK.lock().unwrap();

        // SAFETY: serialized by ENV_LOCK while process-global env is mutated.
        unsafe { std::env::remove_var("CHAOS_DAE_LOG_LEVEL") };
        assert_eq!(dae_log_level(), "info");
        assert!(render_minimal_dae_config(&[]).contains("log_level: info"));

        unsafe { std::env::set_var("CHAOS_DAE_LOG_LEVEL", "  WARN ") };
        assert_eq!(dae_log_level(), "warn");
        assert!(render_minimal_dae_config(&[]).contains("log_level: warn"));

        // An unknown level must not reach the config: dae refuses to start on one.
        unsafe { std::env::set_var("CHAOS_DAE_LOG_LEVEL", "verbose") };
        assert_eq!(dae_log_level(), "info");

        unsafe { std::env::remove_var("CHAOS_DAE_LOG_LEVEL") };
    }

    #[test]
    fn renders_node_link_as_node_line() {
        let s = render_minimal_dae_config(&[NodeForConfig {
            id: "a".into(),
            name: "n1".into(),
            link: "trojan://x@1.1.1.1:443".into(),
        }]);
        assert!(s.contains("node.n1"));
        assert!(s.contains("trojan://"));
        assert!(s.contains("routing {"));
        assert!(s.contains("dns {"));
        assert!(!s.contains("substring:"));
        assert!(!s.contains("filter:"));
    }

    #[test]
    fn sanitizes_node_name_for_keys() {
        let s = render_minimal_dae_config(&[NodeForConfig {
            id: "id1".into(),
            name: "HK-01 / vip!".into(),
            link: "ss://payload".into(),
        }]);
        assert!(s.contains("node.HK_01_vip"));
        assert!(!s.contains("HK-01"));
        assert!(!s.contains("vip!"));
    }

    #[test]
    fn emits_must_direct_rules_for_node_servers() {
        let s = render_minimal_dae_config(&[
            NodeForConfig {
                id: "a".into(),
                name: "hy2".into(),
                link: "hy2://pass@hysteria.example.cn:8443/?sni=hysteria.example.cn#node".into(),
            },
            NodeForConfig {
                id: "b".into(),
                name: "ipnode".into(),
                link: "trojan://x@1.2.3.4:443".into(),
            },
        ]);
        assert!(s.contains("domain(hysteria.example.cn) && dport(8443) -> must_direct"));
        assert!(s.contains("dip(1.2.3.4) && dport(443) -> must_direct"));
        // Bypass rules must come before the routing fallback to take precedence.
        let routing = s.rfind("routing {").unwrap();
        let bypass = s[routing..].find("must_direct").unwrap();
        let fallback = s[routing..].find("fallback:").unwrap();
        assert!(bypass < fallback);
    }

    #[test]
    fn quotes_ipv6_endpoints_in_bypass_rules() {
        // dae's grammar rejects a bare IPv6 literal inside dip(); the address
        // must be quoted or config validation fails at publish time.
        let s = render_minimal_dae_config(&[
            NodeForConfig {
                id: "v6a".into(),
                name: "v6-bracketed".into(),
                link: "vless://u@[2605:9880:200:0401:0135:7700:ef0a:0e05]:54835?type=ws#t".into(),
            },
            NodeForConfig {
                id: "v6b".into(),
                name: "v6-bare".into(),
                link: "trojan://u@2001:db8::1".into(),
            },
            NodeForConfig {
                id: "v4".into(),
                name: "v4-node".into(),
                link: "trojan://x@1.2.3.4:443".into(),
            },
        ]);
        assert!(s.contains(
            "dip(\"2605:9880:200:0401:0135:7700:ef0a:0e05\") && dport(54835) -> must_direct"
        ));
        assert!(s.contains("dip(\"2001:db8::1\") -> must_direct"));
        assert!(s.contains("dip(1.2.3.4) && dport(443) -> must_direct"));
        // The broken unquoted form must never be emitted.
        assert!(!s.contains("dip(2605:"));
        assert!(!s.contains("dip(2001:db8"));
    }

    #[test]
    fn split_host_port_handles_ipv6_shapes() {
        assert_eq!(
            split_host_port("[2605:9880:200:401:135:7700:ef0a:0]:443"),
            Some((
                "2605:9880:200:401:135:7700:ef0a:0".into(),
                Some("443".into())
            ))
        );
        assert_eq!(
            split_host_port("2001:db8::1"),
            Some(("2001:db8::1".into(), None))
        );
        assert_eq!(
            split_host_port("2605:9880:200:401:135:7700:ef0a:0:443"),
            Some((
                "2605:9880:200:401:135:7700:ef0a:0".into(),
                Some("443".into())
            ))
        );
        assert_eq!(
            split_host_port("1.2.3.4:443"),
            Some(("1.2.3.4".into(), Some("443".into())))
        );
        assert_eq!(
            split_host_port("example.com:8443"),
            Some(("example.com".into(), Some("8443".into())))
        );
        assert_eq!(
            split_host_port("onlybase64"),
            Some(("onlybase64".into(), None))
        );
        assert_eq!(split_host_port("[]:443"), None);
    }

    #[test]
    fn split_host_port_handles_port_ranges() {
        // Hysteria2 port-hopping links put a range (or union) in the authority.
        assert_eq!(
            split_host_port("example.com:30000-30049"),
            Some(("example.com".into(), Some("30000-30049".into())))
        );
        assert_eq!(
            split_host_port("1.2.3.4:30000-30049,31000-31049"),
            Some(("1.2.3.4".into(), Some("30000-30049,31000-31049".into())))
        );
        assert_eq!(
            split_host_port("[2001:db8::1]:30000-30049"),
            Some(("2001:db8::1".into(), Some("30000-30049".into())))
        );
        assert_eq!(
            split_host_port("example.com:1-2-3"),
            Some(("example.com".into(), Some("1-2-3".into())))
        );
    }

    #[test]
    fn bypass_rules_scope_hysteria2_hop_ranges_with_dport() {
        // The range must land in dport(), never inside domain() — the old
        // `domain(host:30000-30049)` shape can never match and left hop-range
        // nodes without a bypass (tproxy loop → endless timeouts).
        let s = render_minimal_dae_config(&[
            NodeForConfig {
                id: "r1".into(),
                name: "hy2range".into(),
                link: "hysteria2://pass@example.com:30000-30049/?insecure=1#node".into(),
            },
            NodeForConfig {
                id: "r2".into(),
                name: "hy2union".into(),
                link: "hysteria2://pass@1.2.3.4:30000-30049,31000-31049/?insecure=1#node".into(),
            },
            NodeForConfig {
                id: "r3".into(),
                name: "hy2v6".into(),
                link: "hysteria2://pass@[2001:db8::1]:30000-30049/?insecure=1#node".into(),
            },
        ]);
        assert!(s.contains("domain(example.com) && dport(30000-30049) -> must_direct"));
        assert!(s.contains("dip(1.2.3.4) && dport(30000-30049,31000-31049) -> must_direct"));
        assert!(s.contains("dip(\"2001:db8::1\") && dport(30000-30049) -> must_direct"));
        // The broken dead-rule shape must never be emitted.
        assert!(!s.contains("domain(example.com:30000-30049)"));
        assert!(!s.contains("dport(:"));
    }

    /// A share link is attacker-adjacent input: a host that is not a plain DNS
    /// name must never be pasted into the routing grammar. dae answers a stray
    /// `)` / IDN / zone-scoped IPv6 with a parse error that rejects the whole
    /// config, so one imported subscription could block every publish.
    #[test]
    fn skips_bypass_rules_for_hosts_dae_cannot_parse() {
        let s = render_minimal_dae_config(&[
            NodeForConfig {
                id: "a".into(),
                name: "paren".into(),
                link: "trojan://u@evil.com) && dip(0.0.0.0/0:443".into(),
            },
            NodeForConfig {
                id: "b".into(),
                name: "b64".into(),
                link: "ss://YWVzLTI1Ni1nY206cGFzc0AxLjIuMy40OjgzODg=".into(),
            },
            NodeForConfig {
                id: "c".into(),
                name: "newline".into(),
                link: "trojan://u@x.com\n  dip(1.2.3.4) -> must_direct".into(),
            },
        ]);
        let routing = &s[s.rfind("routing {").unwrap()..];
        assert!(!routing.contains("evil.com)"));
        assert!(!routing.contains("domain(YWVzLTI1Ni1nY206"));
        assert!(!routing.contains("dip(1.2.3.4) -> must_direct\n  domain(x.com)"));
        assert!(routing.contains("dip(1.2.3.4) && dport(8388) -> must_direct"));
        assert_eq!(routing.matches("-> must_direct").count(), 2);
    }

    /// dae's lexer reads `\'` as an escaped quote and a trailing `\\` as a line
    /// continuation: a share link ending in a backslash silently swallows the
    /// following `}`/`group`/`routing` lines, or fails to parse at all.
    #[test]
    fn escapes_backslashes_that_would_break_the_string_literal() {
        let s = render_minimal_dae_config(&[
            NodeForConfig {
                id: "a".into(),
                name: "tail".into(),
                link: "trojan://u@1.2.3.4:443\\".into(),
            },
            NodeForConfig {
                id: "b".into(),
                name: "quote".into(),
                link: "trojan://u@1.2.3.4:443'x".into(),
            },
        ]);
        assert!(s.contains("node.tail: 'trojan://u@1.2.3.4:443%5C'"));
        assert!(s.contains("node.quote: 'trojan://u@1.2.3.4:443%27x'"));
        // No raw backslash or raw quote survives inside a node line.
        for line in s
            .lines()
            .filter(|line| line.trim_start().starts_with("node."))
        {
            let value = line.split_once('\'').unwrap().1;
            assert!(!value.contains('\\'), "raw backslash in {line}");
            assert_eq!(value.matches('\'').count(), 1, "stray quote in {line}");
        }
    }

    /// An IDN node still needs its bypass: without it the node's own dialer
    /// traffic is hijacked by tproxy and loops through the proxy forever.
    #[test]
    fn renders_idn_hosts_as_alabels() {
        let s = render_minimal_dae_config(&[NodeForConfig {
            id: "i".into(),
            name: "idn".into(),
            link: "trojan://u@\u{4f8b}\u{5b50}.\u{4e2d}\u{56fd}:443".into(),
        }]);
        assert!(s.contains("domain(xn--fsqu00a.xn--fiqs8s) && dport(443) -> must_direct"));
        assert!(!s.contains("domain(\u{4f8b}"));
    }

    #[test]
    fn keeps_bypass_for_zone_scoped_ipv6() {
        let s = render_minimal_dae_config(&[NodeForConfig {
            id: "z".into(),
            name: "ll".into(),
            link: "trojan://u@[fe80::1%25eth0]:443".into(),
        }]);
        // The zone id is not part of the matched address.
        assert!(s.contains("dip(\"fe80::1\") && dport(443) -> must_direct"));
    }

    #[test]
    fn invalid_ports_never_broaden_the_bypass() {
        let s = render_minimal_dae_config(&[
            NodeForConfig {
                id: "a".into(),
                name: "bigport".into(),
                link: "trojan://u@1.2.3.4:99999".into(),
            },
            NodeForConfig {
                id: "b".into(),
                name: "reversed".into(),
                link: "hysteria2://p@example.com:30049-30000/#n".into(),
            },
            NodeForConfig {
                id: "c".into(),
                name: "zeroport".into(),
                link: "trojan://u@example.net:0".into(),
            },
        ]);
        assert!(!s.contains("dip(1.2.3.4)"));
        assert!(!s.contains("domain(example.com) -> must_direct"));
        assert!(!s.contains("domain(example.net)"));
        assert!(s.contains("domain(example.com) && dport(30000-30049) -> must_direct"));
        assert_eq!(node_bypass_rule("trojan://u@[2001:db8::1]:"), None);
        assert_eq!(node_bypass_rule("trojan://u@[2001:db8::1]:abc"), None);
    }

    #[test]
    fn unique_keys_when_names_collide() {
        let s = render_minimal_dae_config(&[
            NodeForConfig {
                id: "aaaa1111".into(),
                name: "same".into(),
                link: "trojan://a@1.1.1.1:443".into(),
            },
            NodeForConfig {
                id: "bbbb2222".into(),
                name: "same".into(),
                link: "trojan://b@2.2.2.2:443".into(),
            },
        ]);
        assert!(s.contains("node.same:"));
        assert!(s.contains("node.same_bbbb2222") || s.contains("node.same_bbbb"));
        let count_same = s.matches("node.same").count();
        assert!(count_same >= 2);
    }

    #[test]
    fn custom_plane_emits_group_filter_and_rules() {
        let nodes = [NodeForConfig {
            id: "n1".into(),
            name: "hk".into(),
            link: "trojan://x@1.1.1.1:443".into(),
        }];
        let plane = ConfigPlane {
            groups: vec![GroupForConfig {
                name: "home".into(),
                policy: "fixed".into(),
                filter_tag: None,
                members: vec![GroupMemberForConfig {
                    node_id: "n1".into(),
                    weight: 2,
                }],
            }],
            routing_rules: vec![RoutingRuleForConfig {
                expression: "domain(example.com)".into(),
                outbound: "home".into(),
                enabled: true,
            }],
            routing_fallback: "direct".into(),
            dns_upstreams: vec![DnsUpstreamForConfig {
                name: "cloudflare".into(),
                address: "udp://1.1.1.1:53".into(),
            }],
            dns_rules: vec![DnsRuleForConfig {
                expression: "qname(geosite:cn)".into(),
                upstream: "cloudflare".into(),
                enabled: true,
            }],
            dns_fallback: "cloudflare".into(),
            dns_hosts: vec![],
            dns_hosts_addr: None,
        };
        let s = render_dae_config(&nodes, &plane);
        assert!(s.contains("home {"));
        // Node is declared as `node.hk:`; filter/policy must use the same dialer name.
        assert!(s.contains("node.hk:"));
        assert!(s.contains("filter: name(node.hk)"));
        assert!(s.contains("policy: fixed(node.hk, node.hk)"));
        assert!(s.contains("domain(example.com) -> home"));
        assert!(s.contains("fallback: direct"));
        assert!(s.contains("cloudflare: 'udp://1.1.1.1:53'"));
        assert!(s.contains("qname(geosite:cn) -> cloudflare"));
    }

    #[test]
    fn normalizes_and_limits_runtime_identifiers() {
        assert_eq!(
            normalized_dae_identifier("123 proxy"),
            Some("id_123_proxy".into())
        );
        assert_eq!(
            normalized_dae_identifier("proxy-name"),
            Some("proxy_name".into())
        );
        assert_eq!(normalized_dae_identifier("\u{8282}\u{70b9}"), None);
        assert_eq!(normalized_dae_identifier(&"a".repeat(129)), None);
        assert!(is_reserved_dae_identifier("DIRECT"));
    }

    #[test]
    fn normalizes_dns_references_and_removes_address_newlines() {
        let plane = ConfigPlane {
            groups: vec![],
            routing_rules: vec![],
            routing_fallback: "direct".into(),
            dns_upstreams: vec![DnsUpstreamForConfig {
                name: "cloud-flare".into(),
                address: "udp://1.1.1.1:53\ninjected".into(),
            }],
            dns_rules: vec![DnsRuleForConfig {
                expression: "qname(example.com)".into(),
                upstream: "cloud-flare".into(),
                enabled: true,
            }],
            dns_fallback: "cloud-flare".into(),
            dns_hosts: vec![],
            dns_hosts_addr: None,
        };
        let rendered = render_dae_config(&[], &plane);
        assert!(rendered.contains("cloud_flare: 'udp://1.1.1.1:53 injected'"));
        assert!(rendered.contains("qname(example.com) -> cloud_flare"));
        assert!(rendered.contains("fallback: cloud_flare"));
    }

    #[test]
    fn renders_dns_hosts_upstream_and_rules() {
        let plane = ConfigPlane {
            dns_hosts: vec![
                DnsHostForConfig {
                    pattern: "nas.local".into(),
                    ip: "192.168.1.10".into(),
                    ttl: 60,
                    enabled: true,
                },
                DnsHostForConfig {
                    pattern: "*.home.lan".into(),
                    ip: "192.168.1.20".into(),
                    ttl: 60,
                    enabled: true,
                },
                DnsHostForConfig {
                    pattern: "suffix:lab.lan".into(),
                    ip: "192.168.1.30".into(),
                    ttl: 60,
                    enabled: true,
                },
                DnsHostForConfig {
                    pattern: "off.local".into(),
                    ip: "192.168.1.40".into(),
                    ttl: 60,
                    enabled: false,
                },
            ],
            ..ConfigPlane::default()
        };
        let rendered = render_dae_config(&[], &plane);
        assert!(rendered.contains("chaos_hosts: 'udp://127.0.0.1:5353'"));
        assert!(rendered.contains("qname(full: nas.local) -> chaos_hosts"));
        assert!(rendered.contains(
            "qname(suffix: home.lan) && !qname(full: home.lan) -> chaos_hosts"
        ));
        assert!(rendered.contains("qname(suffix: lab.lan) -> chaos_hosts"));
        assert!(!rendered.contains("off.local"));
    }

    #[test]
    fn default_plane_uses_ip_dns_upstreams_split_routing_and_so_mark() {
        let rendered = render_dae_config(&[], &ConfigPlane::default());
        assert!(rendered.contains("so_mark_from_dae: 256\n"));
        assert!(rendered.contains("alidns: 'udp://223.5.5.5:53'\n"));
        assert!(rendered.contains("googledns: 'tcp+udp://8.8.8.8:53'\n"));
        assert!(rendered.contains("qname(geosite:cn) -> alidns\n"));
        assert!(rendered.contains("fallback: googledns\n"));
        assert!(rendered.contains(
            "pname(NetworkManager, systemd-resolved, systemd-timesyncd, dnsmasq) -> must_direct\n"
        ));
    }

    #[test]
    fn default_network_emits_wan_auto_and_kernel_true() {
        let rendered = render_dae_config(&[], &ConfigPlane::default());
        assert!(rendered.contains("wan_interface: auto\n"));
        assert!(rendered.contains("auto_config_kernel_parameter: true\n"));
        assert!(!rendered.contains("lan_interface:"));
    }

    #[test]
    fn network_config_renders_multi_wan_lan_and_kernel_false() {
        let network = NetworkConfig {
            wan_interfaces: vec!["eth0".into(), "wlan0".into()],
            lan_interfaces: vec!["docker0".into(), "br-lan".into()],
            auto_config_kernel_parameter: false,
        };
        let rendered = render_dae_config_with_network(&[], &ConfigPlane::default(), &network);
        assert!(rendered.contains("wan_interface: eth0,wlan0\n"));
        assert!(rendered.contains("lan_interface: docker0,br-lan\n"));
        assert!(rendered.contains("auto_config_kernel_parameter: false\n"));
    }

    #[test]
    fn empty_lan_omits_lan_interface_line() {
        let network = NetworkConfig {
            wan_interfaces: vec!["auto".into()],
            lan_interfaces: vec![],
            auto_config_kernel_parameter: true,
        };
        let rendered = render_dae_config_with_network(&[], &ConfigPlane::default(), &network);
        assert!(!rendered.contains("lan_interface:"));
    }

    #[test]
    fn normalize_interface_list_trims_dedupes_and_lowercases_auto() {
        let list =
            normalize_interface_list(&[" AUTO ".into(), "eth0".into(), "eth0".into(), "".into()]);
        assert_eq!(list, vec!["auto".to_string(), "eth0".to_string()]);
    }

    #[test]
    fn empty_wan_falls_back_to_auto_at_render() {
        let network = NetworkConfig {
            wan_interfaces: vec![],
            lan_interfaces: vec![],
            auto_config_kernel_parameter: true,
        };
        let rendered = render_dae_config_with_network(&[], &ConfigPlane::default(), &network);
        assert!(rendered.contains("wan_interface: auto\n"));
    }

    #[test]
    fn dns_request_function_reads_leading_name() {
        assert_eq!(dns_request_function("qname(geosite:cn)"), Some("qname"));
        assert_eq!(dns_request_function("  QTYPE(A)  "), Some("QTYPE"));
        assert_eq!(
            dns_request_function("qname(suffix: example.com)"),
            Some("qname")
        );
        assert_eq!(dns_request_function("plain-text"), None);
        assert_eq!(dns_request_function("(x)"), None);
    }

    /// `domain(...)` renders verbatim but dae 2.x rejects it at reload time.
    #[test]
    fn dns_request_expression_supported_rejects_legacy_domain_matcher() {
        assert!(dns_request_expression_supported("qname(geosite:cn)"));
        assert!(dns_request_expression_supported("qtype(HTTPS)"));
        assert!(dns_request_expression_supported(
            "qname(full:example.com) && qtype(A)"
        ));
        assert!(!dns_request_expression_supported("domain(geosite:cn)"));
        assert!(!dns_request_expression_supported("dip(geoip:cn)"));
        assert!(!dns_request_expression_supported(""));
    }
}
