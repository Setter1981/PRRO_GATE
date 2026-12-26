//! The report, built from an EXPLICIT list of typed fields — never by forwarding a row, a
//! payload or a log line. Every string that comes from the ledger passes a token check
//! (`problems::safe_code` / [`num_token`]) or is one of our own constants — except a register's
//! business name, shop name and address, the operator's own words the receipt header prints
//! (and the shop posts), which go out as one line each, cut ([`header_text`]); receipt content
//! and XML are read ONLY for `cases` and ONLY at level 2. The secure database (keys, key
//! passwords, PIN hashes) is never opened here; the install secret goes in a header, never in
//! the body.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use prro_telemetry_contract as c;
use sqlx::SqlitePool;

use super::{companions, crash, logs, rfc3339, sysinfo, TelemetryHandle};
use crate::db::models::enums::DocState;
use crate::db::repositories::fiscal_documents::allowed_transition;
use crate::problems::{safe_code, store, tally};

/// The document states that end a document for good — the sinks of the document state
/// machine: no edge of [`allowed_transition`] leaves them. Derived, never listed:
/// `OFFLINE_LOCAL_ACK` rests until the drain moves it on and is not one.
pub fn final_states() -> Vec<DocState> {
    DocState::ALL
        .iter()
        .copied()
        .filter(|from| {
            !DocState::ALL
                .iter()
                .any(|to| allowed_transition(*from, *to))
        })
        .collect()
}

/// [`final_states`] as an SQL list of literals (our own constants).
fn final_states_sql() -> String {
    final_states()
        .iter()
        .map(|s| format!("'{}'", s.as_str()))
        .collect::<Vec<_>>()
        .join(",")
}

/// Upper bounds of the online-sale latency histogram (ms).
pub const LATENCY_BOUNDS_MS: [u64; 6] = [250, 500, 1000, 2000, 5000, 10_000];
/// Most journal rows per report.
pub const MAX_PROBLEMS: i64 = 500;

/// What the report needs besides the database.
pub struct Inputs<'a> {
    pub handle: &'a TelemetryHandle,
    pub level: u8,
    pub now: DateTime<Utc>,
    /// The refusal totals at the previous report.
    pub refusals_before: &'a BTreeMap<(String, String), u64>,
    pub clock: Option<crate::runtime::clock_check::ClockStatus>,
}

/// A report and the read positions to move once it is queued.
pub struct Built {
    pub report: c::Report,
    /// The JSON exactly as it will be sent.
    pub json: Vec<u8>,
    pub problems_rev: i64,
    pub refusals_now: BTreeMap<(String, String), u64>,
    pub crash_seen: Option<String>,
    pub user_report_seen: i64,
}

/// Longest business name / shop name / address sent (characters).
pub const MAX_HEADER_TEXT_CHARS: usize = 120;

/// A receipt-header text (business name, shop name, address) as one line: control characters and runs of
/// white space become one space, cut at [`MAX_HEADER_TEXT_CHARS`]; empty — nothing.
pub fn header_text(s: &str) -> Option<String> {
    let one_line = s
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let cut: String = one_line.chars().take(MAX_HEADER_TEXT_CHARS).collect();
    (!cut.is_empty()).then_some(cut)
}

