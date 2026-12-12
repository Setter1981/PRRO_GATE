//! Writing what arrives: installations, pulses, reports and everything derived from them
//! (registers, counters, problems and their occurrences, crashes, cases, companions, user
//! reports, health) — and the alerts those changes raise. Every function here runs inside the
//! caller's transaction, under the write lock.

use chrono::{DateTime, Timelike, Utc};
use prro_telemetry_contract::{Pulse, PulseEvent, Report};
use sqlx::{Row, SqliteConnection, SqlitePool};

use crate::alerts;
use crate::auth::Identity;
use crate::health::{cmp_versions, install_health, register_health, Health, SHIFT_NEAR_LIMIT_S};
use crate::state::AppState;
use crate::util::{client_day, truncate, ts};

/// Bind a new installation (trust on first use). Nothing for a known one.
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
        let s = &st.cfg.silence;
        sqlx::query(
            "INSERT INTO installations (install_id, secret_sha256, enrollment_key_id, \
             first_seen_at, last_seen_at, time_zone, quiet_from, quiet_to) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(install_id)
        .bind(secret_sha256)
        .bind(key_id)
        .bind(ts(now))
        .bind(ts(now))
        .bind(&s.default_time_zone)
        .bind(&s.default_quiet_from)
        .bind(&s.default_quiet_to)
        .execute(&mut *conn)
        .await?;
        tracing::info!(install_id, key_id, "new installation enrolled");
    }
    Ok(())
}

/// A label for messages: the one we set, or the id's first digits.
pub async fn install_name(conn: &mut SqliteConnection, install_id: &str) -> String {
    let label: Option<String> =
        sqlx::query_scalar("SELECT label FROM installations WHERE install_id = ?")
            .bind(install_id)
            .fetch_optional(&mut *conn)
            .await
            .ok()
            .flatten()
            .flatten();
    match label.filter(|l| !l.trim().is_empty()) {
        Some(l) => format!("{l} ({})", truncate(install_id, 8)),
        None => truncate(install_id, 8).to_string(),
    }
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
    // Alive again: a new silence is a new episode.
    sqlx::query(
        "UPDATE installations SET last_seen_at = ?, current_version = ?, consent_level = ?, \
         silent_alerted_at = NULL WHERE install_id = ?",
    )
    .bind(ts(now))
    .bind(truncate(&pulse.version, 64))
    .bind(i64::from(pulse.consent_level))
    .bind(id)
    .execute(&mut *conn)
    .await?;
    version_seen(conn, id, &pulse.version, now).await
}

async fn version_seen(
    conn: &mut SqliteConnection,
    id: &str,
    version: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO installation_versions (install_id, version, first_seen_at, last_seen_at) \
         VALUES (?, ?, ?, ?) ON CONFLICT(install_id, version) DO UPDATE SET \
         last_seen_at = excluded.last_seen_at",
    )
    .bind(id)
    .bind(truncate(version, 64))
    .bind(ts(now))
    .bind(ts(now))
    .execute(&mut *conn)
    .await?;
    Ok(())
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

