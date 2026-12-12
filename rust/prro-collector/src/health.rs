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

/// A shift may not last 24 h: the gateway refuses sales from there and closes the shift itself
/// (`time_budget::SHIFT_MAX_SECONDS`, auto-Z) — a shift still open past it means that failed.
pub const SHIFT_LIMIT_S: u64 = 24 * HOUR;
/// "Close to 24 h": the last hour — still time to close the shift by hand before sales stop.
pub const SHIFT_NEAR_LIMIT_S: u64 = SHIFT_LIMIT_S - HOUR;
/// One offline session may not last 36 h: the gateway refuses sales from there
/// (`time_budget::OFFLINE_SESSION_MAX_SECONDS`).
pub const OFFLINE_SESSION_LIMIT_S: u64 = 36 * HOUR;
/// "Close to 36 h": six hours before — time for a person to bring the connection back.
pub const OFFLINE_SESSION_NEAR_LIMIT_S: u64 = OFFLINE_SESSION_LIMIT_S - 6 * HOUR;
/// A backup is late past this many intervals: one missed copy can be a busy disk, two in a row
/// is a broken backup (the gateway's own admin page uses the same `2 × interval + 5 min`).
pub const BACKUP_LATE_INTERVALS: u64 = 2;
/// … plus this, for the copy itself to finish.
pub const BACKUP_LATE_GRACE_S: u64 = 300;
/// Any breach of the ledger's invariants is a defect of ours with fiscal consequences.
pub const LEDGER_VIOLATIONS_RED: u64 = 1;

fn hm(secs: u64) -> String {
    format!("{} год {} хв", secs / HOUR, secs % HOUR / 60)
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
    // Absent (an older gateway, no shift / no session) = unknown, never bad.
    match r.shift_age_s {
        Some(a) if a >= SHIFT_LIMIT_S => h.add(
            Health::Red,
            format!("зміна відкрита {} — понад 24 год, продаж зупинено", hm(a)),
        ),
        Some(a) if a >= SHIFT_NEAR_LIMIT_S => h.add(
            Health::Yellow,
            format!("зміна відкрита {} — до межі 24 год менше години", hm(a)),
        ),
        _ => {}
    }
    match r.offline_session_age_s {
        Some(a) if a >= OFFLINE_SESSION_LIMIT_S => h.add(
            Health::Red,
            format!("офлайн-сесія {} — межа 36 год, продаж зупинено", hm(a)),
        ),
        Some(a) if a >= OFFLINE_SESSION_NEAR_LIMIT_S => {
            h.add(Health::Red, format!("офлайн-сесія {} із 36 год", hm(a)))
        }
        _ => {}
    }
    (h.level, h.reasons)
}

