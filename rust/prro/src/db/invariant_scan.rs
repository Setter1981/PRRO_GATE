//! Invariant scan — SQL post-conditions over the fiscal ledger.
//!
//! Test/ops tooling (audit pass-2, 2026-06-11): after ANY scenario — a
//! targeted test, a kill-point run, a soak, a chaos session — one call
//! checks the WHOLE set of ledger-level legal invariants at once, instead
//! of each test re-asserting the subset it remembered to ask about:
//!
//!   1. `lnd` unique per FN (no double issuance; drift-guard for the
//!      `ux_fd_fn_lnd` index surviving future migrations).
//!   2. No doc resting in `SENDING` — Pattern B's intent-marker must
//!      never be a quiescent state (boot recovery downgrades it).
//!   3. Every `ACK` carries a non-empty `server_fiscal_no` AND a
//!      persisted `KVT1_RAW` evidence blob (HIGH-C5-2).
//!   4. The MAC chain holds: walking signed docs by `lnd`, each doc's
//!      `previous_hash` equals the seed left by the previous ACK; the
//!      final seed equals `node_state.last_known_unsigned_xml_sha256`.
//!      Each doc's own hash is the one its journal says it was signed with —
//!      a re-chained offline tail only with its `OFFLINE_TAIL_RECHAINED` row.
//!      One link may wait for that re-chain: the first document a «not accepted —
//!      deliver the rest» ruling kept, while it never left.
//!   5. A terminally-failed inbox row (`REJECTED` or `ERROR`) never
//!      coexists with an ACCEPTED ledger doc for the same `request_id`
//!      (replay would short-circuit `Failed` for a fiscalized receipt —
//!      the AUD-1 hazard).
//!   6. Offline codes are consistent: consumption is all-or-nothing
//!      (`consumed_at` ⇔ `consumed_by_document_id`), every doc-side
//!      `offline_fiscal_no` is backed by a code row consumed by THAT
//!      doc, and no two docs share one `(fn, offline_fiscal_no)`.
//!
//! **Quiescence contract**: the scan describes a system AT REST. Run it
//! after scenarios complete (drain finished, no in-flight worker). A
//! scenario that deliberately leaves in-flight state filters the report
//! via [`scan`]'s returned list rather than using [`assert_clean`].
//!
//! Read-only; never inside a `with_immediate` (invariant #1).

#![cfg(any(test, feature = "test-support"))]

use sqlx::SqlitePool;

use crate::db::repositories::fiscal_documents::{
    pass_back_over_superseded, ruled_out_sql, stands_sql, superseded_documents,
};
use crate::services::write_path::types::hex_encode_lower;

/// One detected breach of a ledger-level invariant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Violation {
    /// Two+ fiscal documents share one `(fiscal_number, lnd)`.
    DuplicateLnd {
        fiscal_number: String,
        lnd: i64,
        count: i64,
    },
    /// A doc rests in `SENDING` — the Pattern B intent marker leaked
    /// into quiescence (boot recovery must downgrade it).
    StuckSending { document_id_hex: String },
    /// A doc rests in a PRE-SEND pipeline state {`PREPARED`, `SIGNED`,
    /// `ENCRYPTED`} at a QUIESCENT boundary — a leaked write-path artifact.
    /// The inline pass must flow such a doc to SENDING / OFFLINE_LOCAL_ACK, or
    /// (on a pre-issuance refusal) to the `Aborted` terminal, within ONE
    /// transaction-bounded pass; it must NEVER rest here.  Durable enforcement
    /// of the ledger-only pin — the pre-send extension of [`StuckSending`].
    /// (`ERROR_RETRYABLE` / `SENT` / `KVT1` / `KVT2` / `OFFLINE_LOCAL_ACK` are
    /// EXCLUDED — they legitimately rest: retry-parked / awaiting DPS /
    /// offline-issued.)
    StuckNonTerminalDoc {
        document_id_hex: String,
        state: String,
    },
    /// Terminal `ACK` without a non-empty DPS `server_fiscal_no`.
    AckWithoutServerFiscalNo { document_id_hex: String },
    /// **A.3 PR-C (D3 backstop below ACK, AUD-L2-F4)** — an ONLINE-origin doc
    /// (`offline_fiscal_no IS NULL`) resting in an ISSUED-lane state
    /// `SENT`/`KVT1`/`KVT2` with a NULL/empty `server_fiscal_no`.  Under
    /// advance-at-SEND the sfn is stamped at the `Sending → Sent` CAS, so an
    /// issued-lane online row MUST carry it (D3, [`fiscal_documents::is_issued`]);
    /// a missing sfn means the row claims an issued state it never reached.  The
    /// existing `AckWithoutServerFiscalNo` (3a) owns the ACK tip; this extends
    /// the guard down the SENT/KVT1/KVT2 lane.
    OnlineIssuedStateWithoutServerFiscalNo {
        document_id_hex: String,
        state: String,
    },
    /// Terminal `ACK` without a persisted `KVT1_RAW` evidence blob.
    AckWithoutKvt1Raw { document_id_hex: String },
    /// A signed doc's `previous_hash` does not extend the chain seed
    /// left by the previous ACK at that point of the lnd walk.
    ChainBreak {
        fiscal_number: String,
        lnd: i64,
        expected_hex: String,
        found_hex: String,
    },
    /// The walk's final seed differs from
    /// `node_state.last_known_unsigned_xml_sha256`.
    ChainSeedMismatch {
        fiscal_number: String,
        walk_hex: String,
        node_state_hex: String,
    },
    /// Terminally-failed inbox row (`REJECTED` or `ERROR`) + ACCEPTED
    /// (`ACK`/`OFFLINE_LOCAL_ACK`) ledger doc for the same `request_id` —
    /// a fiscalized receipt whose request was closed as refused.  Replay
    /// answers it by the document (`runtime/ingress/replay.rs`); nothing may
    /// write such a row.  The status set is the terminally-failed one replay
    /// knows (`"REJECTED" | "ERROR"`, AUD-L8-2).
    RejectedInboxWithAcceptedDoc {
        request_id_hex: String,
        doc_state: String,
    },
    /// Offline code half-consumed: `consumed_at` and
    /// `consumed_by_document_id` must be both set or both NULL.
    OfflineCodeHalfConsumed {
        fiscal_number: String,
        code_lnd: i64,
    },
    /// A doc carries `offline_fiscal_no` with no code row consumed by
    /// THAT doc — the offline number is unbacked.
    OfflineFiscalNoUnbacked { document_id_hex: String },
    /// Two+ docs share one `(fiscal_number, offline_fiscal_no)` — an
    /// offline fiscal number was issued twice.
    DuplicateOfflineFiscalNo {
        fiscal_number: String,
        offline_fiscal_no: i64,
        count: i64,
    },
    /// M2-05 / M2-X3: an offline-origin doc (`offline_fiscal_no` NOT NULL) in any
    /// DRAIN-COHORT state with NULL `offline_session_id` — machine-enforces
    /// `backlog_drain.rs`'s "W7 always stamps offline_session_id" assumption;
    /// such a doc is invisible to the session-scoped drain cohort (silent backlog
    /// leak).  Widened (M2-X3, 2026-06-12) from `OFFLINE_LOCAL_ACK`-only to the
    /// full cohort state set, hence the rename from `…OfflineLocalAckWithout…`.
    OfflineOriginWithoutSession { document_id_hex: String },
    /// **SW-5b (M1-M2 cross-class re-pass, 2026-06-15)** — Mirror-1 desync:
    /// `node_state.shift_state` != the active `shifts.state` for
    /// `current_shift_id`.  The m3b §5 load-bearing mirror invariant
    /// (`node_state.shift_state` MUST equal the active shift row's state) — this
    /// closes the only uncovered load-bearing mirror (Mirror-2 = check 6d,
    /// Mirror-3 = check 5).  Defense-in-depth + forward-compat: catches a desync
    /// when the §16.7 operator-force seam (SW-5a) is wired.
    ShiftStateMirrorDrift {
        fiscal_number: String,
        node_state_shift_state: String,
        shifts_state: String,
    },
    /// A′.3 PR-O3 STOP-O3-1 fix (c) — a pending-drain shift
    /// (`OpenedLocalPendingDrain` / `ClosingLocalPendingDrain`) whose ANCHOR
    /// lifecycle doc is dead: the offline `SHIFT_OPEN` (for OLPD) or the offline
    /// `SHIFT_CLOSE` / `Z_REPORT` (for CLPD) is present only in a terminal
    /// non-issued state (`ABORTED` / `REJECTED` / `CANCELLED`) or ruled out by a
    /// person (`fiscal_documents::is_ruled_out`), with NO live
    /// anchor (a `PREPARED` / `SIGNED` mid-flight doc, an issued
    /// `OFFLINE_LOCAL_ACK` / `ACK`, or one in manual reconciliation nobody ruled
    /// on: the tax service may have it).  Such a shift can never fire its only exit
    /// (edge 5 / 13 needs the anchor to drain) — the orphan wedge fix (b) /
    /// boot SW-2 escalate to `RequiresManualReconciliation`.  DETECTOR ONLY
    /// (read-only): the auto-heal lives in the runtime / boot escalation, not
    /// here; this makes the pre-escalation window (best-effort runtime failure
    /// before the boot re-run) OBSERVABLE at a quiescent boundary.
    OrphanedPendingDrainShift {
        fiscal_number: String,
        shift_id_hex: String,
        state: String,
    },
    /// bd `PRRO_GATE-4j3w` — a shift recorded `CLOSED` whose closing documents (`SHIFT_CLOSE` /
    /// `Z_REPORT`) are ALL dead, as [`Self::OrphanedPendingDrainShift`] judges them: nothing of it
    /// can have closed the shift at the tax service, which holds it open, and nobody is told. A
    /// closed shift with no closing document at all is not this (a rolled-back opening, edges
    /// 16 / 17, leaves one).
    ClosedShiftWithDeadClosingDocuments {
        fiscal_number: String,
        shift_id_hex: String,
    },
    /// **L0 INV-21 — cash-anchor drift**.  The opening `cash_balance_kop` stored
    /// in the current open shift's row diverges from the re-derived opening
    /// (re-derived by re-walking all prior closed shifts' receipts, each shift's
    /// opening under the cash mode it was opened in — `shifts.opening_cash_mode`,
    /// migration 052: CARRY takes the carry, RESET starts from 0).  This can
    /// only happen if the opening was written incorrectly at open-time or if a
    /// closed shift's `cash_balance_kop` was tampered with.
    ///
    /// `stored` = the shift row's `cash_balance_kop`; `re_derived` = the value
    /// computed from the journal.  DETECTOR ONLY (report + alert; do NOT auto-heal
    /// — drift here means the journal and the stored anchor disagree, requiring
    /// human investigation).
    CashAnchorDrift {
        fiscal_number: String,
        stored: i64,
        re_derived: i64,
    },
    /// An `ABORTED` document over a `SUBMITTED_UNKNOWN` reservation whose evidence is NOT the
    /// never-left `NoResponse{LocalHandshakeFailure}` (or that is not applied). The deliberate
    /// inconsistency of a send that never left — the certainty says "unknown", the
    /// transport-minted evidence proves the request was never written, the gateway acted on
    /// the evidence (`delivery_reservation::is_never_left_evidence`) — is clean ONLY with that
    /// evidence: any other "unknown" outcome may have reached the tax service, and aborting its
    /// document would lose a receipt the server may hold.
    AbortedOverSubmittedUnknown {
        document_id_hex: String,
        evidence: String,
    },
    /// ES-1 (the excise stamp ledger, migration 055) — a SALE / RETURN document's payload carries
    /// a markable excise stamp (`items[*].excise_stamps`, text of 1–64 characters without a control
    /// character — `excise_stamp_marks::MARKABLE_STAMP_SQL`) for which the
    /// document has no mark: the write path (or the 055 backfill, for older documents) did not
    /// record it.
    ExciseStampNotMarked {
        document_id_hex: String,
        stamp: String,
    },
    /// ES-1 — a mark naming a document whose payload does not carry its stamp, or that is not a
    /// SALE / RETURN.
    ExciseMarkNotInPayload { mark_id: i64, stamp: String },
    /// ES-2 — a mark inconsistent with what it names: its kind with its document's type, its
    /// register with its document's, its scope with its register's mode, or its
    /// `admitted_over_mark_id` with an EARLIER holding (`SOLD` / `SEEDED`) mark of the same stamp
    /// and scope (only a `SOLD` mark is admitted over another). (`RELEASED` / `SEEDED` marks
    /// naming no document is the table's own CHECK.)
    ExciseMarkMismatch { mark_id: i64, what: String },
    /// HS-1 (the header snapshot, migration 056) — a document that names no header snapshot
    /// (`header_snapshot_id` NULL): the place that minted it did not pin the header it was
    /// issued under. Reported by [`documents_without_header_snapshot`], NOT by [`scan`] (see
    /// there why).
    DocumentWithoutHeaderSnapshot { document_id_hex: String },
    /// HS-2 — a document whose header snapshot is not one of ITS register's: another register's,
    /// or a row that does not exist.
    HeaderSnapshotNotOfItsRegister {
        document_id_hex: String,
        what: String,
    },
    /// A document's own hash is not the one its journal says it was signed with: its `doc_signed`
    /// row, then each row that replaced the signature (`MAC_RECOVERY_RESIGNED`,
    /// `OFFLINE_TAIL_RECHAINED`). A re-chain without its row — or with a row naming another printed
    /// hash — is this: the hash on the customer's paper would be lost.
    HashNotOfItsSigning {
        document_id_hex: String,
        journal_hex: String,
        found_hex: String,
    },
    /// O1 (design "a new shift during a long outage") — a detached shift (closed offline, not the
    /// register's current one) waits for exactly ONE closing document, issued offline in the
    /// register's live offline session: that is what the drain delivers and closes it by. `live` —
    /// its closing documents that are not dead ([`Self::OrphanedPendingDrainShift`]'s question);
    /// `in_live_session` — how many of them are offline documents of a session of the register that
    /// is not finished. Any detached shift, one in manual reconciliation after a stop included.
    DetachedShiftWithoutItsZ {
        fiscal_number: String,
        shift_id_hex: String,
        state: String,
        live: i64,
        in_live_session: i64,
    },
    /// O2 — more than one WORKING shift of a register: being opened, open, or closing online (the
    /// states migration 053's `ux_shifts_one_working_per_fn` counts; a drift-guard for it).
    SeveralWorkingShifts { fiscal_number: String, count: i64 },
    /// O3 — the register's current shift (`node_state.current_shift_id`) is not its newest one: a
    /// working shift that is not current, or a detached shift newer than the current one.
    ShiftNewerThanTheCurrent {
        fiscal_number: String,
        shift_id_hex: String,
        state: String,
    },
    /// O4 — a shift opened beside a detached one did not take its drawer (operator's decision 1 of
    /// 2026-12-20: the opening is the drawer of the shift not yet delivered; from nothing under
    /// `RESET`). Judged pair by pair, by the drawer as it was when the next shift opened — for the
    /// pairs check 16 does not reach: it compares the register's current open shift only.
    DetachedDrawerNotHandedOn {
        fiscal_number: String,
        /// The shift opened beside the detached one.
        shift_id_hex: String,
        stored: i64,
        handed_on: i64,
    },
    /// An offline session with more than one END that is, or may still become, the real one (bd
    /// `PRRO_GATE-ljsc`): the next attempt is made only when every earlier one is dead.
    /// `first_key` — the idempotency key of the session's first END.
    SeveralStandingSessionEnds {
        fiscal_number: String,
        first_key: String,
        count: usize,
    },
}

