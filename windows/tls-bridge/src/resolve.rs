//! Where the test server is. Its name is resolved WHEN A CONNECTION NEEDS IT, not once at start:
//! a service starts with Windows, before the network is up, and must serve as soon as DNS
//! answers.
//!
//! * **Without the hosts file.** On Windows the name is asked of DNS directly with `DnsQuery_W`
//!   and `DNS_QUERY_NO_HOSTS_FILE` (and `DNS_QUERY_BYPASS_CACHE`: the resolver cache holds the
//!   hosts file's entries too) — see `windows::dns`. The hosts line that sends the name
//!   to this computer is for the clients; the bridge itself never reads it, so the order "hosts
//!   off → bridge → hosts on" is not needed. Elsewhere (development, tests) the system resolver.
//! * **Never this computer.** Whatever answered, an address that reaches this computer —
//!   loopback, unspecified, link-local, or one of its own interfaces — is never used as the
//!   upstream: the bridge would connect to itself (the danger the old start-up refusal was
//!   for). It is dropped and the journal says why ([`refusal`]). Off Windows this guard is the
//!   only check too: a hosts line there makes the name resolve to 127.0.0.1, which is refused.
//! * **A short cache.** An answer is used for [`Timing::fresh_for`]; then the next connection
//!   asks again. When DNS fails, the last good answer is kept (and asked again after
//!   [`Timing::retry_after`]); with no good answer yet, the connection is closed with a journal
//!   line and the next one asks again. One question at a time: connections arriving meanwhile
//!   wait for its answer.
//! * **The address is not trusted.** In `bridge` mode the test server's certificate is verified
//!   for its NAME against this computer's trust store, so a wrong address cannot impersonate it.

use std::net::{IpAddr, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::log::Log;
use crate::scope::UPSTREAM_NAME;

/// Asks for the test server's addresses (the name is fixed inside: [`UPSTREAM_NAME`]). Blocking.
pub type Lookup = Arc<dyn Fn() -> Result<Vec<IpAddr>, String> + Send + Sync>;
/// `None`: the address may be the upstream; `Some(why)`: never.
pub type Check = fn(IpAddr) -> Option<String>;

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// How long a good answer is used before the next connection asks again.
    pub fresh_for: Duration,
    /// After a failed question, while the last good answer is kept, how long before asking
    /// again.
    pub retry_after: Duration,
    /// The longest one question is waited for.
    pub timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            fresh_for: Duration::from_secs(300),
            retry_after: Duration::from_secs(30),
            timeout: Duration::from_secs(10),
        }
    }
}

/// Why an address is never used as the upstream, or `None` if it may be.
pub fn refusal(ip: IpAddr) -> Option<String> {
    refusal_with(ip, is_own_address)
}

/// [`refusal`] with the "one of this computer's own addresses" test given (the tests' seam).
pub fn refusal_with(ip: IpAddr, own: impl Fn(IpAddr) -> bool) -> Option<String> {
    let ip = ip.to_canonical();
    let why = match ip {
        _ if ip.is_loopback() => "loopback: this computer",
        _ if ip.is_unspecified() => "unspecified: reaches this computer",
        _ if ip.is_multicast() => "multicast: not a server",
        IpAddr::V4(v4) if v4.is_broadcast() => "broadcast: not a server",
        IpAddr::V4(v4) if v4.is_link_local() => "link-local",
        IpAddr::V6(v6) if v6.is_unicast_link_local() => "link-local",
        _ if own(ip) => "an address of this computer",
        _ => return None,
    };
    Some(why.to_owned())
}

/// Can a socket be bound to it here? Then it is one of this computer's own addresses.
pub fn is_own_address(ip: IpAddr) -> bool {
    UdpSocket::bind((ip, 0)).is_ok()
}

/// What a DNS answer leaves for the upstream: no duplicates, IPv4 first (in the answer's order),
/// the refused ones out (and why, for the journal). Nothing left is an error.
pub fn usable(answer: Vec<IpAddr>, check: Check) -> Result<(Vec<IpAddr>, Vec<String>), String> {
    if answer.is_empty() {
        return Err(format!("DNS gave no address for {UPSTREAM_NAME}"));
    }
    let mut kept: Vec<IpAddr> = Vec::new();
    let mut refused = Vec::new();
    for ip in answer {
        match check(ip) {
            Some(why) => refused.push(format!("{ip} ({why})")),
            None if !kept.contains(&ip) => kept.push(ip),
            None => {}
        }
    }
    if kept.is_empty() {
        return Err(format!(
            "{UPSTREAM_NAME} resolves only to {} - never used as the upstream",
            refused.join(", ")
        ));
    }
    kept.sort_by_key(|ip| ip.is_ipv6()); // stable: the answer's order within each family
    Ok((kept, refused))
}

