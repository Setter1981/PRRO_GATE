//! "Обслуговування" — a register's state for the operator, and the operator actions that
//! change the ledger: зняти стоп, перевірити блокування, перевірити в ДПС ще раз (документ, якого
//! ДПС не підтвердила), перевірити утриманий документ,
//! рішення щодо утриманого документа, продовжити передачу (після рішення «прийнято» щодо
//! документа, на якому зупинилась передача офлайн-документів), передати ще раз (офлайн-документ,
//! на якому зупинилась передача, або онлайн-чек, відповідь на який загубилась, — якого податкова
//! не має), офлайн / онлайн, запросити
//! офлайн-коди, прийняти касу
//! з ДПС, прийняти касу заново (`adopt-register --resume-after-other-program`); and the
//! READ-ONLY «Перевірити перед зняттям з обліку» (`check-before-deregistration`, in every mode),
//! «Перевірити реєстрацію каси» (`check-registration`, in every mode but the final one) and
//! «Зняти касу з обліку назавжди» (`deregister`, only while the tax service says that the register
//! is not registered).
//!
//! Every action is run by the SERVICE, through the same [`ActionRunner`] the command line's
//! control channel uses ([`crate::operator_actions`]) — the same checks, refusals and audit
//! rows (their actor: [`super::AUDIT_ACTOR`]), under the register's write lease. A button
//! never acts at once: its POST shows what will happen in plain words (nothing is changed),
//! and only the second POST, with `confirm=1`, runs the action. Both POSTs pass the page's
//! guards (session, CSRF token, Origin / Referer, Host).
//!
//! [`ActionRunner`]: crate::operator_actions::ActionRunner

use std::collections::HashMap;

use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use sqlx::SqlitePool;

use super::glossary::{self, Tone};
use super::html::{self, esc, kyiv_str, money, RegisterTab};
use super::pages::{badge, internal_error, session, signed_in_page, to_login};
use super::security::Session;
use super::AdminUiState;
use crate::admin::{AdminError, AdoptRegisterOutcome, CheckHeldOutcome, RecheckTipOutcome};
use crate::db::models::enums::{DocType, NodeMode};
use crate::db::models::ids::ShiftId;
use crate::db::repositories::delivery_reservation::{
    waits_for_the_tax_service_sql, OperatorResolution,
};
use crate::db::repositories::fiscal_documents::{
    self, AnswerBehindDocument, ProbeEscalatedDocument, ProbeEscalation, UndecidedDocument,
};
use crate::db::repositories::{fiscal_number_config, shifts};
use crate::db::types::DbShiftId;
use crate::operator_actions::{self, ActionOutcome, ActionRequest, Entry};
use crate::services::deregistered;
use crate::services::offline_sync::offline_hold;
use crate::services::reconciliation::delivery_resume::{
    DeliveryResumeOutcome, ResumeRefused, WayOut,
};
use crate::services::reconciliation::delivery_retry;
use crate::services::reconciliation::document_recheck::{
    self, NotYet, RecheckRefused, RecheckVerdict,
};
use crate::services::reconciliation::operator_completion::{
    offline_ruling_refused, DeliverRestRefused, OperatorCompletionError,
};
use crate::services::reconciliation::tax_answer::Reading;

/// The button «Перевірити в ДПС ще раз» and its confirmation's title (bd `PRRO_GATE-r2vs`).
const RECHECK_ACTION: &str = "Перевірити в ДПС ще раз";

/// The register's cashier key is not loaded: no action can ask the tax service for it.
const NO_KEY_TEXT: &str =
    "Ключ касира для цієї каси не завантажено — служба не може звернутися до \
     ДПС від її імені.";

/// The button «Продовжити передачу» and its confirmation's title.
const RESUME_ACTION: &str = "Продовжити передачу";
/// What «Продовжити передачу» does — under the button and on its confirmation.
const RESUME_EXPLAINED: &str = "Щодо документа, на якому зупинилась передача, рішення є. Зміни \
     повернуться до стану перед зупинкою, і каса продовжить передавати офлайн-документи.";

/// The button «Передати ще раз» and its confirmation's title (bd `PRRO_GATE-frt` part 3).
const RETRY_ACTION: &str = "Передати ще раз";
/// What «Передати ще раз» does — under the button and on its confirmation: for an offline document
/// the delivery stopped at…
const RETRY_EXPLAINED: &str = "Податкова не має цього документа. Каса надішле той самий документ \
     ще раз; якщо податкова прийме — передача продовжиться.";
/// …and for an online one held after a lost answer (no delivery to go on).
const RETRY_ONLINE_EXPLAINED: &str = "Податкова не має цього документа. Каса надішле той самий \
     документ ще раз; якщо податкова прийме — каса знову прийматиме чеки.";
/// …and for the refused END of the offline session: a new document.
const RETRY_END_EXPLAINED: &str = "Офлайн-сесію не завершено. Каса надішле нове \
     завершення сесії; якщо податкова прийме — каса повернеться онлайн.";

fn retry_explained(online: bool) -> &'static str {
    if online {
        RETRY_ONLINE_EXPLAINED
    } else {
        RETRY_EXPLAINED
    }
}

type FormMap = Form<HashMap<String, String>>;

/// A document held for the operator's decision (a reservation `OUTCOME_OBSERVED` +
/// `PENDING_APPLY`).
#[derive(Debug, Clone)]
pub(super) struct Pending {
    pub reservation_hex: String,
    pub routing_class: Option<String>,
    /// The tax service is waited for, not a person (`waits_for_the_tax_service_sql!`): the answer was
    /// lost, or was "this register is not registered".
    pub waits_for_the_tax_service: bool,
    pub lnd: i64,
    pub doc_type: String,
    pub doc_state: String,
    pub total_sum_kop: Option<i64>,
    pub business_ts: String,
    pub offline_origin: bool,
    /// The undelivered offline documents of its session behind it — what a "not accepted" ruling
    /// cancels or keeps (`delivery_reservation`'s successor classification).
    pub undelivered_behind: i64,
    pub shift_id: Option<ShiftId>,
    /// The register's detached shifts (`shifts::detached_for_fn`).
    pub detached_shifts: Vec<ShiftId>,
}

type PendingRow = (
    Vec<u8>,
    Option<String>,
    i64,
    String,
    String,
    Option<i64>,
    String,
    bool,
    i64,
    bool,
    Option<DbShiftId>,
);

pub(super) async fn pending(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<Vec<Pending>> {
    let rows: Vec<PendingRow> = sqlx::query_as(concat!(
        "SELECT dr.reservation_id, dr.routing_class, fd.lnd, fd.doc_type, fd.state, \
                fd.total_sum_kop, fd.business_ts, fd.offline_fiscal_no IS NOT NULL, \
                (SELECT COUNT(*) FROM fiscal_documents later \
                  WHERE later.fiscal_number = fd.fiscal_number \
                    AND later.offline_session_id = fd.offline_session_id \
                    AND later.lnd > fd.lnd AND later.state = 'OFFLINE_LOCAL_ACK'), \
                COALESCE(",
        waits_for_the_tax_service_sql!(),
        ", 0), fd.shift_id \
         FROM delivery_reservation dr \
         JOIN fiscal_documents fd \
           ON fd.document_id = dr.document_id AND fd.fiscal_number = dr.fiscal_number \
         WHERE dr.fiscal_number = ? AND dr.state = 'OUTCOME_OBSERVED' \
           AND dr.apply_state = 'PENDING_APPLY' \
         ORDER BY fd.lnd ASC"
    ))
    .bind(fiscal_number)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let detached_shifts: Vec<ShiftId> = shifts::detached_for_fn(pool, fiscal_number)
        .await?
        .into_iter()
        .map(|shift| shift.shift_id)
        .collect();
    Ok(rows
        .into_iter()
        .map(|r| Pending {
            reservation_hex: r.0.iter().map(|b| format!("{b:02x}")).collect(),
            routing_class: r.1,
            lnd: r.2,
            doc_type: r.3,
            doc_state: r.4,
            total_sum_kop: r.5,
            business_ts: r.6,
            offline_origin: r.7,
            undelivered_behind: r.8,
            waits_for_the_tax_service: r.9,
            shift_id: r.10.map(|id| id.0),
            detached_shifts: detached_shifts.clone(),
        })
        .collect())
}

/// Why "cancel the rest" is not offered beside a detached shift, where "deliver the rest" is.
const CANCEL_REST_REFUSED: &str = "Скасувати решту не можна: на касі є зміна, закрита офлайн і ще \
     не доставлена, після якої відкрито наступну.";
/// Neither "not accepted" ruling is possible: what is left.
const ONLY_SENT_AGAIN: &str = "Усуньте причину відмови і натисніть «Передати ще раз»; якщо не \
     допомогло — зверніться до підтримки.";

/// The "not accepted" rulings offered for a held document: `(resolution, button)` — two where the
/// offline documents behind it can go either way, else the one the ledger allows
/// (`operator_completion::offline_ruling_refused`, the ruling's own refusal), or none — and, where
/// there is a rest and not both are offered, why.
fn not_accepted_choices(p: &Pending) -> (Vec<(&'static str, &'static str)>, Option<String>) {
    const PLAIN: &str = "Не прийнято ДПС…";
    if !p.offline_origin {
        return (vec![("not-accepted", PLAIN)], None);
    }
    let refused = |resolution: &OperatorResolution| {
        let doc_type = DocType::from_sql_str(&p.doc_type)?;
        offline_ruling_refused(
            resolution,
            doc_type,
            p.offline_origin,
            p.shift_id,
            &p.detached_shifts,
        )
    };
    let deliver_refused = match refused(&OperatorResolution::NotAcceptedOfflineDeliverRest) {
        Some(OperatorCompletionError::DeliverRest(refusal)) => Some(refusal),
        _ => None,
    };
    let cancel_refused = refused(&OperatorResolution::NotAcceptedOffline).is_some();
    // With nothing behind the document the two rulings are one and the same.
    let alone = p.undelivered_behind == 0;
    let named = |button| if alone { PLAIN } else { button };
    let deliver = (
        "not-accepted-offline-deliver-rest",
        named("Не прийнято ДПС — решту передати…"),
    );
    let cancel = (
        "not-accepted-offline",
        named("Не прийнято ДПС — решту скасувати…"),
    );
    match (deliver_refused, cancel_refused) {
        (_, false) if alone => (vec![cancel], None),
        (None, false) => (vec![deliver, cancel], None),
        (Some(refusal), false) => (
            vec![cancel],
            Some(deliver_rest_refusal_text(refusal).to_string()),
        ),
        (None, true) => (
            vec![deliver],
            (!alone).then(|| CANCEL_REST_REFUSED.to_string()),
        ),
        (Some(refusal), true) => (
            Vec::new(),
            Some(format!(
                "{} {ONLY_SENT_AGAIN}",
                deliver_rest_refusal_text(refusal)
            )),
        ),
    }
}

/// Why the documents behind a held one cannot be delivered without it, in one sentence.
fn deliver_rest_refusal_text(refusal: DeliverRestRefused) -> &'static str {
    match refusal {
        DeliverRestRefused::SessionBegin => {
            "Передати решту не можна: це початок офлайн-сесії, без нього податкова не прийме жодного \
             документа цієї сесії."
        }
        DeliverRestRefused::OfflineShiftOpen => {
            "Передати решту не можна: це відкриття зміни, без нього податкова не прийме жодного \
             документа цієї зміни."
        }
        DeliverRestRefused::NotAnOfflineDocument => {
            "Передавати нічого: документ видано онлайн, за ним немає офлайн-документів, що чекають \
             передачі."
        }
        DeliverRestRefused::DetachedShiftClose => {
            "Записати цей документ як не прийнятий не можна: він закриває зміну, після якої вже \
             відкрито наступну."
        }
    }
}

/// The offline documents wait because they could not be signed again (the drain's
/// `OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED`): the refusal's name and time — while it is the last word
/// about them: some are still undelivered, and no re-chain or finished delivery came after it.
async fn rechain_refused(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<(String, String)>> {
    // ordering-justified: `audit_log.audit_id` is `INTEGER PRIMARY KEY AUTOINCREMENT` — unique
    // and monotonic, a total order on its own.
    let newest: Option<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT event_type, event_payload_json, created_at FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ?1 \
           AND event_type IN ('OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED', 'OFFLINE_TAIL_RECHAINED', \
                              'OFFLINE_DRAIN_COMPLETED') \
           AND EXISTS (SELECT 1 FROM fiscal_documents \
                        WHERE fiscal_number = ?1 AND state = 'OFFLINE_LOCAL_ACK') \
         ORDER BY audit_id DESC LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    Ok(newest
        .filter(|(event, _, _)| event == "OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED")
        .map(|(_, payload, at)| {
            let code = payload
                .as_deref()
                .and_then(|p| serde_json::from_str::<serde_json::Value>(p).ok())
                .and_then(|v| v["code"].as_str().map(str::to_string))
                .unwrap_or_else(|| "причина не записана".to_string());
            (code, at)
        }))
}

/// The documents waiting for the tax service's late answer that a person is shown, a line each, and
/// under them what the gateway does about it; empty when there is none. In every mode, no button:
/// the register sells and asks again by itself.
fn answer_behind_lines(waiting: &[AnswerBehindDocument]) -> String {
    let mut out = String::new();
    for d in waiting.iter().filter(|d| d.is_shown()) {
        // "While the register is online": an offline register's Z does not wait (`z_builder::z_gate`).
        let z_waits = if d.blocks_z_report() {
            " Поки каса онлайн, Z-звіт вона не прийме, доки документ не підтверджено."
        } else {
            ""
        };
        out.push_str(&format!(
            "<p>ДПС відповідає із запізненням: документ № {} ({}) чекає підтвердження з {}. \
             Продавати можна.{z_waits}</p>",
            esc(&d.server_fiscal_no),
            esc(&doc_word(d.doc_type.as_str())),
            esc(&kyiv_str(&d.first_behind_at))
        ));
    }
    if !out.is_empty() {
        out.push_str(
            // "While the register is online": an offline register does not ask, so the sentence
            // must be true in every mode the line is shown in.
            "<p class=\"small\">Поки каса онлайн, шлюз питає ДПС щохвилини й підтвердить документ \
             сам. Якщо це триває довше години — зверніться до підтримки.</p>",
        );
    }
    out
}

/// The documents the `SENT` probe sent to manual reconciliation, a line each — in every mode — and
/// under it «Перевірити в ДПС ще раз», or, where the action would refuse, why it cannot be asked now
/// (the action's own check, `document_recheck::check`). `key_loaded` — `None`: the page offers no
/// actions; else whether the service has the register's key.
async fn not_confirmed_lines(
    pool: &SqlitePool,
    fiscal_number: &str,
    base: &str,
    csrf: &str,
    key_loaded: Option<bool>,
) -> sqlx::Result<String> {
    // The receipts the Z report waits for that the recheck does not settle: which, and who does.
    let mut out: String = fiscal_documents::undecided_documents(pool, fiscal_number)
        .await?
        .iter()
        .filter(|d| d.blocks_z_report() && !d.probe_escalated)
        .map(awaits_administrator_line)
        .collect();
    let mut conn = pool.acquire().await?;
    for d in fiscal_documents::probe_escalated_documents(&mut *conn, fiscal_number).await? {
        out.push_str(&not_confirmed_line(&d));
        let has_key = key_loaded.unwrap_or(true);
        match document_recheck::check(&mut conn, fiscal_number, d.document_id, has_key).await? {
            Err(refusal) => out.push_str(&format!(
                "<p class=\"small\">{}</p>",
                esc(recheck_refusal_text(&refusal))
            )),
            Ok(_) if key_loaded.is_some() => {
                let id: String = d
                    .document_id
                    .as_bytes()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                out.push_str(&format!(
                    "<form method=\"post\" action=\"{base}/recheck-document\" class=\"row-form\">\
                     {csrf}{}<div><button class=\"secondary\" type=\"submit\">{RECHECK_ACTION}\
                     </button></div></form>",
                    hidden("document_id", &id)
                ));
            }
            Ok(_) => {}
        }
    }
    Ok(out)
}

/// A receipt the shift's Z report waits for that no action of this page settles.
fn awaits_administrator_line(d: &UndecidedDocument) -> String {
    format!(
        "<p>Документ № {} ({}) очікує рішення. Z-звіт каса не прийме, доки його немає. \
         Зверніться до адміністратора.</p>",
        esc(&d
            .server_fiscal_no
            .clone()
            .unwrap_or_else(|| d.lnd.to_string())),
        esc(&doc_word(d.doc_type.as_str())),
    )
}

/// One such document: its number, when the tax service did not confirm it, what it answered, and
/// whether the shift's Z waits for it.
fn not_confirmed_line(d: &ProbeEscalatedDocument) -> String {
    let reason = match &d.escalated_by {
        ProbeEscalation::Mismatch { named: None } => {
            "ДПС відповіла, що документів каси немає".to_string()
        }
        ProbeEscalation::Mismatch { named: Some(id) } => {
            format!("ДПС назвала останнім інший документ (№ {id})")
        }
        ProbeEscalation::NotFound => "ДПС не знайшла документ".to_string(),
    };
    let z_waits = if d.blocks_z_report() {
        " Z-звіт каса не прийме, доки документ не підтверджено."
    } else {
        ""
    };
    format!(
        "<p>Документ № {} ({}) шлюз не зміг підтвердити в ДПС ({}): {}.{z_waits}</p>",
        esc(&d
            .server_fiscal_no
            .clone()
            .unwrap_or_else(|| d.lnd.to_string())),
        esc(&doc_word(d.doc_type.as_str())),
        esc(&kyiv_str(&d.escalated_at)),
        esc(&reason)
    )
}

/// Why a document cannot be rechecked now, in plain words.
fn recheck_refusal_text(refusal: &RecheckRefused) -> &'static str {
    match refusal {
        RecheckRefused::NotAProbeEscalation => {
            "Документ не чекає на таку перевірку — оновіть сторінку."
        }
        RecheckRefused::NoOperatorKey => NO_KEY_TEXT,
        RecheckRefused::RequestNotReopenable { .. } => {
            "Запит цього документа закрито з іншої причини, тож перевірити його ще раз не можна. \
             Зверніться до підтримки."
        }
        RecheckRefused::RegisterDeregistered => {
            "Касу знято з обліку в ДПС: про її документи більше не можна запитати. Працюйте на \
             новій касі."
        }
        RecheckRefused::RegisterStopped { .. } => {
            "Касу зупинено. Спершу поверніть касу до роботи, потім перевірте документ ще раз."
        }
        RecheckRefused::ShiftInManualReconciliation => {
            "Зміна каси чекає ручної звірки. Спершу завершіть звірку зміни, потім перевірте документ \
             ще раз."
        }
        RecheckRefused::RegisterNotOnline { .. } => {
            "Каса не онлайн: шлюз не може запитати ДПС про цей документ. Повторіть, коли каса \
             повернеться онлайн."
        }
    }
}

