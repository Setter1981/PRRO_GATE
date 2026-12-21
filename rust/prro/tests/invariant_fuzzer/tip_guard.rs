//! The start's tip checks in the fuzzer: the boot tip guard and the recheck of a tip-guard block.
//!
//! Live finding 2026-12-09: after a request for offline codes (T=112) the tax service records the
//! request as the register's LATEST CHECK under an id the register never learns; the next start's
//! guard compared ids only and BLOCKED every register restarted after a code request.  The fuzzer
//! missed it twice over: its `Reboot` never ran the guard, and its simulated tax service never
//! returned a code request from `lastChk`.  This module closes both, with the guard's verdict
//! checked against the SIMULATION's truth (the peer), not against production's own predicate:
//!
//! - [`start_one_fn`] — the per-register start the fuzzer's `Reboot` drives;
//! - [`assert_no_block_on_agreeing_chains`] — oracle 4a: a tip-guard block on a run whose chain
//!   agrees with the tax service's (the peer never diverged) is a false positive;
//! - [`parked_by_legitimate_block`] — the settle rule: only a block on a DIVERGED run is a parked
//!   terminal.

use std::collections::HashSet;

use prro::db::models::enums::NodeMode;
use prro::services::reconciliation::boot_phase::ReconciliationSummary;
use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
use prro::BootError;
use sqlx::SqlitePool;

use crate::interp;
use crate::op::Op;

/// One register's start: PRODUCTION'S OWN boot reconciliation entry, the very call the
/// supervisor makes once at start before any live loop (`runtime/supervisor.rs`, step 5c:
/// `App::reconcile_pending_for` over the registers the service started with) — nothing of it is
/// copied or re-ordered here.  It runs, in production's order and under the App's own reconcile
/// mutex: the orphan transport-trace close, the boot delivery-reservation pass (a reservation a
/// crash left at `CALL_STARTED` becomes a pending apply and the register goes `STOP_MODE`), then
/// per register `App::reconcile_one_fn` (the recheck of a tip-guard block, the boot
/// reconciliation, `profile_bindings::ensure`, the `OfflineRefusal` deferral, the boot tip guard),
/// then the stuck-document guard.
///
/// `reconcile_pending_for` rather than `reconcile_pending_with` (the supervisor uses either; they
/// share `reconcile_pending_inner` and differ only in the register filter): the start set is this
/// ctx's register, which in the single-register harness is every register; in the multi-register
/// harness each tenant's `Reboot` step starts its own register (the whole-process passes run on
/// every step and are no-ops after the first), instead of re-running a sibling's boot WITHOUT its
/// view — a start production never makes (its resolver knows every register).
///
/// `view` is the register's single runtime view, as in production: ONE tax service answers the
/// start's re-sends from the provisioned script and every `lastChk` (the SENT-document probe, the
/// tip guard, the recheck of a block) from the peer's latest check.
///
/// Fuzzer slice 3 — then the supervisor's NEXT start step, exactly as it runs it: the boot
/// inbox-reaper sweep (`runtime/supervisor.rs`, "RS-3 inbox-reaper — BOOT SWEEP", after the
/// reconciliation and before serving, `min_age = None`). It converges every `PROCESSING` row of
/// an accepted document — `OFFLINE_LOCAL_ACK` included — to `DONE`, which is the state a restart
/// while offline leaves for the later drain (the #457 P1: the drain's finalize required
/// `PROCESSING` and failed on every reaped row). Like production it runs only when the
/// reconciliation returned (the supervisor's `?` ends the start on an error) and a sweep error is
/// not the start's error (production logs it and lets the runtime tick retry). The sweep is
/// inbox-global, as in production: in the multi-register harness every tenant's start runs it,
/// and after the first it finds nothing left to converge.
pub async fn start_one_fn(
    app: &prro::App,
    fiscal_number: &str,
    view: RuntimeView<'_>,
) -> Result<ReconciliationSummary, BootError> {
    let register = fiscal_number.to_string();
    let runtime = ReconciliationRuntime::with_resolver(move |fn_id: &str| {
        (fn_id == register).then_some(view)
    });
    let start_set: HashSet<String> = HashSet::from([fiscal_number.to_string()]);
    let summary = app.reconcile_pending_for(runtime, &start_set).await?;
    let _ = prro::services::reconciliation::inbox_reaper::sweep(app.db(), None).await;
    Ok(summary)
}

