//! The telemetry loop: what is due at a moment ([`Runner::tick_at`]) — a pulse, a report, a
//! delivery of the queue — and the supervisor task that asks every few seconds.
//!
//! Nothing runs below consent level 1 or without `[telemetry] url`: at level 0 the tick only
//! makes sure the queue is empty. A report is due every `interval_seconds`, and soon (after
//! [`SOON_AFTER`]) once the journal signals a new "our defect" problem. The queue is sent
//! oldest first until a delivery fails; then the next attempt waits (backoff doubling from
//! [`BACKOFF_START`] up to [`BACKOFF_MAX`]). A report the collector answers with a 4xx other
//! than 408 / 429 — it refuses THAT report — [`REFUSALS_TO_SET_ASIDE`] times is set aside
//! ([`queue::set_aside`]) and the next one goes on at once; 5xx, no answer, 408 and 429 mean
//! the collector is unwell or busy, and the report waits as before. A pulse is due every
//! `pulse_seconds`, sent once, never queued, never retried before the next one.
//!
//! An installation the collector has not admitted yet ([`admission`]) is told so: WAITING, it
//! goes on making reports into the bounded queue and sends NONE of them — once per report
//! interval it sends its card ([`build::card`]: who it is and whose registers it has), so that
//! the collector learns its registers. The answer `admitted` to the card, or an ordinary answer
//! to a pulse, starts the queue at once, oldest first. REFUSED, it empties the queue
//! and makes and sends nothing more until a different enrollment key is configured. An
//! installation without an enrollment key that the collector has not answered yet
//! ([`Standing::Unanswered`], kept across restarts) does as a waiting one: no report leaves
//! before the first answer.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use prro_telemetry_contract as c;
use sqlx::SqlitePool;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::admission::{self, Standing};
use super::send::{self, Sent, Target};
use super::{build, consent, logs, queue, rfc3339, TelemetryHandle};
use crate::problems::store;
use crate::runtime::clock_check::ClockCheck;
use crate::services::time_budget::Clock;

pub const SOON_AFTER: Duration = Duration::from_secs(30);
pub const BACKOFF_START: Duration = Duration::from_secs(60);
pub const BACKOFF_MAX: Duration = Duration::from_secs(3600);
/// The loop asks what is due this often.
pub const POLL: Duration = Duration::from_secs(5);
/// The stopping pulse's whole attempt (inside the shutdown grace).
pub const STOPPING_TIMEOUT: Duration = Duration::from_secs(2);
/// A pulse's whole exchange.
pub const PULSE_TIMEOUT: Duration = Duration::from_secs(5);
/// `gateway_meta`: the collector's last advice (shown on the admin overview only).
pub const META_ADVICE: &str = "telemetry.advice";
/// A report refused this many times (see [`refuses_the_report`]) is set aside.
pub const REFUSALS_TO_SET_ASIDE: u32 = 3;

/// The collector's answer refuses the report itself: a 4xx, except 408 (it timed out reading)
/// and 429 (too many: later) — those, a 5xx and no answer at all say the collector is unwell
/// or busy, not that the report is wrong.
pub fn refuses_the_report(status: u16) -> bool {
    (400..500).contains(&status) && status != 408 && status != 429
}

/// What one tick did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Did {
    pub pulse: Option<Sent>,
    pub queued: bool,
    pub delivered: usize,
    pub send_failed: bool,
    /// Reports set aside this tick.
    pub set_aside: usize,
}

pub struct Runner {
    pool: SqlitePool,
    handle: TelemetryHandle,
    clock_check: Option<ClockCheck>,
    refusals_before: BTreeMap<(String, String), u64>,
    last_report: Option<DateTime<Utc>>,
    soon_from: Option<DateTime<Utc>>,
    last_pulse: Option<DateTime<Utc>>,
    pulse_seq: u64,
    next_send: Option<DateTime<Utc>>,
    backoff: Duration,
    /// A tick of this process has run.
    ticked: bool,
    /// The report at the head of the queue (its seq) and how many times the collector has
    /// refused it (see [`refuses_the_report`]).
    head_refused: Option<(u64, u32)>,
    /// When the collector last saw our registers (our card, or a report) and answered `waiting`.
    last_card: Option<DateTime<Utc>>,
}

