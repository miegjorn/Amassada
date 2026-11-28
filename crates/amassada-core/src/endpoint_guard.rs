//! SSRF guard for canvas `participant.endpoint` URLs (miegjorn/Amassada#27).
//!
//! A canvas can arrive from untrusted channels (Matrix, Farga, signals). Its
//! `endpoint` field makes Amassada POST session context to an arbitrary URL, so
//! every endpoint is validated **before any network call**.
//!
//! Rule (deny by default for internal targets):
//! * scheme must be `http` or `https`; URL must have a host; no `user:pass@`.
//! * hostnames denied: `localhost`, `*.localhost`, `cluster.local`,
//!   `*.cluster.local` (incl. `*.svc.cluster.local`), `*.svc`, and any
//!   single-label name (resolves via cluster search domains).
//! * IPv4 denied: 0.0.0.0/8, 10/8, 100.64/10, 127/8, 169.254/16,
//!   172.16/12, 192.168/16, broadcast.
//! * IPv6 denied: `::`, `::1`, fc00::/7, fe80::/10, and IPv4-mapped
//!   addresses whose embedded IPv4 is denied.
//!
//! Operator allowlist: trusted in-cluster agents (e.g. Guilhem at
//! `guilhem.agents.svc.cluster.local:8080`) are permitted only when listed in
//! the `AMASSADA_ENDPOINT_ALLOWLIST` environment variable — comma-separated
//! `host` or `host:port` entries, exact match (no wildcards), case-insensitive.
//! The allowlist comes from the deployment environment, never from canvas
//! content, so a manipulated canvas cannot widen it.
//!
//! Limitation: validation is on the literal URL host. A public DNS name that
//! *resolves* to a private IP is not detected here (DNS rebinding); pair with
//! egress NetworkPolicy. Redirects are disabled at dispatch time.

use crate::error::{AmassadaError, Result};
use std::net::{Ipv4Addr, Ipv6Addr};

pub const ALLOWLIST_ENV: &str = "AMASSADA_ENDPOINT_ALLOWLIST";

/// Validate using the allowlist from `AMASSADA_ENDPOINT_ALLOWLIST`.
pub fn validate_endpoint(url: &str) -> Result<()> {
    let raw = std::env::var(ALLOWLIST_ENV).unwrap_or_default();
    let allow: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    validate_endpoint_with(url, &allow)
}

/// Pure variant taking explicit (already lowercased) allowlist entries.
pub fn validate_endpoint_with(url: &str, allow: &[String]) -> Result<()> {
    let deny = |why: &str| {
        Err(AmassadaError::Config(format!(
            "endpoint '{}' rejected: {}",
            url, why
        )))
    };
    let parsed = match reqwest::Url::parse(url) {
        Ok(u) => u,
        Err(e) => return deny(&format!("invalid URL ({})", e)),
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return deny("scheme must be http or https");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return deny("credentials in URL are not allowed");
    }
    let Some(host_raw) = parsed.host_str() else {
        return deny("missing host");
    };
    let host = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let port = parsed.port_or_known_default();

    // Operator allowlist: exact host or host:port.
    if allow.iter().any(|e| {
        *e == host || port.is_some_and(|p| *e == format!("{}:{}", host, p))
    }) {
        return Ok(());
    }

    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        if denied_v4(v4) {
            return deny("IPv4 address is private, loopback, link-local or reserved");
        }
    } else if let Ok(v6) = host.parse::<Ipv6Addr>() {
        if denied_v6(v6) {
            return deny("IPv6 address is private, loopback, link-local or reserved");
        }
    } else if denied_hostname(&host) {
        return deny("internal hostname (localhost, *.cluster.local, *.svc or single-label)");
    }
    Ok(())
}

fn denied_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || o[0] == 0
        || (o[0] == 100 && (64..=127).contains(&o[1])) // CGNAT 100.64/10
}

fn denied_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return denied_v4(v4);
    }
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || (seg0 & 0xfe00) == 0xfc00 // fc00::/7 unique local
        || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 link-local
}

fn denied_hostname(h: &str) -> bool {
    !h.contains('.')
        || h == "localhost"
        || h.ends_with(".localhost")
        || h == "cluster.local"
        || h.ends_with(".cluster.local")
        || h.ends_with(".svc")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(u: &str) { assert!(validate_endpoint_with(u, &[]).is_ok(), "should accept {u}"); }
    fn bad(u: &str) { assert!(validate_endpoint_with(u, &[]).is_err(), "should reject {u}"); }

    #[test]
    fn accepts_external() {
        ok("https://api.example.com");
        ok("https://agent.example.org:8443/base");
        ok("http://8.8.8.8:8080");
        ok("https://[2606:4700::1111]/");
    }

    #[test]
    fn rejects_rfc1918() {
        for u in ["http://10.0.0.1", "http://172.16.0.1", "http://172.31.255.255",
                  "http://192.168.1.1:8080", "http://100.64.0.1"] { bad(u); }
        ok("http://172.15.0.1");
        ok("http://172.32.0.1");
    }

    #[test]
    fn rejects_loopback_linklocal_unspecified() {
        for u in ["http://127.0.0.1", "http://127.1", "http://2130706433", "http://0x7f.0.0.1",
                  "http://169.254.169.254/latest", "http://0.0.0.0", "http://[::1]:80",
                  "http://[::]", "http://[fe80::1]", "http://[fd00::1]",
                  "http://[::ffff:10.0.0.1]", "http://[::ffff:127.0.0.1]"] { bad(u); }
    }

    #[test]
    fn rejects_cluster_and_localhost_names() {
        for u in ["http://localhost:8080", "http://LOCALHOST", "http://foo.localhost",
                  "http://guilhem.agents.svc.cluster.local:8080", "http://x.cluster.local",
                  "http://cluster.local", "http://redis.default.svc", "http://redis",
                  "http://localhost.", "http://evil.svc.cluster.local."] { bad(u); }
    }

    #[test]
    fn rejects_bad_scheme_creds_and_garbage() {
        for u in ["file:///etc/passwd", "ftp://example.com", "gopher://example.com",
                  "https://user:pw@example.com", "not a url", "", "http://"] { bad(u); }
    }

    #[test]
    fn allowlist_permits_exact_host_only() {
        let allow = vec!["guilhem.agents.svc.cluster.local:8080".to_string(), "10.1.2.3".to_string()];
        assert!(validate_endpoint_with("http://guilhem.agents.svc.cluster.local:8080", &allow).is_ok());
        assert!(validate_endpoint_with("http://guilhem.agents.svc.cluster.local:9999", &allow).is_err());
        assert!(validate_endpoint_with("http://other.agents.svc.cluster.local:8080", &allow).is_err());
        assert!(validate_endpoint_with("http://10.1.2.3:80", &allow).is_ok());
        assert!(validate_endpoint_with("http://10.1.2.4", &allow).is_err());
    }
}
