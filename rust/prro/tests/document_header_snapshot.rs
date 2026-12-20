//! The header an issued document was issued under (migration 056, PRRO_GATE-y1j.7), through the
//! ONE production write path on the console stand (its tax service is a stub that accepts
//! everything; nothing contacts a real server):
//!
//! - every document the register mints — shift open, service cash in / out, a sale, a return, an
//!   offline sale with the offline session's BEGIN (the lazy sub-drive) and END (minted by the
//!   drain), the Z — names a header snapshot of ITS OWN register, even when another register of
//!   the same shop holds a snapshot with the very same text; the documents of `stage_acquire`
//!   share one row (one header, one row) that records every tax letter of the register, a
//!   deactivated group's included; the END's records none;
//! - a document without its snapshot, or with another register's, is refused at print — never
//!   printed under today's header — and the invariant checks see both;
//! - a document keeps the tax letters it was issued under: a sale and its Z reprint byte-equal
//!   after their group's letter changed, a document issued after shows the new letter, a
//!   snapshot that recorded no letters (the 056 backfill) reads today's, and one that recorded
//!   letters without the document's group is refused.
//!
//! The shop data, numbers and names are invented.

mod admin_ui_common;
mod common;
mod console_stand;

use std::collections::BTreeMap;

use console_stand::*;
use prro::db::invariant_scan::{documents_without_header_snapshot, scan, Violation};
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::db::repositories::document_header_snapshots::{self, DocumentHeader};
use prro::db::repositories::tax_groups;
use prro::db::tx::with_immediate;
use prro::runtime::ingress::dto::{CanonicalCommand, CanonicalResponse};
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::services::offline_sync::return_online_probe;
use prro::services::print_view::{NotPrintable, PrintViewError, Selector, HEADER_NOT_STORED};
use prro::services::printable::{self, PrintBlockError, PrintSource};
use prro::services::reconciliation::runtime::RuntimeView;
use prro::transports::dps::dto::CheckSignBlob;
use serde_json::{json, Value};

/// Another register of the same shop, with the same header as [`FN`]. Its number sorts BEFORE
/// [`FN`] and its snapshot is written first, so a lookup by the text alone finds ITS row
/// whichever way SQLite walks the table: by rowid, or by the `(fn, payload_json)` index.
const OTHER: &str = "4000000054";

fn command(command_type: &str, idem: &str, reference: Value, payload: Value) -> CanonicalCommand {
    serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": idem,
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": reference,
        "payload": payload,
    }))
    .expect("the command parses")
}

fn totals_only(sale: u64, ret: u64) -> Value {
    json!({"direction": "SALE", "totals": {"sale_kopecks": sale, "return_kopecks": ret}})
}

/// Apples 1.5 kg at 40.00 in group 1 (А), 60.00 in cash.
fn apples_cash() -> Value {
    json!({
        "direction": "SALE",
        "goods": [{"name": "Яблука", "quantity_milli": 1500, "price_kopecks": 4000,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 303}],
        "payments": [{"type": "CASH", "amount_kopecks": 6000}],
        "totals": {"sale_kopecks": 6000, "return_kopecks": 0},
    })
}

fn apples_return() -> Value {
    json!({
        "direction": "RETURN",
        "goods": [{"name": "Яблука", "quantity_milli": 1500, "price_kopecks": 4000,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 303}],
        "payments": [{"type": "CASH", "amount_kopecks": 6000}],
        "totals": {"sale_kopecks": 0, "return_kopecks": 6000},
    })
}

async fn answer(s: &Stand, cmd: &CanonicalCommand) -> CanonicalResponse {
    let r = handle_command(
        cmd,
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        s.app.db(),
        s.app.db_secure(),
        s.write_path.as_ref(),
    )
    .await;
    match r.body {
        IngressBody::Success(resp) => {
            assert_eq!(r.http_status, 200, "{resp:?}");
            resp
        }
        other => panic!("{}: expected a success, got {other:?}", cmd.idempotency_key),
    }
}

fn id_of(r: &CanonicalResponse) -> [u8; 16] {
    printable::document_id_from_hex(&r.document_id).expect("the answer's document id")
}

