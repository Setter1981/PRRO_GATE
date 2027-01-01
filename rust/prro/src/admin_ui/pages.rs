//! The admin page's handlers and views: Каси (overview), Каса <FN> (detail + cashiers +
//! journal + documents the tax service did not accept), Вхід, Змінити PIN.
//!
//! Every dynamic value is passed through [`esc`] where it is put on the page.

use std::collections::HashMap;

use axum::extract::{Form, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Redirect, Response};
use chrono::{DateTime, Utc};

use super::glossary::{self, Tone};
use super::html::{
    self, esc, hours_minutes, kyiv, kyiv_secs, kyiv_str, money, plural, RegisterTab, Section,
};
use super::pin::{self, CheckOutcome, ADMIN_SUBJECT, DEFAULT_PIN};
use super::security::{self, Session, LOGIN_CSRF_COOKIE, SESSION_COOKIE};
use super::AdminUiState;
use crate::db::models::enums::FiscalMode;
use crate::db::repositories::fiscal_number_config::{self, FnConfig};
use crate::db::repositories::register_views::{self, HeldOfflineDocument, ShiftOpening};
use crate::db::repositories::ui_credentials::UiRole;
use crate::db::repositories::{audit_log::AuditEntry, cashier_roles, operators};
use crate::runtime::ingress::dto::StatusResponse;
use crate::runtime::ingress::server::{build_status_at, key_valid_to_in, StatusBuildError};
use crate::services::time_budget::{self, OFFLINE_MONTH_MAX_SECONDS, OFFLINE_SESSION_MAX_SECONDS};

/// Journal rows per page.
pub const JOURNAL_PAGE_SIZE: u32 = 50;
/// Overview auto-refresh: how often, and the address it asks for. The address tells the page's own
/// request from a person's, so that a page left open does not keep its session alive. Whoever writes
/// it by hand only shortens his own session.
const REFRESH: (u32, &str) = (15, "/?auto");
const REFRESH_QUERY: &str = "auto";

type FormMap = Form<HashMap<String, String>>;

pub(super) fn now(st: &AdminUiState) -> DateTime<Utc> {
    st.inner.clock.now_utc()
}

const LOGIN: &str = "/login";

/// The longest address the sign-in gives back.
const NEXT_MAX_BYTES: usize = 512;

pub(super) fn to_login() -> Response {
    Redirect::to(LOGIN).into_response()
}

/// Whether the sign-in may send a person to `asked` after the PIN — the ONE place that decides
/// it: an address of this page only, never of another site, and not the sign-in or the sign-out
/// itself. Only ASCII: the address becomes a `Location` header, and a browser asks in ASCII.
fn usable_next(asked: Option<&str>) -> Option<&str> {
    asked.filter(|a| {
        let path = a.split(['?', '#']).next().unwrap_or_default();
        a.len() <= NEXT_MAX_BYTES
            && a.starts_with('/')
            && !a.starts_with("//")
            && !a.contains('\\')
            && !a.contains("://")
            && a.bytes().all(|b| b.is_ascii() && !b.is_ascii_control())
            && path != LOGIN
            && path != "/logout"
    })
}

/// A `GET` of `asked` answered by [`to_login`]: the sign-in page is told the asked address
/// (`/login?next=…`), so the PIN leads back to it. Any other answer is left as it is.
pub(super) fn keep_asked(resp: &mut Response, asked: &str) {
    if resp
        .headers()
        .get(header::LOCATION)
        .is_none_or(|v| v != LOGIN)
    {
        return;
    }
    let Some(next) = usable_next(Some(asked)) else {
        return;
    };
    let encoded: String = next
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    if let Ok(v) = HeaderValue::from_str(&format!("{LOGIN}?next={encoded}")) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
}

pub(super) fn internal_error(what: &str, err: &dyn std::fmt::Display) -> Response {
    tracing::error!(target: "prro::admin_ui", read = what, error = %err, "admin UI read failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Html(html::page(
            "Помилка",
            None,
            None,
            "<div class=\"card\"><h1>Помилка</h1><p>Не вдалося прочитати дані шлюзу. \
             Подробиці — у журналі служби.</p><p><a href=\"/\">На головну</a></p></div>",
        )),
    )
        .into_response()
}

pub(super) fn badge(word: &str, tone: Tone) -> String {
    format!(
        "<span class=\"badge {}\">{}</span>",
        tone.class(),
        esc(word)
    )
}

/// The signed-in session, or `None` → the caller redirects to the sign-in page.
pub(super) fn session(st: &AdminUiState, headers: &HeaderMap) -> Option<Session> {
    st.inner.sessions.current(headers, now(st))
}

/// A signed-in page of the "Каси" section (the overview and a register's own pages): see
/// [`signed_in_page_in`].
pub(super) async fn signed_in_page(
    st: &AdminUiState,
    sess: &Session,
    title: &str,
    want_refresh: bool,
    body: &str,
) -> Response {
    signed_in_page_in(st, sess, Section::Registers, title, want_refresh, body).await
}

/// A signed-in page with `section` marked in the sidebar, with the default-PIN banner when the
/// factory PIN is in force (the overview then does not auto-refresh, so the banner's form is
/// not wiped while typing).
pub(super) async fn signed_in_page_in(
    st: &AdminUiState,
    sess: &Session,
    section: Section,
    title: &str,
    want_refresh: bool,
    body: &str,
) -> Response {
    let default_pin =
        match pin::default_in_force(&st.inner.secure, UiRole::Admin, ADMIN_SUBJECT).await {
            Ok(d) => d,
            Err(e) => return internal_error("ui_credentials", &e),
        };
    let mut out = String::new();
    if default_pin {
        out.push_str(&format!(
            "<div class=\"banner warn\" role=\"alert\"><strong>Увага: змініть PIN за замовчуванням.</strong> \
             Адмінка відкривається заводським PIN — його знає кожен, хто читав інструкцію.{}\
             <form method=\"post\" action=\"/pin\">{}</form></div>",
            if want_refresh {
                " Автооновлення сторінки вимкнене, доки PIN не змінено."
            } else {
                ""
            },
            pin_fields(&sess.csrf)
        ));
    }
    out.push_str(body);
    let refresh = (want_refresh && !default_pin).then_some(REFRESH);
    Html(html::page_in(
        section,
        title,
        Some(&sess.csrf),
        refresh,
        &out,
    ))
    .into_response()
}

fn pin_fields(csrf: &str) -> String {
    format!(
        "<input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <div><label for=\"cur\">Поточний PIN</label><input id=\"cur\" name=\"current\" type=\"password\" inputmode=\"numeric\" autocomplete=\"current-password\" required></div>\
         <div><label for=\"new\">Новий PIN (4–12 цифр)</label><input id=\"new\" name=\"new\" type=\"password\" inputmode=\"numeric\" autocomplete=\"new-password\" required></div>\
         <div><label for=\"rep\">Повторіть новий PIN</label><input id=\"rep\" name=\"confirm\" type=\"password\" inputmode=\"numeric\" autocomplete=\"new-password\" required></div>\
         <div><button type=\"submit\">Змінити PIN</button></div>",
        esc(csrf)
    )
}

// ───────────────────────────── register view ─────────────────────────────

/// What a register card shows.
struct RegisterView {
    cfg: FnConfig,
    /// `None` — the register has no runtime state yet.
    status: Option<StatusResponse>,
    shift: Option<ShiftOpening>,
    session_seconds: Option<i64>,
    /// The primary operator's certificate.
    key: Option<CertInfo>,
    /// A register the start's tip guard blocked on a mismatch (`adopt::readoption`).
    readopt: Option<crate::services::reconciliation::adopt::Readoption>,
    /// The offline time limits config lifts (the emergency regime): `(36 h, 168 h)`, the key
    /// that lifts each. Both `None` when enforced — or when this admin page has no settings.
    lifted: (Option<&'static str>, Option<&'static str>),
}

/// What is shown of a certificate — public data only.
pub(super) struct CertInfo {
    pub(super) holder: String,
    /// Who issued it (the CA): its CN, else its O, else the whole name.
    pub(super) issuer: String,
    pub(super) serial: String,
    pub(super) key_id: Option<String>,
    pub(super) valid_from: Option<DateTime<Utc>>,
    pub(super) valid_to: Option<DateTime<Utc>>,
}

fn dn_part(dn: &str, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|k| {
            dn.split(',')
                .map(str::trim)
                .find_map(|part| part.strip_prefix(k))
        })
        .unwrap_or(dn)
        .to_string()
}

pub(super) fn cert_info(der: &[u8]) -> Option<CertInfo> {
    let f = prro_crypto::cms::envelope::parse_cert_basic_fields(der).ok()?;
    let holder = dn_part(&f.subject_dn, &["CN="]);
    Some(CertInfo {
        holder,
        issuer: dn_part(&f.issuer_dn, &["CN=", "O="]),
        serial: f.serial_hex,
        key_id: prro_crypto::cms::envelope::extract_cert_ski_extension(der)
            .map(|b| b.iter().map(|x| format!("{x:02X}")).collect()),
        valid_from: html::parse_utc(&f.valid_from),
        valid_to: html::parse_utc(&f.valid_to),
    })
}

/// The loaded certificates of a register's operators, by `operator_id` (primary first).
pub(super) fn loaded_certs(st: &AdminUiState, fiscal_number: &str) -> Vec<(String, Vec<u8>)> {
    st.inner
        .registry
        .as_ref()
        .and_then(|live| {
            live.current()
                .get(fiscal_number)
                .map(|b| b.loaded_operator_certs())
        })
        .unwrap_or_default()
}

async fn register_view(st: &AdminUiState, cfg: FnConfig) -> Result<RegisterView, Response> {
    let main = &st.inner.main;
    let fiscal_number = cfg.fiscal_number.clone();
    let key_valid_to = st
        .inner
        .registry
        .as_ref()
        .and_then(|live| key_valid_to_in(live, &fiscal_number));
    let status =
        match build_status_at(main, &fiscal_number, key_valid_to, st.inner.clock.as_ref()).await {
            Ok(s) => Some(s),
            Err(StatusBuildError::NoNodeState) => None,
            Err(StatusBuildError::Read { what, err }) => return Err(internal_error(what, &err)),
        };
    let shift = register_views::current_shift_opening(main, &fiscal_number)
        .await
        .map_err(|e| internal_error("shift_opening", &e))?;
    let session_seconds =
        time_budget::compute_budgets_for_fn(main, st.inner.clock.as_ref(), &fiscal_number)
            .await
            .map_err(|e| internal_error("time_budget", &e))?
            .session_seconds;
    let key = loaded_certs(st, &fiscal_number)
        .first()
        .and_then(|(_, der)| cert_info(der));
    let readopt = crate::services::reconciliation::adopt::readoption(main, &fiscal_number)
        .await
        .map_err(|e| internal_error("adopt-register", &e))?;
    let lifted = st.inner.settings.as_ref().map_or((None, None), |s| {
        (
            s.config.offline.session_36h_lifted_by(),
            s.config.offline.month_168h_lifted_by(),
        )
    });
    Ok(RegisterView {
        cfg,
        status,
        shift,
        session_seconds,
        key,
        readopt,
        lifted,
    })
}

/// F7 — the attention line of a register the start's tip guard blocked on a mismatch: what
/// happened with both ids, and «Прийняти касу заново» (a link to the maintenance page, where
/// the action is) or the condition that does not hold yet. Escaped HTML.
fn readopt_attention(
    fiscal_number: &str,
    r: &crate::services::reconciliation::adopt::Readoption,
) -> String {
    let mut out = esc(&glossary::tip_block_sentence(
        r.history.tax_service_last.as_deref(),
        r.history.our_last_delivered.as_deref(),
    ));
    match &r.unmet {
        None => out.push_str(&format!(
            " <a href=\"/kasa/{}/obsluhovuvannia#readopt\">{} →</a>",
            esc(fiscal_number),
            esc(glossary::READOPT_ACTION)
        )),
        Some(refusal) => {
            out.push(' ');
            out.push_str(&esc(&glossary::readopt_unmet(
                &super::maintenance::adopt_refusal_text(refusal),
            )));
        }
    }
    out
}

/// Names of a register's active operators by `operator_id`.
pub(super) async fn cashier_names(
    st: &AdminUiState,
) -> Result<Vec<operators::OperatorRow>, Response> {
    operators::list_all(&st.inner.secure)
        .await
        .map_err(|e| internal_error("operators", &e))
}

/// A key's expiry as a badge, and «до <date>» under it when the date is known.
pub(super) fn key_badge(valid_to: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let (word, tone) = key_word(valid_to, now);
    match valid_to {
        None => badge(&word, tone),
        Some(to) => format!(
            "{}<div class=\"small\">до {}</div>",
            badge(&word, tone),
            esc(&kyiv(to))
        ),
    }
}