/// A number-like token from the tax service (`[0-9A-Za-z-]{1,32}`), else nothing.
pub fn num_token(s: &str) -> Option<String> {
    let s = s.trim();
    ((1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then(|| s.to_string())
}

fn tok(s: &str) -> String {
    safe_code(s).unwrap_or("OTHER").to_string()
}

fn age_secs(now: DateTime<Utc>, sqlite_ts: &str) -> Option<u64> {
    let t = chrono::NaiveDateTime::parse_from_str(sqlite_ts, store::TS_FORMAT)
        .ok()
        .map(|n| n.and_utc())
        .or_else(|| {
            DateTime::parse_from_rfc3339(sqlite_ts)
                .ok()
                .map(|t| t.with_timezone(&Utc))
        })?;
    u64::try_from((now - t).num_seconds()).ok()
}

async fn meta_i64(pool: &SqlitePool, key: &str) -> sqlx::Result<i64> {
    Ok(store::meta_get(pool, key)
        .await?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0))
}

/// The registers' ordinals (by the order they were added).
pub async fn ordinals(pool: &SqlitePool) -> sqlx::Result<Vec<(String, String)>> {
    sqlx::query_as(
        "SELECT fiscal_number, fiscal_mode FROM fiscal_number_config \
         ORDER BY created_at ASC, fiscal_number ASC",
    )
    .fetch_all(pool)
    .await
}

/// What names a register to a person — the receipt header's business name and tax number, shop
/// name and address — as they leave this PC (checked, one line each).
#[derive(Debug, Clone, Default)]
struct Names {
    fiscal_number: String,
    tax_number: Option<String>,
    org_name: Option<String>,
    point_name: Option<String>,
    address: Option<String>,
}

/// [`Names`] by the stored fiscal number (`fiscal_number_config`, read only): the ONE source of
/// the report ([`build`]) and of the admission card ([`card`]).
async fn register_names(pool: &SqlitePool) -> sqlx::Result<BTreeMap<String, Names>> {
    type Row = (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT fiscal_number, tax_number, org_name, point_name, org_address \
         FROM fiscal_number_config",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(f, tax, org, point, address)| {
            let names = Names {
                fiscal_number: num_token(&f).unwrap_or_default(),
                tax_number: num_token(&tax),
                org_name: org.as_deref().and_then(header_text),
                point_name: point.as_deref().and_then(header_text),
                address: address.as_deref().and_then(header_text),
            };
            (f, names)
        })
        .collect())
}

/// The card an installation that waits for admission sends INSTEAD of its reports: who it is
/// and whose registers it has, nothing else.
pub async fn card(pool: &SqlitePool, install_id: &str) -> sqlx::Result<c::AdmissionCard> {
    let mut names = register_names(pool).await?;
    let registers = ordinals(pool)
        .await?
        .into_iter()
        .filter_map(|(f, _)| names.remove(&f))
        .map(|n| c::AdmissionCardRegister {
            fiscal_number: n.fiscal_number,
            tax_number: n.tax_number,
            org_name: n.org_name,
        })
        .collect();
    Ok(c::AdmissionCard {
        schema_version: c::SCHEMA_VERSION,
        install_id: install_id.to_string(),
        version: crate::problems::gateway_version(),
        build: Some(super::BUILD.to_string()),
        target: Some(super::TARGET.to_string()),
        registers,
    })
}

/// A register's settings in force, each through the function the product itself asks (no row: its
/// default). One that could not be read is left out; the report goes without it.
async fn register_settings(
    pool: &SqlitePool,
    h: &TelemetryHandle,
    fiscal_number: &str,
) -> c::RegisterSettings {
    use crate::db::repositories::{cash_carry_settings, excise_sale_settings};
    let excise = excise_sale_settings::get(pool, fiscal_number).await.ok();
    let cash = cash_carry_settings::get(pool, fiscal_number).await.ok();
    c::RegisterSettings {
        excise_allowed: excise.map(|e| e.allowed),
        excise_whole_units_only: excise.map(|e| e.whole_units_only),
        cash_between_shifts: cash.map(|mode| mode.as_db_str().to_string()),
        offline_limits_lifted: Some(h.offline_limits_lifted),
        auto_code_request: Some(h.auto_code_request),
    }
}

/// [`build_in_loop`] of a report that says neither its pace, nor the updates' channel, nor the
/// holds of ordered offlines.
pub async fn build(pool: &SqlitePool, i: Inputs<'_>) -> anyhow::Result<Built> {
    build_in_loop(pool, i, None, None, None).await
}