/// What the journal says about the documents' own hashes ([`signed_hashes`]).
struct SignedHashes {
    /// The hash each document was signed with LAST, by document id (both lower hex).
    current: std::collections::HashMap<String, String>,
    /// Every hash a re-chain replaced → the hash that replaced it.
    rechained: std::collections::HashMap<String, String>,
    violations: Vec<Violation>,
}

impl SignedHashes {
    /// Where the chain element whose hash was `hash` is now: `hash` itself unless a re-chain of the
    /// undelivered tail replaced it (maybe more than once).
    fn follow(&self, hash: &Option<Vec<u8>>) -> Option<Vec<u8>> {
        let mut at = hex_encode_lower(hash.as_ref()?);
        for _ in 0..=self.rechained.len() {
            match self.rechained.get(&at) {
                Some(next) => at = next.clone(),
                None => break,
            }
        }
        (0..at.len() / 2)
            .map(|i| u8::from_str_radix(&at[i * 2..i * 2 + 2], 16).ok())
            .collect()
    }
}

/// Walk the journal's signatures in the order they were written. A re-chain's row must name, as the
/// printed hash, the one the document was signed with until then. A document without a `doc_signed`
/// row (a hand-built fixture) is not judged.
async fn signed_hashes(pool: &SqlitePool) -> sqlx::Result<SignedHashes> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT event_type, entity_id, event_payload_json FROM audit_log \
         WHERE event_type IN ('doc_signed', 'MAC_RECOVERY_RESIGNED', 'OFFLINE_TAIL_RECHAINED') \
         ORDER BY audit_id ASC",
    )
    .fetch_all(pool)
    .await?;
    let mut out = SignedHashes {
        current: Default::default(),
        rechained: Default::default(),
        violations: Vec::new(),
    };
    for (event, entity, payload) in rows {
        let payload: serde_json::Value = payload
            .as_deref()
            .and_then(|p| serde_json::from_str(p).ok())
            .unwrap_or_default();
        if event == "OFFLINE_TAIL_RECHAINED" {
            for d in payload["documents"].as_array().into_iter().flatten() {
                let field = |name: &str| d[name].as_str().unwrap_or_default().to_string();
                let (id, printed, new) = (
                    field("document_id"),
                    field("printed_sha256"),
                    field("new_sha256"),
                );
                if let Some(signed) = out.current.get(&id).filter(|h| **h != printed) {
                    out.violations.push(Violation::HashNotOfItsSigning {
                        document_id_hex: id.clone(),
                        journal_hex: signed.clone(),
                        found_hex: printed.clone(),
                    });
                }
                out.rechained.insert(printed, new.clone());
                out.current.insert(id, new);
            }
            continue;
        }
        let name = match event.as_str() {
            "doc_signed" => "unsigned_xml_sha256",
            _ => "new_unsigned_xml_sha256_hex",
        };
        // The signing's rows name the document as `DocumentId(<uuid>)`.
        let id = entity
            .trim_start_matches("DocumentId(")
            .trim_end_matches(')')
            .replace('-', "");
        if let Some(hash) = payload[name].as_str() {
            out.current.insert(id, hash.to_string());
        }
    }
    Ok(out)
}

fn hex32_opt(b: &Option<Vec<u8>>) -> String {
    match b {
        Some(v) => hex_encode_lower(v),
        None => "<none>".to_string(),
    }
}

/// Chain-walk row: `(lnd, state, previous_hash, unsigned_xml_sha256,
/// offline_fiscal_no, server_fiscal_no, chain_superseded_at)`.  `offline_fiscal_no`
/// (M2-01) marks an offline-origin doc, which issues at `OfflineLocalAck` (not ACK)
/// and so advances the seed from that state onward.  `chain_superseded_at` (migration
/// 039) marks a doc whose MAC contribution was REWOUND away by a `NotAcceptedOffline`
/// completion — historical-issued, but NOT the active chain tip (excluded from the walk).
/// Last, the document's id (lower hex): how a ruling's row names it.
type ChainRow = (
    i64,
    String,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    Option<i64>,
    Option<String>,
    Option<String>,
    String,
);

/// The documents (lower hex) a "not accepted — deliver the rest" ruling left to be delivered: named
/// in the `kept_tail` of its `OPERATOR_COMPLETION` row.
async fn kept_by_a_ruling(pool: &SqlitePool) -> sqlx::Result<std::collections::HashSet<String>> {
    let rows: Vec<(Option<String>,)> = sqlx::query_as(
        "SELECT event_payload_json FROM audit_log WHERE event_type = 'OPERATOR_COMPLETION'",
    )
    .fetch_all(pool)
    .await?;
    let mut kept = std::collections::HashSet::new();
    for (payload,) in rows {
        let payload: serde_json::Value = payload
            .as_deref()
            .and_then(|p| serde_json::from_str(p).ok())
            .unwrap_or_default();
        if payload["resolution"] != "NotAcceptedOfflineDeliverRest" {
            continue;
        }
        for d in payload["kept_tail"].as_array().into_iter().flatten() {
            kept.extend(d["doc"].as_str().map(str::to_string));
        }
    }
    Ok(kept)
}

/// `(previous_hash, own hash)` of an accepted online document.
type AcceptedLink = (Option<Vec<u8>>, Vec<u8>);

/// The first (lower hex) of the documents an ONLINE document's acceptance left to be delivered — the
/// register sold offline over it while its answer was lost (bd `PRRO_GATE-hdgz`), and the `kept_tail`
/// of its `OPERATOR_COMPLETION` row names them — with the accepted document's own link. Only while
/// that document is issued and not ruled out, and only while the WHOLE list holds: what is
/// undelivered after the accepted document, up to the last one named, is exactly the documents
/// named, in their order. (Documents after the last one named were sold after the acceptance; that
/// they and the named ones chain one from another is the walk's own check.)
async fn kept_by_an_acceptance(
    pool: &SqlitePool,
) -> sqlx::Result<std::collections::HashMap<String, AcceptedLink>> {
    type Accepted = (
        String,
        String,
        i64,
        Option<Vec<u8>>,
        Vec<u8>,
        String,
        Option<i64>,
        Option<String>,
    );
    let rows: Vec<Accepted> = sqlx::query_as(
        "SELECT a.event_payload_json, fd.fiscal_number, fd.lnd, fd.previous_hash, \
                fd.unsigned_xml_sha256, fd.state, fd.offline_fiscal_no, fd.server_fiscal_no \
         FROM audit_log a \
         JOIN delivery_reservation r ON lower(hex(r.reservation_id)) = a.entity_id \
         JOIN fiscal_documents fd ON fd.document_id = r.document_id \
         WHERE a.event_type = 'OPERATOR_COMPLETION' AND a.entity_type = 'delivery_reservation' \
           AND json_extract(a.event_payload_json, '$.resolution') = 'Accepted' \
           AND json_extract(a.event_payload_json, '$.kept_tail') IS NOT NULL \
           AND fd.offline_fiscal_no IS NULL AND fd.chain_superseded_at IS NULL \
           AND fd.unsigned_xml_sha256 IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    let mut kept = std::collections::HashMap::new();
    for (payload, fiscal_number, lnd, previous_hash, own_hash, state, offline_no, server_no) in rows
    {
        if !crate::db::repositories::fiscal_documents::is_issued(
            &state,
            offline_no,
            server_no.as_deref(),
        ) {
            continue;
        }
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap_or_default();
        let named: Vec<(String, i64)> = payload["kept_tail"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| Some((d["doc"].as_str()?.to_string(), d["lnd"].as_i64()?)))
            .collect();
        let Some((_, last)) = named.last() else {
            continue;
        };
        let undelivered: Vec<(String, i64)> = sqlx::query_as(
            "SELECT lower(hex(document_id)), lnd FROM fiscal_documents \
             WHERE fiscal_number = ? AND lnd > ? AND lnd <= ? AND state = 'OFFLINE_LOCAL_ACK' \
             ORDER BY lnd ASC",
        )
        .bind(&fiscal_number)
        .bind(lnd)
        .bind(last)
        .fetch_all(pool)
        .await?;
        if undelivered == named {
            kept.insert(named[0].0.clone(), (previous_hash, own_hash));
        }
    }
    Ok(kept)
}

/// THE exemption of a register the tax service no longer holds (`node_state.mode` =
/// `DEREGISTERED`), over the row `owner` with a `fiscal_number`: its ledger is frozen as it was, so
/// the checks that a delivery comes to an end — a `SENDING` document (2), one not sent yet (2b), a
/// shift whose document died before it was delivered (15) — do not judge it. Every other check
/// does: freezing a register breaks no chain, code, mirror or drawer.
fn not_deregistered(owner: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM node_state gone \
                     WHERE gone.fiscal_number = {owner}.fiscal_number \
                       AND gone.mode = 'DEREGISTERED')"
    )
}