/// The register's delivery reservation a crash left at `CALL_STARTED` (the wire call began, its
/// outcome never came back), as `(reservation_id, request_id of its document)` — the shape of
/// `FuzzCtx::active_held_reservation`.  At ≤1 per register by `ux_reservation_active`.
///
/// Production's start turns exactly such a reservation into the register's hold: the boot
/// reservation pass (`reservation_boot_pass`, step 1, `delivery_reservation::
/// resume_crashed_reservation`) records `NoResponse{CrashedBeforeObservation}` + `PENDING_APPLY`
/// and STOPs the register — before the per-register boot, which then leaves the document
/// `SENDING` for the operator (the S7-P4-BOOT order pin, `tests/s7_boot_reservation_pass.rs`).
pub async fn crash_left_reservation(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Option<([u8; 16], [u8; 16])> {
    let row: Option<(Vec<u8>, Vec<u8>)> = sqlx::query_as(
        "SELECT dr.reservation_id, fd.request_id \
         FROM delivery_reservation dr \
         JOIN fiscal_documents fd \
           ON fd.document_id = dr.document_id AND fd.fiscal_number = dr.fiscal_number \
         WHERE dr.fiscal_number = ? AND dr.state = 'CALL_STARTED'",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await
    .unwrap();
    row.map(|(r, q)| {
        (
            <[u8; 16]>::try_from(r.as_slice()).expect("reservation_id is 16 bytes"),
            <[u8; 16]>::try_from(q.as_slice()).expect("request_id is 16 bytes"),
        )
    })
}

/// The tip guard's blocks of `fiscal_number` so far (`TIP_GUARD_STALE_LEDGER` audit rows).
pub async fn stale_ledger_blocks(pool: &SqlitePool, fiscal_number: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ? \
           AND event_type = 'TIP_GUARD_STALE_LEDGER'",
    )
    .bind(fiscal_number)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The payloads of `fiscal_number`'s audit rows of `event_type`, oldest first.
pub async fn audit_payloads(
    pool: &SqlitePool,
    fiscal_number: &str,
    event_type: &str,
) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT COALESCE(event_payload_json, '') FROM audit_log \
         WHERE entity_id = ? AND event_type = ? ORDER BY audit_id",
    )
    .bind(fiscal_number)
    .bind(event_type)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn payload_field(payload: &str, field: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
    v[field].as_str().unwrap_or("").to_string()
}

/// ORACLE 4a — run after every start (`Reboot` / `RepeatReboot`, and the settle's reboots).
///
/// If the start BLOCKED the register on the tip guard (a new `TIP_GUARD_STALE_LEDGER` row) while
/// the simulated tax service never diverged from us, the guard blocked a register whose chain
/// AGREES with the tax service's — a false positive, which is the 2026-12-09 defect class.  The
/// truth is the peer's own (phase A's divergence flag: set only by events that can make the two
/// chains differ — a held/ambiguous reply, a crash in the wire call, a `-12`, an operator
/// completion, an ambiguous code request); production's predicate is not consulted.
///
/// A block on a DIVERGED run is not judged here: it may be legitimate (the tax service really
/// ends on a check our chain does not end with), and the settle parks it
/// ([`parked_by_legitimate_block`]).
pub async fn assert_no_block_on_agreeing_chains(
    ctx: &interp::FuzzCtx,
    blocks_before: i64,
    op: &Op,
) {
    let blocks_after = stale_ledger_blocks(&ctx.pool, ctx.fn_id()).await;
    if blocks_after <= blocks_before || ctx.peer_diverged().is_some() {
        return;
    }
    let newest = audit_payloads(&ctx.pool, ctx.fn_id(), "TIP_GUARD_STALE_LEDGER")
        .await
        .pop()
        .unwrap_or_default();
    let ours = ctx.read_seed().await.map(|s| hex(&s));
    panic!(
        "4a: the boot tip guard BLOCKED a register whose chain AGREES with the tax service's \
         (the peer never diverged) — a false positive (the 2026-12-09 class). op={op:?} \
         guard audit={newest} our active seed={ours:?} peer tip={:?}",
        ctx.peer_tip_hex()
    );
}

/// The settle rule: a `BLOCKED` register is a parked terminal ONLY when the run has diverged from
/// the tax service.  A block on an agreeing run is never absorbed here — oracle 4a fails it first,
/// with its own message; anything 4a did not see stays unsettled and fails the terminal liveness.
pub async fn parked_by_legitimate_block(ctx: &interp::FuzzCtx) -> bool {
    ctx.read_node_mode().await == NodeMode::Blocked && ctx.peer_diverged().is_some()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ─── Direct tests of the scripted tax service's latest check ─────────────────────────────────────

#[cfg(test)]
mod stub {
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    use prro::transports::dps::channel::DpsChannel;
    use prro::transports::dps::dto::{
        CheckAck, CheckEnvelope, CheckSignBlob, DpsCheckType, OfflineCodesResponse,
    };
    use prro::transports::dps::error::DpsError;
    use sqlx::sqlite::SqlitePoolOptions;
    use sqlx::SqlitePool;

    use crate::common::scripted_dps::{LatestCheck, PeerAcceptance, PeerLedger, ScriptedDps};

    const FN: &str = "4000000001";

    /// A one-connection in-memory pool with just the columns the peer's resolver reads.
    async fn pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE fiscal_documents (fiscal_number TEXT, state TEXT, lnd INTEGER, \
             doc_type TEXT, previous_hash BLOB, unsigned_xml_sha256 BLOB)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    async fn put_sending(pool: &SqlitePool, lnd: i64, unsigned: u8) {
        sqlx::query("UPDATE fiscal_documents SET state = 'ACK' WHERE state = 'SENDING'")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO fiscal_documents VALUES (?, 'SENDING', ?, 'SALE', NULL, ?)")
            .bind(FN)
            .bind(lnd)
            .bind(vec![unsigned; 32])
            .execute(pool)
            .await
            .unwrap();
    }

    fn stub(peer: &Arc<PeerLedger>) -> ScriptedDps {
        ScriptedDps::new(Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)))
            .with_peer(Arc::clone(peer))
            .with_document_id("DOC-ID")
    }

    fn envelope(sign: &[u8]) -> CheckEnvelope {
        CheckEnvelope {
            rro_fn: FN.to_string(),
            date_time: 0,
            check_sign: sign.to_vec(),
            local_number: 1,
            check_type: DpsCheckType::Chk,
            id_offline: String::new(),
            id_cancel: String::new(),
        }
    }

    fn ack(id: &str) -> CheckAck {
        CheckAck {
            id: id.to_string(),
            id_sign: vec![],
            data_sign: vec![0xDE; 64],
        }
    }

    async fn ask_from_peer(peer: &Arc<PeerLedger>) -> Result<CheckAck, DpsError> {
        let tax = stub(peer);
        tax.answer_last_chk_from_peer();
        tax.last_chk(&CheckSignBlob(vec![0xAB])).await
    }

    fn latest(id: &str, data_sign: &[u8]) -> Option<LatestCheck> {
        Some(LatestCheck {
            id: id.to_string(),
            data_sign: data_sign.to_vec(),
        })
    }

    #[tokio::test]
    async fn latest_check_follows_documents_and_processed_code_requests() {
        let pool = pool().await;
        let peer = PeerLedger::new(pool.clone(), FN.to_string());

        // Nothing processed yet: the tax service has no latest check.
        assert!(matches!(
            ask_from_peer(&peer).await,
            Err(DpsError::NotFound)
        ));

        // An accepted document: its id and the signed bytes the tax service received.
        put_sending(&pool, 1, 1).await;
        let s = stub(&peer);
        s.push_send(Ok(ack("DOC-ID")));
        s.send_chk(envelope(b"doc-1")).await.unwrap();
        assert_eq!(peer.latest_check(), latest("DOC-ID", b"doc-1"));
        let answer = ask_from_peer(&peer).await.unwrap();
        assert_eq!(
            (answer.id.as_str(), answer.data_sign.as_slice()),
            ("DOC-ID", &b"doc-1"[..])
        );

        // A rejected document is not a check the tax service kept.
        put_sending(&pool, 2, 2).await;
        let s = stub(&peer);
        s.push_send(Err(DpsError::Server {
            code: -1,
            message: "reject".into(),
        }));
        let _ = s.send_chk(envelope(b"doc-2")).await;
        assert_eq!(peer.latest_check(), latest("DOC-ID", b"doc-1"));

        // A code request that reached the tax service is not yet its latest check …
        let s = stub(&peer);
        s.push_ask_codes(Ok(OfflineCodesResponse {
            codes: vec!["c".into()],
        }));
        s.ask_offline_codes(envelope(b"t112-a")).await.unwrap();
        assert_eq!(peer.latest_check(), latest("DOC-ID", b"doc-1"));
        // … until the interpreter reports it processed (granted): an id we never learn.
        peer.converge_to(Some(vec![7u8; 32]));
        assert_eq!(peer.latest_check(), latest("PEER-T112-1", b"t112-a"));

        // A refused code request does not move it (nothing promoted it) …
        let s = stub(&peer);
        s.push_ask_codes(Err(DpsError::Server {
            code: -8,
            message: "refused".into(),
        }));
        let _ = s.ask_offline_codes(envelope(b"t112-refused")).await;
        assert_eq!(peer.latest_check(), latest("PEER-T112-1", b"t112-a"));

        // … an ambiguous one does: the REAL envelope, although the symbolic tip is synthetic.
        let s = stub(&peer);
        s.push_ask_codes(Err(DpsError::Transport("lost".into())));
        let _ = s.ask_offline_codes(envelope(b"t112-lost")).await;
        peer.advance_without_us(vec![0x2d; 32], "ambiguous");
        assert_eq!(peer.latest_check(), latest("PEER-T112-2", b"t112-lost"));
        assert_eq!(peer.tip(), Some(vec![0x2d; 32]));
    }

    #[tokio::test]
    async fn a_document_the_peer_took_unseen_keeps_the_document_id() {
        let pool = pool().await;
        let peer = PeerLedger::new(pool.clone(), FN.to_string());
        put_sending(&pool, 1, 1).await;
        let s = stub(&peer);
        s.push_send_with_peer(
            Err(DpsError::Transport("held".into())),
            PeerAcceptance::Took,
        );
        let _ = s.send_chk(envelope(b"held-doc")).await;
        assert_eq!(peer.latest_check(), latest("DOC-ID", b"held-doc"));

        // A crash inside the wire call, resolved out-of-band as taken.
        put_sending(&pool, 2, 2).await;
        let s = stub(&peer);
        s.push_send(Ok(ack("DOC-ID")));
        // Observe without consuming the reply: the crash drops the future before the pop.
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (_block_tx, block_rx) = tokio::sync::oneshot::channel::<()>();
        s.hang_send(reached_tx, block_rx);
        let send = s.send_chk(envelope(b"crashed-doc"));
        tokio::select! {
            _ = send => panic!("the hung send must not complete"),
            _ = reached_rx => {}
        }
        assert_eq!(peer.latest_check(), latest("DOC-ID", b"held-doc"));
        peer.resolve_in_flight(PeerAcceptance::Took);
        assert_eq!(peer.latest_check(), latest("DOC-ID", b"crashed-doc"));
    }

    #[tokio::test]
    async fn without_the_switch_last_chk_stays_scripted() {
        let pool = pool().await;
        let peer = PeerLedger::new(pool.clone(), FN.to_string());
        put_sending(&pool, 1, 1).await;
        let s = stub(&peer);
        s.push_send(Ok(ack("DOC-ID")));
        s.send_chk(envelope(b"doc-1")).await.unwrap();
        // Scripted: the queue answers, and an empty queue is the typed over-call error.
        let s = stub(&peer);
        s.push_last(Ok(ack("SCRIPTED")));
        assert_eq!(
            s.last_chk(&CheckSignBlob(vec![])).await.unwrap().id,
            "SCRIPTED"
        );
        assert!(matches!(
            s.last_chk(&CheckSignBlob(vec![])).await,
            Err(DpsError::Internal(_))
        ));
    }

    #[test]
    fn the_attached_signer_hands_the_content_back() {
        let xml = b"<RQ V=\"1\"><C T=\"112\">fuzz</C></RQ>";
        let cms = crate::attached_crypto::attached_cms(xml);
        assert_eq!(
            prro_crypto::cms::signed_data::extract_econtent(&cms).unwrap(),
            xml.to_vec()
        );
    }
}