async fn mode(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(fiscal_number)
        .fetch_optional(pool)
        .await
}

/// The newest critical journal entry of the register: (event, time).
pub(super) async fn last_critical(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<(String, String)>> {
    // ordering-justified: `audit_log.audit_id` is `INTEGER PRIMARY KEY AUTOINCREMENT` — unique
    // and monotonic, a total order on its own.
    sqlx::query_as(
        "SELECT event_type, created_at FROM audit_log \
         WHERE entity_id = ? AND severity = 'CRITICAL' ORDER BY audit_id DESC LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await
}

fn mode_word(mode: &str) -> String {
    glossary::node_mode(mode)
        .map(|(w, _)| w.to_string())
        .unwrap_or_else(|| mode.to_string())
}

fn mode_badge(mode: &str) -> String {
    match glossary::node_mode(mode) {
        Some((w, tone)) => badge(w, tone),
        None => badge(mode, Tone::Neutral),
    }
}

fn doc_word(doc_type: &str) -> String {
    glossary::doc_type(doc_type)
        .map(str::to_string)
        .unwrap_or_else(|| doc_type.to_string())
}

/// What happened to a held document, in plain words.
/// `waits` — [`Pending::waits_for_the_tax_service`].
fn hold_word(routing_class: Option<&str>, waits: bool) -> &'static str {
    match routing_class {
        Some("FnConfigError") if waits => {
            "ДПС відповіла, що каса не зареєстрована, — про сам документ це нічого не каже; коли ДПС \
             підтвердить реєстрацію, служба передасть його сама"
        }
        Some("TransientRetry") => "відповідь ДПС загубилася — невідомо, чи ДПС прийняла документ",
        Some("TerminalReject") => "ДПС відмовила в прийнятті",
        Some("MacRecovery") => "ДПС повідомила про розрив ланцюжка підписів",
        Some("FnConfigError") => "ДПС повідомила про помилку реєстрації каси",
        Some("OperatorEscalation") => "ДПС повернула відповідь, яку вирішує людина",
        _ => "результат відправки потребує рішення людини",
    }
}

fn describe(p: &Pending) -> String {
    format!(
        "№ {} — {}{}, {}",
        p.lnd,
        doc_word(&p.doc_type),
        p.total_sum_kop
            .map(|k| format!(", {}", money(k)))
            .unwrap_or_default(),
        kyiv_str(&p.business_ts)
    )
}

/// The section of the register page: state in one line and the way to the actions.
pub(super) async fn summary(st: &AdminUiState, fiscal_number: &str) -> Result<String, Response> {
    let pool = &st.inner.main;
    let mode = mode(pool, fiscal_number)
        .await
        .map_err(|e| internal_error("node_state", &e))?;
    let held = pending(pool, fiscal_number)
        .await
        .map_err(|e| internal_error("delivery_reservation", &e))?;
    let mut out = String::from("<h2>Обслуговування</h2><div class=\"card\"><p>Режим: ");
    out.push_str(
        &mode
            .as_deref()
            .map(mode_badge)
            .unwrap_or_else(|| badge("невідомо", Tone::Neutral)),
    );
    // On a register the tax service no longer holds nothing waits for a decision.
    let (what, how_many) = if mode.as_deref() == Some(NodeMode::Deregistered.as_str()) {
        let left = deregistered::undelivered(pool, fiscal_number)
            .await
            .map_err(|e| internal_error("undelivered", &e))?;
        ("не передано документів", left.len())
    } else {
        ("утримано документів", held.len())
    };
    if how_many > 0 {
        out.push_str(&format!(
            " · {}",
            badge(&format!("{what}: {how_many}"), Tone::Bad)
        ));
    }
    out.push_str(&format!(
        "</p><p><a href=\"/kasa/{}/obsluhovuvannia\">Обслуговування каси →</a></p></div>",
        esc(fiscal_number)
    ));
    Ok(out)
}

fn csrf_field(sess: &Session) -> String {
    format!(
        "<input type=\"hidden\" name=\"csrf\" value=\"{}\">",
        esc(&sess.csrf)
    )
}

fn hidden(name: &str, value: &str) -> String {
    format!(
        "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
        esc(name),
        esc(value)
    )
}

fn not_found_page(sess: &Session, fiscal_number: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Html(html::page(
            "Касу не знайдено",
            Some(&sess.csrf),
            None,
            &format!(
                "<div class=\"card\"><h1>Касу не знайдено</h1><p>Каси {} у шлюзі немає.</p>\
                 <p><a href=\"/\">До списку кас</a></p></div>",
                esc(fiscal_number)
            ),
        )),
    )
        .into_response()
}

/// `GET /kasa/:fn/obsluhovuvannia`.
pub(super) async fn page(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    render(&st, &sess, &fiscal_number, None).await
}

/// One finished action, to show above the page.
struct Shown {
    tone: Tone,
    message: String,
    /// What the command line prints for it (none for an infrastructure failure: that goes
    /// to the service log).
    cli: Vec<String>,
}

async fn render(
    st: &AdminUiState,
    sess: &Session,
    fiscal_number: &str,
    shown: Option<(StatusCode, Shown)>,
) -> Response {
    let pool = &st.inner.main;
    match fiscal_number_config::get(pool, fiscal_number).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found_page(sess, fiscal_number),
        Err(e) => return internal_error("fiscal_number_config", &e),
    }
    let mode = match mode(pool, fiscal_number).await {
        Ok(m) => m,
        Err(e) => return internal_error("node_state", &e),
    };
    let held = match pending(pool, fiscal_number).await {
        Ok(h) => h,
        Err(e) => return internal_error("delivery_reservation", &e),
    };
    let critical = match last_critical(pool, fiscal_number).await {
        Ok(c) => c,
        Err(e) => return internal_error("audit_log", &e),
    };
    // A register the start's tip guard blocked on a mismatch (`None` otherwise).
    let readopt =
        match crate::services::reconciliation::adopt::readoption(pool, fiscal_number).await {
            Ok(r) => r,
            Err(e) => return internal_error("adopt-register", &e),
        };
    let f = esc(fiscal_number);
    let csrf = csrf_field(sess);
    let base = format!("/kasa/{f}/obsluhovuvannia");
    let mut body = format!(
        "{}<h1>Обслуговування каси</h1>",
        html::register_head(fiscal_number, RegisterTab::Maintenance)
    );

    let mut status = StatusCode::OK;
    if let Some((code, s)) = &shown {
        status = *code;
        // The first line is the banner; further lines (the check before deregistration) a
        // list under it.
        let mut message = s.message.split('\n');
        body.push_str(&format!(
            "<p class=\"banner {}\" role=\"alert\">{}</p>",
            s.tone.class(),
            esc(message.next().unwrap_or_default())
        ));
        let rest: Vec<&str> = message.collect();
        if !rest.is_empty() {
            body.push_str("<div class=\"card\"><ul>");
            for line in rest {
                body.push_str(&format!("<li>{}</li>", esc(line)));
            }
            body.push_str("</ul></div>");
        }
        if !s.cli.is_empty() {
            body.push_str(&format!(
                "<div class=\"card\"><p class=\"small\">Те саме друкує команда prro admin:</p>\
                 <pre class=\"mono small\">{}</pre></div>",
                esc(&s.cli.join("\n"))
            ));
        }
    }

    let actions_on = st.inner.actions.is_some();
    if !actions_on {
        body.push_str(
            "<p class=\"banner warn\" role=\"alert\">Дії недоступні: адмінку запущено без \
             служби. Скористайтеся командами prro admin ….</p>",
        );
    }

    // State.
    let mode_s = mode.clone().unwrap_or_default();
    body.push_str("<h2>Стан</h2><div class=\"card\"><p>Режим: ");
    body.push_str(
        &mode
            .as_deref()
            .map(mode_badge)
            .unwrap_or_else(|| badge("невідомо — каса ще не працювала", Tone::Neutral)),
    );
    body.push_str("</p>");
    // A register the tax service no longer holds: what is left undelivered, and nothing to press.
    if mode_s == NodeMode::Deregistered.as_str() {
        match deregistered::undelivered(pool, fiscal_number).await {
            Ok(left) => body.push_str(&deregistered_lines(&left)),
            Err(e) => return internal_error("undelivered", &e),
        }
        body.push_str("</div>");
        return finish(st, sess, fiscal_number, status, &body).await;
    }
    // `Some` — the tax service says the register is not registered; how long until a person may
    // confirm that it is finished.
    let may_deregister_in =
        match crate::services::registration_check::person_may_confirm_in_secs(pool, fiscal_number)
            .await
        {
            Ok(secs) => secs,
            Err(e) => return internal_error("person_may_confirm_in_secs", &e),
        };
    let suspected = may_deregister_in.is_some();
    if suspected {
        body.push_str(&format!("<p>{}</p>", esc(REGISTRATION_SUSPECTED)));
    }
    if matches!(mode_s.as_str(), "STOP_MODE" | "BLOCKED") {
        if let Some(r) = &readopt {
            body.push_str(&format!(
                "<p>{}</p>",
                esc(&glossary::tip_block_sentence(
                    r.history.tax_service_last.as_deref(),
                    r.history.our_last_delivered.as_deref()
                ))
            ));
        }
        match &critical {
            Some((event, at)) => body.push_str(&format!(
                "<p>Остання важлива подія: {} <span class=\"small mono\">{}</span>, {}</p>",
                esc(glossary::audit_event(event).unwrap_or(event)),
                esc(event),
                esc(&kyiv_str(at))
            )),
            None => body.push_str("<p>Причину в журналі не знайдено.</p>"),
        }
        body.push_str(&format!(
            "<p class=\"small\">Подробиці — у <a href=\"/kasa/{f}\">журналі каси</a>.</p>"
        ));
    }
    match rechain_refused(pool, fiscal_number).await {
        Ok(Some((code, at))) => body.push_str(&format!(
            "<p>Офлайн-документи не передаються: їх треба підписати знову, а це зараз неможливо \
             ({}): {}</p>",
            esc(&kyiv_str(&at)),
            esc(&glossary::rechain_refusal(&code))
        )),
        Ok(None) => {}
        Err(e) => return internal_error("audit_log", &e),
    }
    match fiscal_documents::waiting_answer_behind(pool, fiscal_number).await {
        Ok(waiting) => body.push_str(&answer_behind_lines(&waiting)),
        Err(e) => return internal_error("waiting_answer_behind", &e),
    }
    let end_refused =
        match crate::services::register_health::offline_session_end_refused(pool, fiscal_number)
            .await
        {
            Ok(refused) => refused,
            Err(e) => return internal_error("offline_session_end_refused", &e),
        };
    // Whether the next END can be made now: the press's own answer.
    let end_can_be_made = {
        let mut conn = match pool.acquire().await {
            Ok(c) => c,
            Err(e) => return internal_error("end_to_make_again", &e),
        };
        match delivery_retry::end_to_make_again(&mut conn, fiscal_number).await {
            Ok(answer) => matches!(answer, Some(Ok(_))),
            Err(e) => return internal_error("end_to_make_again", &e),
        }
    };
    if let Some(refused) = &end_refused {
        let never_signed = refused.end.never_signed();
        let why = if never_signed {
            "Ключ касира не підписав завершення офлайн-сесії".to_string()
        } else {
            format!(
                "ДПС відмовила завершити офлайн-сесію{}",
                refused
                    .code
                    .map(|c| format!(" (код {c})"))
                    .unwrap_or_default()
            )
        };
        body.push_str(&format!(
            "<p>{why}: усі офлайн-документи передано, але каса не \
             повернеться онлайн, доки ДПС не прийме завершення. {}</p>",
            if end_can_be_made {
                let (cause, by_itself) = if never_signed {
                    (
                        "Перевірте ключ касира",
                        "служба зробить це й сама, щойно ключ запрацює",
                    )
                } else {
                    (
                        "Усуньте причину (наприклад, зареєструйте ключ касира)",
                        "служба пробує й сама, не частіше ніж раз на годину",
                    )
                };
                format!("{cause} і натисніть «{RETRY_ACTION}»; {by_itself}.")
            } else {
                "Нове завершення буде надіслано, коли касу не зупинено і її зміна не на ручній \
                 звірці."
                    .to_string()
            }
        ));
    }
    match crate::services::register_health::offline_session_finalize_refused(pool, fiscal_number)
        .await
    {
        Ok(true) => body.push_str(&format!(
            "<p>{}</p>",
            esc(glossary::attention("OFFLINE_SESSION_FINALIZE_REFUSED").unwrap_or_default())
        )),
        Ok(false) => {}
        Err(e) => return internal_error("offline_session_finalize_refused", &e),
    }
    let key_loaded = (st.inner.actions.as_ref()).map(|runner| runner.key_loaded(fiscal_number));
    match not_confirmed_lines(pool, fiscal_number, &base, &csrf, key_loaded).await {
        Ok(lines) => body.push_str(&lines),
        Err(e) => return internal_error("probe_escalated_documents", &e),
    }
    body.push_str("</div>");

    // Held documents.
    body.push_str("<h2>Утримані документи</h2>");
    if held.is_empty() {
        body.push_str("<p class=\"empty\">Документів, що чекають рішення, немає.</p>");
    } else {
        body.push_str(
            "<p class=\"small\">Доля цих документів у ДПС невідома або потребує рішення людини; \
             поки його немає, каса не приймає нових чеків. Перевірте документ у кабінеті ДПС \
             (за локальним номером і часом), тоді оберіть рішення.</p>",
        );
        for p in &held {
            body.push_str(&format!(
                "<div class=\"card\"><p><b>{}</b></p><p>{}</p>\
                 <p class=\"small mono\">утримання {} · стан {}</p>",
                esc(&describe(p)),
                esc(hold_word(
                    p.routing_class.as_deref(),
                    p.waits_for_the_tax_service
                )),
                esc(&p.reservation_hex),
                esc(&p.doc_state)
            ));
            if actions_on {
                if p.waits_for_the_tax_service {
                    body.push_str(&format!(
                        "<form method=\"post\" action=\"{base}/check-held\" class=\"row-form\">{csrf}\
                         <div><button class=\"secondary\" type=\"submit\">Перевірити в ДПС</button></div>\
                         <p class=\"small\">Служба запитає в ДПС її останній чек; якщо це цей \
                         документ — він буде записаний як прийнятий.</p></form>"
                    ));
                }
                body.push_str(&format!(
                    "<form method=\"post\" action=\"{base}/resolve-operator-pending\" \
                     class=\"row-form\">{csrf}{rid}{res}\
                     <div><label>Фіскальний номер у ДПС</label>\
                     <input name=\"accepted_fiscal_number\" required></div>\
                     <div><button type=\"submit\">Прийнято ДПС…</button></div></form>",
                    rid = hidden("reservation_id", &p.reservation_hex),
                    res = hidden("resolution", "accepted"),
                ));
                let (choices, why_not_both) = not_accepted_choices(p);
                for (resolution, button) in choices {
                    body.push_str(&format!(
                        "<form method=\"post\" action=\"{base}/resolve-operator-pending\" \
                         class=\"row-form\">{csrf}{rid}{nres}\
                         <div><button class=\"danger\" type=\"submit\">{button}</button></div></form>",
                        rid = hidden("reservation_id", &p.reservation_hex),
                        nres = hidden("resolution", resolution),
                    ));
                }
                if let Some(why) = why_not_both {
                    body.push_str(&format!("<p class=\"small\">{}</p>", esc(&why)));
                }
            }
            body.push_str("</div>");
        }
        body.push_str(
            "<p class=\"small\">Рішення «новий ланцюжок підписів» (mac-reseed) — лише командою \
             prro admin resolve-operator-pending.</p>",
        );
    }

    // Actions by mode.
    if let Some(runner) = &st.inner.actions {
        body.push_str("<h2>Дії</h2>");
        let reason_field =
            "<div><label>Причина (піде в журнал)</label><input name=\"reason\" required></div>";
        let mut any = false;
        if mode_s == "STOP_MODE" && held.is_empty() {
            any = true;
            body.push_str(&format!(
                "<div class=\"card\"><h3>Зняти стоп</h3><form method=\"post\" \
                 action=\"{base}/reset-stop-mode\" class=\"row-form\">{csrf}{reason_field}\
                 <div><button type=\"submit\">Зняти стоп…</button></div></form></div>"
            ));
        }
        if mode_s == "BLOCKED" {
            any = true;
            body.push_str(&format!(
                "<div class=\"card\"><h3>Перевірити блокування</h3><form method=\"post\" \
                 action=\"{base}/recheck-tip\" class=\"row-form\">{csrf}\
                 <div><button class=\"secondary\" type=\"submit\">Перевірити в ДПС…</button></div></form>\
                 <p class=\"small\">Для каси, заблокованої через розбіжність з останнім \
                 чеком у ДПС.</p></div>"
            ));
            if let Some(r) = &readopt {
                body.push_str(&readopt_card(&base, &csrf, r));
            }
        }
        if mode_s == "ONLINE" {
            any = true;
            body.push_str(&format!(
                "<details class=\"card\"><summary><h3>Перейти в офлайн</h3></summary><form method=\"post\" \
                 action=\"{base}/go-offline\" class=\"row-form\">{csrf}{reason_field}{HOLD_FIELD}\
                 <div><button class=\"secondary\" type=\"submit\">Перейти в офлайн…</button></div></form></details>\
                 <details class=\"card\"><summary><h3>Запросити офлайн-коди</h3></summary><form method=\"post\" \
                 action=\"{base}/request-offline-codes\" class=\"row-form\">{csrf}\
                 <div><button class=\"secondary\" type=\"submit\">Запросити коди…</button></div></form></details>"
            ));
            // Only for a register that never issued a document here, with its shift closed.
            let adoptable =
                match crate::services::reconciliation::adopt::offered(pool, fiscal_number).await {
                    Ok(a) => a,
                    Err(e) => return internal_error("adopt-register", &e),
                };
            if adoptable {
                body.push_str(&format!(
                    "<details class=\"card\"><summary><h3>Прийняти касу з ДПС</h3></summary><form method=\"post\" \
                     action=\"{base}/adopt-register\" class=\"row-form\">{csrf}\
                     <div><label>Номер наступного Z-звіту (необов'язково)</label>\
                     <input name=\"next_z_number\" inputmode=\"numeric\"></div>\
                     <div><button class=\"secondary\" type=\"submit\">Прийняти з ДПС…</button></div></form>\
                     <p class=\"small\">Для каси, яка вже працювала в іншій програмі або чию \
                     базу в шлюзі втрачено: служба запитає в ДПС останній документ каси і \
                     продовжить від нього ланцюжок підписів — тоді перше відкриття зміни \
                     пройде.</p></details>"
                ));
            }
        }
        if matches!(mode_s.as_str(), "OFFLINE" | "GOING_OFFLINE") {
            any = true;
            let hold = match runner.standing_hold(fiscal_number).await {
                Ok(h) => h,
                Err(e) => return internal_error("offline hold", &e),
            };
            if let Some(hold) = hold {
                body.push_str(&format!(
                    "<div class=\"card\"><h3>Офлайн за командою до {}</h3><p>Команду дано: {}. \
                     До цього часу служба не повертає касу онлайн, навіть коли ДПС відповідає; \
                     далі спитає ДПС і поверне касу сама. Раніше — якщо вичерпано ліміт офлайну \
                     або офлайн-коди.</p><form method=\"post\" action=\"{base}/go-offline\" \
                     class=\"row-form\">{csrf}{reason_field}{HOLD_FIELD}\
                     <div><button class=\"secondary\" type=\"submit\">Змінити термін…</button></div>\
                     </form></div>",
                    html::kyiv(hold.until),
                    held_by(&hold.by)
                ));
            }
            if suspected {
                body.push_str(
                    "<div class=\"card\"><h3>Повернутися онлайн</h3><p>Каса повернеться онлайн \
                     сама, щойно ДПС відповість, що касу зареєстровано.</p></div>",
                );
            } else {
                body.push_str(&format!(
                    "<div class=\"card\"><h3>Повернутися онлайн</h3><form method=\"post\" \
                     action=\"{base}/go-online\" class=\"row-form\">{csrf}{reason_field}\
                     <div><button type=\"submit\">Повернутися онлайн…</button></div></form></div>"
                ));
            }
        }
        // «Продовжити передачу» — offered exactly when its checks pass; when they refuse, the
        // reason instead of the button; nothing when there is nothing to resume.
        let resume = {
            let mut conn = match pool.acquire().await {
                Ok(c) => c,
                Err(e) => return internal_error("delivery_resume", &e),
            };
            match crate::services::reconciliation::delivery_resume::check(&mut conn, fiscal_number)
                .await
            {
                Ok(r) => r,
                Err(e) => return internal_error("delivery_resume", &e),
            }
        };
        match &resume {
            Ok(_) => {
                any = true;
                body.push_str(&format!(
                    "<div class=\"card\"><h3>{RESUME_ACTION}</h3><form method=\"post\" \
                     action=\"{base}/resume-delivery\" class=\"row-form\">{csrf}\
                     <div><button type=\"submit\">{RESUME_ACTION}…</button></div></form>\
                     <p class=\"small\">{RESUME_EXPLAINED}</p></div>"
                ));
            }
            Err(ResumeRefused::NothingToResume) => {}
            Err(refusal) => {
                any = true;
                body.push_str(&format!(
                    "<div class=\"card\"><h3>{RESUME_ACTION}</h3><p>{}</p></div>",
                    esc(&resume_refusal_text(refusal))
                ));
            }
        }
        // «Передати ще раз» — offered exactly when its checks (step 1) pass; nothing otherwise.
        let retry = {
            let mut conn = match pool.acquire().await {
                Ok(c) => c,
                Err(e) => return internal_error("delivery_retry", &e),
            };
            match crate::services::reconciliation::delivery_retry::check(&mut conn, fiscal_number)
                .await
            {
                Ok(r) => r,
                Err(e) => return internal_error("delivery_retry", &e),
            }
        };
        if let Ok(hold) = &retry {
            any = true;
            body.push_str(&format!(
                "<div class=\"card\"><h3>{RETRY_ACTION}</h3><form method=\"post\" \
                 action=\"{base}/retry-delivery\" class=\"row-form\">{csrf}\
                 <div><button type=\"submit\">{RETRY_ACTION}…</button></div></form>\
                 <p class=\"small\">Документ № {} ({}). {}</p></div>",
                hold.lnd,
                esc(&doc_word(&hold.doc_type)),
                retry_explained(hold.online),
            ));
        }
        // The same button over the refused END of the session being delivered — a new END.
        if end_can_be_made && !suspected {
            any = true;
            body.push_str(&format!(
                "<div class=\"card\"><h3>{RETRY_ACTION}</h3><form method=\"post\" \
                 action=\"{base}/retry-delivery\" class=\"row-form\">{csrf}\
                 <div><button type=\"submit\">{RETRY_ACTION}…</button></div></form>\
                 <p class=\"small\">{RETRY_END_EXPLAINED}</p></div>"
            ));
        }
        if !any && held.is_empty() {
            body.push_str("<p class=\"empty\">Зараз для цієї каси дій немає.</p>");
        }
    }

    // Before the register is taken off the tax service's books — read-only, in every mode.
    if actions_on {
        body.push_str(&format!(
            "<details class=\"card\"><summary><h2>Зняття з обліку</h2></summary><form method=\"post\" \
             action=\"{base}/check-before-deregistration\" class=\"row-form\">{csrf}\
             <div><button class=\"secondary\" type=\"submit\">{DEREG_ACTION}…</button></div></form>\
             <p class=\"small\">Перед заявою про скасування реєстрації каси: служба перевірить, \
             чи все, що видав шлюз, доставлено до ДПС (офлайн-документи, Z-звіти, повідомлення \
             про офлайн), і запитає в ДПС стан каси. Нічого не записується і не \
             відправляється.</p></details>"
        ));
        // Does the tax service still hold the register?
        body.push_str(&format!(
            "<details class=\"card\"{}><summary><h2>Реєстрація каси в ДПС</h2></summary>\
             <form method=\"post\" action=\"{base}/check-registration\" class=\"row-form\">{csrf}\
             <div><button class=\"secondary\" type=\"submit\">{REGISTRATION_ACTION}…</button>\
             </div></form><p class=\"small\">Служба запитає в ДПС, чи зареєстровано касу. Те саме \
             вона робить сама — після запуску і далі за розкладом.</p>{}</details>",
            if suspected { " open" } else { "" },
            may_deregister_in
                .map(|secs| deregister_form(&base, &csrf, secs))
                .unwrap_or_default()
        ));
    }
    finish(st, sess, fiscal_number, status, &body).await
}

