//! Health roll-up (green / yellow / red) per register and per installation, and version order.

use std::cmp::Ordering;

use prro_telemetry_contract::{Register, Report};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Health {
    Green,
    Yellow,
    Red,
}

impl Health {
    pub fn as_str(self) -> &'static str {
        match self {
            Health::Green => "green",
            Health::Yellow => "yellow",
            Health::Red => "red",
        }
    }
}

struct Roll {
    level: Health,
    reasons: Vec<String>,
}

impl Roll {
    fn new() -> Self {
        Self {
            level: Health::Green,
            reasons: Vec::new(),
        }
    }
    fn add(&mut self, level: Health, why: String) {
        self.level = self.level.max(level);
        self.reasons.push(why);
    }
}

const HOUR: u64 = 3600;

/// A PC clock off by more than this (ms) makes the installation yellow. Two minutes: far past
/// what a pulse's travel time (under 5 s) or the gateway's own reading can add, near enough
/// to matter for receipt times and the offline limits counted on that clock.
pub const CLOCK_YELLOW_MS: u64 = 120_000;

/// A document resting in a non-final state longer than this (s) makes its register yellow.
pub const DOC_YELLOW_SECS: u64 = 600;

/// `-328_000` → `відстає на 5 хв 28 с`; `121_000` → `поспішає на 2 хв 1 с`.
pub fn clock_words(ms: i64) -> String {
    format!(
        "{} на {}",
        if ms < 0 {
            "відстає"
        } else {
            "поспішає"
        },
        secs_uk(ms.unsigned_abs())
    )
}

/// `328_000` → `5 хв 28 с`; `14_400_000` → `4 год 0 хв`.
fn secs_uk(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{} год {} хв", s / 3600, s % 3600 / 60)
    } else if s >= 60 {
        format!("{} хв {} с", s / 60, s % 60)
    } else {
        format!("{s} с")
    }
}

/// The stored health of a register that never opened a shift on its gateway: listed, never
/// used — not judged, not green, not counted in its installation's health.
pub const UNUSED: &str = "unused";

/// Whether the register has worked: a shift was opened on it, or its gateway does not say
/// (an older sender — judged as before).
pub fn register_used(r: &Register) -> bool {
    r.shift_ever_opened != Some(false)
}

/// The node modes the gateway reports; any other value is "no data".
const NODE_MODES: [&str; 7] = [
    "ONLINE",
    "GOING_OFFLINE",
    "OFFLINE",
    "GOING_ONLINE",
    "BLOCKED",
    "STOP_MODE",
    "CRYPTO_DEGRADED",
];

/// The shift states the gateway reports; any other value (`UNKNOWN`: no node state) is "no
/// data".
const SHIFT_STATES: [&str; 9] = [
    "CREATED",
    "OPENING",
    "OPENED_LOCAL_PENDING_DRAIN",
    "OPENED",
    "CLOSING_LOCAL_PENDING_DRAIN",
    "CLOSING",
    "CLOSED",
    "REQUIRES_MANUAL_RECONCILIATION",
    "ERROR",
];

