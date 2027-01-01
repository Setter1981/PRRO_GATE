//! "Not accepted — deliver the rest" (`NotAcceptedOfflineDeliverRest`, the command line's
//! `not-accepted-offline-deliver-rest`): the tax service does not have the held offline document, the
//! receipts behind it are NOT cancelled. The ruling takes the document out of the chain and leaves
//! the rest as printed; the drain re-chains them onto what the tax service last took and delivers
//! them. The other ruling, "cancel the rest" (`not-accepted-offline`), is as it was.
//!
//! Real doors only: the ingress and the write path, the supervisor's drain and probe ticks, the
//! admin page's action runner, a stub tax service that checks the `<MAC>` chain by the bytes it
//! holds (`tests/drain_stop_common`). Made-up names; the ledger oracle after every step.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use drain_stop_common::*;
use prro::db::invariant_scan::{assert_clean as clean, scan, Violation};
use prro::db::repositories::delivery_reservation::OperatorResolution;
use prro::db::repositories::fiscal_documents::delivered_chain_tip_unsigned_xml_sha256;
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::supervisor::{drain_tick_for_testing, probe_tick_for_testing};
use prro::services::write_path::stage_sign::SigningContext;
use serde_json::{json, Value};
use sqlx::{Row, SqlitePool};

const DELIVER_REST: &str = "not-accepted-offline-deliver-rest";
const CANCEL_REST: &str = "not-accepted-offline";
const RECHAINED: &str = "OFFLINE_TAIL_RECHAINED";
const REFUSED: &str = "OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED";
const COMPLETION: &str = "OPERATOR_COMPLETION";
const OLA: &str = "OFFLINE_LOCAL_ACK";

// ─── the ledger as stored ───────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
struct Doc {
    id: String,
    lnd: i64,
    doc_type: String,
    state: String,
    previous: String,
    own: String,
    superseded: bool,
    payload: String,
    xml: Vec<u8>,
    signed: Vec<u8>,
}

/// Every document with its files, in `lnd` order; a hash that is not there is an empty string.
async fn docs(pool: &SqlitePool) -> Vec<Doc> {
    sqlx::query(
        "SELECT lower(hex(fd.document_id)) AS id, fd.lnd, fd.doc_type, fd.state, fd.payload_json, \
                lower(hex(COALESCE(fd.previous_hash, x''))) AS previous, \
                lower(hex(COALESCE(fd.unsigned_xml_sha256, x''))) AS own, \
                fd.chain_superseded_at IS NOT NULL AS superseded, \
                COALESCE((SELECT content FROM document_files f \
                  WHERE f.document_id = fd.document_id AND f.kind = 'PAYLOAD_XML'), x'') AS xml, \
                COALESCE((SELECT content FROM document_files f \
                  WHERE f.document_id = fd.document_id AND f.kind = 'SIGNED_XML'), x'') AS signed \
         FROM fiscal_documents fd WHERE fd.fiscal_number = ? ORDER BY fd.lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|r| Doc {
        id: r.get("id"),
        lnd: r.get("lnd"),
        doc_type: r.get("doc_type"),
        state: r.get("state"),
        previous: r.get("previous"),
        own: r.get("own"),
        superseded: r.get("superseded"),
        payload: r.get("payload_json"),
        xml: r.get("xml"),
        signed: r.get("signed"),
    })
    .collect()
}

fn states(docs: &[Doc]) -> Vec<&str> {
    docs.iter().map(|d| d.state.as_str()).collect()
}