/// «Зняти касу з обліку назавжди»: the form with the register's number to be typed, or — too early
/// yet — how long to wait.
fn deregister_form(base: &str, csrf: &str, wait_secs: i64) -> String {
    let action = if wait_secs > 0 {
        format!(
            "<p class=\"small\">Якщо касу справді знято з реєстрації в ДПС, підтвердити це тут можна \
             буде через {} хв.</p>",
            whole_minutes(wait_secs)
        )
    } else {
        format!(
            "<form method=\"post\" action=\"{base}/deregister\" class=\"row-form\">{csrf}\
             <div><label>Номер каси (введіть, щоб підтвердити)</label>\
             <input name=\"typed_number\" inputmode=\"numeric\" autocomplete=\"off\" required></div>\
             <div><button class=\"danger\" type=\"submit\">{DEREGISTER_ACTION}…</button></div></form>"
        )
    };
    format!(
        "<h3>{DEREGISTER_ACTION}</h3><p class=\"small\">Лише якщо касу справді знято з реєстрації \
         в ДПС (перевірте в Електронному кабінеті). Служба ніколи не робить цього сама.</p>{action}"
    )
}

fn whole_minutes(secs: i64) -> i64 {
    (secs + 59) / 60
}

async fn finish(
    st: &AdminUiState,
    sess: &Session,
    fiscal_number: &str,
    status: StatusCode,
    body: &str,
) -> Response {
    let mut resp = signed_in_page(
        st,
        sess,
        &format!("Обслуговування каси {fiscal_number}"),
        false,
        body,
    )
    .await;
    *resp.status_mut() = status;
    resp
}

/// A register the tax service no longer holds: what that means and the documents it left
/// undelivered (`deregistered::undelivered`), each with a link to its page.
fn deregistered_lines(left: &[deregistered::UndeliveredDocument]) -> String {
    let mut out = String::from(
        "<p>ДПС зняла касу з обліку: чеків на ній більше не буде, і жодна дія цього не змінить. \
         Зареєструйте нову касу і працюйте на ній. Історія, друк копій і звіти цієї каси \
         доступні.</p>",
    );
    if left.is_empty() {
        out.push_str("<p>Усі її документи передано в ДПС.</p>");
        return out;
    }
    out.push_str(&format!(
        "<p>Не передано в ДПС документів: {}. Їх уже не передати — зверніться до підтримки і \
         бухгалтера.</p><ul>",
        left.len()
    ));
    for d in left {
        out.push_str(&format!(
            "<li>№ {} ({}) — не передано: касу знято з обліку \
             <span class=\"small mono\">{} · {}</span></li>",
            d.lnd,
            esc(&doc_word(&d.doc_type)),
            esc(&d.document_id),
            esc(&d.state)
        ));
    }
    out.push_str("</ul>");
    out
}

/// The term of a go-offline, as the form asks it: two hours unless changed
/// ([`offline_hold::DEFAULT_S`]).
const HOLD_FIELD: &str = "<div><label>На скільки (2h — години, 30m — хвилини)</label>\
     <input name=\"for\" value=\"2h\" required></div>";

/// The term a go-offline form carries; without the field — the default.
fn hold_term(form: &HashMap<String, String>) -> Result<u32, String> {
    match form.get("for") {
        Some(typed) => offline_hold::parse_term(typed),
        None => Ok(offline_hold::DEFAULT_S),
    }
}

/// Who ordered the offline, in words.
fn held_by(by: &str) -> &'static str {
    match by {
        offline_hold::BY_COLLECTOR => "розробник (збирач звітів)",
        super::AUDIT_ACTOR => "на цій сторінці",
        _ => "командою prro admin",
    }
}

/// «Прийняти касу заново» — for a register the start's tip guard blocked on a mismatch: what
/// happened, and the button (its form carries the consent; the confirmation shows the facts)
/// or the condition that does not hold yet.
fn readopt_card(
    base: &str,
    csrf: &str,
    r: &crate::services::reconciliation::adopt::Readoption,
) -> String {
    let mut out = format!(
        "<div class=\"card\" id=\"readopt\"><h3>{}</h3><p>{}</p>",
        esc(glossary::READOPT_ACTION),
        esc(&glossary::tip_block_sentence(
            r.history.tax_service_last.as_deref(),
            r.history.our_last_delivered.as_deref()
        ))
    );
    match &r.unmet {
        None => out.push_str(&format!(
            "<form method=\"post\" action=\"{base}/adopt-register\" class=\"row-form\">{csrf}{consent}\
             <div><label>Номер наступного Z-звіту (необов'язково)</label>\
             <input name=\"next_z_number\" inputmode=\"numeric\"></div>\
             <div><button type=\"submit\">{action}…</button></div></form>\
             <p class=\"small\">Служба запитає в ДПС останній документ каси і продовжить від нього \
             ланцюжок підписів; блокування буде знято. Історія документів у шлюзі не зміниться. \
             Спершу буде підтвердження з усіма даними.</p>",
            consent = hidden("resume_after_other_program", "1"),
            action = esc(glossary::READOPT_ACTION),
        )),
        Some(refusal) => out.push_str(&format!(
            "<p>{}</p>",
            esc(&glossary::readopt_unmet(&adopt_refusal_text(refusal)))
        )),
    }
    out.push_str("</div>");
    out
}

/// The confirmation of «Прийняти касу заново»: the facts (from the block and the ledger) and
/// what will happen; `z` — the sentence about the Z number.
fn readopt_confirm_text(
    r: Option<&crate::services::reconciliation::adopt::Readoption>,
    z: &str,
) -> String {
    let mut out = String::new();
    if let Some(r) = r {
        out.push_str(&format!(
            "Каса вже видала через шлюз документів: {}; останній документ шлюза в ДПС — {}; \
             останній документ у ДПС — {}. ",
            r.history.issued,
            r.history.our_last_delivered.as_deref().unwrap_or("немає"),
            r.history.tax_service_last.as_deref().unwrap_or("невідомо"),
        ));
    }
    out.push_str(
        "Служба запитає в ДПС стан каси та її останній документ — у ДПС нічого не \
         відправляється. Шлюз продовжить ланцюжок підписів від останнього документа в ДПС і \
         зніме блокування; історія документів у шлюзі не зміниться, локальна нумерація \
         продовжиться. Робіть це лише тоді, коли касою справді працювали в іншій програмі або \
         базу шлюза відновлено з копії. ",
    );
    if let Some(r) = r.filter(|r| r.unused_codes > 0) {
        out.push_str(&format!(
            "Невикористані офлайн-коди каси ({}) буде вилучено — після цього запросіть нові. ",
            r.unused_codes
        ));
    }
    out.push_str(z);
    if let Some(refusal) = r.and_then(|r| r.unmet.as_ref()) {
        out.push(' ');
        out.push_str(&glossary::readopt_unmet(&adopt_refusal_text(refusal)));
    }
    out
}

/// The request a button's form makes, with the page's register.
fn request_from_form(
    command: &str,
    fiscal_number: &str,
    form: &HashMap<String, String>,
) -> Option<ActionRequest> {
    let text = |name: &str| form.get(name).cloned().unwrap_or_default();
    let opt = |name: &str| super::forms::opt(form, name);
    let fiscal_number = fiscal_number.to_string();
    Some(match command {
        "reset-stop-mode" => ActionRequest::ResetStopMode {
            fiscal_number,
            reason: text("reason"),
        },
        "recheck-tip" => ActionRequest::RecheckTip { fiscal_number },
        "recheck-document" => ActionRequest::RecheckDocument {
            fiscal_number,
            document_id: text("document_id"),
        },
        "check-held" => ActionRequest::CheckHeld { fiscal_number },
        "resolve-operator-pending" => ActionRequest::ResolveOperatorPending {
            fiscal_number,
            reservation_id: text("reservation_id"),
            resolution: text("resolution"),
            accepted_fiscal_number: opt("accepted_fiscal_number"),
            mac_seed: None,
        },
        "resume-delivery" => ActionRequest::ResumeDelivery { fiscal_number },
        "retry-delivery" => ActionRequest::RetryDelivery { fiscal_number },
        // A term that cannot be read is refused before this (`post`).
        "go-offline" => ActionRequest::GoOffline {
            fiscal_number,
            reason: text("reason"),
            for_s: hold_term(form).unwrap_or(offline_hold::DEFAULT_S),
        },
        "go-online" => ActionRequest::GoOnline {
            fiscal_number,
            reason: text("reason"),
        },
        "request-offline-codes" => ActionRequest::RequestOfflineCodes {
            fiscal_number,
            size: None,
            di: 1,
        },
        "adopt-register" => ActionRequest::AdoptRegister {
            fiscal_number,
            next_z_number: opt("next_z_number"),
            dry_run: false,
            // «Прийняти касу заново» (and its confirmation) carries the consent.
            resume_after_other_program: form.get("resume_after_other_program").map(String::as_str)
                == Some("1"),
        },
        "check-before-deregistration" => ActionRequest::CheckBeforeDeregistration { fiscal_number },
        "check-registration" => ActionRequest::CheckRegistration { fiscal_number },
        // The number typed in is the page's `--i-am-sure`; the confirmation carries it on.
        "deregister" => ActionRequest::Deregister {
            i_am_sure: text("typed_number").trim() == fiscal_number,
            fiscal_number,
        },
        _ => return None,
    })
}

