//! "Діагностика" — ONE plain text a technician reads out (or sends) to support, and the
//! "Перевірити зв'язок з ДПС" button of each register.
//!
//! **The report** is assembled only from what the service already computes — the register
//! status projection ([`build_status`]), the time budgets, the maintenance page's held
//! documents and last critical event, the loaded certificates, the PC-clock check, the backup
//! snapshots, the config the service runs with — and from the last live check of each
//! register. It carries no secret: no key password, no key path, no PIN or PIN hash, no
//! cashier tax number, no receipt content, an address only as `scheme://host:port`. The page
//! has no scripts (the CSP forbids them), so the report is a read-only text field — click in
//! it, Ctrl+A, Ctrl+C — and "Скопіювати" opens the very same text as plain text
//! (`/diahnostyka.txt`).
//!
//! **The live check** is the service's ([`ActionRunner::probe_dps`], module
//! [`crate::services::dps_probe`]): read-only requests, under the register's write lease,
//! refused in the states that module lists, bounded in time. This page adds the cooldown —
//! one check per register per [`COOLDOWN_SECONDS`] — and keeps the last result of each register
//! (in memory) for the report.
//!
//! [`build_status`]: crate::runtime::ingress::server::build_status
//! [`ActionRunner::probe_dps`]: crate::operator_actions::ActionRunner::probe_dps

use std::collections::HashMap;

use axum::extract::{Form, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};

use super::glossary::{self, Tone};
use super::html::{self, esc, hours_minutes, kyiv, kyiv_secs, kyiv_str, plural, Section};
use super::pages::{
    active_names, cashier_names, cert_info, internal_error, loaded_certs, now, session,
    signed_in_page_in, to_login,
};
use super::security::Session;
use super::AdminUiState;
use crate::config::ListenerKind;
use crate::db::models::enums::FiscalMode;
use crate::db::repositories::fiscal_number_config::{self, FnConfig};
use crate::db::repositories::{operators::OperatorRow, register_views};
use crate::doctor::live::{self, CertWindowVerdict, KeyRoleVerdict, LedgerSyncVerdict, ServerTip};
use crate::operator_actions::Entry;
use crate::runtime::ingress::server::{build_status_at, key_valid_to_in, StatusBuildError};
use crate::services::dps_probe::{ProbeOutcome, ProbeReport, Refusal, COOLDOWN_SECONDS};
use crate::services::time_budget::{self, OFFLINE_SESSION_MAX_SECONDS};
use crate::transports::dps::error::DpsError;

type FormMap = Form<HashMap<String, String>>;

/// A live check's result as the report shows it.
#[derive(Debug, Clone)]
struct Shown {
    at: DateTime<Utc>,
    lines: Vec<String>,
}

/// The last live check of each register and when each register's last check started.
#[derive(Debug, Default)]
pub(super) struct Probes {
    last: HashMap<String, Shown>,
    started: HashMap<String, DateTime<Utc>>,
}

fn probes(st: &AdminUiState) -> std::sync::MutexGuard<'_, Probes> {
    // Plain data: a panic while holding it leaves nothing half-done worth refusing over.
    st.inner
        .probes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Start a check of `fiscal_number` at `now`: `Err(seconds left)` while the cooldown runs.
fn start_probe(st: &AdminUiState, fiscal_number: &str, now: DateTime<Utc>) -> Result<(), i64> {
    let mut p = probes(st);
    if let Some(at) = p.started.get(fiscal_number) {
        let since = (now - *at).num_seconds();
        if since < COOLDOWN_SECONDS {
            return Err((COOLDOWN_SECONDS - since).clamp(1, COOLDOWN_SECONDS));
        }
    }
    p.started.insert(fiscal_number.to_string(), now);
    Ok(())
}

// ───────────────────────────── the report ─────────────────────────────

/// The report text and the registers it covers.
async fn report_text(
    st: &AdminUiState,
    now: DateTime<Utc>,
) -> Result<(String, Vec<String>), Response> {
    let mut out = vec![
        "ДІАГНОСТИКА ПРРО-ШЛЮЗУ".to_string(),
        format!("Сформовано: {} (Київ)", kyiv_secs(now)),
        format!("Програма: {}", html::program_version()),
    ];
    let started = st.inner.started_at;
    out.push(format!(
        "Службу запущено: {} (Київ), працює {}",
        kyiv_secs(started),
        hours_minutes((now - started).num_seconds())
    ));
    out.push(clock_line(
        st.inner
            .clock_check
            .as_ref()
            .map(crate::runtime::clock_check::ClockCheck::status),
    ));
    out.extend(backup_lines(st.inner.backup.as_ref(), now));
    out.push(
        "Цілісність бази під час запуску: пройдена (з пошкодженою базою служба не запускається)"
            .to_string(),
    );
    out.extend(listener_lines(st).await?);
    let registers = fiscal_number_config::list_all(&st.inner.main)
        .await
        .map_err(|e| internal_error("fiscal_number_config", &e))?;
    let ops = cashier_names(st).await?;
    out.push(format!("Кас у шлюзі: {}", registers.len()));
    let mut fns = Vec::with_capacity(registers.len());
    for cfg in &registers {
        out.push(String::new());
        out.extend(register_lines(st, cfg, &ops, now).await?);
        fns.push(cfg.fiscal_number.clone());
    }
    let mut text = out.join("\n");
    text.push('\n');
    Ok((text, fns))
}

