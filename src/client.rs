//! Who a request comes from: its address behind the proxies Oxtrail trusts, and whether its
//! browser reached Oxtrail over HTTPS.

use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderMap, header};

use crate::http::AppState;

/// `OXTRAIL_HTTPS`: whether browsers reach Oxtrail over HTTPS (a `Secure` cookie and HSTS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Https {
    /// Yes, unless the browser used a loopback name such as `localhost` or `127.0.0.1`.
    #[default]
    Auto,
    Always,
    Never,
}

impl Https {
    /// `auto`, `true` or `false`; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Self::Auto),
            "true" | "1" => Some(Self::Always),
            "false" | "0" => Some(Self::Never),
            _ => None,
        }
    }

    /// Whether the answer to a request with these headers is for HTTPS.
    pub fn secure(self, headers: &HeaderMap) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Auto => headers
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|host| !is_loopback_name(host)),
        }
    }
}

/// `localhost`, `*.localhost`, `127.x.x.x` or `[::1]`, with or without a port.
fn is_loopback_name(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => host.rsplit_once(':').map_or(host, |(name, _)| name),
    };
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    name == "localhost"
        || name.ends_with(".localhost")
        || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// `OXTRAIL_TRUSTED_PROXIES`: how many proxies in front of Oxtrail append to `X-Forwarded-For`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Proxies {
    /// One when the peer is on this machine or a private network, none otherwise.
    #[default]
    Auto,
    Count(usize),
}

impl Proxies {
    /// `auto` or a number; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "" | "auto" => Some(Self::Auto),
            number => number.parse().ok().map(Self::Count),
        }
    }

    /// The address the outermost trusted proxy appended to `X-Forwarded-For`, else the peer's.
    pub fn client(self, headers: &HeaderMap, peer: Option<IpAddr>) -> Option<IpAddr> {
        let hops = match self {
            Self::Count(hops) => hops,
            Self::Auto => usize::from(peer.is_some_and(is_internal)),
        };
        if hops == 0 {
            return peer;
        }
        let forwarded: Vec<&str> = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .collect();
        match forwarded.len() {
            0 => peer,
            len => parse_address(forwarded[len.saturating_sub(hops)]).or(peer),
        }
    }
}

/// Loopback, private, link-local or unique-local: where a proxy in front of Oxtrail would be.
fn is_internal(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

/// An address as proxies write it: `1.2.3.4`, `1.2.3.4:5678`, `::1` or `[::1]:5678`.
fn parse_address(entry: &str) -> Option<IpAddr> {
    let bare = match entry.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None if entry.matches(':').count() == 1 => entry.split(':').next().unwrap_or_default(),
        None => entry,
    };
    bare.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
}

/// The request's client address, as [`Proxies::client`] finds it from `OXTRAIL_TRUSTED_PROXIES`.
pub struct ClientAddress(pub Option<IpAddr>);

impl ClientAddress {
    /// As stored on events.
    pub fn text(&self) -> Option<String> {
        self.0.map(|ip| ip.to_string())
    }
}

impl FromRequestParts<AppState> for ClientAddress {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(peer)| peer.ip().to_canonical());
        Ok(Self(state.proxies.client(&parts.headers, peer)))
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    #[test]
    fn https_is_assumed_unless_the_name_is_loopback() {
        for host in [
            "localhost",
            "localhost:8000",
            "app.localhost:3000",
            "127.0.0.1:8199",
        ] {
            assert!(!Https::Auto.secure(&headers(&[("host", host)])), "{host}");
        }
        for host in ["[::1]:8000", "127.1.2.3", "LOCALHOST."] {
            assert!(!Https::Auto.secure(&headers(&[("host", host)])), "{host}");
        }
        for host in [
            "oxtrail.example.com",
            "10.0.0.5:8000",
            "[2001:db8::1]:443",
            "localhost.evil",
        ] {
            assert!(Https::Auto.secure(&headers(&[("host", host)])), "{host}");
        }
        assert!(!Https::Auto.secure(&HeaderMap::new()));
        assert!(Https::Always.secure(&headers(&[("host", "localhost")])));
        assert!(!Https::Never.secure(&headers(&[("host", "example.com")])));
        assert_eq!(Https::parse(" TRUE "), Some(Https::Always));
        assert_eq!(Https::parse("maybe"), None);
    }

    #[test]
    fn the_client_is_the_entry_the_trusted_proxies_wrote() {
        let ip = |text: &str| Some(text.parse::<IpAddr>().unwrap());
        let forwarded = headers(&[("x-forwarded-for", "192.0.2.1, 198.51.100.2")]);
        assert_eq!(
            Proxies::Auto.client(&forwarded, ip("203.0.113.9")),
            ip("203.0.113.9")
        );
        assert_eq!(
            Proxies::Auto.client(&forwarded, ip("10.1.2.3")),
            ip("198.51.100.2")
        );
        assert_eq!(
            Proxies::Auto.client(&forwarded, ip("::1")),
            ip("198.51.100.2")
        );
        assert_eq!(
            Proxies::Auto.client(&forwarded, ip("fd00::2")),
            ip("198.51.100.2")
        );
        assert_eq!(
            Proxies::Count(0).client(&forwarded, ip("10.1.2.3")),
            ip("10.1.2.3")
        );
        assert_eq!(Proxies::Count(2).client(&forwarded, None), ip("192.0.2.1"));
        assert_eq!(Proxies::Count(5).client(&forwarded, None), ip("192.0.2.1"));
        assert_eq!(
            Proxies::Auto.client(&HeaderMap::new(), ip("10.1.2.3")),
            ip("10.1.2.3")
        );
        assert_eq!(Proxies::Auto.client(&forwarded, None), None);

        let split = headers(&[
            ("x-forwarded-for", "192.0.2.1"),
            ("x-forwarded-for", "[2001:db8::7]:443"),
        ]);
        assert_eq!(Proxies::Count(1).client(&split, None), ip("2001:db8::7"));
        let ported = headers(&[("x-forwarded-for", "198.51.100.2:5000")]);
        assert_eq!(Proxies::Count(1).client(&ported, None), ip("198.51.100.2"));
        let junk = headers(&[("x-forwarded-for", "unknown")]);
        assert_eq!(
            Proxies::Count(1).client(&junk, ip("10.0.0.1")),
            ip("10.0.0.1")
        );
        let mapped = headers(&[("x-forwarded-for", "::ffff:198.51.100.2")]);
        assert_eq!(Proxies::Count(1).client(&mapped, None), ip("198.51.100.2"));
        assert_eq!(Proxies::parse("2"), Some(Proxies::Count(2)));
        assert_eq!(Proxies::parse("auto"), Some(Proxies::Auto));
        assert_eq!(Proxies::parse("all"), None);
    }
}