async fn go_offline_with_codes(s: &Stand) {
    let codes: Vec<String> = (0..20).map(|i| format!("cOde-{i:02}_x")).collect();
    prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
        .await
        .expect("seed offline codes");
    prro::admin::go_offline(s.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
}

/// The link is back: the probe (→ GOING_ONLINE), then drain ticks until ONLINE (at most 3).
async fn link_returns_and_drain(s: &Stand) {
    let b = s.registry.get(FN).expect("binding");
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    return_online_probe::run_tick_for_fn(s.db(), b.dps.as_ref(), FN, &fn_sign)
        .await
        .expect("probe tick");
    let view = RuntimeView {
        dps: b.dps.as_ref(),
        signing_ctx: &b.sign_ctx,
        fn_sign: &fn_sign,
    };
    for tick in 0..3 {
        s.app
            .drain_offline_backlog_scheduled(FN, &view)
            .await
            .unwrap_or_else(|e| panic!("drain tick {tick}: {e:?}"));
        if count(
            s.db(),
            "SELECT COUNT(*) FROM node_state WHERE fiscal_number = ? AND mode = 'ONLINE'",
        )
        .await
            == 1
        {
            return;
        }
    }
    panic!("the drain did not bring the register back ONLINE");
}

/// Every tax letter of [`FN`]'s table, deactivated groups included, read here on its own.
async fn letters_of_the_table(s: &Stand) -> BTreeMap<i64, String> {
    tax_groups::list_for_fn(s.app.db_secure(), FN)
        .await
        .expect("the tax table")
        .into_iter()
        .map(|g| (g.tx_num, g.letter))
        .collect()
}

/// A header snapshot of [`FN`]'s current header with `letters`, as a mint would pin it.
async fn pin(s: &Stand, letters: Option<BTreeMap<i64, String>>) -> i64 {
    with_immediate(s.db(), move |tx| {
        Box::pin(async move {
            document_header_snapshots::pin_for_new_document_tx(tx, FN, letters.as_ref())
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .expect("a header snapshot")
}

/// The shop's data on [`FN`] (its group 5 deactivated — a removed group's letter is recorded
/// too), and [`OTHER`] — a register of the same shop with the same header and letters — whose
/// header snapshot is written FIRST: a lookup of the text alone would find OTHER's row. Returns
/// OTHER's snapshot and [`FN`]'s letters.
async fn shop_of_two_registers(s: &Stand) -> (i64, BTreeMap<i64, String>) {
    tax_groups::soft_delete(s.app.db_secure(), FN, 5)
        .await
        .expect("group 5 removed");
    let letters = letters_of_the_table(s).await;
    assert_eq!(letters.get(&5).map(String::as_str), Some("ГБ"));
    prro::db::repositories::fiscal_number_config::update_org_metadata(
        s.db(),
        FN,
        Some("ТОВ «ВИГАДАНА КРАМНИЦЯ»"),
        Some("Магазин «Приклад»"),
        Some("м. Умовне, вул. Вигадана, буд. 1"),
    )
    .await
    .expect("the shop's data");
    sqlx::query(
        "INSERT INTO fiscal_number_config (fiscal_number, tax_number, vat_payer_inn, fiscal_mode, \
            org_name, point_name, org_address) \
         SELECT ?, tax_number, vat_payer_inn, fiscal_mode, org_name, point_name, org_address \
         FROM fiscal_number_config WHERE fiscal_number = ?",
    )
    .bind(OTHER)
    .bind(FN)
    .execute(s.db())
    .await
    .expect("the other register");
    let for_other = letters.clone();
    let others = with_immediate(s.db(), move |tx| {
        Box::pin(async move {
            document_header_snapshots::pin_for_new_document_tx(tx, OTHER, Some(&for_other))
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .expect("the other register's header");
    (others, letters)
}

/// `(doc_type, header_snapshot_id)` of every document of [`FN`], by local number.
async fn headers_of_documents(s: &Stand) -> Vec<(String, Option<i64>)> {
    sqlx::query_as(
        "SELECT doc_type, header_snapshot_id FROM fiscal_documents WHERE fiscal_number = ? \
         ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap()
}

fn shop_header() -> DocumentHeader {
    DocumentHeader {
        org_name: Some("ТОВ «ВИГАДАНА КРАМНИЦЯ»".into()),
        point_name: Some("Магазин «Приклад»".into()),
        address: Some("м. Умовне, вул. Вигадана, буд. 1".into()),
        vat_number: None,
        tax_number: "12345678".into(),
        test_mode: true,
        letters: None,
    }
}

#[tokio::test]
async fn every_document_names_a_header_of_its_own_register() {
    let s = stand_with(false).await;
    let (others, letters) = shop_of_two_registers(&s).await;

    answer(
        &s,
        &command("SHIFT_OPEN", "open", Value::Null, totals_only(0, 0)),
    )
    .await;
    answer(
        &s,
        &command("SERVICE_IN", "svc-in", Value::Null, totals_only(50000, 0)),
    )
    .await;
    let sale = answer(&s, &command("SELL", "sale", Value::Null, apples_cash())).await;
    let sale_number = sale.fiscal_id.clone().expect("online sale number");
    answer(
        &s,
        &command("RETURN", "return", json!(sale_number), apples_return()),
    )
    .await;
    answer(
        &s,
        &command("SERVICE_OUT", "svc-out", Value::Null, totals_only(0, 10000)),
    )
    .await;
    go_offline_with_codes(&s).await;
    answer(&s, &command("SELL", "sale-off", Value::Null, apples_cash())).await;
    link_returns_and_drain(&s).await;
    answer(
        &s,
        &command("Z_REPORT", "z", Value::Null, totals_only(0, 0)),
    )
    .await;

    let docs = headers_of_documents(&s).await;
    let kinds: std::collections::BTreeSet<&str> = docs.iter().map(|(t, _)| t.as_str()).collect();
    for kind in [
        "SHIFT_OPEN",
        "SERVICE_IN",
        "SELL",
        "RETURN",
        "SERVICE_OUT",
        "OFFLINE_SESSION_BEGIN",
        "OFFLINE_SESSION_END",
        "Z_REPORT",
    ] {
        assert!(kinds.contains(kind), "{kind} was issued: {kinds:?}");
    }
    let (end, minted): (Vec<_>, Vec<_>) = docs
        .iter()
        .partition(|(t, _)| t.as_str() == "OFFLINE_SESSION_END");
    let ids: std::collections::BTreeSet<Option<i64>> = minted.iter().map(|(_, h)| *h).collect();
    assert_eq!(
        ids.len(),
        1,
        "one header, one row, for every document stage_acquire minted: {docs:?}"
    );
    let id = ids
        .into_iter()
        .next()
        .flatten()
        .unwrap_or_else(|| panic!("a document without its header: {docs:?}"));
    assert_ne!(id, others, "not the other register's row: {docs:?}");
    let stored = document_header_snapshots::get(s.db(), id)
        .await
        .expect("the header row");
    assert_eq!(stored.fiscal_number, FN);
    assert_eq!(
        stored.header,
        DocumentHeader {
            letters: Some(letters),
            ..shop_header()
        },
        "the header and every letter of the table"
    );
    assert_eq!(
        stored
            .header
            .letters
            .as_ref()
            .and_then(|l| l.get(&5))
            .map(String::as_str),
        Some("ГБ"),
        "a deactivated group's letter is recorded"
    );
    // The END (the drain has no tax table): its own row, the same header, no letters.
    let end_id = end
        .first()
        .and_then(|(_, h)| *h)
        .unwrap_or_else(|| panic!("the END names no header: {docs:?}"));
    assert_ne!(end_id, id);
    assert_ne!(end_id, others);
    let end_stored = document_header_snapshots::get(s.db(), end_id)
        .await
        .expect("the END's header row");
    assert_eq!(end_stored.fiscal_number, FN);
    assert_eq!(end_stored.header, shop_header(), "letters not recorded");

    assert_eq!(
        documents_without_header_snapshot(s.db()).await.unwrap(),
        vec![]
    );
    let scanned = scan(s.db()).await.unwrap();
    assert!(
        !scanned
            .iter()
            .any(|v| matches!(v, Violation::HeaderSnapshotNotOfItsRegister { .. })),
        "{scanned:#?}"
    );
}

async fn print(s: &Stand, id: [u8; 16]) -> Result<printable::PrintBlock, PrintBlockError> {
    printable::build(
        s.db(),
        s.app.db_secure(),
        FN,
        &PrintSource::Stored(Selector::Id(id)),
        None,
        chrono::Utc::now(),
    )
    .await
}

async fn set_header(s: &Stand, id: [u8; 16], header_snapshot_id: Option<i64>) {
    sqlx::query("UPDATE fiscal_documents SET header_snapshot_id = ? WHERE document_id = ?")
        .bind(header_snapshot_id)
        .bind(&id[..])
        .execute(s.db())
        .await
        .expect("the hand-broken row");
}

/// A row without its header snapshot, or with another register's, is refused at print — never
/// printed under today's header — and the checks name it (HS-1 / HS-2).
#[tokio::test]
async fn a_document_without_its_own_header_is_refused_and_seen() {
    let s = stand_with(false).await;
    let (others, _) = shop_of_two_registers(&s).await;
    answer(
        &s,
        &command("SHIFT_OPEN", "open", Value::Null, totals_only(0, 0)),
    )
    .await;
    let sale = id_of(&answer(&s, &command("SELL", "sale", Value::Null, apples_cash())).await);
    let own: i64 =
        sqlx::query_scalar("SELECT header_snapshot_id FROM fiscal_documents WHERE document_id = ?")
            .bind(&sale[..])
            .fetch_one(s.db())
            .await
            .unwrap();
    let issued = print(&s, sale).await.expect("the sale prints");
    let sale_hex: String = sale.iter().map(|b| format!("{b:02x}")).collect();

    // No snapshot.
    set_header(&s, sale, None).await;
    assert_eq!(
        print(&s, sale).await,
        Err(PrintBlockError::View(PrintViewError::Unreadable(
            HEADER_NOT_STORED.to_string()
        )))
    );
    assert_eq!(
        documents_without_header_snapshot(s.db()).await.unwrap(),
        vec![Violation::DocumentWithoutHeaderSnapshot {
            document_id_hex: sale_hex.clone()
        }]
    );
    // The X report — printed now, under today's header — is not a stored document: it prints.
    printable::build(
        s.db(),
        s.app.db_secure(),
        FN,
        &PrintSource::XReport,
        None,
        chrono::Utc::now(),
    )
    .await
    .expect("the X prints");

    // Another register's snapshot (the very same header text).
    set_header(&s, sale, Some(others)).await;
    match print(&s, sale).await {
        Err(PrintBlockError::View(PrintViewError::Unreadable(detail))) => {
            assert!(detail.contains(OTHER), "{detail}")
        }
        other => panic!("another register's header must be refused: {other:?}"),
    }
    let foreign: Vec<Violation> = scan(s.db())
        .await
        .unwrap()
        .into_iter()
        .filter(|v| matches!(v, Violation::HeaderSnapshotNotOfItsRegister { .. }))
        .collect();
    assert_eq!(
        foreign,
        vec![Violation::HeaderSnapshotNotOfItsRegister {
            document_id_hex: sale_hex,
            what: format!("header snapshot {others} is of register {OTHER}"),
        }]
    );
    assert_eq!(
        documents_without_header_snapshot(s.db()).await.unwrap(),
        vec![]
    );

    // Its own again: the form it was issued with.
    set_header(&s, sale, Some(own)).await;
    assert_eq!(print(&s, sale).await, Ok(issued));
}

fn has_line(block: &printable::PrintBlock, text: &str) -> bool {
    block.lines.iter().any(|l| l.contains(text))
}

/// A document keeps the tax letters it was issued under. The tax table has no product path that
/// rewrites a letter (`PRIMARY KEY (fn, tx_num)`, unique active `(fn, letter)`, only
/// `update_rates` / `soft_delete`), so group 1's letter is changed by hand in the stand's own
/// secure database: the sale and its Z reprint byte-equal to before; a sale issued after shows the
/// new letter, and so does the X of its shift; a snapshot that recorded no letters (as the 056
/// backfill wrote) reads today's; one that recorded letters without the sale's group refuses it.
#[tokio::test]
async fn a_document_keeps_the_tax_letters_it_was_issued_under() {
    let s = stand_with(false).await;
    answer(
        &s,
        &command("SHIFT_OPEN", "open-1", Value::Null, totals_only(0, 0)),
    )
    .await;
    let sale = id_of(&answer(&s, &command("SELL", "sale-1", Value::Null, apples_cash())).await);
    let z = id_of(
        &answer(
            &s,
            &command("Z_REPORT", "z-1", Value::Null, totals_only(0, 0)),
        )
        .await,
    );
    let sale_before = print(&s, sale).await.expect("the sale");
    let z_before = print(&s, z).await.expect("the Z");
    for (what, form) in [("sale", &sale_before), ("Z", &z_before)] {
        assert!(has_line(form, "ПДВ А=20.00%"), "{what}: {:#?}", form.lines);
    }

    sqlx::query("UPDATE tax_groups SET letter = 'Л' WHERE fn = ? AND tx_num = 1")
        .bind(FN)
        .execute(s.app.db_secure())
        .await
        .expect("the letter changed by hand");

    assert_eq!(print(&s, sale).await, Ok(sale_before), "the sale as issued");
    assert_eq!(print(&s, z).await, Ok(z_before), "the Z as issued");

    // Issued after the change: the new letter; the X of the open shift reads today's table.
    answer(
        &s,
        &command("SHIFT_OPEN", "open-2", Value::Null, totals_only(0, 0)),
    )
    .await;
    let sale2 = id_of(&answer(&s, &command("SELL", "sale-2", Value::Null, apples_cash())).await);
    let after = print(&s, sale2).await.expect("the sale after");
    let x = printable::build(
        s.db(),
        s.app.db_secure(),
        FN,
        &PrintSource::XReport,
        None,
        chrono::Utc::now(),
    )
    .await
    .expect("the X");
    for (what, form) in [("sale after", &after), ("X", &x)] {
        assert!(
            has_line(form, "ПДВ Л=20.00%") && !has_line(form, "ПДВ А=20.00%"),
            "{what}: {:#?}",
            form.lines
        );
    }

    // A snapshot that recorded no letters (the 056 backfill): today's letter.
    let not_recorded = pin(&s, None).await;
    set_header(&s, sale, Some(not_recorded)).await;
    let backfilled = print(&s, sale).await.expect("a sale of before prints");
    assert!(
        has_line(&backfilled, "ПДВ Л=20.00%"),
        "{:#?}",
        backfilled.lines
    );

    // A snapshot WITH letters but without the sale's group: refused, not printed.
    let mut without_group_1 = letters_of_the_table(&s).await;
    without_group_1.remove(&1);
    let partial = pin(&s, Some(without_group_1)).await;
    set_header(&s, sale, Some(partial)).await;
    assert_eq!(
        print(&s, sale).await,
        Err(PrintBlockError::View(PrintViewError::NotPrintable(
            NotPrintable::TaxLetterUnknown { tx: 1 }
        )))
    );
}

// ── the never-left re-issue (`inline::reissue_never_left`) ──────────────────────

/// An ONLINE sale whose send provably never left — `NoResponse{LocalHandshakeFailure}`, minted
/// by a REAL gRPC channel to a relay that accepts TCP and closes it, the connection probe forced
/// to pass so the failure hits the send itself: the original goes `SENDING → ABORTED`, the
/// register goes offline, and the same request is re-issued offline under its derived request id
/// (`fiscal_documents::reissue_request_id`), the lazy offline-session BEGIN minted on the way.
/// The rig is the one of the never-left tests of `tests/auto_offline_entry.rs`, rebuilt here
/// (that file is not touched); the write path is the real `InlineWritePath`.
mod never_left {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use prro::app::App;
    use prro::config::AppConfig;
    use prro::db::invariant_scan::{documents_without_header_snapshot, scan};
    use prro::db::models::enums::{DocState, FiscalMode, NodeMode, Protocol, ShiftState};
    use prro::db::models::ids::RequestId;
    use prro::db::repositories::ingress_inbox::{
        self as inbox, InboxInsertOutcome, InboxRow, NewInboxEntry,
    };
    use prro::db::repositories::{
        document_header_snapshots, fiscal_documents, fiscal_number_config as fn_cfg,
        operators as ops_repo,
    };
    use prro::runtime::bindings::BindingsRegistry;
    use prro::runtime::coding::Coding;
    use prro::runtime::ingress::convert::convert_to_signer_payload;
    use prro::runtime::ingress::dto::CanonicalCommand;
    use prro::runtime::ingress::inline_binding::InlineWritePath;
    use prro::runtime::ingress::replay::{resolve_replay, ReplayResolution};
    use prro::runtime::ingress::seam::WritePathEntry;
    use prro::services::offline_sync::auto_entry::DpsReachability;
    use prro::services::print_view::Selector;
    use prro::services::printable::{self, PrintSource};
    use prro::services::time_budget::FixedClock;
    use prro::transports::dps::channel::DpsChannel;
    use prro::transports::dps::dto::{
        CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
    };
    use prro::transports::dps::{DpsError, GrpcDpsChannel, RawSendObservation};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use sqlx::SqlitePool;

    use crate::common::{ack, StubDpsChannel};
    use crate::console_stand::FixtureLoader;

    const FN: &str = "4000000058";
    const CASHIER: &str = "1111111111";
    const DRIVER: &str = "drv-test";
    /// The business time of the requests; the write path's clock is half an hour later.
    const OPEN_TS: &str = "2026-07-07T12:00:00Z";
    const CLOCK: &str = "2026-07-07T12:30:00Z";
    const TOTAL_KOP: i64 = 15000;

    /// The connection probe, forced to pass: the failure hits the send itself.
    struct Up;

    #[async_trait]
    impl DpsReachability for Up {
        async fn reachable(&self, _timeout: Duration) -> bool {
            true
        }
    }

    /// The shift opens through the stub; once `cut`, every send goes through `wire`.
    struct Link {
        stub: Arc<StubDpsChannel>,
        wire: GrpcDpsChannel,
        cut: AtomicBool,
    }

    impl Link {
        fn is_cut(&self) -> bool {
            self.cut.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl DpsChannel for Link {
        async fn send_chk(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
            if self.is_cut() {
                self.wire.send_chk(e).await
            } else {
                self.stub.send_chk(e).await
            }
        }
        async fn send_chk_observed(
            &self,
            e: CheckEnvelope,
        ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
            if self.is_cut() {
                self.wire.send_chk_observed(e).await
            } else {
                self.stub.send_chk_observed(e).await
            }
        }
        async fn last_chk(&self, s: &CheckSignBlob) -> Result<CheckAck, DpsError> {
            self.stub.last_chk(s).await
        }
        async fn ping(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
            self.stub.ping(e).await
        }
        async fn status_rro(&self, s: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
            self.stub.status_rro(s).await
        }
        async fn info_rro(&self, s: &CheckSignBlob) -> Result<RroInfo, DpsError> {
            self.stub.info_rro(s).await
        }
        async fn ask_offline_codes(
            &self,
            e: CheckEnvelope,
        ) -> Result<OfflineCodesResponse, DpsError> {
            self.stub.ask_offline_codes(e).await
        }
    }

    /// A relay that accepts every TCP connection and closes it at once: not one byte of a
    /// request is written.
    async fn accept_and_close_relay() -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        addr
    }

    struct Rig {
        _dir: tempfile::TempDir,
        app: App,
        wp: Arc<dyn WritePathEntry>,
        link: Arc<Link>,
    }

    /// A booted register with the default tax table, its shift opened online through the stub,
    /// offline codes in its pool; the link not cut yet.
    async fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let db = dir
            .path()
            .join("never_left.db")
            .display()
            .to_string()
            .replace('\\', "/");
        let cfg = AppConfig::from_toml(&format!(
            r#"
app_name = "prro"
version = "0.1.0"

[database]
db_path = "{db}"
secure_db_path = "{db}_secure"

[admin_ui]
enabled = false
listen = "127.0.0.1:8445"
"#
        ))
        .expect("config");
        let app = App::boot(cfg).await.expect("boot");
        fn_cfg::insert(
            app.db(),
            &fn_cfg::NewFnConfig {
                fiscal_number: FN.into(),
                tax_number: "12345678".into(),
                vat_payer_inn: None,
                fiscal_mode: FiscalMode::Test,
                org_name: Some("ТОВ «ВИГАДАНА КРАМНИЦЯ»".into()),
                point_name: Some("Магазин «Приклад»".into()),
                org_address: Some("м. Умовне, вул. Вигадана, буд. 1".into()),
                tsp_enabled: false,
                offline_enabled: true,
                national_check_enabled: false,
                min_offline_codes: 0,
                max_offline_codes: 0,
            },
        )
        .await
        .expect("register");
        prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
            .await
            .expect("default tax groups and payment forms");
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: CASHIER.into(),
                fiscal_number: FN.into(),
                name: "Олена Основна".into(),
                key_path: "/keys/cashier.jks".into(),
                key_pass_enc: Coding::encode(b"secret").expect("encode"),
            },
        )
        .await
        .expect("cashier");
        sqlx::query(
            "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, \
             next_lnd, backend_profile_id, transport_profile_id) \
             VALUES (?, ?, ?, NULL, 1, 'b', 't')",
        )
        .bind(FN)
        .bind(NodeMode::Online.as_str())
        .bind(ShiftState::Closed.as_str())
        .execute(app.db())
        .await
        .expect("node_state");

        let relay = accept_and_close_relay().await;
        let stub = Arc::new(
            StubDpsChannel::with_queue(vec![Ok(ack("DPS-SFN-OPEN"))]).with_last_chk_queue(vec![
                Ok(CheckAck {
                    id: "DPS-SFN-OPEN".into(),
                    id_sign: vec![],
                    data_sign: vec![0xDE; 64],
                }),
            ]),
        );
        let link = Arc::new(Link {
            stub,
            wire: GrpcDpsChannel::connect_lazy(&format!("https://{relay}"), Duration::from_secs(5))
                .expect("the wire"),
            cut: AtomicBool::new(false),
        });
        let registry = BindingsRegistry::build_from_db(
            app.db_secure(),
            app.db(),
            link.clone(),
            &FixtureLoader,
        )
        .await
        .expect("registry");
        let wp: Arc<dyn WritePathEntry> = Arc::new(
            InlineWritePath::new_with_clock(
                app.clone(),
                Arc::new(registry),
                Arc::new(FixedClock::from_rfc3339(CLOCK)),
            )
            .with_reachability(Arc::new(Up)),
        );
        let opened = wp
            .fiscalize(
                &insert(
                    app.db(),
                    entry(
                        "SHIFT_OPEN",
                        r#"{"opening_sum_kop":0}"#,
                        "idem-hs-OPEN",
                        None,
                    ),
                )
                .await,
            )
            .await
            .expect("online SHIFT_OPEN");
        assert_eq!(opened.document_state, DocState::Ack);
        let codes: Vec<String> = (0..5).map(|i| format!("HS-CODE-{i}")).collect();
        prro::admin::seed_dps_offline_codes(app.db(), FN, &codes)
            .await
            .expect("offline codes");
        Rig {
            _dir: dir,
            app,
            wp,
            link,
        }
    }

    fn entry(op: &str, payload: &str, idem: &str, total: Option<i64>) -> NewInboxEntry {
        NewInboxEntry {
            request_id: *RequestId::new().as_bytes(),
            fiscal_number: FN.into(),
            protocol: Protocol::Rest,
            operation_type: op.into(),
            idempotency_key: idem.into(),
            payload_json: payload.into(),
            payload_sha256_canonical: Sha256::digest(payload.as_bytes()).into(),
            correlation_id: None,
            signed_by_cashier_id: Some(CASHIER.into()),
            driver_id: Some(DRIVER.into()),
            business_ts: Some(OPEN_TS.into()),
            total_sum_kop: total,
        }
    }

    async fn insert(pool: &SqlitePool, e: NewInboxEntry) -> InboxRow {
        match inbox::insert(pool, &e).await.unwrap() {
            InboxInsertOutcome::Created(row) => row,
            other => panic!("expected a fresh inbox row, got {other:?}"),
        }
    }

    async fn count(pool: &SqlitePool, table: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn print(r: &Rig, id: [u8; 16]) -> printable::PrintBlock {
        printable::build(
            r.app.db(),
            r.app.db_secure(),
            FN,
            &PrintSource::Stored(Selector::Id(id)),
            None,
            chrono::Utc::now(),
        )
        .await
        .unwrap_or_else(|e| panic!("the re-issue prints: {e}"))
    }

    type Row = (String, String, Vec<u8>, Vec<u8>, Option<i64>);

    /// `(doc_type, state, request_id, document_id, header_snapshot_id)` of every document of
    /// the register, by local number.
    async fn documents(pool: &SqlitePool) -> Vec<Row> {
        sqlx::query_as(
            "SELECT doc_type, state, request_id, document_id, header_snapshot_id \
             FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
        )
        .bind(FN)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn the_reissue_of_a_send_that_never_left_keeps_its_header_and_letters() {
        let r = rig().await;
        let pool = r.app.db();
        let secure = r.app.db_secure();
        // The sale as the ingress converts it: one line in group 1 (А, VAT 20 %), cash.
        let cmd: CanonicalCommand = serde_json::from_value(json!({
            "schema_version": "1.0",
            "fiscal_number": FN,
            "command_type": "SELL",
            "idempotency_key": "idem-hs-1",
            "cashier_id": CASHIER,
            "department": null,
            "return_check_number": null,
            "payload": {
                "direction": "SALE",
                "goods": [{"name": "Хліб житній", "quantity_milli": 1000,
                           "price_kopecks": TOTAL_KOP, "tax_group_1": 1, "tax_group_2": 0,
                           "article_code": 101}],
                "payments": [{"type": "CASH", "amount_kopecks": TOTAL_KOP}],
                "totals": {"sale_kopecks": TOTAL_KOP, "return_kopecks": 0},
            }
        }))
        .expect("the command parses");
        let converted = convert_to_signer_payload(&cmd, FN, pool, secure)
            .await
            .expect("converted");
        let sale_entry = || {
            entry(
                "SELL",
                &converted.payload_json,
                "idem-hs-1",
                Some(TOTAL_KOP),
            )
        };
        let sale = insert(pool, sale_entry()).await;

        // The send never leaves: aborted, and the same request issued offline.
        r.link.cut.store(true, Ordering::SeqCst);
        let outcome = r.wp.fiscalize(&sale).await.expect("re-issued offline");
        assert_eq!(outcome.document_state, DocState::OfflineLocalAck);
        let derived = fiscal_documents::reissue_request_id(&sale.request_id);

        // 1. Every document row the run left behind names a header of its own register, and
        //    the ones stage_acquire minted carry the register's letters.
        let docs = documents(pool).await;
        let shape: Vec<(&str, &str)> = docs
            .iter()
            .map(|(t, s, ..)| (t.as_str(), s.as_str()))
            .collect();
        assert_eq!(
            shape,
            [
                ("SHIFT_OPEN", "ACK"),
                ("SELL", "ABORTED"),
                ("OFFLINE_SESSION_BEGIN", "OFFLINE_LOCAL_ACK"),
                ("SELL", "OFFLINE_LOCAL_ACK"),
            ],
            "{docs:?}"
        );
        assert_eq!(docs[1].2, sale.request_id.to_vec(), "the original");
        assert_eq!(
            docs[3].2,
            derived.to_vec(),
            "the re-issue, under the derived id"
        );
        assert_eq!(
            documents_without_header_snapshot(pool).await.unwrap(),
            vec![]
        );
        assert_eq!(scan(pool).await.unwrap(), vec![]);
        for (doc_type, state, _, _, header) in &docs {
            let id = header.unwrap_or_else(|| panic!("{doc_type} {state}: no header"));
            let stored = document_header_snapshots::get(pool, id)
                .await
                .expect("the header row");
            assert_eq!(stored.fiscal_number, FN, "{doc_type} {state}");
            assert_eq!(
                stored.header.org_name.as_deref(),
                Some("ТОВ «ВИГАДАНА КРАМНИЦЯ»"),
                "{doc_type} {state}"
            );
            assert_eq!(
                stored
                    .header
                    .letters
                    .as_ref()
                    .and_then(|l| l.get(&1))
                    .map(String::as_str),
                Some("А"),
                "{doc_type} {state}: the letters recorded"
            );
        }

        // 2. The shop's header and the letter of the sale's group changed: the re-issue
        //    reprints as issued.
        let reissue: [u8; 16] = docs[3].3.clone().try_into().expect("a 16-byte id");
        let before = print(&r, reissue).await;
        assert!(
            before.issued_offline
                && before
                    .lines
                    .iter()
                    .any(|l| l.contains("ТОВ «ВИГАДАНА КРАМНИЦЯ»"))
                && before.lines.iter().any(|l| l.contains("ПДВ А=20.00%")),
            "{:#?}",
            before.lines
        );
        fn_cfg::update_org_metadata(
            pool,
            FN,
            Some("ТОВ «НОВА ВИГАДАНА НАЗВА»"),
            Some("Кіоск «Інший»"),
            Some("м. Умовне, вул. Нова, буд. 2"),
        )
        .await
        .expect("the shop's data");
        sqlx::query("UPDATE tax_groups SET letter = 'Л' WHERE fn = ? AND tx_num = 1")
            .bind(FN)
            .execute(secure)
            .await
            .expect("the letter changed by hand");
        assert_eq!(print(&r, reissue).await, before, "the re-issue as issued");

        // 3. A replay of the ORIGINAL request answers the re-issue, minting nothing.
        let (documents_before, snapshots_before) = (
            count(pool, "fiscal_documents").await,
            count(pool, "document_header_snapshots").await,
        );
        let replayed = match inbox::insert(pool, &sale_entry()).await.unwrap() {
            InboxInsertOutcome::Replay(row) => resolve_replay(&row, pool).await.unwrap(),
            other => panic!("expected a replay, got {other:?}"),
        };
        match replayed {
            ReplayResolution::Completed(answer) => {
                assert!(answer.issued_offline, "{answer:?}");
                assert_eq!(
                    printable::document_id_from_hex(&answer.document_id),
                    Some(reissue),
                    "the answer is the re-issue"
                );
            }
            other => panic!("the replay must answer the re-issue, got {other:?}"),
        }
        assert_eq!(count(pool, "fiscal_documents").await, documents_before);
        assert_eq!(
            count(pool, "document_header_snapshots").await,
            snapshots_before
        );
    }
}