/// Run every check; return ALL violations found (empty = clean).
pub async fn scan(pool: &SqlitePool) -> sqlx::Result<Vec<Violation>> {
    let mut out = Vec::new();

    // 1. lnd unique per FN (drift-guard for ux_fd_fn_lnd).
    let dup_lnd: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT fiscal_number, lnd, COUNT(*) FROM fiscal_documents \
         GROUP BY fiscal_number, lnd HAVING COUNT(*) > 1",
    )
    .fetch_all(pool)
    .await?;
    for (fiscal_number, lnd, count) in dup_lnd {
        out.push(Violation::DuplicateLnd {
            fiscal_number,
            lnd,
            count,
        });
    }

    // 2. No quiescent ORPHAN SENDING.  A `SENDING` doc is the Pattern-B intent marker; at a
    // quiescent boundary it must not rest — UNLESS it is a PROVEN operator HOLD: a consistent
    // (document, reservation) pair under a halted node.  CS-3 S7-1: the composed HOLD contract
    // durably rests an offline-origin reject / submitted-unknown doc in `SENDING` + `PENDING_APPLY`
    // pending operator completion.  Exempt ONLY the FULL relational witness — same document_id AND
    // fiscal_number, reservation `OUTCOME_OBSERVED` + `PENDING_APPLY`, that reservation IS the
    // node's ACTIVE, CURRENT-generation one, and the node is halted (STOP_MODE|BLOCKED).  This does
    // NOT weaken the bug-#192 guard; it makes it PRECISE.  Everything else still reds, in particular:
    // SENDING with no reservation; a `CALL_STARTED` (crash-mid-wire) reservation; a stale
    // generation / non-active pointer; a clean `Accepted` stalled pre-apply without STOP; an
    // arbitrary planted `PENDING_APPLY` not matching the active-generation witness.
    // bd `PRRO_GATE-e69` step 3 — the same witness is clean ALSO under an interrupted drain
    // (the register sells offline while the tax service cannot be asked), exactly as production
    // makes that state (review round R5, written out here, not called from production): the node
    // `OFFLINE`; a TRANSIENT hold (`routing_class = 'TransientRetry'`); the document
    // offline-origin and a document of the register's live `OPEN` session; no shift of the
    // register in manual reconciliation (the projection, any shift row); no NC-03 restored mark
    // for the reservation; no verdict for a person over it (the resolver's `HELD_NEEDS_A_PERSON`
    // mark, a resend's `HELD_RESEND_RESULT` with verdict `Refused`). Nothing else loosens.
    //
    // bd `PRRO_GATE-hdgz` — and, with the same exclusions, a document sent ONLINE whose answer was
    // lost, of the types a register sells offline over, while the register's own `OPEN` session
    // stands.
    //
    // bd `PRRO_GATE-6ax5` — and, with the same exclusions, a document of the drain answered `-13`,
    // "this register is not registered" (evidence `Rejected` + `NotRegisteredRro`, offline-origin):
    // the answer is about the register, and the document waits as after a lost answer. The
    // production predicate it mirrors: `delivery_reservation::waits_for_the_tax_service_sql!` with
    // `held_resolution::is_drain_hold`. Any other `Rejected` evidence (`-14` shares the class) stays
    // a violation.
    //
    // And a register the tax service no longer holds is frozen ([`not_deregistered`]).
    let sending: Vec<(String,)> = sqlx::query_as(&format!(
        "SELECT lower(hex(fd.document_id)) FROM fiscal_documents fd \
         WHERE fd.state = 'SENDING' AND {} \
           AND NOT EXISTS ( \
             SELECT 1 FROM delivery_reservation r \
             JOIN node_state ns ON ns.fiscal_number = r.fiscal_number \
             WHERE r.document_id = fd.document_id \
               AND r.fiscal_number = fd.fiscal_number \
               AND r.state = 'OUTCOME_OBSERVED' \
               AND r.apply_state = 'PENDING_APPLY' \
               AND r.reservation_id = ns.active_delivery_reservation_id \
               AND r.authorized_generation = ns.delivery_generation \
               AND (ns.mode IN ('STOP_MODE', 'BLOCKED') \
                    OR (ns.mode = 'OFFLINE' \
                        AND (r.routing_class = 'TransientRetry' \
                             OR (r.evidence_kind = 'Rejected' \
                                 AND r.evidence_text = 'NotRegisteredRro' \
                                 AND fd.offline_fiscal_no IS NOT NULL)) \
                        AND ((fd.offline_fiscal_no IS NOT NULL \
                              AND EXISTS (SELECT 1 FROM offline_sessions os \
                                           WHERE os.offline_session_id = fd.offline_session_id \
                                             AND os.fiscal_number = fd.fiscal_number \
                                             AND os.state = 'OPEN')) \
                             OR (fd.offline_fiscal_no IS NULL \
                                 AND fd.doc_type IN ('SELL', 'RETURN', 'SERVICE_IN', \
                                                     'SERVICE_OUT', 'CASH_ADVANCE_EPZ') \
                                 AND EXISTS (SELECT 1 FROM offline_sessions os \
                                              WHERE os.fiscal_number = fd.fiscal_number \
                                                AND os.state = 'OPEN'))) \
                        AND ns.shift_state <> 'REQUIRES_MANUAL_RECONCILIATION' \
                        AND NOT EXISTS (SELECT 1 FROM shifts sh \
                                         WHERE sh.fiscal_number = fd.fiscal_number \
                                           AND sh.state = 'REQUIRES_MANUAL_RECONCILIATION') \
                        AND NOT EXISTS (SELECT 1 FROM audit_log a \
                             WHERE a.event_type = \
                                   'BOOT_LEDGER_WITHOUT_NODE_STATE_RESERVATION_RESTORED' \
                               AND a.entity_id = r.fiscal_number \
                               AND json_extract(a.event_payload_json, \
                                                '$.restored_reservation_id') \
                                   = lower(hex(r.reservation_id))) \
                        AND NOT EXISTS (SELECT 1 FROM audit_log a \
                             WHERE a.entity_type = 'delivery_reservation' \
                               AND a.entity_id = lower(hex(r.reservation_id)) \
                               AND (a.event_type = 'HELD_NEEDS_A_PERSON' \
                                    OR (a.event_type = 'HELD_RESEND_RESULT' \
                                        AND json_extract(a.event_payload_json, '$.verdict') \
                                            = 'Refused'))))) )",
        not_deregistered("fd")
    ))
    .fetch_all(pool)
    .await?;
    for (document_id_hex,) in sending {
        out.push(Violation::StuckSending { document_id_hex });
    }

    // 2a. An ABORTED document over a SUBMITTED_UNKNOWN reservation is clean ONLY as a send
    // that never left: evidence `NoResponse{LocalHandshakeFailure}`, applied (the abort and the
    // release are one transaction, `delivery_reservation::apply_outcome`).
    let aborted_unknown: Vec<(String, String)> = sqlx::query_as(
        "SELECT lower(hex(fd.document_id)), \
                COALESCE(r.evidence_kind, '<none>') || '/' || COALESCE(r.evidence_text, '<none>') \
                || '/' || COALESCE(r.apply_state, '<none>') \
         FROM fiscal_documents fd \
         JOIN delivery_reservation r ON r.document_id = fd.document_id \
         WHERE fd.state = 'ABORTED' AND r.submission_certainty = 'SUBMITTED_UNKNOWN' \
           AND NOT (r.evidence_kind = 'NoResponse' \
                    AND r.evidence_text = 'LocalHandshakeFailure' \
                    AND r.apply_state = 'APPLIED')",
    )
    .fetch_all(pool)
    .await?;
    for (document_id_hex, evidence) in aborted_unknown {
        out.push(Violation::AbortedOverSubmittedUnknown {
            document_id_hex,
            evidence,
        });
    }

    // 2b. No quiescent PRE-SEND non-terminal {PREPARED, SIGNED, ENCRYPTED}.
    // Like StuckSending (2 above), these are legitimate ONLY while the inline
    // write-path is mid-pass; at this quiescent boundary a resting one is a
    // leaked write-path artifact (the Aborted terminal closes the refusal path).
    // ERROR_RETRYABLE / SENT / KVT1 / KVT2 / OFFLINE_LOCAL_ACK legitimately rest
    // (retry-parked / awaiting DPS / offline-issued) and are EXCLUDED; so is every document of a
    // register the tax service no longer holds ([`not_deregistered`]).
    let pre_send: Vec<(String, String)> = sqlx::query_as(&format!(
        "SELECT lower(hex(fd.document_id)), fd.state FROM fiscal_documents fd \
         WHERE fd.state IN ('PREPARED','SIGNED','ENCRYPTED') AND {}",
        not_deregistered("fd")
    ))
    .fetch_all(pool)
    .await?;
    for (document_id_hex, state) in pre_send {
        out.push(Violation::StuckNonTerminalDoc {
            document_id_hex,
            state,
        });
    }

    // 3a. ACK ⇒ non-empty server_fiscal_no.
    let ack_no_sfn: Vec<(String,)> = sqlx::query_as(
        "SELECT lower(hex(document_id)) FROM fiscal_documents \
         WHERE state = 'ACK' AND (server_fiscal_no IS NULL OR server_fiscal_no = '')",
    )
    .fetch_all(pool)
    .await?;
    for (document_id_hex,) in ack_no_sfn {
        out.push(Violation::AckWithoutServerFiscalNo { document_id_hex });
    }

    // 3a′. A.3 PR-C (D3 backstop below ACK, AUD-L2-F4) — an ONLINE-origin doc
    //      in an ISSUED-lane state SENT/KVT1/KVT2 MUST carry a non-empty
    //      server_fiscal_no (advance-at-SEND stamps it at the Sending→Sent CAS).
    //      `offline_fiscal_no IS NULL` scopes to online-origin (offline rows
    //      issue via offline_fiscal_no and legitimately carry NULL sfn).  3a
    //      above owns the ACK tip; this is the sub-ACK extension of the same
    //      D3 invariant (issued-lane online ⟺ server_fiscal_no set).
    let online_issued_no_sfn: Vec<(String, String)> = sqlx::query_as(
        "SELECT lower(hex(document_id)), state FROM fiscal_documents \
         WHERE state IN ('SENT','KVT1','KVT2') AND offline_fiscal_no IS NULL \
           AND (server_fiscal_no IS NULL OR server_fiscal_no = '')",
    )
    .fetch_all(pool)
    .await?;
    for (document_id_hex, state) in online_issued_no_sfn {
        out.push(Violation::OnlineIssuedStateWithoutServerFiscalNo {
            document_id_hex,
            state,
        });
    }

    // 3b. ACK ⇒ persisted KVT1_RAW evidence (HIGH-C5-2).
    let ack_no_kvt1: Vec<(String,)> = sqlx::query_as(
        "SELECT lower(hex(fd.document_id)) FROM fiscal_documents fd \
         WHERE fd.state = 'ACK' AND NOT EXISTS ( \
            SELECT 1 FROM document_files df \
            WHERE df.document_id = fd.document_id AND df.kind = 'KVT1_RAW')",
    )
    .fetch_all(pool)
    .await?;
    for (document_id_hex,) in ack_no_kvt1 {
        out.push(Violation::AckWithoutKvt1Raw { document_id_hex });
    }

    // 4. MAC chain walk per FN: every SIGNED doc's previous_hash must
    //    equal the seed left by the previous ACK; ACKs advance the seed;
    //    the final seed must equal node_state's projection.
    // 4a. …and every document's own hash is the one its journal says it was signed with.
    let mut signed = signed_hashes(pool).await?;
    out.append(&mut signed.violations);
    let own: Vec<(String, String)> = sqlx::query_as(
        "SELECT lower(hex(document_id)), lower(hex(unsigned_xml_sha256)) FROM fiscal_documents \
         WHERE unsigned_xml_sha256 IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    for (document_id_hex, found_hex) in own {
        if let Some(journal_hex) = signed.current.get(&document_id_hex) {
            if *journal_hex != found_hex {
                out.push(Violation::HashNotOfItsSigning {
                    journal_hex: journal_hex.clone(),
                    document_id_hex,
                    found_hex,
                });
            }
        }
    }
    let fns: Vec<(String, Option<Vec<u8>>)> =
        sqlx::query_as("SELECT fiscal_number, last_known_unsigned_xml_sha256 FROM node_state")
            .fetch_all(pool)
            .await?;
    let kept = kept_by_a_ruling(pool).await?;
    let kept_by_acceptance = kept_by_an_acceptance(pool).await?;
    for (fiscal_number, node_seed) in fns {
        let superseded = superseded_documents(pool, &fiscal_number).await?;
        let docs: Vec<ChainRow> = sqlx::query_as(
            "SELECT lnd, state, previous_hash, unsigned_xml_sha256, offline_fiscal_no, \
                    server_fiscal_no, chain_superseded_at, lower(hex(document_id)) \
             FROM fiscal_documents \
             WHERE fiscal_number = ? AND unsigned_xml_sha256 IS NOT NULL \
             ORDER BY lnd ASC",
        )
        .bind(&fiscal_number)
        .fetch_all(pool)
        .await?;
        let mut expected: Option<Vec<u8>> = None;
        // The unsigned hash of the preceding row THAT MOVED THE SEED when it was signed (issued,
        // superseded or cancelled — not an aborted one), lnd ASC.  Used to verify the
        // internal continuity of the rewound-orphan sub-chain (a `chain_superseded_at` held doc + its
        // `CANCELLED` cohort): each dead doc chained onto its lnd-predecessor at sign time, so a corrupt
        // back-pointer THERE is still a real MAC break even though the doc is voided (audit MAJOR / bd
        // PRRO_GATE-2nk).  Distinct from `expected`, which is the LIVE (active) chain tip.
        let mut prev_row_unsigned: Option<Vec<u8>> = None;
        // bd PRRO_GATE-hpc — durable T=112 seed witnesses (`chain_seed_transitions`).  A replenish
        // advances the seed to a NON-DOCUMENT `Hs` with no ledger row, so a document issued AFTER it
        // legitimately carries `previous_hash = Hs`.  Without re-anchoring, the walk's running
        // `expected` would still hold the PRE-replenish doc hash → a FALSE `ChainBreak` at that doc
        // (empirically reproduced).  Same shape as the 039 marker re-anchor below.  `lnd_at_write` is
        // the FN's `next_lnd` when the replenish ran (the ordinal the NEXT doc takes), so a witness
        // applies to a doc at `lnd >= lnd_at_write`; a doc that already advanced the tip past that
        // ordinal makes the witness stale (`last_advance_ordinal` guard).
        let witnesses: Vec<(i64, Vec<u8>)> = sqlx::query_as(
            "SELECT lnd_at_write, new_seed FROM chain_seed_transitions \
             WHERE fiscal_number = ? ORDER BY lnd_at_write ASC, created_at ASC, rowid ASC",
        )
        .bind(&fiscal_number)
        .fetch_all(pool)
        .await?;
        let mut last_advance_ordinal: i64 = i64::MIN;
        // Whether the walk is inside a REWOUND region: past a `chain_superseded_at` held doc and
        // before the next document that advanced the live tip again.  Inside it an `ABORTED`
        // document has two legitimate back-pointers (see below).
        let mut in_rewound_region = false;
        for (
            lnd,
            state,
            previous_hash,
            unsigned_sha,
            offline_fiscal_no,
            server_fiscal_no,
            chain_superseded_at,
            document_id_hex,
        ) in docs
        {
            // A `chain_superseded_at` doc (migration 039) had its MAC contribution REWOUND away by a
            // `NotAcceptedOffline` completion — historical-issued, but NOT the active chain tip.  Its
            // `previous_hash` is the rewind target (possibly a NON-doc T=112 seed), so it is neither a
            // live link (no active-tip check) nor an advance of `expected` (the seed moved below it).
            // Keyed on the EXPLICIT marker, NOT the RMR state — a general RMR (Sent→NotFound / ER-drain
            // / MacReseed) is not superseded and stays in the active walk (bd PRRO_GATE-2nk).  It IS the
            // cohort's predecessor, so it sets `prev_row_unsigned` for the sub-chain check below.
            //
            // RE-ANCHOR the ACTIVE tip to the rewind target (external re-review MAJOR): the completion
            // rewound the seed to THIS doc's `previous_hash`, so the next ACTIVE doc must chain onto
            // THAT (a possibly-non-doc T=112 seed), NOT the pre-rewind tip.  Without re-anchoring,
            // `expected` would stay stuck at the last pre-marker issued hash → (a) a legit doc chaining
            // onto a non-doc rewind target would FALSE-`ChainBreak`, and worse (b) a doc FORKED off the
            // STALE pre-rewind predecessor would be silently accepted (a lost fork detection — the exact
            // fork this whole fix exists to make detectable).  The marker's OWN back-pointer is NOT
            // checked against `expected` here: a T=112 replenish advanced the seed to `previous_hash`
            // WITHOUT a doc, so that transition is invisible to the walk and cannot be validated from
            // the ledger — only re-anchored onto.  A document that itself chained from a superseded one
            // (kept by a «deliver the rest» ruling, sent and ruled out before any re-chain) was rewound
            // past it, by the ruling and by the active-tip projection alike (one walk back).
            if chain_superseded_at.is_some() {
                expected = pass_back_over_superseded(previous_hash, &superseded).hash;
                last_advance_ordinal = lnd;
                prev_row_unsigned = unsigned_sha;
                in_rewound_region = true;
                continue;
            }
            // A `CANCELLED` doc is the dead `OFFLINE_LOCAL_ACK` cohort of the cohort-cancel: NOT a live
            // link (never checked against / advancing the active tip `expected`), but its `previous_hash`
            // must still chain onto its lnd-predecessor — a corrupt back-pointer in the voided sub-chain
            // is a real break (audit MAJOR).  `ABORTED` stays in the ACTIVE walk (never issued; its
            // `previous_hash` == the live tip, so a wrongly-chained aborted doc still breaks there).
            if state == "CANCELLED" {
                if previous_hash != prev_row_unsigned {
                    out.push(Violation::ChainBreak {
                        fiscal_number: fiscal_number.clone(),
                        lnd,
                        expected_hex: hex32_opt(&prev_row_unsigned),
                        found_hex: hex32_opt(&previous_hash),
                    });
                }
                prev_row_unsigned = unsigned_sha;
                continue;
            }
            // hpc: re-anchor onto the NEWEST T=112 witness that fired at/below this doc's ordinal
            // AND after the last tip advance (a witness the chain already passed must not re-apply).
            if let Some((w_ord, w_seed)) = witnesses
                .iter()
                .rfind(|(o, _)| *o <= lnd && *o > last_advance_ordinal)
            {
                expected = Some(w_seed.clone());
                last_advance_ordinal = *w_ord;
            }
            // An `ABORTED` document (signed, then refused — never issued) inside a rewound region
            // was signed either AFTER the rewind, onto the live tip (`expected`), or BEFORE it, onto
            // the tip as it stood then: the last document of what the rewind later voided
            // (`prev_row_unsigned`).  The second is no break — the abort simply predates the
            // operator's ruling (fuzzer catch: an offline EPZ aborted after signing, then its
            // predecessors cancelled by `NotAcceptedOffline`).  Anything else still is.
            let aborted_before_the_rewind =
                state == "ABORTED" && in_rewound_region && previous_hash == prev_row_unsigned;
            // An `ABORTED` document signed onto an undelivered offline tail that was RE-CHAINED
            // afterwards keeps the back-pointer it was signed with (it is dead, nothing re-signs
            // it), while the element it chained from has a new hash. No break when the recorded
            // re-chain (`OFFLINE_TAIL_RECHAINED`) leads from the one to the other.
            let aborted_before_a_rechain = state == "ABORTED" && {
                let now = signed.follow(&previous_hash);
                now != previous_hash
                    && (now == expected || (in_rewound_region && now == prev_row_unsigned))
            };
            // The first document a «not accepted — deliver the rest» ruling kept chains from the
            // ruled-out document's own hash until the drain re-chains the tail onto what stands
            // before it (`expected`).  No break when ALL hold: the ruling's row names it, its bytes
            // never left (`OFFLINE_LOCAL_ACK`), and between it and the live tip there is nothing but
            // superseded documents.  Once sent, its link must be the re-chained one.
            let kept_and_not_rechained_yet = kept.contains(&document_id_hex)
                && state == "OFFLINE_LOCAL_ACK"
                && previous_hash != expected
                && pass_back_over_superseded(previous_hash.clone(), &superseded).hash == expected;
            // The first of the offline documents sold over an ONLINE one that is accepted now chains
            // from what stood before THAT one until the drain re-chains the tail onto it.  No break
            // when ALL hold: the acceptance's row names it first and names every undelivered document
            // up to its last one, its bytes never left (`OFFLINE_LOCAL_ACK`), it chains from the
            // accepted document's own `previous_hash`, and the accepted document is the live tip
            // right before it (`expected`).
            let sold_over_and_not_rechained_yet = state == "OFFLINE_LOCAL_ACK"
                && kept_by_acceptance
                    .get(&document_id_hex)
                    .is_some_and(|(root, accepted)| {
                        *root == previous_hash && expected.as_ref() == Some(accepted)
                    });
            if previous_hash != expected
                && !aborted_before_the_rewind
                && !aborted_before_a_rechain
                && !kept_and_not_rechained_yet
                && !sold_over_and_not_rechained_yet
            {
                out.push(Violation::ChainBreak {
                    fiscal_number: fiscal_number.clone(),
                    lnd,
                    expected_hex: hex32_opt(&expected),
                    found_hex: hex32_opt(&previous_hash),
                });
            }
            // M2-01 (Fable-locked): the seed advances once per ISSUED doc.
            // Online-origin docs issue at SEND (A.3 advance-at-SEND — see the
            // A.3/C2 note below); offline-origin docs (offline_fiscal_no
            // NOT NULL) issue at OfflineLocalAck and stay "issued" through their
            // drain states — so they advance `expected` from OFFLINE_LOCAL_ACK
            // onward.  This validates the offline chain DURING the offline window
            // (closes M2-03) and stays correct mid-drain (no false ChainBreak
            // when doc#1 is at KVT2 and doc#2 chains off it).  The drain-state
            // set mirrors the drain cohort IN-set (fiscal_documents.rs) —
            // including ERROR_RETRYABLE: a transient send failure parks the doc
            // but it stays issued (M2-01 review F1; keep the two sets in
            // lockstep).
            //
            // **M2-N2b (architect-locked, 2026-06-13)**: REJECTED and
            // REQUIRES_MANUAL_RECONCILIATION are ALSO "issued" for offline-origin
            // docs.  Such a doc ALREADY advanced the local seed at OfflineLocalAck
            // (M2-01) and a successor chained off it (prev = hash(it)) BEFORE the
            // drain rejected / manual-escalated it.  Excluding these from the
            // walk's issued-set would NOT advance `expected` over the rejected
            // predecessor → a FALSE `ChainBreak` at the successor.  Ever-reached-
            // OfflineLocalAck ⇒ seed advanced, regardless of later drain outcome.
            // A.3 / C2 (design v3 §6 step 5): the issued-predicate is now the
            // shared [`fiscal_documents::is_issued`] fn — online-origin issues
            // when `server_fiscal_no` is set (advance-at-SEND, D3), NOT only at
            // `ACK`.  Without this the walk would advance `expected` only over
            // `ACK` docs while `node_state.seed` advanced at SEND → a FALSE
            // `ChainSeedMismatch` on any SENT-resting online doc.  Offline arm
            // unchanged (`OFFLINE_ISSUED_STATES`).  This walk and
            // `active_chain_tip_unsigned_xml_sha256` share `is_issued` → CANNOT
            // diverge on which docs advanced the seed.
            let issued = crate::db::repositories::fiscal_documents::is_issued(
                &state,
                offline_fiscal_no,
                server_fiscal_no.as_deref(),
            );
            if issued {
                expected = unsigned_sha.clone();
                last_advance_ordinal = lnd;
                // The live chain moved on: the rewound region is behind us.
                in_rewound_region = false;
                prev_row_unsigned = unsigned_sha;
            }
            // A document that was NOT issued (ABORTED) never moved the seed, so the document
            // after it chained past it: it is not anyone's predecessor in the sub-chain check.
        }
        // bd PRRO_GATE-2nk — the node seed must equal the ACTIVE chain tip, which after a
        // `NotAcceptedOffline` rewind is the held doc's own `previous_hash` (possibly a non-doc T=112
        // seed), NOT the last issued doc's hash.  Use the SAME projection recovery uses, so the scan
        // and NC-03 boot CANNOT diverge (the pre-fix `node_seed == walk's final expected` check
        // false-positived on the rewound tip).
        let active_tip =
            crate::db::repositories::fiscal_documents::active_chain_tip_unsigned_xml_sha256(
                pool,
                &fiscal_number,
            )
            .await?;
        if node_seed != active_tip {
            out.push(Violation::ChainSeedMismatch {
                fiscal_number,
                walk_hex: hex32_opt(&active_tip),
                node_state_hex: hex32_opt(&node_seed),
            });
        }
    }

    // 5. A terminally-failed inbox row (REJECTED or ERROR) must not coexist
    //    with an accepted ledger doc — a request closed as refused over a
    //    fiscalized receipt (the AUD-1 hazard).  Replay no longer repeats the
    //    lie (`runtime/ingress/replay.rs`: the document answers), but nothing
    //    may write such a row.  The inbox-status set is replay's
    //    terminally-failed one (`"REJECTED" | "ERROR"`); keep the two in
    //    lockstep (AUD-L8-2 — same single-source discipline as
    //    OFFLINE_ISSUED_STATES / M2-N2b).
    let lie: Vec<(String, String)> = sqlx::query_as(
        "SELECT lower(hex(i.request_id)), fd.state \
         FROM ingress_inbox i \
         JOIN fiscal_documents fd ON fd.request_id = i.request_id \
         WHERE i.status IN ('REJECTED', 'ERROR') AND fd.state IN ('ACK', 'OFFLINE_LOCAL_ACK')",
    )
    .fetch_all(pool)
    .await?;
    for (request_id_hex, doc_state) in lie {
        out.push(Violation::RejectedInboxWithAcceptedDoc {
            request_id_hex,
            doc_state,
        });
    }

    // 6a. Offline-code consumption is all-or-nothing.
    let half: Vec<(String, i64)> = sqlx::query_as(
        "SELECT fiscal_number, code_lnd FROM offline_codes \
         WHERE (consumed_at IS NULL) != (consumed_by_document_id IS NULL)",
    )
    .fetch_all(pool)
    .await?;
    for (fiscal_number, code_lnd) in half {
        out.push(Violation::OfflineCodeHalfConsumed {
            fiscal_number,
            code_lnd,
        });
    }

    // 6b. Every doc-side offline_fiscal_no is backed by a code row
    //     consumed by THAT doc.
    let unbacked: Vec<(String,)> = sqlx::query_as(
        "SELECT lower(hex(fd.document_id)) FROM fiscal_documents fd \
         WHERE fd.offline_fiscal_no IS NOT NULL AND NOT EXISTS ( \
            SELECT 1 FROM offline_codes oc \
            WHERE oc.fiscal_number = fd.fiscal_number \
              AND oc.code_lnd = fd.offline_fiscal_no \
              AND oc.consumed_by_document_id = fd.document_id)",
    )
    .fetch_all(pool)
    .await?;
    for (document_id_hex,) in unbacked {
        out.push(Violation::OfflineFiscalNoUnbacked { document_id_hex });
    }

    // 6c. No two docs share one (fn, offline_fiscal_no) — an offline
    //     fiscal number issued twice (the DUR-1 double-consume scenario).
    let dup_off: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT fiscal_number, offline_fiscal_no, COUNT(*) FROM fiscal_documents \
         WHERE offline_fiscal_no IS NOT NULL \
         GROUP BY fiscal_number, offline_fiscal_no HAVING COUNT(*) > 1",
    )
    .fetch_all(pool)
    .await?;
    for (fiscal_number, offline_fiscal_no, count) in dup_off {
        out.push(Violation::DuplicateOfflineFiscalNo {
            fiscal_number,
            offline_fiscal_no,
            count,
        });
    }

    // 6d. M2-05 / M2-X3: no offline-origin doc in the DRAIN-COHORT state set with
    //     NULL offline_session_id — machine-enforce the drain's "W7 always stamps
    //     offline_session_id" assumption (such a doc is invisible to the
    //     session-scoped cohort).  Widened (M2-X3) from OFFLINE_LOCAL_ACK-only to
    //     the cohort set (mirrors `list_drain_candidates_for_fn_ordered_by_lnd`);
    //     `offline_fiscal_no IS NOT NULL` excludes online docs (which never carry
    //     a session) so no legitimate row trips it.
    let no_session: Vec<(String,)> = sqlx::query_as(
        "SELECT lower(hex(document_id)) FROM fiscal_documents \
         WHERE state IN ('OFFLINE_LOCAL_ACK','SENT','KVT1','ERROR_RETRYABLE','KVT2') \
           AND offline_session_id IS NULL AND offline_fiscal_no IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    for (document_id_hex,) in no_session {
        out.push(Violation::OfflineOriginWithoutSession { document_id_hex });
    }

    // Mirror-1 (SW-5b — m3b §5 load-bearing): node_state.shift_state MUST equal
    // the active shifts.state for current_shift_id.  Closes the only uncovered
    // load-bearing mirror (Mirror-2 = check 6d, Mirror-3 = check 5).
    // `current_shift_id IS NOT NULL` excludes the NC-03 / bootstrap NULL-pointer
    // case (no legitimate at-rest row trips it); the scan runs on a quiescent
    // boundary where apply_shift_transition (RS-3 C1) has already synced both
    // sides atomically.
    let mirror_drift: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT ns.fiscal_number, ns.shift_state, s.state \
         FROM node_state ns \
         JOIN shifts s ON s.shift_id = ns.current_shift_id \
         WHERE ns.current_shift_id IS NOT NULL \
           AND ns.shift_state != s.state",
    )
    .fetch_all(pool)
    .await?;
    for (fiscal_number, node_state_shift_state, shifts_state) in mirror_drift {
        out.push(Violation::ShiftStateMirrorDrift {
            fiscal_number,
            node_state_shift_state,
            shifts_state,
        });
    }

    // 15. A′.3 PR-O3 fix (c) — orphaned pending-drain shift.  A shift resting in
    // OpenedLocalPendingDrain / ClosingLocalPendingDrain whose ANCHOR lifecycle
    // doc (SHIFT_OPEN for OLPD; SHIFT_CLOSE / Z_REPORT for CLPD) exists only in a
    // terminal non-issued state (ABORTED / REJECTED / CANCELLED) or ruled out by a
    // person — i.e. NO live
    // anchor (PREPARED/SIGNED mid-flight, or issued OFFLINE_LOCAL_ACK/ACK).  Such
    // a shift can never fire edge 5 / 13; fix (b) / boot SW-2 escalate it to RMR,
    // so at a quiescent boundary this fires ONLY in the pre-escalation window
    // (a best-effort runtime failure before the boot re-run).  Detector only.
    // What is live is the drain's own question (`backlog_drain::dead_anchor_of`). Nobody escalates
    // a shift of a register the tax service no longer holds ([`not_deregistered`]).
    let live = format!(
        "d.shift_id = s.shift_id AND d.state NOT IN ('ABORTED', 'REJECTED', 'CANCELLED') \
         AND NOT {}",
        ruled_out_sql!("d.")
    );
    let orphan_shifts: Vec<(String, Vec<u8>, String)> = sqlx::query_as(&format!(
        "SELECT s.fiscal_number, s.shift_id, s.state \
         FROM shifts s \
         WHERE s.state IN ('OPENED_LOCAL_PENDING_DRAIN', 'CLOSING_LOCAL_PENDING_DRAIN') \
           AND NOT EXISTS ( \
             SELECT 1 FROM fiscal_documents d \
             WHERE {live} \
               AND ( \
                     (s.state = 'OPENED_LOCAL_PENDING_DRAIN' AND d.doc_type = 'SHIFT_OPEN') \
                  OR (s.state = 'CLOSING_LOCAL_PENDING_DRAIN' \
                      AND d.doc_type IN ('SHIFT_CLOSE', 'Z_REPORT')) \
               ) \
           ) AND {}",
        not_deregistered("s")
    ))
    .fetch_all(pool)
    .await?;
    for (fiscal_number, shift_id, state) in orphan_shifts {
        out.push(Violation::OrphanedPendingDrainShift {
            fiscal_number,
            shift_id_hex: hex_encode_lower(&shift_id),
            state,
        });
    }

    // 15b. bd `PRRO_GATE-4j3w` — a shift CLOSED over closing documents that are all dead, by the
    // same question. Except the shift that never was: its opening dead AND nothing of it live — the
    // tax service never heard of it, and it is closed for good (`delivery_resume::unopened_shift`).
    // One live document of any type, and it is a shift like any other.
    let closed_over_dead: Vec<(String, Vec<u8>)> = sqlx::query_as(&format!(
        "SELECT s.fiscal_number, s.shift_id FROM shifts s \
         WHERE s.state = 'CLOSED' \
           AND EXISTS (SELECT 1 FROM fiscal_documents d WHERE d.shift_id = s.shift_id \
                         AND d.doc_type IN ('SHIFT_CLOSE', 'Z_REPORT')) \
           AND NOT EXISTS (SELECT 1 FROM fiscal_documents d WHERE {live} \
                             AND d.doc_type IN ('SHIFT_CLOSE', 'Z_REPORT')) \
           AND NOT (EXISTS (SELECT 1 FROM fiscal_documents d WHERE d.shift_id = s.shift_id \
                              AND d.doc_type = 'SHIFT_OPEN') \
                    AND NOT EXISTS (SELECT 1 FROM fiscal_documents d WHERE {live}))",
    ))
    .fetch_all(pool)
    .await?;
    for (fiscal_number, shift_id) in closed_over_dead {
        out.push(Violation::ClosedShiftWithDeadClosingDocuments {
            fiscal_number,
            shift_id_hex: hex_encode_lower(&shift_id),
        });
    }

    several_standing_ends(pool, &mut out).await?;

    // 16. L0 cash-anchor drift — re-derive the open shift's opening anchor from the journal
    // (every closed shift's counted cash, walked from 0, each shift opening under the cash mode
    // it recorded — `cash_ledger::reconcile_opening_anchor`) and compare it to the stored
    // `cash_balance_kop`.  Drift means a close did not persist its closing drawer (the carry
    // the next shift opens with), the carry was written wrong at open-time, or a closed-shift
    // row was tampered with.
    //
    // ONE skip, for the fuzzer's TEST-ONLY seam `FuzzCtx::force_shift_closed` (the
    // `SellWithClosedShift` precondition): it flips a shift to CLOSED with no closing document
    // and no closing-cash write, so the row keeps its OPENING and the carry after it misses the
    // shift's cash.  See [`closed_by_seam_with_cash`] for the signature and why production
    // cannot produce it.
    //
    // It replaces the former guard (bd `PRRO_GATE-vuw`) "the LATEST closed shift stores 0 and
    // holds counted documents", which was wrong both ways: it saw only the LATEST closed shift
    // (a seam shift followed by an empty rolled-back one slipped past it — fuzzer seed
    // `3457a5d5…`), and a stored 0 over counted documents is exactly what a PRODUCTION close
    // that dropped its closing cash leaves behind from a zero opening — so it MASKED that
    // defect (the offline Z closed by the drain, the held Z ruled Accepted by the operator).
    let fns_for_check16: Vec<(String,)> =
        sqlx::query_as("SELECT DISTINCT fiscal_number FROM node_state")
            .fetch_all(pool)
            .await?;

    for (fiscal_number,) in fns_for_check16 {
        if closed_by_seam_with_cash(pool, &fiscal_number).await? {
            // The test-only force-close seam moved this register's carry — skip.
            continue;
        }

        if let Some((re_derived, stored)) =
            crate::services::cash_ledger::reconcile_opening_anchor(pool, &fiscal_number).await?
        {
            // The one difference that is not drift: receipts named beside a Z that counts them
            // (`Z_OVER_UNCONFIRMED_DOCUMENT`, `z_carries_ruled_out`) that the stored drawer
            // counted the other way than the journal counts them today — exactly their cash, with
            // its sign.
            if re_derived != stored
                && stored - re_derived
                    != recounted_receipts_under_a_z_kop(pool, &fiscal_number).await?
            {
                out.push(Violation::CashAnchorDrift {
                    fiscal_number,
                    stored,
                    re_derived,
                });
            }
        }
    }

    detached_shifts(pool, &mut out).await?;

    excise_stamp_ledger(pool, &mut out).await?;

    // HS-2 (migration 056). A document's header snapshot is one of its own register's.
    let foreign_header: Vec<(String, String)> = sqlx::query_as(
        "SELECT lower(hex(fd.document_id)), \
                CASE WHEN s.id IS NULL \
                     THEN 'header snapshot ' || fd.header_snapshot_id || ' does not exist' \
                     ELSE 'header snapshot ' || s.id || ' is of register ' || s.fn END \
         FROM fiscal_documents fd \
         LEFT JOIN document_header_snapshots s ON s.id = fd.header_snapshot_id \
         WHERE fd.header_snapshot_id IS NOT NULL \
           AND (s.id IS NULL OR s.fn <> fd.fiscal_number)",
    )
    .fetch_all(pool)
    .await?;
    for (document_id_hex, what) in foreign_header {
        out.push(Violation::HeaderSnapshotNotOfItsRegister {
            document_id_hex,
            what,
        });
    }

    Ok(out)
}