impl Runner {
    pub fn new(pool: SqlitePool, handle: TelemetryHandle) -> Self {
        Self {
            pool,
            handle,
            clock_check: None,
            refusals_before: BTreeMap::new(),
            last_report: None,
            soon_from: None,
            last_pulse: None,
            pulse_seq: 0,
            next_send: None,
            backoff: BACKOFF_START,
            ticked: false,
            head_refused: None,
            last_card: None,
        }
    }

    pub fn with_clock_check(mut self, check: ClockCheck) -> Self {
        self.clock_check = Some(check);
        self
    }

    /// The journal saw a new "our defect" problem: report soon.
    pub fn report_soon(&mut self, now: DateTime<Utc>) {
        self.soon_from.get_or_insert(now);
    }

    fn target(&self, path: &str, secret: &str, timeout: Duration) -> Option<Target> {
        let url = self.handle.cfg.url()?;
        Some(Target {
            url: send::join(url, path),
            secret: secret.to_string(),
            enrollment_key: self.handle.cfg.enrollment_key.clone(),
            timeout,
            max_response_bytes: self.handle.cfg.max_response_bytes.min(1024 * 1024),
        })
    }

    /// Do what is due at `now`.
    pub async fn tick_at(&mut self, now: DateTime<Utc>) -> anyhow::Result<Did> {
        let mut did = Did::default();
        let first_tick = !std::mem::replace(&mut self.ticked, true);
        let level = consent::level(&self.pool).await?;
        logs::set_keep_messages(level >= 2);
        if level == 0 || self.handle.cfg.url().is_none() {
            // Consent off: nothing leaves, nothing waits to leave.
            queue::purge(&self.handle.queue_dir, None);
            self.soon_from = None;
            return Ok(did);
        }
        let mut standing =
            admission::settle(&self.pool, self.handle.cfg.enrollment_key.as_deref()).await?;
        if standing == Standing::Refused {
            queue::purge(&self.handle.queue_dir, None);
            self.soon_from = None;
            return Ok(did);
        }
        // When consent was switched on, as this loop sees it: already on at this process's
        // first tick — its start; else now (the tick before saw it off: a tick is 5 s). Kept
        // until consent is switched again; the first report's period starts there.
        let on_at = if first_tick {
            self.handle.started_at
        } else {
            now
        };
        store::meta_init(&self.pool, super::META_CONSENT_ON_AT, &rfc3339(on_at)).await?;
        let (install_id, secret) = super::install_identity(&self.pool).await?;
        let cfg = self.handle.cfg.clone();

        // The pulse.
        let pulse_every = chrono::Duration::seconds(cfg.clamped_pulse_seconds() as i64);
        if self.last_pulse.is_none_or(|t| now - t >= pulse_every) {
            self.last_pulse = Some(now);
            self.pulse_seq += 1;
            let regs: Vec<(String,)> = sqlx::query_as("SELECT mode FROM node_state")
                .fetch_all(&self.pool)
                .await?;
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_number_config")
                .fetch_one(&self.pool)
                .await?;
            let pulse = c::Pulse {
                schema_version: c::SCHEMA_VERSION,
                install_id: install_id.clone(),
                seq: self.pulse_seq,
                sent_at: rfc3339(now),
                version: crate::problems::gateway_version(),
                uptime_s: u64::try_from((now - self.handle.started_at).num_seconds()).unwrap_or(0),
                registers_total: u32::try_from(total).unwrap_or(0),
                registers_stopped: u32::try_from(
                    regs.iter()
                        .filter(|(m,)| m == "STOP_MODE" || m == "BLOCKED")
                        .count(),
                )
                .unwrap_or(0),
                consent_level: level,
                // The first pulse of this run says the service has come up.
                event: (self.pulse_seq == 1).then_some(c::PulseEvent::Start),
                build: Some(super::BUILD.to_string()),
                target: Some(super::TARGET.to_string()),
            };
            if let Some(t) = self.target(c::PULSE_PATH, &secret, PULSE_TIMEOUT) {
                let sent = send::post(&t, serde_json::to_vec(&pulse)?, false).await;
                if let Sent::Delivered(Some(advice)) = &sent {
                    self.keep_advice(advice).await;
                }
                if standing != Standing::Admitted
                    && matches!(
                        sent,
                        // Only an installation the collector knows gets an ordinary answer.
                        Sent::Delivered(_) | Sent::Admission(c::Admission::Admitted)
                    )
                {
                    self.admitted(&mut standing).await?;
                }
                if sent == Sent::Admission(c::Admission::Waiting) {
                    self.wait(&mut standing).await?;
                }
                let refused = sent == Sent::Admission(c::Admission::Refused);
                did.pulse = Some(sent);
                if refused {
                    self.refused().await?;
                    return Ok(did);
                }
            }
        }

        // The report.
        let every = chrono::Duration::seconds(cfg.clamped_interval_seconds() as i64);
        let soon = self
            .soon_from
            .is_some_and(|t| now - t >= chrono::Duration::from_std(SOON_AFTER).unwrap_or_default());
        if self.last_report.is_none_or(|t| now - t >= every) || soon {
            let built = build::build(
                &self.pool,
                build::Inputs {
                    handle: &self.handle,
                    level,
                    now,
                    refusals_before: &self.refusals_before,
                    clock: self.clock_check.as_ref().map(ClockCheck::status),
                },
            )
            .await?;
            let dropped = queue::push(
                &self.handle.queue_dir,
                built.report.seq,
                level,
                &built.json,
                cfg.queue_max_reports,
                cfg.queue_max_bytes,
            )?;
            // Queued: move the read positions.
            let p = &self.pool;
            store::meta_set(p, super::META_SEQ, &built.report.seq.to_string()).await?;
            store::meta_set(p, super::META_PERIOD_FROM, &built.report.period.to).await?;
            store::meta_set(p, super::META_PROBLEMS_REV, &built.problems_rev.to_string()).await?;
            store::meta_set(
                p,
                "telemetry.user_report_seen",
                &built.user_report_seen.to_string(),
            )
            .await?;
            if let Some(name) = &built.crash_seen {
                store::meta_set(p, "telemetry.crash_seen", name).await?;
            }
            if dropped > 0 {
                let before: i64 = store::meta_get(p, super::META_DROPPED)
                    .await?
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                store::meta_set(
                    p,
                    super::META_DROPPED,
                    &(before + dropped as i64).to_string(),
                )
                .await?;
            }
            self.refusals_before = built.refusals_now;
            self.last_report = Some(now);
            self.soon_from = None;
            did.queued = true;
        }

        // Deliver the queue — only when admitted; else first ask whether we are.
        if self.next_send.is_none_or(|t| now >= t) {
            let timeout = Duration::from_secs(cfg.clamped_timeout_seconds());
            let Some(target) = self.target(c::REPORTS_PATH, &secret, timeout) else {
                return Ok(did);
            };
            if standing != Standing::Admitted {
                self.send_card(&target, &install_id, every, now, &mut standing, &mut did)
                    .await?;
                if standing != Standing::Admitted {
                    return Ok(did);
                }
            }
            for item in queue::list(&self.handle.queue_dir) {
                // A level-2 report never leaves once consent is below 2.
                if item.level > level {
                    let _ = std::fs::remove_file(&item.path);
                    continue;
                }
                let Ok(body) = std::fs::read(&item.path) else {
                    continue;
                };
                let mut sent = send::post(&target, body.clone(), true).await;
                if sent == Sent::Admission(c::Admission::Admitted) {
                    // The collector let us in on seeing this very report, and did not store it.
                    sent = send::post(&target, body.clone(), true).await;
                }
                if sent == Sent::Unread {
                    sent = Sent::Delivered(None); // for a report the status decides
                }
                match sent {
                    Sent::Admission(c::Admission::Waiting) => {
                        // Not a delivery: the report stays. It has shown our registers.
                        let _ = queue::sent_unqueued(&self.handle.queue_dir, &body);
                        self.last_card = Some(now);
                        self.wait(&mut standing).await?;
                        break;
                    }
                    Sent::Admission(c::Admission::Refused) => {
                        self.refused().await?;
                        break;
                    }
                    Sent::Admission(c::Admission::Admitted | c::Admission::Unknown) => {
                        did.send_failed = true;
                        self.back_off(now);
                        break;
                    }
                    Sent::Delivered(advice) => {
                        queue::delivered(&self.handle.queue_dir, &item)?;
                        if let Some(a) = advice {
                            self.keep_advice(&a).await;
                        }
                        did.delivered += 1;
                        self.head_refused = None;
                        self.backoff = BACKOFF_START;
                        self.next_send = None;
                    }
                    Sent::Refused(status) if refuses_the_report(status) => {
                        let times = match self.head_refused {
                            Some((seq, n)) if seq == item.seq => n + 1,
                            _ => 1,
                        };
                        if times < REFUSALS_TO_SET_ASIDE {
                            self.head_refused = Some((item.seq, times));
                            did.send_failed = true;
                            self.next_send = Some(
                                now + chrono::Duration::from_std(self.backoff).unwrap_or_default(),
                            );
                            self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
                            break;
                        }
                        // The collector will not take THIS report: it is kept aside and the
                        // ones after it go on, now.
                        queue::set_aside(&self.handle.queue_dir, &item)?;
                        self.head_refused = None;
                        let p = &self.pool;
                        let before: i64 = store::meta_get(p, super::META_SET_ASIDE)
                            .await?
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(0);
                        store::meta_set(p, super::META_SET_ASIDE, &(before + 1).to_string())
                            .await?;
                        tracing::warn!(
                            target: "prro::telemetry",
                            seq = item.seq,
                            status,
                            "a report the collector refused {REFUSALS_TO_SET_ASIDE} times was set aside"
                        );
                        did.set_aside += 1;
                        self.backoff = BACKOFF_START;
                        self.next_send = None;
                    }
                    Sent::Unread | Sent::Refused(_) | Sent::Failed(_) => {
                        did.send_failed = true;
                        self.next_send = Some(
                            now + chrono::Duration::from_std(self.backoff).unwrap_or_default(),
                        );
                        self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
                        break;
                    }
                }
            }
        }
        Ok(did)
    }