/// The PC-clock check's line; `status` — `None` when the check does not run with this page.
fn clock_line(status: Option<crate::runtime::clock_check::ClockStatus>) -> String {
    use crate::runtime::clock_check::Verdict;
    let Some(status) = status else {
        return "Годинник ПК: перевірка годинника за ДПС з цією адмінкою не працює".to_string();
    };
    let mut line = match &status.last {
        None => "Годинник ПК: ще не перевірявся за годинником ДПС".to_string(),
        Some(j) => {
            let secs = (j.skew_ms.unsigned_abs() + 500) / 1000;
            match j.verdict {
                Verdict::OnTime => format!(
                    "Годинник ПК: у межах норми (різниця з ДПС {secs} с), перевірено {} (Київ)",
                    kyiv_secs(j.at)
                ),
                Verdict::Skewed => format!(
                    "Годинник ПК: РОЗХОДИТЬСЯ з ДПС на {secs} с ({}), перевірено {} (Київ)",
                    if j.skew_ms > 0 {
                        "ПК поспішає"
                    } else {
                        "ПК відстає"
                    },
                    kyiv_secs(j.at)
                ),
            }
        }
    };
    if status.consecutive_failures > 0 {
        let n = i64::from(status.consecutive_failures);
        line.push_str(&format!(
            "; останні {n} {} без відповіді",
            plural(n, "перевірка", "перевірки", "перевірок")
        ));
    }
    line
}

/// The backup lines; `backup` — `None` when this page was started without the backup settings.
fn backup_lines(backup: Option<&crate::config::BackupCfg>, now: DateTime<Utc>) -> Vec<String> {
    let Some(cfg) = backup else {
        return vec!["Резервні копії: невідомо (адмінку запущено без налаштувань копій)".into()];
    };
    if !cfg.enabled {
        return vec!["Резервні копії: вимкнено".into()];
    }
    let interval = i64::try_from(cfg.interval_seconds).unwrap_or(i64::MAX / 4);
    let mut out = vec![format!("Резервні копії: кожні {} хв", interval / 60)];
    for (label, title) in [("main", "основна база"), ("secure", "захищена база")]
    {
        out.push(match crate::db::backup::latest_snapshot(&cfg.dir, label) {
            None => format!("  {title}: копій ще немає"),
            Some((stamp, bytes)) => {
                let at = stamp.and_utc();
                let age = (now - at).num_seconds();
                format!(
                    "  {title}: остання {} (Київ), {} тому, {} КБ — {}",
                    kyiv(at),
                    hours_minutes(age),
                    bytes / 1024,
                    if super::ledger::backup_is_late(age, interval) {
                        "ДАВНО НЕ БУЛО НОВОЇ КОПІЇ"
                    } else {
                        "гаразд"
                    }
                )
            }
        });
    }
    out
}

async fn listener_lines(st: &AdminUiState) -> Result<Vec<String>, Response> {
    let Some(s) = st.inner.settings.as_ref() else {
        return Ok(vec![
            "Адреси служби: невідомі (адмінку запущено без налаштувань шлюзу)".into(),
        ]);
    };
    let cfg = &s.config;
    let set = crate::runtime::page_listeners::load(cfg, &st.inner.main)
        .await
        .map_err(|e| internal_error("register_listeners", &e))?;
    let mut out = vec![format!("Адмінка: {}", cfg.admin_ui.listen)];
    if set.listeners.is_empty() {
        out.push("Слухачі: немає".into());
        return Ok(out);
    }
    out.push("Слухачі:".into());
    for (l, tls) in set.listeners.iter().map(|l| (&l.cfg, l.tls)) {
        let kind = match l.kind {
            ListenerKind::RestHttp if tls => "REST (HTTPS)",
            ListenerKind::RestHttp => "REST (HTTP)",
            ListenerKind::Maria304Tcp => "maria304 (служба його не запускає)",
            ListenerKind::WebcheckXmlrpc => "WebCheck XML-RPC (служба його не запускає)",
        };
        out.push(format!(
            "  {}:{} — {kind} — каса {}, програма {}",
            l.listen_addr, l.port, l.fiscal_number, l.driver_id
        ));
    }
    Ok(out)
}

/// The tax-service address of the register, host only: the one the service's registry uses,
/// else the one its config gives.
fn endpoint_text(st: &AdminUiState, cfg: &FnConfig) -> String {
    let live = st.inner.registry.as_ref().and_then(|h| {
        h.current()
            .endpoint_of(&cfg.fiscal_number)
            .map(str::to_string)
    });
    if let Some(address) = live {
        return super::gateway::host_only(&address);
    }
    let Some(s) = st.inner.settings.as_ref() else {
        return "невідомо".to_string();
    };
    let dps = &s.config.supervisor.dps;
    match super::gateway::register_address(
        dps.endpoint.as_deref(),
        dps.test_endpoint.as_deref(),
        &cfg.fiscal_number,
        cfg.fiscal_mode,
    ) {
        Ok(address) => super::gateway::host_only(&address),
        Err(why) => why.to_string(),
    }
}