/// HS-1 (migration 056) — every document names the header it was issued under: the documents
/// with `header_snapshot_id` NULL ([`Violation::DocumentWithoutHeaderSnapshot`]); empty = clean.
///
/// Its own call, not part of [`scan`]: the scan's own tests and other frozen tests (the CS-1
/// provenance set, `docs/cs1r/`) build synthetic ledgers by raw `INSERT` without a header and
/// assert that [`scan`] finds nothing, so HS-1 inside it would fail them while proving nothing
/// about production. It runs where every document is minted by the production write path: the
/// invariant fuzzer's oracle (`check_mirrors`) and the header snapshot's own tests.
pub async fn documents_without_header_snapshot(pool: &SqlitePool) -> sqlx::Result<Vec<Violation>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT lower(hex(document_id)) FROM fiscal_documents \
         WHERE header_snapshot_id IS NULL ORDER BY fiscal_number, lnd",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(document_id_hex,)| Violation::DocumentWithoutHeaderSnapshot { document_id_hex })
        .collect())
}

/// Check 17 (bd `PRRO_GATE-ljsc`): at most ONE standing END per offline session. It carries no
/// session id, so its attempts are told by their requests' keys: the first one's, then `<key>#2`,
/// `<key>#3`, … "Dead" is written out here, not called from production.
async fn several_standing_ends(pool: &SqlitePool, out: &mut Vec<Violation>) -> sqlx::Result<()> {
    let doubled: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT d.fiscal_number, \
                substr(i.idempotency_key, 1, instr(i.idempotency_key || '#', '#') - 1) AS first_key, \
                COUNT(*) \
         FROM fiscal_documents d JOIN ingress_inbox i ON i.request_id = d.request_id \
         WHERE d.doc_type = 'OFFLINE_SESSION_END' \
           AND d.state NOT IN ('ABORTED', 'CANCELLED') \
           AND NOT (d.state = 'REJECTED' AND TRIM(COALESCE(d.server_fiscal_no, '')) = '') \
           AND NOT (d.state = 'REQUIRES_MANUAL_RECONCILIATION' \
                    AND d.chain_superseded_at IS NOT NULL) \
         GROUP BY d.fiscal_number, first_key HAVING COUNT(*) > 1",
    )
    .fetch_all(pool)
    .await?;
    for (fiscal_number, first_key, count) in doubled {
        out.push(Violation::SeveralStandingSessionEnds {
            fiscal_number,
            first_key,
            count: usize::try_from(count).unwrap_or(usize::MAX),
        });
    }
    Ok(())
}

