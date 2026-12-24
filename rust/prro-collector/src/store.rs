//! Writing what arrives: installations, pulses, reports and everything derived from them
//! (registers, counters, problems and their occurrences, crashes, cases, companions, user
//! reports, health) — and the alerts those changes raise. Every function here runs inside the
//! caller's transaction, under the write lock.

use chrono::{DateTime, Timelike, Utc};
use prro_telemetry_contract::{OfflineSessionTiming, Pulse, PulseEvent, Report};
use sqlx::{Row, SqliteConnection, SqlitePool};

use crate::alerts;
use crate::auth::Identity;
use crate::health::{cmp_versions, install_health, register_health, register_used, Health};
use crate::state::AppState;
use crate::util::{client_local_day, parse_ts, truncate, ts};

/// Bind a new installation that came with a live key (trust on first use); its card, waiting or
/// refused, goes. Nothing for a known one — and nothing for one without a key, which only
/// [`crate::admission`] lets in.
pub async fn ensure_installation(
    conn: &mut SqliteConnection,
    st: &AppState,
    install_id: &str,
    identity: &Identity,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    if let Identity::New {
        key_id,
        secret_sha256,
    } = identity
    {
        let first_seen = crate::admission::drop_card(conn, install_id).await?;
        insert_installation(
            conn,
            &st.cfg.silence,
            NewInstallation {
                install_id,
                secret_sha256,
                key_id: *key_id,
                admitted_by: "key",
                first_seen_at: &first_seen.unwrap_or_else(|| ts(now)),
                last_seen_at: &ts(now),
            },
        )
        .await?;
        tracing::info!(install_id, key_id, "new installation enrolled");
    }
    Ok(())
}

/// A row of `installations` to be.
pub struct NewInstallation<'a> {
    pub install_id: &'a str,
    pub secret_sha256: &'a str,
    pub key_id: i64,
    /// `key`, `list` or `hand`.
    pub admitted_by: &'a str,
    pub first_seen_at: &'a str,
    pub last_seen_at: &'a str,
}