/// `POST /kasa/:fn/obsluhovuvannia/:command` — without `confirm=1` the confirmation page
/// (nothing changes); with it, the action.
pub(super) async fn post(
    State(st): State<AdminUiState>,
    Path((fiscal_number, command)): Path<(String, String)>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if !sess.csrf_ok(form.get("csrf").map(String::as_str)) {
        return super::forbidden("Форма застаріла або підроблена. Оновіть сторінку.");
    }
    let Some(runner) = st.inner.actions.clone() else {
        return render(&st, &sess, &fiscal_number, None).await;
    };
    let Some(request) = request_from_form(&command, &fiscal_number, &form) else {
        return super::pages::not_found().await;
    };
    if let (ActionRequest::GoOffline { .. }, Err(msg)) = (&request, hold_term(&form)) {
        let shown = Shown {
            tone: Tone::Bad,
            message: "Вкажіть, на скільки перейти в офлайн: 2h — дві години, 30m — тридцять \
                      хвилин. Нічого не змінено."
                .to_string(),
            cli: vec![format!("prro admin go-offline: --for {msg}")],
        };
        return render(
            &st,
            &sess,
            &fiscal_number,
            Some((StatusCode::BAD_REQUEST, shown)),
        )
        .await;
    }
    let action = match request.parse() {
        Ok(a) => a,
        Err(msg) => {
            let shown = Shown {
                tone: Tone::Bad,
                message: usage_text(&request, &msg),
                cli: vec![format!("prro admin {}: {msg}", request.command())],
            };
            return render(
                &st,
                &sess,
                &fiscal_number,
                Some((StatusCode::BAD_REQUEST, shown)),
            )
            .await;
        }
    };
    if form.get("confirm").map(String::as_str) != Some("1") {
        return confirm_page(&st, &sess, &fiscal_number, &request).await;
    }
    let result = runner.run_in_service(action, Entry::AdminPage).await;
    let report = operator_actions::report(request.command(), &result);
    let shown = match &result {
        Ok(outcome) => {
            let (tone, message) = outcome_text(outcome);
            Shown {
                tone,
                message,
                cli: report
                    .stdout
                    .iter()
                    .chain(&report.stderr)
                    .cloned()
                    .collect(),
            }
        }
        Err(AdminError::Infrastructure(detail)) => {
            tracing::error!(target: "prro::admin_ui", error = %detail, command = request.command(), "operator action failed");
            Shown {
                tone: Tone::Bad,
                message: "Не вдалося виконати — подробиці в журналі служби. Нічого не змінено, \
                          якщо журнал каси не каже іншого."
                    .to_string(),
                cli: Vec::new(),
            }
        }
        Err(e) => Shown {
            tone: Tone::Bad,
            message: refusal_text(e),
            cli: report.stderr.clone(),
        },
    };
    let code = if result.is_ok() {
        StatusCode::OK
    } else {
        StatusCode::CONFLICT
    };
    render(&st, &sess, &fiscal_number, Some((code, shown))).await
}

fn usage_text(request: &ActionRequest, msg: &str) -> String {
    match request {
        ActionRequest::ResolveOperatorPending { resolution, .. }
            if resolution == "accepted" && msg.contains("accepted-fiscal-number") =>
        {
            "Вкажіть фіскальний номер, під яким ДПС прийняла документ.".to_string()
        }
        ActionRequest::AdoptRegister { .. } => {
            "Номер наступного Z-звіту — ціле число, не менше 1 (або залиште поле порожнім)."
                .to_string()
        }
        ActionRequest::Deregister { fiscal_number, .. } => format!(
            "Щоб зняти касу з обліку назавжди, введіть її номер — {fiscal_number}. Нічого не \
             змінено."
        ),
        _ => format!("Дані форми неправильні: {msg}"),
    }
}

/// The confirmation page: what the action will do, and the button that does it.
async fn confirm_page(
    st: &AdminUiState,
    sess: &Session,
    fiscal_number: &str,
    request: &ActionRequest,
) -> Response {
    let pool = &st.inner.main;
    let held = match pending(pool, fiscal_number).await {
        Ok(h) => h,
        Err(e) => return internal_error("delivery_reservation", &e),
    };
    let end_refused =
        match crate::services::register_health::offline_session_end_refused(pool, fiscal_number)
            .await
        {
            Ok(refused) => refused.is_some(),
            Err(e) => return internal_error("offline_session_end_refused", &e),
        };
    let first_held = held
        .first()
        .map(describe)
        .unwrap_or_else(|| "—".to_string());
    let f = esc(fiscal_number);
    let (title, what, mut fields): (&str, String, Vec<(&str, String)>) = match request {
        ActionRequest::ResetStopMode { reason, .. } => (
            "Зняти стоп",
            format!(
                "Каса вийде зі стопу і знову прийматиме чеки (якщо є офлайн-документи, що чекають \
                 відправки, — спершу дошле їх). Лічильники утримань документів буде скинуто. \
                 Робіть це лише тоді, коли причину стопу усунуто. Причина піде в журнал: «{reason}»."
            ),
            vec![("reason", reason.clone())],
        ),
        ActionRequest::RecheckTip { .. } => (
            "Перевірити блокування",
            "Служба запитає в ДПС останній чек каси. Якщо це наш останній документ — блокування \
             буде знято. Якщо ні — каса лишиться заблокованою. Нічого не відправляється в ДПС, \
             лише запит."
                .to_string(),
            Vec::new(),
        ),
        ActionRequest::RecheckDocument { document_id, .. } => (
            RECHECK_ACTION,
            "Служба ще раз запитає в ДПС про цей документ. Якщо ДПС підтвердить — документ буде \
             записано як прийнятий. Якщо ні — він лишиться на ручній звірці. Нічого не \
             відправляється в ДПС, лише запит."
                .to_string(),
            vec![("document_id", document_id.clone())],
        ),
        ActionRequest::CheckHeld { .. } => (
            "Перевірити утриманий документ",
            format!(
                "Служба запитає в ДПС її останній чек. Якщо це утриманий документ ({first_held}) — \
                 його буде записано як прийнятий ДПС. Інакше нічого не зміниться. Документ \
                 повторно не відправляється."
            ),
            Vec::new(),
        ),
        ActionRequest::ResolveOperatorPending {
            reservation_id,
            resolution,
            accepted_fiscal_number,
            ..
        } => {
            let doc = held
                .iter()
                .find(|p| &p.reservation_hex == reservation_id)
                .map(describe)
                .unwrap_or_else(|| format!("утримання {reservation_id}"));
            let behind = held
                .iter()
                .find(|p| &p.reservation_hex == reservation_id)
                .map_or(0, |p| p.undelivered_behind);
            let what = match resolution.as_str() {
                "accepted" => format!(
                    "Документ {doc} буде записано як ПРИЙНЯТИЙ ДПС з фіскальним номером «{}». \
                     Каса вийде зі стопу. Робіть це лише тоді, коли бачите цей документ у \
                     кабінеті ДПС. Скасувати рішення не можна.",
                    accepted_fiscal_number.as_deref().unwrap_or("")
                ),
                "not-accepted-offline" => format!(
                    "Офлайн-документ {doc} буде записано як НЕ прийнятий ДПС, а всі наступні \
                     офлайн-документи цієї офлайн-сесії — скасовано: покупцям їх треба пробити \
                     ще раз онлайн. Ланцюжок підписів повернеться до стану перед цим документом. \
                     Каса вийде зі стопу. Робіть це лише тоді, коли переконалися, що в кабінеті \
                     ДПС цього документа немає. Скасувати рішення не можна."
                ),
                "not-accepted-offline-deliver-rest" if behind > 0 => format!(
                    "Офлайн-документ {doc} буде записано як НЕ прийнятий ДПС, а наступні \
                     офлайн-документи цієї офлайн-сесії (їх {behind}) — передано: чеки, видані покупцям, \
                     лишаються чинними. Перед передачею служба прив'яже їх до останнього документа \
                     в ДПС і підпише знову — потрібні ключі касирів, які їх підписали. Z-звіт серед \
                     них буде передано таким, як надруковано, — разом із сумою цього документа. \
                     Каса вийде зі стопу. Робіть це лише тоді, коли переконалися, що в кабінеті \
                     ДПС цього документа немає. Скасувати рішення не можна."
                ),
                _ => format!(
                    "Документ {doc} буде записано як НЕ прийнятий ДПС; далі він чекає ручної \
                     звірки. Каса вийде зі стопу. Робіть це лише тоді, коли переконалися, що в \
                     кабінеті ДПС цього документа немає. Скасувати рішення не можна."
                ),
            };
            let mut fields = vec![
                ("reservation_id", reservation_id.clone()),
                ("resolution", resolution.clone()),
            ];
            if let Some(a) = accepted_fiscal_number {
                fields.push(("accepted_fiscal_number", a.clone()));
            }
            ("Рішення щодо утриманого документа", what, fields)
        }
        ActionRequest::ResumeDelivery { .. } => {
            (RESUME_ACTION, RESUME_EXPLAINED.to_string(), Vec::new())
        }
        ActionRequest::RetryDelivery { .. } if end_refused => {
            (RETRY_ACTION, RETRY_END_EXPLAINED.to_string(), Vec::new())
        }
        ActionRequest::RetryDelivery { .. } => (
            RETRY_ACTION,
            format!(
                "Документ {first_held}. Служба спершу запитає в податковій її останній документ: \
                 якщо цей документ у неї вже є — його буде записано як прийнятий, нічого не \
                 надсилаючи; якщо останній — попередній документ каси — {} Якщо \
                 податкова відмовить знову, нічого не зміниться.",
                retry_explained(held.first().is_some_and(|p| !p.offline_origin))
            ),
            Vec::new(),
        ),
        ActionRequest::GoOffline { reason, for_s, .. } => (
            "Перейти в офлайн",
            format!(
                "Каса перейде в офлайн: чеки підписуватимуться офлайн-кодами і дійдуть до ДПС \
                 пізніше. Офлайн обмежено законом (36 годин поспіль, 168 годин на місяць). \
                 Термін: {} — весь цей час служба не повертає касу онлайн, навіть коли ДПС \
                 відповідає; потім поверне сама. Причина піде в журнал: «{reason}».",
                html::hours_minutes(i64::from(*for_s))
            ),
            vec![("reason", reason.clone()), ("for", format!("{for_s}s"))],
        ),
        ActionRequest::GoOnline { reason, .. } => (
            "Повернутися онлайн",
            format!(
                "Каса почне повертатися онлайн: служба дошле в ДПС усі офлайн-документи, тоді \
                 перейде в онлайн сама. Причина піде в журнал: «{reason}»."
            ),
            vec![("reason", reason.clone())],
        ),
        ActionRequest::RequestOfflineCodes { .. } => (
            "Запросити офлайн-коди",
            "Служба попросить у ДПС новий запас офлайн-кодів для каси (скільки — задано в \
             налаштуваннях каси). Запит підписується ключем каси."
                .to_string(),
            Vec::new(),
        ),
        ActionRequest::AdoptRegister {
            next_z_number,
            resume_after_other_program: true,
            ..
        } => {
            let given = next_z_number.as_deref().map(str::trim);
            let z = match given {
                Some(n) => format!("Номер наступного Z-звіту буде щонайменше {n}."),
                None => "Номер наступного Z-звіту стане не меншим за номер останнього Z-звіту в \
                         ДПС + 1, якщо останній документ — Z-звіт; інакше не зміниться."
                    .to_string(),
            };
            let facts =
                match crate::services::reconciliation::adopt::readoption(pool, fiscal_number).await
                {
                    Ok(r) => r,
                    Err(e) => return internal_error("adopt-register", &e),
                };
            let mut fields = given
                .map(|n| vec![("next_z_number", n.to_string())])
                .unwrap_or_default();
            // The consent travels with the confirmation.
            fields.push(("resume_after_other_program", "1".to_string()));
            (
                glossary::READOPT_ACTION,
                readopt_confirm_text(facts.as_ref(), &z),
                fields,
            )
        }
        ActionRequest::AdoptRegister { next_z_number, .. } => {
            let given = next_z_number.as_deref().map(str::trim);
            let z = match given {
                Some(n) => format!("Номер наступного Z-звіту буде щонайменше {n}."),
                None => "Номер наступного Z-звіту візьметься з останнього Z-звіту в ДПС, якщо \
                         останній документ — Z-звіт; інакше не зміниться."
                    .to_string(),
            };
            (
                "Прийняти касу з ДПС",
                format!(
                    "Служба запитає в ДПС стан каси та її останній документ — у ДПС нічого не \
                     відправляється. Якщо документ належить цій касі, шлюз продовжить від нього \
                     ланцюжок підписів, і перше відкриття зміни пройде. Якщо в ДПС відкрита \
                     зміна або незавершена офлайн-сесія іншої програми, нічого не зміниться: \
                     спершу закрийте їх у тій програмі. {z}"
                ),
                given
                    .map(|n| vec![("next_z_number", n.to_string())])
                    .unwrap_or_default(),
            )
        }
        ActionRequest::CheckBeforeDeregistration { .. } => (
            DEREG_ACTION,
            "Служба перевірить, чи все, що видав шлюз, доставлено до ДПС: офлайн-документи, \
             Z-звіти, повідомлення про початок і завершення офлайну; чи закрита зміна і чи немає \
             документів у дорозі або на ручній звірці. Тоді запитає в ДПС стан каси та її \
             останній документ. Нічого не записується, у ДПС нічого не відправляється — лише \
             запит."
                .to_string(),
            Vec::new(),
        ),
        ActionRequest::CheckRegistration { .. } => (
            REGISTRATION_ACTION,
            "Служба запитає в ДПС, чи зареєстровано касу. Якщо так — каса працюватиме як звичайно: \
             з офлайну, у який вона перейшла через сумнів у реєстрації, вона повернеться сама. Якщо \
             ДПС відповість, що касу не зареєстровано, — до ДПС нічого не надсилатиметься, доки \
             вона не відповість інакше; каса тим часом може працювати офлайн. Касу з обліку ця \
             перевірка не знімає. У ДПС нічого не відправляється — лише запит."
                .to_string(),
            Vec::new(),
        ),
        ActionRequest::Deregister { fiscal_number, .. } => (
            DEREGISTER_ACTION,
            format!(
                "Касу {fiscal_number} буде знято з обліку в шлюзі НАЗАВЖДИ: чеків на ній більше не \
                 буде, а документи, яких ДПС ще не отримала, вже не передати. Скасувати це не \
                 можна. ДПС іноді помиляється і відповідає «не зареєстровано» про касу, яка \
                 зареєстрована, — така помилка минає сама, а каса тим часом може працювати офлайн. \
                 Спершу перевірте касу в Електронному кабінеті. Перед зняттям служба ще раз запитає \
                 ДПС: якщо каса зареєстрована або ДПС не відповідає — нічого не станеться."
            ),
            vec![("typed_number", fiscal_number.clone())],
        ),
    };
    fields.push(("confirm", "1".to_string()));
    let hidden_fields: String = fields.iter().map(|(n, v)| hidden(n, v)).collect();
    let body = format!(
        "{head}<h1>{t}: підтвердження</h1><div class=\"card\"><p>{w}</p>\
         <form method=\"post\" action=\"/kasa/{f}/obsluhovuvannia/{c}\">{csrf}{hidden_fields}\
         <button type=\"submit\">Так, виконати</button></form>\
         <p><a class=\"btn secondary\" href=\"/kasa/{f}/obsluhovuvannia\">Скасувати</a></p></div>",
        head = html::register_head(fiscal_number, RegisterTab::Maintenance),
        t = esc(title),
        w = esc(&what),
        c = esc(request.command()),
        csrf = csrf_field(sess),
    );
    signed_in_page(
        st,
        sess,
        &format!("{title} — каса {fiscal_number}"),
        false,
        &body,
    )
    .await
}