/// O1–O4 — a register's shifts that stand beside each other during a long outage (design "a new
/// shift during a long outage"). A register without a current shift (no `node_state` row, or a NULL
/// pointer) is not judged: which of its shifts are detached cannot be told. "Detached" is written
/// out here, not called from production.
async fn detached_shifts(pool: &SqlitePool, out: &mut Vec<Violation>) -> sqlx::Result<()> {
    // O1. A detached shift and its one closing document.
    let without_z: Vec<(String, Vec<u8>, String, i64, i64)> = sqlx::query_as(concat!(
        "SELECT s.fiscal_number, s.shift_id, s.state, \
                COUNT(z.document_id) AS live, \
                COUNT(CASE WHEN z.offline_fiscal_no IS NOT NULL AND EXISTS ( \
                        SELECT 1 FROM offline_sessions os \
                        WHERE os.offline_session_id = z.offline_session_id \
                          AND os.fiscal_number = s.fiscal_number \
                          AND os.state IN ('OPENING', 'OPEN', 'DRAINING')) THEN 1 END) AS at_home \
         FROM shifts s \
         JOIN node_state ns ON ns.fiscal_number = s.fiscal_number \
         LEFT JOIN fiscal_documents z ON z.shift_id = s.shift_id \
                AND z.doc_type IN ('Z_REPORT', 'SHIFT_CLOSE') \
                AND z.state NOT IN ('ABORTED', 'REJECTED', 'CANCELLED') AND NOT ",
        ruled_out_sql!("z."),
        " WHERE ns.current_shift_id IS NOT NULL AND s.shift_id <> ns.current_shift_id \
           AND s.state IN ('CLOSING_LOCAL_PENDING_DRAIN', 'REQUIRES_MANUAL_RECONCILIATION') \
         GROUP BY s.shift_id HAVING live <> 1 OR at_home <> 1 ORDER BY s.rowid"
    ))
    .fetch_all(pool)
    .await?;
    for (fiscal_number, shift_id, state, live, in_live_session) in without_z {
        out.push(Violation::DetachedShiftWithoutItsZ {
            fiscal_number,
            shift_id_hex: hex_encode_lower(&shift_id),
            state,
            live,
            in_live_session,
        });
    }

    // O2. One working shift.
    let several: Vec<(String, i64)> = sqlx::query_as(
        "SELECT fiscal_number, COUNT(*) FROM shifts \
         WHERE state IN ('CREATED', 'OPENING', 'OPENED_LOCAL_PENDING_DRAIN', 'OPENED', 'CLOSING') \
         GROUP BY fiscal_number HAVING COUNT(*) > 1",
    )
    .fetch_all(pool)
    .await?;
    for (fiscal_number, count) in several {
        out.push(Violation::SeveralWorkingShifts {
            fiscal_number,
            count,
        });
    }

    // O3. The current shift is the newest.
    let newer: Vec<(String, Vec<u8>, String)> = sqlx::query_as(
        "SELECT s.fiscal_number, s.shift_id, s.state FROM shifts s \
         JOIN node_state ns ON ns.fiscal_number = s.fiscal_number \
         JOIN shifts c ON c.shift_id = ns.current_shift_id \
         WHERE s.shift_id <> c.shift_id \
           AND (s.state IN ('CREATED', 'OPENING', 'OPENED_LOCAL_PENDING_DRAIN', 'OPENED', \
                            'CLOSING') \
                OR (s.state IN ('CLOSING_LOCAL_PENDING_DRAIN', 'REQUIRES_MANUAL_RECONCILIATION') \
                    AND s.rowid > c.rowid)) \
         ORDER BY s.rowid",
    )
    .fetch_all(pool)
    .await?;
    for (fiscal_number, shift_id, state) in newer {
        out.push(Violation::ShiftNewerThanTheCurrent {
            fiscal_number,
            shift_id_hex: hex_encode_lower(&shift_id),
            state,
        });
    }

    // O4. The drawer handed on: a detached shift and the one opened beside it — the next row — for
    // as long as that one's row still holds its opening, and check 16 does not judge it.
    type Pair = (String, Vec<u8>, i64, Vec<u8>, i64, String);
    let pairs: Vec<Pair> = sqlx::query_as(
        "SELECT d.fiscal_number, d.shift_id, d.cash_balance_kop, \
                n.shift_id, n.cash_balance_kop, n.opening_cash_mode \
         FROM shifts d \
         JOIN node_state ns ON ns.fiscal_number = d.fiscal_number \
         JOIN shifts n ON n.rowid = (SELECT MIN(x.rowid) FROM shifts x \
                                     WHERE x.fiscal_number = d.fiscal_number \
                                       AND x.rowid > d.rowid) \
         WHERE ns.current_shift_id IS NOT NULL AND d.shift_id <> ns.current_shift_id \
           AND d.state IN ('CLOSING_LOCAL_PENDING_DRAIN', 'REQUIRES_MANUAL_RECONCILIATION') \
           AND (n.state = 'REQUIRES_MANUAL_RECONCILIATION' \
                OR (n.state = 'CLOSING_LOCAL_PENDING_DRAIN' \
                    AND n.shift_id <> ns.current_shift_id)) \
         ORDER BY d.rowid",
    )
    .fetch_all(pool)
    .await?;
    for (fiscal_number, detached, opening_kop, next, stored, mode) in pairs {
        let detached_hex = hex_encode_lower(&detached);
        let detached = <[u8; 16]>::try_from(detached)
            .map_err(|_| sqlx::Error::Decode("shift_id not 16 bytes".into()))?;
        let today = crate::services::cash_ledger::derive_closing_cash(
            pool,
            &fiscal_number,
            crate::db::models::ids::ShiftId::from_bytes(detached),
            opening_kop,
        )
        .await?;
        let handed_on = match mode.as_str() {
            "CARRY" => today + recounted_in_shift_kop(pool, &detached_hex).await?,
            _ => 0,
        };
        if stored != handed_on {
            out.push(Violation::DetachedDrawerNotHandedOn {
                fiscal_number,
                shift_id_hex: hex_encode_lower(&next),
                stored,
                handed_on,
            });
        }
    }
    Ok(())
}