/// A key's expiry in words and its tone: green above 30 days, yellow at 30 down to 8, red at 7
/// and below and once expired; «термін дії невідомий» when the date is not known.
fn key_word(valid_to: Option<DateTime<Utc>>, now: DateTime<Utc>) -> (String, Tone) {
    let Some(to) = valid_to else {
        return ("термін дії невідомий".to_string(), Tone::Warn);
    };
    let days = (to - now).num_days();
    if to <= now {
        ("ключ прострочено".to_string(), Tone::Bad)
    } else if days <= 7 {
        (
            format!(
                "закінчується через {days} {} — терміново замініть",
                plural(days, "день", "дні", "днів")
            ),
            Tone::Bad,
        )
    } else if days <= 30 {
        (
            format!(
                "закінчується через {days} {}",
                plural(days, "день", "дні", "днів")
            ),
            Tone::Warn,
        )
    } else {
        (
            format!("діє ще {days} {}", plural(days, "день", "дні", "днів")),
            Tone::Ok,
        )
    }
}

/// Test or production, as a badge.
fn fiscal_mode_badge(mode: FiscalMode) -> String {
    match mode {
        FiscalMode::Test => badge("тестова", Tone::Info),
        FiscalMode::Prod => badge("фіскальна", Tone::Neutral),
    }
}

/// The payer and the point, `·`-joined (escaped); empty when neither is set.
fn names_line(cfg: &FnConfig) -> String {
    let parts: Vec<&str> = [cfg.org_name.as_deref(), cfg.point_name.as_deref()]
        .into_iter()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .collect();
    esc(&parts.join(" · "))
}

/// The payer's numbers in words for the register's own page (HTML, escaped): the tax number
/// named by its length — 8 digits ЄДРПОУ, 10 digits РНОКПП (a private entrepreneur's),
/// anything else «податковий номер» —, then the VAT payer number when there is one; empty when
/// neither is set.
fn taxpayer_line(cfg: &FnConfig) -> String {
    let mut parts = Vec::new();
    let tin = cfg.tax_number.trim();
    if !tin.is_empty() {
        let digits = tin.bytes().all(|b| b.is_ascii_digit());
        let label = match tin.len() {
            8 if digits => "ЄДРПОУ",
            10 if digits => "РНОКПП",
            _ => "податковий номер",
        };
        parts.push(format!("{label} <span class=\"mono\">{}</span>", esc(tin)));
    }
    if let Some(vat) = cfg
        .vat_payer_inn
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!(
            "ІПН платника ПДВ <span class=\"mono\">{}</span>",
            esc(vat)
        ));
    }
    parts.join(" · ")
}

/// The register's mode in words and its tone.
fn node_mode_word(s: &StatusResponse) -> (&'static str, Tone) {
    glossary::node_mode(&s.node_mode).unwrap_or(("невідомий режим", Tone::Warn))
}

/// The register's mode, as a badge.
fn node_mode_badge(s: &StatusResponse) -> String {
    let (word, tone) = node_mode_word(s);
    badge(word, tone)
}

/// The shift's state in words and its tone.
fn shift_word(s: &StatusResponse) -> (&'static str, Tone) {
    glossary::shift_state(&s.shift_state).unwrap_or(("невідомий стан зміни", Tone::Warn))
}

/// When and by whom the open shift was opened (plain text, «з <time>, касир <name>»); `None`
/// when no shift is open.
fn shift_opener(
    v: &RegisterView,
    s: &StatusResponse,
    names: &HashMap<String, String>,
) -> Option<String> {
    if !glossary::shift_is_open(&s.shift_state) {
        return None;
    }
    let sh = v.shift.as_ref()?;
    let when = sh
        .opened_at
        .as_deref()
        .map(|t| format!("з {}", kyiv_str(t)))
        .unwrap_or_else(|| "час відкриття невідомий".to_string());
    let who = names
        .get(&sh.opened_by_cashier_id)
        .cloned()
        .unwrap_or_else(|| sh.opened_by_cashier_id.clone());
    Some(format!("{when}, касир {who}"))
}

/// The shift's state as a badge; an open shift adds when and by whom it was opened.
fn shift_html(v: &RegisterView, s: &StatusResponse, names: &HashMap<String, String>) -> String {
    let (word, tone) = shift_word(s);
    let mut shift_html = badge(word, tone);
    if let Some(opener) = shift_opener(v, s, names) {
        shift_html.push_str(&format!("<div class=\"small\">{}</div>", esc(&opener)));
    }
    shift_html
}

/// A table cell with `inner` (HTML), and `title` (plain text, escaped here) when there is one.
fn titled_td(title: Option<&str>, inner: &str) -> String {
    match title {
        Some(t) => format!("<td title=\"{}\">{inner}</td>", esc(t)),
        None => format!("<td>{inner}</td>"),
    }
}

/// A status word up to its explanation: «стоп — потрібна людина» → «стоп», «відкрита офлайн
/// (чекає …)» → «відкрита офлайн»; the word itself when it has none.
fn cut_word(word: &str) -> &str {
    let cut = [" — ", " ("].iter().filter_map(|sep| word.find(sep)).min();
    cut.map_or(word, |at| &word[..at])
}

/// A one-line cell of the overview with a status badge: the word up to its explanation (see
/// `cut_word`); the whole word, when cut, and `detail`, when any, `; `-joined in the cell's
/// `title`.
fn badge_cell(word: &str, tone: Tone, detail: Option<&str>) -> String {
    shown_badge_cell(cut_word(word), word, tone, detail)
}

/// A one-line cell with the badge `shown`; the whole wording `word`, when it differs from what
/// is shown, and `detail`, when any, `; `-joined in the cell's `title`.
fn shown_badge_cell(shown: &str, word: &str, tone: Tone, detail: Option<&str>) -> String {
    let title: Vec<&str> = (shown != word)
        .then_some(word)
        .into_iter()
        .chain(detail)
        .collect();
    let title = (!title.is_empty()).then(|| title.join("; "));
    titled_td(title.as_deref(), &badge(shown, tone))
}

/// The offline session now: its time against the limit, or "not offline" — no word of a lifted
/// limit (the overview's one-line cell; [`session_line`] adds it on the register's own page).
fn session_words(v: &RegisterView) -> String {
    match v.session_seconds {
        Some(secs) => format!(
            "{} з {} год",
            hours_minutes(secs),
            OFFLINE_SESSION_MAX_SECONDS / 3600
        ),
        None => format!(
            "зараз не в офлайні (ліміт {} год)",
            OFFLINE_SESSION_MAX_SECONDS / 3600
        ),
    }
}

/// The offline session on the register's own page: [`session_words`], and — when config lifts
/// the 36 h limit — what that means.
fn session_line(v: &RegisterView) -> String {
    let mut line = session_words(v);
    if let Some(key) = v.lifted.0 {
        line.push_str(&format!(" — {}", lifted_note(key)));
    }
    line
}

/// What the overview's «Офлайн» cell says when config lifts an offline time limit (the full
/// words are on the register's own page): the mark in its badge, and the sentence in its
/// `title` saying which; `None` while both limits are enforced.
fn lifted_short(lifted: (Option<&str>, Option<&str>)) -> Option<(&'static str, &'static str)> {
    match lifted {
        (Some(_), Some(_)) => Some(("ліміти знято", "Ліміти офлайну знято.")),
        (Some(_), None) => Some(("ліміт знято", "Ліміт 36 год знято.")),
        (None, Some(_)) => Some(("ліміт знято", "Ліміт 168 год знято.")),
        (None, None) => None,
    }
}

/// The documents not yet delivered to the tax service, in words.
fn backlog_words(backlog: i64) -> String {
    if backlog == 0 {
        "нічого".to_string()
    } else {
        format!(
            "{backlog} {} (передадуться, коли буде зв'язок)",
            plural(backlog, "документ", "документи", "документів")
        )
    }
}

/// The primary cashier's key: its expiry, or "not loaded".
fn key_expiry(v: &RegisterView, now: DateTime<Utc>) -> String {
    match &v.key {
        Some(k) => key_badge(k.valid_to, now),
        None => badge("ключ не завантажено", Tone::Bad),
    }
}

/// The primary cashier's key: its expiry and holder, or "not loaded".
fn key_html(v: &RegisterView, now: DateTime<Utc>) -> String {
    match &v.key {
        Some(k) => format!(
            "{}<div class=\"small\">{}</div>",
            key_expiry(v, now),
            esc(&k.holder)
        ),
        None => key_expiry(v, now),
    }
}

/// "Усе гаразд", or "Потребує уваги" and the list of what needs attention ([`shown_attention`]).
fn attention_html(v: &RegisterView, s: &StatusResponse) -> String {
    if shown_attention(&s.attention, v.lifted.1).is_empty() {
        return format!("<p>{}</p>", badge("Усе гаразд", Tone::Ok));
    }
    format!(
        "<p>{}</p>{}",
        badge("Потребує уваги", Tone::Bad),
        attention_list(v, s)
    )
}

/// One attention code in words (plain text). A register the start's tip guard blocked says
/// what happened with both ids, and what keeps «Прийняти касу заново» back when something does.
fn attention_sentence(v: &RegisterView, code: &str) -> String {
    if let (Some(r), "NODE_BLOCKED") = (&v.readopt, code) {
        let mut out = glossary::tip_block_sentence(
            r.history.tax_service_last.as_deref(),
            r.history.our_last_delivered.as_deref(),
        );
        if let Some(refusal) = &r.unmet {
            out.push(' ');
            out.push_str(&glossary::readopt_unmet(
                &super::maintenance::adopt_refusal_text(refusal),
            ));
        }
        return out;
    }
    glossary::attention(code)
        .map(str::to_string)
        .unwrap_or_else(|| code.to_string())
}

/// A sentence per attention code shown ([`shown_attention`]; a register the start's tip guard
/// blocked: what happened and «Прийняти касу заново»), on the register's own page.
fn attention_list(v: &RegisterView, s: &StatusResponse) -> String {
    let mut out = String::from("<ul class=\"attn\">");
    for code in shown_attention(&s.attention, v.lifted.1) {
        if let (Some(r), "NODE_BLOCKED") = (&v.readopt, code.as_str()) {
            out.push_str(&format!(
                "<li>{}</li>",
                readopt_attention(&v.cfg.fiscal_number, r)
            ));
            continue;
        }
        out.push_str(&format!("<li>{}</li>", esc(&attention_sentence(v, code))));
    }
    out.push_str("</ul>");
    out
}

/// The overview's table of registers: its head.
const OVERVIEW_HEAD: &str = "<div class=\"table-wrap\"><table class=\"regs\"><thead><tr>\
     <th>Каса</th><th>Підприємство</th><th>Податковий №</th><th>ІПН ПДВ</th><th>Режим</th>\
     <th>Зміна</th><th>Офлайн</th><th>Ключ</th><th>Увага</th></tr></thead><tbody>";

/// Seconds as `5:07` (hours, minutes), for the overview's one-line cells.
fn hours_minutes_short(secs: i64) -> String {
    let secs = secs.max(0);
    format!("{}:{:02}", secs / 3600, (secs % 3600) / 60)
}

/// The overview's «Офлайн» cell: ONE badge — this month's offline time against its limit
/// (red past 168 h, yellow instead when config lifts that limit), « · ліміт знято» / « · ліміти
/// знято» when config lifts a limit, and « · не передано N» while documents wait for the tax
/// service (then at least the warning tone) — with the offline session, the undelivered
/// documents and which limit is lifted in words in its `title`. The badge's text is built here
/// only.
fn offline_cell(v: &RegisterView, s: &StatusResponse) -> String {
    let mut text = format!(
        "{} з {} год",
        hours_minutes_short(s.offline_month_seconds_used),
        s.offline_month_seconds_limit / 3600
    );
    let mut tone = month_tone(s.offline_month_seconds_used);
    if v.lifted.1.is_some() && tone == Tone::Bad {
        tone = Tone::Warn;
    }
    let lifted = lifted_short(v.lifted);
    if let Some((mark, _)) = lifted {
        text.push_str(&format!(" · {mark}"));
    }
    if s.offline_backlog > 0 {
        text.push_str(&format!(" · не передано {}", s.offline_backlog));
        if tone != Tone::Bad {
            tone = Tone::Warn;
        }
    }
    let mut title = format!(
        "Офлайн-сесія: {}. Не передано в ДПС: {}.",
        session_words(v),
        backlog_words(s.offline_backlog)
    );
    if let Some((_, sentence)) = lifted {
        title.push(' ');
        title.push_str(sentence);
    }
    titled_td(Some(&title), &badge(&text, tone))
}

