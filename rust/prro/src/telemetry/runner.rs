//! The telemetry loop: what is due at a moment ([`Runner::tick_at`]) — a pulse, a report, a
//! delivery of the queue — and the supervisor task that asks every few seconds.
//!
//! Nothing runs below consent level 1 or without `[telemetry] url`: at level 0 the tick only
//! makes sure the queue is empty. A report is due every `interval_seconds`, and soon (after
//! [`SOON_AFTER`]) once the journal signals a new "our defect" problem; and at once when a
//! register's node mode differs from the one last reported — at least [`MODE_CHANGE_GAP`] after
//! the report before it, so what changed inside the gap goes, in its last state, when the gap
//! passes. The collector may ask for reports more often for a while ([`Faster`]): that changes
//! only the report's own interval — not the pulse, not the queue's retries, not
//! [`MODE_CHANGE_GAP`]. It may name the update channel it wishes for this installation: handed to
//! the update controller, which judges it (`update::channel`). It may send a register offline for
//! a term, or end that (`offline_sync::collector_wish`: the operator's own action, one wish
//! once). The queue is sent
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
//! before the first answer. The collector's wishes above are taken from an ordinary answer only
//! — never from one about admission, nor from any answer to a card; told to wait, the
//! installation is back at its own report interval.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
/// The least time between a report and one made because a register's node mode changed: a
/// flapping link cannot flood the collector.
pub const MODE_CHANGE_GAP: Duration = Duration::from_secs(60);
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

/// The collector's faster pace ([`c::ReportFaster`]) as this process holds it — in memory only:
/// a restart forgets it, and the next answer gives it again while it lasts.
///
/// With [`MODE_CHANGE_GAP`]: a paced report and one for a node-mode change are both counted from
/// the last report of any kind. So a change goes with the next paced report or when the gap
/// passes, whichever is sooner, and neither brings two reports closer than the shorter of the
/// two — never under [`c::FASTEST_REPORT_S`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Faster {
    every_s: u32,
    /// By the monotonic clock: a change of the PC's time neither ends the pace nor prolongs it.
    /// It may not count sleep: a PC that slept may stay on the pace longer by the time it slept,
    /// until the collector's next answer at most.
    until: Instant,
}

impl Faster {
    /// What an answer of the collector leaves in force: its wish, clamped — or nothing, when it
    /// has none, or asks for no more than the configured interval gives.
    fn from_answer(answer: Option<&c::Advice>, configured_s: u64, now: Instant) -> Option<Self> {
        let wish = answer?.report_faster?;
        (wish.for_s > 0 && u64::from(wish.every_s) < configured_s).then(|| Self {
            every_s: wish.every_s.max(c::FASTEST_REPORT_S),
            until: now + Duration::from_secs(u64::from(wish.for_s.min(c::LONGEST_FASTER_S))),
        })
    }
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
    /// The registers' node modes (by fiscal number) as the last report of this run took them.
    modes_sent: Option<BTreeMap<String, String>>,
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
    /// Only ever from an ordinary answer; told to wait, we have none ([`Self::wait`]).
    faster: Option<Faster>,
    monotonic: Arc<dyn Fn() -> Instant + Send + Sync>,
    /// The gateway's own updates: a report says their channel, an answer may name another.
    updates: Option<Arc<crate::update::controller::UpdateController>>,
    /// The operator actions: an answer may send a register offline, or end that; the report says
    /// what holds stand.
    actions: Option<Arc<crate::operator_actions::ActionRunner>>,
}

impl Runner {
    pub fn new(pool: SqlitePool, handle: TelemetryHandle) -> Self {
        Self {
            pool,
            handle,
            clock_check: None,
            refusals_before: BTreeMap::new(),
            last_report: None,
            modes_sent: None,
            soon_from: None,
            last_pulse: None,
            pulse_seq: 0,
            next_send: None,
            backoff: BACKOFF_START,
            ticked: false,
            head_refused: None,
            last_card: None,
            faster: None,
            monotonic: Arc::new(Instant::now),
            updates: None,
            actions: None,
        }
    }

    pub fn with_actions(mut self, actions: Arc<crate::operator_actions::ActionRunner>) -> Self {
        self.actions = Some(actions);
        self
    }

    pub fn with_updates(
        mut self,
        updates: Option<Arc<crate::update::controller::UpdateController>>,
    ) -> Self {
        self.updates = updates;
        self
    }