/// ES-1 / ES-2 — the excise stamp ledger (`excise_stamp_marks`, migration 055) against the
/// documents. The payload's stamps are read by the write path's own rule
/// ([`PAYLOAD_STAMPS_JOIN`](crate::db::repositories::excise_stamp_marks::PAYLOAD_STAMPS_JOIN) —
/// garbage yields no stamp, never an error).
async fn excise_stamp_ledger(pool: &SqlitePool, out: &mut Vec<Violation>) -> sqlx::Result<()> {
    use crate::db::repositories::excise_stamp_marks::{MARKABLE_STAMP_SQL, PAYLOAD_STAMPS_JOIN};

    // ES-1a. Every markable stamp of a SALE / RETURN payload has its document's mark.
    let unmarked: Vec<(String, String)> = sqlx::query_as(&format!(
        "SELECT lower(hex(fd.document_id)), s.value FROM fiscal_documents fd {PAYLOAD_STAMPS_JOIN} \
         WHERE fd.doc_type IN ('SELL', 'RETURN') \
           AND s.type = 'text' AND {MARKABLE_STAMP_SQL} \
           AND NOT EXISTS (SELECT 1 FROM excise_stamp_marks m \
                           WHERE m.document_id = fd.document_id AND m.stamp = s.value) \
         ORDER BY fd.rowid, it.key, s.key"
    ))
    .fetch_all(pool)
    .await?;
    for (document_id_hex, stamp) in unmarked {
        out.push(Violation::ExciseStampNotMarked {
            document_id_hex,
            stamp,
        });
    }

    // ES-1b. Every document's mark is a stamp of that document's payload, and the document is a
    // SALE / RETURN.
    let stray: Vec<(i64, String)> = sqlx::query_as(&format!(
        "SELECT m.mark_id, m.stamp FROM excise_stamp_marks m \
         WHERE m.document_id IS NOT NULL AND NOT EXISTS ( \
             SELECT 1 FROM fiscal_documents fd {PAYLOAD_STAMPS_JOIN} \
             WHERE fd.document_id = m.document_id AND fd.doc_type IN ('SELL', 'RETURN') \
               AND s.type = 'text' AND s.value = m.stamp) \
         ORDER BY m.mark_id"
    ))
    .fetch_all(pool)
    .await?;
    for (mark_id, stamp) in stray {
        out.push(Violation::ExciseMarkNotInPayload { mark_id, stamp });
    }

    // ES-2. A mark agrees with what it names.
    let mismatched: Vec<(i64, String)> = sqlx::query_as(
        "SELECT m.mark_id, 'kind ' || m.kind || ' on a ' || fd.doc_type \
         FROM excise_stamp_marks m JOIN fiscal_documents fd ON fd.document_id = m.document_id \
         WHERE NOT ((m.kind = 'SOLD' AND fd.doc_type = 'SELL') \
                 OR (m.kind = 'RETURNED' AND fd.doc_type = 'RETURN')) \
         UNION ALL \
         SELECT m.mark_id, 'register ' || m.fiscal_number || ', its document''s ' || fd.fiscal_number \
         FROM excise_stamp_marks m JOIN fiscal_documents fd ON fd.document_id = m.document_id \
         WHERE m.fiscal_number <> fd.fiscal_number \
         UNION ALL \
         SELECT m.mark_id, 'scope ' || m.scope || ' on a ' || c.fiscal_mode || ' register' \
         FROM excise_stamp_marks m JOIN fiscal_number_config c ON c.fiscal_number = m.fiscal_number \
         WHERE m.scope <> c.fiscal_mode \
         UNION ALL \
         SELECT m.mark_id, 'admitted over mark ' || m.admitted_over_mark_id \
         FROM excise_stamp_marks m \
         LEFT JOIN excise_stamp_marks h ON h.mark_id = m.admitted_over_mark_id \
         WHERE m.admitted_over_mark_id IS NOT NULL \
           AND (m.kind <> 'SOLD' OR h.mark_id IS NULL OR h.kind NOT IN ('SOLD', 'SEEDED') \
                OR h.mark_id >= m.mark_id OR h.scope <> m.scope OR h.stamp <> m.stamp) \
         ORDER BY 1, 2",
    )
    .fetch_all(pool)
    .await?;
    for (mark_id, what) in mismatched {
        out.push(Violation::ExciseMarkMismatch { mark_id, what });
    }
    Ok(())
}