/// A successful action in plain words.
fn outcome_text(outcome: &ActionOutcome) -> (Tone, String) {
    use crate::services::reconciliation::held_resolution::{
        own_request_stands_before, HeldOutcome, HeldRefusal,
    };
    match outcome {
        ActionOutcome::StopModeReset(o) => (
            Tone::Ok,
            format!(
                "Стоп знято. Каса тепер: {}. Лічильник утримань скинуто в документах: {}.",
                mode_word(o.mode_after),
                o.docs_reset_count
            ),
        ),
        ActionOutcome::TipRechecked(RecheckTipOutcome::Lifted {
            expected_server_fiscal_no,
            mode_after,
            ..
        }) => (
            Tone::Ok,
            format!(
                "ДПС підтвердила: її останній чек — наш ({expected_server_fiscal_no}). \
                 Блокування знято, каса тепер: {}.",
                mode_word(mode_after)
            ),
        ),
        ActionOutcome::TipRechecked(RecheckTipOutcome::Kept {
            expected_server_fiscal_no,
            dps_last_chk_id,
            ..
        }) => (
            Tone::Warn,
            format!(
                "Останній чек у ДПС ({dps_last_chk_id}) — не наш останній документ \
                 ({expected_server_fiscal_no}). Каса лишається заблокованою — потрібна перевірка."
            ),
        ),
        ActionOutcome::DocumentRechecked(o) => match &o.verdict {
            RecheckVerdict::Confirmed { .. } if o.may_be_a_second_receipt() => (
                Tone::Ok,
                format!(
                    "ДПС підтвердила документ. {}",
                    document_recheck::SECOND_RECEIPT_WARNING
                ),
            ),
            RecheckVerdict::Confirmed { .. } => (Tone::Ok, "ДПС підтвердила документ.".to_string()),
            RecheckVerdict::NotYet(why) => (
                Tone::Warn,
                match why {
                    NotYet::Answered(reading) => format!(
                        "ДПС ще не підтвердила документ. Шлюз питатиме сам. {}",
                        glossary::tax_answer_said(*reading)
                    ),
                    // Which it was is in the command's own line, shown under the banner.
                    NotYet::NotAsked | NotYet::LeftToDelivery => {
                        "ДПС ще не підтвердила документ. Шлюз питатиме сам.".to_string()
                    }
                },
            ),
            RecheckVerdict::NotConfirmed(_) => (
                Tone::Bad,
                "ДПС не підтверджує документ. Зверніться до підтримки.".to_string(),
            ),
        },
        ActionOutcome::HeldChecked(CheckHeldOutcome::NothingHeld { .. }) => (
            Tone::Info,
            "Утриманих документів, які можна перевірити, немає — у ДПС нічого не питали."
                .to_string(),
        ),
        ActionOutcome::HeldChecked(CheckHeldOutcome::Ran { resolution, .. }) => {
            match &resolution.outcome {
                HeldOutcome::Accepted {
                    server_fiscal_no,
                    document_state,
                } => (
                    Tone::Ok,
                    format!(
                        "ДПС прийняла документ № {}: фіскальний номер {server_fiscal_no}; стан \
                         документа — {document_state}.",
                        resolution.evidence.lnd
                    ),
                ),
                HeldOutcome::Refused {
                    refusal: HeldRefusal::BehindOwnRequest,
                } => (
                    Tone::Warn,
                    format!(
                        "ДПС не зареєструвала документ № {}: перед ним вона прийняла запит \
                         офлайн-кодів цієї каси, відповідь на який загубилася. Каса знову працює — \
                         пробийте чек ще раз.",
                        resolution.evidence.lnd
                    ),
                ),
                _ => (
                    Tone::Warn,
                    format!(
                        "Підтвердження, що ДПС прийняла документ № {}, немає — документ лишається \
                         утриманим, рішення за вами. Спроб відправки: {} з {}; остання повторна \
                         відправка: {}.{}",
                        resolution.evidence.lnd,
                        resolution.wire_attempts,
                        crate::services::reconciliation::held_resolution::HELD_RESEND_MAX_WIRE_ATTEMPTS,
                        resolution.last_resend_verdict.as_deref().unwrap_or("не було"),
                        match &resolution.outcome {
                            HeldOutcome::Kept(reason) => own_request_stands_before(reason),
                            _ => None,
                        }
                        .map(|said| format!(" {}", said.uk))
                        .unwrap_or_default()
                    ),
                ),
            }
        }
        ActionOutcome::PendingResolved(o) => {
            let mut s = format!(
                "Рішення записано. Каса тепер: {}.",
                mode_word(o.mode_target)
            );
            if let Some(sfn) = &o.server_fiscal_no {
                s.push_str(&format!(" Фіскальний номер документа: {sfn}."));
            }
            if o.cancelled_cohort_count > 0 {
                s.push_str(&format!(
                    " Скасовано наступних офлайн-документів: {} — покупцям їх треба пробити ще \
                     раз онлайн.",
                    o.cancelled_cohort_count
                ));
            }
            if o.kept_tail_count > 0 {
                s.push_str(&format!(
                    " Наступних офлайн-документів: {} — служба передасть їх сама.",
                    o.kept_tail_count
                ));
            }
            if o.orphaned_shift_escalated {
                s.push_str(" Зміна лишилася без свого документа — її передано на ручну звірку.");
            }
            if o.accepted_but_unconfirmed() {
                s.push_str(
                    " Підтвердити документ у ДПС зараз не вдалося — служба зробить це сама.",
                );
            }
            match &o.delivery_resume {
                None => {}
                Some(DeliveryResumeOutcome::Resumed(r)) => {
                    s.push(' ');
                    s.push_str(&resumed_text(r));
                }
                Some(DeliveryResumeOutcome::Refused(refusal)) => {
                    s.push_str(" Передачу не продовжено: ");
                    s.push_str(&resume_refusal_text(refusal));
                }
                Some(DeliveryResumeOutcome::Failed(_)) => s.push_str(
                    " Передачу не продовжено — подробиці в журналі служби; натисніть \
                     «Продовжити передачу» ще раз.",
                ),
            }
            (Tone::Ok, s)
        }
        ActionOutcome::DeliveryResumed(r) => (Tone::Ok, resumed_text(r)),
        ActionOutcome::DeliveryRetried(r) => {
            let mut s = match r.sent {
                Some(_) => format!(
                    "Податкова прийняла документ № {}: фіскальний номер {}.",
                    r.lnd, r.server_fiscal_no
                ),
                None => format!(
                    "Податкова вже мала документ № {} (фіскальний номер {}) — нічого не \
                     надсилалося; документ записано як прийнятий.",
                    r.lnd, r.server_fiscal_no
                ),
            };
            if r.accepted_but_unconfirmed() {
                s.push_str(
                    " Підтвердити документ у ДПС зараз не вдалося — служба зробить це сама.",
                );
            }
            match &r.delivery_resume {
                None => {}
                Some(DeliveryResumeOutcome::Resumed(resumed)) => {
                    s.push(' ');
                    s.push_str(&resumed_text(resumed));
                }
                Some(DeliveryResumeOutcome::Refused(refusal)) => {
                    s.push_str(" Передачу не продовжено: ");
                    s.push_str(&resume_refusal_text(refusal));
                }
                Some(DeliveryResumeOutcome::Failed(_)) => s.push_str(
                    " Передачу не продовжено — подробиці в журналі служби; натисніть \
                     «Продовжити передачу».",
                ),
            }
            (Tone::Ok, s)
        }
        ActionOutcome::WentOffline(o) => {
            let did = if o.hold_replaced {
                "Каса вже в офлайні за командою: термін змінено."
            } else {
                "Касу переведено в офлайн, відкрито офлайн-сесію."
            };
            let until = o.hold_until.map_or(String::new(), |t| {
                format!(" Офлайн триматиметься до {}.", html::kyiv(t))
            });
            (Tone::Ok, format!("{did}{until}"))
        }
        ActionOutcome::WentOnline(_) => (
            Tone::Ok,
            "Каса повертається онлайн: служба дошле офлайн-документи і перейде в онлайн сама."
                .to_string(),
        ),
        ActionOutcome::CodesRequested(o) => (
            Tone::Ok,
            format!(
                "ДПС видала офлайн-кодів: {}; нових збережено: {}.",
                o.codes_received, o.inserted
            ),
        ),
        ActionOutcome::RegisterAdopted(AdoptRegisterOutcome::Adopted {
            adopted,
            codes_after,
            ..
        }) if adopted.history.is_some() => (
            Tone::Ok,
            format!(
                "Касу прийнято заново: ланцюжок підписів продовжено від останнього документа \
                     в ДПС ({}). Номер наступного Z-звіту: {}.{} Історія документів у шлюзі \
                     збережена. Тепер можна відкривати зміну.{}",
                adopted.dps_last_chk_id,
                adopted.z_after,
                if adopted.block_lifted {
                    " Блокування знято."
                } else {
                    ""
                },
                codes_text(adopted.offline_codes_dropped.as_ref(), codes_after.as_ref()),
            ),
        ),
        ActionOutcome::RegisterAdopted(AdoptRegisterOutcome::Adopted {
            adopted,
            codes_after,
            ..
        }) => (
            Tone::Ok,
            format!(
                "Касу прийнято з ДПС: ланцюжок підписів продовжено від останнього документа в \
                 ДПС ({}). Номер наступного Z-звіту: {}. Тепер можна відкривати зміну.{}{}",
                adopted.dps_last_chk_id,
                adopted.z_after,
                match &adopted.taxpayer_differs {
                    None => String::new(),
                    Some(t) => format!(
                        " Зверніть увагу: в останньому документі податковий номер {}, а каса \
                         налаштована з номером {} — перевірте, що це той самий платник.",
                        t.document.as_deref().unwrap_or("(немає)"),
                        t.configured
                    ),
                },
                codes_text(adopted.offline_codes_dropped.as_ref(), codes_after.as_ref()),
            ),
        ),
        ActionOutcome::RegisterAdopted(AdoptRegisterOutcome::AlreadyInStep {
            dps_last_chk_id,
            z_raised: None,
            ..
        }) => (
            Tone::Info,
            format!(
                "Ланцюжок підписів уже продовжує останній документ у ДПС ({dps_last_chk_id}) — \
                 нічого не змінено."
            ),
        ),
        ActionOutcome::RegisterAdopted(AdoptRegisterOutcome::AlreadyInStep {
            dps_last_chk_id,
            z_raised: Some(z),
            ..
        }) => (
            Tone::Ok,
            format!(
                "Ланцюжок підписів уже продовжує останній документ у ДПС ({dps_last_chk_id}). \
                 Номер наступного Z-звіту піднято з {} до {}.",
                z.before, z.after
            ),
        ),
        ActionOutcome::RegisterAdopted(AdoptRegisterOutcome::Genesis { z_raised, .. }) => (
            Tone::Info,
            match z_raised {
                None => "У ДПС ще немає жодного документа цієї каси — приймати нічого, каса \
                         почне ланцюжок з початку."
                    .to_string(),
                Some(z) => format!(
                    "У ДПС ще немає жодного документа цієї каси — приймати нічого, каса почне \
                     ланцюжок з початку. Номер наступного Z-звіту піднято з {} до {}.",
                    z.before, z.after
                ),
            },
        ),
        // The page has no dry run; the command line's printout is shown under the text.
        ActionOutcome::RegisterAdopted(AdoptRegisterOutcome::DryRun { .. }) => {
            (Tone::Info, "Перевірку виконано без запису.".to_string())
        }
        ActionOutcome::DeregistrationChecked(checked) => deregistration_text(checked),
        ActionOutcome::RegistrationChecked { verdict, .. } => registration_text(verdict),
        ActionOutcome::Deregistered { undelivered, .. } => (
            Tone::Warn,
            format!(
                "Касу знято з обліку, і це остаточно. Непереданих документів: {undelivered}. \
                 Зареєструйте нову касу і працюйте на ній."
            ),
        ),
    }
}

/// The button of the registration check and its confirmation's title.
const REGISTRATION_ACTION: &str = "Перевірити реєстрацію каси";

/// The button of a person's deregistration and its confirmation's title.
const DEREGISTER_ACTION: &str = "Зняти касу з обліку назавжди";

/// The register's state while the tax service says that it is not registered.
const REGISTRATION_SUSPECTED: &str = "ДПС відповіла, що касу не зареєстровано. Іноді це помилка \
     самої ДПС, яка минає. Поки так, до ДПС нічого не надсилається: онлайн каса чеків не приймає, \
     але може працювати офлайн («Перейти в офлайн»). Служба питає ДПС кожні 10 хвилин; щойно ДПС \
     підтвердить реєстрацію, каса повернеться до звичайної роботи сама. Перевірте реєстрацію каси \
     в Електронному кабінеті. До того часу рішення щодо документів і зняття стопу недоступні.";

/// «Перевірити реєстрацію каси» in plain words.
fn registration_text(verdict: &crate::services::registration_check::Verdict) -> (Tone, String) {
    use crate::services::registration_check::Verdict;
    match verdict {
        Verdict::Registered { lifted_to: None } => {
            (Tone::Ok, "ДПС підтвердила: касу зареєстровано.".to_string())
        }
        // The tip guard's: the ledger and the tax service disagree about the latest document.
        Verdict::Registered {
            lifted_to: Some(NodeMode::Blocked),
        } => (
            Tone::Bad,
            "ДПС підтвердила: касу зареєстровано. Але касу заблоковано з іншої причини — її \
             названо на цій сторінці."
                .to_string(),
        ),
        Verdict::Registered {
            lifted_to: Some(mode),
        } => (
            Tone::Ok,
            format!(
                "ДПС підтвердила: касу зареєстровано. Блокування знято, каса тепер: {}.",
                mode_word(mode.as_str())
            ),
        ),
        Verdict::Suspected {
            mode,
            confirm_in_secs,
        } => (
            Tone::Bad,
            format!(
                "ДПС відповіла, що касу не зареєстровано. Каса зараз: {}; вона може працювати \
                 офлайн. Служба перепитає ДПС сама. Перевірте реєстрацію каси в Електронному \
                 кабінеті; якщо касу справді знято з реєстрації, підтвердити це тут {}.",
                mode_word(mode.as_str()),
                match confirm_in_secs {
                    ..=0 => "можна вже зараз".to_string(),
                    secs => format!("можна буде через {} хв", whole_minutes(*secs)),
                }
            ),
        ),
        Verdict::Deregistered { undelivered } => (
            Tone::Bad,
            format!(
                "ДПС підтвердила: касу знято з обліку, і це остаточно. Непереданих документів: \
                 {undelivered}. Зареєструйте нову касу і працюйте на ній."
            ),
        ),
        // The last two are the action's refusals, never its outcome.
        Verdict::SaysNothing { .. } | Verdict::AlreadyDeregistered | Verdict::NoNodeState => (
            Tone::Warn,
            "ДПС не відповіла на запит про реєстрацію каси. Нічого не змінено — спробуйте пізніше."
                .to_string(),
        ),
    }
}

/// The button and the confirmation's title.
const DEREG_ACTION: &str = "Перевірити перед зняттям з обліку";

/// What the check before deregistration cannot know — its last line.
const DEREG_NOT_KNOWN: &str = "Шлюз не знає, чи подано заяву про скасування реєстрації каси, і \
     не бачить документів, які на цій касі видала інша програма.";

/// «Перевірити перед зняттям з обліку» in plain words, one text line each: the verdict first (the
/// banner), then one line per check, then what the gateway cannot know.
fn deregistration_text(
    checked: &crate::services::reconciliation::deregistration_check::Checked,
) -> (Tone, String) {
    use crate::services::reconciliation::deregistration_check::{Outcome, Verdict};
    let (tone, mut out) = match &checked.report.verdict {
        Verdict::Can => (
            Tone::Ok,
            "Касу можна знімати з обліку: усе, що видав цей шлюз, доставлено до ДПС.".to_string(),
        ),
        Verdict::NotYet(blocking) => (
            Tone::Warn,
            format!(
                "Знімати касу з обліку ще НЕ можна. Заважає: {}.",
                blocking
                    .iter()
                    .map(|c| dereg_label(*c))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        ),
        Verdict::NotKnown(not_asked) => (
            Tone::Bad,
            format!(
                "Невідомо, чи можна знімати касу з обліку: {}",
                dereg_not_asked_text(not_asked)
            ),
        ),
    };
    for line in &checked.report.lines {
        let text = match &line.outcome {
            Outcome::Ok(_) => "гаразд".to_string(),
            Outcome::Blocks(blocker) => dereg_blocker_text(blocker),
            Outcome::NotAnswered(not_asked) => dereg_not_asked_text(not_asked),
            Outcome::NotEvaluated(_) => "не перевірено".to_string(),
        };
        out.push_str(&format!("\n{}: {text}", dereg_label(line.check)));
    }
    out.push('\n');
    out.push_str(DEREG_NOT_KNOWN);
    (tone, out)
}

/// A check's name on the page.
fn dereg_label(
    check: crate::services::reconciliation::deregistration_check::CheckId,
) -> &'static str {
    use crate::services::reconciliation::deregistration_check::CheckId as C;
    match check {
        C::Register => "Каса і ключ касира",
        C::Mode => "Режим каси",
        C::Shift => "Зміна в шлюзі",
        C::Delivery => "Відправка документів",
        C::InFlight => "Документи в дорозі",
        C::OfflineDocuments => "Офлайн-документи",
        C::OfflineSessions => "Офлайн-сесії та повідомлення про офлайн",
        C::ManualReconciliation => "Ручна звірка",
        C::ZReports => "Z-звіти",
        C::ShiftOnServer => "Зміна в ДПС",
        C::OfflineOnServer => "Офлайн у ДПС",
        C::LatestOnServer => "Останній документ у ДПС",
    }
}