async fn seed(pool: &SqlitePool) -> String {
    sqlx::query_scalar(
        "SELECT lower(hex(COALESCE(last_known_unsigned_xml_sha256, x''))) FROM node_state \
         WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The delivered chain tip, as the start's guard reads it.
async fn delivered(pool: &SqlitePool) -> String {
    delivered_chain_tip_unsigned_xml_sha256(pool, FN)
        .await
        .unwrap()
        .unwrap_or_default()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The one row of `event`.
async fn the_row(pool: &SqlitePool, event: &str) -> Value {
    let mut rows = audit_rows(pool, event).await;
    assert_eq!(rows.len(), 1, "{event}: {rows:?}");
    rows.remove(0).1
}

// ─── the steps ──────────────────────────────────────────────────────────────────────────────────

/// A shift of `cashier` opened online, the link lost, `sales` offline sales `sale-1…`; the link back.
/// The documents: the opening, the session's BEGIN, the sales — `docs[1 + n]` is `sale-n`.
async fn backlog(g: &Gateway, cashier: &str, sales: usize) {
    g.tax.check_the_chain();
    issue_online(g, cashier, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(g, 10).await;
    for i in 1..=sales {
        issue(g, cashier, "SELL", &format!("sale-{i}"), CASH_SALE).await;
    }
    link_back(g).await;
}

/// The drain's send number `ahead` (0 — the session's BEGIN) fails, refused or lost on its way: the
/// document is held, the register stopped.
async fn held(g: &Gateway, ahead: usize, refused: bool) {
    match refused {
        true => g.tax.reject_send_with(ahead, -5),
        false => g.tax.drop_send_in(ahead),
    }
    stop(g).await;
    clean(g.app.db()).await;
}

/// The ruling `resolution` on the held document, pressed on the page.
async fn rule_with(g: &Gateway, resolution: &str, mac_seed: Option<String>) -> ActionReport {
    let_the_window_pass(g.app.db()).await;
    let action = ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: pending_reservation_hex(g.app.db()).await,
        resolution: resolution.into(),
        accepted_fiscal_number: None,
        mac_seed,
    };
    let command = action.command();
    let result = runner(g)
        .run_in_service(action.parse().unwrap(), Entry::AdminPage)
        .await;
    let report = operator_actions::report(command, &result);
    eprintln!("TRACE {resolution}: {report:?}");
    report
}

async fn ruled(g: &Gateway, resolution: &str) -> ActionReport {
    let report = rule_with(g, resolution, None).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(node_mode(g.app.db()).await, "GOING_ONLINE");
    clean(g.app.db()).await;
    report
}

/// What the ruling prints of the documents it kept.
fn kept_line(report: &ActionReport) -> Option<&String> {
    report
        .stdout
        .iter()
        .find(|line| line.contains("ADMIN_RESOLVE_OPERATOR_PENDING KEPT"))
}

/// A minute passes for the drain's back-off, then one scheduled pass of the supervisor's drain.
async fn next_drain(g: &Gateway) {
    let minute = Duration::from_secs(60);
    g.app.advance_drain_backoff_for_testing(FN, minute).await;
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// Every document of `before` from `from` on was delivered: re-chained onto `onto` (only the hash in
/// `<MAC>` differs), the printed bytes never sent; the session's END closes it, the register `ONLINE`.
async fn delivered_onto(g: &Gateway, before: &[Doc], from: usize, onto: &str) {
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, ["CLOSED"]);
    let after = docs(pool).await;
    let sent = g.tax.envelopes.lock().unwrap().clone();
    let mut previous = onto.to_string();
    for (old, new) in before.iter().zip(&after).skip(from) {
        assert_eq!((&new.id, new.state.as_str()), (&old.id, "ACK"));
        assert_eq!(new.previous, previous, "document {}", old.lnd);
        assert_only_the_mac_differs(old, new);
        assert!(sent.iter().any(|e| e.check_sign == new.signed));
        assert!(!sent.iter().any(|e| e.check_sign == old.signed));
        previous = new.own.clone();
    }
    let end = after.last().unwrap();
    assert_eq!(end.doc_type, "OFFLINE_SESSION_END");
    assert_eq!((end.state.as_str(), &end.previous), ("ACK", &previous));
    assert_eq!(seed(pool).await, end.own);
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

fn assert_only_the_mac_differs(old: &Doc, new: &Doc) {
    assert_eq!(new.payload, old.payload, "the payload as printed");
    assert_eq!(mac_of(&new.xml), new.previous);
    let printed = String::from_utf8_lossy(&old.xml).to_lowercase();
    let now = String::from_utf8_lossy(&new.xml).to_lowercase();
    assert_eq!(now, printed.replace(&old.previous, &new.previous));
}

/// The register sells online and closes the shift.
async fn works(g: &Gateway, cashier: &str) {
    issue_online(g, cashier, "SELL", "online-after", CASH_SALE).await;
    issue_online(g, cashier, "Z_REPORT", "online-z", NO_GOODS).await;
    clean(g.app.db()).await;
}

/// The maintenance page of the register, its HTML.
async fn page(g: &Gateway) -> String {
    use admin_ui_common::{get, send};
    let router = admin_router(g, runner(g));
    let (cookie, _csrf) = operator_actions_common::sign_in(&router).await;
    let r = send(
        &router,
        get(&format!("/kasa/{FN}/obsluhovuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200);
    r.body
}

// ─── c1, c2: the two rulings ────────────────────────────────────────────────────────────────────

/// c1. The second of four sales is held — refused, or its answer lost. "Deliver the rest": the held
/// document alone goes to a person; the two behind it keep their bytes, the seed stays on the last.
/// The next drain re-chains and delivers them in one run, and the register is back to work.
#[tokio::test]
async fn c1_deliver_the_rest_keeps_the_receipts_and_the_drain_delivers_them() {
    for refused in [true, false] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        backlog(&g, CASHIER_A, 4).await;
        held(&g, 2, refused).await;
        let before = docs(pool).await;

        let report = ruled(&g, DELIVER_REST).await;

        assert!(kept_line(&report).unwrap().contains("documents=2"));
        let after = docs(pool).await;
        assert_eq!(
            states(&after),
            ["ACK", "ACK", "ACK", RMR, OLA, OLA],
            "refused={refused}"
        );
        assert!(after[3].superseded);
        assert_eq!(after[4..], before[4..], "kept as printed");
        assert_eq!(seed(pool).await, before[5].own, "the seed on the last one");
        assert_eq!(delivered(pool).await, before[2].own);
        let row = the_row(pool, COMPLETION).await;
        assert_eq!(row["resolution"], "NotAcceptedOfflineDeliverRest");
        assert_eq!(
            row["kept_tail"],
            json!([
                { "doc": before[4].id, "lnd": before[4].lnd, "doc_type": "SELL" },
                { "doc": before[5].id, "lnd": before[5].lnd, "doc_type": "SELL" },
            ])
        );
        assert_eq!(row["cancelled_cohort"], json!([]));
        assert_eq!(row["rewound_seed"], Value::Null);
        assert_eq!(row["z_carries_ruled_out"], json!([]));

        next_drain(&g).await;

        delivered_onto(&g, &before, 4, &before[2].own).await;
        let row = the_row(pool, RECHAINED).await;
        assert_eq!(row["cause"], "ruling_not_accepted");
        assert_eq!(
            row["ruled_out_documents"],
            json!([{ "document_id": before[3].id, "lnd": before[3].lnd }])
        );
        assert_eq!(docs(pool).await[3].state, RMR, "still a person's");
        works(&g, CASHIER_A).await;
    }
}

/// c2. The same register, "cancel the rest": as it always was — the two behind cancelled, the seed
/// rewound, not a word of the new ruling in its journal row or on the command line.
#[tokio::test]
async fn c2_cancel_the_rest_is_as_it_was() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    backlog(&g, CASHIER_A, 4).await;
    held(&g, 2, true).await;
    let before = docs(pool).await;

    let report = ruled(&g, CANCEL_REST).await;

    assert_eq!(kept_line(&report), None);
    let after = docs(pool).await;
    let cancelled = "CANCELLED";
    assert_eq!(
        states(&after),
        ["ACK", "ACK", "ACK", RMR, cancelled, cancelled]
    );
    assert_eq!(seed(pool).await, before[2].own);
    let row = the_row(pool, COMPLETION).await;
    assert_eq!(row["resolution"], "NotAcceptedOffline");
    assert_eq!(row["cancelled_cohort"].as_array().unwrap().len(), 2);
    assert_eq!(row["rewound_seed"], before[2].own);
    assert!(row.get("kept_tail").is_none() && row.get("z_carries_ruled_out").is_none());
    next_drain(&g).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert!(audit_rows(pool, RECHAINED).await.is_empty());
    works(&g, CASHIER_A).await;
}

// ─── c3: where the rest cannot be delivered ─────────────────────────────────────────────────────

/// "Deliver the rest" is refused with `named` in the message; not a row of the ledger changed.
async fn refused_by_name(g: &Gateway, named: &str) {
    let pool = g.app.db();
    let before = (ledger(pool).await, docs(pool).await);
    let report = rule_with(g, DELIVER_REST, None).await;
    assert_eq!(report.exit_code, 65, "{report:?}");
    assert!(report.stderr.join("\n").contains(named), "{report:?}");
    assert_eq!((ledger(pool).await, docs(pool).await), before);
    assert!(audit_rows(pool, COMPLETION).await.is_empty());
    clean(pool).await;
}

const PAGE_DELIVER: &str = "Не прийнято ДПС — решту передати…";
const PAGE_CANCEL: &str = "Не прийнято ДПС — решту скасувати…";
const PAGE_PLAIN: &str = "Не прийнято ДПС…";

/// c3. The session's BEGIN held: only "cancel the rest" — on the page too, with the reason.
#[tokio::test]
async fn c3_the_sessions_begin_only_with_the_rest_cancelled() {
    let g = gateway(Seam::Closed).await;
    backlog(&g, CASHIER_A, 2).await;
    held(&g, 0, true).await;
    refused_by_name(&g, "DELIVER_REST_OVER_SESSION_BEGIN").await;
    let html = page(&g).await;
    assert!(html.contains(PAGE_CANCEL) && !html.contains(PAGE_DELIVER));
    assert!(html.contains("Передати решту не можна: це початок офлайн-сесії"));
    ruled(&g, CANCEL_REST).await;
}

/// c3. The opening of a shift opened offline held: the same.
#[tokio::test]
async fn c3_an_offline_shift_opening_only_with_the_rest_cancelled() {
    let g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "first-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "first-z", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "offline-open", NO_GOODS).await;
    issue(&g, CASHIER_A, "SELL", "sale-1", CASH_SALE).await;
    link_back(&g).await;
    held(&g, 1, true).await;
    refused_by_name(&g, "DELIVER_REST_OVER_SHIFT_OPEN").await;
    let html = page(&g).await;
    assert!(html.contains(PAGE_CANCEL) && !html.contains(PAGE_DELIVER));
    assert!(html.contains("Передати решту не можна: це відкриття зміни"));
    ruled(&g, CANCEL_REST).await;
}

/// c3. An online document held: it is not an offline one.
#[tokio::test]
async fn c3_an_online_document_has_no_rest() {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    g.tax.drop_send_in(0);
    drive(&g, CASHIER_A, "SELL", "lost", CASH_SALE).await;
    assert_eq!(node_mode(g.app.db()).await, "STOP_MODE", "fixture");
    refused_by_name(&g, "DELIVER_REST_NOT_AN_OFFLINE_DOCUMENT").await;
}

/// The page over a held sale: with receipts behind it both rulings are offered, each saying what
/// becomes of them; with none, the one there always was.
#[tokio::test]
async fn the_page_offers_both_rulings_only_with_documents_behind() {
    for (sales, both) in [(3, true), (2, false)] {
        let g = gateway(Seam::Closed).await;
        backlog(&g, CASHIER_A, sales).await;
        held(&g, 2, true).await;
        let html = page(&g).await;
        assert_eq!(html.contains(PAGE_DELIVER), both, "{sales}");
        assert_eq!(html.contains(PAGE_CANCEL), both, "{sales}");
        assert_eq!(html.contains(PAGE_PLAIN), !both, "{sales}");
        assert!(!html.contains("Передати решту не можна"));
    }
}

/// The "not accepted" rulings the page offers, in its order, each by its value.
fn not_accepted_offered(html: &str) -> Vec<&str> {
    html.split("name=\"resolution\" value=\"")
        .skip(1)
        .filter_map(|after| after.split('"').next())
        .filter(|value| value.starts_with("not-accepted"))
        .collect()
}

/// The document of request `held_one` is held with nothing undelivered behind it: the page offers
/// one ruling, its label the plain one, and does not explain why there is no other.
async fn one_ruling_and_no_explanation(g: &Gateway, held_one: &str) {
    let pool = g.app.db();
    assert_eq!(doc_state(pool, held_one).await, "SENDING", "fixture");
    assert!(!states(&docs(pool).await).contains(&OLA), "nothing behind");
    let html = page(g).await;
    assert_eq!(not_accepted_offered(&html), [CANCEL_REST], "{held_one}");
    assert_eq!(html.matches(PAGE_PLAIN).count(), 1, "{held_one}");
    assert!(!html.contains(DELIVER_REST), "{held_one}");
    for refused in ["Передати", "Скасувати"] {
        let why = format!("{refused} решту не можна");
        assert!(!html.contains(&why), "{held_one}: the page says «{why}…»");
    }
}

/// A held sale: one ruling with nothing behind it, both with one sale behind it.
#[tokio::test]
async fn the_page_offers_one_ruling_over_a_sale_with_nothing_behind() {
    let g = gateway(Seam::Closed).await;
    backlog(&g, CASHIER_A, 2).await;
    held(&g, 2, true).await;
    one_ruling_and_no_explanation(&g, "sale-2").await;

    let g = gateway(Seam::Closed).await;
    backlog(&g, CASHIER_A, 3).await;
    held(&g, 2, true).await;
    let html = page(&g).await;
    assert_eq!(not_accepted_offered(&html), [DELIVER_REST, CANCEL_REST]);
}

/// A shift's offline opening held: "deliver the rest" is refused by its type, but with nothing
/// behind it there is no rest to explain that about.
#[tokio::test]
async fn the_page_explains_nothing_over_an_opening_with_nothing_behind() {
    let g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "first-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "first-z", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "offline-open", NO_GOODS).await;
    link_back(&g).await;
    held(&g, 1, true).await;
    one_ruling_and_no_explanation(&g, "offline-open").await;
}

/// "Deliver the rest" pressed on the page: the question it asks first says how many receipts will be
/// delivered and that they stay valid, and changes nothing; confirmed, the answer names them again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_says_how_many_receipts_deliver_the_rest_delivers() {
    use admin_ui_common::{post, send, visible_text};
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    backlog(&g, CASHIER_A, 4).await;
    held(&g, 2, true).await;
    let_the_window_pass(pool).await;
    let reservation = pending_reservation_hex(pool).await;
    let router = admin_router(&g, runner(&g));
    let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
    let path = format!("/kasa/{FN}/obsluhovuvannia/resolve-operator-pending");
    let mut form = vec![
        ("reservation_id", reservation.as_str()),
        ("resolution", DELIVER_REST),
        ("csrf", csrf.as_str()),
    ];

    let before = (ledger(pool).await, docs(pool).await);
    let asked = send(&router, post(&path, Some(&cookie), &form)).await;
    assert_eq!(asked.status.as_u16(), 200, "{}", asked.body);
    let question = visible_text(&asked.body);
    assert!(
        question.contains(
            "наступні офлайн-документи цієї офлайн-сесії (їх 2) — передано: чеки, видані \
             покупцям, лишаються чинними."
        ),
        "{question}"
    );
    assert_eq!((ledger(pool).await, docs(pool).await), before, "only asked");

    form.push(("confirm", "1"));
    let done = send(&router, post(&path, Some(&cookie), &form)).await;
    assert_eq!(done.status.as_u16(), 200, "{}", done.body);
    let answer = visible_text(&done.body);
    assert!(
        answer.contains("Наступних офлайн-документів: 2 — служба передасть їх сама."),
        "{answer}"
    );
    assert!(!answer.contains("Скасовано наступних"), "{answer}");
    assert_eq!(states(&docs(pool).await)[3..], [RMR, OLA, OLA]);
    clean(pool).await;
}

// ─── c4: the re-chain refused ───────────────────────────────────────────────────────────────────

/// The tax service cannot be asked for its latest check after the ruling: nothing is sent, and the
/// Warning row names the ruled-out document the kept receipts stand behind. Asked again, it answers,
/// and they are delivered.
#[tokio::test]
async fn c4_a_tip_not_read_sends_nothing_and_names_the_ruled_out_document() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    backlog(&g, CASHIER_A, 4).await;
    held(&g, 2, true).await;
    ruled(&g, DELIVER_REST).await;
    let before = docs(pool).await;
    let sends = g.tax.sends();
    g.tax.last_chk_down(true);

    next_drain(&g).await;

    let row = the_row(pool, "OFFLINE_DRAIN_SKIPPED_TIP_NOT_READ").await;
    assert_eq!(row["ruled_out_lnds"], json!([before[3].lnd]), "{row}");
    assert!(row.get("request_sha256").is_none(), "no code request lost");
    assert_eq!(docs(pool).await, before, "nothing changed");
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    clean(pool).await;

    g.tax.last_chk_down(false);
    let minute = Duration::from_secs(60);
    g.app.advance_drain_backoff_for_testing(FN, minute).await;
    probe_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
    if node_mode(pool).await != "ONLINE" {
        next_drain(&g).await;
    }
    delivered_onto(&g, &before, 4, &before[2].own).await;
    works(&g, CASHIER_A).await;
}

/// The register's keys, one cashier's missing while named.
struct Keys(Arc<Mutex<Option<String>>>);

#[async_trait]
impl OperatorKeyLoader for Keys {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        match self.0.lock().unwrap().as_deref() == Some(operator_id) {
            true => Err(KeyLoadFailure::FileNotFound(key_path.to_path_buf())),
            false => Ok(signing_ctx_for(operator_id)),
        }
    }
}

/// The keys loaded again, `missing`'s not there.
async fn load_keys(g: &mut Gateway, missing: Option<&str>) {
    let keys = Keys(Arc::new(Mutex::new(missing.map(str::to_string))));
    let registry =
        BindingsRegistry::build_from_db(g.app.db_secure(), g.app.db(), g.tax.clone(), &keys);
    g.registry = Arc::new(registry.await.expect("the registry builds"));
    g.wp = Arc::new(InlineWritePath::new(g.app.clone(), g.registry.clone()));
}

const PAGE_WAITS: &str = "Офлайн-документи не передаються: їх треба підписати знову";

/// c4. The key that signed the kept receipts is not there when they must be signed again: nothing is
/// cancelled, nothing is sent, one Warning row names the reason and the page shows it; the register
/// goes on offline. The key back, the next drain delivers them.
#[tokio::test]
async fn c4_a_refused_rechain_cancels_nothing_and_heals_with_the_key() {
    let mut g = gateway(Seam::Closed).await;
    let pool = g.app.db().clone();
    backlog(&g, CASHIER_B, 4).await;
    held(&g, 2, true).await;
    ruled(&g, DELIVER_REST).await;
    let before = docs(&pool).await;
    let sends = g.tax.sends();
    load_keys(&mut g, Some(CASHIER_B)).await;

    next_drain(&g).await;
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;

    assert_eq!(docs(&pool).await, before, "nothing changed");
    assert_eq!(g.tax.sends(), sends, "nothing sent");
    let row = the_row(&pool, REFUSED).await;
    assert_eq!(row["code"], "SIGNER_UNAVAILABLE");
    assert_eq!(row["cause"], "ruling_not_accepted");
    assert_eq!(node_mode(&pool).await, "OFFLINE");
    assert_eq!(session_states(&pool).await, ["OPEN"]);
    assert!(page(&g).await.contains(PAGE_WAITS));
    clean(&pool).await;

    load_keys(&mut g, None).await;
    let minute = Duration::from_secs(60);
    g.app.advance_drain_backoff_for_testing(FN, minute).await;
    probe_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
    if node_mode(&pool).await != "ONLINE" {
        next_drain(&g).await;
    }

    delivered_onto(&g, &before, 4, &before[2].own).await;
    assert!(!page(&g).await.contains(PAGE_WAITS));
    works(&g, CASHIER_B).await;
}

// ─── c5: a Z in the kept tail ───────────────────────────────────────────────────────────────────

/// c5. The shift's Z is behind the ruled-out sale: it is delivered with the sums it was printed
/// with, and the ruling's row names the sale those sums still count, with its total.
#[tokio::test]
async fn c5_a_kept_z_is_delivered_as_printed_and_the_difference_is_named() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 10).await;
    for sale in ["sale-1", "sale-2", "sale-3"] {
        issue(&g, CASHIER_A, "SELL", sale, CASH_SALE).await;
    }
    issue(&g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    link_back(&g).await;
    held(&g, 2, true).await;
    let before = docs(pool).await;
    let number: i64 =
        sqlx::query_scalar("SELECT z_report_number FROM fiscal_documents WHERE lnd = ?")
            .bind(before[5].lnd)
            .fetch_one(pool)
            .await
            .unwrap();

    ruled(&g, DELIVER_REST).await;

    let row = the_row(pool, COMPLETION).await;
    assert_eq!(row["kept_tail"].as_array().unwrap().len(), 2);
    assert_eq!(row["kept_tail"][1]["doc_type"], "Z_REPORT");
    assert_eq!(
        row["z_carries_ruled_out"],
        json!([{
            "z_document_id": before[5].id,
            "z_report_number": number,
            "ruled_out_document_id": before[3].id,
            "ruled_out_lnd": before[3].lnd,
            "ruled_out_doc_type": "SELL",
            "ruled_out_total_kop": 1500,
        }])
    );
    next_drain(&g).await;
    delivered_onto(&g, &before, 4, &before[2].own).await;
    assert_eq!(projection(pool).await.0, "CLOSED", "by its own Z");
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "next-open", NO_GOODS).await;
    works(&g, CASHIER_A).await;
}

