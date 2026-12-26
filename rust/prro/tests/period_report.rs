//! The periodic report: the Z reports of a period, summed (`services::period_report`).
//!
//! Local and read-only, like the reference register software's: nothing is sent, nothing is
//! written. A Z report belongs to the calendar day **in Kyiv** of its date; it counts when it
//! counts in turnover (issued, neither rejected nor held for manual reconciliation).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use chrono::NaiveDate;
use prro::db::models::enums::{DocType, FiscalMode, NodeMode, ShiftState};
use prro::db::models::ids::{DocumentId, RequestId, ShiftId};
use prro::db::open_pool;
use prro::db::repositories::fiscal_documents as fd;
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::node_state;
use prro::db::repositories::shifts;
use prro::db::types::{DbDocumentId, DbShiftId};
use prro::services::period_report::{
    period_report, PeriodCashAdvances, PeriodPayment, PeriodReportError, PeriodServiceCash,
    PeriodTax,
};
use serde_json::{json, Value};
use sqlx::SqlitePool;

const FN: &str = "4000000001";

async fn pool() -> (tempfile::TempDir, SqlitePool, ShiftId) {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = open_pool(&dir.path().join("main.db"))
        .await
        .expect("open main");
    let shift = open_shift(&main).await;
    (dir, main, shift)
}