/// A question the tax service did not answer, in plain words.
fn dereg_not_asked_text(not_asked: &crate::services::reconciliation::adopt::NotAsked) -> String {
    match not_asked.class {
        crate::services::reconciliation::adopt::NotAskedClass::RefusedByServer => {
            "ДПС відмовила відповідати: перевірте ключ касира і те, що каса зареєстрована в ДПС \
             за цією адресою. Повторна спроба не допоможе."
                .to_string()
        }
        _ => "ДПС зараз недоступна — спробуйте пізніше.".to_string(),
    }
}

/// Why the register may not be taken off the books yet, in plain words, with what to do.
fn dereg_blocker_text(
    blocker: &crate::services::reconciliation::deregistration_check::Blocker,
) -> String {
    use crate::services::reconciliation::deregistration_check::Blocker as B;
    match blocker {
        B::NoOperatorKey => "ключ касира не завантажено — служба не може запитати ДПС від імені \
             каси; додайте або оновіть ключ касира"
            .to_string(),
        B::NoNodeState => "стан каси в шлюзі втрачено, а документи в ньому є — запустіть \
             службу: вона відновить стан із документів"
            .to_string(),
        B::NodeMode { mode } => format!(
            "зараз: {} — {}",
            mode_word(mode),
            match mode.as_str() {
                "STOP_MODE" => "спершу усуньте причину і зніміть стоп",
                "BLOCKED" => "спершу зніміть блокування",
                "OFFLINE" | "GOING_OFFLINE" => {
                    "поверніть касу онлайн і дочекайтеся передачі офлайн-документів"
                }
                "GOING_ONLINE" => "дочекайтеся, поки служба дошле офлайн-документи",
                _ => "спершу поверніть касу в режим онлайн",
            }
        ),
        B::ShiftOpen { .. } => "зміна не закрита — спершу закрийте її Z-звітом".to_string(),
        B::DeliveryPending => "документ відправляється або чекає рішення — спершу завершіть його \
             (розділ «Утримані документи»)"
            .to_string(),
        B::DocumentInFlight {
            lnd,
            doc_type,
            state,
        } => format!(
            "документ № {lnd} ({}) ще не завершено (стан {state}) — дочекайтеся його або \
             ухваліть рішення",
            doc_word(doc_type)
        ),
        B::OfflineBacklog { count, lnd } => format!(
            "не дійшли до ДПС: {count} (перший — № {lnd}) — поверніть касу онлайн і дочекайтеся \
             їх передачі"
        ),
        B::OfflineSessionOpen { .. } => "каса в офлайн-сесії — поверніть її онлайн і \
             дочекайтеся передачі офлайн-документів"
            .to_string(),
        B::OfflineNotices {
            undelivered,
            without_end,
            ..
        } => {
            let mut parts = Vec::new();
            if *undelivered > 0 {
                parts.push(format!(
                    "не доставлено повідомлень про початок чи завершення офлайну: {undelivered}"
                ));
            }
            if *without_end > 0 {
                parts.push(format!(
                    "офлайн-сесій, про завершення яких ДПС не отримала повідомлення: {without_end}"
                ));
            }
            format!(
                "{} — спершу мають дійти всі повідомлення про офлайн",
                parts.join("; ")
            )
        }
        B::ManualReconciliation {
            count,
            lnd,
            doc_type,
        } => format!(
            "на ручній звірці: {count} (перший — № {lnd}, {}) — спершу ухваліть рішення щодо них",
            doc_word(doc_type)
        ),
        B::ZUndelivered { count, lnd, .. } => {
            format!("не доставлено Z-звітів: {count} (перший — № {lnd}) — дочекайтеся їх передачі")
        }
        B::ShiftOpenOnServer => "у ДПС відкрита зміна цієї каси — закрийте її Z-звітом".to_string(),
        B::OfflineOnServer => {
            "ДПС вважає касу офлайн — офлайн-сесію в ДПС не завершено".to_string()
        }
        B::NoDocumentOnServer { issued } => format!(
            "у ДПС немає жодного документа цієї каси, хоча шлюз їх видавав ({issued}) — \
             перевірте адресу ДПС (тестова чи робоча) і номер каси"
        ),
        B::LatestNotOurs {
            dps_last_chk_id, ..
        } => format!(
            "останній документ у ДПС ({dps_last_chk_id}) видав не цей шлюз — касою працювали в \
             іншій програмі: завершіть роботу в ній або прийміть касу заново (adopt-register)"
        ),
        B::LatestNotZ {
            dps_last_chk_id, ..
        } => format!(
            "останній документ у ДПС ({dps_last_chk_id}) — наш, але не Z-звіт — закрийте зміну \
             Z-звітом"
        ),
    }
}

/// The offline codes after an adoption, in words (`codes_after_adoption_words`; a leading space;
/// empty when there is nothing to say).
fn codes_text(
    dropped: Option<&crate::services::reconciliation::adopt::DroppedCodes>,
    after: Option<&crate::services::offline_sync::auto_replenish::Outcome>,
) -> String {
    crate::operator_actions::codes_after_adoption_words(dropped, after)
        .map(|words| format!(" {}", words.page))
        .unwrap_or_default()
}

/// Why the register was not taken off the books («Зняти касу з обліку назавжди»), in plain words.
fn deregistration_refusal_text(
    refusal: &crate::services::registration_check::NotDeregistered,
) -> String {
    use crate::services::registration_check::NotDeregistered as N;
    let why = match refusal {
        N::NoSuspicion => {
            "ДПС не казала, що касу не зареєстровано, — підтверджувати нічого.".to_string()
        }
        N::TooEarly { wait_secs } => format!(
            "ДПС уперше відповіла «не зареєстровано» менше години тому, і це може бути її помилка. \
             Повторіть через {} хв.",
            whole_minutes(*wait_secs)
        ),
        N::IsRegistered => {
            "ДПС щойно підтвердила: касу зареєстровано. Каса працює далі.".to_string()
        }
        N::CheckUnavailable { .. } => {
            "ДПС зараз не відповіла, чи зареєстровано касу, — спробуйте пізніше.".to_string()
        }
        // Answered by refusals of their own (`ActionRunner::execute`).
        N::AlreadyDeregistered | N::NoNodeState => "Оновіть сторінку.".to_string(),
    };
    format!("{why} Касу з обліку не знято.")
}

/// A refusal in plain words (the command line's own sentence is shown under it).
fn refusal_text(e: &AdminError) -> String {
    match e {
        AdminError::EmptyReason => "Вкажіть причину — вона йде в журнал.".to_string(),
        AdminError::FiscalNumberNotFound(f) | AdminError::FiscalNumberNotInConfig(f) => {
            format!("Каси {f} у шлюзі немає або вона ще не працювала.")
        }
        AdminError::NotInStopMode { observed_mode, .. } => format!(
            "Каса не в стопі (зараз: {}) — знімати нічого.",
            mode_word(observed_mode)
        ),
        AdminError::PendingResolutionRequired { .. } => "Спершу ухваліть рішення щодо \
             утриманого документа: поки його не вирішено, це не можна зробити."
            .to_string(),
        AdminError::NotInExpectedMode { observed_mode, .. } => format!(
            "Зараз каса: {} — ця дія для іншого режиму.",
            mode_word(observed_mode)
        ),
        AdminError::RegisterDeregistered(_) => "Касу знято з обліку в ДПС, і це остаточно: з нею \
             більше нічого не можна зробити. Зареєструйте нову касу і працюйте на ній. Нічого не \
             змінено."
            .to_string(),
        AdminError::RegistrationNotConfirmed(_) => "ДПС відповіла, що касу не зареєстровано, і це \
             ще не підтверджено: до підтвердження ця дія недоступна. Служба перепитає ДПС сама; \
             повторіть дію після того. Нічого не змінено."
            .to_string(),
        AdminError::GoOnlineNotConfirmed(_) => "ДПС відповіла, що касу не зареєстровано, тож \
             повернутися онлайн поки не можна. Каса працює офлайн далі і повернеться сама, щойно ДПС \
             підтвердить реєстрацію. Запитати ДПС зараз — «Перевірити реєстрацію каси». Нічого не \
             змінено."
            .to_string(),
        AdminError::DeregistrationRefused { refusal, .. } => deregistration_refusal_text(refusal),
        AdminError::MonthLimitReached { .. } => "Місячний ліміт роботи офлайн (168 год) \
             вичерпано, і він діє: онлайн каса працює, а перейти в офлайн можна буде з \
             наступного місяця (на період воєнного / надзвичайного стану ліміт знімає \
             налаштування emergency_regime). Нічого не змінено."
            .to_string(),
        AdminError::ReservationFnMismatch { reservation_fn, .. } => {
            format!("Цей утриманий документ належить іншій касі ({reservation_fn}).")
        }
        AdminError::ResolutionRefused { .. } => "Рішення не прийнято: стан документа змінився \
             або рішення йому не підходить. Нічого не змінено. Оновіть сторінку."
            .to_string(),
        AdminError::ResolutionRefusedAcrossShifts { .. } => "На касі є зміна, закрита офлайн і \
             ще не доставлена, після якої відкрито наступну: скасувати решту документів тут не \
             можна. Оберіть «решту передати» або усуньте причину відмови і натисніть «Передати ще \
             раз»; якщо не допомогло — зверніться до підтримки. Нічого не змінено."
            .to_string(),
        AdminError::ResolutionRefusedByItsShift { .. } => "Це власний документ зміни (її \
             відкриття або Z-звіт), і повернути зміну до стану перед ним не можна: рішення «не \
             прийнято» тут недоступне, зверніться до підтримки. Нічого не змінено."
            .to_string(),
        AdminError::ResolutionRefusedOverSessionEnd { .. } => "Завершення офлайн-сесії не можна \
             записати як не прийняте: його можна лише доставити. Натисніть «Передати ще раз». \
             Нічого не змінено."
            .to_string(),
        AdminError::DeliverRestRefused {
            refusal: refusal @ DeliverRestRefused::DetachedShiftClose,
            ..
        } => format!(
            "{} {ONLY_SENT_AGAIN} Нічого не змінено.",
            deliver_rest_refusal_text(*refusal)
        ),
        AdminError::DeliverRestRefused { refusal, .. } => {
            format!("{} Нічого не змінено.", deliver_rest_refusal_text(*refusal))
        }
        AdminError::AcceptedNotConfirmed {
            tax_service_last: Some(last),
            typed,
            reading: Reading::This,
            ..
        } => format!(
            "Податкова має цей документ під №{last}, а не під №{typed}. Перевірте номер у кабінеті \
             платника. Нічого не змінено."
        ),
        AdminError::AcceptedNotConfirmed {
            tax_service_last: Some(last),
            typed,
            reading,
            ..
        } if last == typed => format!(
            "Під №{typed} податкова має інший документ, не цей. {} Перевірте номер у кабінеті \
             платника. Нічого не змінено.",
            glossary::tax_answer_said(*reading)
        ),
        AdminError::AcceptedNotConfirmed {
            tax_service_last: Some(last),
            ..
        } => format!(
            "Податкова не підтверджує цей номер: останній документ каси в неї — №{last}. Перевірте \
             номер у кабінеті платника."
        ),
        AdminError::AcceptedNotConfirmed {
            tax_service_last: None,
            reading,
            ..
        } => format!(
            "Податкова не підтверджує цей номер. {} Перевірте номер у кабінеті платника.",
            glossary::tax_answer_said(*reading)
        ),
        AdminError::AcceptedCheckUnavailable { reading, .. }
        | AdminError::RulingCheckUnavailable { reading, .. } => format!(
            "Рішення щодо документа спершу перевіряється в податковій. {} Спробуйте пізніше. \
             Нічого не змінено.",
            glossary::tax_answer_said(*reading)
        ),
        AdminError::RulingAnswerBehind { reading, .. } => format!(
            "Податкова відповіла, але її відповідь запізнюється: вона ще не показує документів \
             цієї каси, які вже прийняла. {} Спробуйте пізніше. Нічого не змінено.",
            glossary::tax_answer_said(*reading)
        ),
        AdminError::NotAcceptedButHeld {
            later: Some(later), ..
        } => format!(
            "Податкова має цей документ: останній у неї — пізніший документ каси, № {later}, \
             підписаний поверх цього. Рішення «не прийнято» тут неправильне, а номера цього \
             документа відповідь не показує. Зверніться до підтримки. Нічого не змінено."
        ),
        AdminError::NotAcceptedButHeld { number, .. } => format!(
            "Податкова має цей документ{} — рішення «не прийнято» тут неправильне. Виберіть \
             «прийнято» з цим номером. Нічого не змінено.",
            number
                .as_deref()
                .map(|n| format!(", №{n}"))
                .unwrap_or_default()
        ),
        AdminError::DocumentRecheckRefused { refusal, .. } => {
            format!("{} Нічого не змінено.", recheck_refusal_text(refusal))
        }
        AdminError::NotBlocked { observed_mode, .. } => {
            format!("Каса не заблокована (зараз: {}).", mode_word(observed_mode))
        }
        AdminError::BlockNotFromTipMismatch { .. } => "Касу заблоковано з іншої причини, ніж \
             розбіжність з останнім чеком у ДПС, — ця перевірка тут не допоможе."
            .to_string(),
        AdminError::NoSubmittedTip(_) => "У каси ще немає документа, прийнятого ДПС, — нема з \
             чим звіряти."
            .to_string(),
        AdminError::NoOperatorKey(_) => NO_KEY_TEXT.to_string(),
        AdminError::TipRecheckUnavailable { reason, .. }
            if reason == crate::services::reconciliation::tip_block::REASON_ANSWER_BEHIND =>
        {
            "ДПС відповіла, але назвала старіший документ чи запит кодів цієї каси, а не останній: \
             її відповідь запізнюється. Нічого не змінено — перевірте ще раз пізніше."
                .to_string()
        }
        AdminError::TipRecheckUnavailable { reason, .. }
            if reason == crate::services::reconciliation::tip_block::REASON_EMPTY_ANSWER =>
        {
            "ДПС відповіла, але не назвала жодного документа цієї каси, хоча раніше їх приймала: її \
             відповідь запізнюється. Нічого не змінено — перевірте ще раз пізніше."
                .to_string()
        }
        AdminError::TipRecheckUnavailable { reason, .. }
            if reason == crate::services::reconciliation::tip_block::REASON_UNDECIDED_DOCUMENT =>
        {
            "ДПС назвала документ цієї каси, що чекає рішення людини: спершу вирішіть щодо нього. \
             Нічого не змінено."
                .to_string()
        }
        AdminError::TipRecheckUnavailable { .. } => {
            "ДПС зараз недоступна. Нічого не змінено — спробуйте пізніше.".to_string()
        }
        AdminError::OfflineSurfaceNotReady => "Офлайн у цій збірці вимкнено.".to_string(),
        AdminError::NoOfflineCodes { .. } => "У каси немає офлайн-кодів, а без коду офлайн-сесія \
             не почнеться. Спершу запросіть коди («Запросити коди…»), тоді переходьте в офлайн. \
             Нічого не змінено."
            .to_string(),
        AdminError::DeliveryHeld { .. } => "Документ каси чекає на передачу до ДПС: каса \
             повернеться онлайн, коли його буде вирішено (сама, щойно ДПС відповість, або \
             «Передати ще раз» / рішення щодо документа). Нічого не змінено."
            .to_string(),
        AdminError::ReplenishRefusedDrainFirst(_) => "Спершу мають дійти до ДПС усі \
             офлайн-документи — тоді можна просити нові коди."
            .to_string(),
        AdminError::ReplenishFailed(_) => {
            "Отримати коди не вдалося — спробуйте пізніше.".to_string()
        }
        AdminError::AdoptRefused { refusal, .. } => adopt_refusal_text(refusal),
        AdminError::DeliveryResumeRefused { refusal, .. } => {
            format!("{} Нічого не змінено.", resume_refusal_text(refusal))
        }
        AdminError::DeliveryRetryRefused { refusal, .. } => retry_refusal_text(refusal),
        AdminError::AdoptNotAsked { not_asked, .. } => match not_asked.class {
            crate::services::reconciliation::adopt::NotAskedClass::RefusedByServer => {
                "ДПС відмовила відповідати: перевірте ключ касира і те, що каса зареєстрована в \
                 ДПС за цією адресою. Повторна спроба не допоможе. Нічого не змінено."
                    .to_string()
            }
            _ => "ДПС зараз недоступна. Нічого не змінено — спробуйте пізніше.".to_string(),
        },
        other => format!("Не виконано: {other}"),
    }
}

/// A resume carried out, in plain words.
fn resumed_text(r: &crate::services::reconciliation::delivery_resume::Resumed) -> String {
    // The one shift that is not returned but closed: the tax service never opened it.
    if r.shifts.iter().any(|shift| shift.to == "CLOSED") {
        return "Зміну закрито: її відкриття скасовано рішенням, і ДПС такої зміни не має. \
                Відкрийте зміну заново, коли каса повернеться онлайн."
            .to_string();
    }
    format!(
        "Передачу продовжено: зміни повернуто до стану перед зупинкою ({}); офлайн-документів \
         до передачі: {}.",
        r.shifts.len(),
        r.documents_to_deliver
    )
}