// ─── Directed pins through the full generative harness ───────────────────────────────────────────

#[cfg(test)]
mod pins {
    use prro::db::models::enums::NodeMode;

    use super::{audit_payloads, payload_field, stale_ledger_blocks};
    use crate::model::RefModel;
    use crate::op::{DpsScript, Op, OperatorResolutionKind, PeerTruth, ReplenishLeaf};

    /// The 2026-12-09 live defect, as the fuzzer now sees it: a document, a GRANTED code request,
    /// a restart, and the register must keep trading.  The tax service's latest check is the code
    /// request (an id we never learned); the guard must recognise it by CONTENT.
    ///
    /// Anti-vacuity: a `TIP_GUARD_OK` with `matched_by = CHAIN_TIP_CONTENT` proves the guard ran,
    /// was answered with the code request, and took the content path — a guard that never runs,
    /// or a tax service that answers from a script, cannot produce it.
    #[tokio::test]
    async fn harness_code_request_then_restart_keeps_trading() {
        let ctx = crate::interp::FuzzCtx::new_online_open_shift().await;
        let model = RefModel::new_online_open_shift();
        let ctx = crate::run_harness(
            &[
                Op::OnlineSell(DpsScript::ack_path()),
                Op::Replenish(ReplenishLeaf::Granted),
                Op::Reboot,
                Op::OnlineSell(DpsScript::ack_path()),
            ],
            ctx,
            model,
        )
        .await;
        let ok = audit_payloads(&ctx.pool, ctx.fn_id(), "TIP_GUARD_OK").await;
        assert!(
            ok.iter()
                .any(|p| payload_field(p, "matched_by") == "CHAIN_TIP_CONTENT"),
            "the start's tip guard must recognise the code request by its content: {ok:?}"
        );
        assert_eq!(stale_ledger_blocks(&ctx.pool, ctx.fn_id()).await, 0);
        assert_eq!(ctx.read_node_mode().await, NodeMode::Online);
    }