/// Check 16's skip: does `fiscal_number` hold a CLOSED shift that moved cash (net counted cash
/// ≠ 0 — only then does a missing closing-cash write move the carry) yet holds NO closing
/// document (`Z_REPORT` / `SHIFT_CLOSE`) the tax service accepted?
///
/// That is the signature of the fuzzer's test-only `FuzzCtx::force_shift_closed`, and production
/// cannot produce it:
/// - a shift with counted cash closes only by its own closing document, on edge 10
///   (`Closing → Closed`: the live apply, or the operator's Accepted ruling on a held one —
///   the document is online-issued, `server_fiscal_no` stamped at its `Sending → Sent` CAS) or
///   edge 13 (`ClosingLocalPendingDrain → Closed`: the drain finalize, which runs only when every
///   backlog document reached `ACK`); both persist the closing drawer
///   (`shift::transition::apply_shift_transition`);
/// - the other two moves to CLOSED (edges 16 / 17, the operator's rollback of a SHIFT_OPEN the
///   tax service never accepted) leave no counted cash in the shift.
///
/// "Accepted", not merely present: the seam can close a shift whose closing document rests
/// unaccepted — an online Z held in `SENDING` or parked in `ERROR_RETRYABLE`, an offline Z still
/// `OFFLINE_LOCAL_ACK` — and such a shift was closed by the seam, not by its Z.
async fn closed_by_seam_with_cash(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<bool> {
    use crate::db::models::ids::ShiftId;
    use crate::services::cash_ledger::{aggregate_shift_cash, derive_cash_on_hand};

    let closed: Vec<(Vec<u8>,)> = sqlx::query_as(
        "SELECT shift_id FROM shifts WHERE fiscal_number = ? AND state = 'CLOSED' ORDER BY rowid",
    )
    .bind(fiscal_number)
    .fetch_all(pool)
    .await?;
    for (shift_id_blob,) in closed {
        let close_docs: Vec<(String, Option<i64>, Option<String>)> = sqlx::query_as(
            "SELECT state, offline_fiscal_no, server_fiscal_no FROM fiscal_documents \
             WHERE fiscal_number = ? AND shift_id = ? \
               AND doc_type IN ('Z_REPORT', 'SHIFT_CLOSE')",
        )
        .bind(fiscal_number)
        .bind(&shift_id_blob)
        .fetch_all(pool)
        .await?;
        let closed_by_its_document = close_docs
            .iter()
            .any(|(state, ofn, sfn)| closing_document_accepted(state, *ofn, sfn.as_deref()));
        if closed_by_its_document {
            continue;
        }
        let arr: [u8; 16] = shift_id_blob
            .try_into()
            .map_err(|_| sqlx::Error::Decode("shift_id not 16 bytes".into()))?;
        let shift_id = ShiftId::from_bytes(arr);
        let (sell, ret, svc_in, svc_out, epz_out) =
            aggregate_shift_cash(pool, fiscal_number, shift_id).await?;
        let net = derive_cash_on_hand(0, sell, ret, svc_in, svc_out, epz_out);
        if net != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Check 16's one tolerance: by how much (`stored − re-derived`, kopecks) the checked shift's
/// stored opening MUST differ from the re-derived one because of receipts an earlier shift's Z was
/// let through over (`z_builder::z_gate`, operator's decisions 2026-12-25 and -27), or that a person
/// gave up while that Z, which counts them, was kept ("deliver the rest", bd `PRRO_GATE-dary`).
/// `0` — by nothing.
///
/// Such a receipt may be settled after the Z, and a shift's drawer is handed on once — at the open
/// of the shift beside it, or stored when the offline drain closes it (edge 13) — so the drawer may
/// have counted it the other way than the journal does now (`counted_in_shift_sums`): counted, then
/// ruled "not accepted" or escalated to manual reconciliation; or escalated first, then confirmed.
/// The walk is `cash_ledger::reconcile_opening_anchor`'s, carrying differences instead of drawers: a CLOSED
/// shift adds its own ([`recounted_in_shift_kop`]) to what it carried in, a RESET shift carries
/// nothing in, a detached one starts from its stored opening — what it carried in is in it — and
/// hands on its own.
async fn recounted_receipts_under_a_z_kop(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<i64> {
    let checked: Option<(i64, String)> = sqlx::query_as(
        // ordering-justified: `rowid` is unique; the same shift `reconcile_opening_anchor` checks.
        "SELECT s.rowid, s.opening_cash_mode FROM shifts s \
         WHERE s.fiscal_number = ?1 \
           AND s.state NOT IN ('CLOSED','REQUIRES_MANUAL_RECONCILIATION','ERROR','CREATED') \
           AND (s.shift_id = (SELECT current_shift_id FROM node_state WHERE fiscal_number = ?1) \
                OR (SELECT current_shift_id FROM node_state WHERE fiscal_number = ?1) IS NULL) \
         ORDER BY s.rowid DESC LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    let Some((checked_rowid, checked_mode)) = checked else {
        return Ok(0);
    };
    let older: Vec<(Vec<u8>, String, String)> = sqlx::query_as(
        "SELECT shift_id, state, opening_cash_mode FROM shifts \
         WHERE fiscal_number = ? AND rowid < ? \
           AND state IN ('CLOSED', 'CLOSING_LOCAL_PENDING_DRAIN', \
                         'REQUIRES_MANUAL_RECONCILIATION') \
         ORDER BY closed_at ASC, rowid ASC",
    )
    .bind(fiscal_number)
    .bind(checked_rowid)
    .fetch_all(pool)
    .await?;
    let carried = |mode: &str, kop: i64| if mode == "CARRY" { kop } else { 0 };
    let mut difference = 0;
    for (shift_id, state, mode) in older {
        let carried_in = if state == "CLOSED" {
            carried(&mode, difference)
        } else {
            0
        };
        difference =
            carried_in + recounted_in_shift_kop(pool, &hex_encode_lower(&shift_id)).await?;
    }
    Ok(carried(&checked_mode, difference))
}

/// One shift's part of [`recounted_receipts_under_a_z_kop`]: the signed cash of the shift's receipts
/// that are NAMED beside its Z — in its `Z_OVER_UNCONFIRMED_DOCUMENT` row, or in the
/// `z_carries_ruled_out` of the ruling that gave the receipt up — each once, however often it is
/// named, times (counted when the drawer was handed on − counted now). Only of the Z that closed the
/// shift (issued offline: delivered, `ACK`; issued online: taken by the tax service, not dead), or,
/// of a shift the next one was opened beside, the Z it waits for (not dead).
///
/// Everything it asks is on record already. WHEN the drawer was handed on: at the open of the next
/// shift beside this one, its `SHIFT_DETACHED_PENDING_DRAIN` row — that shift's opening was fixed
/// there and is never rewritten, whatever drawer the drain stores for this one later (not the row
/// of an opening that was never issued: it was taken back, its shift `ERROR`); with no such
/// row, when the drawer was stored. After an offline Z: the `OFFLINE_SESSION_CLOSED` row of its
/// offline session, written in the transaction that stores it. After an ONLINE Z the drawer is
/// stored with its `Sending → Sent` CAS: dated by the Z's `STAGE_SEND_RESULT` row (the taken answer,
/// recorded right before that transaction under the same lease; a start applies a recorded answer
/// before it asks about anything), or, for a held Z settled later, by the `OPERATOR_COMPLETION` row
/// `Accepted` written in it. Without any of these rows there is no tolerance. How a receipt stood
/// THEN: it was counted by the Z when that was minted, and leaves the sums only by a move to manual
/// reconciliation and comes back only by the recheck, each with an audit row in its own transaction
/// (the events of `fiscal_documents::probe_escalated_documents`) — the last of them before the
/// drawer decides.
async fn recounted_in_shift_kop(pool: &SqlitePool, shift_id_hex: &str) -> sqlx::Result<i64> {
    type Named = (
        String,
        crate::db::types::DbDocType,
        String,
        String,
        Option<i64>,
        Option<String>,
        i64,
    );
    let named: Vec<Named> = sqlx::query_as(concat!(
        "WITH named(z_document, document) AS ( \
             SELECT json_extract(a.event_payload_json, '$.z_document_id'), \
                    json_extract(n.value, '$.document_id') \
             FROM audit_log a JOIN json_each(a.event_payload_json, '$.documents') n \
             WHERE a.entity_type = 'shift' AND a.entity_id = ?1 \
               AND a.event_type = 'Z_OVER_UNCONFIRMED_DOCUMENT' \
             UNION \
             SELECT json_extract(n.value, '$.z_document_id'), \
                    json_extract(n.value, '$.ruled_out_document_id') \
             FROM audit_log a JOIN json_each(a.event_payload_json, '$.z_carries_ruled_out') n \
             WHERE a.entity_type = 'delivery_reservation' \
               AND a.event_type = 'OPERATOR_COMPLETION') \
         SELECT lower(hex(d.document_id)), d.doc_type, d.payload_json, d.state, \
                d.offline_fiscal_no, d.server_fiscal_no, \
                COALESCE(o.audit_id, c.audit_id, t.audit_id) \
         FROM named n \
         JOIN fiscal_documents z ON lower(hex(z.document_id)) = n.z_document \
         JOIN fiscal_documents d ON lower(hex(d.document_id)) = n.document \
                                AND d.shift_id = z.shift_id \
         LEFT JOIN audit_log o ON o.entity_type = 'shift' AND o.entity_id = ?1 \
                         AND o.event_type = 'SHIFT_DETACHED_PENDING_DRAIN' \
                         AND COALESCE(json_extract(o.event_payload_json, '$.new_shift_id'), '') \
                             NOT IN (SELECT lower(hex(shift_id)) FROM shifts \
                                     WHERE state = 'ERROR') \
         LEFT JOIN audit_log c ON c.entity_type = 'offline_session' \
                         AND c.entity_id = lower(hex(z.offline_session_id)) \
                         AND c.event_type = 'OFFLINE_SESSION_CLOSED' \
         LEFT JOIN audit_log t ON z.offline_fiscal_no IS NULL AND t.audit_id = ( \
             SELECT MAX(x.audit_id) FROM audit_log x \
             WHERE (x.entity_type = 'fiscal_document' AND x.event_type = 'STAGE_SEND_RESULT' \
                    AND replace(x.entity_id, '-', '') \
                        = 'DocumentId(' || lower(hex(z.document_id)) || ')') \
                OR (x.entity_type = 'delivery_reservation' \
                    AND x.entity_id IN (SELECT lower(hex(reservation_id)) \
                                        FROM delivery_reservation \
                                        WHERE document_id = z.document_id) \
                    AND x.event_type = 'OPERATOR_COMPLETION' \
                    AND json_extract(x.event_payload_json, '$.resolution') = 'Accepted')) \
         WHERE lower(hex(z.shift_id)) = ?1 \
           AND ((z.state = 'ACK' AND c.audit_id IS NOT NULL) \
                OR (COALESCE(o.audit_id, t.audit_id) IS NOT NULL AND ",
        stands_sql!("z."),
        ")) ORDER BY d.lnd"
    ))
    .bind(shift_id_hex)
    .fetch_all(pool)
    .await?;
    let mut difference = 0;
    for (document_id_hex, doc_type, payload, state, ofn, sfn, drawer_handed_on_at) in named {
        let last_move: Option<String> = sqlx::query_scalar(
            // ordering-justified: `audit_id` is the primary key.
            "SELECT event_type FROM audit_log \
             WHERE audit_id < ?1 \
               AND ((entity_type = 'fiscal_document' AND entity_id = ?2 \
                     AND event_type IN ('BOOT_SENT_LAST_CHK_MISMATCH_RM', \
                                        'SENT_NOT_FOUND_ESCALATED_MANUAL', \
                                        'BOOT_ER_ESCALATED_TO_MANUAL', \
                                        'BOOT_ER_BUDGET_EXHAUSTED', \
                                        'OFFLINE_DRAIN_ER_ESCALATED_TO_MANUAL', \
                                        'OPERATOR_DOCUMENT_RECHECK_REQUESTED')) \
                    OR (entity_type = 'delivery_reservation' \
                        AND entity_id IN (SELECT lower(hex(reservation_id)) \
                                          FROM delivery_reservation \
                                          WHERE lower(hex(document_id)) = ?2) \
                        AND event_type = 'OPERATOR_COMPLETION' \
                        AND json_extract(event_payload_json, '$.resolution') IS NOT 'Accepted')) \
             ORDER BY audit_id DESC LIMIT 1",
        )
        .bind(drawer_handed_on_at)
        .bind(&document_id_hex)
        .fetch_optional(pool)
        .await?;
        let counted_then = last_move
            .as_deref()
            .is_none_or(|e| e == "OPERATOR_DOCUMENT_RECHECK_REQUESTED");
        // Named by the Z that closed this shift, or that it waits for (the join): it stands.
        let counted_now = crate::db::repositories::fiscal_documents::counted_in_shift_sums(
            &state,
            ofn,
            sfn.as_deref(),
            true,
        );
        difference += signed_cash_kop(doc_type.0, &payload)
            * (i64::from(counted_then) - i64::from(counted_now));
    }
    Ok(difference)
}

/// What one counted receipt does to the drawer, read as `cash_ledger::aggregate_shift_cash` reads
/// it: a sale / return — its cash legs (`type_code` "0") net of the change given; service cash and a
/// cash advance — the amount.
fn signed_cash_kop(doc_type: crate::db::models::enums::DocType, payload_json: &str) -> i64 {
    use crate::db::models::enums::DocType;
    let amount = match doc_type {
        DocType::Sell | DocType::Return => {
            let payload: serde_json::Value =
                serde_json::from_str(payload_json).unwrap_or(serde_json::Value::Null);
            payload["payments"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|leg| leg["type_code"] == "0")
                .map(|leg| leg["sum_kop"].as_i64().unwrap_or(0) - leg["rm"].as_i64().unwrap_or(0))
                .sum()
        }
        _ => crate::services::cash_ledger::z_contribution_kop(doc_type, payload_json).unwrap_or(0),
    };
    match doc_type {
        DocType::Return | DocType::ServiceOut | DocType::CashAdvanceEpz => -amount,
        _ => amount,
    }
}

/// Did the tax service accept this closing document — the only kind that closes a shift in
/// production? Online-origin: issued (`server_fiscal_no` stamped) and not escalated
/// ([`counted_in_turnover`](crate::db::repositories::fiscal_documents::counted_in_turnover));
/// offline-origin: drained to `ACK` (the drain finalize closes a shift only then — every
/// earlier offline state, `OFFLINE_LOCAL_ACK` included, leaves the shift pending-drain).
fn closing_document_accepted(
    state: &str,
    offline_fiscal_no: Option<i64>,
    server_fiscal_no: Option<&str>,
) -> bool {
    match offline_fiscal_no {
        None => crate::db::repositories::fiscal_documents::counted_in_turnover(
            state,
            None,
            server_fiscal_no,
        ),
        Some(_) => state == "ACK",
    }
}

/// Convenience gate: panic with a readable report unless the scan is clean.
pub async fn assert_clean(pool: &SqlitePool) {
    let violations = scan(pool).await.expect("invariant scan query failed");
    assert!(
        violations.is_empty(),
        "ledger invariant scan found {} violation(s):\n{:#?}",
        violations.len(),
        violations
    );
}