/// This platform's question: DNS without the hosts file on Windows.
#[cfg(windows)]
pub fn platform_lookup() -> (Lookup, &'static str) {
    (
        Arc::new(|| crate::windows::dns::lookup(UPSTREAM_NAME)),
        "DNS, the hosts file not consulted",
    )
}

/// This platform's question: the system resolver (development and tests).
#[cfg(not(windows))]
pub fn platform_lookup() -> (Lookup, &'static str) {
    (Arc::new(system_lookup), "system resolver")
}

#[cfg(not(windows))]
fn system_lookup() -> Result<Vec<IpAddr>, String> {
    use std::net::ToSocketAddrs;
    (UPSTREAM_NAME, 0)
        .to_socket_addrs()
        .map(|addresses| addresses.map(|a| a.ip()).collect())
        .map_err(|e| format!("cannot resolve {UPSTREAM_NAME}: {e}"))
}

struct Good {
    addresses: Vec<IpAddr>,
    at: Instant,
}

#[derive(Default)]
struct State {
    good: Option<Good>,
    /// When the last question failed (cleared by a good answer).
    failed_at: Option<Instant>,
    /// Why it failed — also what was last written to the journal, so a failure that repeats is
    /// written once.
    failure: Option<String>,
}

impl State {
    fn current(&self) -> Result<Vec<IpAddr>, String> {
        match (&self.good, &self.failure) {
            (Some(good), _) => Ok(good.addresses.clone()),
            (None, Some(why)) => Err(why.clone()),
            (None, None) => Err(format!("{UPSTREAM_NAME} not resolved yet")),
        }
    }
}

pub struct Resolver {
    lookup: Lookup,
    check: Check,
    /// For the journal: how the name is resolved.
    how: &'static str,
    timing: Timing,
    /// Questions asked so far (lets a connection that waited see that one was just answered).
    asked: AtomicU64,
    state: tokio::sync::Mutex<State>,
}

impl Resolver {
    pub fn new(lookup: Lookup, check: Check, how: &'static str, timing: Timing) -> Self {
        Self {
            lookup,
            check,
            how,
            timing,
            asked: AtomicU64::new(0),
            state: tokio::sync::Mutex::new(State::default()),
        }
    }

    /// The real one: this platform's question, the [`refusal`] guard, the default timing.
    pub fn real() -> Self {
        let (lookup, how) = platform_lookup();
        Self::new(lookup, refusal, how, Timing::default())
    }

    pub fn how(&self) -> &'static str {
        self.how
    }

    pub fn timing(&self) -> Timing {
        self.timing
    }

    /// The test server's addresses now: the cached answer while fresh, else a new question;
    /// the last good answer when the question fails; an error (the reason) when there has never
    /// been a good one. Changes and failures are written to the journal (a failure that repeats,
    /// once).
    pub async fn addresses(&self, log: &Log) -> Result<Vec<IpAddr>, String> {
        let seen = self.asked.load(Ordering::SeqCst);
        let mut state = self.state.lock().await;
        if self.asked.load(Ordering::SeqCst) != seen {
            // Asked and answered while this connection waited: that answer is the freshest.
            return state.current();
        }
        let now = Instant::now();
        if let Some(good) = &state.good {
            let fresh = now.saturating_duration_since(good.at) < self.timing.fresh_for;
            let resting = state
                .failed_at
                .is_some_and(|at| now.saturating_duration_since(at) < self.timing.retry_after);
            if fresh || resting {
                return Ok(good.addresses.clone());
            }
        }
        self.asked.fetch_add(1, Ordering::SeqCst);
        match self.ask().await {
            Ok((addresses, refused)) => {
                let changed = state.good.as_ref().map(|g| &g.addresses) != Some(&addresses);
                if changed || state.failure.is_some() {
                    let refused = if refused.is_empty() {
                        String::new()
                    } else {
                        format!("; refused: {}", refused.join(", "))
                    };
                    log.line(&format!(
                        "upstream {UPSTREAM_NAME} -> {} ({}){refused}",
                        list(&addresses),
                        self.how
                    ));
                }
                state.good = Some(Good {
                    addresses: addresses.clone(),
                    at: now,
                });
                state.failed_at = None;
                state.failure = None;
                Ok(addresses)
            }
            Err(why) => {
                let repeated = state.failure.as_deref() == Some(why.as_str());
                state.failed_at = Some(now);
                state.failure = Some(why.clone());
                match &state.good {
                    Some(good) => {
                        if !repeated {
                            log.line(&format!(
                                "upstream {UPSTREAM_NAME}: {why}; keeping {} (answered {}s ago), \
                                 asking again in {}s",
                                list(&good.addresses),
                                now.saturating_duration_since(good.at).as_secs(),
                                self.timing.retry_after.as_secs()
                            ));
                        }
                        Ok(good.addresses.clone())
                    }
                    None => {
                        if !repeated {
                            log.line(&format!(
                                "upstream {UPSTREAM_NAME}: no address yet ({why}); a connection \
                                 now is closed, the next one asks again"
                            ));
                        }
                        Err(why)
                    }
                }
            }
        }
    }

    async fn ask(&self) -> Result<(Vec<IpAddr>, Vec<String>), String> {
        let lookup = Arc::clone(&self.lookup);
        let within = self.timing.timeout;
        let answer =
            match tokio::time::timeout(within, tokio::task::spawn_blocking(move || lookup())).await
            {
                Err(_) => return Err(format!("no DNS answer within {:.1}s", within.as_secs_f64())),
                Ok(Err(e)) => return Err(format!("the DNS question failed: {e}")),
                Ok(Ok(answer)) => answer?,
            };
        usable(answer, self.check)
    }
}