/// The overview's «Ключ» cell: the primary cashier's key as a badge without the word «ключ»
/// (the column says it: «прострочено», «не завантажено») and without the explanation; the whole
/// wording, when shortened, and «до <date>» in its `title`. The register's page keeps the whole
/// words (`key_badge`).
fn key_cell(v: &RegisterView, now: DateTime<Utc>) -> String {
    let (word, tone, until) = match &v.key {
        None => ("ключ не завантажено".to_string(), Tone::Bad, None),
        Some(k) => {
            let (word, tone) = key_word(k.valid_to, now);
            (word, tone, k.valid_to.map(|to| format!("до {}", kyiv(to))))
        }
    };
    let cut = cut_word(&word);
    let shown = cut.strip_prefix("ключ ").unwrap_or(cut);
    shown_badge_cell(shown, &word, tone, until.as_deref())
}

/// The overview's «Увага» cell: «Усе гаразд», or ONE badge with the count «N» (the column says
/// what it counts; `aria-label` «потребує уваги: N» for a screen reader) — a link to the
/// register's page, where each is said in full (a blocked register's «Прийняти касу заново»
/// too) — with the sentences `; `-joined in its `title` (one full stop, at the end). Only the
/// codes shown ([`shown_attention`]) are counted and said.
fn attention_cell(v: &RegisterView, s: &StatusResponse) -> String {
    let codes = shown_attention(&s.attention, v.lifted.1);
    if codes.is_empty() {
        return badge_cell("Усе гаразд", Tone::Ok, None);
    }
    let sentences: Vec<String> = codes
        .iter()
        .map(|code| {
            let sentence = attention_sentence(v, code);
            match sentence.strip_suffix('.') {
                Some(bare) => bare.to_string(),
                None => sentence,
            }
        })
        .collect();
    let count = codes.len();
    titled_td(
        None,
        &format!(
            "<a class=\"badge {}\" href=\"/kasa/{}\" title=\"{}.\" aria-label=\"потребує уваги: \
             {count}\">{count}</a>",
            Tone::Bad.class(),
            esc(&v.cfg.fiscal_number),
            esc(&sentences.join("; ")),
        ),
    )
}

/// One register as ONE line of the overview's table — no second line in any cell; the details
/// are in the cells' `title`: its number (the link to its page) with «тест» for a test
/// register, payer · point (cut by the stylesheet, in full in the `title`), the tax number, the
/// VAT payer number (empty when none), then mode, shift, offline time, key, and how many things
/// need attention. A status word's explanation is cut into the cell's `title` (see
/// `badge_cell`). A register that never started says so across the last five columns.
fn overview_row(v: &RegisterView, names: &HashMap<String, String>, now: DateTime<Utc>) -> String {
    let f = esc(&v.cfg.fiscal_number);
    let test = match v.cfg.fiscal_mode {
        FiscalMode::Test => format!(" {}", badge("тест", Tone::Info)),
        FiscalMode::Prod => String::new(),
    };
    let org = names_line(&v.cfg);
    let vat = v.cfg.vat_payer_inn.as_deref().unwrap_or("").trim();
    let mut out = format!(
        "<tr><td class=\"reg\"><a class=\"reg-link\" href=\"/kasa/{f}\">{f}</a>{test}</td>\
         <td class=\"org\" title=\"{org}\">{org}</td><td class=\"mono\">{}</td>\
         <td class=\"mono\">{}</td>",
        esc(v.cfg.tax_number.trim()),
        esc(vat)
    );
    match &v.status {
        None => {
            out.push_str("<td colspan=\"5\" class=\"small\">ще не запускалась у цьому шлюзі</td>")
        }
        Some(s) => {
            let (mode, mode_tone) = node_mode_word(s);
            out.push_str(&badge_cell(mode, mode_tone, None));
            let (shift, shift_tone) = shift_word(s);
            out.push_str(&badge_cell(
                shift,
                shift_tone,
                shift_opener(v, s, names).as_deref(),
            ));
            out.push_str(&offline_cell(v, s));
            out.push_str(&key_cell(v, now));
            out.push_str(&attention_cell(v, s));
        }
    }
    out.push_str("</tr>");
    out
}

/// The register's facts on its own page: test or production, payer and point, the payer's tax
/// numbers, then mode, shift, offline codes and time, key, the last documents, and what needs
/// attention.
fn card(v: &RegisterView, names: &HashMap<String, String>, now: DateTime<Utc>) -> String {
    let mut out = format!(
        "<section class=\"card\"><p class=\"sub\">{} {}</p>",
        fiscal_mode_badge(v.cfg.fiscal_mode),
        names_line(&v.cfg)
    );
    let numbers = taxpayer_line(&v.cfg);
    if !numbers.is_empty() {
        out.push_str(&format!("<p class=\"sub\">{numbers}</p>"));
    }
    let Some(s) = &v.status else {
        out.push_str(
            "<p>Каса ще не запускалась у цьому шлюзі (немає робочого стану).</p></section>",
        );
        return out;
    };
    out.push_str("<dl>");
    out.push_str(&format!("<dt>Режим</dt><dd>{}</dd>", node_mode_badge(s)));
    out.push_str(&format!(
        "<dt>Зміна</dt><dd>{}</dd>",
        shift_html(v, s, names)
    ));
    let codes = s.offline_codes_free;
    out.push_str(&format!(
        "<dt>Офлайн-коди</dt><dd>{codes} {}</dd>",
        plural(codes, "вільний", "вільні", "вільних")
    ));
    out.push_str(&format!(
        "<dt>Не передано в ДПС</dt><dd>{}</dd>",
        backlog_words(s.offline_backlog)
    ));
    out.push_str(&format!(
        "<dt>Офлайн-сесія</dt><dd>{}</dd>",
        esc(&session_line(v))
    ));
    out.push_str(&format!(
        "<dt>Офлайн за місяць</dt><dd>{}</dd>",
        month_badge(
            s.offline_month_seconds_used,
            s.offline_month_seconds_limit,
            v.lifted.1
        )
    ));
    out.push_str(&format!("<dt>Ключ</dt><dd>{}</dd>", key_html(v, now)));
    // The gateway's own newest document the tax service accepted — said whose it is: after
    // another program worked the register, the tax service's latest is another one (below).
    if let Some(no) = &s.last_server_fiscal_no {
        out.push_str(&format!(
            "<dt>Останній документ шлюза в ДПС</dt><dd class=\"mono\">{}</dd>",
            esc(no)
        ));
    }
    if let Some(theirs) = v
        .readopt
        .as_ref()
        .and_then(|r| r.history.tax_service_last.as_deref())
    {
        out.push_str(&format!(
            "<dt>Останній документ у ДПС</dt><dd class=\"mono\">{}</dd>",
            esc(theirs)
        ));
    }
    out.push_str("</dl>");
    // Shifts closed offline whose Z the tax service has not received yet, after which the next
    // shift was opened (design "a new shift during a long outage") — only when there are any.
    out.push_str(&detached_shifts_line(
        s.detached_shifts,
        "<p class=\"sub\">",
        "</p>",
    ));
    out.push_str(&attention_html(v, s));
    out.push_str("</section>");
    out
}

/// The one line about a register's DETACHED shifts — shifts closed offline whose Z the tax
/// service has not received yet, after which the next shift was opened — between `open` and
/// `close`; empty when there are none. The register page, the cashier console and the
/// diagnostics report say it in these same words.
pub(crate) fn detached_shifts_line(n: i64, open: &str, close: &str) -> String {
    if n > 0 {
        format!("{open}Закриті офлайн зміни, ще не передані до податкової: {n}{close}")
    } else {
        String::new()
    }
}

/// The attention codes a register's card and its overview row list. With the 168 h limit lifted
/// (`month_lifted_by`), a month past it is not a fault: the month line says so, and it is not
/// listed as needing attention (the status route still lists it — its contract is unchanged).
fn shown_attention<'a>(attention: &'a [String], month_lifted_by: Option<&str>) -> Vec<&'a String> {
    attention
        .iter()
        .filter(|code| {
            !(month_lifted_by.is_some() && code.as_str() == "OFFLINE_MONTH_LIMIT_REACHED")
        })
        .collect()
}

/// What a card says beside an offline time limit config lifts (`key` lifts it).
fn lifted_note(key: &str) -> &'static str {
    if key == crate::services::offline_regime::REGIME_KEY {
        "ліміт знято на період воєнного / надзвичайного стану, каса працює, поки є офлайн-коди"
    } else {
        "ліміт вимкнено в налаштуваннях шлюзу, каса працює, поки є офлайн-коди"
    }
}

/// The monthly offline time as a badge: [`month_tone`] while the limit is enforced; with it
/// lifted (`lifted_by`), past 168 h is no fault — yellow, and the line says the limit is lifted.
fn month_badge(used_secs: i64, limit_secs: i64, lifted_by: Option<&str>) -> String {
    let mut text = format!("{} з {} год", hours_minutes(used_secs), limit_secs / 3600);
    let mut tone = month_tone(used_secs);
    if let Some(key) = lifted_by {
        text.push_str(&format!(" — {}", lifted_note(key)));
        if tone == Tone::Bad {
            tone = Tone::Warn;
        }
    }
    badge(&text, tone)
}

/// The monthly offline time: red at the 168 h limit, yellow from 80 % of it.
fn month_tone(used_secs: i64) -> Tone {
    if used_secs >= OFFLINE_MONTH_MAX_SECONDS {
        Tone::Bad
    } else if used_secs * 10 >= OFFLINE_MONTH_MAX_SECONDS * 8 {
        Tone::Warn
    } else {
        Tone::Neutral
    }
}

pub(super) fn active_names(rows: &[operators::OperatorRow]) -> HashMap<String, String> {
    rows.iter()
        .filter(|r| r.is_active)
        .map(|r| (r.operator_id.clone(), r.name.clone()))
        .collect()
}

// ───────────────────────────── pages ─────────────────────────────

/// `GET /` — Каси.
pub(super) async fn overview(
    State(st): State<AdminUiState>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let sess = if uri.query() == Some(REFRESH_QUERY) {
        st.inner.sessions.unattended(&headers, now(&st))
    } else {
        session(&st, &headers)
    };
    let Some(sess) = sess else {
        return to_login();
    };
    let registers = match fiscal_number_config::list_all(&st.inner.main).await {
        Ok(r) => r,
        Err(e) => return internal_error("fiscal_number_config", &e),
    };
    let ops = match cashier_names(&st).await {
        Ok(o) => o,
        Err(r) => return r,
    };
    let names = active_names(&ops);
    let now = now(&st);
    let mut body = String::from("<h1>Каси</h1>");
    if let Some(check) = st.inner.clock_check.as_ref() {
        body.push_str(&clock_banner(&check.status()));
    }
    body.push_str(&advice_banner(&st.inner.main).await);
    if registers.is_empty() {
        body.push_str(
            "<p class=\"empty\">У шлюзі ще немає жодної каси. \
             <a href=\"/nova-kasa\">Додати касу</a></p>",
        );
    } else {
        body.push_str(OVERVIEW_HEAD);
        for cfg in registers {
            match register_view(&st, cfg).await {
                Ok(v) => body.push_str(&overview_row(&v, &names, now)),
                Err(r) => return r,
            }
        }
        body.push_str("</tbody></table></div>");
    }
    body.push_str(&super::ledger::backup_section(&st, now));
    body.push_str(&format!(
        "<p class=\"small\">Оновлено {} (Київ).</p>",
        esc(&kyiv_secs(now))
    ));
    signed_in_page(&st, &sess, "Каси", true, &body).await
}

/// The developer's collector's advice (`telemetry`): a newer version, a notice — TEXT ONLY;
/// nothing else is done with these two (what the collector can change by its answer is only how
/// often reports are made, for a while: `telemetry::runner`).
pub(super) async fn advice_banner(pool: &sqlx::SqlitePool) -> String {
    let Ok(Some(text)) =
        crate::problems::store::meta_get(pool, crate::telemetry::runner::META_ADVICE).await
    else {
        return String::new();
    };
    let Ok(advice) = serde_json::from_str::<prro_telemetry_contract::Advice>(&text) else {
        return String::new();
    };
    let mut out = String::new();
    let current = env!("CARGO_PKG_VERSION");
    if let Some(v) = advice.latest_version.filter(|v| v != current) {
        out.push_str(&format!(
            "<div class=\"card\" id=\"advice-version\"><p>Є новіша версія шлюзу: <b>{}</b> \
             (у вас {}). Оновлення — лише вручну.</p></div>",
            html::esc(&v),
            html::esc(current)
        ));
    }
    if let Some(n) = advice.notice {
        out.push_str(&format!(
            "<div class=\"card\" id=\"advice-notice\"><p>Повідомлення розробника: {}</p></div>",
            html::esc(&n)
        ));
    }
    out
}

