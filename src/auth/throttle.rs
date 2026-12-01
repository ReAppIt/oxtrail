//! Limits on guessing: failed sign-ins lock a key out as django-axes does for PostHog, and sign-ups
//! and password changes are rate-limited as PostHog's REST framework throttles are.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// Keys a limiter remembers at most; past that, the stalest are forgotten first.
const MAX_KEYS: usize = 100_000;

/// The limits Oxtrail applies, PostHog's unless a test sets others.
pub struct Limits {
    /// Failed sign-ins per account and per client address (PostHog: `AXES_FAILURE_LIMIT`, cool-off).
    pub sign_in: Lockout,
    /// Sign-up attempts per client address, invitations included (`SignupAttemptIPThrottle`).
    pub sign_up: Rate,
    /// Password changes per user (`UserAuthenticationThrottle`).
    pub password_change: Rate,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            sign_in: Lockout::new(30, Duration::from_secs(10 * 60)),
            sign_up: Rate::new(10, Duration::from_secs(60 * 60)),
            password_change: Rate::new(5, Duration::from_secs(60)),
        }
    }
}

/// The key a client address is limited under: IPv6 by its /64, which one client usually holds.
pub fn address_key(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) => format!("ip:{ip}"),
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            format!(
                "ip:{:x}:{:x}:{:x}:{:x}::/64",
                segments[0], segments[1], segments[2], segments[3]
            )
        }
    }
}

/// Counts failures per key; `limit` of them, each within `cooloff` of the last, lock the key out
/// until `cooloff` after the last one.
pub struct Lockout {
    limit: u32,
    cooloff: Duration,
    failures: Mutex<HashMap<String, (u32, Instant)>>,
}

impl Lockout {
    pub fn new(limit: u32, cooloff: Duration) -> Self {
        Self {
            limit,
            cooloff,
            failures: Mutex::default(),
        }
    }

    pub fn cooloff(&self) -> Duration {
        self.cooloff
    }

    /// How long the most locked of `keys` stays locked, if any is.
    pub fn locked(&self, keys: &[String]) -> Option<Duration> {
        let now = Instant::now();
        let failures = self
            .failures
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        keys.iter()
            .filter_map(|key| failures.get(key))
            .filter(|(count, last)| *count >= self.limit && now - *last < self.cooloff)
            .map(|(_, last)| self.cooloff - (now - *last))
            .max()
    }

    /// Counts a failure against each of `keys`.
    pub fn fail(&self, keys: &[String]) {
        let now = Instant::now();
        let mut failures = self
            .failures
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if failures.len() + keys.len() > MAX_KEYS {
            failures.retain(|_, (_, last)| now - *last < self.cooloff);
            forget_stalest(&mut failures, keys.len(), |(_, last)| *last);
        }
        for key in keys {
            let entry = failures.entry(key.clone()).or_insert((0, now));
            if now - entry.1 >= self.cooloff {
                entry.0 = 0;
            }
            *entry = (entry.0.saturating_add(1), now);
        }
    }
}

/// At most `limit` requests per key in any `window`.
pub struct Rate {
    limit: usize,
    window: Duration,
    seen: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl Rate {
    pub fn new(limit: u32, window: Duration) -> Self {
        Self {
            limit: limit as usize,
            window,
            seen: Mutex::default(),
        }
    }

    /// Counts a request for `key`, or says how long until the next one is allowed.
    pub fn take(&self, key: &str) -> Result<(), Duration> {
        let now = Instant::now();
        let mut seen = self
            .seen
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !seen.contains_key(key) && seen.len() >= MAX_KEYS {
            seen.retain(|_, times| times.back().is_some_and(|last| now - *last < self.window));
            forget_stalest(&mut seen, 1, |times| times.back().copied().unwrap_or(now));
        }
        let times = seen.entry(key.to_owned()).or_default();
        while times
            .front()
            .is_some_and(|first| now - *first >= self.window)
        {
            times.pop_front();
        }
        if times.len() >= self.limit {
            let first = times.front().copied().unwrap_or(now);
            return Err(self.window - (now - first));
        }
        times.push_back(now);
        Ok(())
    }
}

/// Drops the entries used least recently until `room` more fit under [`MAX_KEYS`].
fn forget_stalest<V>(map: &mut HashMap<String, V>, room: usize, last: impl Fn(&V) -> Instant) {
    let excess = (map.len() + room).saturating_sub(MAX_KEYS);
    if excess == 0 {
        return;
    }
    let mut ages: Vec<(Instant, String)> = map
        .iter()
        .map(|(key, value)| (last(value), key.clone()))
        .collect();
    ages.sort_unstable();
    for (_, key) in ages.into_iter().take(excess) {
        map.remove(&key);
    }
}

/// Whole seconds, rounded up, as `Retry-After` and PostHog's messages give them.
pub fn seconds(wait: Duration) -> u64 {
    wait.as_secs() + u64::from(wait.subsec_nanos() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_lockout_lasts_its_cooloff_after_the_last_failure() {
        let lockout = Lockout::new(3, Duration::from_secs(600));
        let keys = ["ip:203.0.113.1".to_owned()];
        lockout.fail(&keys);
        lockout.fail(&keys);
        assert_eq!(lockout.locked(&keys), None);
        tokio::time::advance(Duration::from_secs(300)).await;
        lockout.fail(&keys);
        assert_eq!(lockout.locked(&keys), Some(Duration::from_secs(600)));
        tokio::time::advance(Duration::from_secs(599)).await;
        assert_eq!(lockout.locked(&keys), Some(Duration::from_secs(1)));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(lockout.locked(&keys), None);
        // Failures spaced further apart than the cool-off start over.
        lockout.fail(&keys);
        assert_eq!(lockout.locked(&keys), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_rate_allows_its_limit_in_any_window() {
        let rate = Rate::new(2, Duration::from_secs(60));
        assert_eq!(rate.take("a"), Ok(()));
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(rate.take("a"), Ok(()));
        assert_eq!(rate.take("a"), Err(Duration::from_secs(50)));
        assert_eq!(rate.take("b"), Ok(()));
        tokio::time::advance(Duration::from_secs(50)).await;
        assert_eq!(rate.take("a"), Ok(()));
    }

    #[test]
    fn ipv6_clients_are_limited_by_their_slash_64() {
        let one = address_key("2001:db8:1:2:aaaa::1".parse().unwrap());
        let other = address_key("2001:db8:1:2:bbbb::9".parse().unwrap());
        assert_eq!(one, other);
        assert_eq!(one, "ip:2001:db8:1:2::/64");
        assert_eq!(
            address_key("203.0.113.1".parse().unwrap()),
            "ip:203.0.113.1"
        );
        assert_eq!(seconds(Duration::from_millis(1_001)), 2);
    }

    #[test]
    fn the_stalest_keys_go_first_when_full() {
        let now = Instant::now();
        let mut map: HashMap<String, Instant> = (0..MAX_KEYS)
            .map(|i| (format!("k{i}"), now + Duration::from_secs(i as u64)))
            .collect();
        forget_stalest(&mut map, 2, |last| *last);
        assert_eq!(map.len(), MAX_KEYS - 2);
        assert!(!map.contains_key("k0") && !map.contains_key("k1") && map.contains_key("k2"));
    }
}