    /// Judge how long a faster pace lasts by this clock (tests move it by hand).
    pub fn with_monotonic(mut self, clock: Arc<dyn Fn() -> Instant + Send + Sync>) -> Self {
        self.monotonic = clock;
        self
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
            self.faster = None;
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
                match &sent {
                    Sent::Delivered(advice) => self.answered(advice.as_ref(), now).await,
                    // Taken, and nothing in the answer: what was wished before is over.
                    Sent::Unread => self.answered(None, now).await,
                    Sent::Admission(_) | Sent::Refused(_) | Sent::Failed(_) => {}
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

        // The report: at the collector's faster pace while it lasts, else at our own interval.
        let mono = (self.monotonic)();
        if self.faster.is_some_and(|f| mono >= f.until) {
            self.faster = None;
            tracing::info!(target: "prro::telemetry", "the faster report pace has run out");
        }
        let every_s = self.faster.map_or_else(
            || u32::try_from(cfg.clamped_interval_seconds()).unwrap_or(u32::MAX),
            |f| f.every_s,
        );
        let pace = c::ReportPace {
            every_s,
            left_s: self
                .faster
                .map(|f| u32::try_from((f.until - mono).as_secs()).unwrap_or(u32::MAX)),
        };
        let every = chrono::Duration::seconds(i64::from(every_s));
        let soon = self
            .soon_from
            .is_some_and(|t| now - t >= chrono::Duration::from_std(SOON_AFTER).unwrap_or_default());
        // The registers' node modes now (one small read; taken before the report is built, so a
        // change made while it is built is seen as one by the next look).
        let modes: BTreeMap<String, String> =
            sqlx::query_as::<_, (String, String)>("SELECT fiscal_number, mode FROM node_state")
                .fetch_all(&self.pool)
                .await?
                .into_iter()
                .collect();
        let mode_changed = self.modes_sent.as_ref().is_some_and(|sent| *sent != modes)
            && self.last_report.is_none_or(|t| {
                now - t >= chrono::Duration::from_std(MODE_CHANGE_GAP).unwrap_or_default()
            });
        if self.last_report.is_none_or(|t| now - t >= every) || soon || mode_changed {
            let updates = match &self.updates {
                Some(updates) => Some(updates.for_report(&self.pool).await),
                None => None,
            };
            let built = build::build_in_loop(
                &self.pool,
                build::Inputs {
                    handle: &self.handle,
                    level,
                    now,
                    refusals_before: &self.refusals_before,
                    clock: self.clock_check.as_ref().map(ClockCheck::status),
                },
                Some(pace),
                updates,
                self.actions.as_deref(),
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
            self.modes_sent = Some(modes);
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
                        self.answered(advice.as_ref(), now).await;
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
            self.faster = None;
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

    /// The collector took a report or a pulse: what its answer (if any) changes. The report pace
    /// is always what the newest answer says — none ends a faster one. The update channel it
    /// wishes is the update controller's to judge, a register sent offline the operator
    /// actions'; what came of either goes with a report soon.
    async fn answered(&mut self, answer: Option<&c::Advice>, now: DateTime<Utc>) {
        let configured_s = self.handle.cfg.clamped_interval_seconds();
        let faster = Faster::from_answer(answer, configured_s, (self.monotonic)());
        match (self.faster, faster) {
            (was, Some(f)) if was.is_none_or(|w| w.every_s != f.every_s) => tracing::info!(
                target: "prro::telemetry",
                every_s = f.every_s,
                "the collector asked for more frequent reports"
            ),
            (Some(_), None) => tracing::info!(
                target: "prro::telemetry",
                "the collector ended the faster report pace"
            ),
            _ => {}
        }
        self.faster = faster;
        if let Some(a) = answer.filter(|a| a.latest_version.is_some() || a.notice.is_some()) {
            self.keep_advice(a).await;
        }
        if let Some(updates) = &self.updates {
            let wish = answer.and_then(|a| a.update_channel.as_deref());
            if updates.collector_wish(wish).await {
                self.report_soon(now);
            }
        }
        if let (Some(actions), Some(answer)) = (&self.actions, answer) {
            use crate::services::offline_sync::collector_wish;
            if collector_wish::answer(actions, answer, now).await {
                self.report_soon(now);
            }
        }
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
            ..c::Advice::default()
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
