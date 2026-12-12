//! Refusals answered to the client, counted in memory by (register, error code).
//!
//! The ONE hook the journal puts on a hot path: the ingress core calls [`record_refusal`] as
//! it answers a refusal — a mutex-guarded map increment, no I/O, no await, no database. The
//! journal loop and the telemetry loop each read the running totals ([`totals`]) and keep
//! their own last snapshot, so neither drains the other. The totals live for the process;
//! a restart starts them at zero (both readers start their snapshots at zero too).

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

/// The most (register, code) pairs kept; past it every new pair counts under
/// ("", [`OVERFLOW_CODE`]) — the codes are a closed set of our own, so this is a guard only.
pub const MAX_KEYS: usize = 1024;
pub const OVERFLOW_CODE: &str = "TALLY_OVERFLOW";

type Totals = BTreeMap<(String, String), u64>;

fn cell() -> &'static Mutex<Totals> {
    static CELL: OnceLock<Mutex<Totals>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Count one refusal of `fiscal_number`'s client with `error_code`. A code that is not a
/// token ([`super::safe_code`]) and the "still processing" answer (`IN_PROGRESS`, a retry
/// hint, not a refusal) are not counted.
pub fn record_refusal(fiscal_number: &str, error_code: &str) {
    if error_code == "IN_PROGRESS" {
        return;
    }
    let Some(code) = super::safe_code(error_code) else {
        return;
    };
    let fiscal_number = if fiscal_number.len() <= 16 {
        fiscal_number
    } else {
        ""
    };
    let mut map = cell()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (fiscal_number.to_string(), code.to_string());
    if map.len() >= MAX_KEYS && !map.contains_key(&key) {
        *map.entry((String::new(), OVERFLOW_CODE.to_string()))
            .or_insert(0) += 1;
        return;
    }
    *map.entry(key).or_insert(0) += 1;
}

/// The running totals since the process started.
pub fn totals() -> Totals {
    cell()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// What grew between `before` and `now`: (key, growth) for every key that grew.
pub fn growth(before: &Totals, now: &Totals) -> Vec<((String, String), u64)> {
    now.iter()
        .filter_map(|(k, v)| {
            let was = before.get(k).copied().unwrap_or(0);
            (*v > was).then(|| (k.clone(), v - was))
        })
        .collect()
}