/// Build the report; `pace` — the interval between reports in force, as the loop keeps it;
/// `updates` — what the update controller says of itself; `actions` — the running service's
/// operator actions, asked whether a register's hold stands (only a running service knows).
pub async fn build_in_loop(
    pool: &SqlitePool,
    i: Inputs<'_>,
    pace: Option<c::ReportPace>,
    updates: Option<c::Updates>,
    actions: Option<&crate::operator_actions::ActionRunner>,
) -> anyhow::Result<Built> {
    let h = i.handle;
    let level2 = i.level >= 2;
    let (install_id, _secret) = super::install_identity(pool).await?;
    let seq = u64::try_from(meta_i64(pool, super::META_SEQ).await? + 1).unwrap_or(1);
    let period_from = match store::meta_get(pool, super::META_PERIOD_FROM).await? {
        Some(from) => from,
        // The first report since consent was switched on: from that moment, or from this
        // process's start when that is later (consent was on before it started).
        None => {
            let on = store::meta_get(pool, super::META_CONSENT_ON_AT)
                .await?
                .and_then(|t| DateTime::parse_from_rfc3339(&t).ok())
                .map(|t| t.with_timezone(&Utc));
            rfc3339(on.map_or(h.started_at, |t| t.max(h.started_at)))
        }
    };
    let to = rfc3339(i.now);
    let finals = final_states_sql();

    // Registers.
    let regs = ordinals(pool).await?;
    let mut names = register_names(pool).await?;
    let ordinal_of: BTreeMap<String, u32> = regs
        .iter()
        .enumerate()
        .map(|(n, (f, _))| (f.clone(), u32::try_from(n + 1).unwrap_or(u32::MAX)))
        .collect();
    let mut registers = Vec::new();
    let mut offline_codes = Vec::new();
    let mut offline_sessions = Vec::new();
    for (n, (fiscal_number, mode)) in regs.iter().enumerate() {
        let node: Option<(String, String, i64)> = sqlx::query_as(
            "SELECT mode, shift_state, current_month_offline_seconds FROM node_state \
             WHERE fiscal_number = ?",
        )
        .bind(fiscal_number)
        .fetch_optional(pool)
        .await?;
        let free =
            crate::db::repositories::offline_sessions::usable_codes(pool, fiscal_number).await?;
        let held: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM delivery_reservation WHERE fiscal_number = ? \
             AND state = 'OUTCOME_OBSERVED' AND apply_state = 'PENDING_APPLY'",
        )
        .bind(fiscal_number)
        .fetch_one(pool)
        .await?;
        let oldest: Option<String> = sqlx::query_scalar(&format!(
            "SELECT MIN(updated_at) FROM fiscal_documents WHERE fiscal_number = ? \
             AND state IN ({})",
            crate::problems::journal::NON_TERMINAL_STATES
                .iter()
                .map(|s| format!("'{s}'"))
                .collect::<Vec<_>>()
                .join(",")
        ))
        .bind(fiscal_number)
        .fetch_one(pool)
        .await?;
        // Its offline codes in the period: received from the tax service — the counts of the
        // code requests' audit rows (stored new; given again and already held) — and spent
        // (a document used them). A row that does not read as JSON counts nothing.
        let (received, deduped): (i64, i64) = sqlx::query_as(
            "SELECT \
               COALESCE(SUM(CASE WHEN json_valid(event_payload_json) \
                 THEN CAST(json_extract(event_payload_json, '$.inserted') AS INTEGER) END), 0), \
               COALESCE(SUM(CASE WHEN json_valid(event_payload_json) \
                 THEN CAST(json_extract(event_payload_json, '$.deduped') AS INTEGER) END), 0) \
             FROM audit_log WHERE entity_type = 'node_state' AND entity_id = ? \
               AND event_type = ? \
               AND julianday(created_at) >= julianday(?) AND julianday(created_at) < julianday(?)",
        )
        .bind(fiscal_number)
        .bind(crate::services::offline_sync::offline_code_replenish::EVENT_CODES_RECEIVED)
        .bind(&period_from)
        .bind(&to)
        .fetch_one(pool)
        .await?;
        let spent: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? \
             AND consumed_at IS NOT NULL \
             AND julianday(consumed_at) >= julianday(?) AND julianday(consumed_at) < julianday(?)",
        )
        .bind(fiscal_number)
        .bind(&period_from)
        .bind(&to)
        .fetch_one(pool)
        .await?;
        let codes = c::OfflineCodes {
            register_ordinal: u32::try_from(n + 1).unwrap_or(u32::MAX),
            received: u64::try_from(received).unwrap_or(0),
            deduped: u64::try_from(deduped).unwrap_or(0),
            spent: u64::try_from(spent).unwrap_or(0),
        };
        if codes.received + codes.deduped + codes.spent > 0 {
            offline_codes.push(codes);
        }
        // How many of its documents are not in a final state now (in flight, or resting
        // offline until the drain): the period counts below hold final documents only.
        let not_final: i64 = sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? \
             AND state NOT IN ({finals})"
        ))
        .bind(fiscal_number)
        .fetch_one(pool)
        .await?;
        // Ever worked: a shift row of this register exists (an index seek on
        // `ix_shifts_fn_state`; read only, outside every write transaction).
        let shift_ever_opened: i64 =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM shifts WHERE fiscal_number = ?)")
                .bind(fiscal_number)
                .fetch_one(pool)
                .await?;
        // Its DETACHED shifts — closed offline, the Z not yet with the tax service, the next shift
        // opened after them (a long outage); sent only when there are any.
        let detached = crate::db::repositories::shifts::detached_for_fn(pool, fiscal_number)
            .await?
            .len();
        let (node_mode, shift_state, offline_secs) =
            node.unwrap_or_else(|| ("UNKNOWN".into(), "UNKNOWN".into(), 0));
        // When the current shift was opened: the admin page's own read-only projection (the
        // business time of the shift's SHIFT_OPEN document) — asked only while a shift is
        // neither closed nor never opened; re-formatted by us (RFC 3339 UTC), else nothing.
        let shift_opened_at = if matches!(shift_state.as_str(), "CLOSED" | "CREATED" | "UNKNOWN") {
            None
        } else {
            crate::db::repositories::register_views::current_shift_opening(pool, fiscal_number)
                .await?
                .and_then(|s| s.opened_at)
                .and_then(|t| DateTime::parse_from_rfc3339(t.trim()).ok())
                .map(|t| t.with_timezone(&Utc))
        };
        let named = names.remove(fiscal_number).unwrap_or_default();
        registers.push(c::Register {
            ordinal: u32::try_from(n + 1).unwrap_or(u32::MAX),
            fiscal_number: named.fiscal_number,
            mode: if mode == "test" { "test" } else { "production" }.to_string(),
            node_mode: tok(&node_mode),
            shift_state: tok(&shift_state),
            free_offline_codes: u64::try_from(free).unwrap_or(0),
            offline_seconds_this_month: u64::try_from(offline_secs).unwrap_or(0),
            held_documents: u64::try_from(held).unwrap_or(0),
            oldest_non_terminal_age_s: oldest.as_deref().and_then(|t| age_secs(i.now, t)),
            not_final_documents: Some(u64::try_from(not_final).unwrap_or(0)),
            key_expires_in_days: h
                .registry
                .as_ref()
                .and_then(|r| {
                    r.current()
                        .get(fiscal_number)
                        .and_then(|b| b.soonest_key_expiry())
                })
                .map(|t| (t - i.now).num_days()),
            shift_ever_opened: Some(shift_ever_opened != 0),
            shift_opened_at: shift_opened_at.map(rfc3339),
            shift_open_s: shift_opened_at
                .and_then(|t| u64::try_from((i.now - t).num_seconds()).ok()),
            tax_number: named.tax_number,
            org_name: named.org_name,
            point_name: named.point_name,
            address: named.address,
            detached_shifts: (detached > 0).then(|| u64::try_from(detached).unwrap_or(u64::MAX)),
            settings: Some(register_settings(pool, h, fiscal_number).await),
            // The cashiers whose keys are loaded; a register without one has no binding.
            cashiers: h.registry.as_ref().map(|r| {
                r.current().get(fiscal_number).map_or(0, |b| {
                    u32::try_from(b.loaded_operator_count()).unwrap_or(u32::MAX)
                })
            }),
        });
        // Its offline sessions with the moments of their stages (read only).
        let hold = match actions {
            Some(actions) => actions.standing_hold(fiscal_number).await?,
            None => None,
        };
        offline_sessions.extend(
            super::offline_sessions::for_register(
                pool,
                fiscal_number,
                u32::try_from(n + 1).unwrap_or(u32::MAX),
                &period_from,
                i.now,
                hold.as_ref(),
            )
            .await?,
        );
    }

    // Counters for the period: the documents that reached a final state in it (a final
    // document's last change is the one that made it final), per register — each document
    // once, in the period it ended in; one still in flight or resting offline is not here
    // (`not_final_documents` of its register says how many).
    let docs: Vec<(String, String, String, i64)> = sqlx::query_as(&format!(
        "SELECT fiscal_number, doc_type, state, COUNT(*) FROM fiscal_documents \
         WHERE state IN ({finals}) \
           AND julianday(updated_at) >= julianday(?) AND julianday(updated_at) < julianday(?) \
         GROUP BY fiscal_number, doc_type, state ORDER BY fiscal_number, doc_type, state"
    ))
    .bind(&period_from)
    .bind(&to)
    .fetch_all(pool)
    .await?;
    let refusals_now = tally::totals();
    let refusals = tally::growth(i.refusals_before, &refusals_now)
        .into_iter()
        .map(|((f, code), n)| c::CodeCount {
            register_ordinal: ordinal_of.get(&f).copied(),
            code: tok(&code),
            count: n,
        })
        .collect();
    let dps: Vec<(String, Option<i64>, String, i64)> = sqlx::query_as(
        "SELECT fd.fiscal_number, tt.server_status_code, tt.outcome_kind, COUNT(*) \
         FROM transport_trace tt JOIN fiscal_documents fd ON fd.document_id = tt.document_id \
         WHERE tt.outcome_kind IS NOT NULL AND tt.outcome_kind <> 'OK' \
           AND julianday(tt.started_at) >= julianday(?) AND julianday(tt.started_at) < julianday(?) \
         GROUP BY 1, 2, 3",
    )
    .bind(&period_from)
    .bind(&to)
    .fetch_all(pool)
    .await?;
    let latencies: Vec<i64> = sqlx::query_scalar(
        "SELECT CAST((julianday(tt.wire_call_finished_at) - julianday(tt.wire_call_started_at)) \
                     * 86400000.0 AS INTEGER) \
         FROM transport_trace tt JOIN fiscal_documents fd ON fd.document_id = tt.document_id \
         WHERE tt.outcome_kind = 'OK' AND fd.doc_type = 'SELL' AND fd.fs_mode = 'ONLINE' \
           AND julianday(tt.started_at) >= julianday(?) AND julianday(tt.started_at) < julianday(?) \
           AND tt.wire_call_finished_at IS NOT NULL",
    )
    .bind(&period_from)
    .bind(&to)
    .fetch_all(pool)
    .await?;
    let histogram = (!latencies.is_empty()).then(|| {
        let mut counts = vec![0u64; LATENCY_BOUNDS_MS.len() + 1];
        for ms in latencies {
            let ms = u64::try_from(ms).unwrap_or(0);
            let slot = LATENCY_BOUNDS_MS
                .iter()
                .position(|b| ms <= *b)
                .unwrap_or(LATENCY_BOUNDS_MS.len());
            counts[slot] += 1;
        }
        c::Histogram {
            upper_bounds_ms: LATENCY_BOUNDS_MS.to_vec(),
            counts,
        }
    });
    let counters = c::Counters {
        documents: docs
            .into_iter()
            .map(|(f, t, s, n)| c::DocCount {
                register_ordinal: ordinal_of.get(&f).copied(),
                doc_type: tok(&t),
                state: tok(&s),
                count: u64::try_from(n).unwrap_or(0),
            })
            .collect(),
        refusals,
        tax_service_errors: dps
            .into_iter()
            .map(|(f, code, kind, n)| c::CodeCount {
                register_ordinal: ordinal_of.get(&f).copied(),
                code: code.map(|c| c.to_string()).unwrap_or_else(|| tok(&kind)),
                count: u64::try_from(n).unwrap_or(0),
            })
            .collect(),
        online_sale_latency_ms: histogram,
        offline_codes,
    };

    // The journal rows changed since the last report.
    let since = meta_i64(pool, super::META_PROBLEMS_REV).await?;
    let rows = store::changed_since(pool, since, MAX_PROBLEMS).await?;
    let problems_rev = rows.iter().map(|r| r.rev).max().unwrap_or(since);
    let mut problems = Vec::new();
    let mut case_docs: Vec<(String, String, Vec<u8>, bool)> = Vec::new();
    for r in &rows {
        let document = match &r.last_document_id {
            Some(doc) => doc_ref(pool, doc).await?,
            None => None,
        };
        if let Some(doc) = &r.last_document_id {
            let neighbour = matches!(r.source.as_str(), "DPS" | "LEDGER" | "WATCHDOG");
            case_docs.push((
                r.fingerprint.clone(),
                r.fiscal_number.clone(),
                doc.clone(),
                neighbour,
            ));
        }
        problems.push(c::Problem {
            fingerprint: r.fingerprint.clone(),
            class: r.class().as_str().to_string(),
            source: r.source.clone(),
            kind: tok(&r.kind),
            code: if r.source == "CRASH" || r.source == "LOG" {
                crate::problems::safe_location(&r.code).unwrap_or_default()
            } else {
                safe_code(&r.code).unwrap_or("").to_string()
            },
            register_ordinal: ordinal_of.get(&r.fiscal_number).copied(),
            count: u64::try_from(r.count).unwrap_or(0),
            first_seen_at: r.first_seen_at.clone(),
            last_seen_at: r.last_seen_at.clone(),
            gateway_version: r.gateway_version.clone(),
            document,
        });
    }

    // Crashes not reported yet.
    let crash_after = store::meta_get(pool, "telemetry.crash_seen").await?;
    let records = crash::read_records(&h.crashes_dir);
    let mut crash_seen = None;
    let crashes = records
        .into_iter()
        .filter(|(name, _)| crash_after.as_deref().is_none_or(|a| name.as_str() > a))
        .map(|(name, r)| {
            crash_seen = Some(name);
            c::Crash {
                at: r.at,
                version: r.version,
                git_sha: r.git_sha,
                thread: r.thread.map(|t| t.chars().take(64).collect()),
                location: r
                    .location
                    .as_deref()
                    .and_then(crate::problems::safe_location),
                message_sha256: crash::message_sha256(&r.message),
                message: level2.then_some(r.message),
                backtrace: r.backtrace,
                fatal: r.pid != std::process::id(),
            }
        })
        .collect();

    // Log call sites active in the period.
    let from_t = DateTime::parse_from_rfc3339(&period_from)
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or(h.started_at);
    let log_errors = logs::snapshot()
        .into_iter()
        .filter(|s| s.last_at >= from_t)
        .map(|s| c::LogError {
            target: s.target.to_string(),
            location: crate::problems::safe_location(&s.location).unwrap_or_default(),
            level: s.level.to_string(),
            count: s.count,
            first_at: rfc3339(s.first_at),
            last_at: rfc3339(s.last_at),
            last_message: if level2 { s.last_message } else { None },
        })
        .collect();

    // Companions.
    let companions = companions::read_all(&h.companions_dir, i.now)
        .into_iter()
        .filter_map(|seen| match seen {
            companions::Seen::Ok {
                mut companion,
                texts,
            } => {
                if level2 {
                    for (e, t) in companion.last_errors.iter_mut().zip(texts) {
                        e.text = Some(t.chars().take(500).collect());
                    }
                }
                Some(companion)
            }
            companions::Seen::NoData(_) => None,
        })
        .collect();

    // Operator reports.
    let user_after = meta_i64(pool, "telemetry.user_report_seen").await?;
    let user_rows: Vec<(i64, String, String, String)> = sqlx::query_as(
        "SELECT report_id, created_at, fiscal_number, text FROM user_reports \
         WHERE report_id > ? ORDER BY rowid LIMIT 50",
    )
    .bind(user_after)
    .fetch_all(pool)
    .await?;
    let user_report_seen = user_rows.iter().map(|r| r.0).max().unwrap_or(user_after);
    let user_reports = user_rows
        .into_iter()
        .map(|(_, at, f, text)| c::UserReport {
            at,
            register_ordinal: ordinal_of.get(&f).copied(),
            text: level2.then_some(text),
        })
        .collect();

    // Process and host.
    let mem = sysinfo::process_memory();
    let starts: Vec<String> = store::meta_get(pool, crate::problems::journal::META_STARTS)
        .await?
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let day_ago = i.now - chrono::Duration::hours(24);
    let process = c::Process {
        pid: std::process::id(),
        started_at: rfc3339(h.started_at),
        uptime_s: u64::try_from((i.now - h.started_at).num_seconds()).unwrap_or(0),
        starts_last_24h: Some(
            u32::try_from(
                starts
                    .iter()
                    .filter_map(|s| DateTime::parse_from_rfc3339(s).ok())
                    .filter(|t| t.with_timezone(&Utc) >= day_ago)
                    .count(),
            )
            .unwrap_or(u32::MAX),
        ),
        previous_stop: store::meta_get(pool, crate::problems::journal::META_PREVIOUS_STOP)
            .await?
            .filter(|s| matches!(s.as_str(), "graceful" | "unclean" | "crash")),
        rss_bytes: mem.rss,
        rss_peak_bytes: mem.rss_peak,
        threads: mem.threads,
        open_handles: sysinfo::open_handles(),
        db_main_bytes: sysinfo::file_size(&h.db_path),
        db_secure_bytes: sysinfo::file_size(&h.secure_db_path),
        wal_bytes: sysinfo::wal_bytes(&h.db_path, &h.secure_db_path),
        data_disk_free_bytes: sysinfo::volume(&h.db_path).1,
        telemetry_queue_bytes: Some(super::queue::total_bytes(&h.queue_dir)),
        telemetry_dropped: u64::try_from(meta_i64(pool, super::META_DROPPED).await?).unwrap_or(0),
        telemetry_set_aside: u64::try_from(meta_i64(pool, super::META_SET_ASIDE).await?)
            .unwrap_or(0),
    };

    // Level 2: the problem documents in full, bounded.
    let (cases, cases_dropped) = if level2 {
        let max = usize::try_from(h.cfg.max_cases_per_report).unwrap_or(5);
        let mut cases = Vec::new();
        let mut dropped = 0u64;
        for (fingerprint, fiscal_number, doc, neighbour) in case_docs {
            if cases.len() >= max {
                dropped += 1;
                continue;
            }
            if let Some(case) = build_case(
                pool,
                &fingerprint,
                &fiscal_number,
                &doc,
                neighbour,
                h.cfg.max_case_bytes,
                &ordinal_of,
            )
            .await?
            {
                cases.push(case);
            }
        }
        (Some(cases), dropped)
    } else {
        (None, 0)
    };

    let pc_clock = i.clock.and_then(|s| s.last).map(|j| c::PcClock {
        skew_ms: j.skew_ms,
        checked_at: rfc3339(j.at),
    });

    let report = c::Report {
        schema_version: c::SCHEMA_VERSION,
        consent_level: i.level.min(2),
        install_id,
        seq,
        sent_at: to.clone(),
        period: c::Period {
            from: period_from,
            to,
        },
        gateway: c::Gateway {
            version: crate::problems::gateway_version(),
            git_sha: crate::problems::git_sha().map(str::to_string),
            started_at: rfc3339(h.started_at),
            uptime_s: u64::try_from((i.now - h.started_at).num_seconds()).unwrap_or(0),
            build: Some(super::BUILD.to_string()),
            target: Some(super::TARGET.to_string()),
        },
        host: sysinfo::host(&h.db_path, level2),
        process,
        registers,
        counters,
        problems,
        crashes,
        log_errors,
        companions,
        pc_clock,
        cases,
        cases_dropped,
        user_reports,
        offline_sessions,
        pace,
        updates,
        offline_wishes: crate::services::offline_sync::collector_wish::for_report(pool).await?,
    };
    let json = serde_json::to_vec_pretty(&report)?;
    Ok(Built {
        report,
        json,
        problems_rev,
        refusals_now,
        crash_seen,
        user_report_seen,
    })
}