fn key_words(valid_to: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(to) = valid_to else {
        return "термін дії ключа невідомий".to_string();
    };
    if to <= now {
        return format!("ключ ПРОСТРОЧЕНО ({} Київ)", kyiv(to));
    }
    let days = (to - now).num_days();
    format!(
        "ключ діє до {} (Київ), ще {days} {}{}",
        kyiv(to),
        plural(days, "день", "дні", "днів"),
        if days <= 30 {
            " — замініть заздалегідь"
        } else {
            ""
        }
    )
}

fn offline_session_word(state: &str) -> &'static str {
    match state {
        "OPEN" => "відкрита",
        "DRAINING" => "досилання документів у ДПС",
        "OPENING" => "відкривається",
        _ => "у невідомому стані",
    }
}

async fn register_lines(
    st: &AdminUiState,
    cfg: &FnConfig,
    ops: &[OperatorRow],
    now: DateTime<Utc>,
) -> Result<Vec<String>, Response> {
    let f = cfg.fiscal_number.as_str();
    let main = &st.inner.main;
    let mut out = vec![format!(
        "== Каса {f} ({}) ==",
        match cfg.fiscal_mode {
            FiscalMode::Test => "тестова",
            FiscalMode::Prod => "фіскальна",
        }
    )];
    let names_line: Vec<&str> = [cfg.org_name.as_deref(), cfg.point_name.as_deref()]
        .into_iter()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .collect();
    if !names_line.is_empty() {
        out.push(format!("Назва: {}", names_line.join(" · ")));
    }
    out.push(format!("Адреса ДПС: {}", endpoint_text(st, cfg)));

    let key_valid_to = st
        .inner
        .registry
        .as_ref()
        .and_then(|live| key_valid_to_in(live, f));
    let status = match build_status_at(main, f, key_valid_to, st.inner.clock.as_ref()).await {
        Ok(s) => Some(s),
        Err(StatusBuildError::NoNodeState) => None,
        Err(StatusBuildError::Read { what, err }) => return Err(internal_error(what, &err)),
    };
    let names = active_names(ops);
    match &status {
        None => {
            out.push("Стан: каса ще не запускалась у цьому шлюзі (немає робочого стану)".into())
        }
        Some(s) => {
            let budgets = time_budget::compute_budgets_for_fn(main, st.inner.clock.as_ref(), f)
                .await
                .map_err(|e| internal_error("time_budget", &e))?;
            let mode = glossary::node_mode(&s.node_mode).map_or("невідомий режим", |(w, _)| w);
            out.push(format!("Режим: {mode} ({})", s.node_mode));
            let shift = glossary::shift_state(&s.shift_state).map_or("невідомий стан", |(w, _)| w);
            let mut shift_line = format!("Зміна: {shift} ({})", s.shift_state);
            if glossary::shift_is_open(&s.shift_state) {
                if let Some(sh) = register_views::current_shift_opening(main, f)
                    .await
                    .map_err(|e| internal_error("shift_opening", &e))?
                {
                    if let Some(at) = sh.opened_at.as_deref() {
                        shift_line.push_str(&format!(", з {} (Київ)", kyiv_str(at)));
                    }
                    if let Some(secs) = budgets.shift_seconds {
                        shift_line.push_str(&format!(", триває {}", hours_minutes(secs)));
                    }
                    let who = names
                        .get(&sh.opened_by_cashier_id)
                        .map_or("ім'я невідоме", String::as_str);
                    shift_line.push_str(&format!(", відкрив касир {who}"));
                }
            }
            out.push(shift_line);
            // The emergency regime: a lifted limit is said beside its figure.
            let lifted =
                |by: Option<&str>| by.map_or(String::new(), |key| format!(" (ліміт знято: {key})"));
            let offline = st.inner.settings.as_ref().map(|set| &set.config.offline);
            out.push(match &s.offline_session {
                None => "Офлайн-сесія: немає".to_string(),
                Some(o) => format!(
                    "Офлайн-сесія: {} ({}), триває {} з {} год{}",
                    offline_session_word(&o.state),
                    o.state,
                    hours_minutes(budgets.session_seconds.unwrap_or(0)),
                    OFFLINE_SESSION_MAX_SECONDS / 3600,
                    lifted(offline.and_then(|cfg| cfg.session_36h_lifted_by()))
                ),
            });
            out.push(format!(
                "Не передано в ДПС (офлайн-документи): {}",
                s.offline_backlog
            ));
            // Only when the register holds detached shifts (design "a new shift during a long
            // outage"): the report of every other register is unchanged.
            let detached = super::pages::detached_shifts_line(s.detached_shifts, "", "");
            if !detached.is_empty() {
                out.push(detached);
            }
            out.push(format!("Вільних офлайн-кодів: {}", s.offline_codes_free));
            out.push(format!(
                "Офлайн за місяць: {} з {} год{}",
                hours_minutes(s.offline_month_seconds_used),
                s.offline_month_seconds_limit / 3600,
                lifted(offline.and_then(|cfg| cfg.month_168h_lifted_by()))
            ));
            out.push(format!(
                "Останній документ, прийнятий ДПС (за нашою базою): {}",
                s.last_server_fiscal_no.as_deref().unwrap_or("ще немає")
            ));
            let held = super::maintenance::pending(main, f)
                .await
                .map_err(|e| internal_error("delivery_reservation", &e))?;
            out.push(format!(
                "Утримані документи (чекають рішення людини): {}",
                held.len()
            ));
            out.push(format!(
                "Документи на ручній звірці: {}",
                s.manual_reconciliation
            ));
            if s.ruled_out_documents > 0 {
                out.push(format!(
                    "Документи, про які вже вирішено «не прийнято» (нічого не потребують): {}",
                    s.ruled_out_documents
                ));
            }
            if s.attention.is_empty() {
                out.push("Потребує уваги: ні".into());
            } else {
                out.push("Потребує уваги:".into());
                for code in &s.attention {
                    out.push(format!(
                        "  - {} ({code})",
                        glossary::attention(code).unwrap_or(code)
                    ));
                }
            }
        }
    }

    // Cashiers and their keys (names only — never a tax number, a key path or a password).
    let certs = loaded_certs(st, f);
    let mine: Vec<&OperatorRow> = ops
        .iter()
        .filter(|o| o.is_active && o.fiscal_number == f)
        .collect();
    if mine.is_empty() {
        out.push("Касири: не зареєстровано".into());
    } else {
        out.push("Касири і ключі:".into());
        for o in mine {
            let key = match certs
                .iter()
                .find(|(id, _)| *id == o.operator_id)
                .and_then(|(_, der)| cert_info(der))
            {
                Some(c) => key_words(c.valid_to, now),
                None => "ключ не завантажено".to_string(),
            };
            out.push(format!(
                "  - {}{}: {key}",
                o.name,
                if o.is_primary {
                    " (основний)"
                } else {
                    ""
                }
            ));
        }
    }

    out.push(
        match super::maintenance::last_critical(main, f)
            .await
            .map_err(|e| internal_error("audit_log", &e))?
        {
            Some((event, at)) => format!(
                "Остання критична подія: {} ({event}), {} (Київ)",
                glossary::audit_event(&event).unwrap_or(&event),
                kyiv_str(&at)
            ),
            None => "Остання критична подія: немає".to_string(),
        },
    );

    let last = probes(st).last.get(f).cloned();
    match last {
        None => out.push(
            "Перевірка зв'язку з ДПС: ще не виконувалась (кнопка «Перевірити зв'язок з ДПС» \
             на сторінці «Діагностика»)"
                .into(),
        ),
        Some(shown) => {
            out.push(format!(
                "Перевірка зв'язку з ДПС — {} (Київ):",
                kyiv_secs(shown.at)
            ));
            out.extend(shown.lines.iter().map(|l| format!("  {l}")));
        }
    }
    Ok(out)
}

