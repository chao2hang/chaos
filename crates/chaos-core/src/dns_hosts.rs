//! Lightweight static DNS hosts matcher and UDP wire-format responder.
//!
//! Designed to be embedded in `chaos-api` on `127.0.0.1:5353` and targeted by
//! `dae`'s `dns { upstream { chaos_hosts: 'udp://127.0.0.1:5353' } }` rules.

use std::net::IpAddr;

/// Reserved upstream name rendered into `config.dae` when static hosts exist.
pub const CHAOS_HOSTS_UPSTREAM_NAME: &str = "chaos_hosts";
/// Default local listen address for the embedded DNS hosts responder.
pub const DEFAULT_DNS_HOSTS_ADDR: &str = "127.0.0.1:5353";
/// Default TTL (seconds) for synthesized A/AAAA responses.
pub const DEFAULT_DNS_HOST_TTL: u32 = 60;
/// Maximum accepted TTL (seconds).
pub const MAX_DNS_HOST_TTL: u32 = 86_400;

const DNS_HEADER_LEN: usize = 12;
const QTYPE_A: u16 = 1;
const QTYPE_AAAA: u16 = 28;
const QTYPE_ANY: u16 = 255;
const QCLASS_IN: u16 = 1;
const QCLASS_ANY: u16 = 255;
const RCODE_NOERROR: u16 = 0;
const RCODE_NXDOMAIN: u16 = 3;

/// A compiled static DNS host entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsHostRecord {
    pub pattern: String,
    pub ip: IpAddr,
    pub ttl: u32,
    pub enabled: bool,
}

/// Parsed form of a static DNS host pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DnsHostPattern {
    /// Exact match: `app.local` or `full:app.local`.
    Exact(String),
    /// Wildcard match: `*.home.lan` (subdomains only, does not match `home.lan`).
    Wildcard(String),
    /// Suffix match: `suffix:home.lan` or `.home.lan` (matches apex and subdomains).
    Suffix(String),
}

fn validate_domain_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > 253 {
        return None;
    }
    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return None;
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return None;
        }
    }
    Some(trimmed)
}

/// Parse a user-supplied host pattern into its normalized representation.
pub fn parse_host_pattern(raw: &str) -> Option<DnsHostPattern> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = trimmed
        .strip_prefix("full:")
        .or_else(|| trimmed.strip_prefix("FULL:"))
    {
        return validate_domain_name(rest).map(DnsHostPattern::Exact);
    }
    if let Some(rest) = trimmed
        .strip_prefix("suffix:")
        .or_else(|| trimmed.strip_prefix("SUFFIX:"))
    {
        return validate_domain_name(rest).map(DnsHostPattern::Suffix);
    }
    if let Some(rest) = trimmed.strip_prefix("*.") {
        return validate_domain_name(rest).map(DnsHostPattern::Wildcard);
    }
    if let Some(rest) = trimmed.strip_prefix('.') {
        return validate_domain_name(rest).map(DnsHostPattern::Suffix);
    }
    validate_domain_name(trimmed).map(DnsHostPattern::Exact)
}

/// Canonical string form stored in SQLite and displayed in the UI.
pub fn normalize_host_pattern(raw: &str) -> Option<String> {
    match parse_host_pattern(raw)? {
        DnsHostPattern::Exact(domain) => Some(domain),
        DnsHostPattern::Wildcard(domain) => Some(format!("*.{domain}")),
        DnsHostPattern::Suffix(domain) => Some(format!("suffix:{domain}")),
    }
}

/// Convert a host pattern to a `dae` `dns.routing.request` match expression.
pub fn pattern_to_dae_expression(raw: &str) -> Option<String> {
    match parse_host_pattern(raw)? {
        DnsHostPattern::Exact(domain) => Some(format!("qname(full: {domain})")),
        DnsHostPattern::Suffix(domain) => Some(format!("qname(suffix: {domain})")),
        // Match subdomains only so the apex domain continues to use normal DNS.
        DnsHostPattern::Wildcard(domain) => {
            Some(format!("qname(suffix: {domain}) && !qname(full: {domain})"))
        }
    }
}

fn pattern_matches(pattern: &DnsHostPattern, domain: &str) -> bool {
    match pattern {
        DnsHostPattern::Exact(target) => domain == target,
        DnsHostPattern::Suffix(target) => {
            domain == target
                || (domain.len() > target.len()
                    && domain.ends_with(target.as_str())
                    && domain.as_bytes()[domain.len() - target.len() - 1] == b'.')
        }
        DnsHostPattern::Wildcard(target) => {
            domain.len() > target.len()
                && domain.ends_with(target.as_str())
                && domain.as_bytes()[domain.len() - target.len() - 1] == b'.'
        }
    }
}

/// Return the first enabled record matching `qname`.
pub fn match_dns_host<'a>(records: &'a [DnsHostRecord], qname: &str) -> Option<&'a DnsHostRecord> {
    let domain = qname.trim().trim_end_matches('.').to_ascii_lowercase();
    if domain.is_empty() {
        return None;
    }
    records.iter().find(|record| {
        record.enabled
            && parse_host_pattern(&record.pattern)
                .is_some_and(|pattern| pattern_matches(&pattern, &domain))
    })
}