/// A reported figure as a column value (SQLite integers are signed).
fn sat(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// "Shift close to 24 h" — once per onset: when a report shows the register's shift at or past
/// [`SHIFT_NEAR_LIMIT_S`] and the previous report did not show this same shift there (below it,
/// absent, or a larger age — a newer shift). Judged on what a report SAYS, never on a stored
/// age growing while the gateway is silent (the PC is off at night after its Z). Runs before
/// the register row is replaced.
async fn shift_near_limit_alert(
    conn: &mut SqliteConnection,
    id: &str,
    name: &str,
    reg: &prro_telemetry_contract::Register,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let Some(age) = reg.shift_age_s.filter(|a| *a >= SHIFT_NEAR_LIMIT_S) else {
        return Ok(());
    };
    let prev: Option<i64> = sqlx::query_scalar(
        "SELECT shift_age_s FROM registers WHERE install_id = ? AND ordinal = ?",
    )
    .bind(id)
    .bind(i64::from(reg.ordinal))
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    let same_episode = prev
        .and_then(|p| u64::try_from(p).ok())
        .is_some_and(|p| p >= SHIFT_NEAR_LIMIT_S && p <= age);
    if same_episode {
        return Ok(());
    }
    let ord = reg.ordinal;
    let text = format!(
        "[зміна ~24 год] {name}: каса №{ord} ФН {}: зміна відкрита {} год {} хв — \
         межа 24 год, закрийте зміну (Z)",
        truncate(&reg.fiscal_number, 32),
        age / 3600,
        age % 3600 / 60
    );
    alerts::enqueue(
        conn,
        now,
        "shift_near_limit",
        &format!("shift24:{id}:{ord}:{}", ts(now)),
        &text,
    )
    .await?;
    Ok(())
}

pub async fn apply_report(
    conn: &mut SqliteConnection,
    st: &AppState,
    r: &Report,
    raw_json: &[u8],
    wire_bytes: usize,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let id = r.install_id.as_str();
    let now_s = ts(now);
    let name = install_name(conn, id).await;
    sqlx::query("INSERT INTO report_receipts (install_id, seq, received_at) VALUES (?, ?, ?)")
        .bind(id)
        .bind(r.seq as i64)
        .bind(&now_s)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "INSERT INTO reports_raw (install_id, seq, received_at, sent_at, schema_version, \
         consent_level, wire_bytes, body) VALUES (?,?,?,?,?,?,?,?)",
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

    let prev =
        sqlx::query("SELECT last_report_seq, health FROM installations WHERE install_id = ?")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
    let prev_seq: Option<i64> = prev.get(0);
    let prev_health: String = prev.get(1);
    let seq = r.seq as i64;
    let latest = prev_seq.is_none_or(|p| seq > p);
    let missing = match prev_seq {
        Some(p) if seq > p + 1 => seq - p - 1,
        _ => 0,
    };
    let version = truncate(&r.gateway.version, 64);
    sqlx::query(
        "UPDATE installations SET last_seen_at = ?, last_report_at = ?, \
         last_report_seq = MAX(COALESCE(last_report_seq, 0), ?), \
         reports_missing = reports_missing + ? WHERE install_id = ?",
    )
    .bind(&now_s)
    .bind(&now_s)
    .bind(seq)
    .bind(missing)
    .bind(id)
    .execute(&mut *conn)
    .await?;
    version_seen(conn, id, version, now).await?;

    // The installation's latest picture — only from its newest report (late ones only count).
    if latest {
        let backup = r.gateway.backup.as_ref();
        sqlx::query(
            "UPDATE installations SET current_version = ?, consent_level = ?, host_json = ?, \
             process_json = ?, clock_skew_ms = ?, backup_enabled = ?, backup_interval_s = ?, \
             backup_age_s = ?, ledger_violations = ? WHERE install_id = ?",
        )
        .bind(version)
        .bind(i64::from(r.consent_level))
        .bind(serde_json::to_string(&r.host).unwrap_or_default())
        .bind(serde_json::to_string(&r.process).unwrap_or_default())
        .bind(r.pc_clock.as_ref().map(|c| c.skew_ms))
        .bind(backup.map(|b| b.enabled))
        .bind(backup.map(|b| sat(b.interval_s)))
        .bind(backup.and_then(|b| b.last_age_s).map(sat))
        .bind(r.gateway.ledger_violations.map(sat))
        .bind(id)
        .execute(&mut *conn)
        .await?;
        let mut healths = Vec::new();
        for reg in &r.registers {
            let (h, why) = register_health(reg);
            healths.push(h);
            let stopped = matches!(
                reg.node_mode.to_ascii_uppercase().as_str(),
                "STOP_MODE" | "BLOCKED"
            );
            shift_near_limit_alert(conn, id, &name, reg, now).await?;
            sqlx::query(
                "INSERT INTO registers (install_id, ordinal, fiscal_number, mode, node_mode, \
                 shift_state, free_offline_codes, offline_seconds_this_month, held_documents, \
                 oldest_non_terminal_age_s, key_expires_in_days, health, health_reasons, \
                 stopped_since, updated_at, shift_age_s, offline_session_age_s) \
                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) \
                 ON CONFLICT(install_id, ordinal) DO UPDATE SET \
                 shift_age_s = excluded.shift_age_s, \
                 offline_session_age_s = excluded.offline_session_age_s, \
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
                 updated_at = excluded.updated_at",
            )
            .bind(id)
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
            .bind(h.as_str())
            .bind(why.join("; "))
            .bind(stopped.then(|| now_s.clone()))
            .bind(&now_s)
            .bind(reg.shift_age_s.map(sat))
            .bind(reg.offline_session_age_s.map(sat))
            .execute(&mut *conn)
            .await?;
        }
        let (h, why) = install_health(r, &healths);
        sqlx::query("UPDATE installations SET health = ?, health_reasons = ? WHERE install_id = ?")
            .bind(h.as_str())
            .bind(why.join("; "))
            .bind(id)
            .execute(&mut *conn)
            .await?;
        if h == Health::Red && prev_health != "red" {
            let key = format!("red:{id}:{}", crate::util::day(now));
            let text = format!("[червоний] {name}: стан червоний — {}", why.join("; "));
            alerts::enqueue(conn, now, "health_red", &key, &text).await?;
        }
    }

    // Counters: on the day the period ended (the client's clock, unless implausible).
    let day = client_day(&r.period.to, now);
    for d in &r.counters.documents {
        sqlx::query(
            "INSERT INTO daily_docs (install_id, day, doc_type, state, count) VALUES (?,?,?,?,?) \
             ON CONFLICT(install_id, day, doc_type, state) DO UPDATE SET count = count + excluded.count",
        )
        .bind(id)
        .bind(&day)
        .bind(truncate(&d.doc_type, 64))
        .bind(truncate(&d.state, 64))
        .bind(d.count as i64)
        .execute(&mut *conn)
        .await?;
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
        apply_problem(conn, id, &name, p, now).await?;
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

    for e in &r.log_errors {
        sqlx::query(
            "INSERT INTO log_errors (install_id, location, level, target, count, first_at, last_at, \
             last_message) VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(install_id, location, level) \
             DO UPDATE SET target = excluded.target, count = excluded.count, \
             last_at = excluded.last_at, last_message = excluded.last_message",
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

async fn apply_problem(
    conn: &mut SqliteConnection,
    id: &str,
    name: &str,
    p: &prro_telemetry_contract::Problem,
    now: DateTime<Utc>,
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
        "SELECT status, fixed_in_version, regressed_version FROM problems WHERE fingerprint = ?",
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
            let text = format!("[нове] Нова проблема: {what} — {name}, версія {version}");
            alerts::enqueue(conn, now, "new_problem", &format!("new:{fp}"), &text).await?;
        }
        Some(row) => {
            let status: String = row.get(0);
            let fixed_in: Option<String> = row.get(1);
            let regressed: Option<String> = row.get(2);
            sqlx::query(
                "UPDATE problems SET last_seen_at = ?, last_seen_version = ?, \
                 total_count = total_count + ? WHERE fingerprint = ?",
            )
            .bind(&now_s)
            .bind(version)
            .bind(delta)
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
        .bind(client_day(&p.last_seen_at, now))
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

/// Remove an installation and everything recorded about it (problem rows that only it raised
/// stay, without its occurrences). `false` — no such installation.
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