/// The one place an installation is let in.
pub async fn insert_installation(
    conn: &mut SqliteConnection,
    silence: &crate::config::SilenceCfg,
    i: NewInstallation<'_>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO installations (install_id, secret_sha256, enrollment_key_id, admitted_by, \
         first_seen_at, last_seen_at, time_zone, quiet_from, quiet_to) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(i.install_id)
    .bind(i.secret_sha256)
    .bind(i.key_id)
    .bind(i.admitted_by)
    .bind(i.first_seen_at)
    .bind(i.last_seen_at)
    .bind(&silence.default_time_zone)
    .bind(&silence.default_quiet_from)
    .bind(&silence.default_quiet_to)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// A PC's name for messages ([`crate::names::pc_name`]: the label, else the host name, else
/// the id's first 8 characters), with the id's first 8 characters after a name.
pub async fn install_name(conn: &mut SqliteConnection, install_id: &str) -> String {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT label, host_json FROM installations WHERE install_id = ?")
            .bind(install_id)
            .fetch_optional(&mut *conn)
            .await
            .ok()
            .flatten();
    let (label, host) = row.unwrap_or((None, None));
    let name = crate::names::pc_name(label.as_deref(), host.as_deref(), install_id);
    let short = crate::names::short_id(install_id);
    if name == short {
        short
    } else {
        format!("{name} ({short})")
    }
}

/// A register's key: its fiscal number, or `#<ordinal>` from a gateway that sent none (schema
/// 8: a removed register no longer shifts the others' rows).
pub fn register_key(fiscal_number: &str, ordinal: u32) -> String {
    if fiscal_number.trim().is_empty() {
        format!("#{ordinal}")
    } else {
        truncate(fiscal_number, 32).to_string()
    }
}

/// The key of the register a report names by `ordinal`: its fiscal number from the report's own
/// register list, else `#<ordinal>` (as [`register_key`] for a register sent without one).
pub fn report_register_key(r: &Report, ordinal: u32) -> String {
    let fiscal = r
        .registers
        .iter()
        .find(|g| g.ordinal == ordinal)
        .map(|g| g.fiscal_number.as_str())
        .unwrap_or("");
    register_key(fiscal, ordinal)
}

/// A problem raised by a log WARN call site: noise unless it grows — not alerted on its own
/// (the morning report lists the new ones), one collapsed line on the overview.
pub fn is_log_warning(source: &str, kind: &str) -> bool {
    source.eq_ignore_ascii_case("LOG") && kind.eq_ignore_ascii_case("LOG_WARN")
}

pub fn tz_of(name: &str) -> chrono_tz::Tz {
    name.parse().unwrap_or(chrono_tz::Europe::Kyiv)
}

pub async fn apply_pulse(
    conn: &mut SqliteConnection,
    pulse: &Pulse,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let id = pulse.install_id.as_str();
    let event = match pulse.event {
        Some(PulseEvent::Start) => Some("start"),
        Some(PulseEvent::Stopping) => Some("stopping"),
        Some(PulseEvent::Other) => Some("other"),
        None => None,
    };
    sqlx::query(
        "INSERT INTO pulse_last (install_id, seq, sent_at, received_at, version, uptime_s, \
         registers_total, registers_stopped, consent_level, event) VALUES (?,?,?,?,?,?,?,?,?,?) \
         ON CONFLICT(install_id) DO UPDATE SET seq = excluded.seq, sent_at = excluded.sent_at, \
         received_at = excluded.received_at, version = excluded.version, \
         uptime_s = excluded.uptime_s, registers_total = excluded.registers_total, \
         registers_stopped = excluded.registers_stopped, \
         consent_level = excluded.consent_level, event = excluded.event",
    )
    .bind(id)
    .bind(pulse.seq as i64)
    .bind(truncate(&pulse.sent_at, 64))
    .bind(ts(now))
    .bind(truncate(&pulse.version, 64))
    .bind(pulse.uptime_s as i64)
    .bind(i64::from(pulse.registers_total))
    .bind(i64::from(pulse.registers_stopped))
    .bind(i64::from(pulse.consent_level))
    .bind(event)
    .execute(&mut *conn)
    .await?;
    let zone: String =
        sqlx::query_scalar("SELECT time_zone FROM installations WHERE install_id = ?")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
    let local = now.with_timezone(&tz_of(&zone));
    sqlx::query(
        "INSERT INTO pulse_hours (install_id, day, bitmap) VALUES (?, ?, ?) \
         ON CONFLICT(install_id, day) DO UPDATE SET bitmap = bitmap | excluded.bitmap",
    )
    .bind(id)
    .bind(local.format("%Y-%m-%d").to_string())
    .bind(1i64 << local.hour())
    .execute(&mut *conn)
    .await?;
    if let Some(ev) = event.filter(|e| *e != "other") {
        sqlx::query(
            "INSERT INTO pulse_events (install_id, received_at, event, version) VALUES (?,?,?,?)",
        )
        .bind(id)
        .bind(ts(now))
        .bind(ev)
        .bind(truncate(&pulse.version, 64))
        .execute(&mut *conn)
        .await?;
    }
    // Alive again: a new silence is a new episode. The build and target are the running
    // program's: NULL from a gateway that does not name them. The clock: see
    // [`pulse_clock_skew_ms`].
    sqlx::query(
        "UPDATE installations SET last_seen_at = ?, current_version = ?, current_build = ?, \
         build_target = ?, consent_level = ?, pulse_clock_skew_ms = ?, \
         silent_alerted_at = NULL WHERE install_id = ?",
    )
    .bind(ts(now))
    .bind(truncate(&pulse.version, 64))
    .bind(pulse.build.as_deref().map(|b| truncate(b, 64)))
    .bind(pulse.target.as_deref().map(|t| truncate(t, 64)))
    .bind(i64::from(pulse.consent_level))
    .bind(pulse_clock_skew_ms(&pulse.sent_at, now))
    .bind(id)
    .execute(&mut *conn)
    .await?;
    version_seen(conn, id, &pulse.version, pulse.build.as_deref(), now).await
}

/// How far the PC clock is ahead of the collector's (negative: behind), as one pulse shows it:
/// its `sent_at` minus the time it was received, in ms. A pulse is sent at once and never
/// queued, so the figure is the clock difference less the pulse's travel time (usually well
/// under a second; the gateway gives up after 5 s), to the second (`sent_at` has whole
/// seconds). `None` when `sent_at` does not read.
pub fn pulse_clock_skew_ms(sent_at: &str, received_at: DateTime<Utc>) -> Option<i64> {
    parse_ts(sent_at).map(|sent| (sent - received_at).num_milliseconds())
}

/// One history row per (version, build): a new build of the same version is a new entry
/// (`''` — the sender named no build).
async fn version_seen(
    conn: &mut SqliteConnection,
    id: &str,
    version: &str,
    build: Option<&str>,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO installation_versions (install_id, version, build, first_seen_at, \
         last_seen_at) VALUES (?, ?, ?, ?, ?) ON CONFLICT(install_id, version, build) \
         DO UPDATE SET last_seen_at = excluded.last_seen_at",
    )
    .bind(id)
    .bind(truncate(version, 64))
    .bind(build.map(|b| truncate(b, 64)).unwrap_or(""))
    .bind(ts(now))
    .bind(ts(now))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// How an arriving report stands to the ones accepted before, by its number and its period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    /// Above the last accepted number: the newest report.
    New,
    /// Not above it and never accepted, its period not later: a late one (it only counts).
    Late,
    /// Not above it, but its period ends LATER than the last accepted report's: the gateway's
    /// numbering went back — its database was restored (a backup; the self-update's rollback).
    /// Accepted, and the numbering starts again from it.
    NumbersWentBack,
    /// Accepted before — the same number, a period that is not later: nothing to write.
    Repeat,
}

/// [`Arrival`] of a report numbered `seq` whose period ends at `period_to`, after the last
/// accepted report numbered `last_seq` whose period ended at `last_period_to` (`None` — not
/// known), `seen` — a report of this number was accepted before.
pub fn arrival(
    seq: u64,
    period_to: &str,
    last_seq: Option<i64>,
    last_period_to: Option<&str>,
    seen: bool,
) -> Arrival {
    let seq = i64::try_from(seq).unwrap_or(i64::MAX);
    if last_seq.is_none_or(|last| seq > last) {
        return Arrival::New;
    }
    let later = match (parse_ts(period_to), last_period_to.and_then(parse_ts)) {
        (Some(this), Some(last)) => this > last,
        _ => false,
    };
    if later {
        Arrival::NumbersWentBack
    } else if seen {
        Arrival::Repeat
    } else {
        Arrival::Late
    }
}