    /// Formerly the guard's TRUE block, and its way out: an AMBIGUOUS code request (processed, the
    /// reply AND the question after it lost) left the tax service ending on a check our chain did
    /// not end with, the start blocked (MISMATCH), and a later granted request plus the next
    /// start's recheck lifted it. Since 2026-12-21 (item 4(d)) the start settles the outstanding
    /// ambiguity with its tip guard's own `lastChk` answer BEFORE judging it — so there is no
    /// block to lift any more (the name is kept: tests are not renamed). Pinned now: no block at
    /// either start, settled once by the first start, the register online.
    #[tokio::test]
    async fn harness_ambiguous_code_request_blocks_and_a_granted_one_lifts_it() {
        let ctx = crate::interp::FuzzCtx::new_online_open_shift().await;
        let model = RefModel::new_online_open_shift();
        let ctx = crate::run_harness(
            &[
                Op::OnlineSell(DpsScript::ack_path()),
                // 2026-12-21: unanswered — an answered question settles the request at once.
                Op::Replenish(ReplenishLeaf::AmbiguousUnasked),
                Op::Reboot,
                Op::Replenish(ReplenishLeaf::Granted),
                Op::Reboot,
            ],
            ctx,
            model,
        )
        .await;
        let blocks = audit_payloads(&ctx.pool, ctx.fn_id(), "TIP_GUARD_STALE_LEDGER").await;
        assert!(blocks.is_empty(), "no block at either start: {blocks:?}");
        let cleared =
            audit_payloads(&ctx.pool, ctx.fn_id(), "OFFLINE_CODES_REQUEST_CLEARED").await;
        assert_eq!(cleared.len(), 1, "settled once: {cleared:?}");
        assert_eq!(payload_field(&cleared[0], "trigger"), "boot_tip_guard");
        assert_eq!(payload_field(&cleared[0], "outcome"), "processed");
        let ok = audit_payloads(&ctx.pool, ctx.fn_id(), "TIP_GUARD_OK").await;
        assert!(
            ok.iter()
                .all(|p| payload_field(p, "matched_by") == "CHAIN_TIP_CONTENT"),
            "both starts find the tax service's tip by content: {ok:?}"
        );
        assert!(ok.len() >= 2, "both starts ran the guard: {ok:?}");
        assert_eq!(ctx.read_node_mode().await, NodeMode::Online);
    }

