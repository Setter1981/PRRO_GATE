//! The gateway's own requests — the automatic Z of a shift, the BEGIN of an offline session —
//! have one deterministic key each. What happens to the next attempt when the previous one's
//! request row was closed, or left open by a dead process, without a live document.
//!
//! Real doors only: the ingress and the write path, the automatic Z's tick, the drain's and the
//! held resolver's ticks, a stub tax service that checks the `<MAC>` chain by the bytes it holds
//! (`tests/drain_stop_common`). Made-up names.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use chrono::{DateTime, Duration, Timelike, Utc};
use drain_stop_common::*;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::reconciliation::RuntimeView;
use prro::services::time_budget::FixedClock;
use prro::services::write_path::AutoZOutcome;
use sqlx::SqlitePool;
use std::future::Future;
use std::sync::Arc;

const PENDING: &str = "OFFLINE_SESSION_BEGIN_PENDING";

/// The ledger oracle: clean.
async fn clean(pool: &SqlitePool) {
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// `(idempotency key, the request row's status, its document's state)` of every request of the
/// gateway's own that `like` names, oldest first.
async fn requests(pool: &SqlitePool, like: &str) -> Vec<(String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT i.idempotency_key, i.status, fd.state FROM ingress_inbox i \
         LEFT JOIN fiscal_documents fd ON fd.request_id = i.request_id \
         WHERE i.fiscal_number = ? AND i.idempotency_key LIKE ? ORDER BY i.rowid",
    )
    .bind(FN)
    .bind(like)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// `(status, document state)` of every automatic Z's request, oldest first.
async fn auto_zs(pool: &SqlitePool) -> Vec<(String, Option<String>)> {
    let rows = requests(pool, "autoz-%").await;
    eprintln!("TRACE automatic Z's requests: {rows:?}");
    rows.into_iter().map(|(_, s, d)| (s, d)).collect()
}

/// `(status, document state)` of every session BEGIN's request, oldest first.
async fn begins(pool: &SqlitePool) -> Vec<(String, Option<String>)> {
    let rows = requests(pool, "b10-begin-%").await;
    eprintln!("TRACE BEGIN's requests: {rows:?}");
    rows.into_iter().map(|(_, s, d)| (s, d)).collect()
}

fn row(status: &str, doc: Option<&str>) -> (String, Option<String>) {
    (status.into(), doc.map(Into::into))
}

/// The states of the register's Z reports, in ledger order.
async fn z_reports(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT state FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'Z_REPORT' \
         ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// One tick of the automatic Z at `now`, as the supervisor runs it for a register, and what it
/// wrote to the audit log.
async fn z_tick(g: &Gateway, now: DateTime<Utc>) -> (AutoZOutcome, Vec<(String, String)>) {
    let pool = g.app.db();
    let mark = audit_mark(pool).await;
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let outcome = g
        .app
        .auto_z_close_over_limit_for_fn(FN, &FixedClock::new(now), &view)
        .await
        .expect("a tick");
    let wrote = audit_since(pool, mark).await;
    eprintln!(
        "TRACE auto-Z tick in {}: {outcome:?}, wrote {wrote:?}",
        node_mode(pool).await
    );
    (outcome, wrote)
}

/// What closes the shift: the 24-hour limit, or the register's schedule.
#[derive(Clone, Copy, Debug)]
enum Trigger {
    Limit,
    Schedule,
}

impl Trigger {
    /// The instant the tick is due (the schedule being set for it).
    async fn due(self, g: &Gateway) -> DateTime<Utc> {
        match self {
            Trigger::Limit => Utc::now() + Duration::hours(24),
            Trigger::Schedule => {
                let kyiv =
                    (Utc::now() + Duration::hours(2)).with_timezone(&chrono_tz::Europe::Kyiv);
                let at = format!("{:02}:{:02}", kyiv.hour(), kyiv.minute());
                prro::admin_w4_z0::set_scheduled_z_by(
                    g.app.db(),
                    FN,
                    prro::admin_w4_z0::ScheduledZChange::At(at),
                    None,
                )
                .await
                .expect("the schedule is set");
                Utc::now() + Duration::hours(2)
            }
        }
    }
    fn escalated(self, code: &str) -> AutoZOutcome {
        let code = code.to_string();
        match self {
            Trigger::Limit => AutoZOutcome::Escalated { code },
            Trigger::Schedule => AutoZOutcome::ScheduledEscalated { code },
        }
    }
}

/// A shift opened online with a sale, the link lost, an offline sale, the link back: the register
/// is `GOING_ONLINE`, nothing delivered yet.
async fn going_online() -> Gateway {
    let g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    link_back(&g).await;
    g
}

/// The same, stopped: the answer of the session's END lost, so the END is held (`STOP_MODE`).
/// Every receipt of the shift is settled, so the shift is quiet for a Z.
async fn stopped_over_the_end() -> Gateway {
    let g = going_online().await;
    g.tax.lose_answer_in(2); // the BEGIN, the sale, the END ← its answer lost
    stop(&g).await;
    assert_eq!(doc_state(g.app.db(), "offline-sell-1").await, "ACK");
    g
}

/// The held resolver settles the END, and the drain's next tick finalizes the session.
async fn the_hold_settled(g: &Gateway) {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let r = g
        .app
        .resolve_held_for_fn(FN, &view)
        .await
        .expect("a resolver pass");
    eprintln!("TRACE resolver: {r:?}");
}

/// The register is back: the drain finished, `ONLINE`, no offline session.
async fn back_online(g: &Gateway) {
    assert!(tick(g).await.2, "delivered");
    assert_eq!(node_mode(g.app.db()).await, "ONLINE");
    assert_eq!(session_states(g.app.db()).await, vec!["CLOSED"]);
    clean(g.app.db()).await;
}

// ─── 1, 2: the automatic Z's first tick while the register is not serving ─────────

/// The first tick lands while the register is `GOING_ONLINE` / `STOP_MODE`; then the register is
/// `ONLINE` again. TODAY: the first tick's request is closed without a document, and every later
/// tick gets that request back: no Z, ever, for either trigger.
#[tokio::test]
async fn an_automatic_z_first_due_while_the_register_is_not_serving() {
    for trigger in [Trigger::Limit, Trigger::Schedule] {
        for (stopped, code) in [(false, "NODE_GOING_ONLINE"), (true, "NODE_STOP_MODE")] {
            eprintln!("TRACE ─── {trigger:?}, {code}");
            let g = if stopped {
                stopped_over_the_end().await
            } else {
                going_online().await
            };
            let pool = g.app.db();
            let due = trigger.due(&g).await;
            let (first, _) = z_tick(&g, due).await;
            assert_eq!(first, trigger.escalated(code));
            assert_eq!(auto_zs(pool).await, vec![row("REJECTED", None)]);

            if stopped {
                the_hold_settled(&g).await;
            }
            back_online(&g).await;
            for minute in 1..=3 {
                let (later, _) = z_tick(&g, due + Duration::minutes(minute)).await;
                assert_eq!(later, trigger.escalated("REPLAY_LEDGER_DRIFT"));
            }
            assert_eq!(auto_zs(pool).await, vec![row("REJECTED", None)]);
            assert!(z_reports(pool).await.is_empty(), "no Z");
            assert_eq!(projection(pool).await.0, "OPENED");
            clean(pool).await;
        }
    }
}

// ─── 3: the automatic Z definitely refused ───────────────────────────────────────

/// The tax service refuses the automatic Z definitely. TODAY: its document is `REJECTED` with no
/// number, the shift is open again — and no later tick makes another Z.
#[tokio::test]
async fn an_automatic_z_the_tax_service_refused() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    let due = Trigger::Limit.due(&g).await;
    g.tax.reject_send_with(0, -5);
    let sends = g.tax.sends();
    let (first, _) = z_tick(&g, due).await;
    assert_eq!(first, Trigger::Limit.escalated("FISCAL_REJECTED"));
    assert_eq!(g.tax.sends(), sends + 1, "sent once");
    assert_eq!(auto_zs(pool).await, vec![row("REJECTED", Some("REJECTED"))]);
    let refused: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT server_fiscal_no, chain_superseded_at FROM fiscal_documents \
         WHERE doc_type = 'Z_REPORT'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(refused, (None, None), "no number of the tax service's");
    assert_eq!(projection(pool).await.0, "OPENED", "the shift open again");
    assert_eq!(node_mode(pool).await, "ONLINE");
    for minute in 1..=3 {
        let (later, _) = z_tick(&g, due + Duration::minutes(minute)).await;
        assert_eq!(later, Trigger::Limit.escalated("FISCAL_REJECTED"));
    }
    assert_eq!(g.tax.sends(), sends + 1, "nothing more sent");
    assert_eq!(z_reports(pool).await, vec!["REJECTED"]);
    clean(pool).await;
}

// ─── 4: the BEGIN of an offline session ──────────────────────────────────────────

/// A shift open online, the link lost, codes in the pool, nothing sold offline yet.
async fn offline_with_nothing_sold() -> Gateway {
    let g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    go_offline(&g, 20).await;
    g
}

/// The next sale, and the sale after the inbox reaper has run. TODAY: refused, both.
async fn no_sale_goes_through(g: &Gateway) {
    let pool = g.app.db();
    let next = drive(g, CASHIER_A, "SELL", "sell-next", CASH_SALE).await;
    assert_eq!((next.status, next.code.as_str()), (503, PENDING));
    let mark = audit_mark(pool).await;
    let swept = prro::services::reconciliation::inbox_reaper::sweep(pool, None)
        .await
        .expect("the reaper");
    eprintln!(
        "TRACE reaper: {swept:?}, wrote {:?}",
        audit_since(pool, mark).await
    );
    let after = drive(g, CASHIER_A, "SELL", "sell-after-the-reaper", CASH_SALE).await;
    assert_eq!((after.status, after.code.as_str()), (503, PENDING));
    let issued: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE state = 'OFFLINE_LOCAL_ACK'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(issued, 0, "nothing sold offline");
}

/// 4a, 4c: one signature fails, and the BEGIN rests `ABORTED` (a signing fault cannot leave
/// anything else: the document exists before it is signed).
#[tokio::test]
async fn a_begin_whose_signature_failed_once() {
    let mut g = offline_with_nothing_sold().await;
    let working = g.wp.clone();
    g.wp = broken_key::write_path(&g).await;
    let refused = drive(&g, CASHIER_A, "SELL", "sell-1", CASH_SALE).await;
    assert_eq!((refused.status, refused.code.as_str()), (503, PENDING));
    g.wp = working;
    let pool = g.app.db();
    assert_eq!(begins(pool).await, vec![row("REJECTED", Some("ABORTED"))]);
    no_sale_goes_through(&g).await;
    assert_eq!(begins(pool).await, vec![row("REJECTED", Some("ABORTED"))]);
    clean(pool).await;
}

/// 4b: the process dies between the BEGIN's request row and its document; it starts again.
#[tokio::test]
async fn a_begin_whose_process_died_before_the_document() {
    let mut g = offline_with_nothing_sold().await;
    die_when(&mut g, "sell-1", |rows| rows == [row("NEW", None)]).await;
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(begins(pool).await, vec![row("NEW", None)]);
    no_sale_goes_through(&g).await;
    assert_eq!(begins(pool).await, vec![row("REJECTED", None)]);
    clean(pool).await;
}

/// 4c by the start: the process dies over the BEGIN's document, not yet signed, and it starts
/// again. The start issues the BEGIN (its request row left `PROCESSING` for the inbox reaper), and
/// the next sale is sold.
#[tokio::test]
async fn a_begin_whose_process_died_over_the_document() {
    let mut g = offline_with_nothing_sold().await;
    die_when(&mut g, "sell-1", |rows| {
        rows == [row("PROCESSING", Some("PREPARED"))]
    })
    .await;
    let g = g.restart().await;
    let pool = g.app.db();
    let after = begins(pool).await;
    let next = drive(&g, CASHIER_A, "SELL", "sell-next", CASH_SALE).await;
    assert_eq!(
        after,
        vec![row("PROCESSING", Some("OFFLINE_LOCAL_ACK"))],
        "{next:?}"
    );
    assert_eq!(next.status, 200);
    clean(pool).await;
}

/// The process dies in the middle of the offline sale `idem`: the request is advanced one step at
/// a time and dropped the moment the BEGIN's requests look as `at` says.
async fn die_when(g: &mut Gateway, idem: &str, at: impl Fn(&[(String, Option<String>)]) -> bool) {
    let service = g.wp.clone();
    g.wp = Arc::new(in_this_task::WritePath {
        app: g.app.clone(),
        registry: g.registry.clone(),
    });
    {
        let g = &*g;
        let mut asking = Box::pin(drive(g, CASHIER_A, "SELL", idem, CASH_SALE));
        while !at(&begins(g.app.db()).await) {
            let step = std::future::poll_fn(|cx| std::task::Poll::Ready(asking.as_mut().poll(cx)));
            let step = step.await;
            assert!(step.is_pending(), "fixture: died too late, {step:?}");
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }
    g.wp = service;
}

/// The write path as the service's binding runs it, in the caller's own task: dropped with it.
mod in_this_task {
    use super::*;
    use prro::app::App;
    use prro::db::repositories::ingress_inbox::InboxRow;
    use prro::runtime::bindings::BindingsRegistry;
    use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome};
    use prro::services::time_budget::{SystemClock, TimeBudgetGate};

    pub struct WritePath {
        pub app: App,
        pub registry: Arc<BindingsRegistry>,
    }

    #[async_trait::async_trait]
    impl WritePathEntry for WritePath {
        async fn fiscalize(&self, row: &InboxRow) -> Result<FiscalOutcome, FiscalError> {
            let app = &self.app;
            let binding = self.registry.get(FN).expect("the register's binding");
            let sign_ctx = binding
                .signer_for(row.signed_by_cashier_id.as_deref())
                .expect("the cashier's key");
            let gate = app.acquire_fn_gate(FN).await;
            let toggles = app.config().offline.enforcement_toggles();
            prro::services::write_path::inline::run(
                app.db(),
                app.db_secure(),
                binding.dps.as_ref(),
                sign_ctx,
                &fn_sign(),
                &gate,
                row,
                TimeBudgetGate::new(&SystemClock, toggles).with_register_keys(binding),
            )
            .await
        }
    }
}

/// The register's write path with a key that signs nothing.
mod broken_key {
    use super::*;
    use prro::crypto::errors::{CryptoError, SignKind};
    use prro::crypto::provider::{
        CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
    };
    use prro::crypto::session::SigningSession;
    use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
    use prro::runtime::ingress::inline_binding::InlineWritePath;
    use prro::services::write_path::stage_sign::SigningContext;
    use prro::transports::dps::channel::DpsChannel;

    struct NoSignature;
    #[async_trait::async_trait]
    impl CryptoProvider for NoSignature {
        async fn sign_cms_detached(
            &self,
            _: SignCmsRequest<'_>,
        ) -> Result<SignedCmsBytes, CryptoError> {
            Err(CryptoError::CmsSign {
                reason: SignKind::BackendError,
            })
        }
        async fn verify_dstu(
            &self,
            _: &[u8],
            _: &[u8],
            _: &[u8],
        ) -> Result<DstuVerifyResult, CryptoError> {
            unreachable!("not exercised")
        }
        async fn unwrap_envelope(
            &self,
            _: &[u8],
            _: &[u8],
            _: &SigningSession,
        ) -> Result<Vec<u8>, CryptoError> {
            unreachable!("not exercised")
        }
        async fn fetch_cert_by_ski(
            &self,
            _: &[String],
            _: &[u8; 32],
            _: std::time::Duration,
        ) -> Result<CertDer, CryptoError> {
            unreachable!("not exercised")
        }
    }

    struct Loader;
    #[async_trait::async_trait]
    impl OperatorKeyLoader for Loader {
        async fn load(
            &self,
            operator_id: &str,
            _: &std::path::Path,
            _: &[u8],
        ) -> Result<SigningContext, KeyLoadFailure> {
            let mut ctx = signing_ctx_for(operator_id);
            ctx.provider = Arc::new(NoSignature);
            Ok(ctx)
        }
    }

    pub async fn write_path(g: &Gateway) -> Arc<dyn WritePathEntry> {
        let dps: Arc<dyn DpsChannel> = g.tax.clone();
        let registry = BindingsRegistry::build_from_db(g.app.db_secure(), g.app.db(), dps, &Loader)
            .await
            .expect("build_from_db");
        Arc::new(InlineWritePath::new(g.app.clone(), Arc::new(registry)))
    }
}