/// The installation: the worst register plus its own figures.
pub fn install_health(report: &Report, registers: &[Health]) -> (Health, Vec<String>) {
    let mut h = Roll::new();
    if let Some(worst) = registers.iter().copied().max() {
        if worst > Health::Green {
            h.add(worst, format!("каси: {}", worst.as_str()));
        }
    }
    if let Some(c) = &report.pc_clock {
        if c.skew_ms.unsigned_abs() > 120_000 {
            h.add(
                Health::Yellow,
                format!("годинник ПК зсунутий на {} с", c.skew_ms / 1000),
            );
        }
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
    if let Some(b) = report.gateway.backup.as_ref().filter(|b| b.enabled) {
        let late = b
            .interval_s
            .saturating_mul(BACKUP_LATE_INTERVALS)
            .saturating_add(BACKUP_LATE_GRACE_S);
        // Judged only once THIS run of the gateway has been up long enough to have made the
        // copies (its first comes one interval after a start; the PC may be off at night).
        if report.gateway.uptime_s > late && b.last_age_s.is_none_or(|a| a > late) {
            let why = match b.last_age_s {
                Some(a) => format!(
                    "резервна копія {} тому (кожні {} хв)",
                    hm(a),
                    b.interval_s / 60
                ),
                None => format!("резервних копій немає (кожні {} хв)", b.interval_s / 60),
            };
            h.add(Health::Red, why);
        }
    }
    if let Some(n) = report
        .gateway
        .ledger_violations
        .filter(|n| *n >= LEDGER_VIOLATIONS_RED)
    {
        h.add(Health::Red, format!("порушень інваріантів журналу: {n}"));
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

    use prro_telemetry_contract::Backup;
    use Health::{Green, Red, Yellow};

    /// An online register with nothing wrong.
    fn reg() -> Register {
        serde_json::from_str(
            r#"{"ordinal":1,"fiscal_number":"4000000001","mode":"production",
                "node_mode":"ONLINE","shift_state":"OPENED","free_offline_codes":100,
                "offline_seconds_this_month":0,"held_documents":0,
                "oldest_non_terminal_age_s":null,"key_expires_in_days":null}"#,
        )
        .unwrap()
    }

    /// A report with no register and nothing wrong, the gateway up `uptime_s`.
    fn rep(uptime_s: u64, backup: Option<Backup>, ledger_violations: Option<u64>) -> Report {
        let mut r: Report = serde_json::from_str(
            r#"{"schema_version":1,"consent_level":1,"install_id":"a","seq":1,
                "sent_at":"2026-12-14T08:00:00Z",
                "period":{"from":"2026-12-14T07:45:00Z","to":"2026-12-14T08:00:00Z"},
                "gateway":{"version":"0.1.0","git_sha":null,
                           "started_at":"2026-12-14T06:00:00Z","uptime_s":0}}"#,
        )
        .unwrap();
        r.gateway.uptime_s = uptime_s;
        r.gateway.backup = backup;
        r.gateway.ledger_violations = ledger_violations;
        r
    }

    #[test]
    fn shift_age_yellow_in_the_last_hour_red_at_24h_unknown_when_absent() {
        let mut r = reg();
        for (age, want) in [
            (None, Green),
            (Some(SHIFT_NEAR_LIMIT_S - 1), Green),
            (Some(SHIFT_NEAR_LIMIT_S), Yellow),
            (Some(SHIFT_NEAR_LIMIT_S + 1), Yellow),
            (Some(SHIFT_LIMIT_S - 1), Yellow),
            (Some(SHIFT_LIMIT_S), Red),
            (Some(SHIFT_LIMIT_S + 1), Red),
        ] {
            r.shift_age_s = age;
            assert_eq!(register_health(&r).0, want, "shift age {age:?}");
        }
        assert_eq!(SHIFT_NEAR_LIMIT_S, 23 * HOUR);
    }

    #[test]
    fn offline_session_red_six_hours_before_36h_unknown_when_absent() {
        let mut r = reg();
        for (age, want) in [
            (None, Green),
            (Some(OFFLINE_SESSION_NEAR_LIMIT_S - 1), Green),
            (Some(OFFLINE_SESSION_NEAR_LIMIT_S), Red),
            (Some(OFFLINE_SESSION_NEAR_LIMIT_S + 1), Red),
            (Some(OFFLINE_SESSION_LIMIT_S + 1), Red),
        ] {
            r.offline_session_age_s = age;
            assert_eq!(register_health(&r).0, want, "session {age:?}");
        }
        assert_eq!(OFFLINE_SESSION_NEAR_LIMIT_S, 30 * HOUR);
        r.offline_session_age_s = Some(OFFLINE_SESSION_LIMIT_S);
        assert!(register_health(&r).1[0].contains("межа 36 год"));
    }

    #[test]
    fn an_enabled_backup_is_red_past_two_intervals_once_the_gateway_ran_that_long() {
        let on = |age: Option<u64>| {
            Some(Backup {
                enabled: true,
                interval_s: HOUR,
                last_age_s: age,
            })
        };
        let late = 2 * HOUR + 300;
        let up = late + 1;
        for (backup, uptime, want) in [
            (None, up, Green),
            (on(Some(late - 1)), up, Green),
            (on(Some(late)), up, Green),
            (on(Some(late + 1)), up, Red),
            (on(None), up, Red),
            // Not up long enough for two copies (a start, or the PC was off at night).
            (on(None), late, Green),
            (on(Some(late + 1)), late, Green),
            (
                Some(Backup {
                    enabled: false,
                    interval_s: HOUR,
                    last_age_s: None,
                }),
                up,
                Green,
            ),
        ] {
            let why = format!("{backup:?} up {uptime}");
            assert_eq!(
                install_health(&rep(uptime, backup, None), &[]).0,
                want,
                "{why}"
            );
        }
    }

    #[test]
    fn any_ledger_violation_is_red_and_not_measured_is_unknown() {
        for (n, want) in [
            (None, Green),
            (Some(0), Green),
            (Some(1), Red),
            (Some(2), Red),
        ] {
            assert_eq!(install_health(&rep(60, None, n), &[]).0, want, "{n:?}");
        }
    }

    #[test]
    fn versions_order() {
        assert_eq!(cmp_versions("0.1.10", "0.1.9"), Ordering::Greater);
        assert_eq!(cmp_versions("0.2.0+abc", "0.2.0"), Ordering::Equal);
        assert_eq!(cmp_versions("0.2.0-rc1", "0.2.0"), Ordering::Less);
        assert_eq!(cmp_versions("1.0", "1.0.0"), Ordering::Equal);
    }
}