fn list(addresses: &[IpAddr]) -> String {
    addresses
        .iter()
        .map(IpAddr::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn addresses_of_this_computer_are_refused() {
        let none = |_: IpAddr| false;
        for (local, why) in [
            ("127.0.0.1", "loopback"),
            ("127.3.2.1", "loopback"),
            ("::1", "loopback"),
            ("::ffff:127.0.0.1", "loopback"),
            ("0.0.0.0", "unspecified"),
            ("::", "unspecified"),
            ("169.254.10.20", "link-local"),
            ("fe80::1", "link-local"),
            ("224.0.0.251", "multicast"),
            ("255.255.255.255", "broadcast"),
        ] {
            let refused = refusal_with(ip(local), none);
            assert!(
                refused.as_deref().is_some_and(|r| r.contains(why)),
                "{local}: {refused:?}"
            );
        }
        // One of this computer's own interface addresses.
        let own = |candidate: IpAddr| candidate == ip("192.168.1.10");
        assert_eq!(
            refusal_with(ip("192.168.1.10"), own).as_deref(),
            Some("an address of this computer")
        );
        for remote in ["192.0.2.7", "2001:db8::7", "203.0.113.9"] {
            assert_eq!(refusal_with(ip(remote), own), None, "{remote}");
        }
    }

    #[test]
    fn an_address_that_can_be_bound_here_is_this_computers() {
        assert!(is_own_address(ip("127.0.0.1")));
        // TEST-NET-1 (RFC 5737) is never assigned to an interface.
        assert!(!is_own_address(ip("192.0.2.7")));
        assert_eq!(refusal(ip("192.0.2.7")), None);
    }

    #[test]
    fn an_answer_keeps_what_may_be_the_upstream_ipv4_first() {
        let (kept, refused) = usable(
            vec![
                ip("2001:db8::7"),
                ip("127.0.0.1"),
                ip("192.0.2.7"),
                ip("192.0.2.7"),
                ip("192.0.2.8"),
            ],
            refusal,
        )
        .unwrap();
        assert_eq!(kept, [ip("192.0.2.7"), ip("192.0.2.8"), ip("2001:db8::7")]);
        assert_eq!(refused, ["127.0.0.1 (loopback: this computer)"]);
        let only_local = usable(vec![ip("127.0.0.1"), ip("::1")], refusal).unwrap_err();
        assert!(
            only_local.contains("resolves only to 127.0.0.1"),
            "{only_local}"
        );
        assert!(usable(Vec::new(), refusal).is_err());
    }

    /// A lookup that answers from a script (the last answer repeats) and counts the questions.
    fn scripted(
        answers: Vec<Result<Vec<IpAddr>, String>>,
    ) -> (
        Lookup,
        Arc<AtomicUsize>,
        Arc<Mutex<VecDeque<Result<Vec<IpAddr>, String>>>>,
    ) {
        let asked = Arc::new(AtomicUsize::new(0));
        let script = Arc::new(Mutex::new(VecDeque::from(answers)));
        let (count, queue) = (Arc::clone(&asked), Arc::clone(&script));
        let lookup: Lookup = Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            let mut queue = queue.lock().unwrap();
            if queue.len() > 1 {
                queue.pop_front().unwrap()
            } else {
                queue.front().cloned().unwrap()
            }
        });
        (lookup, asked, script)
    }

    fn quick() -> Timing {
        Timing {
            fresh_for: Duration::from_millis(300),
            retry_after: Duration::from_millis(300),
            timeout: Duration::from_secs(5),
        }
    }

    fn drain(lines: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> Vec<String> {
        let mut seen = Vec::new();
        while let Ok(line) = lines.try_recv() {
            seen.push(line);
        }
        seen
    }

    #[tokio::test]
    async fn a_good_answer_is_kept_while_fresh_then_asked_again() {
        let (lookup, asked, _) =
            scripted(vec![Ok(vec![ip("192.0.2.7")]), Ok(vec![ip("192.0.2.8")])]);
        let resolver = Resolver::new(lookup, refusal, "test", quick());
        let (log, mut lines) = Log::capturing();
        assert_eq!(resolver.addresses(&log).await.unwrap(), [ip("192.0.2.7")]);
        assert_eq!(resolver.addresses(&log).await.unwrap(), [ip("192.0.2.7")]);
        assert_eq!(asked.load(Ordering::SeqCst), 1, "asked again while fresh");
        let said = drain(&mut lines);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].ends_with(" upstream cabinet.tax.gov.ua -> 192.0.2.7 (test)"),
            "{said:?}"
        );

        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(resolver.addresses(&log).await.unwrap(), [ip("192.0.2.8")]);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        let said = drain(&mut lines);
        assert!(said[0].ends_with(" -> 192.0.2.8 (test)"), "{said:?}");
    }

    #[tokio::test]
    async fn when_dns_fails_the_last_good_answer_is_kept() {
        let (lookup, asked, _) = scripted(vec![
            Ok(vec![ip("192.0.2.7")]),
            Err("network down".to_owned()),
        ]);
        let resolver = Resolver::new(lookup, refusal, "test", quick());
        let (log, mut lines) = Log::capturing();
        resolver.addresses(&log).await.unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        // Stale: asked again, failed, the last good one served.
        assert_eq!(resolver.addresses(&log).await.unwrap(), [ip("192.0.2.7")]);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        // Within the retry pause: not asked again.
        assert_eq!(resolver.addresses(&log).await.unwrap(), [ip("192.0.2.7")]);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(resolver.addresses(&log).await.unwrap(), [ip("192.0.2.7")]);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        let said = drain(&mut lines);
        let failures: Vec<&String> = said.iter().filter(|l| l.contains("network down")).collect();
        assert_eq!(
            failures.len(),
            1,
            "a repeated failure is written once: {said:?}"
        );
        assert!(
            failures[0].contains("keeping 192.0.2.7 (answered "),
            "{said:?}"
        );
    }

    #[tokio::test]
    async fn with_no_good_answer_yet_every_connection_asks_until_dns_answers() {
        let (lookup, asked, script) = scripted(vec![Err("network down".to_owned())]);
        let resolver = Resolver::new(lookup, refusal, "test", quick());
        let (log, mut lines) = Log::capturing();
        for n in 1..=3 {
            let why = resolver.addresses(&log).await.unwrap_err();
            assert_eq!(why, "network down");
            assert_eq!(asked.load(Ordering::SeqCst), n, "not asked again at once");
        }
        let said = drain(&mut lines);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("no address yet (network down)"),
            "{said:?}"
        );
        *script.lock().unwrap() = VecDeque::from([Ok(vec![ip("192.0.2.7")])]);
        assert_eq!(resolver.addresses(&log).await.unwrap(), [ip("192.0.2.7")]);
        assert!(drain(&mut lines)[0].ends_with(" -> 192.0.2.7 (test)"));
    }

    #[tokio::test]
    async fn an_answer_of_this_computer_only_is_no_address() {
        let (lookup, _, _) = scripted(vec![Ok(vec![ip("127.0.0.1")])]);
        let resolver = Resolver::new(lookup, refusal, "test", quick());
        let (log, mut lines) = Log::capturing();
        let why = resolver.addresses(&log).await.unwrap_err();
        assert!(
            why.contains("resolves only to 127.0.0.1 (loopback: this computer) - never used"),
            "{why}"
        );
        assert!(drain(&mut lines)[0].contains("no address yet (cabinet.tax.gov.ua resolves only"));
    }

    #[tokio::test]
    async fn a_question_that_hangs_is_given_up_in_time() {
        let lookup: Lookup = Arc::new(|| {
            std::thread::sleep(Duration::from_secs(1));
            Ok(vec![ip("192.0.2.7")])
        });
        let timing = Timing {
            timeout: Duration::from_millis(200),
            ..quick()
        };
        let resolver = Resolver::new(lookup, refusal, "test", timing);
        let (log, _lines) = Log::capturing();
        let started = Instant::now();
        let why = resolver.addresses(&log).await.unwrap_err();
        assert_eq!(why, "no DNS answer within 0.2s");
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