// ───────────────────────────── the live check in words ─────────────────────────────

/// A tax-service error in words — never its text (it may name the address); the details go
/// to the service log — as a warning only where the fault may be ours (an answer we could not
/// read, a request of ours that cannot be); no link and a refusal are what the check is for.
fn dps_error_words(e: &DpsError) -> &'static str {
    if matches!(
        e,
        DpsError::Decode(_)
            | DpsError::ServerFiscalIdMismatch { .. }
            | DpsError::QueryNotSupported(_)
            | DpsError::Internal(_)
    ) {
        tracing::warn!(target: "prro::admin_ui", error = %e, "DPS live check: a request failed");
    } else {
        tracing::info!(target: "prro::admin_ui", error = %e, "DPS live check: a request failed");
    }
    match e {
        DpsError::Transport(_) => "немає з'єднання з ДПС",
        DpsError::RemoteStatus { .. } | DpsError::Authorization { .. } => "ДПС відмовила в доступі",
        DpsError::NotFound => "ДПС не знайшла даних",
        _ => "ДПС відповіла помилкою",
    }
}

/// The lines of a finished check, and whether anything in it needs a person.
fn report_lines(r: &ProbeReport, names: &HashMap<String, String>) -> (bool, Vec<String>) {
    let mut bad = false;
    let mut lines = Vec::new();
    if r.reachable() {
        lines.push("Зв'язок з ДПС: є".to_string());
    } else {
        bad = true;
        lines.push("Зв'язок з ДПС: НЕМАЄ — ДПС не відповідає (немає з'єднання)".to_string());
    }
    match &r.facts.status {
        Ok(s) => lines.push(format!(
            "Стан каси в ДПС: зміна {}, {}",
            if s.open_shift {
                "відкрита"
            } else {
                "закрита"
            },
            if s.online {
                "онлайн"
            } else {
                "офлайн"
            }
        )),
        Err(e) => {
            bad = true;
            lines.push(format!(
                "Стан каси в ДПС: не вдалося прочитати — {}",
                dps_error_words(e)
            ));
        }
    }
    match (&r.facts.tip, &r.facts.local_tip) {
        (_, Err(_)) => {
            bad = true;
            lines.push(
                "Останній документ: нашу базу не вдалося прочитати (подробиці — у журналі служби)"
                    .into(),
            );
        }
        (ServerTip::Failed(e), _) => {
            bad = true;
            lines.push(format!(
                "Останній документ у ДПС: не вдалося прочитати — {}",
                dps_error_words(e)
            ));
        }
        (ServerTip::NotFound, Ok(None)) => {
            lines.push("Останній документ: у ДПС документів каси немає; у нашій базі теж".into())
        }
        (ServerTip::NotFound, Ok(Some(local))) => {
            bad = true;
            lines.push(format!(
                "Останній документ: у ДПС документів каси НЕМАЄ, а в нашій базі є ({local})"
            ));
        }
        (ServerTip::Doc { id, chain_mac, .. }, Ok(local)) => {
            lines.push(match live::classify_ledger_sync(local.clone(), id) {
                LedgerSyncVerdict::InSync { sfn } => {
                    format!("Останній документ: у ДПС {sfn}, у нашій базі {sfn} — збігаються")
                }
                LedgerSyncVerdict::Diverged { local, server } => {
                    bad = true;
                    format!(
                        "Останній документ: НЕ ЗБІГАЄТЬСЯ — у ДПС {server}, у нашій базі {local}"
                    )
                }
                LedgerSyncVerdict::NoLocalState => format!(
                    "Останній документ: у ДПС {id}; у нашій базі документів, прийнятих ДПС, ще немає"
                ),
            });
            if chain_mac.is_err() {
                bad = true;
                lines.push("Підпис останнього документа в ДПС не вдалося розібрати".into());
            }
        }
    }
    // Only our loaded cashiers, each against the tax service's list — never the list itself
    // (who else is registered there, their names or roles, or how many they are).
    if let Err(e) = &r.operators {
        bad = true;
        lines.push(format!(
            "Реєстрацію касирів у ДПС не вдалося перевірити — {}",
            dps_error_words(e)
        ));
    }
    if !r.keys.is_empty() {
        lines.push("Наші касири:".into());
    }
    for k in &r.keys {
        let name = names
            .get(&k.cashier_id)
            .map_or("касир (ім'я невідоме)", String::as_str);
        let role = match &k.role {
            Some(KeyRoleVerdict::Listed { senior: true, .. }) => "у ДПС — старший касир",
            Some(KeyRoleVerdict::Listed { senior: false, .. }) => "у ДПС — касир",
            Some(KeyRoleVerdict::NotListed | KeyRoleVerdict::NoOperators) => {
                bad = true;
                "у ДПС НЕ ЗАРЕЄСТРОВАНИЙ"
            }
            None => "роль у ДПС невідома (список не прочитано)",
        };
        let key = match &k.window {
            Some(CertWindowVerdict::Ok { days_remaining, .. }) => format!(
                "ключ дійсний, ще {days_remaining} {}",
                plural(*days_remaining, "день", "дні", "днів")
            ),
            Some(CertWindowVerdict::Warn { days_remaining, .. }) => format!(
                "ключ закінчується через {days_remaining} {} — замініть",
                plural(*days_remaining, "день", "дні", "днів")
            ),
            Some(CertWindowVerdict::Expired { .. }) => {
                bad = true;
                "ключ ПРОСТРОЧЕНО".to_string()
            }
            None => "термін дії ключа не прочитано".to_string(),
        };
        lines.push(format!(
            "  - {name}{}: {role}; {key}",
            if k.primary { " (основний)" } else { "" }
        ));
    }
    if let Some(Ok(Some((available, min)))) = &r.facts.pool {
        lines.push(format!(
            "Офлайн-коди: {available} вільних (мінімум каси {min}){}",
            if available < min {
                " — МЕНШЕ МІНІМУМУ"
            } else {
                ""
            }
        ));
    }
    (bad, lines)
}

