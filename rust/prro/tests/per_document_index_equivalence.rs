//! **Migration 046 and the D5 gate's new statement return exactly what the old ones did**
//! (bd PRRO_GATE-xbc).
//!
//! The per-document cost fix changed access paths, not answers: two indexes
//! (`ix_fd_fn_in_flight`, `ix_fd_shift_fn_lnd`) and, in
//! `fiscal_documents::exists_blocking_non_issued_sibling_tx`, one redundant `state IN (…)` term
//! that lets the planner use the first of them. This file proves it differentially over random
//! ledgers — several registers, every document state and type, `lnd` gaps, documents without a
//! shift or filed under another register's shift, NULL / empty fiscal numbers, NULL parameters:
//!
//! - every statement whose plan the indexes change returns the SAME rows in the SAME order with
//!   the indexes and without them (they are dropped inside a transaction that is rolled back) —
//!   order matters for the statements with `LIMIT 1` and no `ORDER BY`;
//! - the D5 gate's NEW statement on the new schema returns the same rows as its OLD statement on
//!   the old schema, and the production function answers what the old statement + `is_issued`
//!   answered;
//! - the plans really differ (so both access paths were exercised, not the same one twice).
//!
//! `FUZZ_CASES` scales the number of ledgers (default 100, ~10 s in a debug build).

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection, SqlitePool, TypeInfo, ValueRef};

use prro::db::models::enums::FiscalMode;
use prro::db::models::ids::DocumentId;
use prro::db::open_pool;
use prro::db::repositories::fiscal_documents as fd;
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::tx::with_immediate;

const REGISTERS: [&str; 3] = ["4000000001", "4000000002", "4000000003"];
const UNKNOWN_REGISTER: &str = "4999999999";

const STATES: [&str; 14] = [
    "PREPARED",
    "SIGNED",
    "ENCRYPTED",
    "SENDING",
    "SENT",
    "KVT1",
    "KVT2",
    "ACK",
    "OFFLINE_LOCAL_ACK",
    "REJECTED",
    "CANCELLED",
    "ERROR_RETRYABLE",
    "REQUIRES_MANUAL_RECONCILIATION",
    "ABORTED",
];

/// Weighted so the in-flight states and the boundary documents are common.
const DOC_TYPES: [&str; 16] = [
    "SELL",
    "SELL",
    "SELL",
    "SELL",
    "RETURN",
    "SHIFT_OPEN",
    "SHIFT_OPEN",
    "SHIFT_CLOSE",
    "SERVICE_IN",
    "SERVICE_OUT",
    "CASH_WITHDRAWAL",
    "CASH_ADVANCE_EPZ",
    "Z_REPORT",
    "OFFLINE_SESSION_BEGIN",
    "OFFLINE_SESSION_BEGIN",
    "OFFLINE_SESSION_END",
];

// ─── the statements, verbatim from the source ────────────────────────────────

/// `exists_blocking_non_issued_sibling_tx` BEFORE bd PRRO_GATE-xbc.
const D5_OLD: &str = "SELECT state, offline_fiscal_no, server_fiscal_no \
         FROM fiscal_documents \
         WHERE fiscal_number = ? \
           AND state IN ('PREPARED','SIGNED','ENCRYPTED','SENDING','ERROR_RETRYABLE') \
           AND (? IS NULL OR document_id != ?) \
           AND (? IS NULL OR lnd < ?)";

/// `exists_blocking_non_issued_sibling_tx` now (src/db/repositories/fiscal_documents.rs).
const D5_NEW: &str = "SELECT state, offline_fiscal_no, server_fiscal_no \
         FROM fiscal_documents \
         WHERE fiscal_number = ? \
           AND state IN ('PREPARED','SIGNED','ENCRYPTED','SENDING','SENT','KVT1','KVT2','ERROR_RETRYABLE') \
           AND state IN ('PREPARED','SIGNED','ENCRYPTED','SENDING','ERROR_RETRYABLE') \
           AND (? IS NULL OR document_id != ?) \
           AND (? IS NULL OR lnd < ?)";