async fn open_shift(main: &SqlitePool) -> ShiftId {
    fn_repo::insert(
        main,
        &NewFnConfig {
            fiscal_number: FN.to_string(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .expect("seed fn_config");
    let shift = ShiftId::new();
    use prro::db::tx::with_immediate;
    with_immediate(main, move |tx| {
        Box::pin(async move {
            shifts::insert_created_tx(tx, shift, FN, "ONLINE", "cashier-1", 0)
                .await
                .map_err(Into::into)
        })
    })
    .await
    .expect("insert shift");
    for (from, to) in [
        (ShiftState::Created, ShiftState::Opening),
        (ShiftState::Opening, ShiftState::Opened),
    ] {
        with_immediate(main, move |tx| {
            Box::pin(async move {
                shifts::transition(tx, shift, from, to)
                    .await
                    .map(|_| ())
                    .map_err(Into::into)
            })
        })
        .await
        .expect("shift transition");
    }
    node_state::upsert_initial(main, FN, NodeMode::Online, ShiftState::Opened, 1)
        .await
        .unwrap();
    sqlx::query("UPDATE node_state SET current_shift_id = ? WHERE fiscal_number = ?")
        .bind(DbShiftId(shift))
        .bind(FN)
        .execute(main)
        .await
        .unwrap();
    shift
}

/// What a stored document needs to be told apart by the report.
struct Doc<'a> {
    lnd: i64,
    doc_type: DocType,
    state: &'a str,
    /// RFC 3339, UTC.
    at: &'a str,
    server_fiscal_no: Option<&'a str>,
    offline_fiscal_no: Option<i64>,
    z_number: Option<i64>,
    payload: String,
}

impl<'a> Doc<'a> {
    /// A Z report DPS acknowledged.
    fn z(lnd: i64, at: &'a str, payload: Value) -> Self {
        Doc {
            lnd,
            doc_type: DocType::ZReport,
            state: "ACK",
            at,
            server_fiscal_no: Some("srv"),
            offline_fiscal_no: None,
            z_number: Some(lnd),
            payload: payload.to_string(),
        }
    }
}

async fn store(pool: &SqlitePool, shift: ShiftId, fiscal_number: &str, doc: Doc<'_>) {
    let new = fd::NewDocument {
        document_id: DocumentId::new(),
        request_id: RequestId::new(),
        fiscal_number: fiscal_number.to_string(),
        shift_id: Some(shift),
        offline_session_id: None,
        lnd: doc.lnd,
        doc_type: doc.doc_type,
        backend_profile_id: "b".into(),
        transport_profile_id: "t".into(),
        fs_mode: "ONLINE",
        business_ts: doc.at.into(),
        total_sum_kop: None,
        payload_json: doc.payload,
        payload_sha256_canonical: [0u8; 32],
        source_sha256: [0u8; 32],
        unsigned_xml_sha256: None,
        previous_hash: None,
        signed_by_cashier_id: None,
        signing_config_snapshot_id: None,
    };
    let id = new.document_id;
    fd::insert_prepared(pool, &new).await.expect("insert");
    sqlx::query(
        "UPDATE fiscal_documents SET state = ?, server_fiscal_no = ?, offline_fiscal_no = ?, \
         z_report_number = ? WHERE document_id = ?",
    )
    .bind(doc.state)
    .bind(doc.server_fiscal_no)
    .bind(doc.offline_fiscal_no)
    .bind(doc.z_number)
    .bind(DbDocumentId(id))
    .execute(pool)
    .await
    .expect("set the document's state");
}

fn day(text: &str) -> NaiveDate {
    text.parse().expect("a date")
}

/// A Z report of cash sales only.
fn cash_z(sum: i64, sells: u64) -> Value {
    json!({
        "payments": [{"name": "Готівка", "sum_in_kop": sum, "sum_out_kop": 0, "type_code": "0"}],
        "sell_count": sells,
        "return_count": 0,
    })
}

fn local_numbers(report: &prro::services::period_report::PeriodReport) -> Vec<i64> {
    report.z_reports.iter().map(|z| z.local_number).collect()
}

// ── the sums ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_z_reports_of_the_period_are_summed_by_what_each_of_them_reports() {
    let (_dir, pool, shift) = pool().await;
    let tax = |tx: i64, txpr: &str, smi: i64, smo: i64, txi: i64, txo: i64| {
        json!({"tx": tx, "tx_short_form": false, "txpr": txpr, "txal": 0, "txty": 0,
               "dtpr": "0.00", "smi": smi, "smo": smo, "txi": txi, "txo": txo})
    };
    let first = json!({
        "payments": [
            {"name": "Готівка", "sum_in_kop": 10_000, "sum_out_kop": 500, "type_code": "0"},
            {"name": "Картка", "sum_in_kop": 20_000, "sum_out_kop": 0, "type_code": "1"},
            // The same name under the old wire type is its own row.
            {"name": "Кредит", "sum_in_kop": 700, "sum_out_kop": 0, "type_code": "2"},
        ],
        "tax_summaries": [tax(1, "20.00", 24_000, 500, 4_000, 83), tax(3, "7.00", 6_700, 0, 438, 0)],
        "service_sums": [{"name": "SERVICE_IN", "sum_in_kop": 5_000, "sum_out_kop": 0}],
        "epz": {"epc": 1, "epcs": 0, "epsm": 3_000},
        "sell_count": 4,
        "return_count": 1,
    });
    let second = json!({
        "payments": [
            {"name": "Готівка", "sum_in_kop": 1_000, "sum_out_kop": 0, "type_code": "0"},
            {"name": "Кредит", "sum_in_kop": 300, "sum_out_kop": 100, "type_code": "1"},
        ],
        "tax_summaries": [tax(1, "20.00", 1_200, 100, 200, 17)],
        "service_sums": [
            {"name": "SERVICE_IN", "sum_in_kop": 1_000, "sum_out_kop": 0},
            {"name": "SERVICE_OUT", "sum_in_kop": 0, "sum_out_kop": 7_000},
        ],
        "epz": {"epc": 2, "epcs": 0, "epsm": 4_500},
        "sell_count": 2,
        "return_count": 1,
    });
    store(&pool, shift, FN, Doc::z(5, "2026-12-01T10:00:00Z", first)).await;
    store(&pool, shift, FN, Doc::z(9, "2026-12-02T10:00:00Z", second)).await;

    let report = period_report(&pool, FN, day("2026-12-01"), day("2026-12-02"))
        .await
        .expect("report");

    assert_eq!(report.fiscal_number, FN);
    assert_eq!(
        (report.from.as_str(), report.to.as_str()),
        ("2026-12-01", "2026-12-02")
    );
    assert_eq!(report.z_count, 2);
    assert_eq!((report.sell_count, report.return_count), (6, 2));
    let payment = |type_code: &str, name: &str, sum_in_kop, sum_out_kop| PeriodPayment {
        type_code: type_code.into(),
        name: name.into(),
        sum_in_kop,
        sum_out_kop,
        ..PeriodPayment::default()
    };
    assert_eq!(
        report.payments,
        vec![
            payment("0", "Готівка", 11_000, 500),
            payment("1", "Картка", 20_000, 0),
            payment("1", "Кредит", 300, 100),
            payment("2", "Кредит", 700, 0),
        ]
    );
    let tax_row = |tx, txpr: &str, smi, smo, txi, txo| PeriodTax {
        tx,
        tx_short_form: false,
        txpr: txpr.into(),
        dtpr: "0.00".into(),
        txal: 0,
        txty: 0,
        smi,
        smo,
        txi,
        txo,
        // No excise rate in these groups: each Z's excise (`DTI` / `DTO`) is 0.
        dti: Some(0),
        dto: Some(0),
    };
    assert_eq!(
        report.tax_summaries,
        vec![
            tax_row(1, "20.00", 25_200, 600, 4_200, 100),
            tax_row(3, "7.00", 6_700, 0, 438, 0),
        ]
    );
    assert_eq!(
        report.service_cash,
        vec![
            PeriodServiceCash {
                name: "SERVICE_IN".into(),
                sum_in_kop: 6_000,
                sum_out_kop: 0
            },
            PeriodServiceCash {
                name: "SERVICE_OUT".into(),
                sum_in_kop: 0,
                sum_out_kop: 7_000
            },
        ]
    );
    assert_eq!(
        report.cash_advances,
        Some(PeriodCashAdvances {
            count: 3,
            sum_kop: 7_500
        })
    );
    let z = &report.z_reports[0];
    assert_eq!(
        (
            z.local_number,
            z.z_report_number,
            z.date.as_str(),
            z.fiscal_number_of_document.as_deref()
        ),
        (5, Some(5), "2026-12-01", Some("srv"))
    );
}

#[tokio::test]
async fn a_tax_group_whose_rate_changed_is_two_rows() {
    let (_dir, pool, shift) = pool().await;
    let z = |txpr: &str, dtpr: &str| {
        json!({
            "tax_summaries": [{"tx": 1, "tx_short_form": false, "txpr": txpr, "txal": 0, "txty": 0,
                               "dtpr": dtpr, "smi": 100, "smo": 0, "txi": 10, "txo": 0}],
            "sell_count": 1, "return_count": 0,
        })
    };
    store(
        &pool,
        shift,
        FN,
        Doc::z(1, "2026-12-01T10:00:00Z", z("20.00", "0.00")),
    )
    .await;
    store(
        &pool,
        shift,
        FN,
        Doc::z(2, "2026-12-02T10:00:00Z", z("14.00", "0.00")),
    )
    .await;
    store(
        &pool,
        shift,
        FN,
        Doc::z(3, "2026-12-03T10:00:00Z", z("14.00", "5.00")),
    )
    .await;
    store(
        &pool,
        shift,
        FN,
        Doc::z(4, "2026-12-04T10:00:00Z", z("14.00", "5.00")),
    )
    .await;

    let report = period_report(&pool, FN, day("2026-12-01"), day("2026-12-04"))
        .await
        .unwrap();

    let rows: Vec<(&str, &str, i64)> = report
        .tax_summaries
        .iter()
        .map(|t| (t.txpr.as_str(), t.dtpr.as_str(), t.smi))
        .collect();
    assert_eq!(
        rows,
        vec![
            ("14.00", "0.00", 100),
            ("14.00", "5.00", 200),
            ("20.00", "0.00", 100)
        ]
    );
}

/// A Z of «ГБ» (group 5: VAT 0 %, excise 5 % inside the price), as the converter stores it.
fn excise_z(smi: i64, smo: i64, dtpr: &str) -> Value {
    json!({
        "payments": [{"name": "Готівка", "sum_in_kop": smi, "sum_out_kop": smo, "type_code": "0"}],
        "tax_summaries": [{"tx": 5, "tx_short_form": false, "txpr": "0.00", "txal": 2, "txty": 0,
                           "dtpr": dtpr, "smi": smi, "smo": smo, "txi": 0, "txo": 0}],
        "sell_count": 1,
        "return_count": u32::from(smo != 0),
    })
}

/// `DTI` / `DTO` of the `<TXS TX="5">` row of the Z the SIGNER builds from `body` (its own
/// parse and builder); 0 when not written (the protocol leaves a zero out).
fn signed_excise(body: &Value) -> (i64, i64) {
    let xml = prro::services::write_path::stage_sign::z_report_xml_from_json_for_testing(
        prro::xml::DocumentHeader::with_defaults(FN, "12345678", 1, "20261201100000", ""),
        1,
        &body.to_string(),
    )
    .expect("the signer builds the Z");
    let xml: String = xml.iter().map(|&b| b as char).collect();
    let row = xml
        .split("<TXS ")
        .nth(1)
        .and_then(|s| s.split('>').next())
        .expect("the <TXS> row")
        .to_string();
    let attr = |name: &str| {
        row.split(' ')
            .find_map(|a| a.strip_prefix(&format!("{name}=\"")))
            .map_or(0, |v| v.trim_end_matches('"').parse().expect("a number"))
    };
    (attr("DTI"), attr("DTO"))
}

/// The period's excise of a group is the sum of what each Z carried (`DTI` / `DTO` of each
/// signed Z), as its VAT is the sum of each Z's — not the excise of the summed turnover, which
/// rounds otherwise (5 % inside 2.00 is 0.10 per Z; inside 4.00 it is 0.19).
#[tokio::test]
async fn the_excise_of_the_period_is_the_sum_of_each_z_s() {
    let (_dir, pool, shift) = pool().await;
    let (first, second) = (excise_z(200, 100, "5.00"), excise_z(200, 0, "5.00"));
    store(
        &pool,
        shift,
        FN,
        Doc::z(1, "2026-12-01T10:00:00Z", first.clone()),
    )
    .await;
    store(
        &pool,
        shift,
        FN,
        Doc::z(2, "2026-12-02T10:00:00Z", second.clone()),
    )
    .await;

    let report = period_report(&pool, FN, day("2026-12-01"), day("2026-12-02"))
        .await
        .expect("report");

    let (a, b) = (signed_excise(&first), signed_excise(&second));
    assert_eq!((a, b), ((10, 5), (10, 0)), "the fixture");
    assert_eq!(
        signed_excise(&excise_z(400, 100, "5.00")),
        (19, 5),
        "the fixture tells the two rules apart"
    );
    let t = &report.tax_summaries[..];
    assert_eq!(t.len(), 1, "one group, one rate: one row");
    assert_eq!((t[0].smi, t[0].smo), (400, 100));
    assert_eq!((t[0].dti, t[0].dto), (Some(a.0 + b.0), Some(a.1 + b.1)));
}

/// A Z whose excise cannot be computed from its rates (a hand-made body — the signer could not
/// have built it) does not fail the period report: its row says so (`None`), and only printing
/// that row refuses. Another row of the period keeps its excise.
#[tokio::test]
async fn an_excise_that_cannot_be_computed_is_none_not_a_number_and_not_a_failure() {
    let (_dir, pool, shift) = pool().await;
    let (good, bad) = (excise_z(200, 0, "5.00"), excise_z(300, 0, ""));
    store(
        &pool,
        shift,
        FN,
        Doc::z(1, "2026-12-01T10:00:00Z", good.clone()),
    )
    .await;
    store(&pool, shift, FN, Doc::z(2, "2026-12-01T11:00:00Z", bad)).await;

    let report = period_report(&pool, FN, day("2026-12-01"), day("2026-12-01"))
        .await
        .expect("the period report itself does not need the excise");

    let rows: Vec<(&str, i64, Option<i64>, Option<i64>)> = report
        .tax_summaries
        .iter()
        .map(|t| (t.dtpr.as_str(), t.smi, t.dti, t.dto))
        .collect();
    let (dti, dto) = signed_excise(&good);
    assert_eq!(
        rows,
        vec![("", 300, None, None), ("5.00", 200, Some(dti), Some(dto))]
    );
}

// ── which days ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_z_report_belongs_to_its_calendar_day_in_kyiv() {
    let (_dir, pool, shift) = pool().await;
    // Winter (+2): 21:59:59 UTC is still the 6th in Kyiv, 22:00:00 UTC is already the 7th.
    store(
        &pool,
        shift,
        FN,
        Doc::z(1, "2026-12-06T21:59:59Z", cash_z(100, 1)),
    )
    .await;
    store(
        &pool,
        shift,
        FN,
        Doc::z(2, "2026-12-06T22:00:00Z", cash_z(200, 1)),
    )
    .await;
    // Summer (+3): 21:00:00 UTC on the 1st of July is the 2nd in Kyiv.
    store(
        &pool,
        shift,
        FN,
        Doc::z(3, "2026-07-01T20:59:59Z", cash_z(400, 1)),
    )
    .await;
    store(
        &pool,
        shift,
        FN,
        Doc::z(4, "2026-07-01T21:00:00Z", cash_z(800, 1)),
    )
    .await;

    let on = |date: &'static str| {
        let pool = pool.clone();
        async move {
            local_numbers(
                &period_report(&pool, FN, day(date), day(date))
                    .await
                    .unwrap(),
            )
        }
    };
    assert_eq!(on("2026-12-06").await, vec![1]);
    assert_eq!(on("2026-12-07").await, vec![2]);
    assert_eq!(on("2026-07-01").await, vec![3]);
    assert_eq!(on("2026-07-02").await, vec![4]);
    assert_eq!(on("2026-12-08").await, Vec::<i64>::new());
}