    /// The next delivery waits for the backoff, which doubles.
    fn back_off(&mut self, now: DateTime<Utc>) {
        self.next_send = Some(now + chrono::Duration::from_std(self.backoff).unwrap_or_default());
        self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
    }

    /// The collector said `waiting`.
    async fn wait(&mut self, standing: &mut Standing) -> sqlx::Result<()> {
        if *standing != Standing::Waiting {
            admission::keep(&self.pool, Standing::Waiting, None).await?;
            *standing = Standing::Waiting;
            tracing::info!(
                target: "prro::telemetry",
                "the collector does not know this installation yet: it waits for admission"
            );
            self.head_refused = None;
            self.backoff = BACKOFF_START;
            self.next_send = None;
        }
        Ok(())
    }

    /// The collector said `refused`: empty the queue, and remember with which key.
    async fn refused(&mut self) -> sqlx::Result<()> {
        let key = self.handle.cfg.enrollment_key.as_deref();
        admission::keep(&self.pool, Standing::Refused, key).await?;
        queue::purge(&self.handle.queue_dir, None);
        self.head_refused = None;
        self.soon_from = None;
        tracing::warn!(
            target: "prro::telemetry",
            "the collector refused this installation: nothing more is sent"
        );
        Ok(())
    }

    /// The collector knows us now: the queue may go.
    async fn admitted(&mut self, standing: &mut Standing) -> sqlx::Result<()> {
        admission::keep(&self.pool, Standing::Admitted, None).await?;
        *standing = Standing::Admitted;
        self.last_card = None;
        self.backoff = BACKOFF_START;
        self.next_send = None;
        tracing::info!(target: "prro::telemetry", "the collector admitted this installation");
        Ok(())
    }