/// Why delivery was not resumed, in plain words — one sentence each.
fn resume_refusal_text(refusal: &ResumeRefused) -> String {
    match refusal {
        ResumeRefused::NothingToResume => {
            "Жодна зміна каси не чекає ручної звірки — продовжувати нічого.".to_string()
        }
        ResumeRefused::NotADrainStop { .. } => "Касу зупинено не під час передачі \
             офлайн-документів — тут передачу не продовжити, зверніться до підтримки."
            .to_string(),
        ResumeRefused::NodeMode { .. } => "Спершу ухваліть рішення щодо утриманого документа \
             (або зніміть блокування) — тоді передачу можна буде продовжити."
            .to_string(),
        ResumeRefused::DeliveryPending => {
            "Документ ще відправляється або чекає рішення — спершу завершіть його.".to_string()
        }
        ResumeRefused::DocumentNotDeliverable { lnd, doc_type, .. } => format!(
            "Документ № {lnd} ({}) у стані, з якого передачу не продовжити, — зверніться до \
             підтримки.",
            doc_word(doc_type)
        ),
        ResumeRefused::ShiftNotRestorable { .. } => "Стан зміни перед зупинкою не вдається \
             визначити з її документів — зверніться до підтримки."
            .to_string(),
        ResumeRefused::ShiftsDocumentCancelled {
            lnd,
            doc_type,
            way_out,
            ..
        } => format!(
            "Рішенням «не прийнято» скасовано і власний документ зміни — № {lnd} ({}): сама зміна \
             не повернеться. {}",
            doc_word(doc_type),
            match (way_out, doc_type.as_str()) {
                (WayOut::SeniorZ, _) => "Зміну закриє Z-звіт, проведений старшим касиром.",
                (WayOut::GatewayFirst, "SHIFT_OPEN") => {
                    "ДПС цієї зміни не відкривала: служба закриє її сама найближчим часом — тоді \
                     відкрийте зміну заново."
                }
                (WayOut::GatewayFirst, _) => {
                    "Служба ще завершує передачу цієї офлайн-сесії до ДПС. Коли каса повернеться \
                     онлайн, зміну закриє Z-звіт, проведений старшим касиром."
                }
                (WayOut::Support, _) => {
                    "Зверніться до підтримки: Z-звіт старшого касира тут зараз теж не пройде."
                }
            }
        ),
        ResumeRefused::StopEvidenceMismatch { .. } => "Запис журналу про зупинку не збігається \
             зі станом зміни — зверніться до підтримки."
            .to_string(),
        ResumeRefused::StopAlreadyResumed { .. } => "Після зупинки, яку показує журнал, передачу \
             вже продовжено — теперішній стан зміни має іншу причину, зверніться до підтримки."
            .to_string(),
    }
}

/// Why «Передати ще раз» did not send or did not accept, in plain words — one sentence each and
/// what to do.
fn retry_refusal_text(
    refusal: &crate::services::reconciliation::delivery_retry::RetryRefused,
) -> String {
    use crate::services::reconciliation::delivery_retry::RetryRefused as R;
    match refusal {
        R::NotADrainHold { .. } => {
            "Тут немає документа, який передають ще раз: офлайн-документа, на якому зупинилась \
             передача, або онлайн-документа (чека, відкриття зміни, Z-звіту, завершення \
             офлайн-сесії), відповідь на який загубилась. Щодо іншого утриманого документа \
             ухвалюють рішення. Нічого не надіслано."
                .to_string()
        }
        R::NodeMode { .. } => "Каса не в стопі через утриманий документ (заблоковану касу \
             перевіряють кнопкою «Перевірити в ДПС»). Нічого не надіслано."
            .to_string(),
        R::ClassNotRetried { .. } => "Відповідь податкової на цей документ не з тих, після яких \
             його передають ще раз (розбіжність ланцюжка підписів має своє рішення). Нічого не \
             надіслано."
            .to_string(),
        R::RestoredHold => "Стан каси відновлено під час запуску навколо цього документа — \
             зверніться до підтримки. Нічого не надіслано."
            .to_string(),
        R::ChainPositionUnknown { .. } => "Останній документ каси в податковій — не той, після \
             якого йде цей. Перевірте касу в кабінеті платника. Нічого не надіслано."
            .to_string(),
        R::RefusedAgain { code, text } => format!(
            "Податкова знову відмовила: {text}{}. Нічого не змінено.",
            code.map(|c| format!(" (код {c})")).unwrap_or_default()
        ),
        R::NotPermitted { .. } => "Документ не надіслано: збережений документ не збігається з \
             тим, що надсилався, або його немає — зверніться до підтримки."
            .to_string(),
        R::TaxServiceUnavailable { reading, .. } => format!(
            "{} Нічого не надіслано — спробуйте пізніше.",
            glossary::tax_answer_said(*reading)
        ),
        R::AnswerBehind { .. } => "Податкова відповіла, але її відповідь запізнюється: вона ще не \
             показує документів цієї каси, які вже прийняла. Нічого не надіслано — спробуйте \
             пізніше."
            .to_string(),
        R::TooSoon { wait_secs } => format!(
            "Попередня спроба ще може бути в дорозі до податкової. Зачекайте {wait_secs} с і \
             натисніть ще раз. Нічого не надіслано."
        ),
        R::NoAnswer { .. } => "Податкова не відповіла. Документ лишається утриманим; натисніть \
             ще раз пізніше — служба спершу запитає, чи дійшов він."
            .to_string(),
        R::CopyNotShown { .. } => "Податкова каже, що вже має цей документ, але її останній \
             документ — не він. Документ лишається утриманим; натисніть ще раз пізніше."
            .to_string(),
        R::NotStored { .. } => "Податкова прийняла документ, але записати це зараз не вдалося. \
             Натисніть ще раз — служба спершу запитає податкову."
            .to_string(),
        R::EndNotNow { .. } => "Касу зупинено, тож завершення офлайн-сесії зараз не передають. \
             Спершу зніміть зупинку. Нічого не надіслано."
            .to_string(),
        R::EndRefusedAgain { code } => format!(
            "Податкова знову відмовила завершити офлайн-сесію{}. Усуньте причину і натисніть ще \
             раз.",
            code.map(|c| format!(" (код {c})")).unwrap_or_default()
        ),
        R::EndNotSigned => "Ключ касира не підписав завершення офлайн-сесії. Нічого не надіслано. \
             Перевірте ключ касира і натисніть ще раз, коли він запрацює."
            .to_string(),
    }
}