/// `list_pending_for_fn` (fiscal_documents.rs) — the convergence tick and boot.
const LIST_PENDING: &str = r#"SELECT document_id    as "document_id: DbDocumentId",
                  fiscal_number,
                  lnd,
                  state           as "state: DbDocState",
                  doc_type        as "doc_type: DbDocType",
                  server_fiscal_no,
                  submission_attempted_at,
                  backend_profile_id,
                  transport_profile_id,
                  previous_hash         as "previous_hash: Vec<u8>",
                  z_report_number,
                  unsigned_xml_sha256   as "unsigned_xml_sha256: Vec<u8>",
                  signing_inputs_pinned_at,
                  signed_by_cashier_id  as "signed_by_cashier_id: DbCashierId",
                  signing_config_snapshot_id
           FROM fiscal_documents
           WHERE fiscal_number = ?
             AND state IN ('PREPARED','SIGNED','ENCRYPTED','SENDING','SENT','KVT1','KVT2','ERROR_RETRYABLE')
           ORDER BY lnd, created_at, document_id"#;

/// `counted_shift_receipts` (fiscal_documents.rs) — every sum of a shift: the Z, the drawer, cash on
/// hand; with `NAMED_BY_A_STANDING_Z_SQL` in its place.
const SHIFT_RECEIPTS: &str = "SELECT document_id, doc_type, payload_json, signing_config_snapshot_id, \
                state, offline_fiscal_no, server_fiscal_no, \
                (CASE WHEN state = 'SENDING' THEN EXISTS ( \
        SELECT 1 FROM audit_log a \
        JOIN json_each(a.event_payload_json, '$.documents') n \
        JOIN fiscal_documents z \
          ON z.fiscal_number = fiscal_documents.fiscal_number \
         AND z.shift_id = fiscal_documents.shift_id \
         AND lower(hex(z.document_id)) = json_extract(a.event_payload_json, '$.z_document_id') \
        WHERE a.entity_type = 'shift' AND a.entity_id = lower(hex(fiscal_documents.shift_id)) \
          AND a.event_type = 'Z_OVER_UNCONFIRMED_DOCUMENT' \
          AND json_extract(n.value, '$.document_id') = lower(hex(fiscal_documents.document_id)) \
          AND (NOT (z.state = 'REQUIRES_MANUAL_RECONCILIATION' AND z.chain_superseded_at IS NOT NULL) \
               AND NOT (z.state IN ('CANCELLED','ABORTED') OR (z.state = 'REJECTED' AND COALESCE(z.server_fiscal_no, '') = '')))) \
                ELSE 0 END) AS named_by_a_standing_z \
         FROM fiscal_documents \
         WHERE fiscal_number = ? AND shift_id = ? \
           AND doc_type IN ('SELL','RETURN','SERVICE_IN','SERVICE_OUT','CASH_ADVANCE_EPZ') \
         ORDER BY lnd";

/// `list_shift_pending_receipts_for_z_quiescence` (fiscal_documents.rs).
const Z_QUIESCENCE: &str = "SELECT document_id, state \
         FROM fiscal_documents \
         WHERE fiscal_number = ? AND shift_id = ? \
           AND doc_type IN ('SELL','RETURN','SERVICE_IN','SERVICE_OUT','CASH_ADVANCE_EPZ') \
           AND ( \
                 state IN ('PREPARED','SIGNED','ENCRYPTED','SENDING','SENT', \
                           'KVT1','KVT2','ERROR_RETRYABLE') \
                 OR ( \
                   state = 'REQUIRES_MANUAL_RECONCILIATION' \
                   AND offline_fiscal_no IS NULL \
                   AND server_fiscal_no IS NOT NULL AND server_fiscal_no != '' \
                 ) \
               ) \
         ORDER BY lnd";

/// `active_boundary_doc_state_tx` (fiscal_documents.rs) — `LIMIT 1`, no `ORDER BY`.
const BOUNDARY: &str = "SELECT state FROM fiscal_documents \
         WHERE fiscal_number = ? AND shift_id = ? AND doc_type = ? \
           AND state NOT IN ( \
               'REJECTED','ABORTED','CANCELLED','REQUIRES_MANUAL_RECONCILIATION' \
           ) \
         LIMIT 1";

/// The stuck-BEGIN backstop (src/services/write_path/inline.rs) — a join, `LIMIT 1`, no
/// `ORDER BY`.
const STUCK_BEGIN: &str = "SELECT fd.state FROM fiscal_documents fd \
         JOIN node_state ns ON ns.fiscal_number = fd.fiscal_number \
         WHERE fd.fiscal_number = ? AND fd.doc_type = 'OFFLINE_SESSION_BEGIN' \
           AND fd.shift_id = ns.current_shift_id \
           AND fd.state IN ('PREPARED','SIGNED','ENCRYPTED','SENDING','ERROR_RETRYABLE') \
         LIMIT 1";