fn refusal_words(why: &Refusal) -> String {
    match why {
        Refusal::Transition { mode } => format!(
            "Перевірку не виконано: каса зараз переходить {} — служба сама працює з ДПС для неї. \
             Спробуйте, коли перехід завершиться.",
            if mode == "GOING_OFFLINE" {
                "в офлайн"
            } else {
                "в онлайн"
            }
        ),
        Refusal::SendInFlight => "Перевірку не виконано: документ каси саме відправляється в ДПС \
                                  або результат відправки ще не записано — ним займається служба. \
                                  Спробуйте за хвилину."
            .to_string(),
        Refusal::Held { count } => format!(
            "Перевірку не виконано: у каси є утримані документи ({count}), що чекають рішення. \
             Для них — «Обслуговування → Перевірити в ДПС»."
        ),
    }
}

// ───────────────────────────── handlers ─────────────────────────────

/// `GET /diahnostyka`.
pub(super) async fn page(State(st): State<AdminUiState>, headers: HeaderMap) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    render(&st, &sess, None).await
}

/// `GET /diahnostyka.txt` — the report as plain text ("Скопіювати").
pub(super) async fn text(State(st): State<AdminUiState>, headers: HeaderMap) -> Response {
    if session(&st, &headers).is_none() {
        return to_login();
    }
    let now = now(&st);
    let (text, _) = match report_text(&st, now).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let name = format!(
        "inline; filename=\"diahnostyka-{}.txt\"",
        now.with_timezone(&chrono_tz::Europe::Kiev)
            .format("%Y%m%d-%H%M")
    );
    (
        [
            (
                header::CONTENT_TYPE,
                "text/plain; charset=utf-8".to_string(),
            ),
            (header::CONTENT_DISPOSITION, name),
        ],
        text,
    )
        .into_response()
}

