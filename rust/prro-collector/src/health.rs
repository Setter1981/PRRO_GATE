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

/// `328_000` → `5 хв 28 с`.
fn secs_uk(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 60 {
        format!("{} хв {} с", s / 60, s % 60)
    } else {
        format!("{s} с")
    }
}

pub fn register_health(r: &Register) -> (Health, Vec<String>) {
    let mut h = Roll::new();
    let mode = r.node_mode.to_ascii_uppercase();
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
        Some(a) if a > 600 => h.add(Health::Yellow, format!("документ без фіналу {} хв", a / 60)),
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
    if r.free_offline_codes == 0 && mode == "OFFLINE" {
        h.add(Health::Red, "офлайн без вільних кодів".into());
    } else if r.free_offline_codes < 10 {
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
            format!(
                "годинник ПК {} на {} (за пульсом)",
                if ms < 0 { "відстає" } else { "поспішає" },
                secs_uk(ms.unsigned_abs())
            ),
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
    fn versions_order() {
        assert_eq!(cmp_versions("0.1.10", "0.1.9"), Ordering::Greater);
        assert_eq!(cmp_versions("0.2.0+abc", "0.2.0"), Ordering::Equal);
        assert_eq!(cmp_versions("0.2.0-rc1", "0.2.0"), Ordering::Less);
        assert_eq!(cmp_versions("1.0", "1.0.0"), Ordering::Equal);
    }
}