/// The 24-hour shift budget (src/services/time_budget.rs) — joins on the shift only.
const SHIFT_BUDGET: &str = "SELECT fd.business_ts \
         FROM fiscal_documents fd \
         JOIN node_state ns ON ns.current_shift_id = fd.shift_id \
         WHERE ns.fiscal_number = ? AND fd.doc_type = 'SHIFT_OPEN' \
         ORDER BY fd.lnd ASC LIMIT 1";

// ─── random ledgers ──────────────────────────────────────────────────────────

/// xorshift64* — deterministic per seed, no dependency.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let mut b = [0u8; N];
        for x in b.iter_mut() {
            *x = self.next() as u8;
        }
        b
    }
}

struct Ledger {
    /// (register, shift ids) — every register has 1..=3 shifts.
    shifts: Vec<(String, Vec<[u8; 16]>)>,
    /// (document id, lnd) of every document.
    documents: Vec<([u8; 16], i64)>,
    max_lnd: i64,
}

async fn clear(pool: &SqlitePool) {
    for table in ["fiscal_documents", "node_state", "shifts"] {
        sqlx::query(&format!("DELETE FROM {table}"))
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn seed_ledger(pool: &SqlitePool, rng: &mut Rng) -> Ledger {
    clear(pool).await;
    let mut shifts = Vec::new();
    for (r, register) in REGISTERS.iter().enumerate() {
        let n = 1 + rng.below(3);
        let mut ids = Vec::new();
        for k in 0..n {
            let id: [u8; 16] = rng.bytes();
            // At most one open shift per register (ux_shifts_one_open_per_fn): the last one.
            let state = if k + 1 == n && rng.chance(70) {
                "OPENED"
            } else {
                "CLOSED"
            };
            sqlx::query(
                "INSERT INTO shifts (shift_id, fiscal_number, serial, state, open_mode, \
                     cash_balance_kop, opened_by_cashier_id) VALUES (?, ?, ?, ?, 'ONLINE', 0, 'c')",
            )
            .bind(&id[..])
            .bind(*register)
            .bind((r as i64) * 10 + k as i64 + 1)
            .bind(state)
            .execute(pool)
            .await
            .unwrap();
            ids.push(id);
        }
        shifts.push((register.to_string(), ids));
    }
    let all_shifts: Vec<[u8; 16]> = shifts.iter().flat_map(|(_, s)| s.clone()).collect();
    let mut documents = Vec::new();
    let mut max_lnd = 0;
    for (register, own_shifts) in &shifts {
        let count = rng.below(26);
        let mut lnd = 1 + rng.below(4) as i64;
        for _ in 0..count {
            let document_id: [u8; 16] = rng.bytes();
            let request_id: [u8; 16] = rng.bytes();
            let shift: Option<[u8; 16]> = match rng.below(10) {
                0 => None,
                1 => Some(*rng.pick(&all_shifts)), // filed under another register's shift
                _ => Some(*rng.pick(own_shifts)),
            };
            let state = if rng.chance(40) {
                *rng.pick(&["PREPARED", "SIGNED", "SENDING", "ERROR_RETRYABLE", "SENT"])
            } else {
                *rng.pick(&STATES)
            };
            let offline_fiscal_no: Option<i64> = rng.chance(35).then(|| rng.below(1000) as i64);
            let server_fiscal_no: Option<String> = match rng.below(4) {
                0 => None,
                1 => Some(String::new()),
                _ => Some(format!("S-{}", rng.below(1000))),
            };
            let created_at = *rng.pick(&[
                "2026-01-01 10:00:00",
                "2026-01-01 10:00:01",
                "2026-01-02 09:00:00",
            ]);
            let unsigned: Option<[u8; 32]> = rng.chance(80).then(|| rng.bytes());
            sqlx::query(
                "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, shift_id, \
                     lnd, doc_type, state, backend_profile_id, transport_profile_id, fs_mode, \
                     business_ts, server_fiscal_no, offline_fiscal_no, payload_json, \
                     payload_sha256_canonical, source_sha256, unsigned_xml_sha256, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, 'b', 't', ?, ?, ?, ?, '{}', ?, ?, ?, ?)",
            )
            .bind(&document_id[..])
            .bind(&request_id[..])
            .bind(register)
            .bind(shift.map(|s| s.to_vec()))
            .bind(lnd)
            .bind(*rng.pick(&DOC_TYPES))
            .bind(state)
            .bind(*rng.pick(&["ONLINE", "OFFLINE"]))
            .bind(format!("2026-01-0{}T10:00:00Z", 1 + rng.below(9)))
            .bind(server_fiscal_no)
            .bind(offline_fiscal_no)
            .bind(&rng.bytes::<32>()[..])
            .bind(&rng.bytes::<32>()[..])
            .bind(unsigned.map(|u| u.to_vec()))
            .bind(created_at)
            .execute(pool)
            .await
            .unwrap();
            documents.push((document_id, lnd));
            max_lnd = max_lnd.max(lnd);
            lnd += 1 + rng.below(3) as i64;
        }
        if rng.chance(80) {
            let current: Option<[u8; 16]> = match rng.below(10) {
                0 => None,
                1 => Some(*rng.pick(&all_shifts)),
                _ => Some(*rng.pick(own_shifts)),
            };
            sqlx::query(
                "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, \
                     next_lnd, backend_profile_id, transport_profile_id) \
                 VALUES (?, 'ONLINE', 'OPENED', ?, 1, 'b', 't')",
            )
            .bind(register)
            .bind(current.map(|s| s.to_vec()))
            .execute(pool)
            .await
            .unwrap();
        }
    }
    Ledger {
        shifts,
        documents,
        max_lnd,
    }
}

// ─── running a statement ─────────────────────────────────────────────────────

#[derive(Clone, Debug)]
enum Param {
    Text(Option<String>),
    Blob(Option<Vec<u8>>),
    Int(Option<i64>),
}

fn cell(row: &SqliteRow, i: usize) -> String {
    let raw = row.try_get_raw(i).unwrap();
    if raw.is_null() {
        return "NULL".into();
    }
    match raw.type_info().name() {
        "INTEGER" => row.get::<i64, _>(i).to_string(),
        "TEXT" => format!("'{}'", row.get::<String, _>(i)),
        "BLOB" => format!("x{:02x?}", row.get::<Vec<u8>, _>(i)),
        other => format!("<{other}>"),
    }
}

async fn run(conn: &mut SqliteConnection, sql: &str, params: &[Param]) -> Vec<Vec<String>> {
    // Not cached: the same text is run before and after the indexes are dropped, and each run
    // must be planned against the schema it runs on.
    let mut q = sqlx::query(sql).persistent(false);
    for p in params {
        q = match p.clone() {
            Param::Text(v) => q.bind(v),
            Param::Blob(v) => q.bind(v),
            Param::Int(v) => q.bind(v),
        };
    }
    q.fetch_all(&mut *conn)
        .await
        .unwrap_or_else(|e| panic!("{e}\n{sql}"))
        .iter()
        .map(|r| (0..r.len()).map(|i| cell(r, i)).collect())
        .collect()
}

async fn plan(conn: &mut SqliteConnection, sql: &str) -> String {
    // Not cached: an EXPLAIN statement is never re-prepared after a schema change.
    sqlx::query(&format!("EXPLAIN QUERY PLAN {sql}"))
        .persistent(false)
        .fetch_all(&mut *conn)
        .await
        .unwrap()
        .iter()
        .map(|r| r.get::<String, _>("detail"))
        .collect::<Vec<_>>()
        .join(" / ")
}

/// Random parameter sets for every statement over this ledger.
fn cases(rng: &mut Rng, ledger: &Ledger) -> Vec<(&'static str, &'static str, Vec<Param>)> {
    let mut out = Vec::new();
    let register = |rng: &mut Rng| {
        if rng.chance(10) {
            UNKNOWN_REGISTER.to_string()
        } else {
            rng.pick(&REGISTERS).to_string()
        }
    };
    let all_shifts: Vec<[u8; 16]> = ledger.shifts.iter().flat_map(|(_, s)| s.clone()).collect();
    for _ in 0..12 {
        let fn_id = register(rng);
        let shift = if rng.chance(10) {
            rng.bytes::<16>().to_vec()
        } else {
            rng.pick(&all_shifts).to_vec()
        };
        out.push((
            "LIST_PENDING",
            LIST_PENDING,
            vec![Param::Text(Some(fn_id.clone()))],
        ));
        out.push((
            "SHIFT_RECEIPTS",
            SHIFT_RECEIPTS,
            vec![
                Param::Text(Some(fn_id.clone())),
                Param::Blob(Some(shift.clone())),
            ],
        ));
        out.push((
            "Z_QUIESCENCE",
            Z_QUIESCENCE,
            vec![
                Param::Text(Some(fn_id.clone())),
                Param::Blob(Some(shift.clone())),
            ],
        ));
        out.push((
            "BOUNDARY",
            BOUNDARY,
            vec![
                Param::Text(Some(fn_id.clone())),
                Param::Blob(Some(shift)),
                Param::Text(Some(
                    rng.pick(&["OFFLINE_SESSION_BEGIN", "OFFLINE_SESSION_END"])
                        .to_string(),
                )),
            ],
        ));
        out.push((
            "STUCK_BEGIN",
            STUCK_BEGIN,
            vec![Param::Text(Some(fn_id.clone()))],
        ));
        out.push(("SHIFT_BUDGET", SHIFT_BUDGET, vec![Param::Text(Some(fn_id))]));
    }
    out
}

/// D5 parameter sets: (register, self document id, self lnd) — NULLs, real ids of this and
/// other registers, unknown ids, `lnd` below / inside / above the ledger.
fn d5_cases(rng: &mut Rng, ledger: &Ledger) -> Vec<(String, Option<[u8; 16]>, Option<i64>)> {
    let mut out = Vec::new();
    for _ in 0..24 {
        let fn_id = if rng.chance(10) {
            UNKNOWN_REGISTER.to_string()
        } else {
            rng.pick(&REGISTERS).to_string()
        };
        let self_id = match rng.below(4) {
            0 => None,
            1 => Some(rng.bytes()),
            _ if !ledger.documents.is_empty() => Some(rng.pick(&ledger.documents).0),
            _ => None,
        };
        let self_lnd = match rng.below(5) {
            0 => None,
            1 if !ledger.documents.is_empty() => Some(rng.pick(&ledger.documents).1),
            _ => Some(rng.below(ledger.max_lnd as u64 + 4) as i64 - 1),
        };
        out.push((fn_id, self_id, self_lnd));
    }
    out
}

fn d5_params(fn_id: &str, self_id: Option<[u8; 16]>, self_lnd: Option<i64>) -> Vec<Param> {
    let id = Param::Blob(self_id.map(|b| b.to_vec()));
    vec![
        Param::Text(Some(fn_id.to_string())),
        id.clone(),
        id,
        Param::Int(self_lnd),
        Param::Int(self_lnd),
    ]
}

fn sorted(mut rows: Vec<Vec<String>>) -> Vec<Vec<String>> {
    rows.sort();
    rows
}

const DROP_046: &str = "DROP INDEX ix_fd_fn_in_flight; DROP INDEX ix_fd_shift_fn_lnd;";

#[tokio::test]
async fn migration_046_and_the_new_d5_statement_change_no_answer() {
    let dir = tempfile::tempdir().unwrap();
    let pool = open_pool(&dir.path().join("equivalence.db")).await.unwrap();
    for register in REGISTERS {
        fn_repo::insert(
            &pool,
            &NewFnConfig {
                fiscal_number: register.into(),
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
        .unwrap();
    }
    let ledgers: u64 = std::env::var("FUZZ_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100);

    // The plans differ with and without the indexes (both access paths are exercised).
    {
        let mut conn = pool.acquire().await.unwrap();
        let new_plans: Vec<String> = {
            let mut v = Vec::new();
            for sql in [
                D5_NEW,
                LIST_PENDING,
                SHIFT_RECEIPTS,
                STUCK_BEGIN,
                SHIFT_BUDGET,
            ] {
                v.push(plan(&mut conn, sql).await);
            }
            v
        };
        sqlx::raw_sql("BEGIN").execute(&mut *conn).await.unwrap();
        sqlx::raw_sql(DROP_046).execute(&mut *conn).await.unwrap();
        let mut old_plans = Vec::new();
        for sql in [
            D5_NEW,
            LIST_PENDING,
            SHIFT_RECEIPTS,
            STUCK_BEGIN,
            SHIFT_BUDGET,
        ] {
            old_plans.push(plan(&mut conn, sql).await);
        }
        sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
        assert!(
            new_plans[0].contains("ix_fd_fn_in_flight"),
            "{}",
            new_plans[0]
        );
        assert!(
            new_plans[1].contains("ix_fd_fn_in_flight"),
            "{}",
            new_plans[1]
        );
        for p in &new_plans[2..] {
            assert!(p.contains("ix_fd_shift_fn_lnd"), "{p}");
        }
        for (new, old) in new_plans.iter().zip(&old_plans) {
            assert_ne!(new, old, "the indexes change this plan");
        }
    }

    let mut compared = 0usize;
    let mut non_empty = 0usize;
    let mut multi_row = 0usize;
    let mut d5_true = 0usize;
    for seed in 0..ledgers {
        let mut rng = Rng::new(seed + 1);
        let ledger = seed_ledger(&pool, &mut rng).await;
        let cases = cases(&mut rng, &ledger);
        let d5 = d5_cases(&mut rng, &ledger);
        let mut conn = pool.acquire().await.unwrap();

        // With migration 046.
        let mut with_046 = Vec::new();
        for (_, sql, params) in &cases {
            with_046.push(run(&mut conn, sql, params).await);
        }
        let mut d5_new = Vec::new();
        for (fn_id, self_id, self_lnd) in &d5 {
            d5_new.push(run(&mut conn, D5_NEW, &d5_params(fn_id, *self_id, *self_lnd)).await);
        }

        // Without it: the old schema, the old D5 statement.
        sqlx::raw_sql("BEGIN").execute(&mut *conn).await.unwrap();
        sqlx::raw_sql(DROP_046).execute(&mut *conn).await.unwrap();
        for ((name, sql, params), new_rows) in cases.iter().zip(&with_046) {
            let old_rows = run(&mut conn, sql, params).await;
            assert_eq!(
                &old_rows, new_rows,
                "ledger seed {seed}: {name} {params:?} answered differently with migration 046"
            );
            compared += 1;
            non_empty += usize::from(!old_rows.is_empty());
            multi_row += usize::from(old_rows.len() > 1);
        }
        let mut d5_old = Vec::new();
        for ((fn_id, self_id, self_lnd), new_rows) in d5.iter().zip(&d5_new) {
            let old_rows = run(&mut conn, D5_OLD, &d5_params(fn_id, *self_id, *self_lnd)).await;
            let new_on_old_schema =
                run(&mut conn, D5_NEW, &d5_params(fn_id, *self_id, *self_lnd)).await;
            assert_eq!(
                sorted(old_rows.clone()),
                sorted(new_rows.clone()),
                "ledger seed {seed}: D5 ({fn_id}, {self_id:?}, {self_lnd:?}) old statement on the \
                 old schema vs new statement on the new schema"
            );
            assert_eq!(
                sorted(old_rows.clone()),
                sorted(new_on_old_schema),
                "ledger seed {seed}: D5 new statement on the old schema"
            );
            d5_old.push(old_rows);
        }
        sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
        drop(conn);

        // The production function answers what the old statement + `is_issued` answered.
        for ((fn_id, self_id, self_lnd), old_rows) in d5.iter().zip(&d5_old) {
            let expected = old_rows.iter().any(|r| {
                let state = r[0].trim_matches('\'');
                let ofn = (r[1] != "NULL").then(|| r[1].parse::<i64>().unwrap());
                let sfn = (r[2] != "NULL").then(|| r[2].trim_matches('\'').to_string());
                !fd::is_issued(state, ofn, sfn.as_deref())
            });
            let (fn_owned, id, lnd) = (
                fn_id.clone(),
                self_id.map(DocumentId::from_bytes),
                *self_lnd,
            );
            let got = with_immediate(&pool, move |tx| {
                Box::pin(async move {
                    Ok(fd::exists_blocking_non_issued_sibling_tx(tx, &fn_owned, id, lnd).await?)
                })
            })
            .await
            .unwrap();
            assert_eq!(
                got, expected,
                "ledger seed {seed}: the D5 gate ({fn_id}, {self_id:?}, {self_lnd:?})"
            );
            d5_true += usize::from(got);
        }
    }
    // The generator is not degenerate: many answers are non-empty (several with more than one
    // row, so order is compared too), and the gate both blocks and passes.
    let d5_total = ledgers as usize * 24;
    eprintln!(
        "{compared} statement answers compared ({non_empty} non-empty, {multi_row} with several \
         rows); the D5 gate blocked {d5_true} of {d5_total}"
    );
    assert!(
        non_empty * 4 > compared,
        "{non_empty} non-empty of {compared}"
    );
    assert!(
        multi_row * 10 > compared,
        "{multi_row} multi-row of {compared}"
    );
    assert!(
        d5_true > d5_total / 10 && d5_true < d5_total * 9 / 10,
        "the gate blocked {d5_true} of {d5_total}"
    );
}
