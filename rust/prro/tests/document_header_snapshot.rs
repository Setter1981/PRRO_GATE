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