    /// While not admitted: send our card, once per report interval (`every`). No report is read
    /// here: the queue stays as it is, whatever the answer (a refusal empties it).
    async fn send_card(
        &mut self,
        target: &Target,
        install_id: &str,
        every: chrono::Duration,
        now: DateTime<Utc>,
        standing: &mut Standing,
        did: &mut Did,
    ) -> anyhow::Result<()> {
        if self.last_card.is_some_and(|t| now - t < every) {
            return Ok(());
        }
        let body = serde_json::to_vec(&build::card(&self.pool, install_id).await?)?;
        let sent = send::post_card(target, body.clone()).await;
        if matches!(
            sent,
            Sent::Admission(c::Admission::Waiting | c::Admission::Admitted)
        ) {
            let _ = queue::sent_unqueued(&self.handle.queue_dir, &body);
        }
        match sent {
            Sent::Admission(c::Admission::Admitted) => self.admitted(standing).await?,
            // An ordinary answer, and the first of all: the collector has answered.
            Sent::Delivered(_) if *standing == Standing::Unanswered => {
                self.admitted(standing).await?;
            }
            Sent::Admission(c::Admission::Waiting) => {
                self.wait(standing).await?;
                self.last_card = Some(now);
                self.backoff = BACKOFF_START;
                self.next_send = None;
            }
            Sent::Admission(c::Admission::Refused) => {
                *standing = Standing::Refused;
                self.refused().await?;
            }
            // `Delivered` while waiting — an answer that is not about admission is no answer to
            // a card (an older collector gives 400): the pulse says whether it knows us.
            Sent::Admission(c::Admission::Unknown)
            | Sent::Delivered(_)
            | Sent::Unread
            | Sent::Refused(_)
            | Sent::Failed(_) => {
                did.send_failed = true;
                self.back_off(now);
            }
        }
        Ok(())
    }