/// What a ruled-out document added to its Z, by type: a receipt — every form of payment, less the
/// change; service cash and an EPZ — the amount; a document no Z sums, an unreadable one — nothing.
#[test]
fn what_a_document_adds_to_its_z() {
    use prro::db::models::enums::DocType;
    use prro::services::cash_ledger::z_contribution_kop;
    let receipt = r#"{"payments":[{"type_code":"0","sum_kop":2000,"rm":500},
                                  {"type_code":"1","sum_kop":700}]}"#;
    for (doc_type, payload, adds) in [
        (DocType::Sell, receipt, Some(2200)),
        (DocType::Return, receipt, Some(2200)),
        (DocType::ServiceIn, r#"{"amount_kop":900}"#, Some(900)),
        (DocType::ServiceOut, r#"{"amount_kop":800}"#, Some(800)),
        (DocType::CashAdvanceEpz, r#"{"sum_kop":300}"#, Some(300)),
        (DocType::ZReport, receipt, None),
        (DocType::Sell, "{}", None),
    ] {
        assert_eq!(z_contribution_kop(doc_type, payload), adds, "{doc_type:?}");
    }
}

// ─── c6: the service stops in between───────────────────────────────────────────────────────────

/// The ruling's transaction alone: the process dies before the steps after it.
async fn rule_and_die(g: Gateway) -> Gateway {
    use prro::services::reconciliation::operator_completion::complete_operator_resolution;
    let_the_window_pass(g.app.db()).await;
    let reservation: Vec<u8> = sqlx::query_scalar(
        "SELECT reservation_id FROM delivery_reservation WHERE apply_state = 'PENDING_APPLY'",
    )
    .fetch_one(g.app.db())
    .await
    .unwrap();
    let reservation = <[u8; 16]>::try_from(reservation).unwrap();
    prro::db::tx::with_immediate(g.app.db(), move |tx| {
        Box::pin(async move {
            let ruling = OperatorResolution::NotAcceptedOfflineDeliverRest;
            complete_operator_resolution(tx, reservation, ruling)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .unwrap();
    g.restart().await
}

/// c6. The service stops after the ruling, before the re-chain: it starts clean and the drain
/// re-chains and delivers the rest. The start knows the tax service's latest check by its number
/// here; by its content — `a_ruled_out_head_with_the_rest_kept_does_not_block_the_register`
/// (`tip_guard_code_request_then_offline`).
#[tokio::test]
async fn c6_a_restart_before_the_rechain_changes_nothing() {
    for whole_ruling in [true, false] {
        let g = gateway(Seam::Closed).await;
        backlog(&g, CASHIER_A, 4).await;
        held(&g, 2, true).await;
        let before = docs(g.app.db()).await;
        let g = if whole_ruling {
            ruled(&g, DELIVER_REST).await;
            g.restart().await
        } else {
            rule_and_die(g).await
        };
        let pool = g.app.db();
        assert_eq!(node_mode(pool).await, "GOING_ONLINE", "{whole_ruling}");
        assert_eq!(
            audit_rows(pool, "TIP_GUARD_STALE_LEDGER").await,
            [],
            "{whole_ruling}"
        );
        assert_eq!(docs(pool).await[4..], before[4..]);
        assert_eq!(seed(pool).await, before[5].own);
        clean(pool).await;
        for _ in 0..3 {
            if node_mode(pool).await == "GOING_ONLINE" {
                next_drain(&g).await;
            }
        }
        delivered_onto(&g, &before, 4, &before[2].own).await;
        works(&g, CASHIER_A).await;
    }
}

// ─── c7: nothing behind the held document ───────────────────────────────────────────────────────

/// c7. The held document is the last one: there is no rest, and the two rulings do the same.
#[tokio::test]
async fn c7_with_nothing_behind_the_two_rulings_are_one() {
    let mut twins = Vec::new();
    for resolution in [CANCEL_REST, DELIVER_REST] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        backlog(&g, CASHIER_A, 2).await;
        held(&g, 2, true).await;
        let report = ruled(&g, resolution).await;
        assert_eq!(kept_line(&report), None);
        let after = docs(pool).await;
        assert_eq!(seed(pool).await, after[2].own, "rewound");
        assert_eq!(delivered(pool).await, after[2].own);
        let row = the_row(pool, COMPLETION).await;
        assert_eq!(row["rewound_seed"], after[2].own);
        assert_eq!(row["cancelled_cohort"], json!([]));
        let mut seen = format!("{:?} {}", states(&after), projection(pool).await.0);
        next_drain(&g).await;
        let after = docs(pool).await;
        assert_eq!(after[4].previous, after[2].own, "the END");
        seen += &format!(
            " | {:?} {} {} {:?}",
            states(&after),
            projection(pool).await.0,
            node_mode(pool).await,
            session_states(pool).await
        );
        assert!(audit_rows(pool, RECHAINED).await.is_empty());
        works(&g, CASHIER_A).await;
        twins.push(seen);
    }
    assert_eq!(twins[0], twins[1]);
}

// ─── c8: a tip nobody can explain ───────────────────────────────────────────────────────────────

/// The first of the four sales accepted, the second ruled out with the rest kept, the tax service's
/// latest check one we know nothing of: no re-chain, the third goes as it is, is refused, and is
/// held. Returns the ledger before the drain.
async fn sent_without_the_rechain(g: &Gateway) -> Vec<Doc> {
    let pool = g.app.db();
    backlog(g, CASHIER_A, 4).await;
    held(g, 2, true).await;
    ruled(g, DELIVER_REST).await;
    let before = docs(pool).await;
    g.tax.show_content_as_latest("NOT-OURS", &before[0].signed);
    let sends = g.tax.sends();
    next_drain(g).await;
    assert!(audit_rows(pool, RECHAINED).await.is_empty());
    assert_eq!(g.tax.sends(), sends + 1);
    let sent = g.tax.envelopes.lock().unwrap().last().unwrap().clone();
    assert_eq!(sent.check_sign, before[4].signed, "as it was printed");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    let found = scan(pool).await.unwrap();
    assert!(
        matches!(&found[..], [Violation::ChainBreak { lnd, .. }] if *lnd == before[4].lnd),
        "sent on a link the tax service never took, and said so: {found:?}"
    );
    before
}

/// c8. …and that one ruled out too, the rest cancelled: the chain goes back past both ruled-out
/// documents, to the sale the tax service took.
#[tokio::test]
async fn c8_an_unexplained_tip_is_not_rechained_onto_and_the_next_ruling_rewinds_past_both() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let before = sent_without_the_rechain(&g).await;
    g.tax.confirm(&offline_number(pool, "sale-1").await);
    ruled(&g, CANCEL_REST).await;
    let after = docs(pool).await;
    assert_eq!(states(&after)[3..], [RMR, RMR, "CANCELLED"]);
    assert_eq!(seed(pool).await, before[2].own);
    next_drain(&g).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    works(&g, CASHIER_A).await;
}

/// c8. …or with the rest kept again: the last sale is re-chained over both ruled-out documents.
#[tokio::test]
async fn c8_the_rest_kept_twice_is_rechained_over_both_ruled_out_documents() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let before = sent_without_the_rechain(&g).await;
    g.tax.confirm(&offline_number(pool, "sale-1").await);
    ruled(&g, DELIVER_REST).await;
    assert_eq!(seed(pool).await, before[5].own);
    assert_eq!(delivered(pool).await, before[2].own);
    next_drain(&g).await;
    delivered_onto(&g, &before, 5, &before[2].own).await;
    assert_eq!(
        the_row(pool, RECHAINED).await["ruled_out_documents"],
        json!([
            { "document_id": before[4].id, "lnd": before[4].lnd },
            { "document_id": before[3].id, "lnd": before[3].lnd },
        ]),
        "the nearest first"
    );
    works(&g, CASHIER_A).await;
}

// ─── the ruling was wrong: the tax service has the document ─────────────────────────────────────

/// Every step driven. The BEGIN is taken by the tax service and its answer lost; the OLD ruling says
/// "not accepted" — stored as before the ruling was checked with the tax service (bd
/// `PRRO_GATE-dv7n`: today the entrance refuses it), as a register's ledger may still have it. The
/// next online sale is refused `-12`, the tax service naming that BEGIN's hash
/// as its tip; `mac-reseed` onto it; the link is lost again and the next session's BEGIN and a sale
/// chain from it. Returns the document ruled out and the first one chained from it.
async fn ruled_out_wrongly(g: &Gateway) -> (Doc, Doc) {
    let pool = g.app.db();
    backlog(g, CASHIER_A, 1).await;
    g.tax.lose_answer_in(0);
    stop(g).await;
    let_the_window_pass(pool).await;
    let reservation: Vec<u8> = sqlx::query_scalar(
        "SELECT reservation_id FROM delivery_reservation WHERE apply_state = 'PENDING_APPLY'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let reservation = <[u8; 16]>::try_from(reservation).unwrap();
    let ruling = OperatorResolution::NotAcceptedOffline;
    prro::admin::resolve_operator_pending(pool, FN, reservation, ruling)
        .await
        .expect("the ruling's own transaction asks nobody");
    clean(pool).await;
    next_drain(g).await;
    assert_eq!(node_mode(pool).await, "ONLINE", "closed without an END");
    drive(g, CASHIER_A, "SELL", "refused-12", CASH_SALE).await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture: -12");
    let ruled_out = docs(pool).await[1].clone();
    assert!(ruled_out.superseded);
    let report = rule_with(g, "mac-reseed", Some(ruled_out.own.clone())).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(seed(pool).await, ruled_out.own);
    clean(pool).await;
    prro::admin::go_offline(pool, FN, "the link is lost again")
        .await
        .expect("GO_OFFLINE");
    issue(g, CASHIER_A, "SELL", "sale-after", CASH_SALE).await;
    let after = docs(pool).await;
    let first = after.iter().find(|d| d.state == OLA).unwrap().clone();
    assert_eq!(first.previous, ruled_out.own);
    clean(pool).await;
    (ruled_out, first)
}

/// What the tax service named beats what the person ruled: the delivered tip is the ruled-out
/// document's own hash, a start does not block the register, and the drain — the tip being what the
/// first document chains from — delivers it as it is.
#[tokio::test]
async fn a_document_the_tax_service_later_named_as_its_tip_is_not_passed_over() {
    let g = gateway(Seam::Closed).await;
    let (ruled_out, first) = ruled_out_wrongly(&g).await;
    assert_eq!(delivered(g.app.db()).await, ruled_out.own);

    let g = g.restart().await;

    let pool = g.app.db();
    assert_eq!(audit_rows(pool, "TIP_GUARD_STALE_LEDGER").await, []);
    assert_eq!(node_mode(pool).await, "OFFLINE");
    link_back(&g).await;
    next_drain(&g).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert!(audit_rows(pool, RECHAINED).await.is_empty());
    let sent = g.tax.envelopes.lock().unwrap().clone();
    assert!(sent.iter().any(|e| e.check_sign == first.signed));
    works(&g, CASHIER_A).await;
}

/// …and a later ruling rewinds to it, not past it: the register's next document is accepted.
#[tokio::test]
async fn a_later_ruling_rewinds_to_the_document_the_tax_service_named() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let (ruled_out, _) = ruled_out_wrongly(&g).await;
    link_back(&g).await;
    held(&g, 0, true).await;
    ruled(&g, CANCEL_REST).await;
    assert_eq!(seed(pool).await, ruled_out.own);
    next_drain(&g).await;
    assert_eq!(node_mode(pool).await, "ONLINE");
    works(&g, CASHIER_A).await;
}