#[tokio::test]
async fn both_ends_of_the_period_are_included_and_nothing_outside_it() {
    let (_dir, pool, shift) = pool().await;
    for (lnd, at) in [
        (1, "2026-12-01T10:00:00Z"),
        (2, "2026-12-02T10:00:00Z"),
        (3, "2026-12-03T10:00:00Z"),
        (4, "2026-12-04T10:00:00Z"),
    ] {
        store(&pool, shift, FN, Doc::z(lnd, at, cash_z(100, 1))).await;
    }

    let report = period_report(&pool, FN, day("2026-12-02"), day("2026-12-03"))
        .await
        .unwrap();

    assert_eq!(local_numbers(&report), vec![2, 3]);
    assert_eq!(report.payments[0].sum_in_kop, 200);
    assert_eq!(report.sell_count, 2);
}

#[tokio::test]
async fn a_period_without_z_reports_is_an_empty_report() {
    let (_dir, pool, shift) = pool().await;
    store(
        &pool,
        shift,
        FN,
        Doc::z(1, "2026-12-01T10:00:00Z", cash_z(100, 1)),
    )
    .await;

    let report = period_report(&pool, FN, day("2026-11-01"), day("2026-11-30"))
        .await
        .unwrap();

    assert_eq!(report.z_count, 0);
    assert!(report.z_reports.is_empty() && report.payments.is_empty());
    assert!(report.tax_summaries.is_empty() && report.service_cash.is_empty());
    assert_eq!(report.cash_advances, None);
    assert_eq!((report.sell_count, report.return_count), (0, 0));
}