/// The PC-clock check's banners (`runtime::clock_check`): the clock is wrong — until a check
/// finds it right again; the last checks gave no verdict. The reason a check failed stays in
/// the service log (it may name the configured address).
pub(super) fn clock_banner(status: &crate::runtime::clock_check::ClockStatus) -> String {
    let mut out = String::new();
    if let Some(judged) = status.skewed() {
        let seconds = (judged.skew_ms.unsigned_abs() + 500) / 1000;
        out.push_str(&super::settings::notice(
            &format!(
                "Годинник ПК розходиться з ДПС на {seconds} с ({}) — перевірте час Windows. \
                 Чеки несуть час цього ПК. Перевірено {} (Київ).",
                if judged.skew_ms > 0 {
                    "ПК поспішає"
                } else {
                    "ПК відстає"
                },
                kyiv_secs(judged.at)
            ),
            Tone::Bad,
        ));
    }
    if status.unverified() {
        let n = i64::from(status.consecutive_failures);
        out.push_str(&super::settings::notice(
            &format!(
                "Час ПК не вдалося перевірити за годинником ДПС: {n} {} поспіль без \
                 відповіді. Подробиці — в журналі служби.",
                plural(n, "перевірка", "перевірки", "перевірок"),
            ),
            Tone::Warn,
        ));
    }
    out
}

/// `GET /kasa/:fn` — one register in detail.
pub(super) async fn register(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    let cfg = match fiscal_number_config::get(&st.inner.main, &fiscal_number).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Html(html::page(
                    "Касу не знайдено",
                    Some(&sess.csrf),
                    None,
                    &format!(
                        "<div class=\"card\"><h1>Касу не знайдено</h1><p>Каси {} у шлюзі немає.</p>\
                         <p><a href=\"/\">До списку кас</a></p></div>",
                        esc(&fiscal_number)
                    ),
                )),
            )
                .into_response()
        }
        Err(e) => return internal_error("fiscal_number_config", &e),
    };
    let ops = match cashier_names(&st).await {
        Ok(o) => o,
        Err(r) => return r,
    };
    let names = active_names(&ops);
    let now = now(&st);
    let view = match register_view(&st, cfg).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut body = html::register_head(&fiscal_number, RegisterTab::Overview);
    body.push_str(&super::settings::listener_trouble(&st, &fiscal_number));
    body.push_str(&card(&view, &names, now));
    // The tax service holds another VAT payer number for the register than its settings
    // (`services::vat_number_check`): said here; nothing is changed by it.
    match crate::services::vat_number_check::current_difference(&st.inner.main, &fiscal_number)
        .await
    {
        Ok(Some(d)) => body.push_str(&format!(
            "<p class=\"banner warn\">{}</p>",
            esc(&d.page_line())
        )),
        Ok(None) => {}
        Err(e) => return internal_error("vat_number_check", &e),
    }
    // The register's other pages are the tab row of its head; the problem journal filtered to
    // this register is not one of them, so its link stays here.
    body.push_str(&format!(
        "<p class=\"pager\"><a href=\"/problemy?kasa={0}\">Журнал проблем каси →</a></p>",
        esc(&fiscal_number)
    ));
    match super::maintenance::summary(&st, &fiscal_number).await {
        Ok(section) => body.push_str(&section),
        Err(r) => return r,
    }

    // Cashiers.
    let roles = match cashier_roles::list(&st.inner.main, &fiscal_number).await {
        Ok(r) => r,
        Err(e) => return internal_error("cashier_roles", &e),
    };
    let certs = loaded_certs(&st, &fiscal_number);
    body.push_str("<h2>Касири</h2>");
    let mine: Vec<&operators::OperatorRow> = ops
        .iter()
        .filter(|o| o.is_active && o.fiscal_number == fiscal_number)
        .collect();
    if mine.is_empty() {
        body.push_str("<p class=\"empty\">Касирів не зареєстровано.</p>");
    } else {
        body.push_str(
            "<div class=\"table-wrap\"><table><thead><tr><th>Касир</th><th>Роль у ДПС</th>\
             <th>Сертифікат</th><th>Дійсний</th></tr></thead><tbody>",
        );
        for o in mine {
            let role = match roles.iter().find(|r| r.cashier_id == o.operator_id) {
                Some(r) if r.senior => badge("старший касир", Tone::Info),
                Some(_) => badge("касир", Tone::Neutral),
                None => badge("невідомо — ДПС ще не відповіла", Tone::Warn),
            };
            let primary = if o.is_primary {
                " <span class=\"small\">(основний)</span>"
            } else {
                ""
            };
            let (cert_html, valid_html) = match certs
                .iter()
                .find(|(id, _)| *id == o.operator_id)
                .and_then(|(_, der)| cert_info(der))
            {
                Some(c) => (
                    format!(
                        "{}<div class=\"small mono\">серійний № {}</div>{}",
                        esc(&c.holder),
                        esc(&c.serial),
                        c.key_id
                            .as_deref()
                            .map(|k| format!(
                                "<div class=\"small mono\">ідентифікатор ключа {}</div>",
                                esc(k)
                            ))
                            .unwrap_or_default()
                    ),
                    format!(
                        "{}{}",
                        c.valid_from
                            .map(|f| format!("<div class=\"small\">з {}</div>", esc(&kyiv(f))))
                            .unwrap_or_default(),
                        key_badge(c.valid_to, now)
                    ),
                ),
                None => (badge("ключ не завантажено", Tone::Bad), String::new()),
            };
            body.push_str(&format!(
                "<tr><td>{}{}<div class=\"small mono\">ІПН {}</div></td><td>{}</td><td>{}</td><td>{}</td></tr>",
                esc(&o.name),
                primary,
                esc(&o.operator_id),
                role,
                cert_html,
                valid_html
            ));
        }
        body.push_str("</tbody></table></div>");
    }

    // Documents the tax service did not accept.
    let held = match register_views::held_offline_documents(&st.inner.main, &fiscal_number).await {
        Ok(h) => h,
        Err(e) => return internal_error("held_offline_documents", &e),
    };
    body.push_str("<h2>Чеки, які ДПС не прийняв</h2>");
    if held.is_empty() {
        body.push_str("<p class=\"empty\">Таких чеків немає.</p>");
    } else {
        body.push_str(
            "<p class=\"small\">Ці документи видано офлайн, але ДПС їх не зареєструвала: одні вона \
             не прийняла, інші скасовано разом із відхиленим (наступні чеки тієї ж офлайн-сесії). \
             Покупці мають ці чеки на руках — їх треба пробити ще раз онлайн; нижче все, що для \
             цього потрібно.</p>\
             <div class=\"table-wrap\"><table><thead><tr><th class=\"num\">Локальний №</th>\
             <th>Офлайн-номер (код ДПС)</th><th>Чому</th>\
             <th>Документ</th><th>Час</th><th class=\"num\">Сума</th><th>Товари</th></tr></thead><tbody>",
        );
        for d in &held {
            body.push_str(&held_row(&fiscal_number, d));
        }
        body.push_str("</tbody></table></div>");
    }

    // Journal.
    let page_no = super::paging::page_number(&q, 1_000_000);
    let (limit, offset) = super::paging::window(page_no, JOURNAL_PAGE_SIZE);
    let mut rows = match register_views::audit_page_for_register(
        &st.inner.main,
        &fiscal_number,
        limit,
        offset,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("audit_log", &e),
    };
    let has_older = super::paging::cut(&mut rows, JOURNAL_PAGE_SIZE);
    // The confirmation `kvt2_confirm` writes says whether its document was issued offline only
    // by the document itself (F7): one read per such row on the page.
    let mut issued_offline: HashMap<i64, bool> = HashMap::new();
    for r in rows
        .iter()
        .filter(|r| r.event_type == "OFFLINE_DRAIN_KVT2_ADVANCED")
    {
        match register_views::document_issued_offline(&st.inner.main, &r.entity_id).await {
            Ok(Some(offline)) => {
                issued_offline.insert(r.audit_id, offline);
            }
            Ok(None) => {}
            Err(e) => return internal_error("fiscal_documents", &e),
        }
    }
    body.push_str(&format!(
        "<h2>Журнал</h2><p class=\"small\">Сторінка {page_no}, найновіші події зверху. Час — київський.</p>"
    ));
    if rows.is_empty() {
        body.push_str("<p class=\"empty\">Подій немає.</p>");
    } else {
        body.push_str(
            "<div class=\"table-wrap\"><table><thead><tr><th class=\"num\">Час</th><th>Подія</th>\
             <th>Важливість</th><th>Подробиці</th></tr></thead><tbody>",
        );
        for r in &rows {
            body.push_str(&journal_row(r, issued_offline.get(&r.audit_id).copied()));
        }
        body.push_str("</tbody></table></div>");
    }
    body.push_str(&super::paging::links(
        &format!("/kasa/{}", esc(&fiscal_number)),
        page_no,
        has_older,
    ));
    signed_in_page(&st, &sess, &format!("Каса {fiscal_number}"), false, &body).await
}

/// The offline fiscal number as shown: the tax service's code, never our ordinal.
pub(super) fn offline_code_html(code: Option<&str>) -> String {
    match code {
        Some(c) => format!("<span class=\"mono\">{}</span>", esc(c)),
        None => "<span class=\"small\">код невідомий</span>".to_string(),
    }
}

fn held_row(fiscal_number: &str, d: &HeldOfflineDocument) -> String {
    let items = items_html(&d.payload_json);
    let why = if d.cancelled_with_rejected {
        badge("скасовано разом із відхиленим", Tone::Warn)
    } else {
        badge("не прийнято", Tone::Bad)
    };
    let doc_hex: String = d.document_id.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "<tr><td class=\"num\"><a href=\"/kasa/{}/chek/{}\">{}</a></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td>\
         <td class=\"num\">{}</td><td>{}</td></tr>",
        esc(fiscal_number),
        esc(&doc_hex),
        d.lnd,
        offline_code_html(d.offline_code.as_deref()),
        why,
        esc(glossary::doc_type(&d.doc_type).unwrap_or(&d.doc_type)),
        esc(&kyiv_str(&d.business_ts)),
        d.total_sum_kop
            .map(money)
            .map(|m| esc(&m))
            .unwrap_or_default(),
        items
    )
}

/// The items of a stored canonical payload as a list: name, quantity × price = sum.
fn items_html(payload_json: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(payload_json) else {
        return "<span class=\"small\">склад чека недоступний</span>".to_string();
    };
    let Some(items) = v.get("items").and_then(|i| i.as_array()) else {
        return "<span class=\"small\">склад чека недоступний</span>".to_string();
    };
    let mut out = String::from("<ul class=\"attn\">");
    for it in items {
        let name = it.get("name").and_then(|n| n.as_str()).unwrap_or("?");
        let qty = it.get("quantity_thousandths").and_then(|q| q.as_i64());
        let price = it.get("price_kop").and_then(|p| p.as_i64());
        let sum = it.get("sum_kop").and_then(|s| s.as_i64());
        let mut line = name.to_string();
        if let (Some(q), Some(p)) = (qty, price) {
            line.push_str(&format!(" — {} × {}", format_qty(q), money(p)));
        }
        if let Some(s) = sum {
            line.push_str(&format!(" = {}", money(s)));
        }
        if let Some(u) = it.get("uktzed").and_then(|u| u.as_str()) {
            line.push_str(&format!(" (УКТЗЕД {u})"));
        }
        out.push_str(&format!("<li>{}</li>", esc(&line)));
    }
    out.push_str("</ul>");
    out
}

pub(super) fn format_qty(thousandths: i64) -> String {
    if thousandths % 1000 == 0 {
        (thousandths / 1000).to_string()
    } else {
        let s = format!("{:.3}", thousandths as f64 / 1000.0);
        s.trim_end_matches('0').replace('.', ",")
    }
}

/// One journal row; `issued_offline` — whether the row's document was issued offline, when it
/// is known and matters to the label ([`glossary::document_event`]).
fn journal_row(r: &AuditEntry, issued_offline: Option<bool>) -> String {
    let label = glossary::document_event(&r.event_type, issued_offline)
        .map(str::to_string)
        .unwrap_or_else(|| r.event_type.clone());
    let (sev, tone) = glossary::severity(r.severity.as_str());
    let details = glossary::event_details(&r.event_type, r.event_payload_json.as_deref())
        .unwrap_or_else(|| payload_summary(r.event_payload_json.as_deref()));
    format!(
        "<tr><td class=\"num\">{}</td><td>{}</td><td>{}</td><td class=\"small\">{}</td></tr>",
        esc(&kyiv_str(&r.created_at)),
        esc(&label),
        badge(sev, tone),
        esc(&details)
    )
}

/// Keys whose values never reach a page (secrets and file locations).
fn secret_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    [
        "pass", "secret", "token", "pin", "path", "private", "param_d", "jks", "pfx", "file",
    ]
    .iter()
    .any(|s| k.contains(s))
}

/// A value that looks like a file location is not shown either.
fn looks_like_path(v: &str) -> bool {
    let l = v.to_ascii_lowercase();
    l.starts_with('/')
        || l.starts_with("\\\\")
        || (l.len() > 2 && l.as_bytes()[1] == b':' && matches!(l.as_bytes()[2], b'\\' | b'/'))
        || [".jks", ".pfx", ".dat", ".zs2", ".p12", ".key"]
            .iter()
            .any(|ext| l.contains(ext))
}