/// Why the register was not adopted, in plain words.
pub(super) fn adopt_refusal_text(
    refusal: &crate::services::reconciliation::adopt::Refused,
) -> String {
    use crate::services::reconciliation::adopt::Refused as R;
    match refusal {
        R::OfflineBacklog { count, .. } => format!(
            "Офлайн-документи ще не дійшли до ДПС ({count}) — спершу поверніть касу онлайн і \
             дочекайтеся їх передачі."
        ),
        R::ManualReconciliation { count, .. } => {
            format!("Документи чекають ручної звірки ({count}) — спершу ухваліть рішення щодо них.")
        }
        R::NoDocumentOnServer { issued } => format!(
            "У ДПС немає жодного документа цієї каси, хоча шлюз їх видавав ({issued}) — \
             перевірте адресу ДПС (тестова чи робоча) і номер каси. Нічого не змінено."
        ),
        R::NodeMode { mode } if mode == "BLOCKED" => "Касу заблоковано з іншої причини, ніж \
             розбіжність з останнім документом у ДПС, — спершу усуньте її."
            .to_string(),
        R::ShiftOpenOnServer => "У ДПС відкрита зміна цієї каси. Закрийте зміну (Z-звіт) у \
             програмі, яка її відкрила, і натисніть ще раз. Нічого не змінено."
            .to_string(),
        R::OfflineSessionOnServer => "Інша програма не завершила офлайн-сесію цієї каси. Нехай \
             вона дошле свої офлайн-документи і завершить сесію, тоді натисніть ще раз. Нічого \
             не змінено."
            .to_string(),
        R::TipForeignRegister { .. } => "Останній документ у ДПС — не цієї каси або не цього \
             платника. Перевірте ключ касира, адресу ДПС і номер каси. Нічого не змінено."
            .to_string(),
        R::TipUnreadable { .. } => {
            "Останній документ каси в ДПС не вдалося прочитати. Нічого не змінено.".to_string()
        }
        R::LedgerHasIssuedDocuments { issued, .. } => format!(
            "Каса вже видала документи через цей шлюз ({issued}) — прийняти її можна лише дією \
             «{}» з підтвердженням.",
            glossary::READOPT_ACTION
        ),
        R::DocumentInFlight { .. } | R::DeliveryPending => "Є документ, який ще відправляється \
             або чекає рішення, — спершу завершіть його."
            .to_string(),
        R::OfflineSessionOpen { .. } => "Каса працює офлайн — спершу поверніть її онлайн і \
             дочекайтеся передачі офлайн-документів."
            .to_string(),
        R::ShiftOpen { .. } => "Зміна в шлюзі не закрита — спершу закрийте її.".to_string(),
        R::NodeMode { mode } => format!(
            "Зараз каса: {} — ця дія лише для каси онлайн.",
            mode_word(mode)
        ),
        R::NextZNumberTooLow { current, .. } => {
            format!("Номер Z-звіту не може бути меншим за поточний ({current}).")
        }
        R::NoNodeState => "Стан каси в шлюзі втрачено, а документи в ньому є — запустіть \
             службу: вона відновить стан із документів."
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::{ResetOutcome, ResolveOutcome};
    use crate::services::reconciliation::held_evidence_probe::{HeldEvidence, HeldVerdict};
    use crate::services::reconciliation::held_resolution::{HeldOutcome, HeldResolution};

    const GENERIC_HOLD: &str = "результат відправки потребує рішення людини";

    /// Each way a document comes to be held reads as its own sentence; anything else as the
    /// generic one.
    #[test]
    fn every_hold_class_reads_as_its_own_sentence() {
        let cases = [
            (
                Some("TransientRetry"),
                "відповідь ДПС загубилася — невідомо, чи ДПС прийняла документ",
            ),
            (Some("TerminalReject"), "ДПС відмовила в прийнятті"),
            (
                Some("MacRecovery"),
                "ДПС повідомила про розрив ланцюжка підписів",
            ),
            (
                Some("FnConfigError"),
                "ДПС повідомила про помилку реєстрації каси",
            ),
            (
                Some("OperatorEscalation"),
                "ДПС повернула відповідь, яку вирішує людина",
            ),
            (Some("SomethingNew"), GENERIC_HOLD),
            (None, GENERIC_HOLD),
        ];
        for (class, words) in cases {
            assert_eq!(hold_word(class, false), words, "{class:?}");
        }
        // bd `PRRO_GATE-6ax5` — "not registered" to a document of the drain waits by itself.
        let waits = hold_word(Some("FnConfigError"), true);
        assert!(waits.contains("служба передасть його сама"), "{waits}");
    }

    /// A known mode or document type reads in the operator's words; an unknown one as itself
    /// (never blank).
    #[test]
    fn modes_and_document_types_read_in_plain_words() {
        assert_eq!(mode_word("BLOCKED"), "заблоковано");
        assert_eq!(mode_word("STOP_MODE"), "стоп — потрібна людина");
        assert_eq!(mode_word("SOMETHING_NEW"), "SOMETHING_NEW");
        assert_eq!(doc_word("Z_REPORT"), "Z-звіт");
        assert_eq!(doc_word("SELL"), "продаж");
        assert_eq!(doc_word("SOMETHING_NEW"), "SOMETHING_NEW");
    }

    fn ruling(resolution: &str, reservation_id: &str, accepted: Option<&str>) -> ActionRequest {
        ActionRequest::ResolveOperatorPending {
            fiscal_number: "4000000001".into(),
            reservation_id: reservation_id.into(),
            resolution: resolution.into(),
            accepted_fiscal_number: accepted.map(str::to_string),
            mac_seed: None,
        }
    }

    /// A form the parser refuses: the missing fiscal number of an "accepted" ruling is asked
    /// for in plain words; every other fault — of an "accepted" ruling too — is shown as it is.
    #[test]
    fn a_refused_form_says_what_is_wrong() {
        const RES: &str = "01010101010101010101010101010101";
        let missing_number = ruling("accepted", RES, None);
        let msg = missing_number.parse().unwrap_err();
        assert_eq!(
            usage_text(&missing_number, &msg),
            "Вкажіть фіскальний номер, під яким ДПС прийняла документ."
        );
        let blank_number = ruling("accepted", RES, Some("  "));
        let msg = blank_number.parse().unwrap_err();
        assert_eq!(
            usage_text(&blank_number, &msg),
            "Вкажіть фіскальний номер, під яким ДПС прийняла документ."
        );
        // "accepted", but the fault is the reservation id.
        let bad_id = ruling("accepted", "zz", Some("123456"));
        let msg = bad_id.parse().unwrap_err();
        assert!(!msg.contains("accepted-fiscal-number"), "{msg}");
        assert_eq!(
            usage_text(&bad_id, &msg),
            format!("Дані форми неправильні: {msg}")
        );
        // Another resolution.
        let unknown = ruling("maybe", RES, None);
        let msg = unknown.parse().unwrap_err();
        assert_eq!(
            usage_text(&unknown, &msg),
            format!("Дані форми неправильні: {msg}")
        );
        // A message that names the field, from a ruling that is not "accepted".
        let other = ruling("not-accepted", RES, None);
        assert_eq!(
            usage_text(
                &other,
                "--accepted-fiscal-number is not for this resolution"
            ),
            "Дані форми неправильні: --accepted-fiscal-number is not for this resolution"
        );
    }

    fn held_checked(outcome: HeldOutcome) -> ActionOutcome {
        ActionOutcome::HeldChecked(CheckHeldOutcome::Ran {
            fiscal_number: "4000000001".into(),
            resolution: HeldResolution {
                evidence: HeldEvidence {
                    reservation_id_hex: "01".repeat(16),
                    lnd: 17,
                    verdict: HeldVerdict::PeerHasNoChecks,
                },
                outcome,
                wire_attempts: 2,
                last_resend_verdict: Some("Unanswered".into()),
                last_chk_not_asked: false,
            },
        })
    }

    /// `check-held`: an accepted document is reported as accepted, with its fiscal number and
    /// state; any other answer leaves the decision to the operator.
    #[test]
    fn a_held_check_reports_acceptance_only_when_accepted() {
        let (tone, text) = outcome_text(&held_checked(HeldOutcome::Accepted {
            server_fiscal_no: "123456".into(),
            document_state: "ACK".into(),
        }));
        assert_eq!(tone, Tone::Ok);
        assert_eq!(
            text,
            "ДПС прийняла документ № 17: фіскальний номер 123456; стан документа — ACK."
        );
        let (tone, text) = outcome_text(&held_checked(HeldOutcome::NotEligible { why: "x" }));
        assert_eq!(tone, Tone::Warn);
        assert!(
            text.starts_with("Підтвердження, що ДПС прийняла документ № 17, немає"),
            "{text}"
        );
        assert!(
            text.ends_with("Спроб відправки: 2 з 3; остання повторна відправка: Unanswered."),
            "the hold shows its attempts and the last resend's verdict: {text}"
        );
    }

    /// A receipt the tax service refused behind this register's own code request: not registered,
    /// to be rung again — never "the hold stays, the decision is yours".
    #[test]
    fn a_receipt_refused_behind_our_own_request_is_to_be_rung_again() {
        use crate::services::reconciliation::held_resolution::HeldRefusal;
        let outcome = held_checked(HeldOutcome::Refused {
            refusal: HeldRefusal::BehindOwnRequest,
        });
        let (tone, text) = outcome_text(&outcome);
        assert_eq!(tone, Tone::Warn);
        assert!(
            text.starts_with("ДПС не зареєструвала документ № 17")
                && text.ends_with("пробийте чек ще раз."),
            "{text}"
        );
        let command = operator_actions::report("check-held", &Ok(outcome));
        assert_eq!(command.exit_code, 0);
        let said = command.stdout.join("\n");
        assert!(
            said.starts_with("ADMIN_CHECK_HELD REFUSED fiscal_number=4000000001 lnd=17")
                && said.contains("make the receipt again"),
            "{said}"
        );
    }

    /// CODES-4 (a): the document is held behind this register's own code request, its answer lost —
    /// the page and the command say what it is and what to do; over a granted request, or any other
    /// answer, neither does.
    #[test]
    fn a_document_held_behind_our_own_lost_request_names_the_ruling() {
        use crate::services::reconciliation::held_resolution::KeepReason;
        use crate::services::reconciliation::tax_answer::{Reading, RequestState};
        let said = |state| {
            let outcome = held_checked(HeldOutcome::Kept(KeepReason::AnotherOfOurs {
                actual_id: "77".into(),
                reading: Reading::OwnRequest { state },
            }));
            let page = outcome_text(&outcome).1;
            let command = operator_actions::report("check-held", &Ok(outcome)).stdout;
            (page, command.join("\n"))
        };
        let (page, command) = said(RequestState::Outstanding);
        assert!(
            page.contains("запит офлайн-кодів цієї каси, відповідь на який загубилась")
                && page.contains("Ухваліть рішення «не прийнято»"),
            "{page}"
        );
        assert!(
            command.contains("this register's own request for offline codes")
                && command.contains("rule it \"not accepted\""),
            "{command}"
        );
        let (page, command) = said(RequestState::Granted);
        assert!(!page.contains("Ухваліть рішення «не прийнято»"), "{page}");
        assert!(!command.contains("rule it \"not accepted\""), "{command}");
    }

    fn resolved(cancelled_cohort_count: usize) -> ActionOutcome {
        ActionOutcome::PendingResolved(ResolveOutcome {
            fiscal_number: "4000000001".into(),
            reservation_id_hex: "01".repeat(16),
            applied: true,
            mode_target: "ONLINE",
            seed_advanced: false,
            server_fiscal_no: None,
            cancelled_cohort_count,
            kept_tail_count: 0,
            orphaned_shift_escalated: false,
            document_state_after: None,
            delivery_resume: None,
        })
    }

    /// A ruling's report names the cancelled offline documents only when there are some.
    #[test]
    fn a_ruling_names_cancelled_documents_only_when_there_are_some() {
        let (_, none) = outcome_text(&resolved(0));
        assert_eq!(none, "Рішення записано. Каса тепер: онлайн.");
        let (_, one) = outcome_text(&resolved(1));
        assert!(
            one.contains(
                "Скасовано наступних офлайн-документів: 1 — покупцям їх треба пробити ще раз онлайн."
            ),
            "{one}"
        );
        let (_, three) = outcome_text(&resolved(3));
        assert!(
            three.contains("Скасовано наступних офлайн-документів: 3"),
            "{three}"
        );
    }

    /// Design "a new shift during a long outage", slice 3: a "not accepted offline" ruling refused
    /// because of a shift closed offline before the current one reads in plain words — the fact
    /// and what to do — and leaves the exit code of every refused ruling (65).
    #[test]
    fn a_not_accepted_offline_ruling_refused_across_shifts_says_so_in_plain_words() {
        let refused = AdminError::ResolutionRefusedAcrossShifts {
            fiscal_number: "4000000001".into(),
            reason: "a not-accepted-offline ruling is refused".into(),
        };
        assert_eq!(
            refusal_text(&refused),
            "На касі є зміна, закрита офлайн і ще не доставлена, після якої відкрито наступну: \
             скасувати решту документів тут не можна. Оберіть «решту передати» або усуньте причину \
             відмови і натисніть «Передати ще раз»; якщо не допомогло — зверніться до підтримки. \
             Нічого не змінено."
        );
        assert_eq!(refused.exit_code(), 65);
        assert_eq!(
            refused.exit_code(),
            AdminError::ResolutionRefused {
                fiscal_number: "4000000001".into(),
                reason: "x".into(),
            }
            .exit_code(),
            "carried as every refused ruling is"
        );
    }

    /// A recheck of a block the tax service answered with an older document of ours: the page does
    /// not say the tax service is unavailable; any other reason reads as before.
    #[test]
    fn a_recheck_answered_with_an_older_document_does_not_say_unavailable() {
        let text = |reason: &str| {
            refusal_text(&AdminError::TipRecheckUnavailable {
                fiscal_number: "4000000001".into(),
                reason: reason.into(),
            })
        };
        assert_eq!(
            text(crate::services::reconciliation::tip_block::REASON_ANSWER_BEHIND),
            "ДПС відповіла, але назвала старіший документ чи запит кодів цієї каси, а не останній: \
             її відповідь запізнюється. Нічого не змінено — перевірте ще раз пізніше."
        );
        assert_eq!(
            text(crate::services::reconciliation::tip_block::REASON_EMPTY_ANSWER),
            "ДПС відповіла, але не назвала жодного документа цієї каси, хоча раніше їх приймала: \
             її відповідь запізнюється. Нічого не змінено — перевірте ще раз пізніше."
        );
        assert_eq!(
            text(crate::services::reconciliation::tip_block::REASON_UNDECIDED_DOCUMENT),
            "ДПС назвала документ цієї каси, що чекає рішення людини: спершу вирішіть щодо нього. \
             Нічого не змінено."
        );
        assert_eq!(
            text("connection refused"),
            "ДПС зараз недоступна. Нічого не змінено — спробуйте пізніше."
        );
    }

    /// A register that does not return by itself after a "not accepted" ruling: the page names the
    /// shift's document and the way out, or that there is none.
    #[test]
    fn a_shift_whose_own_document_was_cancelled_reads_in_plain_words() {
        let text = |doc_type: &str, way_out| {
            resume_refusal_text(&ResumeRefused::ShiftsDocumentCancelled {
                shift_id: "ef".into(),
                lnd: 9,
                doc_type: doc_type.into(),
                way_out,
            })
        };
        let exit = text("Z_REPORT", WayOut::SeniorZ);
        assert!(exit.contains("№ 9"), "{exit}");
        assert!(
            exit.ends_with("Зміну закриє Z-звіт, проведений старшим касиром."),
            "{exit}"
        );
        let first = text("Z_REPORT", WayOut::GatewayFirst);
        assert!(
            first.contains("ще завершує передачу") && first.contains("старшим касиром"),
            "{first}"
        );
        let first = text("SHIFT_OPEN", WayOut::GatewayFirst);
        assert!(first.contains("служба закриє її сама"), "{first}");
        for no_exit in [
            text("Z_REPORT", WayOut::Support),
            text("SHIFT_OPEN", WayOut::Support),
        ] {
            assert!(no_exit.contains("Зверніться до підтримки"), "{no_exit}");
        }
        let refused = AdminError::ResolutionRefusedByItsShift {
            fiscal_number: "4000000001".into(),
            reason: "x".into(),
        };
        assert!(refusal_text(&refused).contains("власний документ зміни"));
        assert_eq!(refused.exit_code(), 65);
    }

    /// A "not accepted" ruling on the held END of the session being delivered: the page says it is
    /// settled only by its delivery and which button does that; the exit code of every refused
    /// ruling (65).
    #[test]
    fn a_not_accepted_ruling_on_a_held_session_end_says_so_in_plain_words() {
        let refused = AdminError::ResolutionRefusedOverSessionEnd {
            fiscal_number: "4000000001".into(),
            reason: "SESSION_END_ONLY_DELIVERED".into(),
        };
        assert_eq!(
            refusal_text(&refused),
            "Завершення офлайн-сесії не можна записати як не прийняте: його можна лише доставити. \
             Натисніть «Передати ще раз». Нічого не змінено."
        );
        assert_eq!(refused.exit_code(), 65);
    }

    fn readopted(block_lifted: bool, dropped: i64) -> ActionOutcome {
        use crate::services::reconciliation::adopt::{Adopted, DroppedCodes, History};
        ActionOutcome::RegisterAdopted(AdoptRegisterOutcome::Adopted {
            fiscal_number: "4000000001".into(),
            adopted: Adopted {
                dps_last_chk_id: "WC-9".into(),
                adopted_seed: [1; 32],
                previous_seed: Some([2; 32]),
                tip_kind: "Z(NO=41)".into(),
                witness_written: true,
                z_before: 3,
                z_after: 42,
                z_source: "tip_document",
                taxpayer_differs: None,
                history: Some(History {
                    issued: 5,
                    our_last_delivered: Some("GW-1".into()),
                    tax_service_last: Some("WC-9".into()),
                }),
                block_lifted,
                offline_codes_dropped: Some(DroppedCodes {
                    count: dropped,
                    first: Some("C-1".into()),
                    last: Some("C-98".into()),
                }),
            },
            codes_after: None,
        })
    }

    /// A re-adoption reads as such, and says the block is lifted only when it was.
    #[test]
    fn a_readoption_says_the_block_is_lifted_only_when_it_was() {
        let (tone, lifted) = outcome_text(&readopted(true, 0));
        assert_eq!(tone, Tone::Ok);
        assert_eq!(
            lifted,
            "Касу прийнято заново: ланцюжок підписів продовжено від останнього документа в ДПС \
             (WC-9). Номер наступного Z-звіту: 42. Блокування знято. Історія документів у шлюзі \
             збережена. Тепер можна відкривати зміну."
        );
        let (_, online) = outcome_text(&readopted(false, 0));
        assert_eq!(
            online,
            "Касу прийнято заново: ланцюжок підписів продовжено від останнього документа в ДПС \
             (WC-9). Номер наступного Z-звіту: 42. Історія документів у шлюзі збережена. Тепер \
             можна відкривати зміну."
        );
    }

    /// The dropped offline codes are named, with the step that refills the pool, only when
    /// there were some.
    #[test]
    fn a_readoption_names_the_dropped_offline_codes() {
        let (_, text) = outcome_text(&readopted(true, 98));
        assert!(
            text.ends_with(
                "Тепер можна відкривати зміну. Невикористані офлайн-коди (98) вилучено — інша \
                 програма могла отримати ті самі: запросіть нові («Запросити офлайн-коди»)."
            ),
            "{text}"
        );
        assert_eq!(codes_text(None, None), "");
    }

    /// The codes after an adoption, the page's words and the command line's: how many came, asked
    /// and not answered yet, or not asked and why — with codes dropped and without. Nobody asked
    /// (the setting off): as with the service stopped.
    #[test]
    fn the_codes_after_an_adoption_are_told_as_they_happened() {
        use crate::operator_actions::codes_after_adoption_words;
        use crate::services::offline_sync::auto_replenish::{Failure, Outcome, Why};
        use crate::services::reconciliation::adopt::DroppedCodes;
        let dropped = DroppedCodes {
            count: 98,
            first: Some("C-1".into()),
            last: Some("C-98".into()),
        };
        let words = |dropped: Option<&DroppedCodes>, after: Outcome| {
            let words = codes_after_adoption_words(dropped, Some(&after)).expect("said");
            (words.command_line, words.page)
        };
        assert_eq!(
            words(Some(&dropped), Outcome::Granted { inserted: 500 }),
            (
                "98 unused offline codes dropped (first C-1, last C-98) — the other program may \
                 hold the same ones; new codes received: 500"
                    .to_string(),
                "Невикористані офлайн-коди (98) вилучено — інша програма могла отримати ті самі: \
                 отримано нових: 500."
                    .to_string()
            )
        );
        for (after, en, uk) in [
            (
                Outcome::Granted { inserted: 500 },
                "offline codes: new codes received: 500",
                "Офлайн-коди: отримано нових: 500.",
            ),
            (
                Outcome::Failed(Failure::Ambiguous),
                "the tax service's answer has not come yet",
                "відповіді ДПС ще немає",
            ),
            (
                Outcome::Failed(Failure::Refused),
                "the tax service refused; request them: prro admin request-offline-codes",
                "ДПС відмовила — запросіть їх («Запросити офлайн-коди»).",
            ),
            (
                Outcome::Failed(Failure::ForkSuspected),
                "until a later document is accepted",
                "доки ДПС не прийме наступний документ.",
            ),
            (
                Outcome::Failed(Failure::Local),
                "the request could not be made",
                "запит зробити не вдалося",
            ),
            (
                Outcome::NotAsked(Why::EnoughCodes),
                "the register has enough",
                "у каси їх достатньо.",
            ),
            (
                Outcome::NotAsked(Why::RegisterOfflineDisabled),
                "offline work is off for the register",
                "офлайн-роботу для каси вимкнено.",
            ),
            (
                Outcome::NotAsked(Why::PendingClear),
                "an earlier request is not known yet",
                "чим закінчився попередній запит, ще не відомо.",
            ),
            (
                Outcome::NotAsked(Why::RegistrationNotConfirmed),
                "the register is not registered",
                "касу не зареєстровано",
            ),
            (
                Outcome::NotAsked(Why::DocumentInFlight),
                "the register was busy",
                "каса була зайнята",
            ),
            (
                Outcome::NotAsked(Why::BatchNotAboveThreshold),
                "above the register's minimum",
                "мінімум каси.",
            ),
            (
                Outcome::Unreachable,
                "no connection to the tax service",
                "немає зв'язку з ДПС",
            ),
        ] {
            let said = words(None, after.clone());
            assert!(said.0.contains(en), "{after:?}: {}", said.0);
            assert!(said.1.contains(uk), "{after:?}: {}", said.1);
        }
        let off = Outcome::NotAsked(Why::Disabled);
        assert_eq!(
            codes_text(Some(&dropped), Some(&off)),
            codes_text(Some(&dropped), None)
        );
        assert!(
            codes_text(Some(&dropped), None).ends_with("запросіть нові («Запросити офлайн-коди»).")
        );
        assert_eq!(codes_text(None, Some(&off)), "");
    }

    /// The mode a register is left in reads in plain words in the report.
    #[test]
    fn a_reset_reports_the_mode_in_plain_words() {
        let (tone, text) = outcome_text(&ActionOutcome::StopModeReset(ResetOutcome {
            fiscal_number: "4000000001".into(),
            docs_reset_count: 2,
            mode_after: "GOING_ONLINE",
        }));
        assert_eq!(tone, Tone::Ok);
        assert_eq!(
            text,
            "Стоп знято. Каса тепер: повертається онлайн. Лічильник утримань скинуто в \
             документах: 2."
        );
    }

    /// An adoption refused for the register's mode: BLOCKED (for a reason other than the tip
    /// check) reads as that block; any other mode is named in plain words.
    #[test]
    fn an_adoption_refused_for_the_mode_names_the_block_or_the_mode() {
        use crate::services::reconciliation::adopt::Refused;
        let text = |mode: &str| {
            adopt_refusal_text(&Refused::NodeMode {
                mode: mode.to_string(),
            })
        };
        assert_eq!(
            text("BLOCKED"),
            "Касу заблоковано з іншої причини, ніж розбіжність з останнім документом у ДПС, — \
             спершу усуньте її."
        );
        for mode in ["STOP_MODE", "OFFLINE"] {
            assert_eq!(
                text(mode),
                format!(
                    "Зараз каса: {} — ця дія лише для каси онлайн.",
                    mode_word(mode)
                ),
                "{mode}"
            );
        }
    }

    /// The re-adoption's confirmation names the unused offline codes it drops — and says
    /// nothing of codes when there are none (the boundary, 0).
    #[test]
    fn the_readopt_confirmation_names_the_codes_only_when_there_are_some() {
        use crate::services::reconciliation::adopt::{History, Readoption};
        let readoption = |unused_codes: i64| Readoption {
            history: History {
                issued: 3,
                our_last_delivered: Some("GW-3".into()),
                tax_service_last: Some("WC-9".into()),
            },
            unmet: None,
            unused_codes,
        };
        let none = readopt_confirm_text(Some(&readoption(0)), "Z.");
        assert!(!none.contains("офлайн-коди"), "{none}");
        let one = readopt_confirm_text(Some(&readoption(1)), "Z.");
        assert!(
            one.contains("Невикористані офлайн-коди каси (1) буде вилучено"),
            "{one}"
        );
    }

    /// The check before deregistration in plain words: a refusal by the tax service is not "try
    /// later"; each mode names its own way out; the offline notices name only what is missing.
    #[test]
    fn the_check_before_deregistration_says_what_to_do_in_plain_words() {
        use crate::services::reconciliation::adopt::{NotAsked, NotAskedClass};
        use crate::services::reconciliation::deregistration_check::Blocker;
        let asked = |class| NotAsked {
            question: "statusRro",
            class,
            error: "e".into(),
        };
        assert_eq!(
            dereg_not_asked_text(&asked(NotAskedClass::Transport)),
            "ДПС зараз недоступна — спробуйте пізніше."
        );
        let refused = dereg_not_asked_text(&asked(NotAskedClass::RefusedByServer));
        assert!(
            refused.starts_with("ДПС відмовила відповідати"),
            "{refused}"
        );
        assert!(!refused.contains("спробуйте пізніше"), "{refused}");

        let mode = |mode: &str| {
            dereg_blocker_text(&Blocker::NodeMode {
                mode: mode.to_string(),
            })
        };
        for (m, way_out) in [
            ("STOP_MODE", "спершу усуньте причину і зніміть стоп"),
            ("BLOCKED", "спершу зніміть блокування"),
            (
                "OFFLINE",
                "поверніть касу онлайн і дочекайтеся передачі офлайн-документів",
            ),
            (
                "GOING_OFFLINE",
                "поверніть касу онлайн і дочекайтеся передачі офлайн-документів",
            ),
            (
                "GOING_ONLINE",
                "дочекайтеся, поки служба дошле офлайн-документи",
            ),
            ("CRYPTO_DEGRADED", "спершу поверніть касу в режим онлайн"),
        ] {
            assert_eq!(
                mode(m),
                format!("зараз: {} — {way_out}", mode_word(m)),
                "{m}"
            );
        }

        let notices = |undelivered: i64, without_end: i64| {
            dereg_blocker_text(&Blocker::OfflineNotices {
                undelivered,
                first_lnd: Some(4),
                without_end,
            })
        };
        assert_eq!(
            notices(2, 0),
            "не доставлено повідомлень про початок чи завершення офлайну: 2 — спершу мають дійти \
             всі повідомлення про офлайн"
        );
        assert_eq!(
            notices(2, 1),
            "не доставлено повідомлень про початок чи завершення офлайну: 2; офлайн-сесій, про \
             завершення яких ДПС не отримала повідомлення: 1 — спершу мають дійти всі \
             повідомлення про офлайн"
        );
    }
}