    /// The best-effort last pulse of a graceful stop (`event: "stopping"`): one try, at most
    /// [`STOPPING_TIMEOUT`] in all, only with consent and an address; never retried, never
    /// queued. Whatever happens, the stop goes on.
    pub async fn stopping_pulse(&mut self, now: DateTime<Utc>) -> Option<Sent> {
        let attempt = async {
            let level = consent::level(&self.pool).await.ok()?;
            if level == 0 {
                return None;
            }
            let key = self.handle.cfg.enrollment_key.as_deref();
            if admission::standing(&self.pool, key).await.ok()? == Standing::Refused {
                return None;
            }
            let (install_id, secret) = super::install_identity(&self.pool).await.ok()?;
            let target = self.target(c::PULSE_PATH, &secret, STOPPING_TIMEOUT)?;
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_number_config")
                .fetch_one(&self.pool)
                .await
                .ok()?;
            let stopped: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM node_state WHERE mode IN ('STOP_MODE','BLOCKED')",
            )
            .fetch_one(&self.pool)
            .await
            .ok()?;
            self.pulse_seq += 1;
            let pulse = c::Pulse {
                schema_version: c::SCHEMA_VERSION,
                install_id,
                seq: self.pulse_seq,
                sent_at: rfc3339(now),
                version: crate::problems::gateway_version(),
                uptime_s: u64::try_from((now - self.handle.started_at).num_seconds()).unwrap_or(0),
                registers_total: u32::try_from(total).unwrap_or(0),
                registers_stopped: u32::try_from(stopped).unwrap_or(0),
                consent_level: level,
                event: Some(c::PulseEvent::Stopping),
                build: Some(super::BUILD.to_string()),
                target: Some(super::TARGET.to_string()),
            };
            let body = serde_json::to_vec(&pulse).ok()?;
            Some(send::post(&target, body, false).await)
        };
        tokio::time::timeout(STOPPING_TIMEOUT, attempt)
            .await
            .unwrap_or(Some(Sent::Failed("timed out".to_string())))
    }

    async fn keep_advice(&self, advice: &c::Advice) {
        let shown = c::Advice {
            latest_version: advice
                .latest_version
                .as_ref()
                .map(|v| v.chars().take(40).collect()),
            notice: advice
                .notice
                .as_ref()
                .map(|n| n.chars().take(500).collect()),
        };
        if let Ok(text) = serde_json::to_string(&shown) {
            let _ = store::meta_set(&self.pool, META_ADVICE, &text).await;
        }
    }
}

/// Run the loop until the shutdown watch flips, then send the stopping pulse (at most
/// [`STOPPING_TIMEOUT`]). A failed tick is logged; the loop never ends on its own. A delivery
/// in flight is abandoned at shutdown (its blocking call ends by its own timeout,
/// `[telemetry] timeout_seconds` ≤ 30 s).
pub fn spawn_loop(
    mut runner: Runner,
    clock: Arc<dyn Clock>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<anyhow::Result<()>> {
    let wake = runner.handle.wake.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(POLL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        runner.stopping_pulse(clock.now_utc()).await;
                        return Ok(());
                    }
                }
                _ = wake.notified() => runner.report_soon(clock.now_utc()),
                _ = ticker.tick() => {
                    let now = clock.now_utc();
                    tokio::select! {
                        biased;
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                runner.stopping_pulse(clock.now_utc()).await;
                                return Ok(());
                            }
                        }
                        r = runner.tick_at(now) => {
                            if let Err(e) = r {
                                tracing::warn!(
                                    target: "prro::telemetry",
                                    error = %e,
                                    "telemetry tick failed; the next one runs as usual"
                                );
                            }
                        }
                    }
                }
            }
        }
    })
}