/// A short summary of an audit payload: `key: value` pairs of its scalar fields, secrets
/// and file locations left out, at most ~240 characters. Not escaped — the caller escapes.
pub fn payload_summary(payload: Option<&str>) -> String {
    const MAX: usize = 240;
    let Some(p) = payload else {
        return String::new();
    };
    let text = match serde_json::from_str::<serde_json::Value>(p) {
        Ok(serde_json::Value::Object(map)) => map
            .iter()
            .filter(|(k, _)| !secret_key(k))
            .filter_map(|(k, v)| {
                let shown = match v {
                    serde_json::Value::String(s) if looks_like_path(s) => return None,
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Number(n) => n.to_string(),
                    serde_json::Value::Bool(b) => if *b { "так" } else { "ні" }.to_string(),
                    serde_json::Value::Null => return None,
                    _ => "…".to_string(),
                };
                Some(format!("{k}: {shown}"))
            })
            .collect::<Vec<_>>()
            .join("; "),
        Ok(_) | Err(_) => {
            if looks_like_path(p) {
                String::new()
            } else {
                p.to_string()
            }
        }
    };
    if text.chars().count() > MAX {
        let mut t: String = text.chars().take(MAX).collect();
        t.push('…');
        t
    } else {
        text
    }
}

// ───────────────────────────── sign-in / PIN ─────────────────────────────

