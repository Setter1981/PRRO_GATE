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

    #[test]
    fn versions_order() {
        assert_eq!(cmp_versions("0.1.10", "0.1.9"), Ordering::Greater);
        assert_eq!(cmp_versions("0.2.0+abc", "0.2.0"), Ordering::Equal);
        assert_eq!(cmp_versions("0.2.0-rc1", "0.2.0"), Ordering::Less);
        assert_eq!(cmp_versions("1.0", "1.0.0"), Ordering::Equal);
    }
}