/// The last accepted report's number and the end of its period.
pub async fn last_report(
    conn: &mut SqliteConnection,
    id: &str,
) -> sqlx::Result<(Option<i64>, Option<String>)> {
    Ok(sqlx::query_as(
        "SELECT last_report_seq, last_report_period_to FROM installations WHERE install_id = ?",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or((None, None)))
}

/// Whether this (install, seq) was accepted before (idempotency).
pub async fn report_seen(conn: &mut SqliteConnection, id: &str, seq: u64) -> sqlx::Result<bool> {
    Ok(
        sqlx::query("SELECT 1 FROM report_receipts WHERE install_id = ? AND seq = ?")
            .bind(id)
            .bind(seq as i64)
            .fetch_optional(&mut *conn)
            .await?
            .is_some(),
    )
}

fn ordinal(o: Option<u32>) -> i64 {
    o.map(i64::from).unwrap_or(-1)
}

pub async fn apply_report(
    conn: &mut SqliteConnection,
    st: &AppState,
    r: &Report,
    raw_json: &[u8],
    wire_bytes: usize,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    apply_arrived_report(conn, st, r, raw_json, wire_bytes, now, Arrival::New).await
}

/// Write an accepted report that arrived as `arrival` ([`arrival`]; a `Repeat` is never
/// written). After [`Arrival::NumbersWentBack`] the numbering starts again from this report:
/// it is the newest, the installation gets an event and ONE alert, and a later report of a
/// number accepted before the restore is a new one (its receipt is replaced).
pub async fn apply_arrived_report(
    conn: &mut SqliteConnection,
    st: &AppState,
    r: &Report,
    raw_json: &[u8],
    wire_bytes: usize,
    now: DateTime<Utc>,
    arrival: Arrival,
) -> sqlx::Result<()> {
    let id = r.install_id.as_str();
    let now_s = ts(now);
    let tz = st.tz();
    let went_back = arrival == Arrival::NumbersWentBack;
    // Counters go to the shops' day the period ended on (the client's clock, unless
    // implausible) — schema 1–8 rows stored before this rule keep their UTC day.
    let day = client_local_day(&r.period.to, now, tz);
    sqlx::query(
        "INSERT OR REPLACE INTO report_receipts (install_id, seq, received_at) VALUES (?, ?, ?)",
    )
    .bind(id)
    .bind(r.seq as i64)
    .bind(&now_s)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT OR REPLACE INTO reports_raw (install_id, seq, received_at, sent_at, \
         schema_version, consent_level, wire_bytes, body) VALUES (?,?,?,?,?,?,?,?)",
    )
    .bind(id)
    .bind(r.seq as i64)
    .bind(&now_s)
    .bind(truncate(&r.sent_at, 64))
    .bind(i64::from(r.schema_version))
    .bind(i64::from(r.consent_level))
    .bind(wire_bytes as i64)
    .bind(raw_json)
    .execute(&mut *conn)
    .await?;

    let prev = sqlx::query(
        "SELECT last_report_seq, health, pulse_clock_skew_ms FROM installations \
         WHERE install_id = ?",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    let prev_seq: Option<i64> = prev.get(0);
    let prev_health: String = prev.get(1);
    let pulse_clock: Option<i64> = prev.get(2);
    let seq = r.seq as i64;
    let latest = went_back || prev_seq.is_none_or(|p| seq > p);
    let missing = match prev_seq {
        Some(p) if !went_back && seq > p + 1 => seq - p - 1,
        _ => 0,
    };
    let version = truncate(&r.gateway.version, 64);
    // The newest report's number and the end of its period (a report numbered lower whose
    // period ends later is the sign of a restored database — `arrival`). After the numbers
    // went back, the numbering starts again from this report.
    sqlx::query(
        "UPDATE installations SET last_seen_at = ?, last_report_at = ?, \
         last_report_seq = CASE WHEN ? THEN ? ELSE MAX(COALESCE(last_report_seq, 0), ?) END, \
         last_report_period_to = CASE WHEN ? THEN ? ELSE last_report_period_to END, \
         reports_missing = reports_missing + ? WHERE install_id = ?",
    )
    .bind(&now_s)
    .bind(&now_s)
    .bind(went_back)
    .bind(seq)
    .bind(seq)
    .bind(latest)
    .bind(truncate(&r.period.to, 64))
    .bind(missing)
    .bind(id)
    .execute(&mut *conn)
    .await?;
    version_seen(conn, id, version, r.gateway.build.as_deref(), now).await?;

    // The installation's latest picture — only from its newest report (late ones only count).
    if latest {
        // `latest_report_at`: a register or companion older than this was not in the newest
        // report (schema 6).
        sqlx::query(
            "UPDATE installations SET current_version = ?, current_build = ?, build_target = ?, \
             consent_level = ?, host_json = ?, process_json = ?, clock_skew_ms = ?, \
             latest_report_at = ?, pace_every_s = ?, pace_left_s = ? WHERE install_id = ?",
        )
        .bind(version)
        .bind(r.gateway.build.as_deref().map(|b| truncate(b, 64)))
        .bind(r.gateway.target.as_deref().map(|t| truncate(t, 64)))
        .bind(i64::from(r.consent_level))
        .bind(serde_json::to_string(&r.host).unwrap_or_default())
        .bind(serde_json::to_string(&r.process).unwrap_or_default())
        .bind(r.pc_clock.as_ref().map(|c| c.skew_ms))
        .bind(&now_s)
        .bind(r.pace.map(|p| i64::from(p.every_s)))
        .bind(r.pace.and_then(|p| p.left_s).map(i64::from))
        .bind(id)
        .execute(&mut *conn)
        .await?;
        crate::channel::reported(conn, id, r.updates.as_ref(), now).await?;
        crate::forced_offline::reported(conn, id, &r.offline_wishes, now).await?;
    }
    // The PC's name for this report's alerts — after its host data (a host name) is stored.
    let name = install_name(conn, id).await;
    if went_back {
        let from = prev_seq.unwrap_or(0);
        sqlx::query(
            "INSERT INTO report_seq_resets (install_id, received_at, from_seq, to_seq, \
             period_to) VALUES (?,?,?,?,?)",
        )
        .bind(id)
        .bind(&now_s)
        .bind(from)
        .bind(seq)
        .bind(truncate(&r.period.to, 64))
        .execute(&mut *conn)
        .await?;
        let text = format!(
            "[номери звітів] {name}: номери звітів пішли назад (з {from} на {seq}) — базу \
             шлюзу відновлено з копії? Звіти знову приймаються."
        );
        alerts::enqueue(
            conn,
            now,
            "report_numbers_back",
            &format!("seq_back:{id}:{from}"),
            &text,
        )
        .await?;
        tracing::warn!(
            install = crate::names::short_id(id),
            from,
            to = seq,
            "report numbers went back (a database restore?); accepted"
        );
    }
    if latest {
        // Whether a row was in the newest report is read from its time (`>= latest_report_at`),
        // kept to the second: reports sent one after another arrive within one. What the reports
        // before this one left is made older than it; the rows this one names get its time below.
        let before = ts(now - chrono::Duration::seconds(1));
        for sql in [
            "UPDATE registers SET updated_at = ?1 WHERE install_id = ?2 AND updated_at > ?1",
            "UPDATE companions SET received_at = ?1 WHERE install_id = ?2 AND received_at > ?1",
        ] {
            sqlx::query(sql)
                .bind(&before)
                .bind(id)
                .execute(&mut *conn)
                .await?;
        }
        let mut healths = Vec::new();
        for reg in &r.registers {
            // A register that never worked is listed, not judged: not green, not counted.
            let (h, why) = register_health(reg);
            let (health, why) = if register_used(reg) {
                healths.push(h);
                (h.as_str(), why.join("; "))
            } else {
                (crate::health::UNUSED, String::new())
            };
            let stopped = matches!(
                reg.node_mode.to_ascii_uppercase().as_str(),
                "STOP_MODE" | "BLOCKED"
            );
            sqlx::query(
                "INSERT INTO registers (install_id, register_key, ordinal, fiscal_number, mode, \
                 node_mode, shift_state, free_offline_codes, offline_seconds_this_month, \
                 held_documents, oldest_non_terminal_age_s, key_expires_in_days, health, \
                 health_reasons, stopped_since, updated_at, shift_ever_opened, tax_number, \
                 org_name, point_name, address, shift_opened_at, shift_open_s, \
                 not_final_documents, settings_json, cashiers) \
                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) \
                 ON CONFLICT(install_id, register_key) DO UPDATE SET \
                 ordinal = excluded.ordinal, \
                 fiscal_number = excluded.fiscal_number, mode = excluded.mode, \
                 node_mode = excluded.node_mode, shift_state = excluded.shift_state, \
                 free_offline_codes = excluded.free_offline_codes, \
                 offline_seconds_this_month = excluded.offline_seconds_this_month, \
                 held_documents = excluded.held_documents, \
                 oldest_non_terminal_age_s = excluded.oldest_non_terminal_age_s, \
                 key_expires_in_days = excluded.key_expires_in_days, \
                 health = excluded.health, health_reasons = excluded.health_reasons, \
                 stopped_since = CASE WHEN excluded.stopped_since IS NULL THEN NULL \
                   ELSE COALESCE(registers.stopped_since, excluded.stopped_since) END, \
                 updated_at = excluded.updated_at, \
                 shift_ever_opened = excluded.shift_ever_opened, \
                 tax_number = excluded.tax_number, org_name = excluded.org_name, \
                 point_name = excluded.point_name, address = excluded.address, \
                 shift_opened_at = excluded.shift_opened_at, \
                 shift_open_s = excluded.shift_open_s, \
                 not_final_documents = excluded.not_final_documents, \
                 settings_json = excluded.settings_json, cashiers = excluded.cashiers",
            )
            .bind(id)
            .bind(register_key(&reg.fiscal_number, reg.ordinal))
            .bind(i64::from(reg.ordinal))
            .bind(truncate(&reg.fiscal_number, 32))
            .bind(truncate(&reg.mode, 32))
            .bind(truncate(&reg.node_mode, 32))
            .bind(truncate(&reg.shift_state, 64))
            .bind(reg.free_offline_codes as i64)
            .bind(reg.offline_seconds_this_month as i64)
            .bind(reg.held_documents as i64)
            .bind(reg.oldest_non_terminal_age_s.map(|v| v as i64))
            .bind(reg.key_expires_in_days)
            .bind(health)
            .bind(why)
            .bind(stopped.then(|| now_s.clone()))
            .bind(&now_s)
            .bind(reg.shift_ever_opened)
            .bind(reg.tax_number.as_deref().map(|t| truncate(t, 32)))
            .bind(reg.org_name.as_deref().map(|t| truncate(t, 400)))
            .bind(reg.point_name.as_deref().map(|t| truncate(t, 400)))
            .bind(reg.address.as_deref().map(|t| truncate(t, 400)))
            .bind(reg.shift_opened_at.as_deref().map(|t| truncate(t, 64)))
            .bind(reg.shift_open_s.map(|s| s.min(i64::MAX as u64) as i64))
            .bind(
                reg.not_final_documents
                    .map(|n| n.min(i64::MAX as u64) as i64),
            )
            .bind(
                reg.settings
                    .as_ref()
                    .and_then(|s| serde_json::to_string(s).ok()),
            )
            .bind(reg.cashiers.map(i64::from))
            .execute(&mut *conn)
            .await?;
        }
        let (h, why) = install_health(r, &healths, pulse_clock);
        sqlx::query("UPDATE installations SET health = ?, health_reasons = ? WHERE install_id = ?")
            .bind(h.as_str())
            .bind(why.join("; "))
            .bind(id)
            .execute(&mut *conn)
            .await?;
        if h == Health::Red && prev_health != "red" {
            let key = format!("red:{id}:{}", crate::util::local_day(now, tz));
            let text = format!("[червоний] {name}: стан червоний — {}", why.join("; "));
            alerts::enqueue(conn, now, "health_red", &key, &text).await?;
        }
    }

    // Counters: on the shops' day the period ended (`day`, above). A register named by its
    // ordinal in this report is kept under its key ([`report_register_key`]); none — the PC.
    for d in &r.counters.documents {
        sqlx::query(
            "INSERT INTO daily_docs (install_id, day, register_key, doc_type, state, count) \
             VALUES (?,?,?,?,?,?) ON CONFLICT(install_id, day, register_key, doc_type, state) \
             DO UPDATE SET count = count + excluded.count",
        )
        .bind(id)
        .bind(&day)
        .bind(
            d.register_ordinal
                .map(|o| report_register_key(r, o))
                .unwrap_or_default(),
        )
        .bind(truncate(&d.doc_type, 64))
        .bind(truncate(&d.state, 64))
        .bind(d.count as i64)
        .execute(&mut *conn)
        .await?;
    }
    for o in r.counters.offline_codes.iter().take(256) {
        sqlx::query(
            "INSERT INTO daily_offline_codes (install_id, day, register_key, received, deduped, \
             spent) VALUES (?,?,?,?,?,?) ON CONFLICT(install_id, day, register_key) DO UPDATE SET \
             received = received + excluded.received, deduped = deduped + excluded.deduped, \
             spent = spent + excluded.spent",
        )
        .bind(id)
        .bind(&day)
        .bind(report_register_key(r, o.register_ordinal))
        .bind(o.received.min(i64::MAX as u64) as i64)
        .bind(o.deduped.min(i64::MAX as u64) as i64)
        .bind(o.spent.min(i64::MAX as u64) as i64)
        .execute(&mut *conn)
        .await?;
    }
    for o in r.offline_sessions.iter().take(1000) {
        offline_session_seen(conn, r, o, latest, &now_s).await?;
    }
    for (kind, list) in [
        ("refusal", &r.counters.refusals),
        ("tax_service", &r.counters.tax_service_errors),
    ] {
        for c in list {
            sqlx::query(
                "INSERT INTO daily_codes (install_id, day, kind, register_ordinal, code, count) \
                 VALUES (?,?,?,?,?,?) ON CONFLICT(install_id, day, kind, register_ordinal, code) \
                 DO UPDATE SET count = count + excluded.count",
            )
            .bind(id)
            .bind(&day)
            .bind(kind)
            .bind(ordinal(c.register_ordinal))
            .bind(truncate(&c.code, 64))
            .bind(c.count as i64)
            .execute(&mut *conn)
            .await?;
        }
    }
    if let Some(h) = &r.counters.online_sale_latency_ms {
        if h.counts.len() == h.upper_bounds_ms.len() + 1 && h.counts.len() <= 64 {
            let bounds = serde_json::to_string(&h.upper_bounds_ms).unwrap_or_default();
            let old: Option<String> = sqlx::query_scalar(
                "SELECT counts_json FROM daily_latency WHERE install_id = ? AND day = ? AND bounds_json = ?",
            )
            .bind(id)
            .bind(&day)
            .bind(&bounds)
            .fetch_optional(&mut *conn)
            .await?;
            let mut counts = h.counts.clone();
            if let Some(old) = old.and_then(|o| serde_json::from_str::<Vec<u64>>(&o).ok()) {
                for (c, o) in counts.iter_mut().zip(old) {
                    *c += o;
                }
            }
            sqlx::query(
                "INSERT INTO daily_latency (install_id, day, bounds_json, counts_json) VALUES (?,?,?,?) \
                 ON CONFLICT(install_id, day, bounds_json) DO UPDATE SET counts_json = excluded.counts_json",
            )
            .bind(id)
            .bind(&day)
            .bind(&bounds)
            .bind(serde_json::to_string(&counts).unwrap_or_default())
            .execute(&mut *conn)
            .await?;
        }
    }

    for p in &r.problems {
        apply_problem(conn, id, &name, p, now, tz).await?;
    }

    for c in &r.crashes {
        let location = c
            .location
            .as_deref()
            .map(|l| truncate(l, 200))
            .unwrap_or("?");
        let cversion = truncate(&c.version, 64);
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO crash_events (install_id, at, received_at, location, version, \
             fatal, message_sha256) VALUES (?,?,?,?,?,?,?)",
        )
        .bind(id)
        .bind(truncate(&c.at, 64))
        .bind(&now_s)
        .bind(location)
        .bind(cversion)
        .bind(c.fatal)
        .bind(truncate(&c.message_sha256, 64))
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if inserted == 0 {
            continue;
        }
        let backtrace: Vec<&str> = c
            .backtrace
            .iter()
            .take(64)
            .map(|f| truncate(f, 300))
            .collect();
        let message = c.message.as_deref().map(|m| truncate(m, 2000));
        sqlx::query(
            "INSERT INTO crash_groups (location, version, first_at, last_at, count, fatal_count, \
             last_git_sha, last_message, backtrace_json) VALUES (?,?,?,?,1,?,?,?,?) \
             ON CONFLICT(location, version) DO UPDATE SET last_at = excluded.last_at, \
             count = count + 1, fatal_count = fatal_count + excluded.fatal_count, \
             last_git_sha = COALESCE(excluded.last_git_sha, last_git_sha), \
             last_message = COALESCE(excluded.last_message, last_message), \
             backtrace_json = excluded.backtrace_json",
        )
        .bind(location)
        .bind(cversion)
        .bind(&now_s)
        .bind(&now_s)
        .bind(i64::from(c.fatal))
        .bind(c.git_sha.as_deref().map(|s| truncate(s, 64)))
        .bind(message)
        .bind(serde_json::to_string(&backtrace).unwrap_or_default())
        .execute(&mut *conn)
        .await?;
        let key = format!("crash:{location}:{cversion}");
        let fatal = if c.fatal {
            "аварійне завершення"
        } else {
            "паніка задачі"
        };
        let text = format!("[падіння] {name}: {fatal} у {location}, версія {cversion}");
        alerts::enqueue(conn, now, "crash", &key, &text).await?;
    }

    // The gateway counts a call site since its own start: `count` and `first_at` are kept as
    // one pair (both of that run) — the long-run total is the problem journal's.
    for e in &r.log_errors {
        sqlx::query(
            "INSERT INTO log_errors (install_id, location, level, target, count, first_at, last_at, \
             last_message) VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(install_id, location, level) \
             DO UPDATE SET target = excluded.target, count = excluded.count, \
             first_at = excluded.first_at, last_at = excluded.last_at, \
             last_message = excluded.last_message",
        )
        .bind(id)
        .bind(truncate(&e.location, 200))
        .bind(truncate(&e.level, 16))
        .bind(truncate(&e.target, 200))
        .bind(e.count as i64)
        .bind(truncate(&e.first_at, 64))
        .bind(truncate(&e.last_at, 64))
        .bind(e.last_message.as_deref().map(|m| truncate(m, 1000)))
        .execute(&mut *conn)
        .await?;
    }

    if r.consent_level >= 2 {
        for case in r.cases.iter().flatten() {
            let body = serde_json::to_string(case).unwrap_or_default();
            if body.len() > st.cfg.limits.max_case_bytes {
                tracing::warn!(
                    install_id = id,
                    bytes = body.len(),
                    "a case over the cap dropped"
                );
                continue;
            }
            sqlx::query(
                "INSERT INTO cases (install_id, received_at, problem_fingerprint, register_ordinal, \
                 fiscal_number, local_number, bytes, body) VALUES (?,?,?,?,?,?,?,?)",
            )
            .bind(id)
            .bind(&now_s)
            .bind(truncate(&case.problem_fingerprint, 64))
            .bind(case.register_ordinal.map(i64::from))
            .bind(truncate(&case.fiscal_number, 32))
            .bind(case.document.local_number)
            .bind(body.len() as i64)
            .bind(&body)
            .execute(&mut *conn)
            .await?;
        }
        crate::limits::enforce_cases_quota(conn, st.cfg.limits.cases_max_bytes).await?;
    }

    if latest {
        for c in r.companions.iter().take(32) {
            crate::reports::companion_counters_seen(conn, id, c, &day).await?;
            sqlx::query(
                "INSERT INTO companions (install_id, component, version, state, stale, updated_at, \
                 rss_bytes, counters_json, last_errors_json, host_json, received_at) \
                 VALUES (?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(install_id, component) DO UPDATE SET \
                 version = excluded.version, state = excluded.state, stale = excluded.stale, \
                 updated_at = excluded.updated_at, rss_bytes = excluded.rss_bytes, \
                 counters_json = excluded.counters_json, \
                 last_errors_json = excluded.last_errors_json, host_json = excluded.host_json, \
                 received_at = excluded.received_at",
            )
            .bind(id)
            .bind(truncate(&c.component, 64))
            .bind(c.version.as_deref().map(|v| truncate(v, 64)))
            .bind(truncate(&c.state, 16))
            .bind(c.stale)
            .bind(c.updated_at.as_deref().map(|v| truncate(v, 64)))
            .bind(c.rss_bytes.map(|v| v as i64))
            .bind(serde_json::to_string(&c.counters).unwrap_or_default())
            .bind(serde_json::to_string(&c.last_errors).unwrap_or_default())
            .bind(serde_json::to_string(&c.host).unwrap_or_default())
            .bind(&now_s)
            .execute(&mut *conn)
            .await?;
        }
        // A result of the gateway that differs from the reference program's is a problem:
        // one alert per (installation, day, counter).
        if !r.companions.is_empty() {
            let days = crate::reports::companion_day(conn, id, &day).await?;
            for m in crate::reports::mismatches(&days) {
                let text = format!(
                    "[розбіжність] {name}, {}: {} {} ({}) — результат шлюзу не збігся з \
                     еталонною програмою",
                    crate::reports::day_words(&day),
                    m.words,
                    m.count,
                    m.components.join(", ")
                );
                let key = format!("mismatch:{id}:{day}:{}", m.counter);
                alerts::enqueue(conn, now, "mismatch", &key, &text).await?;
            }
        }
    }

    for u in r.user_reports.iter().take(100) {
        sqlx::query(
            "INSERT OR IGNORE INTO user_reports (install_id, at, register_ordinal, text, received_at) \
             VALUES (?,?,?,?,?)",
        )
        .bind(id)
        .bind(truncate(&u.at, 64))
        .bind(u.register_ordinal.map(i64::from))
        .bind(u.text.as_deref().map(|t| truncate(t, 4000)))
        .bind(&now_s)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// One offline session of a report onto its row (schema 12). A newer report's values replace the
/// row's, and one it does not carry leaves what is known; a report older than the one the row was
/// last taken from (it came late) only fills in what is not known. The counts and "held" of a
/// session only grow.
async fn offline_session_seen(
    conn: &mut SqliteConnection,
    r: &Report,
    o: &OfflineSessionTiming,
    latest: bool,
    now_s: &str,
) -> sqlx::Result<()> {
    let id = r.install_id.as_str();
    let key = report_register_key(r, o.register_ordinal);
    let session = truncate(&o.session, 64);
    let reported_at = truncate(&r.sent_at, 64);
    let row_from: Option<String> = sqlx::query_scalar(
        "SELECT reported_at FROM offline_sessions \
         WHERE install_id = ? AND register_key = ? AND session = ?",
    )
    .bind(id)
    .bind(&key)
    .bind(session)
    .fetch_optional(&mut *conn)
    .await?;
    let newer = latest || row_from.is_none_or(|at| at.as_str() <= reported_at);
    // What a report may not carry: the reported value first or the known one first.
    let set = [
        "opened_at",
        "ended_at",
        "ended_as",
        "link_lost_at",
        "went_offline_by",
        "last_failed_probe_at",
        "probes_failed",
        "link_detected_at",
        "returned_by",
        "operator_go_online_at",
        "drain_started_at",
        "drain_finished_at",
        "node_online_at",
        "documents_json",
    ]
    .map(|col| {
        if newer {
            format!("{col} = COALESCE(excluded.{col}, offline_sessions.{col})")
        } else {
            format!("{col} = COALESCE(offline_sessions.{col}, excluded.{col})")
        }
    })
    .join(", ");
    let whole = if newer {
        // The hold too: a report without one says it is over.
        "state = excluded.state, reported_at = excluded.reported_at, \
         held_by = excluded.held_by, held_until = excluded.held_until, "
    } else {
        ""
    };
    let text = |v: &Option<String>| v.as_deref().map(|t| truncate(t, 64).to_string());
    let num = |v: u64| v.min(i64::MAX as u64) as i64;
    sqlx::query(&format!(
        "INSERT INTO offline_sessions (install_id, register_key, session, state, opened_at, \
         ended_at, ended_as, link_lost_at, went_offline_by, last_failed_probe_at, \
         probes_failed, link_detected_at, returned_by, operator_go_online_at, drain_started_at, \
         drain_finished_at, node_online_at, documents_json, drain_interrupts, \
         drain_passes_partial, held, held_by, held_until, reported_at, updated_at) \
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) \
         ON CONFLICT(install_id, register_key, session) DO UPDATE SET {whole}{set}, \
         drain_interrupts = MAX(offline_sessions.drain_interrupts, excluded.drain_interrupts), \
         drain_passes_partial = \
           MAX(offline_sessions.drain_passes_partial, excluded.drain_passes_partial), \
         held = MAX(offline_sessions.held, excluded.held), updated_at = excluded.updated_at"
    ))
    .bind(id)
    .bind(&key)
    .bind(session)
    .bind(truncate(&o.state, 32))
    .bind(text(&o.opened_at))
    .bind(text(&o.ended_at))
    .bind(text(&o.ended_as))
    .bind(text(&o.link_lost_at))
    .bind(text(&o.went_offline_by))
    .bind(text(&o.last_failed_probe_at))
    .bind(o.probes_failed.map(num))
    .bind(text(&o.link_detected_at))
    .bind(text(&o.returned_by))
    .bind(text(&o.operator_go_online_at))
    .bind(text(&o.drain_started_at))
    .bind(text(&o.drain_finished_at))
    .bind(text(&o.node_online_at))
    .bind((!o.documents.is_empty()).then(|| {
        serde_json::to_string(&o.documents.iter().take(256).collect::<Vec<_>>()).unwrap_or_default()
    }))
    .bind(num(o.drain_interrupts))
    .bind(num(o.drain_passes_partial))
    .bind(o.held)
    .bind(text(&o.held_by))
    .bind(o.held_until.as_deref().and_then(parse_ts).map(ts))
    .bind(reported_at)
    .bind(now_s)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn apply_problem(
    conn: &mut SqliteConnection,
    id: &str,
    name: &str,
    p: &prro_telemetry_contract::Problem,
    now: DateTime<Utc>,
    tz: chrono_tz::Tz,
) -> sqlx::Result<()> {
    let fp = truncate(&p.fingerprint, 64);
    let ord = ordinal(p.register_ordinal);
    let version = truncate(&p.gateway_version, 64);
    // The journal's count is cumulative per (fingerprint, register): count the growth only.
    let before: Option<i64> = sqlx::query_scalar(
        "SELECT count FROM journal_counts WHERE install_id = ? AND fingerprint = ? AND register_ordinal = ?",
    )
    .bind(id)
    .bind(fp)
    .bind(ord)
    .fetch_optional(&mut *conn)
    .await?;
    let count = p.count as i64;
    let delta = match before {
        Some(b) if count >= b => count - b,
        _ => count, // first time, or the journal was reset
    };
    sqlx::query(
        "INSERT INTO journal_counts (install_id, fingerprint, register_ordinal, count) VALUES (?,?,?,?) \
         ON CONFLICT(install_id, fingerprint, register_ordinal) DO UPDATE SET count = excluded.count",
    )
    .bind(id)
    .bind(fp)
    .bind(ord)
    .bind(count)
    .execute(&mut *conn)
    .await?;

    let row = sqlx::query(
        "SELECT status, fixed_in_version, regressed_version, last_seen_version FROM problems \
         WHERE fingerprint = ?",
    )
    .bind(fp)
    .fetch_optional(&mut *conn)
    .await?;
    let now_s = ts(now);
    let what = format!(
        "{} {}/{}/{}",
        truncate(&p.class, 32),
        truncate(&p.source, 32),
        truncate(&p.kind, 64),
        truncate(&p.code, 200)
    );
    match row {
        None => {
            sqlx::query(
                "INSERT INTO problems (fingerprint, class, source, kind, code, first_seen_at, \
                 last_seen_at, first_seen_version, last_seen_version, total_count) \
                 VALUES (?,?,?,?,?,?,?,?,?,?)",
            )
            .bind(fp)
            .bind(truncate(&p.class, 32))
            .bind(truncate(&p.source, 32))
            .bind(truncate(&p.kind, 64))
            .bind(truncate(&p.code, 200))
            .bind(&now_s)
            .bind(&now_s)
            .bind(version)
            .bind(version)
            .bind(delta)
            .execute(&mut *conn)
            .await?;
            // A new log warning is no alert of its own: the morning report lists it.
            if !is_log_warning(&p.source, &p.kind) {
                let text = format!("[нове] Нова проблема: {what} — {name}, версія {version}");
                alerts::enqueue(conn, now, "new_problem", &format!("new:{fp}"), &text).await?;
            }
        }
        Some(row) => {
            let status: String = row.get(0);
            let fixed_in: Option<String> = row.get(1);
            let regressed: Option<String> = row.get(2);
            let last_version: String = row.get(3);
            // The class is the gateway's table's, and a newer table may class the same
            // fingerprint otherwise (a warning found to be the surroundings', not ours): the
            // class of a report from the newest version that raised it is taken, an older
            // version's is not (two versions on two PCs do not flip it back and forth).
            let seen_in: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT version FROM problem_occurrences WHERE fingerprint = ?",
            )
            .bind(fp)
            .fetch_all(&mut *conn)
            .await?;
            let newest = seen_in.iter().fold(last_version.as_str(), |a, b| {
                if cmp_versions(b, a) == std::cmp::Ordering::Greater {
                    b.as_str()
                } else {
                    a
                }
            });
            let class_follows = cmp_versions(version, newest) != std::cmp::Ordering::Less;
            sqlx::query(
                "UPDATE problems SET last_seen_at = ?, last_seen_version = ?, \
                 total_count = total_count + ?, class = CASE WHEN ? THEN ? ELSE class END \
                 WHERE fingerprint = ?",
            )
            .bind(&now_s)
            .bind(version)
            .bind(delta)
            .bind(class_follows)
            .bind(truncate(&p.class, 32))
            .bind(fp)
            .execute(&mut *conn)
            .await?;
            let is_regression = status == "fixed"
                && delta > 0
                && fixed_in
                    .as_deref()
                    .is_some_and(|x| cmp_versions(version, x) != std::cmp::Ordering::Less);
            if is_regression && regressed.as_deref() != Some(version) {
                sqlx::query(
                    "UPDATE problems SET regressed_at = ?, regressed_version = ? WHERE fingerprint = ?",
                )
                .bind(&now_s)
                .bind(version)
                .bind(fp)
                .execute(&mut *conn)
                .await?;
                let text = format!(
                    "[регресія] Регресія: {what} — виправлено у {}, але знову у {version} ({name})",
                    fixed_in.unwrap_or_default()
                );
                alerts::enqueue(
                    conn,
                    now,
                    "regression",
                    &format!("regression:{fp}:{version}"),
                    &text,
                )
                .await?;
            }
        }
    }
    if delta > 0 {
        sqlx::query(
            "INSERT INTO problem_occurrences (fingerprint, install_id, register_ordinal, version, day, count) \
             VALUES (?,?,?,?,?,?) ON CONFLICT(fingerprint, install_id, register_ordinal, version, day) \
             DO UPDATE SET count = count + excluded.count",
        )
        .bind(fp)
        .bind(id)
        .bind(ord)
        .bind(version)
        .bind(client_local_day(&p.last_seen_at, now, tz))
        .bind(delta)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

pub const STATUSES: [&str; 4] = ["new", "known", "fixed", "ignored"];

/// Set a problem's status / "fixed in" / note (the page and the CLI both call this). Marking it
/// again clears a past regression. `false` — no such problem or a bad status.
pub async fn set_problem_status(
    pool: &SqlitePool,
    fingerprint: &str,
    status: &str,
    fixed_in: Option<&str>,
    note: Option<&str>,
) -> sqlx::Result<bool> {
    if !STATUSES.contains(&status) {
        return Ok(false);
    }
    let fixed_in = fixed_in.map(str::trim).filter(|v| !v.is_empty());
    if status == "fixed" && fixed_in.is_none() {
        return Ok(false);
    }
    let n = sqlx::query(
        "UPDATE problems SET status = ?, fixed_in_version = ?, note = COALESCE(?, note), \
         regressed_at = NULL, regressed_version = NULL WHERE fingerprint = ?",
    )
    .bind(status)
    .bind(if status == "fixed" { fixed_in } else { None })
    .bind(note.map(|n| truncate(n, 4000)))
    .bind(fingerprint)
    .execute(pool)
    .await?;
    Ok(n.rows_affected() > 0)
}

/// Name an installation (`None` / blank — clear the name). The page's form and
/// `prro-collector set-label` both call this. `false` — no such installation.
pub async fn set_label(
    pool: &SqlitePool,
    install_id: &str,
    label: Option<&str>,
) -> sqlx::Result<bool> {
    let label = label
        .map(|l| truncate(l.trim(), 200))
        .filter(|l| !l.is_empty());
    let n = sqlx::query("UPDATE installations SET label = ? WHERE install_id = ?")
        .bind(label)
        .bind(install_id)
        .execute(pool)
        .await?;
    Ok(n.rows_affected() > 0)
}

/// The form of a business's tax number: `[0-9A-Za-z-]{1,32}`.
pub fn tax_number_ok(t: &str) -> bool {
    (1..=32).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Put a business (its tax number) into a chain (`None` / blank — out of any chain). A chain
/// belongs to the business: deleting an installation leaves it. `false` — not a tax number
/// (`[0-9A-Za-z-]{1,32}`), or nothing to clear.
pub async fn set_chain(
    pool: &SqlitePool,
    tax_number: &str,
    name: Option<&str>,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let t = tax_number.trim();
    if !tax_number_ok(t) {
        return Ok(false);
    }
    let name = name
        .map(|n| truncate(n.trim(), 200))
        .filter(|n| !n.is_empty());
    let n = match name {
        Some(name) => {
            sqlx::query(
                "INSERT INTO chains (tax_number, name, updated_at) VALUES (?, ?, ?) \
             ON CONFLICT(tax_number) DO UPDATE SET name = excluded.name, \
             updated_at = excluded.updated_at",
            )
            .bind(t)
            .bind(name)
            .bind(ts(now))
            .execute(pool)
            .await?
        }
        None => {
            sqlx::query("DELETE FROM chains WHERE tax_number = ?")
                .bind(t)
                .execute(pool)
                .await?
        }
    };
    Ok(n.rows_affected() > 0)
}

/// Remove an installation and everything recorded about it (problem rows that only it raised
/// stay, without its occurrences; the chains stay — they belong to the businesses). `false` —
/// no such installation.
pub async fn delete_installation(pool: &SqlitePool, install_id: &str) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM install_daily_bytes WHERE install_id = ?")
        .bind(install_id)
        .execute(&mut *tx)
        .await?;
    let n = sqlx::query("DELETE FROM installations WHERE install_id = ?")
        .bind(install_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    sqlx::query("PRAGMA incremental_vacuum")
        .fetch_all(pool)
        .await?;
    Ok(n > 0)
}