    /// The start's hold of a crashed wire call, and the operator's way out of it — the state the
    /// fuzzer reaches only since its `Reboot` drives production's start entry.  A crash INSIDE the
    /// wire call leaves the reservation `CALL_STARTED`; the start's boot reservation pass turns it
    /// into the register's `PENDING_APPLY` hold and STOPs the register (asserted per step by the
    /// harness's crash/replay oracle P4); the register refuses issuance until the operator
    /// decides; the decision consistent with the tax service's truth releases it and the register
    /// trades again — through the full harness, every oracle per step and the terminal settle.
    async fn crash_hold_then_operator(truth: PeerTruth, decision: OperatorResolutionKind) {
        let ctx = crate::interp::FuzzCtx::new_online_open_shift().await;
        let model = RefModel::new_online_open_shift();
        let ctx = crate::run_harness(
            &[
                Op::OnlineSell(DpsScript::ack_path()),
                Op::CrashSend(truth),
                Op::Reboot,
                // Refused on the STOPped register: mints nothing (the differential checks it).
                Op::OnlineSell(DpsScript::ack_path()),
                Op::OperatorComplete(decision),
                Op::OnlineSell(DpsScript::ack_path()),
            ],
            ctx,
            model,
        )
        .await;
        // Single-register database: every row is this register's (the audit's entity is the
        // document, not the register).
        let resumed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log \
             WHERE event_type = 'BOOT_RESUME_SENDING_TO_ERROR_RETRYABLE'",
        )
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
        assert_eq!(
            resumed, 0,
            "the crashed SENDING doc was held by the start, never resumed to ERROR_RETRYABLE"
        );
        let docs = ctx.read_doc_states_by_lnd().await;
        assert_eq!(
            docs.len(),
            3,
            "the first sell, the crashed (then decided) doc, and the sell after the release — the \
             sell on the STOPped register minted nothing: {docs:?}"
        );
        assert_eq!(
            docs.last().map(|(_, s)| s.as_str()),
            Some("ACK"),
            "the register trades again after the operator's decision: {docs:?}"
        );
        assert_eq!(ctx.read_node_mode().await, NodeMode::Online);
        assert_eq!(stale_ledger_blocks(&ctx.pool, ctx.fn_id()).await, 0);
    }

    #[tokio::test]
    async fn harness_crash_in_the_wire_call_held_then_accepted_trades_again() {
        crash_hold_then_operator(PeerTruth::Took, OperatorResolutionKind::Accepted).await;
    }

    #[tokio::test]
    async fn harness_crash_in_the_wire_call_held_then_not_accepted_trades_again() {
        crash_hold_then_operator(PeerTruth::NotTook, OperatorResolutionKind::NotAccepted).await;
    }
}
