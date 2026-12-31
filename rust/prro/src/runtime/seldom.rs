//! What any program of this computer or of the network can make the service write — a refused call —
//! is written once in a while, with the count of what was left out: nobody may fill the ledger or
//! the log's disk with it.

use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

/// One line per `K` in `every`. `K` is the kind of what is said, never what a caller sent: the map
/// keeps every kind it has met.
#[derive(Debug)]
pub struct Seldom<K> {
    every: Duration,
    said: HashMap<K, (Instant, u64)>,
}

impl<K: Eq + Hash> Seldom<K> {
    pub fn new(every: Duration) -> Self {
        Self {
            every,
            said: HashMap::new(),
        }
    }

    /// `Some(n)`: say it now, and that `n` more like it came since the last time it was said.
    /// `None`: it is counted, and not said.
    pub fn say(&mut self, kind: K, now: Instant) -> Option<u64> {
        let Some((at, left_out)) = self.said.get_mut(&kind) else {
            self.said.insert(kind, (now, 0));
            return Some(0);
        };
        if now.saturating_duration_since(*at) < self.every {
            *left_out += 1;
            return None;
        }
        *at = now;
        Some(std::mem::take(left_out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_is_said_once_in_a_while_with_the_count_of_the_rest() {
        let every = Duration::from_secs(60);
        let mut seldom = Seldom::new(every);
        let start = Instant::now();
        assert_eq!(seldom.say("no key", start), Some(0));
        for n in 0..1000 {
            let at = start + Duration::from_millis(n * 59);
            assert_eq!(seldom.say("no key", at), None, "{n}");
        }
        assert_eq!(seldom.say("wrong key", start), Some(0), "another kind");
        let almost = start + every - Duration::from_millis(1);
        assert_eq!(seldom.say("no key", almost), None);
        assert_eq!(seldom.say("no key", start + every), Some(1001));
        assert_eq!(seldom.say("no key", start + every), None, "a new minute");
        assert_eq!(seldom.say("no key", start + 2 * every), Some(1));
        assert_eq!(seldom.say("no key", start + 3 * every), Some(0));
    }
}