/// What is wrong with a register. Green is earned: on a register that has worked
/// ([`register_used`]), a state that is not known and a key without an end date are yellow
/// «немає даних».
pub fn register_health(r: &Register) -> (Health, Vec<String>) {
    let mut h = Roll::new();
    let mode = r.node_mode.to_ascii_uppercase();
    // Final: nothing else of the register can be put right, so nothing else is judged.
    if mode == "DEREGISTERED" {
        h.add(Health::Red, "касу знято з обліку в ДПС".into());
        return (h.level, h.reasons);
    }
    match mode.as_str() {
        "STOP_MODE" | "BLOCKED" => h.add(Health::Red, format!("каса зупинена ({mode})")),
        "CRYPTO_DEGRADED" => h.add(Health::Yellow, "підпис недоступний".into()),
        "OFFLINE" | "GOING_OFFLINE" | "GOING_ONLINE" => {
            h.add(Health::Yellow, format!("офлайн ({mode})"))
        }
        _ => {}
    }
    let shift = r.shift_state.to_ascii_uppercase().replace('_', "");
    if shift.contains("MANUAL") || shift == "ERROR" {
        h.add(Health::Red, format!("зміна: {}", r.shift_state));
    }
    if r.held_documents > 0 {
        h.add(
            Health::Yellow,
            format!("утримано документів: {}", r.held_documents),
        );
    }
    match r.oldest_non_terminal_age_s {
        Some(a) if a > HOUR => h.add(Health::Red, format!("документ без фіналу {} хв", a / 60)),
        Some(a) if a > DOC_YELLOW_SECS => {
            h.add(Health::Yellow, format!("документ без фіналу {} хв", a / 60))
        }
        _ => {}
    }
    let off = r.offline_seconds_this_month;
    if off >= 160 * HOUR {
        h.add(
            Health::Red,
            format!("офлайн цього місяця {} год із 168", off / HOUR),
        );
    } else if off >= 140 * HOUR {
        h.add(
            Health::Yellow,
            format!("офлайн цього місяця {} год із 168", off / HOUR),
        );
    }
    // A register gets its offline codes once it works (a shift opened): before that, few codes
    // say nothing. A gateway that does not say whether it worked is judged as before.
    let worked = register_used(r);
    if worked {
        let none = |s: &str| if s.trim().is_empty() { "—" } else { s }.to_string();
        if !NODE_MODES.contains(&mode.as_str()) {
            h.add(
                Health::Yellow,
                format!("немає даних: стан вузла {}", none(&r.node_mode)),
            );
        }
        if !SHIFT_STATES.contains(&r.shift_state.trim().to_ascii_uppercase().as_str()) {
            h.add(
                Health::Yellow,
                format!("немає даних: стан зміни {}", none(&r.shift_state)),
            );
        }
        if r.key_expires_in_days.is_none() {
            h.add(Health::Yellow, "немає даних: строк дії ключа".into());
        }
    }
    if r.free_offline_codes == 0 && mode == "OFFLINE" {
        h.add(Health::Red, "офлайн без вільних кодів".into());
    } else if r.free_offline_codes < 10 && worked {
        h.add(
            Health::Yellow,
            format!("мало офлайн-кодів: {}", r.free_offline_codes),
        );
    }
    match r.key_expires_in_days {
        Some(d) if d <= 3 => h.add(Health::Red, format!("ключ спливає за {d} дн")),
        Some(d) if d <= 14 => h.add(Health::Yellow, format!("ключ спливає за {d} дн")),
        _ => {}
    }
    (h.level, h.reasons)
}

/// The installation: the worst register plus its own figures. The clock: the gateway's own
/// reading against the tax service (`pc_clock`) when the report has one, else the newest
/// pulse's ([`crate::store::pulse_clock_skew_ms`]).
pub fn install_health(
    report: &Report,
    registers: &[Health],
    pulse_clock_skew_ms: Option<i64>,
) -> (Health, Vec<String>) {
    let mut h = Roll::new();
    if let Some(worst) = registers.iter().copied().max() {
        if worst > Health::Green {
            h.add(worst, format!("каси: {}", worst.as_str()));
        }
    }
    match (&report.pc_clock, pulse_clock_skew_ms) {
        (Some(c), _) => {
            if c.skew_ms.unsigned_abs() > CLOCK_YELLOW_MS {
                h.add(
                    Health::Yellow,
                    format!("годинник ПК зсунутий на {} с", c.skew_ms / 1000),
                );
            }
        }
        (None, Some(ms)) if ms.unsigned_abs() > CLOCK_YELLOW_MS => h.add(
            Health::Yellow,
            format!("годинник ПК {} (за пульсом)", clock_words(ms)),
        ),
        (None, _) => {}
    }
    if let Some(free) = report.process.data_disk_free_bytes {
        if free < 512 << 20 {
            h.add(Health::Red, format!("вільно на диску {} МіБ", free >> 20));
        } else if free < 2 << 30 {
            h.add(
                Health::Yellow,
                format!("вільно на диску {} МіБ", free >> 20),
            );
        }
    }
    for c in &report.companions {
        // The tee lives inside 1C: "stale" while 1C is closed is normal.
        if c.state == "stale" && !c.component.contains("tee") {
            h.add(
                Health::Yellow,
                format!("супутній сервіс {} не відповідає", c.component),
            );
        }
    }
    (h.level, h.reasons)
}