/// The sign-in form; `next` — where the PIN leads (already through [`usable_next`]).
fn login_page(
    csrf: &str,
    next: Option<&str>,
    message: Option<&str>,
    status: StatusCode,
) -> Response {
    let msg = message
        .map(|m| format!("<p class=\"err\" role=\"alert\">{}</p>", esc(m)))
        .unwrap_or_default();
    let next = next
        .map(|n| format!("<input type=\"hidden\" name=\"next\" value=\"{}\">", esc(n)))
        .unwrap_or_default();
    let body = format!(
        "<div class=\"login card\"><h1>Вхід</h1>{msg}\
         <form method=\"post\" action=\"/login\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">{next}\
         <div><label for=\"pin\">PIN адміністратора</label>\
         <input id=\"pin\" name=\"pin\" type=\"password\" inputmode=\"numeric\" autocomplete=\"current-password\" autofocus required></div>\
         <button type=\"submit\">Увійти</button></form></div>",
        esc(csrf)
    );
    let mut resp = (status, Html(html::page("Вхід", None, None, &body))).into_response();
    if let Ok(v) = HeaderValue::from_str(&security::set_cookie(LOGIN_CSRF_COOKIE, csrf)) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

/// `GET /login[?next=<address>]`.
pub(super) async fn login_form(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let next = usable_next(query.get("next").map(String::as_str));
    if session(&st, &headers).is_some() {
        return Redirect::to(next.unwrap_or("/")).into_response();
    }
    login_page(&security::random_token(), next, None, StatusCode::OK)
}

fn locked_message(until: DateTime<Utc>) -> String {
    format!(
        "Забагато невдалих спроб. Вхід заблоковано до {} (Київ).",
        html::kyiv(until)
    )
}

/// `POST /login`.
pub(super) async fn login_post(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    let cookie_token = security::cookie(&headers, LOGIN_CSRF_COOKIE);
    let form_token = form.get("csrf").map(String::as_str);
    let csrf_ok = match (cookie_token.as_deref(), form_token) {
        (Some(c), Some(f)) if c.len() == 64 => pin::constant_time_eq(c.as_bytes(), f.as_bytes()),
        _ => false,
    };
    if !csrf_ok {
        return super::forbidden("Форма входу застаріла або підроблена. Оновіть сторінку входу.");
    }
    let entered = form.get("pin").cloned().unwrap_or_default();
    let outcome = {
        let _one_at_a_time = st.inner.pin_gate.lock().await;
        pin::check_entry(
            st.pin_desk(),
            UiRole::Admin,
            ADMIN_SUBJECT,
            entered,
            now(&st),
            "login",
        )
        .await
    };
    let fresh = security::random_token();
    let next = usable_next(form.get("next").map(String::as_str));
    match outcome {
        Err(e) => internal_error("pin_check", &e),
        Ok(CheckOutcome::Locked { until }) => login_page(
            &fresh,
            next,
            Some(&locked_message(until)),
            StatusCode::TOO_MANY_REQUESTS,
        ),
        Ok(CheckOutcome::Wrong { left }) => login_page(
            &fresh,
            next,
            Some(&format!(
                "Невірний PIN. {} {left} {} до блокування на {} хвилин.",
                plural(left, "Залишилась", "Залишилось", "Залишилось"),
                plural(left, "спроба", "спроби", "спроб"),
                pin::LOCK_MINUTES
            )),
            StatusCode::UNAUTHORIZED,
        ),
        Ok(CheckOutcome::Ok) => {
            let token = st
                .inner
                .sessions
                .create(UiRole::Admin, ADMIN_SUBJECT, now(&st));
            let mut resp = Redirect::to(next.unwrap_or("/")).into_response();
            for c in [
                security::set_cookie(SESSION_COOKIE, &token),
                security::clear_cookie(LOGIN_CSRF_COOKIE),
            ] {
                if let Ok(v) = HeaderValue::from_str(&c) {
                    resp.headers_mut().append(header::SET_COOKIE, v);
                }
            }
            resp
        }
    }
}

/// `POST /logout`.
pub(super) async fn logout(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if !sess.csrf_ok(form.get("csrf").map(String::as_str)) {
        return super::forbidden("Форма застаріла або підроблена.");
    }
    super::new_register::forget_session(&st, &sess);
    st.inner.sessions.remove(&headers);
    let mut resp = to_login();
    if let Ok(v) = HeaderValue::from_str(&security::clear_cookie(SESSION_COOKIE)) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

/// `GET /pin`.
pub(super) async fn pin_form(State(st): State<AdminUiState>, headers: HeaderMap) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    pin_page(&st, &sess, None, StatusCode::OK).await
}

async fn pin_page(
    st: &AdminUiState,
    sess: &Session,
    message: Option<(&str, Tone)>,
    status: StatusCode,
) -> Response {
    let msg = message
        .map(|(m, tone)| {
            format!(
                "<p class=\"banner {}\" role=\"alert\">{}</p>",
                tone.class(),
                esc(m)
            )
        })
        .unwrap_or_default();
    let body = format!(
        "<h1>Змінити PIN</h1>{msg}<div class=\"card\"><form method=\"post\" action=\"/pin\" \
         class=\"stack\">{}</form>\
         <p class=\"small\">PIN — від 4 до 12 цифр. Заводський PIN {} використати не можна.</p></div>",
        pin_fields(&sess.csrf),
        esc(DEFAULT_PIN)
    );
    let mut resp = signed_in_page_in(st, sess, Section::Pin, "Змінити PIN", false, &body).await;
    *resp.status_mut() = status;
    resp
}

/// `POST /pin`.
pub(super) async fn pin_post(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if !sess.csrf_ok(form.get("csrf").map(String::as_str)) {
        return super::forbidden("Форма застаріла або підроблена. Оновіть сторінку.");
    }
    let current = form.get("current").cloned().unwrap_or_default();
    let new = form.get("new").cloned().unwrap_or_default();
    let confirm = form.get("confirm").cloned().unwrap_or_default();
    let refuse = |m: &'static str| (m, Tone::Bad);
    if !pin::is_valid_pin_format(&new) {
        return pin_page(
            &st,
            &sess,
            Some(refuse("Новий PIN має складатися з 4–12 цифр.")),
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    if new != confirm {
        return pin_page(
            &st,
            &sess,
            Some(refuse("Новий PIN і повтор не збігаються.")),
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    if new == DEFAULT_PIN {
        return pin_page(
            &st,
            &sess,
            Some(refuse(
                "Заводський PIN 2101 використати не можна — оберіть інший.",
            )),
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    let _one_at_a_time = st.inner.pin_gate.lock().await;
    let outcome = pin::check_entry(
        st.pin_desk(),
        UiRole::Admin,
        ADMIN_SUBJECT,
        current,
        now(&st),
        "pin_change",
    )
    .await;
    match outcome {
        Err(e) => internal_error("pin_check", &e),
        Ok(CheckOutcome::Locked { until }) => {
            // Guessing the current PIN from a signed-in session ends every session.
            super::new_register::forget_session(&st, &sess);
            st.inner
                .sessions
                .remove_subject(UiRole::Admin, ADMIN_SUBJECT);
            login_page(
                &security::random_token(),
                None,
                Some(&locked_message(until)),
                StatusCode::TOO_MANY_REQUESTS,
            )
        }
        Ok(CheckOutcome::Wrong { left }) => {
            let m = format!(
                "Поточний PIN невірний. До блокування на {} хвилин: {left} {}.",
                pin::LOCK_MINUTES,
                plural(left, "спроба", "спроби", "спроб")
            );
            pin_page(&st, &sess, Some((&m, Tone::Bad)), StatusCode::UNAUTHORIZED).await
        }
        Ok(CheckOutcome::Ok) => {
            if let Err(e) = pin::change(
                &st.inner.main,
                &st.inner.secure,
                UiRole::Admin,
                ADMIN_SUBJECT,
                new,
                st.inner.kdf_iterations,
                now(&st),
            )
            .await
            {
                return internal_error("pin_change", &e);
            }
            // A new PIN ends every other session; this browser gets a fresh one.
            super::new_register::forget_session(&st, &sess);
            st.inner
                .sessions
                .remove_subject(UiRole::Admin, ADMIN_SUBJECT);
            let token = st
                .inner
                .sessions
                .create(UiRole::Admin, ADMIN_SUBJECT, now(&st));
            let mut fresh_headers = HeaderMap::new();
            if let Ok(v) = HeaderValue::from_str(&format!("{SESSION_COOKIE}={token}")) {
                fresh_headers.insert(header::COOKIE, v);
            }
            let Some(new_sess) = session(&st, &fresh_headers) else {
                return to_login();
            };
            let mut resp = pin_page(
                &st,
                &new_sess,
                Some(("PIN змінено.", Tone::Ok)),
                StatusCode::OK,
            )
            .await;
            if let Ok(v) = HeaderValue::from_str(&security::set_cookie(SESSION_COOKIE, &token)) {
                resp.headers_mut().append(header::SET_COOKIE, v);
            }
            resp
        }
    }
}

/// `GET /static/app.css`.
pub(super) async fn css() -> Response {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        html::CSS,
    )
        .into_response()
}

/// Anything else.
pub(super) async fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Html(html::page(
            "Не знайдено",
            None,
            None,
            "<div class=\"card\"><h1>Сторінку не знайдено</h1><p><a href=\"/\">На головну</a></p></div>",
        )),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_summary_drops_secrets_and_paths() {
        let s = payload_summary(Some(
            r#"{"key_path":"/home/x/key.jks","key_pass":"hunter2","pin":"2101","note":"C:\\keys\\a.pfx","reason":"ok","n":3}"#,
        ));
        assert!(!s.contains("hunter2") && !s.contains("key.jks") && !s.contains("2101"));
        assert!(!s.contains("a.pfx"));
        assert!(s.contains("reason: ok") && s.contains("n: 3"));
    }

    /// File locations never reach a page — whatever the extension — and ordinary text does.
    #[test]
    fn looks_like_path_recognises_file_locations_only() {
        for path in [
            "C:\\keys\\folder",
            "D:/data/k",
            "c:\\x",
            "/home/u/k",
            "\\\\nas\\keys",
            "key.jks",
            "a.PFX",
        ] {
            assert!(looks_like_path(path), "{path}");
        }
        for text in [
            "",
            "C",
            "C:",
            "ab/cd",
            "a:b",
            "normal text",
            "bad password",
            "10:30",
        ] {
            assert!(!looks_like_path(text), "{text}");
        }
    }

    #[test]
    fn payload_summary_scalars_nulls_and_length() {
        let s = payload_summary(Some(
            r#"{"flag":true,"off":false,"nothing":null,"list":[1]}"#,
        ));
        assert_eq!(s, "flag: так; list: …; off: ні");
        let exact = format!("{{\"a\":\"{}\"}}", "x".repeat(237));
        assert_eq!(
            payload_summary(Some(&exact)),
            format!("a: {}", "x".repeat(237))
        );
        let over = format!("{{\"a\":\"{}\"}}", "x".repeat(238));
        assert_eq!(
            payload_summary(Some(&over)),
            format!("a: {}…", "x".repeat(237))
        );
        assert_eq!(payload_summary(None), "");
        assert_eq!(payload_summary(Some("plain words")), "plain words");
        assert_eq!(payload_summary(Some("/etc/keys/a")), "");
    }

    #[test]
    fn quantities() {
        assert_eq!(format_qty(2000), "2");
        assert_eq!(format_qty(1500), "1,5");
        assert_eq!(format_qty(125), "0,125");
    }

    /// Key expiry: green above 30 days, yellow at 30 down to 8, red at 7 and below.
    #[test]
    fn key_badge_thresholds() {
        let now = Utc::now();
        let d = chrono::Duration::days;
        let h = chrono::Duration::hours;
        let tone = |to: Option<DateTime<Utc>>| {
            let b = key_badge(to, now);
            ["ok", "warn", "bad"]
                .into_iter()
                .find(|t| b.contains(&format!("badge {t}\"")))
                .unwrap_or("none")
        };
        assert_eq!(tone(Some(now + d(31) + h(1))), "ok");
        assert_eq!(tone(Some(now + d(30) + h(1))), "warn");
        assert_eq!(tone(Some(now + d(8) + h(1))), "warn");
        assert_eq!(tone(Some(now + d(7) + h(1))), "bad");
        assert_eq!(tone(Some(now + h(1))), "bad");
        assert_eq!(tone(None), "warn");
        assert!(key_badge(Some(now - h(1)), now).contains("ключ прострочено"));
        assert!(key_badge(Some(now + d(7) + h(1)), now).contains("через 7 днів"));
        assert!(key_badge(Some(now + d(40) + h(1)), now).contains("діє ще 40 днів"));
    }

    fn view(status: Option<StatusResponse>) -> RegisterView {
        RegisterView {
            cfg: FnConfig {
                fiscal_number: "4000000001".into(),
                tax_number: "12345678".into(),
                vat_payer_inn: None,
                fiscal_mode: FiscalMode::Test,
                org_name: Some("ФОП Тест".into()),
                point_name: Some("Кіоск".into()),
                org_address: None,
                tsp_enabled: false,
                offline_enabled: true,
                national_check_enabled: false,
                min_offline_codes: 0,
                max_offline_codes: 0,
            },
            status,
            shift: None,
            session_seconds: None,
            key: None,
            readopt: None,
            lifted: (None, None),
        }
    }

    fn status(backlog: i64, attention: &[&str]) -> StatusResponse {
        StatusResponse {
            schema_version: "1".into(),
            fiscal_number: "4000000001".into(),
            fiscal_mode: Some("test".into()),
            node_mode: "ONLINE".into(),
            shift_state: "CLOSED".into(),
            current_shift_id: None,
            next_local_number: 1,
            next_z_report_number: 1,
            last_server_fiscal_no: None,
            offline_session: None,
            key_valid_to: None,
            key_expiry_warning: false,
            offline_backlog: backlog,
            manual_reconciliation: 0,
            ruled_out_documents: 0,
            offline_codes_free: 3,
            offline_month_seconds_used: 0,
            offline_month_seconds_limit: OFFLINE_MONTH_MAX_SECONDS,
            attention: attention.iter().map(|a| a.to_string()).collect(),
            pending_restart: None,
            detached_shifts: 0,
        }
    }

    /// The attention badge's `title` for `codes`: the sentences (escaped) without their full
    /// stops, `; `-joined, one full stop at the end.
    fn joined(codes: &[&str]) -> String {
        let bare: Vec<String> = codes
            .iter()
            .map(|c| esc(glossary::attention(c).unwrap().strip_suffix('.').unwrap()))
            .collect();
        format!("{}.", bare.join("; "))
    }

    /// A status word's explanation does not widen the row: the badge says the word up to « — »
    /// or « (», the whole word is in the cell's `title` — before the cell's own detail.
    #[test]
    fn a_status_words_explanation_goes_into_the_title() {
        let now = Utc::now();
        let mut names = HashMap::new();
        names.insert("1234567890".to_string(), "Іван Петренко".to_string());
        let mut s = status(0, &[]);
        s.node_mode = "STOP_MODE".into();
        s.shift_state = "OPENED_LOCAL_PENDING_DRAIN".into();
        let mut v = view(Some(s));
        v.shift = Some(ShiftOpening {
            opened_by_cashier_id: "1234567890".into(),
            opened_at: Some("2026-12-09T06:15:00Z".into()),
        });
        let to = now + chrono::Duration::days(5) + chrono::Duration::hours(1);
        v.key = Some(CertInfo {
            holder: "Іван Петренко".into(),
            issuer: "АЦСК".into(),
            serial: "01".into(),
            key_id: None,
            valid_from: None,
            valid_to: Some(to),
        });
        let row = overview_row(&v, &names, now);
        for part in [
            "<td title=\"стоп — потрібна людина\"><span class=\"badge bad\">стоп</span></td>"
                .to_string(),
            "<td title=\"відкрита офлайн (чекає передачі в ДПС); з 09.12.2026 08:15, касир Іван \
             Петренко\"><span class=\"badge info\">відкрита офлайн</span></td>"
                .to_string(),
            format!(
                "<td title=\"закінчується через 5 днів — терміново замініть; до {}\"><span \
                 class=\"badge bad\">закінчується через 5 днів</span></td>",
                kyiv(to)
            ),
        ] {
            assert!(row.contains(&part), "{part}: {row}");
        }
        // The register's own card keeps the whole words.
        let c = card(&v, &names, now);
        assert!(c.contains(">стоп — потрібна людина</span>"), "{c}");
        assert!(
            c.contains(">відкрита офлайн (чекає передачі в ДПС)</span>"),
            "{c}"
        );
    }

    /// The «Ключ» cell says the key's state without the word «ключ» (the column says it) and
    /// without the explanation — the whole wording, and the date, in its `title`; the register's
    /// page keeps the whole words, every state.
    #[test]
    fn the_key_badge_is_short_in_the_row_and_whole_on_the_register_page() {
        let now = Utc::now();
        let names = HashMap::new();
        let (d, h) = (chrono::Duration::days, chrono::Duration::hours);
        let key = |valid_to: Option<DateTime<Utc>>| CertInfo {
            holder: "Іван Петренко".into(),
            issuer: "АЦСК".into(),
            serial: "01".into(),
            key_id: None,
            valid_from: None,
            valid_to,
        };
        let (expired, soon, month, long) = (
            now - h(1),
            now + d(5) + h(1),
            now + d(20) + h(1),
            now + d(40) + h(1),
        );
        // (the key, the row's cell, the register page's badge)
        let cases = [
            (
                None,
                "<td title=\"ключ не завантажено\"><span class=\"badge bad\">не завантажено</span>\
                 </td>"
                    .to_string(),
                "<span class=\"badge bad\">ключ не завантажено</span>",
            ),
            (
                Some(key(Some(expired))),
                format!(
                    "<td title=\"ключ прострочено; до {}\"><span class=\"badge bad\">прострочено\
                     </span></td>",
                    kyiv(expired)
                ),
                "<span class=\"badge bad\">ключ прострочено</span>",
            ),
            (
                Some(key(Some(soon))),
                format!(
                    "<td title=\"закінчується через 5 днів — терміново замініть; до {}\"><span \
                     class=\"badge bad\">закінчується через 5 днів</span></td>",
                    kyiv(soon)
                ),
                "<span class=\"badge bad\">закінчується через 5 днів — терміново замініть</span>",
            ),
            (
                Some(key(Some(month))),
                format!(
                    "<td title=\"до {}\"><span class=\"badge warn\">закінчується через 20 днів\
                     </span></td>",
                    kyiv(month)
                ),
                "<span class=\"badge warn\">закінчується через 20 днів</span>",
            ),
            (
                Some(key(Some(long))),
                format!(
                    "<td title=\"до {}\"><span class=\"badge ok\">діє ще 40 днів</span></td>",
                    kyiv(long)
                ),
                "<span class=\"badge ok\">діє ще 40 днів</span>",
            ),
            (
                Some(key(None)),
                "<td><span class=\"badge warn\">термін дії невідомий</span></td>".to_string(),
                "<span class=\"badge warn\">термін дії невідомий</span>",
            ),
        ];
        for (k, row_cell, page_badge) in cases {
            let mut v = view(Some(status(0, &[])));
            v.key = k;
            let row = overview_row(&v, &names, now);
            assert!(row.contains(&row_cell), "{row_cell}: {row}");
            assert!(!row.contains(">ключ "), "{row}");
            let c = card(&v, &names, now);
            assert!(
                c.contains(&format!("<dt>Ключ</dt><dd>{page_badge}")),
                "{page_badge}: {c}"
            );
        }
    }

    /// The overview's row: the register (its number linking to its page, «тест» for a test
    /// register), payer · point, the tax number, the VAT payer number (empty: none), mode,
    /// shift, the offline badge (the session and the undelivered documents in its `title`), key,
    /// and «Усе гаразд» or how many things need attention; a register that never started says
    /// so across the last five columns.
    #[test]
    fn an_overview_row_says_the_registers_state() {
        let now = Utc::now();
        let names = HashMap::new();
        let row = overview_row(&view(Some(status(0, &[]))), &names, now);
        for part in [
            "<tr><td class=\"reg\"><a class=\"reg-link\" href=\"/kasa/4000000001\">4000000001</a> \
             <span class=\"badge info\">тест</span></td><td class=\"org\" \
             title=\"ФОП Тест · Кіоск\">ФОП Тест · Кіоск</td><td class=\"mono\">12345678</td>\
             <td class=\"mono\"></td>",
            "<td><span class=\"badge ok\">онлайн</span></td>",
            "<td><span class=\"badge neutral\">закрита</span></td>",
            "<td title=\"Офлайн-сесія: зараз не в офлайні (ліміт 36 год). Не передано в ДПС: \
             нічого.\"><span class=\"badge neutral\">0:00 з 168 год</span></td>",
            "<td title=\"ключ не завантажено\"><span class=\"badge bad\">не завантажено</span></td>",
            "<td><span class=\"badge ok\">Усе гаразд</span></td></tr>",
        ] {
            assert!(row.contains(part), "{part}: {row}");
        }
        assert!(!row.contains("· не передано"), "nothing undelivered: {row}");
        let row = overview_row(&view(Some(status(5, &["NO_OFFLINE_CODES"]))), &names, now);
        for part in [
            "<span class=\"badge warn\">0:00 з 168 год · не передано 5</span>",
            "Не передано в ДПС: 5 документів (передадуться, коли буде зв&#39;язок).\"",
            "<td><a class=\"badge bad\" href=\"/kasa/4000000001\" title=\"Закінчилися \
             офлайн-коди: без зв&#39;язку з ДПС каса не зможе працювати.\" \
             aria-label=\"потребує уваги: 1\">1</a></td></tr>",
        ] {
            assert!(row.contains(part), "{part}: {row}");
        }
        assert!(!row.contains("Усе гаразд"), "{row}");
        let row = overview_row(&view(None), &names, now);
        assert!(
            row.ends_with(
                "<td class=\"mono\">12345678</td><td class=\"mono\"></td><td colspan=\"5\" \
                 class=\"small\">ще не запускалась у цьому шлюзі</td></tr>"
            ),
            "{row}"
        );
    }

    /// The overview's row says HOW MANY things need attention — one badge, a link to the
    /// register's page — with every sentence in its `title`; the register's own card shows them
    /// all as a list.
    #[test]
    fn an_overview_row_shows_two_attention_lines_and_counts_the_rest() {
        let now = Utc::now();
        let names = HashMap::new();
        let codes = [
            "NODE_STOP_MODE",
            "NO_SIGNING_KEY",
            "NO_OFFLINE_CODES",
            "AUTO_REPLENISH_STOPPED",
        ];
        let sentence = |c: &str| esc(glossary::attention(c).unwrap());
        let row = overview_row(&view(Some(status(0, &codes))), &names, now);
        assert!(
            row.contains(&format!(
                "<a class=\"badge bad\" href=\"/kasa/4000000001\" title=\"{}\" \
                 aria-label=\"потребує уваги: 4\">4</a>",
                joined(&codes)
            )),
            "{row}"
        );
        assert!(!row.contains("<ul") && !row.contains("<li"), "{row}");
        let row = overview_row(&view(Some(status(0, &codes[..2]))), &names, now);
        assert!(
            row.contains(" aria-label=\"потребує уваги: 2\">2</a>"),
            "{row}"
        );
        assert!(!row.contains(&sentence(codes[2])), "{row}");
        let c = card(&view(Some(status(0, &codes))), &names, now);
        for code in codes {
            assert!(
                c.contains(&format!("<li>{}</li>", sentence(code))),
                "{code}: {c}"
            );
        }
        assert!(!c.contains("class=\"more\""), "{c}");
    }

    /// A register's row is ONE line: one `<tr>`, no `<div>` and no `<br>` in it — the opener of
    /// the shift, the key's end date, the offline session and the attention sentences are in
    /// the cells' `title`. The same for a register that never started.
    #[test]
    fn an_overview_row_is_one_line() {
        let now = Utc::now();
        let mut names = HashMap::new();
        names.insert("1234567890".to_string(), "Іван Петренко".to_string());
        let mut s = status(3, &["NO_OFFLINE_CODES", "KEY_EXPIRING"]);
        s.shift_state = "OPENED".into();
        let mut v = view(Some(s));
        v.shift = Some(ShiftOpening {
            opened_by_cashier_id: "1234567890".into(),
            opened_at: Some("2026-12-09T06:15:00Z".into()),
        });
        v.session_seconds = Some(2 * 3600 + 5 * 60);
        let to = now + chrono::Duration::days(40) + chrono::Duration::hours(1);
        v.key = Some(CertInfo {
            holder: "Іван Петренко".into(),
            issuer: "АЦСК".into(),
            serial: "01".into(),
            key_id: None,
            valid_from: None,
            valid_to: Some(to),
        });
        for row in [
            overview_row(&v, &names, now),
            overview_row(&view(None), &names, now),
        ] {
            assert_eq!(row.matches("<tr").count(), 1, "{row}");
            assert!(row.starts_with("<tr>") && row.ends_with("</tr>"), "{row}");
            assert!(!row.contains("<div") && !row.contains("<br"), "{row}");
        }
        let row = overview_row(&v, &names, now);
        for part in [
            "<td title=\"з 09.12.2026 08:15, касир Іван Петренко\"><span class=\"badge ok\">\
             відкрита</span></td>"
                .to_string(),
            format!(
                "<td title=\"до {}\"><span class=\"badge ok\">діє ще 40 днів</span></td>",
                kyiv(to)
            ),
            "<td title=\"Офлайн-сесія: 2 год 05 хв з 36 год. Не передано в ДПС: 3 документи \
             (передадуться, коли буде зв&#39;язок).\"><span class=\"badge warn\">0:00 з 168 год · \
             не передано 3</span></td>"
                .to_string(),
        ] {
            assert!(row.contains(&part), "{part}: {row}");
        }
    }

    /// «тест» stands beside the number of a test register only; a production register has no
    /// mark there.
    #[test]
    fn the_test_mark_is_shown_for_a_test_register_only() {
        let now = Utc::now();
        let names = HashMap::new();
        let row = overview_row(&view(Some(status(0, &[]))), &names, now);
        assert!(
            row.contains(">4000000001</a> <span class=\"badge info\">тест</span></td>"),
            "{row}"
        );
        let mut prod = view(Some(status(0, &[])));
        prod.cfg.fiscal_mode = FiscalMode::Prod;
        let row = overview_row(&prod, &names, now);
        assert!(
            row.starts_with(
                "<tr><td class=\"reg\"><a class=\"reg-link\" href=\"/kasa/4000000001\">\
                 4000000001</a></td><td class=\"org\""
            ),
            "{row}"
        );
        assert!(!row.contains("тест"), "{row}");
    }

    /// The tax number and the VAT payer number each have their own cell, in that order; the VAT
    /// cell is empty for a register that is no VAT payer (none, or blank).
    #[test]
    fn the_tax_numbers_have_their_own_cells() {
        let now = Utc::now();
        let names = HashMap::new();
        let mut v = view(Some(status(0, &[])));
        v.cfg.tax_number = "1234567890".into();
        v.cfg.vat_payer_inn = Some("123456789012".into());
        let row = overview_row(&v, &names, now);
        assert!(
            row.contains(
                "Кіоск</td><td class=\"mono\">1234567890</td><td class=\"mono\">123456789012</td>\
                 <td><span class=\"badge ok\">онлайн"
            ),
            "{row}"
        );
        for none in [None, Some("  ".to_string())] {
            v.cfg.vat_payer_inn = none;
            let row = overview_row(&v, &names, now);
            assert!(
                row.contains(
                    "<td class=\"mono\">1234567890</td><td class=\"mono\"></td><td><span \
                     class=\"badge ok\">онлайн"
                ),
                "{row}"
            );
        }
    }

    /// «Увага»: «Усе гаразд» with nothing; otherwise ONE red badge with the count, a link to the
    /// register's page, the sentences `; `-joined in its `title`.
    #[test]
    fn the_attention_badge_counts_and_titles_the_codes() {
        let now = Utc::now();
        let names = HashMap::new();
        let sentence = |c: &str| esc(glossary::attention(c).unwrap());
        let row = overview_row(&view(Some(status(0, &[]))), &names, now);
        assert!(
            row.ends_with("<td><span class=\"badge ok\">Усе гаразд</span></td></tr>"),
            "{row}"
        );
        assert!(!row.contains("потребує уваги"), "{row}");
        let row = overview_row(&view(Some(status(0, &["NODE_STOP_MODE"]))), &names, now);
        assert!(
            row.ends_with(&format!(
                "<td><a class=\"badge bad\" href=\"/kasa/4000000001\" title=\"{}\" \
                 aria-label=\"потребує уваги: 1\">1</a></td></tr>",
                sentence("NODE_STOP_MODE")
            )),
            "{row}"
        );
        let three = ["NODE_STOP_MODE", "NO_SIGNING_KEY", "NO_OFFLINE_CODES"];
        let row = overview_row(&view(Some(status(0, &three))), &names, now);
        let bare = |c: &str| sentence(c).strip_suffix('.').unwrap().to_string();
        assert!(
            row.ends_with(&format!(
                "<td><a class=\"badge bad\" href=\"/kasa/4000000001\" title=\"{}; {}; {}.\" \
                 aria-label=\"потребує уваги: 3\">3</a></td></tr>",
                bare(three[0]),
                bare(three[1]),
                bare(three[2])
            )),
            "{row}"
        );
        assert!(!row.contains(".;"), "{row}");
        assert!(!row.contains("Усе гаразд"), "{row}");
    }

    /// Undelivered documents stay visible in the offline badge (« · не передано N», at least the
    /// warning tone, red kept red); with none the badge is the month's time only.
    #[test]
    fn undelivered_documents_show_in_the_offline_badge_only_when_there_are_some() {
        let now = Utc::now();
        let names = HashMap::new();
        let row = overview_row(&view(Some(status(0, &[]))), &names, now);
        assert!(
            row.contains("><span class=\"badge neutral\">0:00 з 168 год</span></td>"),
            "{row}"
        );
        assert!(!row.contains("· не передано"), "{row}");
        let row = overview_row(&view(Some(status(1, &[]))), &names, now);
        assert!(
            row.contains("><span class=\"badge warn\">0:00 з 168 год · не передано 1</span></td>"),
            "{row}"
        );
        let mut s = status(2, &[]);
        s.offline_month_seconds_used = OFFLINE_MONTH_MAX_SECONDS + 30 * 60;
        let row = overview_row(&view(Some(s)), &names, now);
        assert!(
            row.contains("><span class=\"badge bad\">168:30 з 168 год · не передано 2</span></td>"),
            "{row}"
        );
    }

    /// A long payer · point is cut by the stylesheet; its full text is in the cell's `title`.
    #[test]
    fn a_long_business_name_is_in_the_title_in_full() {
        let now = Utc::now();
        let names = HashMap::new();
        let long = "Товариство з обмеженою відповідальністю «Смачна випічка Подолу, Оболоні та \
                    Лівого берега»";
        let mut v = view(Some(status(0, &[])));
        v.cfg.org_name = Some(long.into());
        let row = overview_row(&v, &names, now);
        let full = format!("{long} · Кіоск");
        assert!(
            row.contains(&format!("<td class=\"org\" title=\"{full}\">{full}</td>")),
            "{row}"
        );
    }

    /// A payer's name with `"` and `<` is escaped both in the cell and in its `title`.
    #[test]
    fn the_business_name_is_escaped_in_the_cell_and_its_title() {
        let now = Utc::now();
        let names = HashMap::new();
        let mut v = view(Some(status(0, &[])));
        v.cfg.org_name = Some("ТОВ \"Ромашка\" <Плюс>".into());
        let row = overview_row(&v, &names, now);
        assert!(
            row.contains(
                "<td class=\"org\" title=\"ТОВ &quot;Ромашка&quot; &lt;Плюс&gt; · Кіоск\">ТОВ \
                 &quot;Ромашка&quot; &lt;Плюс&gt; · Кіоск</td>"
            ),
            "{row}"
        );
        assert!(
            !row.contains("\"Ромашка\"") && !row.contains("<Плюс>"),
            "{row}"
        );
    }

    fn numbers(tax: &str, vat: Option<&str>) -> String {
        let mut cfg = view(None).cfg;
        cfg.tax_number = tax.into();
        cfg.vat_payer_inn = vat.map(str::to_string);
        taxpayer_line(&cfg)
    }

    /// The tax number is named by its length: 8 digits ЄДРПОУ, 10 digits РНОКПП, anything else
    /// «податковий номер»; blank — nothing.
    #[test]
    fn taxpayer_line_names_the_tax_number_by_its_length() {
        assert_eq!(
            numbers("12345678", None),
            "ЄДРПОУ <span class=\"mono\">12345678</span>"
        );
        assert_eq!(
            numbers("1234567890", None),
            "РНОКПП <span class=\"mono\">1234567890</span>"
        );
        // Length alone does not name it: eight or ten characters that are not all digits are
        // neither an ЄДРПОУ nor an РНОКПП.
        for other in ["123456789", "123456789012", "1234567A", "123456789A"] {
            assert_eq!(
                numbers(other, None),
                format!("податковий номер <span class=\"mono\">{other}</span>")
            );
        }
        assert_eq!(
            numbers(" 12345678 ", None),
            "ЄДРПОУ <span class=\"mono\">12345678</span>"
        );
        assert_eq!(numbers("", None), "");
        assert_eq!(numbers("   ", None), "");
    }

    /// The VAT payer number follows the tax number when there is one; none or blank — nothing;
    /// both absent — the line is empty.
    #[test]
    fn taxpayer_line_adds_the_vat_number_only_when_there_is_one() {
        assert_eq!(
            numbers("12345678", Some("123456789012")),
            "ЄДРПОУ <span class=\"mono\">12345678</span> · ІПН платника ПДВ <span \
             class=\"mono\">123456789012</span>"
        );
        assert_eq!(
            numbers("", Some("123456789012")),
            "ІПН платника ПДВ <span class=\"mono\">123456789012</span>"
        );
        assert!(!numbers("12345678", None).contains("ПДВ"));
        assert!(!numbers("12345678", Some("")).contains("ПДВ"));
        assert!(!numbers("12345678", Some("   ")).contains("ПДВ"));
        assert_eq!(numbers("", None), "");
        assert_eq!(numbers(" ", Some(" ")), "");
    }

    /// The register's card names the payer's numbers under the payer · point; a register with
    /// neither has no such line.
    #[test]
    fn the_register_card_names_the_tax_numbers() {
        let now = Utc::now();
        let names = HashMap::new();
        let mut v = view(Some(status(0, &[])));
        v.cfg.tax_number = "1234567890".into();
        v.cfg.vat_payer_inn = Some("123456789012".into());
        let c = card(&v, &names, now);
        assert!(
            c.contains(
                "ФОП Тест · Кіоск</p><p class=\"sub\">РНОКПП <span class=\"mono\">1234567890</span> \
                 · ІПН платника ПДВ <span class=\"mono\">123456789012</span></p><dl>"
            ),
            "{c}"
        );
        v.cfg.tax_number = String::new();
        v.cfg.vat_payer_inn = None;
        let c = card(&v, &names, now);
        assert!(c.contains("ФОП Тест · Кіоск</p><dl>"), "{c}");
    }

    /// The register's card on its page: test or production with payer · point, the payer's
    /// numbers, then the facts; a register that never started says so.
    #[test]
    fn the_register_card_lists_its_facts() {
        let now = Utc::now();
        let names = HashMap::new();
        let c = card(&view(Some(status(0, &[]))), &names, now);
        for part in [
            "<section class=\"card\"><p class=\"sub\"><span class=\"badge info\">тестова</span> \
             ФОП Тест · Кіоск</p><p class=\"sub\">ЄДРПОУ <span class=\"mono\">12345678</span>\
             </p><dl>",
            "<dt>Офлайн-коди</dt><dd>3 вільні</dd>",
            "<dt>Не передано в ДПС</dt><dd>нічого</dd>",
            "<dt>Офлайн-сесія</dt><dd>зараз не в офлайні (ліміт 36 год)</dd>",
            "<dt>Ключ</dt><dd><span class=\"badge bad\">ключ не завантажено</span></dd>",
            "</dl><p><span class=\"badge ok\">Усе гаразд</span></p></section>",
        ] {
            assert!(c.contains(part), "{part}: {c}");
        }
        let mut offline = view(Some(status(2, &[])));
        offline.session_seconds = Some(5 * 3600 + 7 * 60);
        let c = card(&offline, &names, now);
        assert!(
            c.contains("<dt>Офлайн-сесія</dt><dd>5 год 07 хв з 36 год</dd>"),
            "{c}"
        );
        assert!(c.contains("<dd>2 документи (передадуться"), "{c}");
        let c = card(&view(None), &names, now);
        assert!(
            c.contains("тестова") && c.contains("Каса ще не запускалась у цьому шлюзі"),
            "{c}"
        );
    }

    #[test]
    fn month_tone_thresholds() {
        let limit = OFFLINE_MONTH_MAX_SECONDS;
        assert_eq!(month_tone(0), Tone::Neutral);
        assert_eq!(month_tone(limit * 8 / 10 - 1), Tone::Neutral);
        assert_eq!(month_tone(limit * 8 / 10), Tone::Warn);
        assert_eq!(month_tone(limit - 1), Tone::Warn);
        assert_eq!(month_tone(limit), Tone::Bad);
    }

    /// The emergency regime: a month past 168 h with the limit lifted reads as allowed, not as a
    /// fault — yellow, with the reason; enforced, it stays red with no such words.
    #[test]
    fn a_month_past_168h_with_the_limit_lifted_does_not_read_as_an_error() {
        let limit = OFFLINE_MONTH_MAX_SECONDS;
        let enforced = month_badge(limit + 3600, limit, None);
        assert!(enforced.contains("badge bad"), "{enforced}");
        assert!(!enforced.contains("знято"), "{enforced}");
        let lifted = month_badge(limit + 3600, limit, Some("offline.emergency_regime"));
        assert!(lifted.contains("badge warn"), "{lifted}");
        assert!(
            lifted.contains(
                "з 168 год — ліміт знято на період воєнного / надзвичайного стану, каса \
                 працює, поки є офлайн-коди"
            ),
            "{lifted}"
        );
        // Under the limit the tone is what it always was.
        let calm = month_badge(3600, limit, Some("offline.emergency_regime"));
        assert!(calm.contains("badge neutral"), "{calm}");
        let own_key = month_badge(limit, limit, Some("offline.enforce_offline_month_168h"));
        assert!(
            own_key.contains("ліміт вимкнено в налаштуваннях шлюзу"),
            "{own_key}"
        );
        assert!(own_key.contains("badge warn"), "{own_key}");
    }

    /// With the 168 h limit lifted the card does not list the month as needing attention;
    /// enforced, it does; any other reason is listed either way.
    #[test]
    fn a_lifted_month_is_not_listed_as_needing_attention() {
        let codes = vec![
            "NO_OFFLINE_CODES".to_string(),
            "OFFLINE_MONTH_LIMIT_REACHED".to_string(),
        ];
        let listed = |lifted| -> Vec<String> {
            shown_attention(&codes, lifted)
                .into_iter()
                .cloned()
                .collect()
        };
        assert_eq!(listed(None), codes);
        assert_eq!(
            listed(Some("offline.emergency_regime")),
            vec!["NO_OFFLINE_CODES".to_string()]
        );
    }

    const REGIME: &str = crate::services::offline_regime::REGIME_KEY;
    const OWN_SESSION_KEY: &str = "offline.enforce_offline_session_36h";
    const OWN_MONTH_KEY: &str = "offline.enforce_offline_month_168h";
    /// The month's attention sentence.
    const MONTH_SENTENCE: &str = "Вичерпано місячний ліміт роботи офлайн (168 год).";

    /// A register 169 h offline this month, its attention `attention`, its limits `lifted`.
    fn past_month(
        lifted: (Option<&'static str>, Option<&'static str>),
        attention: &[&str],
    ) -> RegisterView {
        let mut s = status(0, attention);
        s.offline_month_seconds_used = OFFLINE_MONTH_MAX_SECONDS + 3600;
        let mut v = view(Some(s));
        v.lifted = lifted;
        v
    }

    /// The overview's «Офлайн» cell is one line: a lifted limit is a mark in the month's badge
    /// («ліміт знято»; «ліміти знято» for both) and a sentence in the cell's `title` saying which
    /// (both / 36 h / 168 h); the badge is yellow past 168 h when that limit is lifted, red when
    /// it is not; the long note is the register page's; nothing lifted, no mark and the badge as
    /// it always was. Order in the badge: the time, the mark, the undelivered documents.
    #[test]
    fn an_overview_row_says_a_lifted_offline_limit_in_one_short_line() {
        let now = Utc::now();
        let names = HashMap::new();
        let title = "Офлайн-сесія: зараз не в офлайні (ліміт 36 год). Не передано в ДПС: нічого.";
        for (lifted, tone, mark, sentence) in [
            ((None, None), "bad", "", ""),
            (
                (Some(REGIME), Some(REGIME)),
                "warn",
                " · ліміти знято",
                " Ліміти офлайну знято.",
            ),
            (
                (Some(OWN_SESSION_KEY), None),
                "bad",
                " · ліміт знято",
                " Ліміт 36 год знято.",
            ),
            (
                (None, Some(OWN_MONTH_KEY)),
                "warn",
                " · ліміт знято",
                " Ліміт 168 год знято.",
            ),
        ] {
            let row = overview_row(&past_month(lifted, &[]), &names, now);
            let cell = format!(
                "<td title=\"{title}{sentence}\"><span class=\"badge {tone}\">169:00 з 168 год\
                 {mark}</span></td>"
            );
            assert!(row.contains(&cell), "{lifted:?}: {cell}: {row}");
            assert!(
                !row.contains("каса працює, поки є офлайн-коди"),
                "the long note is the register page's: {lifted:?}: {row}"
            );
            assert_eq!(row.contains("знято"), !mark.is_empty(), "{lifted:?}: {row}");
        }
        // Under 80 % of the month a lifted limit leaves the badge's tone as it was.
        let mut calm = view(Some(status(0, &[])));
        calm.lifted = (Some(REGIME), Some(REGIME));
        let row = overview_row(&calm, &names, now);
        assert!(
            row.contains(
                "><span class=\"badge neutral\">0:00 з 168 год · ліміти знято</span></td>"
            ),
            "{row}"
        );
        // Undelivered documents come after the mark.
        let mut v = past_month((None, Some(OWN_MONTH_KEY)), &[]);
        v.status.as_mut().unwrap().offline_backlog = 3;
        let row = overview_row(&v, &names, now);
        assert!(
            row.contains(
                "><span class=\"badge warn\">169:00 з 168 год · ліміт знято · не передано 3</span>\
                 </td>"
            ),
            "{row}"
        );
    }

    /// The overview's row with the 168 h limit lifted: the month alone needing attention reads
    /// «Усе гаразд»; another reason beside it is still counted and said, the month is not.
    /// Enforced — or with only the 36 h limit lifted — the month is counted and said.
    #[test]
    fn an_overview_row_with_the_month_limit_lifted_does_not_list_the_month() {
        let now = Utc::now();
        let names = HashMap::new();
        let month = MONTH_SENTENCE.strip_suffix('.').unwrap();
        let month_only = ["OFFLINE_MONTH_LIMIT_REACHED"];
        let row = overview_row(&past_month((None, Some(REGIME)), &month_only), &names, now);
        assert!(
            row.ends_with("<td><span class=\"badge ok\">Усе гаразд</span></td></tr>"),
            "{row}"
        );
        assert!(!row.contains(month), "{row}");
        for lifted in [(None, None), (Some(OWN_SESSION_KEY), None)] {
            let row = overview_row(&past_month(lifted, &month_only), &names, now);
            assert!(
                row.ends_with(&format!(
                    "<td><a class=\"badge bad\" href=\"/kasa/4000000001\" title=\"{MONTH_SENTENCE}\" \
                     aria-label=\"потребує уваги: 1\">1</a></td></tr>"
                )),
                "{lifted:?}: {row}"
            );
        }
        let row = overview_row(
            &past_month(
                (None, Some(REGIME)),
                &["NO_OFFLINE_CODES", "OFFLINE_MONTH_LIMIT_REACHED"],
            ),
            &names,
            now,
        );
        assert!(
            row.ends_with(&format!(
                "<td><a class=\"badge bad\" href=\"/kasa/4000000001\" title=\"{}\" \
                 aria-label=\"потребує уваги: 1\">1</a></td></tr>",
                joined(&["NO_OFFLINE_CODES"])
            )),
            "{row}"
        );
        assert!(!row.contains(month), "{row}");
        assert!(!row.contains("Усе гаразд"), "{row}");
    }

    /// The count of an overview row's attention badge counts what the row says: with the 168 h
    /// limit lifted the month is neither counted nor in the `title`; enforced, it is counted
    /// and said like any other.
    #[test]
    fn the_rest_count_of_an_overview_row_leaves_out_a_lifted_month() {
        let now = Utc::now();
        let names = HashMap::new();
        let month = MONTH_SENTENCE.strip_suffix('.').unwrap();
        let codes = [
            "OFFLINE_MONTH_LIMIT_REACHED",
            "NODE_STOP_MODE",
            "NO_SIGNING_KEY",
            "NO_OFFLINE_CODES",
        ];
        let badge_of = |said: &[&str], n: usize| {
            format!(
                "<td><a class=\"badge bad\" href=\"/kasa/4000000001\" title=\"{}\" \
                 aria-label=\"потребує уваги: {n}\">{n}</a></td></tr>",
                joined(said)
            )
        };
        let row = overview_row(&past_month((None, Some(REGIME)), &codes), &names, now);
        assert!(row.ends_with(&badge_of(&codes[1..], 3)), "{row}");
        assert!(!row.contains(month), "{row}");
        // Two others beside the lifted month: two.
        let row = overview_row(&past_month((None, Some(REGIME)), &codes[..3]), &names, now);
        assert!(row.ends_with(&badge_of(&codes[1..3], 2)), "{row}");
        assert!(!row.contains(month), "{row}");
        // Enforced: the month is counted and said first.
        let row = overview_row(&past_month((None, None), &codes), &names, now);
        assert!(row.ends_with(&badge_of(&codes, 4)), "{row}");
    }

    /// The register's own page says a lifted limit in full: beside the session (only when the
    /// 36 h limit is lifted) and in the month's badge (only when the 168 h one is); with the
    /// month lifted it is not listed as needing attention, any other reason is.
    #[test]
    fn the_register_card_says_a_lifted_offline_limit_in_full() {
        let now = Utc::now();
        let names = HashMap::new();
        let regime = "ліміт знято на період воєнного / надзвичайного стану, каса працює, поки є \
                      офлайн-коди";
        let own = "ліміт вимкнено в налаштуваннях шлюзу, каса працює, поки є офлайн-коди";
        // The regime: both notes, the month yellow, the month alone → «Усе гаразд».
        let mut v = past_month(
            (Some(REGIME), Some(REGIME)),
            &["OFFLINE_MONTH_LIMIT_REACHED"],
        );
        v.session_seconds = Some(40 * 3600);
        let c = card(&v, &names, now);
        for part in [
            format!("<dt>Офлайн-сесія</dt><dd>40 год 00 хв з 36 год — {regime}</dd>"),
            format!(
                "<dt>Офлайн за місяць</dt><dd><span class=\"badge warn\">169 год 00 хв з 168 год \
                 — {regime}</span></dd>"
            ),
            "</dl><p><span class=\"badge ok\">Усе гаразд</span></p></section>".to_string(),
        ] {
            assert!(c.contains(&part), "{part}: {c}");
        }
        // The 168 h limit alone, by its own key: nothing beside the session; another reason is
        // still listed, the month is not.
        let c = card(
            &past_month(
                (None, Some(OWN_MONTH_KEY)),
                &["NO_OFFLINE_CODES", "OFFLINE_MONTH_LIMIT_REACHED"],
            ),
            &names,
            now,
        );
        for part in [
            "<dt>Офлайн-сесія</dt><dd>зараз не в офлайні (ліміт 36 год)</dd>".to_string(),
            format!(
                "<dt>Офлайн за місяць</dt><dd><span class=\"badge warn\">169 год 00 хв з 168 год \
                 — {own}</span></dd>"
            ),
            "<p><span class=\"badge bad\">Потребує уваги</span></p><ul class=\"attn\">\
             <li>Закінчилися офлайн-коди"
                .to_string(),
        ] {
            assert!(c.contains(&part), "{part}: {c}");
        }
        assert!(!c.contains(MONTH_SENTENCE), "{c}");
        // The 36 h limit alone, by its own key: said beside the session; the month is red, with
        // no note, and listed.
        let c = card(
            &past_month(
                (Some(OWN_SESSION_KEY), None),
                &["OFFLINE_MONTH_LIMIT_REACHED"],
            ),
            &names,
            now,
        );
        for part in [
            format!("<dt>Офлайн-сесія</dt><dd>зараз не в офлайні (ліміт 36 год) — {own}</dd>"),
            "<dt>Офлайн за місяць</dt><dd><span class=\"badge bad\">169 год 00 хв з 168 год\
             </span></dd>"
                .to_string(),
            format!("<li>{MONTH_SENTENCE}</li>"),
        ] {
            assert!(c.contains(&part), "{part}: {c}");
        }
    }
}