/// Parse the question QNAME starting at `offset`, returning `(domain, next_offset)`.
fn parse_qname(packet: &[u8], mut offset: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut total_len = 0usize;
    loop {
        let len = *packet.get(offset)? as usize;
        offset += 1;
        if len == 0 {
            break;
        }
        // Reject compression pointers or reserved label types in the question section.
        if (len & 0xC0) != 0 || len > 63 {
            return None;
        }
        let end = offset.checked_add(len)?;
        let slice = packet.get(offset..end)?;
        let label = std::str::from_utf8(slice).ok()?;
        total_len = total_len.checked_add(len + 1)?;
        if total_len > 255 {
            return None;
        }
        labels.push(label.to_ascii_lowercase());
        offset = end;
    }
    Some((labels.join("."), offset))
}

/// Build a UDP DNS response for a standard query packet against `records`.
///
/// Returns `None` for packets that are not well-formed standard DNS queries
/// (responses, non-zero opcodes, truncated headers, missing questions).
pub fn build_dns_response(query: &[u8], records: &[DnsHostRecord]) -> Option<Vec<u8>> {
    if query.len() < DNS_HEADER_LEN {
        return None;
    }
    let id = [query[0], query[1]];
    let flags = u16::from_be_bytes([query[2], query[3]]);
    // Must be a query (QR == 0) with standard opcode (OPCODE == 0).
    if (flags & 0x8000) != 0 || ((flags >> 11) & 0x0F) != 0 {
        return None;
    }
    let qdcount = u16::from_be_bytes([query[4], query[5]]);
    if qdcount == 0 {
        return None;
    }

    let (qname, after_name) = parse_qname(query, DNS_HEADER_LEN)?;
    if after_name + 4 > query.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([query[after_name], query[after_name + 1]]);
    let qclass = u16::from_be_bytes([query[after_name + 2], query[after_name + 3]]);
    let question_end = after_name + 4;

    let rd = flags & 0x0100;
    let matched = if qclass == QCLASS_IN || qclass == QCLASS_ANY {
        match_dns_host(records, &qname)
    } else {
        None
    };

    let (rcode, answer_ip, ttl) = match matched {
        Some(record) => {
            let ip = match (qtype, record.ip) {
                (QTYPE_A, IpAddr::V4(_)) => Some(record.ip),
                (QTYPE_AAAA, IpAddr::V6(_)) => Some(record.ip),
                (QTYPE_ANY, addr) => Some(addr),
                _ => None,
            };
            (RCODE_NOERROR, ip, record.ttl)
        }
        None => (RCODE_NXDOMAIN, None, 0),
    };

    let ancount: u16 = if answer_ip.is_some() { 1 } else { 0 };
    // QR=1 (response), AA=1 (authoritative), RD copied from query, RA=0.
    let resp_flags: u16 = 0x8400 | rd | (rcode & 0x000F);

    let mut out = Vec::with_capacity(question_end + 32);
    out.extend_from_slice(&id);
    out.extend_from_slice(&resp_flags.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    out.extend_from_slice(&ancount.to_be_bytes()); // ANCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    out.extend_from_slice(&query[DNS_HEADER_LEN..question_end]);

    if let Some(ip) = answer_ip {
        // Pointer to the QNAME at offset 12 (0xC00C).
        out.extend_from_slice(&[0xC0, 0x0C]);
        match ip {
            IpAddr::V4(v4) => {
                out.extend_from_slice(&QTYPE_A.to_be_bytes());
                out.extend_from_slice(&QCLASS_IN.to_be_bytes());
                out.extend_from_slice(&ttl.to_be_bytes());
                out.extend_from_slice(&4u16.to_be_bytes());
                out.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                out.extend_from_slice(&QTYPE_AAAA.to_be_bytes());
                out.extend_from_slice(&QCLASS_IN.to_be_bytes());
                out.extend_from_slice(&ttl.to_be_bytes());
                out.extend_from_slice(&16u16.to_be_bytes());
                out.extend_from_slice(&v6.octets());
            }
        }
    }

    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn make_query(id: u16, domain: &str, qtype: u16) -> Vec<u8> {
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&id.to_be_bytes());
        pkt.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1
        pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes());
        for label in domain.trim_end_matches('.').split('.') {
            pkt.push(label.len() as u8);
            pkt.extend_from_slice(label.as_bytes());
        }
        pkt.push(0);
        pkt.extend_from_slice(&qtype.to_be_bytes());
        pkt.extend_from_slice(&QCLASS_IN.to_be_bytes());
        pkt
    }

    #[test]
    fn normalizes_and_converts_patterns() {
        assert_eq!(
            normalize_host_pattern(" App.LOCAL. ").as_deref(),
            Some("app.local")
        );
        assert_eq!(
            normalize_host_pattern("full:App.Local").as_deref(),
            Some("app.local")
        );
        assert_eq!(
            normalize_host_pattern("*.Home.LAN").as_deref(),
            Some("*.home.lan")
        );
        assert_eq!(
            normalize_host_pattern(".Home.LAN").as_deref(),
            Some("suffix:home.lan")
        );
        assert_eq!(
            normalize_host_pattern("suffix:home.lan").as_deref(),
            Some("suffix:home.lan")
        );
        assert_eq!(normalize_host_pattern("bad domain"), None);
        assert_eq!(normalize_host_pattern("-bad.lan"), None);

        assert_eq!(
            pattern_to_dae_expression("app.local").as_deref(),
            Some("qname(full: app.local)")
        );
        assert_eq!(
            pattern_to_dae_expression("suffix:home.lan").as_deref(),
            Some("qname(suffix: home.lan)")
        );
        assert_eq!(
            pattern_to_dae_expression("*.home.lan").as_deref(),
            Some("qname(suffix: home.lan) && !qname(full: home.lan)")
        );
    }

    #[test]
    fn matches_exact_wildcard_and_suffix_in_order() {
        let records = vec![
            DnsHostRecord {
                pattern: "api.home.lan".into(),
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
                ttl: 60,
                enabled: true,
            },
            DnsHostRecord {
                pattern: "*.home.lan".into(),
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 10)),
                ttl: 60,
                enabled: true,
            },
            DnsHostRecord {
                pattern: "suffix:lab.internal".into(),
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 1, 1)),
                ttl: 120,
                enabled: true,
            },
            DnsHostRecord {
                pattern: "disabled.local".into(),
                ip: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 1)),
                ttl: 60,
                enabled: false,
            },
        ];

        assert_eq!(
            match_dns_host(&records, "API.home.lan.").map(|r| r.ip),
            Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)))
        );
        assert_eq!(
            match_dns_host(&records, "a.b.home.lan").map(|r| r.ip),
            Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 10)))
        );
        assert_eq!(match_dns_host(&records, "home.lan"), None);
        assert_eq!(match_dns_host(&records, "evilhome.lan"), None);
        assert_eq!(
            match_dns_host(&records, "lab.internal").map(|r| r.ip),
            Some(IpAddr::V4(Ipv4Addr::new(10, 0, 1, 1)))
        );
        assert_eq!(
            match_dns_host(&records, "db.lab.internal").map(|r| r.ip),
            Some(IpAddr::V4(Ipv4Addr::new(10, 0, 1, 1)))
        );
        assert_eq!(match_dns_host(&records, "disabled.local"), None);
    }

    #[test]
    fn builds_a_aaaa_nodata_and_nxdomain_responses() {
        let records = vec![
            DnsHostRecord {
                pattern: "*.home.lan".into(),
                ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
                ttl: 300,
                enabled: true,
            },
            DnsHostRecord {
                pattern: "v6.local".into(),
                ip: IpAddr::V6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1)),
                ttl: 60,
                enabled: true,
            },
        ];

        // IPv4 hit
        let resp = build_dns_response(&make_query(0x1234, "nas.home.lan", QTYPE_A), &records)
            .expect("response");
        assert_eq!(&resp[0..2], &[0x12, 0x34]);
        assert_eq!(
            u16::from_be_bytes([resp[2], resp[3]]) & 0x000F,
            RCODE_NOERROR
        );
        assert_eq!(u16::from_be_bytes([resp[6], resp[7]]), 1);
        assert_eq!(&resp[resp.len() - 4..], &[192, 168, 1, 20]);

        // IPv4 record queried for AAAA -> NOERROR with 0 answers (NODATA)
        let resp_nodata =
            build_dns_response(&make_query(0x2345, "nas.home.lan", QTYPE_AAAA), &records)
                .expect("nodata");
        assert_eq!(
            u16::from_be_bytes([resp_nodata[2], resp_nodata[3]]) & 0x000F,
            RCODE_NOERROR
        );
        assert_eq!(u16::from_be_bytes([resp_nodata[6], resp_nodata[7]]), 0);

        // IPv6 hit
        let resp_v6 = build_dns_response(&make_query(0x3456, "v6.local", QTYPE_AAAA), &records)
            .expect("v6 response");
        assert_eq!(
            u16::from_be_bytes([resp_v6[2], resp_v6[3]]) & 0x000F,
            RCODE_NOERROR
        );
        assert_eq!(u16::from_be_bytes([resp_v6[6], resp_v6[7]]), 1);
        assert_eq!(
            &resp_v6[resp_v6.len() - 16..],
            &Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1).octets()
        );

        // Unmatched -> NXDOMAIN
        let resp_nx = build_dns_response(&make_query(0x4567, "home.lan", QTYPE_A), &records)
            .expect("nxdomain");
        assert_eq!(
            u16::from_be_bytes([resp_nx[2], resp_nx[3]]) & 0x000F,
            RCODE_NXDOMAIN
        );
        assert_eq!(u16::from_be_bytes([resp_nx[6], resp_nx[7]]), 0);
    }
}
