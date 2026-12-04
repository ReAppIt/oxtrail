//! Which runtime a `/flags` caller is, ported from PostHog's `rust/feature-flags`
//! (`handler/flags.rs`, `utils/user_agent.rs`; MIT), see THIRD_PARTY_NOTICES.md.

use axum::http::HeaderMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runtime {
    All,
    Client,
    Server,
}

impl Runtime {
    /// `client` or `server` in any case; anything else is `All`.
    pub fn parse(text: &str) -> Self {
        if text.eq_ignore_ascii_case("client") {
            Self::Client
        } else if text.eq_ignore_ascii_case("server") {
            Self::Server
        } else {
            Self::All
        }
    }
}

const SERVER_SDKS: [&str; 20] = [
    "python",
    "python-mcp",
    "rs-mcp",
    "go-mcp",
    "ruby-mcp",
    "ruby",
    "rails",
    "php",
    "laravel",
    "java",
    "go",
    "node",
    "node-mcp",
    "edge",
    "convex",
    "dotnet",
    "aspnetcore",
    "elixir",
    "rs",
    "server",
];
const CLIENT_SDKS: [&str; 10] = [
    "js",
    "android",
    "ios",
    "react-native",
    "flutter",
    "kmp",
    "unity",
    "godot",
    "unreal",
    "electron",
];

/// The caller's runtime: the request's own `evaluation_runtime`, else its User-Agent, else browser headers.
pub fn detect(explicit: Option<Runtime>, headers: &HeaderMap) -> Option<Runtime> {
    if explicit.is_some() {
        return explicit;
    }
    let user_agent = headers
        .get("user-agent")
        .and_then(|value| value.to_str().ok());
    if let Some(runtime) = user_agent.and_then(from_user_agent) {
        return Some(runtime);
    }
    ["origin", "referer", "sec-fetch-mode", "sec-fetch-site"]
        .iter()
        .any(|name| headers.contains_key(*name))
        .then_some(Runtime::Client)
}

fn from_user_agent(user_agent: &str) -> Option<Runtime> {
    if let Some(rest) = user_agent.strip_prefix("posthog-") {
        if rest
            .strip_prefix("ruby")
            .and_then(|version| version.chars().next())
            .is_some_and(|first| first.is_ascii_digit())
        {
            return Some(Runtime::Server);
        }
        let (name, version) = rest.split_once('/')?;
        let version = version.split_whitespace().next().unwrap_or(version);
        if name.is_empty() || version.is_empty() {
            return None;
        }
        return if SERVER_SDKS.contains(&name) {
            Some(Runtime::Server)
        } else if CLIENT_SDKS.contains(&name) {
            Some(Runtime::Client)
        } else {
            None
        };
    }
    let browser = ["Mozilla/", "Chrome/", "Safari/", "Firefox/", "Edge/"]
        .iter()
        .any(|marker| user_agent.contains(marker));
    if browser {
        Some(Runtime::Client)
    } else if user_agent.contains("python-requests/") || user_agent.contains("curl/") {
        Some(Runtime::Server)
    } else {
        None
    }
}

/// Whether a caller of runtime `caller` must not see a flag with `flag` runtime.
pub fn excludes(caller: Option<Runtime>, flag: Option<&str>) -> bool {
    match (caller, flag.map(Runtime::parse)) {
        (Some(Runtime::All), _) | (_, None | Some(Runtime::All)) => false,
        (Some(caller), Some(flag)) => caller != flag,
        (None, Some(_)) => true,
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn with(name: &'static str, value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(name, HeaderValue::from_static(value));
        headers
    }

    #[test]
    fn user_agents_name_the_runtime() {
        // PostHog `utils/user_agent.rs` tests.
        let cases = [
            ("posthog-node/5.8.0", Some(Runtime::Server)),
            ("posthog-python/6.0.0 (Linux)", Some(Runtime::Server)),
            ("posthog-ruby2.5.0", Some(Runtime::Server)),
            ("posthog-js/1.456.2", Some(Runtime::Client)),
            ("posthog-android/4.2.2", Some(Runtime::Client)),
            ("posthog-electron/1.0.0", Some(Runtime::Client)),
            ("posthog-unknown/1.0.0", None),
            ("posthog-node/", None),
            ("Mozilla/5.0 (Macintosh)", Some(Runtime::Client)),
            ("curl/8.7.1", Some(Runtime::Server)),
            ("python-requests/2.32", Some(Runtime::Server)),
            ("okhttp/4.12.0", None),
        ];
        for (user_agent, runtime) in cases {
            assert_eq!(
                detect(None, &with("user-agent", user_agent)),
                runtime,
                "{user_agent}"
            );
        }
    }

    #[test]
    fn explicit_runtime_wins_then_browser_headers() {
        let node = with("user-agent", "posthog-node/5.8.0");
        assert_eq!(detect(Some(Runtime::Client), &node), Some(Runtime::Client));
        assert_eq!(
            detect(None, &with("origin", "https://example.com")),
            Some(Runtime::Client)
        );
        assert_eq!(
            detect(None, &with("sec-fetch-mode", "cors")),
            Some(Runtime::Client)
        );
        assert_eq!(detect(None, &HeaderMap::new()), None);
        assert_eq!(Runtime::parse("SERVER"), Runtime::Server);
        assert_eq!(Runtime::parse("both"), Runtime::All);
    }

    #[test]
    fn exclusion_follows_posthog() {
        assert!(!excludes(Some(Runtime::All), Some("server")));
        assert!(!excludes(Some(Runtime::Client), None));
        assert!(!excludes(None, Some("all")));
        assert!(excludes(Some(Runtime::Client), Some("server")));
        assert!(!excludes(Some(Runtime::Server), Some("SERVER")));
        assert!(excludes(None, Some("client")));
    }
}