#[tokio::test]
async fn a_period_that_ends_before_it_starts_is_refused() {
    let (_dir, pool, _shift) = pool().await;

    match period_report(&pool, FN, day("2026-12-02"), day("2026-12-01")).await {
        Err(PeriodReportError::InvertedPeriod { from, to }) => {
            assert_eq!((from, to), (day("2026-12-02"), day("2026-12-01")))
        }
        other => panic!("got {other:?}"),
    }
    // One day is a period.
    period_report(&pool, FN, day("2026-12-02"), day("2026-12-02"))
        .await
        .unwrap();
}

// ── which documents ────────────────────────────────────────────────────────

#[tokio::test]
async fn only_z_reports_of_this_register_that_count_in_turnover_are_summed() {
    let (_dir, pool, shift) = pool().await;
    let at = "2026-12-01T10:00:00Z";
    // Counted: acknowledged; issued offline and not delivered yet.
    store(&pool, shift, FN, Doc::z(1, at, cash_z(1, 1))).await;
    store(
        &pool,
        shift,
        FN,
        Doc {
            state: "OFFLINE_LOCAL_ACK",
            // An empty number from DPS is no number.
            server_fiscal_no: Some(""),
            offline_fiscal_no: Some(77),
            ..Doc::z(2, at, cash_z(2, 1))
        },
    )
    .await;
    // Not counted: rejected by DPS; held for manual reconciliation; never issued (no number
    // from DPS); an offline one that was cancelled.
    store(
        &pool,
        shift,
        FN,
        Doc {
            state: "REJECTED",
            ..Doc::z(3, at, cash_z(4, 1))
        },
    )
    .await;
    store(
        &pool,
        shift,
        FN,
        Doc {
            state: "REQUIRES_MANUAL_RECONCILIATION",
            ..Doc::z(4, at, cash_z(8, 1))
        },
    )
    .await;
    store(
        &pool,
        shift,
        FN,
        Doc {
            state: "SENDING",
            server_fiscal_no: None,
            ..Doc::z(5, at, cash_z(16, 1))
        },
    )
    .await;
    store(
        &pool,
        shift,
        FN,
        Doc {
            state: "CANCELLED",
            server_fiscal_no: None,
            offline_fiscal_no: Some(78),
            ..Doc::z(6, at, cash_z(32, 1))
        },
    )
    .await;
    // Not a Z report at all — a sale whose stored content happens to have the same fields.
    store(
        &pool,
        shift,
        FN,
        Doc {
            doc_type: DocType::Sell,
            ..Doc::z(7, at, cash_z(64, 1))
        },
    )
    .await;
    // Another register's Z report.
    fn_repo::insert(
        &pool,
        &NewFnConfig {
            fiscal_number: "4000000002".into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .expect("the other register");
    store(&pool, shift, "4000000002", Doc::z(1, at, cash_z(128, 1))).await;

    let report = period_report(&pool, FN, day("2026-12-01"), day("2026-12-01"))
        .await
        .unwrap();

    assert_eq!(local_numbers(&report), vec![1, 2]);
    assert_eq!(report.payments[0].sum_in_kop, 3);
    // An undelivered offline Z report is named by its offline number.
    assert_eq!(
        report.z_reports[1].fiscal_number_of_document.as_deref(),
        Some("77")
    );
}

// ── what cannot be summed ──────────────────────────────────────────────────

#[tokio::test]
async fn a_z_report_that_cannot_be_read_fails_the_report_and_is_named() {
    let (_dir, pool, shift) = pool().await;
    store(
        &pool,
        shift,
        FN,
        Doc::z(1, "2026-12-01T10:00:00Z", cash_z(100, 1)),
    )
    .await;
    store(
        &pool,
        shift,
        FN,
        Doc::z(4, "2026-12-01T11:00:00Z", json!({"payments": "none"})),
    )
    .await;

    match period_report(&pool, FN, day("2026-12-01"), day("2026-12-01")).await {
        Err(PeriodReportError::MalformedZ { lnd, .. }) => assert_eq!(lnd, 4),
        other => panic!("got {other:?}"),
    }
    // Outside the period it is not read at all.
    let earlier = period_report(&pool, FN, day("2026-11-30"), day("2026-11-30"))
        .await
        .unwrap();
    assert_eq!(earlier.z_count, 0);
}

#[tokio::test]
async fn a_z_report_with_an_unreadable_date_fails_the_report() {
    let (_dir, pool, shift) = pool().await;
    store(&pool, shift, FN, Doc::z(3, "yesterday", cash_z(100, 1))).await;

    match period_report(&pool, FN, day("2026-12-01"), day("2026-12-01")).await {
        Err(PeriodReportError::BadTimestamp { lnd, value }) => {
            assert_eq!((lnd, value.as_str()), (3, "yesterday"))
        }
        other => panic!("got {other:?}"),
    }
}

#[tokio::test]
async fn a_sum_that_does_not_fit_is_an_error_not_a_wrong_number() {
    let (_dir, pool, shift) = pool().await;
    store(
        &pool,
        shift,
        FN,
        Doc::z(1, "2026-12-01T10:00:00Z", cash_z(i64::MAX, 1)),
    )
    .await;
    store(
        &pool,
        shift,
        FN,
        Doc::z(2, "2026-12-01T11:00:00Z", cash_z(1, 1)),
    )
    .await;

    assert!(matches!(
        period_report(&pool, FN, day("2026-12-01"), day("2026-12-01")).await,
        Err(PeriodReportError::SumOverflow)
    ));
}

// ── the command line ───────────────────────────────────────────────────────

fn prro(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .env("RUST_LOG", "error")
        .output()
        .expect("the prro binary must start")
}

fn write_config(dir: &Path) -> PathBuf {
    let slashes = |p: PathBuf| p.display().to_string().replace('\\', "/");
    let cfg = dir.join("prro.toml");
    std::fs::write(
        &cfg,
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\nsecure_db_path = \"{}\"\n\n\
             [admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n",
            slashes(dir.join("main.db")),
            slashes(dir.join("secure.db")),
        ),
    )
    .unwrap();
    cfg
}

#[tokio::test]
async fn the_command_prints_the_report_as_json_and_changes_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = write_config(dir.path());
    let main = open_pool(&dir.path().join("main.db"))
        .await
        .expect("open main");
    let shift = open_shift(&main).await;
    store(
        &main,
        shift,
        FN,
        Doc::z(1, "2026-12-01T10:00:00Z", cash_z(12_345, 2)),
    )
    .await;
    let rows_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(&main)
        .await
        .unwrap();
    let config = config.to_str().unwrap();

    // The pool above is still open — the command reads beside a live user of the database.
    let output = prro(&[
        "period-report",
        "--config",
        config,
        "--fn",
        FN,
        "--from",
        "2026-12-01",
        "--to",
        "2026-12-01",
    ]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("JSON on stdout");
    assert_eq!(report["z_count"], 1);
    assert_eq!(report["sell_count"], 2);
    assert_eq!(report["payments"][0]["sum_in_kop"], 12_345);
    assert_eq!(report["z_reports"][0]["date"], "2026-12-01");
    let rows_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(&main)
        .await
        .unwrap();
    assert_eq!(rows_after, rows_before);
    assert!(
        !dir.path().join("main.db.pid").exists(),
        "the report takes no process lock"
    );

    // A period given the wrong way round, and a date that is not one, are refused.
    let inverted = prro(&[
        "period-report",
        "--config",
        config,
        "--fn",
        FN,
        "--from",
        "2026-12-02",
        "--to",
        "2026-12-01",
    ]);
    assert!(!inverted.status.success());
    assert!(inverted.stdout.is_empty());
    let not_a_date = prro(&[
        "period-report",
        "--config",
        config,
        "--fn",
        FN,
        "--from",
        "01.12.2026",
        "--to",
        "2026-12-01",
    ]);
    assert!(!not_a_date.status.success());
}