/// `POST /diahnostyka/:fn/dps` — "Перевірити зв'язок з ДПС".
pub(super) async fn check_post(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if !sess.csrf_ok(form.get("csrf").map(String::as_str)) {
        return super::forbidden("Форма застаріла або підроблена. Оновіть сторінку.");
    }
    let banner = |code, tone, message: String| Some((code, tone, message));
    match fiscal_number_config::get(&st.inner.main, &fiscal_number).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            let msg = format!("Каси {fiscal_number} у шлюзі немає.");
            return render(&st, &sess, banner(StatusCode::NOT_FOUND, Tone::Bad, msg)).await;
        }
        Err(e) => return internal_error("fiscal_number_config", &e),
    }
    let Some(runner) = st.inner.actions.clone() else {
        let msg = "Перевірка недоступна: адмінку запущено без служби.".to_string();
        return render(&st, &sess, banner(StatusCode::CONFLICT, Tone::Bad, msg)).await;
    };
    let names = match cashier_names(&st).await {
        Ok(ops) => active_names(&ops),
        Err(r) => return r,
    };
    let now = now(&st);
    if let Err(left) = start_probe(&st, &fiscal_number, now) {
        let msg = format!(
            "Перевіряти зв'язок для каси {fiscal_number} можна не частіше ніж раз на \
             {COOLDOWN_SECONDS} с. Спробуйте за {left} с."
        );
        return render(
            &st,
            &sess,
            banner(StatusCode::TOO_MANY_REQUESTS, Tone::Warn, msg),
        )
        .await;
    }
    let outcome = runner
        .probe_dps(
            &fiscal_number,
            now,
            st.inner.probe_timeout,
            Entry::AdminPage,
        )
        .await;
    if !outcome.may_have_sent() {
        // Nothing went to the tax service: the cooldown does not count this one.
        probes(&st).started.remove(&fiscal_number);
    }
    let shown = match &outcome {
        ProbeOutcome::Done(report) => {
            let (bad, lines) = report_lines(report, &names);
            let msg = format!(
                "Перевірку зв'язку з ДПС для каси {fiscal_number} виконано{} — результат у звіті \
                 нижче.",
                if bad {
                    ": є проблеми"
                } else {
                    ", усе гаразд"
                }
            );
            Some((
                lines,
                (StatusCode::OK, if bad { Tone::Bad } else { Tone::Ok }, msg),
            ))
        }
        ProbeOutcome::TimedOut(d) => {
            let line = format!(
                "ДПС не відповіла за {} с — зв'язку, найімовірніше, немає (або каса довше була \
                 зайнята продажем)",
                d.as_secs().max(1)
            );
            Some((
                vec![line.clone()],
                (
                    StatusCode::OK,
                    Tone::Bad,
                    format!("Каса {fiscal_number}: {line}."),
                ),
            ))
        }
        ProbeOutcome::Refused(why) => {
            return render(
                &st,
                &sess,
                banner(StatusCode::CONFLICT, Tone::Warn, refusal_words(why)),
            )
            .await;
        }
        ProbeOutcome::Unavailable(e) => {
            use crate::admin::AdminError;
            let msg = match e {
                AdminError::NoOperatorKey(_) => {
                    "Перевірку не виконано: ключ каси не завантажено — запитувати ДПС нічим."
                        .to_string()
                }
                AdminError::FiscalNumberNotInConfig(_) => {
                    format!("Каси {fiscal_number} у шлюзі немає.")
                }
                other => {
                    tracing::error!(target: "prro::admin_ui", error = %other, "DPS live check failed");
                    "Перевірку не виконано — подробиці в журналі служби.".to_string()
                }
            };
            return render(&st, &sess, banner(StatusCode::CONFLICT, Tone::Bad, msg)).await;
        }
    };
    let Some((lines, b)) = shown else {
        return render(&st, &sess, None).await;
    };
    probes(&st)
        .last
        .insert(fiscal_number.clone(), Shown { at: now, lines });
    render(&st, &sess, Some(b)).await
}

