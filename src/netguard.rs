//! HTTP clients that refuse to reach private networks (SSRF guard).
//!
//! Every outbound request (discovery, OAuth, JMAP, client metadata documents) goes through a
//! client built here: only HTTPS, names resolved by a resolver that drops non-public addresses
//! at connection time, IP literals checked, redirects limited and re-checked.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

/// Relaxations of the guard. The default value is the production policy.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Allow loopback, private and link-local destinations.
    pub allow_private: bool,
    /// Allow plain http:// URLs (development only).
    pub allow_http: bool,
    /// Skip TLS verification (development only).
    pub insecure_tls: bool,
    /// Host name to address overrides (development only); they bypass the address check. A port
    /// other than 0 is used for URLs that name none.
    pub resolve: HashMap<String, SocketAddr>,
}

#[derive(Debug, thiserror::Error)]
#[error("destination not allowed: {0}")]
pub struct Blocked(pub String);

const MAX_REDIRECTS: usize = 5;

fn in_v4(a: Ipv4Addr, net: [u8; 4], bits: u32) -> bool {
    let mask = if bits == 0 {
        0
    } else {
        u32::MAX << (32 - bits)
    };
    (u32::from(a) & mask) == (u32::from(Ipv4Addr::from(net)) & mask)
}

fn in_v6(a: Ipv6Addr, net: Ipv6Addr, bits: u32) -> bool {
    let mask = if bits == 0 {
        0
    } else {
        u128::MAX << (128 - bits)
    };
    (u128::from(a) & mask) == (u128::from(net) & mask)
}

/// Reports whether addr is a globally routable unicast address.
pub fn public_addr(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(a) => public_v4(a),
        IpAddr::V6(a) => {
            if let Some(v4) = a.to_ipv4_mapped() {
                return public_v4(v4);
            }
            let seg0 = a.segments()[0];
            !(a.is_loopback()
                || a.is_unspecified()
                || a.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (seg0 & 0xffc0) == 0xfe80 // link-local fe80::/10
                || in_v6(a, "64:ff9b::".parse().unwrap(), 96)
                || in_v6(a, "64:ff9b:1::".parse().unwrap(), 48)
                || in_v6(a, "2002::".parse().unwrap(), 16)
                || in_v6(a, "2001:db8::".parse().unwrap(), 32)
                || in_v6(a, "::".parse().unwrap(), 96)) // IPv4-compatible and reserved
        }
    }
}

fn public_v4(a: Ipv4Addr) -> bool {
    !(a.is_loopback()
        || a.is_private()
        || a.is_link_local()
        || a.is_multicast()
        || a.is_broadcast()
        || a.is_unspecified()
        || in_v4(a, [0, 0, 0, 0], 8)
        || in_v4(a, [100, 64, 0, 0], 10)
        || in_v4(a, [192, 0, 0, 0], 24)
        || in_v4(a, [192, 0, 2, 0], 24)
        || in_v4(a, [198, 18, 0, 0], 15)
        || in_v4(a, [198, 51, 100, 0], 24)
        || in_v4(a, [203, 0, 113, 0], 24)
        || in_v4(a, [240, 0, 0, 0], 4))
}

impl Options {
    /// Validates an outbound URL: scheme, no credentials, and IP literals against the policy.
    pub fn check_url(&self, raw: &str) -> Result<Url, Blocked> {
        let u = Url::parse(raw).map_err(|_| Blocked("invalid URL".into()))?;
        self.check_parsed(&u)?;
        Ok(u)
    }

    pub fn check_parsed(&self, u: &Url) -> Result<(), Blocked> {
        if u.host().is_none() || !u.username().is_empty() || u.password().is_some() {
            return Err(Blocked(redact(u)));
        }
        match u.scheme() {
            "https" => {}
            "http" if self.allow_http => {}
            _ => {
                return Err(Blocked(format!(
                    "only https URLs are accepted ({})",
                    redact(u)
                )));
            }
        }
        if !self.allow_private {
            let ip = match u.host() {
                Some(Host::Ipv4(a)) => Some(IpAddr::V4(a)),
                Some(Host::Ipv6(a)) => Some(IpAddr::V6(a)),
                _ => None,
            };
            if let Some(ip) = ip
                && !public_addr(ip)
            {
                return Err(Blocked(format!("{ip} is not a public address")));
            }
        }
        Ok(())
    }

    /// Returns an HTTP client enforcing the policy on every connection and redirect.
    pub fn client(&self, timeout: Duration) -> reqwest::Client {
        let opts = self.clone();
        let policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.error(Blocked("too many redirects".into()));
            }
            match opts.check_parsed(attempt.url()) {
                Ok(()) => attempt.follow(),
                Err(e) => attempt.error(e),
            }
        });
        reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(Arc::new(GuardResolver { opts: self.clone() }))
            .redirect(policy)
            .connect_timeout(Duration::from_secs(10))
            .timeout(timeout)
            .pool_idle_timeout(Duration::from_secs(90))
            .tls_danger_accept_invalid_certs(self.insecure_tls)
            .user_agent(concat!("jmap-rmcp/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("building the HTTP client")
    }
}

fn redact(u: &Url) -> String {
    let mut u = u.clone();
    let _ = u.set_username("");
    let _ = u.set_password(None);
    u.set_query(None);
    u.to_string()
}

/// Resolves names and drops the addresses the policy refuses.
struct GuardResolver {
    opts: Options,
}

impl Resolve for GuardResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().trim_end_matches('.').to_ascii_lowercase();
        let opts = self.opts.clone();
        Box::pin(async move {
            if let Some(addr) = opts.resolve.get(&host) {
                let addrs: Addrs = Box::new(std::iter::once(*addr));
                return Ok(addrs);
            }
            let all: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let allowed: Vec<SocketAddr> = all
                .into_iter()
                .filter(|a| opts.allow_private || public_addr(a.ip()))
                .collect();
            if allowed.is_empty() {
                return Err(
                    Box::new(Blocked(format!("{host} resolves to a non-public address")))
                        as Box<dyn std::error::Error + Send + Sync>,
                );
            }
            let addrs: Addrs = Box::new(allowed.into_iter());
            Ok(addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addresses() {
        for a in ["8.8.8.8", "1.1.1.1", "2a00:1450:4001::1", "::ffff:8.8.8.8"] {
            assert!(public_addr(a.parse().unwrap()), "{a}");
        }
        for a in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "2001:db8::1",
            "64:ff9b::a00:1",
            "224.0.0.1",
            "255.255.255.255",
            "198.18.0.1",
        ] {
            assert!(!public_addr(a.parse().unwrap()), "{a}");
        }
    }

    #[test]
    fn urls() {
        let o = Options::default();
        assert!(
            o.check_url("https://mail.example.com/.well-known/jmap")
                .is_ok()
        );
        assert!(o.check_url("http://mail.example.com/").is_err());
        assert!(o.check_url("https://user:pw@mail.example.com/").is_err());
        assert!(o.check_url("https://127.0.0.1/").is_err());
        assert!(o.check_url("https://[::1]/").is_err());
        assert!(o.check_url("file:///etc/passwd").is_err());
        let dev = Options {
            allow_http: true,
            allow_private: true,
            ..Default::default()
        };
        assert!(dev.check_url("http://127.0.0.1:8080/").is_ok());
    }
}