/// `0.1.10` > `0.1.9`; `+build` is ignored; a pre-release (`-rc1`) is below its release.
pub fn cmp_versions(a: &str, b: &str) -> Ordering {
    fn split(v: &str) -> (Vec<u64>, Option<&str>) {
        let v = v.trim().trim_start_matches('v');
        let v = v.split('+').next().unwrap_or("");
        let (num, pre) = match v.split_once('-') {
            Some((n, p)) => (n, Some(p)),
            None => (v, None),
        };
        (
            num.split('.').map(|p| p.parse().unwrap_or(0)).collect(),
            pre,
        )
    }
    let (na, pa) = split(a);
    let (nb, pb) = split(b);
    for i in 0..na.len().max(nb.len()) {
        let (x, y) = (na.get(i).unwrap_or(&0), nb.get(i).unwrap_or(&0));
        if x != y {
            return x.cmp(y);
        }
    }
    match (pa, pb) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => x.cmp(y),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bare_report(pc_clock_skew_ms: Option<i64>) -> Report {
        let clock = pc_clock_skew_ms
            .map(|ms| format!(r#"{{"skew_ms":{ms},"checked_at":"2026-12-14T08:00:00Z"}}"#))
            .unwrap_or_else(|| "null".into());
        serde_json::from_str(&format!(
            r#"{{"schema_version":1,"consent_level":1,"install_id":"a","seq":1,
                "sent_at":"2026-12-14T08:00:00Z",
                "period":{{"from":"2026-12-14T07:45:00Z","to":"2026-12-14T08:00:00Z"}},
                "gateway":{{"version":"0.1.0","git_sha":null,"started_at":"s","uptime_s":1}},
                "pc_clock":{clock}}}"#
        ))
        .unwrap()
    }

    #[test]
    fn the_clock_is_judged_on_the_gateways_own_reading_first_then_on_the_pulse() {
        let none = bare_report(None);
        let yellow = |why: &str| (Health::Yellow, vec![why.to_string()]);
        assert_eq!(install_health(&none, &[], None), (Health::Green, vec![]));
        for ms in [0, -3_000, 3_000, -120_000, 120_000] {
            assert_eq!(
                install_health(&none, &[], Some(ms)),
                (Health::Green, vec![]),
                "{ms}"
            );
        }
        assert_eq!(
            install_health(&none, &[], Some(-328_000)),
            yellow("годинник ПК відстає на 5 хв 28 с (за пульсом)")
        );
        assert_eq!(
            install_health(&none, &[], Some(120_001)),
            yellow("годинник ПК поспішає на 2 хв 0 с (за пульсом)")
        );
        assert_eq!(
            install_health(&none, &[], Some(-4 * 3_600_000 - 60_000)),
            yellow("годинник ПК відстає на 4 год 1 хв (за пульсом)")
        );
        // The gateway's own reading against the tax service, when there is one, decides.
        assert_eq!(
            install_health(&bare_report(Some(350)), &[], Some(-328_000)),
            (Health::Green, vec![])
        );
        assert_eq!(
            install_health(&bare_report(Some(-200_000)), &[], Some(0)),
            yellow("годинник ПК зсунутий на -200 с")
        );
    }

    #[test]
    fn few_offline_codes_are_a_reason_only_for_a_register_that_has_worked() {
        let reg = |codes: u64, node_mode: &str, worked: Option<bool>| Register {
            ordinal: 1,
            fiscal_number: "4000000001".into(),
            mode: "test".into(),
            node_mode: node_mode.into(),
            shift_state: "CLOSED".into(),
            free_offline_codes: codes,
            offline_seconds_this_month: 0,
            held_documents: 0,
            oldest_non_terminal_age_s: None,
            not_final_documents: None,
            // A key end date known (without one a register that has worked is «немає даних»:
            // see the next test).
            key_expires_in_days: Some(100),
            shift_ever_opened: worked,
            shift_opened_at: None,
            shift_open_s: None,
            tax_number: None,
            org_name: None,
            point_name: None,
            address: None,
            detached_shifts: None,
            settings: None,
            cashiers: None,
        };
        let green = (Health::Green, Vec::<String>::new());
        let few = |n: u64| (Health::Yellow, vec![format!("мало офлайн-кодів: {n}")]);
        // Never worked: no codes yet is normal, and so are a few.
        assert_eq!(register_health(&reg(0, "ONLINE", Some(false))), green);
        assert_eq!(register_health(&reg(5, "ONLINE", Some(false))), green);
        // Worked, or not said (an older gateway): as before.
        for worked in [Some(true), None] {
            assert_eq!(
                register_health(&reg(0, "ONLINE", worked)),
                few(0),
                "{worked:?}"
            );
            assert_eq!(
                register_health(&reg(9, "ONLINE", worked)),
                few(9),
                "{worked:?}"
            );
            assert_eq!(
                register_health(&reg(10, "ONLINE", worked)),
                green,
                "{worked:?}"
            );
        }
        // Offline without codes is red whatever it did before.
        for worked in [Some(false), Some(true), None] {
            let (h, why) = register_health(&reg(0, "OFFLINE", worked));
            assert_eq!(h, Health::Red, "{worked:?}");
            assert!(
                why.contains(&"офлайн без вільних кодів".to_string()),
                "{why:?}"
            );
        }
    }

    /// Green is earned: on a register that has worked, an unknown node or shift state and a key
    /// without an end date are «немає даних» (yellow); a register that never worked is not
    /// judged on them (its gateway does not count it as used).
    #[test]
    fn a_register_that_has_worked_without_a_known_state_or_key_date_is_yellow_no_data() {
        let reg = |node: &str, shift: &str, key: Option<i64>, worked: Option<bool>| Register {
            ordinal: 1,
            fiscal_number: "4000000001".into(),
            mode: "test".into(),
            node_mode: node.into(),
            shift_state: shift.into(),
            free_offline_codes: 100,
            offline_seconds_this_month: 0,
            held_documents: 0,
            oldest_non_terminal_age_s: None,
            not_final_documents: None,
            key_expires_in_days: key,
            shift_ever_opened: worked,
            shift_opened_at: None,
            shift_open_s: None,
            tax_number: None,
            org_name: None,
            point_name: None,
            address: None,
            detached_shifts: None,
            settings: None,
            cashiers: None,
        };
        let yellow = |why: &[&str]| {
            (
                Health::Yellow,
                why.iter().map(|w| w.to_string()).collect::<Vec<_>>(),
            )
        };
        for worked in [Some(true), None] {
            assert_eq!(
                register_health(&reg("ONLINE", "CLOSED", Some(30), worked)),
                (Health::Green, vec![]),
                "{worked:?}"
            );
            assert_eq!(
                register_health(&reg("ONLINE", "OPENED", None, worked)),
                yellow(&["немає даних: строк дії ключа"])
            );
            assert_eq!(
                register_health(&reg("UNKNOWN", "UNKNOWN", Some(30), worked)),
                yellow(&[
                    "немає даних: стан вузла UNKNOWN",
                    "немає даних: стан зміни UNKNOWN"
                ])
            );
            assert_eq!(
                register_health(&reg("", "", Some(30), worked)),
                yellow(&["немає даних: стан вузла —", "немає даних: стан зміни —"])
            );
        }
        // The tax service no longer holds it: red, and the one reason — no other can be put right.
        assert_eq!(
            register_health(&reg("DEREGISTERED", "UNKNOWN", None, Some(true))),
            (Health::Red, vec!["касу знято з обліку в ДПС".to_string()])
        );
        assert!(register_used(&reg("ONLINE", "CLOSED", None, None)));
        assert!(!register_used(&reg("ONLINE", "CLOSED", None, Some(false))));
        assert_eq!(
            register_health(&reg("UNKNOWN", "UNKNOWN", None, Some(false))),
            (Health::Green, vec![]),
            "not judged on data it cannot have yet (stored as unused)"
        );
    }

    #[test]
    fn versions_order() {
        assert_eq!(cmp_versions("0.1.10", "0.1.9"), Ordering::Greater);
        assert_eq!(cmp_versions("0.2.0+abc", "0.2.0"), Ordering::Equal);
        assert_eq!(cmp_versions("0.2.0-rc1", "0.2.0"), Ordering::Less);
        assert_eq!(cmp_versions("1.0", "1.0.0"), Ordering::Equal);
    }
}
