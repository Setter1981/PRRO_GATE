//! What a sender may ask. Anyone may ask (a licence is useless to a stranger), so what is bounded
//! is how often, and how many new registers — trials — one address may begin in a day. All of it
//! is in memory: the sender's address is used here and written nowhere.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Mutex;

use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};

use crate::state::AppState;

/// A gateway asks at its start, once a day and on demand.
pub const CHECKS_PER_INSTALL_PER_HOUR: u32 = 30;
/// Several gateways (and the sign-in page) may share one address.
pub const REQUESTS_PER_ADDRESS_PER_HOUR: u32 = 600;
/// Registers never seen before, and known ones that another installation asks about. Every sender
/// whose address is not known shares one allowance.
pub const NEW_REGISTERS_PER_ADDRESS_PER_DAY: u32 = 100;
/// Over so many keys the idle ones are forgotten, no more often than once a minute: in a flood
/// none is idle, and every request would go through them all for nothing.
const MANY_KEYS: usize = 50_000;
const PRUNE_EVERY: Duration = Duration::minutes(1);

/// What each key has left, since when; and the time of the last look for idle keys.
type Left<K> = (HashMap<K, (f64, DateTime<Utc>)>, Option<DateTime<Utc>>);

/// `allowed` per `window` for each key: a bucket that starts full and refills evenly.
pub struct Buckets<K> {
    allowed: f64,
    window: Duration,
    map: Mutex<Left<K>>,
}

impl<K: Eq + Hash> Buckets<K> {
    fn new(allowed: u32, window: Duration) -> Self {
        Self {
            allowed: f64::from(allowed),
            window,
            map: Mutex::new((HashMap::new(), None)),
        }
    }

    /// One more for `key` — `false` when its bucket is empty.
    pub fn take(&self, key: K, now: DateTime<Utc>) -> bool {
        let refill = |at: DateTime<Utc>| {
            (now - at).num_milliseconds().max(0) as f64 / self.window.num_milliseconds() as f64
                * self.allowed
        };
        let mut guard = self.map.lock().unwrap();
        let (map, pruned) = &mut *guard;
        if map.len() > MANY_KEYS && pruned.is_none_or(|at| (now - at).abs() >= PRUNE_EVERY) {
            *pruned = Some(now);
            // Forget full (idle) buckets rather than grow without bound.
            map.retain(|_, (tokens, at)| *tokens + refill(*at) < self.allowed);
        }
        let (tokens, at) = map.entry(key).or_insert((self.allowed, now));
        *tokens = (*tokens + refill(*at)).min(self.allowed);
        *at = now.max(*at);
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

pub struct Limits {
    pub installs: Buckets<String>,
    /// `None`: every sender whose address is not known, together (here and below).
    pub addresses: Buckets<Option<IpAddr>>,
    pub new_registers: Buckets<Option<IpAddr>>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            installs: Buckets::new(CHECKS_PER_INSTALL_PER_HOUR, Duration::hours(1)),
            addresses: Buckets::new(REQUESTS_PER_ADDRESS_PER_HOUR, Duration::hours(1)),
            new_registers: Buckets::new(NEW_REGISTERS_PER_ADDRESS_PER_DAY, Duration::days(1)),
        }
    }
}

/// One address of the limits: an IPv6 sender has a whole /64 of them, which counts as one.
fn one_sender(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

/// The sender's address: the direct peer, or — when that is the local web server and the config
/// trusts it — the one header the config names, and no other (the sender may have written those).
/// Of a list, its last entry: the web server's own. `None` — not known: the named header is
/// missing or is no address.
pub fn sender(st: &AppState, peer: Option<SocketAddr>, headers: &HeaderMap) -> Option<IpAddr> {
    let peer = peer.map(|p| p.ip());
    match &st.cfg.client_ip_header {
        Some(named)
            if st.cfg.trust_proxy_headers
                && peer.is_none_or(|ip| ip.to_canonical().is_loopback()) =>
        {
            headers
                .get_all(named)
                .iter()
                .next_back()
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit(',').next())
                .and_then(|v| v.trim().parse().ok())
                .map(one_sender)
        }
        _ => peer.map(one_sender),
    }
}

/// One request from this address; the senders whose address is not known share one allowance.
pub fn address_allowed(st: &AppState, ip: Option<IpAddr>) -> bool {
    st.limits.addresses.take(ip, st.now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bucket_empties_and_refills_evenly() {
        let b = Buckets::new(4, Duration::hours(1));
        let now: DateTime<Utc> = "2027-03-10T12:00:00Z".parse().unwrap();
        for _ in 0..4 {
            assert!(b.take("a", now));
        }
        assert!(!b.take("a", now));
        assert!(b.take("b", now), "another key has its own");
        assert!(!b.take("a", now + Duration::minutes(14)));
        assert!(b.take("a", now + Duration::minutes(16)));
        assert!(!b.take("a", now + Duration::minutes(16)));
        // The clock set back gives nothing.
        assert!(!b.take("a", now - Duration::hours(5)));
    }

    /// The idle keys are looked for once a minute, and forgotten then.
    #[test]
    fn idle_keys_are_forgotten_at_most_once_a_minute() {
        let b = Buckets::new(1, Duration::seconds(30));
        let t0: DateTime<Utc> = "2027-03-10T12:00:00Z".parse().unwrap();
        let keys = || b.map.lock().unwrap().0.len();
        for key in 0..=MANY_KEYS {
            b.take(key, t0);
        }
        // The first look finds none idle; half a minute later all are, and nobody looks.
        b.take(MANY_KEYS + 1, t0);
        b.take(MANY_KEYS + 2, t0 + Duration::seconds(59));
        assert_eq!(keys(), MANY_KEYS + 3, "looked for within the minute");
        b.take(MANY_KEYS + 3, t0 + Duration::seconds(60));
        assert_eq!(keys(), 2, "the one of a second ago, and the new one");
    }

    #[test]
    fn an_ipv6_network_is_one_sender() {
        let ip = |s: &str| one_sender(s.parse().unwrap());
        assert_eq!(ip("2001:db8:1:2::1"), ip("2001:db8:1:2:ffff::9"));
        assert_ne!(ip("2001:db8:1:2::1"), ip("2001:db8:1:3::1"));
        assert_eq!(ip("::ffff:192.0.2.1"), ip("192.0.2.1"));
        assert_ne!(ip("192.0.2.1"), ip("192.0.2.2"));
    }
}