async fn render(
    st: &AdminUiState,
    sess: &Session,
    banner: Option<(StatusCode, Tone, String)>,
) -> Response {
    let now = now(st);
    let (text, fns) = match report_text(st, now).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let mut body = String::from(
        "<h1>Діагностика</h1><p class=\"small\">Один текст \
         для служби підтримки: стан шлюзу і кожної каси. Тут нічого не змінюється. Паролів, \
         шляхів до ключів, PIN та змісту чеків у звіті немає.</p>",
    );
    let mut status = StatusCode::OK;
    if let Some((code, tone, message)) = &banner {
        status = *code;
        body.push_str(&format!(
            "<p class=\"banner {}\" role=\"alert\">{}</p>",
            tone.class(),
            esc(message)
        ));
    }
    let rows = text.lines().count().clamp(12, 60) + 2;
    body.push_str(&format!(
        "<section class=\"card\"><form method=\"get\" action=\"/diahnostyka.txt\" \
         class=\"row-form\"><div><button class=\"secondary\" type=\"submit\">Скопіювати</button></div></form>\
         <p class=\"small\">Сторінка працює без скриптів: «Скопіювати» відкриває лише текст \
         звіту — натисніть Ctrl+A, потім Ctrl+C (або збережіть його як файл). Можна й тут: \
         клацніть у поле нижче, Ctrl+A, Ctrl+C.</p>\
         <textarea id=\"zvit\" class=\"report\" readonly rows=\"{rows}\" spellcheck=\"false\">{}</textarea>\
         </section>",
        esc(&text)
    ));
    body.push_str("<h2>Перевірити зв'язок з ДПС</h2>");
    if st.inner.actions.is_none() {
        body.push_str("<p class=\"empty\">Перевірка недоступна: адмінку запущено без служби.</p>");
    } else if fns.is_empty() {
        body.push_str("<p class=\"empty\">У шлюзі ще немає жодної каси.</p>");
    } else {
        body.push_str(&format!(
            "<p class=\"small\">Лише запити на читання — стан каси в ДПС, її останній документ, \
             чи зареєстровані в ній касири цієї каси; жодного документа не надсилається. Поки \
             триває перевірка (до {} с), \
             каса чекає з продажем. Не частіше ніж раз на {COOLDOWN_SECONDS} с для каси.</p>",
            st.inner.probe_timeout.as_secs().max(1)
        ));
        for f in &fns {
            body.push_str(&format!(
                "<form id=\"kasa-{0}\" method=\"post\" action=\"/diahnostyka/{0}/dps\" \
                 class=\"row-form card\"><input type=\"hidden\" name=\"csrf\" value=\"{1}\">\
                 <div><button type=\"submit\">Перевірити зв'язок з ДПС — каса {0}</button></div>\
                 </form>",
                esc(f),
                esc(&sess.csrf)
            ));
        }
    }
    let mut resp =
        signed_in_page_in(st, sess, Section::Diagnostics, "Діагностика", false, &body).await;
    *resp.status_mut() = status;
    resp
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use chrono::TimeZone;

    use super::*;
    use crate::config::BackupCfg;
    use crate::runtime::clock_check::{ClockStatus, Judged, Verdict};
    use crate::transports::dps::error::AuthorizationKind;

    fn checked_at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 13, 10, 0, 0).unwrap()
    }

    fn judged(verdict: Verdict, skew_ms: i64) -> ClockStatus {
        ClockStatus {
            last: Some(Judged {
                verdict,
                skew_ms,
                at: checked_at(),
            }),
            consecutive_failures: 0,
        }
    }

    /// The skew is shown in whole seconds, rounded half up from milliseconds, either sign.
    #[test]
    fn the_clock_line_rounds_the_skew_to_whole_seconds() {
        for (skew_ms, secs) in [
            (0, 0),
            (499, 0),
            (500, 1),
            (1_500, 2),
            (-1_500, 2),
            (2_600, 3),
            (-2_600, 3),
            (61_499, 61),
        ] {
            let line = clock_line(Some(judged(Verdict::OnTime, skew_ms)));
            assert!(
                line.contains(&format!("(різниця з ДПС {secs} с)")),
                "{skew_ms} ms: {line}"
            );
        }
    }

    #[test]
    fn the_clock_line_names_the_direction_of_a_wrong_clock() {
        let ahead = clock_line(Some(judged(Verdict::Skewed, 90_000)));
        assert!(
            ahead.contains("РОЗХОДИТЬСЯ з ДПС на 90 с (ПК поспішає)"),
            "{ahead}"
        );
        let behind = clock_line(Some(judged(Verdict::Skewed, -90_000)));
        assert!(
            behind.contains("РОЗХОДИТЬСЯ з ДПС на 90 с (ПК відстає)"),
            "{behind}"
        );
    }

    /// A run of checks without an answer is named from the first one on, never when there is
    /// none.
    #[test]
    fn the_clock_line_counts_the_checks_without_an_answer() {
        let quiet = clock_line(Some(judged(Verdict::OnTime, 0)));
        assert!(!quiet.contains("без відповіді"), "{quiet}");
        for (n, word) in [(1u32, "перевірка"), (3, "перевірки"), (5, "перевірок")]
        {
            let line = clock_line(Some(ClockStatus {
                last: None,
                consecutive_failures: n,
            }));
            assert!(line.starts_with("Годинник ПК: ще не перевірявся"), "{line}");
            assert!(
                line.ends_with(&format!("; останні {n} {word} без відповіді")),
                "{line}"
            );
        }
        assert_eq!(
            clock_line(None),
            "Годинник ПК: перевірка годинника за ДПС з цією адмінкою не працює"
        );
        assert_eq!(
            clock_line(Some(ClockStatus::default())),
            "Годинник ПК: ще не перевірявся за годинником ДПС"
        );
    }

    #[test]
    fn the_backup_lines_say_what_is_set() {
        let now = checked_at();
        assert_eq!(
            backup_lines(None, now),
            vec!["Резервні копії: невідомо (адмінку запущено без налаштувань копій)"]
        );
        let off = BackupCfg {
            enabled: false,
            ..BackupCfg::default()
        };
        assert_eq!(
            backup_lines(Some(&off), now),
            vec!["Резервні копії: вимкнено"]
        );
        let hourly = BackupCfg {
            dir: std::path::PathBuf::from("/nonexistent/prro-diagnostics-backups"),
            interval_seconds: 3600,
            ..BackupCfg::default()
        };
        assert_eq!(
            backup_lines(Some(&hourly), now),
            vec![
                "Резервні копії: кожні 60 хв",
                "  основна база: копій ще немає",
                "  захищена база: копій ще немає",
            ]
        );
        // An interval past i64 (only a config built in code can carry one; a TOML integer
        // cannot) reads as i64::MAX / 4 seconds — never as "every 0 minutes".
        let huge = BackupCfg {
            interval_seconds: u64::MAX,
            ..hourly
        };
        assert_eq!(
            backup_lines(Some(&huge), now)[0],
            "Резервні копії: кожні 38430716820228232 хв"
        );
    }

    #[test]
    fn every_offline_session_state_has_its_own_words() {
        let mut seen = HashSet::new();
        for (state, word) in [
            ("OPEN", "відкрита"),
            ("DRAINING", "досилання"),
            ("OPENING", "відкривається"),
            ("CLOSED", "невідомому"),
        ] {
            let words = offline_session_word(state);
            assert!(!words.trim().is_empty(), "{state}");
            assert!(words.contains(word), "{state}: {words}");
            assert!(seen.insert(words), "{state}: {words} repeats");
        }
    }

    /// Each kind of failure in its own words, never the error's own text (it may name the
    /// address). (`RemoteStatus` shares the refusal arm with `Authorization`; its digest is
    /// minted by the transport only, so the arm is driven through `Authorization`.)
    #[test]
    fn every_kind_of_tax_service_error_has_its_own_words() {
        let mut seen = HashSet::new();
        for (error, word) in [
            (
                DpsError::Transport("secret-host.example".into()),
                "немає з'єднання",
            ),
            (
                DpsError::Authorization {
                    code: -13,
                    kind: AuthorizationKind::FiscalNumberNotRegistered,
                    message: "secret-host.example".into(),
                },
                "відмовила в доступі",
            ),
            (DpsError::NotFound, "не знайшла"),
            (
                DpsError::Internal("secret-host.example".into()),
                "відповіла помилкою",
            ),
        ] {
            let words = dps_error_words(&error);
            assert!(!words.trim().is_empty(), "{error:?}");
            assert!(words.contains(word), "{error:?}: {words}");
            assert!(!words.contains("secret-host"), "{error:?}: {words}");
            assert!(seen.insert(words), "{error:?}: {words} repeats");
        }
    }

    /// No link to the tax service and its refusal, asked by a person on a page, warn of nothing
    /// (the problem journal counts a warning as our defect); an answer that could not be read does
    /// — for the live check and for the command API alike.
    #[test]
    fn only_an_answer_that_could_not_be_read_warns() {
        use crate::admin_ui::dps_fill::not_answered;
        use crate::transports::dps_cmd::CmdOutcome;
        use tracing_subscriber::layer::SubscriberExt;
        let _log = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(crate::telemetry::logs::ErrorCountLayer),
        );
        let warned = || {
            crate::telemetry::logs::snapshot()
                .iter()
                .filter(|s| s.target == "prro::admin_ui")
                .count()
        };
        dps_error_words(&DpsError::Transport("x".into()));
        dps_error_words(&DpsError::Authorization {
            code: -13,
            kind: AuthorizationKind::FiscalNumberNotRegistered,
            message: "x".into(),
        });
        not_answered(&CmdOutcome::<()>::Transport("x".into()));
        not_answered(&CmdOutcome::<()>::NotFound);
        assert_eq!(warned(), 0);
        dps_error_words(&DpsError::Decode("x".into()));
        assert_eq!(warned(), 1);
        not_answered(&CmdOutcome::<()>::Decode("x".into()));
        assert_eq!(warned(), 2);
    }
}