async fn doc_ref(pool: &SqlitePool, doc: &[u8]) -> sqlx::Result<Option<c::DocRef>> {
    type DocRow = (i64, Option<String>, Option<i64>, String, String);
    let row: Option<DocRow> = sqlx::query_as(
        "SELECT lnd, server_fiscal_no, offline_fiscal_no, doc_type, state \
         FROM fiscal_documents WHERE document_id = ?",
    )
    .bind(doc)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(lnd, sfn, ofn, t, s)| c::DocRef {
        local_number: lnd,
        fiscal_number: sfn.as_deref().and_then(num_token),
        offline_fiscal_number: ofn,
        doc_type: tok(&t),
        state: tok(&s),
    }))
}

fn cap(s: String, max: usize, truncated: &mut bool) -> String {
    if s.len() <= max {
        return s;
    }
    *truncated = true;
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

async fn case_document(
    pool: &SqlitePool,
    doc: &[u8],
    part_cap: usize,
    truncated: &mut bool,
) -> sqlx::Result<Option<(c::CaseDocument, String, i64)>> {
    type Row = (
        i64,
        String,
        String,
        String,
        String,
        Option<String>,
        Option<i64>,
        String,
        String,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT lnd, doc_type, state, fs_mode, business_ts, server_fiscal_no, offline_fiscal_no, \
                payload_json, fiscal_number FROM fiscal_documents WHERE document_id = ?",
    )
    .bind(doc)
    .fetch_optional(pool)
    .await?;
    let Some((lnd, doc_type, state, fs_mode, business_ts, sfn, ofn, payload, fiscal_number)) = row
    else {
        return Ok(None);
    };
    let xml: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT content FROM document_files WHERE document_id = ? AND kind = 'PAYLOAD_XML'",
    )
    .bind(doc)
    .fetch_optional(pool)
    .await?;
    let entity = uuid::Uuid::from_slice(doc)
        .map(|u| format!("DocumentId({u})"))
        .unwrap_or_default();
    let history: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT created_at, event_type, severity FROM audit_log \
         WHERE entity_type = 'fiscal_document' AND entity_id = ? ORDER BY rowid LIMIT 100",
    )
    .bind(&entity)
    .fetch_all(pool)
    .await?;
    type Ans = (
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
    );
    let answers: Vec<Ans> = sqlx::query_as(
        "SELECT attempt_no, started_at, completed_at, outcome_kind, server_status_code, \
                error_message FROM transport_trace WHERE document_id = ? ORDER BY attempt_no LIMIT 50",
    )
    .bind(doc)
    .fetch_all(pool)
    .await?;
    Ok(Some((
        c::CaseDocument {
            local_number: lnd,
            doc_type,
            state,
            fs_mode,
            business_ts,
            fiscal_number: sfn,
            offline_fiscal_number: ofn,
            command_json: Some(cap(payload, part_cap, truncated)),
            unsigned_xml: xml.map(|x| {
                cap(
                    String::from_utf8_lossy(&x).into_owned(),
                    part_cap,
                    truncated,
                )
            }),
            state_history: history
                .into_iter()
                .map(|(at, event, severity)| c::StateEvent {
                    at,
                    event,
                    severity,
                })
                .collect(),
            tax_service_answers: answers
                .into_iter()
                .map(|(n, s, f, k, code, m)| c::Answer {
                    attempt_no: n,
                    started_at: s,
                    finished_at: f,
                    outcome_kind: k,
                    status_code: code,
                    message: m,
                })
                .collect(),
        },
        fiscal_number,
        lnd,
    )))
}

async fn build_case(
    pool: &SqlitePool,
    fingerprint: &str,
    fiscal_number: &str,
    doc: &[u8],
    neighbour: bool,
    max_case_bytes: u64,
    ordinal_of: &BTreeMap<String, u32>,
) -> sqlx::Result<Option<c::Case>> {
    let part_cap = usize::try_from(max_case_bytes / 4)
        .unwrap_or(64 * 1024)
        .max(1024);
    let mut truncated = false;
    let Some((document, doc_fn, lnd)) = case_document(pool, doc, part_cap, &mut truncated).await?
    else {
        return Ok(None);
    };
    let mut neighbours = Vec::new();
    if neighbour && lnd > 1 {
        let prev: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT document_id FROM fiscal_documents WHERE fiscal_number = ? AND lnd = ?",
        )
        .bind(&doc_fn)
        .bind(lnd - 1)
        .fetch_optional(pool)
        .await?;
        if let Some(prev) = prev {
            if let Some((d, _, _)) = case_document(pool, &prev, part_cap, &mut truncated).await? {
                neighbours.push(d);
            }
        }
    }
    let register = if fiscal_number.is_empty() {
        doc_fn
    } else {
        fiscal_number.to_string()
    };
    Ok(Some(c::Case {
        problem_fingerprint: fingerprint.to_string(),
        register_ordinal: ordinal_of.get(&register).copied(),
        fiscal_number: register,
        document,
        neighbours,
        truncated,
    }))
}
