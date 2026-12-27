//! The update loop the supervisor owns, and the operator's update actions — ONE
//! implementation behind both entrances (operator rule "єдинообразие"):
//!
//! * `prro admin update status | check [--retry-failed] | install` — through the running
//!   service's control channel (`POST /v1/update`, `runtime::control`);
//! * the admin page's gateway page ("Шлюз"): the same [`UpdateController`] methods.
//!
//! A release whose package failed its pre-flight or was rolled back (the state file's
//! `failed_package`) is not taken again by the check — not downloaded, not installed — until
//! a release with another package comes, or the operator asks for exactly one more attempt:
//! `check --retry-failed` / the admin page's «Спробувати ще раз»
//! ([`UpdateController::check_retrying_failed`]). The ordinary check never retries.
//!
//! `install` means "now, if the rules allow": it goes through the same [`decide`] as the
//! loop — an operator cannot install over a document in flight, nor a normal release over an
//! open shift. When the rules allow, the controller only ASKS for the install
//! ([`UpdateController::install_requested`]): the service then stops through its ordinary
//! graceful stop and `main` runs [`super::apply::install`].
//!
//! "Only by the button" ([`super::auto_install`]): with the client's ban on, the loop still
//! checks, downloads and stages, but never asks for the install itself — it reads the switch
//! at every look before it would (`install_when_quiet`), so a change takes
//! effect without a restart. The operator's `install` does not read it: the same rules as
//! always, no override.
//!
//! The update channel ([`super::channel`]): every check reads the one in force
//! ([`UpdateController::source`]), so a switch ([`UpdateController::set_channel`]) takes effect
//! without a restart.
//!
//! The second signature (design §12.2) is REQUIRED ([`super::second_signature`]): a check
//! takes the manifest and its `.sig` by the old rule first, then `.sig2` and the trust root,
//! and only on [`second_signature::may_install`]'s yes anything about the package — so a
//! release that waits for its second signature is never downloaded, staged or installed, is not
//! remembered as failed, and is looked at again at the next check. The loop's and the
//! operator's `install` ask the same decision of the staged release (and, nothing staged, say
//! that the release the last check saw waits for it — exit [`EXIT_SECOND_SIGNATURE`]).
//!
//! Failures of a check (no network, a refused manifest, no space) are recorded and logged and
//! retried at the next interval; they never touch fiscal work.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::watch;

use super::apply::{Layout, Staged};
use super::auto_install::{self, AutoInstall};
use super::channel;
use super::decision::{decide, read_ledger, Decision, Snapshot};
use super::fetch;
use super::manifest::{verify_manifest, Refusal, Release, Trust, Urgency, Version};
use super::pending;
use super::second_signature::{self, SecondSignature};
use super::state;
use super::{audit, events};
use crate::config::UpdatesCfg;
use crate::db::models::enums::Severity;
use crate::runtime::ingress::dto::PendingRestart;

/// What is in flight, as the running service sees it.
#[async_trait::async_trait]
pub trait QuietProbe: Send + Sync {
    async fn snapshot(&self) -> anyhow::Result<Snapshot>;
}

/// The running service's probe: its write paths, its ledger, its operator actions.
///
/// It holds NARROW handles — a pool clone, the write-path tracker, the action counter — never
/// an [`crate::App`]: the app holds the controller, so a probe owning the app would be a
/// reference cycle that keeps the app (its process lock and pools) alive after the service
/// stopped, and the install could never take the lock (review B1). The supervisor also
/// [`UpdateController::detach`]es it when it stops.
pub struct ServiceProbe {
    pool: sqlx::SqlitePool,
    write_paths: tokio_util::task::TaskTracker,
    actions_running: Arc<std::sync::atomic::AtomicUsize>,
}

impl ServiceProbe {
    pub fn new(app: &crate::App, actions: &crate::operator_actions::ActionRunner) -> Self {
        Self {
            pool: app.db().clone(),
            write_paths: app.write_path_tasks().clone(),
            actions_running: actions.running_counter(),
        }
    }
}

#[async_trait::async_trait]
impl QuietProbe for ServiceProbe {
    async fn snapshot(&self) -> anyhow::Result<Snapshot> {
        let ledger = read_ledger(&self.pool).await?;
        Ok(Snapshot::of(
            self.write_paths.len(),
            self.actions_running.load(Ordering::SeqCst),
            ledger,
        ))
    }
}

/// What is in flight at the start, before anything runs ([`UpdateController::install_at_start`]):
/// no write path and no operator action has started yet — the ledger alone.
struct AtStartProbe(sqlx::SqlitePool);

#[async_trait::async_trait]
impl QuietProbe for AtStartProbe {
    async fn snapshot(&self) -> anyhow::Result<Snapshot> {
        Ok(Snapshot::of(0, 0, read_ledger(&self.0).await?))
    }
}

/// What the operator sees.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Status {
    pub running_version: String,
    pub enabled: bool,
    /// A release key is compiled in (without one the feature is inert).
    pub trusted_keys: bool,
    pub manifest_url: Option<String>,
    pub staged_version: Option<String>,
    pub staged_urgency: Option<String>,
    /// The state file's phase (`None` — no update was ever started here).
    pub state: Option<String>,
    /// The state file's last result.
    pub state_result: Option<String>,
    /// The package not taken again by itself (`FailedPackage::summary`), if any.
    pub failed_package: Option<String>,
    pub last_check: Option<String>,
    pub last_result: Option<String>,
    /// What the second signature file showed for the release the last check accepted
    /// (`<version>: <result in words>`; design §12.2).
    pub second_signature: Option<String>,
    /// What follows from it when it is not enough: `<version> waits for the second signature
    /// (<why>)` — not downloaded, not installed. `None` — enough, or nothing seen.
    pub install_waits: Option<String>,
    /// The automatic-install switch ([`super::auto_install`]); `None` — not read (no database
    /// to read it from).
    pub auto_install: Option<AutoInstall>,
    /// The staged release waiting for its moment, as the loop last found it: `(version, since
    /// — RFC 3339, what it waits for — `shift_open` / `document_in_progress` / `operator`)`.
    /// `None` — nothing waits.
    pub waiting: Option<(String, String, String)>,
}

impl Status {
    /// The staged release (`<version> (<urgency>)`) when it waits for the operator: the ban on
    /// automatic install is on and a release is staged. `None` otherwise.
    pub fn waiting_for_operator(&self) -> Option<String> {
        if self.auto_install != Some(AutoInstall::OnRequest) {
            return None;
        }
        match (&self.staged_version, &self.staged_urgency) {
            (Some(v), Some(u)) => Some(format!("{v} ({u})")),
            _ => None,
        }
    }

    /// The lines `prro admin update status` prints.
    pub fn lines(&self) -> Vec<String> {
        let or_dash = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".into());
        let mut lines = vec![
            format!("running_version={}", self.running_version),
            format!("enabled={}", self.enabled),
            format!("release_key_compiled_in={}", self.trusted_keys),
            format!("manifest_url={}", or_dash(&self.manifest_url)),
            format!(
                "staged={}",
                match (&self.staged_version, &self.staged_urgency) {
                    (Some(v), Some(u)) => format!("{v} ({u})"),
                    _ => "-".into(),
                }
            ),
            format!("state={}", or_dash(&self.state)),
            format!("state_result={}", or_dash(&self.state_result)),
            format!("failed_package={}", or_dash(&self.failed_package)),
            format!("last_check={}", or_dash(&self.last_check)),
            format!("last_result={}", or_dash(&self.last_result)),
            format!("second_signature={}", or_dash(&self.second_signature)),
        ];
        // What follows from the second signature, only when the release waits for it.
        if let Some(waits) = &self.install_waits {
            lines.push(format!("install={waits}"));
        }
        // "Only by the button": after every line above, which stay as they were.
        lines.push(format!(
            "auto_install={}",
            self.auto_install.map_or("-", AutoInstall::switch)
        ));
        if let Some(waiting) = self.waiting_for_operator() {
            lines.push(format!(
                "waiting_for_operator={waiting}: installed only on the operator's request \
                 (prro admin update install, by the same rules)"
            ));
        }
        lines
    }
}

/// The second signature file's answer for one release (by its manifest's SHA-256).
#[derive(Debug, Clone)]
struct ObservedSecondSignature {
    manifest_sha256: String,
    version: Version,
    result: SecondSignature,
    /// The second signature file's bytes as fetched (kept with a staged release for the start:
    /// `staged_release`). `None` — the source had none to give.
    file: Option<Vec<u8>>,
}

impl ObservedSecondSignature {
    /// The release and what it waits for, when the answer does not let it be installed.
    fn waits(&self) -> Option<(Version, String)> {
        second_signature::may_install(&self.result)
            .err()
            .map(|why| (self.version, why))
    }
}

/// [`UpdateController::last_look`] while a check goes on.
const CHECKING: &str = "checking";

/// The exit code of the operator's `install` refused because the release's second signature is
/// not enough (EX_NOPERM) — not "not now" (`75`): the release as it stands is never installed.
pub const EXIT_SECOND_SIGNATURE: i32 = 77;

/// `<version> waits for the second signature (<why>)` — the status line's `install=` value.
pub fn waiting_for_second_signature(version: Version, why: &str) -> String {
    format!("{version} waits for the second signature ({why})")
}

/// What the check and the operator's `install` answer for a release that waits for its second
/// signature: the release, what the second file showed, and that nothing was changed.
pub fn waits_for_second_signature(version: Version, why: &str) -> String {
    format!(
        "release {}: it is downloaded and installed only when {} distinct keys of the trust \
         root sign its manifest; nothing was changed",
        waiting_for_second_signature(version, why),
        prro_release_trust::RELEASE_ROOT_THRESHOLD
    )
}

/// Why `install` asked for nothing. Nothing was changed either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Withheld {
    /// Not now: nothing is staged, the service is not serving, or the rules ([`decide`]) do
    /// not allow it yet — why, in words.
    NotNow(String),
    /// The release's second signature is not enough ([`second_signature::may_install`]): it is
    /// not installed as it stands. `why` — what it waits for.
    SecondSignature { version: Version, why: String },
}

impl Withheld {
    /// The refusal in words (the command line's line, the loop's record).
    pub fn line(&self) -> String {
        match self {
            Withheld::NotNow(why) => why.clone(),
            Withheld::SecondSignature { version, why } => waits_for_second_signature(*version, why),
        }
    }

    /// The command line's exit code: `75` not now, [`EXIT_SECOND_SIGNATURE`] for the second
    /// signature.
    pub fn exit_code(&self) -> i32 {
        match self {
            Withheld::NotNow(_) => 75,
            Withheld::SecondSignature { .. } => EXIT_SECOND_SIGNATURE,
        }
    }
}

/// What the old rule's checks say of a manifest ([`UpdateController::verdict_on_manifest`]).
enum Verdict {
    Accepted(Release),
    /// Not newer than the running version: the line to answer.
    UpToDate(String),
    /// Refused (and audited): the line to answer.
    Refused(String),
}

/// The update controller (module docs).
pub struct UpdateController {
    cfg: UpdatesCfg,
    layout: Layout,
    trust: Trust,
    config_path: PathBuf,
    staged: Mutex<Option<Staged>>,
    last_check: Mutex<Option<String>>,
    last_result: Mutex<Option<String>>,
    probe: Mutex<Option<Arc<dyn QuietProbe>>>,
    pool: Mutex<Option<sqlx::SqlitePool>>,
    /// One check at a time (the loop's and the operator's).
    check_gate: tokio::sync::Mutex<()>,
    install: watch::Sender<Option<Staged>>,
    confirm_pending: AtomicBool,
    check_now: tokio::sync::Notify,
    /// Set when the service stops: a download in progress ends at its next read.
    cancel: Arc<AtomicBool>,
    /// Held by a blocking part of a check while it runs (the stop waits for it).
    blocking: Arc<tokio::sync::Mutex<()>>,
    /// The failed package (its SHA-256) whose refusal is audited already: one row, not one
    /// per check.
    not_retried_audited: Mutex<Option<String>>,
    /// The second signature file's answer for the release the last check accepted
    /// ([`UpdateController::observe_second_signature`]).
    second_signature: Mutex<Option<ObservedSecondSignature>>,
    /// The staged release waiting for its moment, as the loop last found it.
    waiting: Mutex<Option<Waiting>>,
    /// Where the waiting release is published for the status route (the serving process's
    /// listener fronts, `update::serve`); `None` — nowhere.
    pending_restart: Mutex<Option<Arc<watch::Sender<Option<PendingRestart>>>>>,
    /// This start may install a staged release before it serves ([`Self::install_at_start`]);
    /// taken once.
    install_at_start: AtomicBool,
    /// The last look at the source in one word ([`Self::last_look`]).
    looked: Mutex<Option<(chrono::DateTime<chrono::Utc>, &'static str)>>,
    /// The collector's wish that was refused for a reason worth a wait, and when it was last
    /// tried ([`Self::collector_wish`]).
    wish_tried: Mutex<Option<(String, std::time::Instant)>>,
}

/// A staged release waiting for its moment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Waiting {
    version: Version,
    since: chrono::DateTime<chrono::Utc>,
    /// `shift_open` / `document_in_progress` / `operator`.
    waits_for: &'static str,
}

/// What a waiting release waits for, in the status route's words: a shift open on a register.
pub const WAITS_FOR_SHIFT: &str = "shift_open";
/// … a document on its way.
pub const WAITS_FOR_DOCUMENT: &str = "document_in_progress";
/// … the operator's request (automatic install is off, or its switch cannot be read).
pub const WAITS_FOR_OPERATOR_REQUEST: &str = "operator";

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl UpdateController {
    pub fn new(cfg: UpdatesCfg, layout: Layout, trust: Trust, config_path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            layout,
            trust,
            config_path,
            staged: Mutex::new(None),
            last_check: Mutex::new(None),
            last_result: Mutex::new(None),
            probe: Mutex::new(None),
            pool: Mutex::new(None),
            check_gate: tokio::sync::Mutex::new(()),
            install: watch::channel(None).0,
            confirm_pending: AtomicBool::new(false),
            check_now: tokio::sync::Notify::new(),
            cancel: Arc::new(AtomicBool::new(false)),
            blocking: Arc::new(tokio::sync::Mutex::new(())),
            not_retried_audited: Mutex::new(None),
            second_signature: Mutex::new(None),
            waiting: Mutex::new(None),
            pending_restart: Mutex::new(None),
            install_at_start: AtomicBool::new(false),
            looked: Mutex::new(None),
            wish_tried: Mutex::new(None),
        })
    }

    /// Publish the waiting release to `notes` from now on (the serving process's listener
    /// fronts show it in `GET /v1/status/:fn` as `pending_restart`).
    pub fn publish_pending_restart_to(&self, notes: Arc<watch::Sender<Option<PendingRestart>>>) {
        *lock(&self.pending_restart) = Some(notes);
    }

    /// The staged release `version` waits for `waits_for` (`None` — it does not wait: nothing
    /// staged, or its install was asked for). "Since" is the first look that found this version
    /// waiting, kept while it keeps waiting, whatever for.
    fn note_waiting(&self, version: Option<Version>, waits_for: Option<&'static str>) {
        let now = {
            let mut waiting = lock(&self.waiting);
            *waiting = match (version, waits_for) {
                (Some(version), Some(waits_for)) => Some(Waiting {
                    version,
                    since: waiting
                        .as_ref()
                        .filter(|w| w.version == version)
                        .map_or_else(chrono::Utc::now, |w| w.since),
                    waits_for,
                }),
                _ => None,
            };
            waiting.clone()
        };
        if let Some(notes) = lock(&self.pending_restart).as_ref() {
            notes.send_replace(now.map(|w| PendingRestart {
                reason: "update".into(),
                version: Some(w.version.to_string()),
                since: w.since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                waits_for: w.waits_for.into(),
            }));
        }
    }

    pub fn enabled(&self) -> bool {
        self.cfg.enabled
    }
    pub fn layout(&self) -> &Layout {
        &self.layout
    }
    pub fn trust(&self) -> &Trust {
        &self.trust
    }
    pub fn config_path(&self) -> &std::path::Path {
        &self.config_path
    }

    /// The running service attaches what `install` judges by, and where audits go.
    pub fn attach(&self, probe: Arc<dyn QuietProbe>, pool: sqlx::SqlitePool) {
        *lock(&self.probe) = Some(probe);
        *lock(&self.pool) = Some(pool);
    }

    /// The service stopped: let go of its probe and pool (the supervisor calls this when it
    /// returns), so nothing of the stopped service outlives it.
    pub fn detach(&self) {
        *lock(&self.probe) = None;
        *lock(&self.pool) = None;
    }

    fn audit_pool(&self) -> Option<sqlx::SqlitePool> {
        lock(&self.pool).clone()
    }

    /// This start is a new program that must confirm before it serves.
    pub fn set_confirm_pending(&self, pending: bool) {
        self.confirm_pending.store(pending, Ordering::SeqCst);
    }

    /// Confirm the update if this start awaits it — called by the supervisor after the
    /// start-up checks and BEFORE the boot reconciliation and the first request.
    ///
    /// Fails CLOSED (review B2): a start that awaits confirmation but finds the state file
    /// in any other phase (another process changed it, or it was damaged) does not serve —
    /// serving unconfirmed would let a later start restore the old database over documents
    /// issued now.
    pub async fn confirm_if_pending(&self, pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
        if self.confirm_pending.swap(false, Ordering::SeqCst) {
            let confirmed = super::apply::confirm(&self.layout, pool)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            if !confirmed {
                anyhow::bail!(
                    "this start awaits the confirmation of an update, but the update state file \
                     {} is no longer `awaiting_confirmation`; not serving — see \
                     docs/operations/self-update.md",
                    self.layout.state_file().display()
                );
            }
            // A release is installed: the wait of "an update pending" ends.
            pending::clear(pool).await;
        }
        Ok(())
    }

    fn record(&self, result: &str) {
        *lock(&self.last_check) = Some(chrono::Utc::now().to_rfc3339());
        *lock(&self.last_result) = Some(result.to_string());
    }

    pub fn staged(&self) -> Option<Staged> {
        lock(&self.staged).clone()
    }

    /// TEST SEAM / restart: put a verified package in place as staged.
    pub fn set_staged(&self, staged: Option<Staged>) {
        *lock(&self.staged) = staged;
    }

    /// `status`.
    pub fn status(&self) -> Status {
        let st = state::load(&self.layout.state_file()).ok().flatten();
        let staged = self.staged();
        let observed = lock(&self.second_signature).clone();
        Status {
            running_version: super::RUNNING_VERSION.to_string(),
            enabled: self.cfg.enabled,
            trusted_keys: self.trust.has_keys(),
            manifest_url: self
                .cfg
                .manifest_url
                .as_deref()
                .map(crate::config::shown_address),
            staged_version: staged.as_ref().map(|s| s.release.version.to_string()),
            staged_urgency: staged
                .as_ref()
                .map(|s| s.release.urgency.as_str().to_string()),
            state: st.as_ref().map(|s| s.phase.as_str().to_string()),
            failed_package: st
                .as_ref()
                .and_then(|s| s.failed_package.as_ref())
                .map(state::FailedPackage::summary),
            state_result: st.and_then(|s| s.last_result),
            last_check: lock(&self.last_check).clone(),
            last_result: lock(&self.last_result).clone(),
            second_signature: observed
                .as_ref()
                .map(|o| format!("{}: {}", o.version, o.result.in_words())),
            install_waits: observed
                .as_ref()
                .and_then(ObservedSecondSignature::waits)
                .map(|(version, why)| waiting_for_second_signature(version, &why)),
            auto_install: None,
            waiting: lock(&self.waiting).as_ref().map(|w| {
                (
                    w.version.to_string(),
                    w.since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    w.waits_for.to_string(),
                )
            }),
        }
    }

    /// `status`, with what the database holds read from `pool`: the automatic-install switch (a
    /// failed read leaves it `None`) and the address of the channel in force.
    pub async fn status_with_switch(&self, pool: &sqlx::SqlitePool) -> Status {
        let mut status = self.status();
        status.auto_install = auto_install::mode(pool).await.ok();
        if let Ok(now) = self.channel(pool).await {
            status.manifest_url = now.address.as_deref().map(crate::config::shown_address);
        }
        status
    }

    /// The update channel in force ([`channel`]).
    pub async fn channel(&self, pool: &sqlx::SqlitePool) -> sqlx::Result<channel::InForce> {
        channel::in_force(pool, self.cfg.manifest_url.as_deref()).await
    }

    /// The last look at the source by this run of the service: when, and what came of it —
    /// `checking`, `up_to_date`, `staged`, `waits_second_signature`, `refused`, `not_retried`,
    /// `failed`.
    pub fn last_look(&self) -> Option<(chrono::DateTime<chrono::Utc>, &'static str)> {
        *lock(&self.looked)
    }

    fn looked(&self, what: &'static str) {
        *lock(&self.looked) = Some((chrono::Utc::now(), what));
    }

    /// At the start, before a staged release may be installed: a switch of the channel set over
    /// another configured address is dropped — and what is staged was then taken from the channel
    /// it named, so that is forgotten too.
    pub async fn take_up_channel(&self, pool: &sqlx::SqlitePool) {
        match channel::drop_stale(pool, self.cfg.manifest_url.as_deref()).await {
            Ok(false) => {}
            Ok(true) => {
                tracing::info!(target: "prro::update", "[updates] manifest_url has changed: the channel switched to before is dropped");
                if let Err(e) = self.forget_staged(pool).await {
                    tracing::warn!(target: "prro::update", "{}", e.line());
                }
            }
            Err(e) => {
                tracing::warn!(target: "prro::update", error = %e, "whether the switch of the update channel still stands could not be read");
            }
        }
    }

    /// Forget the staged release, in memory and on disk: nothing of it is installed any more —
    /// by the loop, the operator or a start. Refused when its install has been asked for already.
    async fn forget_staged(&self, pool: &sqlx::SqlitePool) -> Result<(), channel::Refused> {
        let was = {
            // `install` hands over what is staged under this lock.
            let mut staged = lock(&self.staged);
            if self.install.borrow().is_some() {
                return Err(channel::Refused::Busy);
            }
            staged.take()
        };
        let dir = super::staged_release::dir_in(&self.layout.staging_dir);
        if let Err(e) = super::staged_release::remove(&dir) {
            self.set_staged(was);
            return Err(channel::Refused::Staged(e.to_string()));
        }
        *lock(&self.second_signature) = None;
        self.note_waiting(None, None);
        pending::clear(pool).await;
        Ok(())
    }

    /// Take the updates from the channel `name` from now on; `via` — who asks (module
    /// [`channel`]: ONE implementation behind every entrance). The channel's manifest is fetched
    /// and verified FIRST; refused — nothing is changed. Then what was staged from the channel in
    /// force until now is forgotten, the switch is stored, and the loop looks at once. A refusal
    /// is recorded for the next report; the collector's, by [`Self::collector_wish`].
    pub async fn set_channel(
        &self,
        name: &str,
        via: &str,
    ) -> Result<channel::Set, channel::Refused> {
        let done = self.switch_channel(name, via).await;
        if let (Err(refused), Some(pool)) = (&done, self.audit_pool()) {
            if via != channel::VIA_COLLECTOR && !refused.passing() {
                self.keep_refusal(&pool, name, via, refused).await;
            }
        }
        done
    }

    async fn keep_refusal(
        &self,
        pool: &sqlx::SqlitePool,
        name: &str,
        via: &str,
        refused: &channel::Refused,
    ) {
        if let Err(e) = channel::note_refused(pool, name, via, refused, chrono::Utc::now()).await {
            tracing::warn!(target: "prro::update", error = %e, "the refused switch of the update channel was not recorded");
        }
    }

    async fn switch_channel(
        &self,
        name: &str,
        via: &str,
    ) -> Result<channel::Set, channel::Refused> {
        use channel::Refused;
        let database = |e: sqlx::Error| Refused::Database(e.to_string());
        if !channel::valid_name(name) {
            return Err(Refused::BadName);
        }
        let pool = self.audit_pool().ok_or(Refused::NotServing)?;
        let configured = self.cfg.manifest_url.as_deref().ok_or(Refused::NoSource)?;
        let address = channel::with_channel(configured, name).ok_or(Refused::NoChannelInAddress)?;
        // No check runs beside a switch: one begun on the old channel would stage from it after.
        let _one = self.check_gate.try_lock().map_err(|_| Refused::Busy)?;
        let from = self.channel(&pool).await.map_err(database)?.name;
        if from.as_deref() == Some(name) {
            return Ok(channel::Set::Unchanged(name.to_string()));
        }
        let seen_before = lock(&self.second_signature).clone();
        let mut offers = match self.prove_source(&address).await {
            Ok(offers) => offers,
            Err(why) => {
                // `status` goes on showing what the channel in force showed.
                *lock(&self.second_signature) = seen_before;
                return Err(Refused::NotProven(why));
            }
        };
        self.forget_staged(&pool).await?;
        channel::store(
            &pool,
            from.as_deref(),
            configured,
            name,
            via,
            chrono::Utc::now(),
        )
        .await
        .map_err(database)?;
        tracing::info!(target: "prro::update", channel = name, via, "the updates come from another channel now: {offers}");
        if !self.cfg.enabled {
            offers.push_str("; updates are off ([updates] enabled = false): nothing is installed");
        }
        self.check_soon();
        Ok(channel::Set::Changed {
            from,
            to: name.to_string(),
            offers,
        })
    }

    /// Does `url` serve a manifest an ordinary check takes? The check's own steps in the check's
    /// own order ([`Self::check_inner`]) and no further: nothing of a package is asked for. `Ok` —
    /// what it offers, in words.
    async fn prove_source(&self, url: &str) -> Result<String, String> {
        let (bytes, sig) = self.fetch_signed(url).await?;
        let release = match self.verdict_on_manifest(&bytes, &sig).await {
            Verdict::Accepted(release) => release,
            Verdict::UpToDate(line) => return Ok(line),
            Verdict::Refused(line) => return Err(line),
        };
        let second = self
            .observe_second_signature(url, &bytes, &sig, &release)
            .await;
        second_signature::may_install(&second)
            .map_err(|why| waiting_for_second_signature(release.version, &why))?;
        Ok(format!(
            "it offers {} ({})",
            release.version,
            release.urgency.as_str()
        ))
    }

    /// The collector's answer to a report or a pulse: the channel it wishes for this
    /// installation, or none. Asked of [`Self::set_channel`]'s own implementation, ONCE per wish:
    /// the collector repeats a wish until a report shows the channel, and a wish done is not done
    /// again (a person may have moved on since). One refused is recorded once per reason, and
    /// tried again — at most once per check interval when that asks the update source — while
    /// the collector repeats it. `true` — the next report has something new to say of it.
    pub async fn collector_wish(&self, wish: Option<&str>) -> bool {
        let Some(pool) = self.audit_pool() else {
            return false;
        };
        match self.answer_wish(&pool, wish).await {
            Ok(news) => news,
            Err(e) => {
                tracing::warn!(target: "prro::update", error = %e, "the collector's wish for an update channel could not be answered");
                false
            }
        }
    }

    async fn answer_wish(&self, pool: &sqlx::SqlitePool, wish: Option<&str>) -> sqlx::Result<bool> {
        let kept = channel::wish(pool).await?;
        let Some(name) = wish else {
            if kept.is_some() {
                *lock(&self.wish_tried) = None;
                channel::wish_withdrawn(pool).await?;
            }
            return Ok(false);
        };
        let done = channel::Wish::new(name, channel::DONE);
        if kept.as_ref() == Some(&done) {
            return Ok(false);
        }
        let again = Duration::from_secs(self.cfg.clamped_check_interval_secs());
        if lock(&self.wish_tried)
            .as_ref()
            .is_some_and(|(tried, at)| tried == name && at.elapsed() < again)
        {
            return Ok(false);
        }
        // A wrong name is refused as such, whatever the list allows.
        let answer = if channel::valid_name(name) && !self.cfg.collector_may_choose(name) {
            Err(channel::Refused::NotAllowed)
        } else {
            self.set_channel(name, channel::VIA_COLLECTOR).await
        };
        let refused = match answer {
            Ok(_) => {
                *lock(&self.wish_tried) = None;
                channel::keep_wish(pool, &done).await?;
                return Ok(true);
            }
            Err(refused) if refused.passing() => return Ok(false),
            Err(refused) => refused,
        };
        *lock(&self.wish_tried) = refused
            .worth_a_wait()
            .then(|| (name.to_string(), std::time::Instant::now()));
        let answered = channel::Wish::new(name, refused.code());
        if kept.as_ref() == Some(&answered) {
            return Ok(false);
        }
        tracing::warn!(target: "prro::update", "the collector's wish for another update channel is refused: {}", refused.line());
        channel::keep_wish(pool, &answered).await?;
        self.keep_refusal(pool, name, channel::VIA_COLLECTOR, &refused)
            .await;
        Ok(true)
    }

    /// What a report says of the updates: words of ours, versions and the channels' names only —
    /// no address, no path. It reads what is kept already and changes nothing; what cannot be
    /// read is left out.
    pub async fn for_report(&self, pool: &sqlx::SqlitePool) -> prro_telemetry_contract::Updates {
        let now = self.channel(pool).await.unwrap_or_default();
        let (by, at) = now.set.unzip();
        let look = self.last_look();
        let waiting = match self.staged() {
            Some(staged) => Some(prro_telemetry_contract::UpdateWaiting {
                version: staged.release.version.to_string(),
                since: pending::recorded_since(pool, chrono::Utc::now())
                    .await
                    .map(crate::telemetry::rfc3339),
            }),
            None => None,
        };
        // The last install that ENDED: one under way has no outcome yet.
        let last_install = state::load(&self.layout.state_file())
            .ok()
            .flatten()
            .filter(|st| st.phase.is_terminal())
            .and_then(|st| {
                let at = chrono::DateTime::parse_from_rfc3339(&st.updated_at).ok()?;
                Some(prro_telemetry_contract::UpdateInstall {
                    version: st.to_version,
                    at: crate::telemetry::rfc3339(at.with_timezone(&chrono::Utc)),
                    outcome: st.phase.as_str().to_string(),
                })
            });
        prro_telemetry_contract::Updates {
            enabled: self.cfg.enabled,
            channel: now.name.filter(|n| channel::valid_name(n)),
            channel_set_by: by,
            channel_set_at: at,
            last_check_at: look
                .map(|(at, _)| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            last_check: look.map(|(_, what)| what.to_string()),
            channel_refused: channel::last_refused(pool).await.ok().flatten().map(|r| {
                prro_telemetry_contract::ChannelRefused {
                    channel: r.channel,
                    by: r.via,
                    code: r.code,
                    why: r.why,
                    at: r.at,
                }
            }),
            only_by_button: auto_install::mode(pool)
                .await
                .ok()
                .map(|mode| mode == AutoInstall::OnRequest),
            waiting,
            last_install,
        }
    }

    /// `check`: ask the source, verify, download, stage. `Ok` — what happened, in words. A
    /// release whose package is remembered as failed is refused (module docs).
    pub async fn check(&self) -> Result<String, String> {
        self.check_with(false).await
    }

    /// `check --retry-failed` (admin page: «Спробувати ще раз»): the same check, except that
    /// a release whose package is remembered as failed is downloaded and staged once more —
    /// one attempt: the install that follows goes by the same rules, and if it fails again the
    /// package is remembered again.
    pub async fn check_retrying_failed(&self) -> Result<String, String> {
        self.check_with(true).await
    }

    async fn check_with(&self, retry_failed: bool) -> Result<String, String> {
        let _one = self.check_gate.lock().await;
        let result = self.check_inner(retry_failed).await;
        // It ended without a word of its own: no answer, no room, no source.
        if self.last_look().is_some_and(|(_, what)| what == CHECKING) {
            self.looked("failed");
        }
        let line = match &result {
            Ok(s) | Err(s) => s.clone(),
        };
        self.record(&line);
        result
    }

    /// Where the manifest is asked for now: the configured address, with the channel switched to
    /// ([`channel`]).
    async fn source(&self) -> Result<Option<String>, String> {
        let Some(pool) = self.audit_pool() else {
            return Ok(self.cfg.manifest_url.clone());
        };
        self.channel(&pool)
            .await
            .map(|now| now.address)
            .map_err(|e| format!("the update channel in force could not be read ({e})"))
    }

    /// The manifest at `url` and its signature file. Every blocking part runs holding `blocking`,
    /// so a stop can wait for it to end (review R2-3: never left behind for the runtime's drop to
    /// wait on).
    async fn fetch_signed(&self, url: &str) -> Result<(Vec<u8>, String), String> {
        let url = url.to_string();
        let running = self.blocking.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _running = running;
            fetch::fetch_manifest(&url)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
    }

    async fn check_inner(&self, retry_failed: bool) -> Result<String, String> {
        if !self.cfg.enabled {
            return Err("updates are disabled ([updates] enabled = false)".into());
        }
        self.looked(CHECKING);
        let Some(url) = self.source().await? else {
            return Err("no update source: [updates] manifest_url is not set".into());
        };
        if !self.trust.has_keys() {
            return Err(Refusal::NoTrustedKey.to_string());
        }
        let (bytes, sig) = self.fetch_signed(&url).await?;
        let release = match self.verdict_on_manifest(&bytes, &sig).await {
            Verdict::Accepted(release) => release,
            Verdict::UpToDate(line) => {
                self.looked("up_to_date");
                // Nothing newer is pending: the wait of a pending release ends here.
                if let Some(pool) = self.audit_pool() {
                    pending::clear(&pool).await;
                }
                return Ok(line);
            }
            Verdict::Refused(line) => {
                self.looked("refused");
                return Err(line);
            }
        };
        // The second signature (design §12.2) — REQUIRED: only a manifest the rules above
        // accept is shown to the trust root, and nothing about the package (staged, failed,
        // downloaded) is looked at before the one decision says yes. A release that waits is
        // not downloaded and not remembered as failed; the next check asks its `.sig2` again.
        let second = self
            .observe_second_signature(&url, &bytes, &sig, &release)
            .await;
        if let Err(why) = second_signature::may_install(&second) {
            self.looked("waits_second_signature");
            return Err(waits_for_second_signature(release.version, &why));
        }
        if let Some(staged) = self.staged() {
            if staged.release == release && staged.package.exists() {
                self.looked("staged");
                self.note_pending().await;
                return Ok(format!(
                    "{} ({}) is staged",
                    release.version,
                    release.urgency.as_str()
                ));
            }
        }
        // A package that failed its pre-flight or was rolled back is not taken again by
        // itself — refused before anything is downloaded — unless the operator asked for one
        // more attempt (module docs). A release with another package is not this one.
        let failed = self.failed_package_of(&release);
        if let Some(failed) = &failed {
            if !retry_failed {
                self.looked("not_retried");
                self.audit_not_retried(failed).await;
                return Err(not_retried(failed));
            }
        }
        let package_url = fetch::package_url(&url, &release.package_url);
        let staging = self.layout.staging_dir.clone();
        let r = release.clone();
        let running = self.blocking.clone().lock_owned().await;
        let cancel = Arc::clone(&self.cancel);
        let package = tokio::task::spawn_blocking(move || {
            let _running = running;
            let deadline = fetch::download_deadline(r.package_size);
            fetch::download(
                &package_url,
                &staging,
                &r,
                &fetch::available_space,
                deadline,
                &cancel,
            )
        })
        .await
        .map_err(|e| e.to_string())?;
        let package = match package {
            Ok(package) => package,
            // The package is not the one the signed manifest names: a refusal of the release
            // (no network, no room, a stop: not one — retried at the next check).
            Err(
                e
                @ fetch::FetchError::Refused(Refusal::SizeMismatch { .. } | Refusal::HashMismatch),
            ) => {
                self.looked("refused");
                self.audit_refused(&e.to_string()).await;
                return Err(format!("release refused: {e}"));
            }
            Err(e) => return Err(e.to_string()),
        };
        let mut message = format!(
            "{} ({}) is downloaded, verified and staged",
            release.version,
            release.urgency.as_str()
        );
        if let Some(failed) = &failed {
            message.push_str(&format!(
                " — once more, as asked (it {} at {})",
                failed.why_in_words(),
                failed.at
            ));
        }
        if let Some(pool) = self.audit_pool() {
            audit(
                &pool,
                events::STAGED,
                Severity::Info,
                &serde_json::json!({
                    "version": release.version, "urgency": release.urgency.as_str(),
                    "issued_at": release.issued_at,
                }),
            )
            .await;
        }
        // Its signed files, exactly as fetched, beside the package: what a start verifies again
        // and installs before it serves (`install_at_start`). Best effort: without them the
        // start leaves the release to the loop, as before.
        let second_file = lock(&self.second_signature)
            .as_ref()
            .and_then(|o| o.file.clone());
        match second_file {
            Some(second_file) => {
                if let Err(e) = super::staged_release::store(
                    &super::staged_release::dir_in(&self.layout.staging_dir),
                    &bytes,
                    &sig,
                    &second_file,
                ) {
                    tracing::warn!(target: "prro::update", error = %e, "the staged release's signed files were not kept; a start leaves it to the loop");
                }
            }
            None => {
                tracing::warn!(target: "prro::update", "the second signature file is not at hand; a start leaves the staged release to the loop");
            }
        }
        self.set_staged(Some(Staged {
            release,
            package,
            second_signature: second,
        }));
        self.looked("staged");
        self.note_pending().await;
        Ok(message)
    }

    /// The old rule's checks of a manifest, in their order — every path asks them: the release
    /// key's signature and the content ([`verify_manifest`]: target, a version above the running
    /// one, `min_from_version`, …), then a replay (an `issued_at` before the last release this
    /// gateway went to install). A refusal is audited (`UPDATE_REFUSED`) where audits go.
    async fn verdict_on_manifest(&self, bytes: &[u8], sig: &str) -> Verdict {
        let release = match verify_manifest(&self.trust, bytes, sig) {
            Ok(r) => r,
            Err(Refusal::NotNewer { running, .. }) => {
                return Verdict::UpToDate(format!("up to date ({running})"));
            }
            Err(refusal) => {
                self.audit_refused(&refusal.to_string()).await;
                return Verdict::Refused(format!("release refused: {refusal}"));
            }
        };
        let last = state::load(&self.layout.state_file()).ok().flatten();
        // Replay (review N1): a signed manifest issued BEFORE the last one this gateway went
        // to install is refused — an old release cannot be served again as if it were news.
        if let Some(last) = last.and_then(|s| s.issued_at) {
            if issued_before(&release.issued_at, &last) {
                let why = format!(
                    "issued at {}, before the last release taken ({last})",
                    release.issued_at
                );
                self.audit_refused(&why).await;
                return Verdict::Refused(format!("release refused: {why}"));
            }
        }
        Verdict::Accepted(release)
    }

    /// The package of `release`, when it is remembered as failed (its pre-flight failed or it
    /// was rolled back here: the state file's `failed_package`, by its SHA-256).
    fn failed_package_of(&self, release: &Release) -> Option<state::FailedPackage> {
        state::load(&self.layout.state_file())
            .ok()
            .flatten()
            .and_then(|s| s.failed_package)
            .filter(|f| f.package_sha256 == super::manifest::to_hex(&release.package_sha256))
    }

    /// A release is staged and waits: the first time this gateway had one is kept
    /// ([`pending`]) — while any release is pending, the wait counts from then.
    async fn note_pending(&self) {
        if let Some(pool) = self.audit_pool() {
            pending::note(&pool, chrono::Utc::now()).await;
        }
    }

    /// Allow (or not) [`Self::install_at_start`] for this start — the serving process allows it
    /// for its FIRST serving round only: one attempt per start, never a loop.
    pub fn allow_install_at_start(&self, allowed: bool) {
        self.install_at_start.store(allowed, Ordering::SeqCst);
    }

    /// At the start, after the boot reconciliation and before anything is served: a release
    /// staged before this start (its signed files and package on disk, `staged_release`) is
    /// verified AGAIN with the check's own functions — [`Self::verdict_on_manifest`], the
    /// second signature by the trust root ([`second_signature::judge`] and
    /// [`second_signature::may_install`] over the kept `.sig2`), a package remembered as failed
    /// ([`Self::failed_package_of`]), the package's size and SHA-256
    /// ([`super::manifest::verify_package`]) — and, when the rules allow ([`decide`] over the
    /// reconciled ledger, nothing running yet), its install is asked for, as the loop asks it.
    /// `true` — asked: the serving process stops the core before it serves and installs.
    ///
    /// Nothing happens (`false`) when this start is not allowed it
    /// ([`Self::allow_install_at_start`]), updates are off, "only by the button" is on (or its
    /// switch cannot be read), the files or the package are absent or incomplete (the loop
    /// downloads later; the start never waits for the network), any check refuses the release,
    /// or the rules say wait (the loop takes it from there — it is staged for it).
    pub async fn install_at_start(&self, pool: &sqlx::SqlitePool) -> bool {
        if !self.install_at_start.swap(false, Ordering::SeqCst) {
            return false;
        }
        if !self.cfg.enabled {
            return false;
        }
        if !matches!(auto_install::mode(pool).await, Ok(AutoInstall::Automatic)) {
            tracing::info!(target: "prro::update", "a staged release is not installed at the start: automatic install is off (or its switch cannot be read)");
            return false;
        }
        let Some((bytes, sig, second_file)) =
            super::staged_release::load(&super::staged_release::dir_in(&self.layout.staging_dir))
        else {
            return false;
        };
        let release = match self.verdict_on_manifest(&bytes, &sig).await {
            Verdict::Accepted(release) => release,
            Verdict::UpToDate(_) => return false,
            Verdict::Refused(line) => {
                tracing::warn!(target: "prro::update", "the staged release is not installed at the start: {line}");
                return false;
            }
        };
        let second = second_signature::judge(
            self.trust.root(),
            &bytes,
            &sig,
            fetch::SecondSignatureFile::Found(second_file),
        );
        if let Err(why) = second_signature::may_install(&second) {
            tracing::info!(target: "prro::update", "the staged release is not installed at the start: {}", waits_for_second_signature(release.version, &why));
            return false;
        }
        if let Some(failed) = self.failed_package_of(&release) {
            tracing::info!(target: "prro::update", "the staged release is not installed at the start: {}", not_retried(&failed));
            return false;
        }
        let package = fetch::staged_package_path(&self.layout.staging_dir, &release);
        if let Err(refusal) = super::manifest::verify_package(&package, &release) {
            tracing::info!(target: "prro::update", %refusal, "the staged package is absent or incomplete; the loop downloads it later");
            return false;
        }
        self.set_staged(Some(Staged {
            release,
            package,
            second_signature: second,
        }));
        pending::note(pool, chrono::Utc::now()).await;
        // The SAME install as the loop's and the operator's ([`Self::install`]: the second
        // signature, the rules — a normal release waiting too long taken as urgent — and the
        // request), over the ledger as the start left it: nothing runs yet. The service attaches
        // its own probe before it serves.
        self.attach(Arc::new(AtStartProbe(pool.clone())), pool.clone());
        match self.install().await {
            Ok(line) => {
                tracing::info!(target: "prro::update", "at the start, before anything is served: {line}");
                true
            }
            Err(withheld) => {
                self.record(&format!("not installed at the start: {}", withheld.line()));
                false
            }
        }
    }

    /// `staged` as the rules take it now: a NORMAL release that has waited
    /// `[updates] escalate_after_days` days since this gateway first had a release pending
    /// ([`pending`]) is installed as an URGENT one from then on — reported once per release
    /// through the problem journal. Anything else: as it is.
    async fn as_installed(&self, mut staged: Staged, pool: &sqlx::SqlitePool) -> Staged {
        if staged.release.urgency != Urgency::Normal || self.cfg.escalate_after_days == 0 {
            return staged;
        }
        let now = chrono::Utc::now();
        let Some(since) = pending::since(pool, now).await else {
            return staged;
        };
        let waited = now - since;
        // Bounded to a century: a larger setting means "never" in practice and must not
        // overflow the time arithmetic.
        let threshold = i64::from(self.cfg.escalate_after_days.min(36_500));
        if waited < chrono::Duration::days(threshold) {
            return staged;
        }
        pending::report_waited(
            pool,
            &staged.release,
            since,
            waited,
            self.cfg.escalate_after_days,
        )
        .await;
        staged.release.urgency = Urgency::Urgent;
        staged
    }

    /// The second signature of an accepted release (design §12.2; module
    /// [`second_signature`]): fetch `<manifest address>.sig2`, judge the line of `.sig` and the
    /// lines of `.sig2` together against the trust root over exactly `bytes`, keep the answer
    /// for `status`, audit it, and return it — the check decides by it.
    ///
    /// Asked again at every check until the answer is "enough" (an earlier "missing" is never
    /// kept for a later check: the second file may be published or fixed meanwhile); "enough"
    /// stands for that manifest for the run of the service. Audited once per release and answer
    /// (a release that keeps waiting is one row, not one per check — what the problem journal
    /// takes it from).
    async fn observe_second_signature(
        &self,
        url: &str,
        bytes: &[u8],
        sig: &str,
        release: &Release,
    ) -> SecondSignature {
        let manifest_sha256 =
            super::manifest::to_hex(&<sha2::Sha256 as sha2::Digest>::digest(bytes));
        let earlier = lock(&self.second_signature)
            .clone()
            .filter(|o| o.manifest_sha256 == manifest_sha256);
        if let Some(stands) = earlier.as_ref().filter(|o| !o.result.asked_again()) {
            return stands.result.clone();
        }
        let file = {
            let url = url.to_string();
            let running = self.blocking.clone().lock_owned().await;
            tokio::task::spawn_blocking(move || {
                let _running = running;
                fetch::fetch_second_signature(&url)
            })
            .await
            .unwrap_or_else(|e| fetch::SecondSignatureFile::Unfetchable(e.to_string()))
        };
        let kept = match &file {
            fetch::SecondSignatureFile::Found(body) => Some(body.clone()),
            _ => None,
        };
        let result = second_signature::judge(self.trust.root(), bytes, sig, file);
        let audited_already = earlier.is_some_and(|o| o.result.kind() == result.kind());
        *lock(&self.second_signature) = Some(ObservedSecondSignature {
            manifest_sha256: manifest_sha256.clone(),
            version: release.version,
            result: result.clone(),
            file: kept,
        });
        if audited_already {
            return result;
        }
        tracing::info!(
            target: "prro::update",
            "second signature of {} (required to install): {}",
            release.version,
            result.in_words()
        );
        let Some(pool) = self.audit_pool() else {
            return result;
        };
        let (keys, needed) = match &result {
            SecondSignature::Enough { keys, needed }
            | SecondSignature::NotEnough { keys, needed } => (Some(*keys), Some(*needed)),
            _ => (None, None),
        };
        let severity = if matches!(result, SecondSignature::Enough { .. }) {
            Severity::Info
        } else {
            Severity::Warning
        };
        audit(
            &pool,
            events::SECOND_SIGNATURE,
            severity,
            &serde_json::json!({
                "version": release.version, "manifest_sha256": manifest_sha256,
                "result": result.kind(), "code": result.code(), "keys": keys, "needed": needed,
                "detail": result.in_words(), "required": true,
            }),
        )
        .await;
        result
    }

    /// The audit row of a refused release (`UPDATE_REFUSED`, WARNING): a manifest the trust
    /// check refuses, a replayed one, a package whose size or SHA-256 is not the manifest's.
    async fn audit_refused(&self, reason: &str) {
        if let Some(pool) = self.audit_pool() {
            audit(
                &pool,
                events::REFUSED,
                Severity::Warning,
                &serde_json::json!({ "reason": reason }),
            )
            .await;
        }
    }

    /// The audit row of a refused failed package — written for the first refusal of that
    /// package (per run of the service), not for every check.
    async fn audit_not_retried(&self, failed: &state::FailedPackage) {
        let Some(pool) = self.audit_pool() else {
            return;
        };
        {
            let mut audited = lock(&self.not_retried_audited);
            if audited.as_deref() == Some(failed.package_sha256.as_str()) {
                return;
            }
            *audited = Some(failed.package_sha256.clone());
        }
        audit(
            &pool,
            events::NOT_RETRIED,
            Severity::Warning,
            &serde_json::json!({
                "version": failed.version, "package_sha256": failed.package_sha256,
                "why": failed.why, "detail": failed.detail, "at": failed.at,
            }),
        )
        .await;
    }

    /// What the rules say right now about the staged release (`None` — nothing staged).
    pub async fn evaluate(&self) -> Result<Option<(Staged, Decision)>, String> {
        let Some(staged) = self.staged() else {
            return Ok(None);
        };
        let probe = lock(&self.probe).clone();
        let Some(probe) = probe else {
            return Err(
                "the service is not serving; an update is installed by the running service".into(),
            );
        };
        let snapshot = probe.snapshot().await.map_err(|e| format!("{e:#}"))?;
        // A normal release that waited too long is taken as an urgent one (`as_installed`).
        let staged = match self.audit_pool() {
            Some(pool) => self.as_installed(staged, &pool).await,
            None => staged,
        };
        let decision = decide(staged.release.urgency, &snapshot);
        Ok(Some((staged, decision)))
    }

    /// `install`: now, if the staged release's second signature is enough
    /// ([`second_signature::may_install`] — asked first, before the rules) and the rules allow
    /// (module docs). `Ok` — the install was asked for. Nothing staged: the release the last
    /// check saw, if it waits for its second signature, is named as such.
    pub async fn install(&self) -> Result<String, Withheld> {
        let Some((staged, decision)) = self.evaluate().await.map_err(Withheld::NotNow)? else {
            let waiting = lock(&self.second_signature)
                .as_ref()
                .and_then(ObservedSecondSignature::waits);
            return Err(match waiting {
                Some((version, why)) => Withheld::SecondSignature { version, why },
                None => Withheld::NotNow("nothing is staged: run `check` first".into()),
            });
        };
        if let Err(why) = second_signature::may_install(&staged.second_signature) {
            return Err(Withheld::SecondSignature {
                version: staged.release.version,
                why,
            });
        }
        match decision {
            Decision::InstallNow => {
                let version = staged.release.version;
                {
                    // Under the lock `forget_staged` takes: a release forgotten since the rules
                    // were asked is not handed over.
                    let now = lock(&self.staged);
                    let still = now
                        .as_ref()
                        .is_some_and(|s| s.release.package_sha256 == staged.release.package_sha256);
                    if !still {
                        return Err(Withheld::NotNow(
                            "what is staged has just changed (another channel or release)".into(),
                        ));
                    }
                    self.install.send_replace(Some(staged));
                }
                let line = format!(
                    "installing {version}: the service stops taking requests, backs up, checks the new program, swaps and starts it"
                );
                self.record(&line);
                Ok(line)
            }
            decision => Err(Withheld::NotNow(
                decision
                    .reason()
                    .unwrap_or_else(|| "not allowed now".into()),
            )),
        }
    }

    /// `install` as the operator asks for it — the command line (`answer`) and the admin page's
    /// button, one implementation: [`Self::install`]; a refusal for the second signature leaves
    /// an audit row of its own (`UPDATE_INSTALL_REFUSED_SECOND_SIGNATURE`, with the entrance
    /// `via`).
    pub async fn install_by_operator(&self, via: &str) -> Result<String, Withheld> {
        let answer = self.install().await;
        if let Err(Withheld::SecondSignature { version, why }) = &answer {
            if let Some(pool) = self.audit_pool() {
                audit(
                    &pool,
                    events::INSTALL_REFUSED_SECOND_SIGNATURE,
                    Severity::Warning,
                    &serde_json::json!({ "version": version, "why": why, "via": via }),
                )
                .await;
            }
        }
        answer
    }

    /// Resolves once an install has been asked for (the service's stop condition).
    pub async fn install_requested(&self) {
        let mut rx = self.install.subscribe();
        while rx.borrow_and_update().is_none() {
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// The asked-for install, taken once.
    pub fn take_install_request(&self) -> Option<Staged> {
        self.install.send_replace(None)
    }

    /// Ask the loop to check now (without waiting for it).
    pub fn check_soon(&self) {
        self.check_now.notify_one();
    }

    /// May the LOOP ask for the install by itself ([`super::auto_install`])? `Err` — why not, in
    /// words: the ban on automatic install is on (the staged release waits for the operator),
    /// or the switch cannot be read (the safe side: not by itself — the operator still can).
    async fn switch_allows(&self) -> Result<(), String> {
        let Some(pool) = self.audit_pool() else {
            return Err(
                "the service is not serving; an update is installed by the running service".into(),
            );
        };
        match auto_install::mode(&pool).await {
            Ok(AutoInstall::Automatic) => Ok(()),
            Ok(AutoInstall::OnRequest) => Err(WAITS_FOR_OPERATOR.into()),
            Err(e) => Err(format!(
                "not installed by itself: the automatic-install switch could not be read ({e})"
            )),
        }
    }

    /// Wait (bounded by `quiet_wait_secs`) for the rules to allow the staged release, then
    /// ask for its install. A normal release over an open shift is not waited for: it is
    /// looked at again at the next check. The automatic-install switch is read at EVERY look,
    /// before the rules: with the ban on — also one switched on while this waits for a quiet
    /// moment — nothing is asked for; the release waits for the operator.
    async fn install_when_quiet(&self, shutdown: &mut watch::Receiver<bool>) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(self.cfg.quiet_wait_secs);
        loop {
            let staged_version = self.staged().map(|s| s.release.version);
            if let Err(withheld) = self.switch_allows().await {
                self.note_waiting(staged_version, Some(WAITS_FOR_OPERATOR_REQUEST));
                self.record(&withheld);
                return;
            }
            match self.evaluate().await {
                Ok(Some((_, Decision::InstallNow))) => {
                    // Asked for (the fronts refuse from now on), or refused for its second
                    // signature: either way it no longer waits for a moment.
                    self.note_waiting(None, None);
                    if let Err(e) = self.install().await {
                        self.record(&e.line());
                    }
                    return;
                }
                Ok(Some((staged, d @ Decision::WaitForShiftsToClose(_)))) => {
                    self.note_waiting(Some(staged.release.version), Some(WAITS_FOR_SHIFT));
                    self.record(&d.reason().unwrap_or_default());
                    return;
                }
                Ok(Some((staged, d @ Decision::WaitForQuiet(_)))) => {
                    self.note_waiting(Some(staged.release.version), Some(WAITS_FOR_DOCUMENT));
                    if tokio::time::Instant::now() >= deadline {
                        self.record(&format!(
                            "postponed to the next check: {}",
                            d.reason().unwrap_or_default()
                        ));
                        return;
                    }
                }
                Ok(None) => {
                    self.note_waiting(None, None);
                    return;
                }
                Err(e) => {
                    self.record(&e);
                    return;
                }
            }
            tokio::select! {
                biased;
                _ = stopped(shutdown) => {
                    self.stop_blocking_parts().await;
                    return;
                }
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    }

    /// The service stops: cancel a download in progress and wait until every blocking part of
    /// a check has ended (a read waits at most `fetch::READ_TIMEOUT`). Review R2-3: a blocking
    /// task left running holds the process at the runtime's drop — after a swap the Windows
    /// service's restart helper would give up waiting for it.
    pub async fn stop_blocking_parts(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        let _ = self.blocking.lock().await;
    }

    /// The background loop (a supervised task: it ends only with the service's stop).
    pub fn spawn_loop(
        self: Arc<Self>,
        mut shutdown: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        tokio::spawn(async move {
            let every = Duration::from_secs(self.cfg.clamped_check_interval_secs());
            // "The ledger became quiet" (a shift closed, `db::ledger_signal`): look at the
            // staged release at once — without asking the source, and without moving the next
            // check.
            let mut quiet = crate::db::ledger_signal::subscribe();
            // The first look shortly after the start, not in the middle of it.
            let mut next_check = tokio::time::Instant::now() + every.min(Duration::from_secs(30));
            loop {
                let look_only = tokio::select! {
                    biased;
                    _ = stopped(&mut shutdown) => {
                        self.stop_blocking_parts().await;
                        return Ok(());
                    }
                    () = tokio::time::sleep_until(next_check) => false,
                    () = self.check_now.notified() => false,
                    () = quiet.changed() => true,
                };
                if !look_only {
                    next_check = tokio::time::Instant::now() + every;
                    // The stop wins over a check in progress (a slow or stalled source must
                    // never hold the service's graceful stop — invariant #9): the download is
                    // cancelled and JOINED here, so nothing is left running for the runtime's
                    // drop.
                    let checked = tokio::select! {
                        biased;
                        _ = stopped(&mut shutdown) => {
                            self.stop_blocking_parts().await;
                            return Ok(());
                        }
                        checked = self.check() => checked,
                    };
                    match checked {
                        Ok(line) => tracing::info!(target: "prro::update", "{line}"),
                        Err(line) => {
                            // INFO: no internet, no address set, a release that waits for its
                            // second signature — ordinary, and said at every check; what a
                            // person should see has its audit row.
                            tracing::info!(target: "prro::update", "update check: {line}")
                        }
                    }
                }
                if self.staged().is_some() && self.install.borrow().is_none() {
                    self.install_when_quiet(&mut shutdown).await;
                } else if self.staged().is_none() {
                    self.note_waiting(None, None);
                }
            }
        })
    }
}

/// What the loop records when the ban on automatic install keeps it from asking for the install
/// of the staged release.
pub const WAITS_FOR_OPERATOR: &str = "automatic install is off: the staged release waits for \
     the operator — `prro admin update install` (or the admin page's button) installs it when \
     the rules allow";

/// The one-line answer of a check that does not take a failed package again: which release,
/// why, and how to try it once more.
fn not_retried(failed: &state::FailedPackage) -> String {
    format!(
        "release {}: not tried again by itself; to try it once more: `prro admin update check \
         --retry-failed` (admin page «Шлюз»: «Спробувати ще раз»); a release with another \
         package is taken as usual",
        failed.summary()
    )
}

/// Was `a` issued strictly before `b` (both RFC 3339)? An unreadable time counts as "before"
/// (refused): the manifest's own was checked when it was verified.
pub fn issued_before(a: &str, b: &str) -> bool {
    match (
        chrono::DateTime::parse_from_rfc3339(a),
        chrono::DateTime::parse_from_rfc3339(b),
    ) {
        (Ok(a), Ok(b)) => a < b,
        (Err(_), _) => true,
        (Ok(_), Err(_)) => false,
    }
}

/// Resolves when the service's stop watch flips (or its sender is gone).
async fn stopped(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// An operator's update command as the command line sends it to the control channel
/// (`POST /v1/update`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "command", rename_all = "kebab-case", deny_unknown_fields)]
pub enum UpdateRequest {
    Status,
    Check,
    /// `check --retry-failed` ([`UpdateController::check_retrying_failed`]).
    CheckRetryFailed,
    Install,
    /// `auto on` — the gateway installs a staged release by itself ([`super::auto_install`]).
    AutoOn,
    /// `auto off` — only on the operator's request.
    AutoOff,
    /// `channel <name>` — take the releases from another channel ([`super::channel`]).
    Channel {
        name: String,
    },
}

impl UpdateRequest {
    /// Parse a request body: exactly `{"command": "status" | "check" | "check-retry-failed"
    /// | "install" | "auto-on" | "auto-off"}`, or `{"command": "channel", "name": …}` — any other
    /// field is refused (serde ignores extra fields beside an internally tagged unit variant, so
    /// it is checked here).
    pub fn from_body(body: &[u8]) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_slice(body).ok()?;
        let fields = value.as_object()?.len();
        let request: Self = serde_json::from_value(value).ok()?;
        let own = match request {
            UpdateRequest::Channel { .. } => 2,
            _ => 1,
        };
        (fields == own).then_some(request)
    }

    pub fn command(&self) -> &'static str {
        match self {
            UpdateRequest::Status => "update status",
            UpdateRequest::Check => "update check",
            UpdateRequest::CheckRetryFailed => "update check --retry-failed",
            UpdateRequest::Install => "update install",
            UpdateRequest::AutoOn => "update auto on",
            UpdateRequest::AutoOff => "update auto off",
            UpdateRequest::Channel { .. } => "update channel",
        }
    }
}

/// `auto on|off` in the service: [`auto_install::set`] on the service's own database (the one
/// its loop reads), audited as the command line's.
async fn answer_switch(
    controller: &UpdateController,
    to: AutoInstall,
) -> Result<auto_install::Set, (i32, String)> {
    let Some(pool) = controller.audit_pool() else {
        return Err((
            69,
            "the service is not serving; nothing was changed".to_string(),
        ));
    };
    auto_install::set(&pool, to, auto_install::VIA_CLI)
        .await
        .map_err(|e| (70, format!("database: {e}; nothing was changed")))
}

/// Run an operator's update command in the service — what the command line prints and its
/// exit code (`0` done, `75` not now — the rules do not allow it yet, `69` unavailable;
/// `install`: [`EXIT_SECOND_SIGNATURE`] — the release's second signature is not enough).
pub async fn answer(
    controller: &UpdateController,
    request: UpdateRequest,
) -> crate::operator_actions::ActionReport {
    use crate::operator_actions::ActionReport;
    let done = |lines: Vec<String>| ActionReport {
        exit_code: 0,
        stdout: lines,
        stderr: Vec::new(),
    };
    let refused = |code: i32, line: String| ActionReport {
        exit_code: code,
        stdout: Vec::new(),
        stderr: vec![format!("prro admin {}: {line}", request.command())],
    };
    let report = match &request {
        UpdateRequest::Status => match controller.audit_pool() {
            Some(pool) => {
                let mut lines = controller.status_with_switch(&pool).await.lines();
                lines.push(match controller.channel(&pool).await {
                    Ok(now) => now.line(),
                    Err(e) => format!("channel=? (database: {e})"),
                });
                done(lines)
            }
            None => done(controller.status().lines()),
        },
        UpdateRequest::Channel { name } => {
            match controller.set_channel(name, auto_install::VIA_CLI).await {
                Ok(set) => done(vec![set.line()]),
                Err(e) => refused(e.exit_code(), e.line()),
            }
        }
        UpdateRequest::AutoOn => match answer_switch(controller, AutoInstall::Automatic).await {
            Ok(set) => done(vec![set.line()]),
            Err((code, line)) => refused(code, line),
        },
        UpdateRequest::AutoOff => match answer_switch(controller, AutoInstall::OnRequest).await {
            Ok(set) => done(vec![set.line()]),
            Err((code, line)) => refused(code, line),
        },
        UpdateRequest::Check => match controller.check().await {
            Ok(line) => done(vec![format!("UPDATE_CHECK OK {line}")]),
            Err(line) => refused(69, line),
        },
        UpdateRequest::CheckRetryFailed => match controller.check_retrying_failed().await {
            Ok(line) => done(vec![format!("UPDATE_CHECK OK {line}")]),
            Err(line) => refused(69, line),
        },
        UpdateRequest::Install => match controller.install_by_operator(auto_install::VIA_CLI).await
        {
            Ok(line) => done(vec![format!("UPDATE_INSTALL OK {line}")]),
            Err(withheld) => refused(withheld.exit_code(), withheld.line()),
        },
    };
    if let Some(pool) = controller.audit_pool() {
        audit(
            &pool,
            crate::operator_actions::OPERATOR_ACTION_EVENT,
            Severity::Info,
            &serde_json::json!({
                "command": request.command(), "via": "control_channel",
                "exit_code": report.exit_code,
            }),
        )
        .await;
    }
    report
}

/// `prro admin update …`: through the running service's control channel; with the service
/// stopped only `status` (from the state file and the switch in the database) and `auto on|off`
/// (on the database directly, [`auto_install::set_stopped`]) answer — an update is checked and
/// installed by the running service.
pub async fn run_command(
    config_path: &std::path::Path,
    request: UpdateRequest,
) -> crate::operator_actions::ActionReport {
    use crate::operator_actions::{answer_lost, channel_unreachable, ActionReport};
    use crate::runtime::singleton::{self, Holder};
    let command = request.command();
    let failed = |code: i32, line: String| ActionReport {
        exit_code: code,
        stdout: Vec::new(),
        stderr: vec![format!("prro admin {command}: {line}")],
    };
    let switch_report = |result: Result<auto_install::Set, String>| match result {
        Ok(set) => ActionReport {
            exit_code: 0,
            stdout: vec![set.line()],
            stderr: Vec::new(),
        },
        Err(e) => failed(70, format!("{e}; nothing was changed")),
    };
    let cfg = match std::fs::read_to_string(config_path)
        .map_err(|e| e.to_string())
        .and_then(|t| crate::config::AppConfig::from_toml(&t).map_err(|e| e.to_string()))
    {
        Ok(cfg) => cfg,
        Err(e) => return failed(66, format!("config {}: {e}", config_path.display())),
    };
    match singleton::who_holds(&cfg.database.db_path) {
        Ok(Holder::Service) => {
            match crate::runtime::control::call_update(&cfg.database.db_path, request).await {
                Ok(answer) => answer,
                Err(e) if e.maybe_done() => answer_lost(command, &e),
                Err(e) => channel_unreachable(command, &e),
            }
        }
        Ok(_) => match request {
            UpdateRequest::Status => match Layout::for_running_program(&cfg) {
                Ok(layout) => {
                    let switch = auto_install::mode_of_stopped(&cfg.database.db_path).await;
                    let mut lines = offline_status(&cfg, &layout, switch).lines();
                    lines.extend(
                        channel::of_stopped(&cfg)
                            .await
                            .as_ref()
                            .map(channel::InForce::line),
                    );
                    ActionReport {
                        exit_code: 0,
                        stdout: lines,
                        stderr: Vec::new(),
                    }
                }
                Err(e) => failed(70, format!("the program's own path: {e}")),
            },
            UpdateRequest::AutoOn => {
                switch_report(auto_install::set_stopped(&cfg, AutoInstall::Automatic).await)
            }
            UpdateRequest::AutoOff => {
                switch_report(auto_install::set_stopped(&cfg, AutoInstall::OnRequest).await)
            }
            _ => failed(
                69,
                "the service is not running: an update is checked and installed, and its channel \
                 changed, by the running service. Nothing was done."
                    .into(),
            ),
        },
        Err(e) => failed(70, format!("singleton lock: {e:#}")),
    }
}

/// `prro admin update resolve --retry | --confirm` (review R2-2) — the ONE implementation is
/// `apply::resolve`; it runs here, by the command, because in the phases it applies to no
/// service runs (a refused rollback does not start, an exhausted confirmation rolls back at
/// its next start), so there is no admin page to offer it either. Refused beside a running
/// service.
pub async fn run_resolve(
    config_path: &std::path::Path,
    how: super::apply::Resolution,
) -> crate::operator_actions::ActionReport {
    use crate::operator_actions::ActionReport;
    use crate::runtime::singleton::{self, Holder};
    let failed = |code: i32, line: String| ActionReport {
        exit_code: code,
        stdout: Vec::new(),
        stderr: vec![format!("prro admin update resolve: {line}")],
    };
    let cfg = match std::fs::read_to_string(config_path)
        .map_err(|e| e.to_string())
        .and_then(|t| crate::config::AppConfig::from_toml(&t).map_err(|e| e.to_string()))
    {
        Ok(cfg) => cfg,
        Err(e) => return failed(66, format!("config {}: {e}", config_path.display())),
    };
    if let Ok(Holder::Service) = singleton::who_holds(&cfg.database.db_path) {
        return failed(
            69,
            "a service is running: there is nothing to resolve while it serves. Nothing was \
             done."
                .into(),
        );
    }
    let layout = match Layout::for_running_program(&cfg) {
        Ok(l) => l,
        Err(e) => return failed(70, format!("the program's own path: {e}")),
    };
    let held = match singleton::acquire_without_update_gate(&cfg.database.db_path) {
        Ok(l) => l,
        Err(e) => {
            return failed(
                75,
                format!("the database is held by another process: {e:#}"),
            )
        }
    };
    match super::apply::resolve(&layout, &held, how).await {
        Ok(line) => ActionReport {
            exit_code: 0,
            stdout: vec![line],
            stderr: Vec::new(),
        },
        Err(e) => failed(65, e),
    }
}

/// `status` with the service stopped: the state file, the config, and the automatic-install
/// switch as the caller read it from the database (`None` — not read).
pub fn offline_status(
    cfg: &crate::config::AppConfig,
    layout: &Layout,
    auto_install: Option<AutoInstall>,
) -> Status {
    let st = state::load(&layout.state_file()).ok().flatten();
    Status {
        running_version: super::RUNNING_VERSION.to_string(),
        enabled: cfg.updates.enabled,
        trusted_keys: Trust::production().has_keys(),
        manifest_url: cfg
            .updates
            .manifest_url
            .as_deref()
            .map(crate::config::shown_address),
        staged_version: None,
        staged_urgency: None,
        state: st.as_ref().map(|s| s.phase.as_str().to_string()),
        failed_package: st
            .as_ref()
            .and_then(|s| s.failed_package.as_ref())
            .map(state::FailedPackage::summary),
        state_result: st.and_then(|s| s.last_result),
        last_check: None,
        last_result: Some("the service is not running".into()),
        second_signature: None,
        install_waits: None,
        auto_install,
        waiting: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::manifest::{Release, Urgency, Version};

    struct Fixed(Snapshot);

    #[async_trait::async_trait]
    impl QuietProbe for Fixed {
        async fn snapshot(&self) -> anyhow::Result<Snapshot> {
            Ok(self.0.clone())
        }
    }

    fn controller(enabled: bool) -> (tempfile::TempDir, Arc<UpdateController>) {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout {
            exe: dir.path().join("prro"),
            staging_dir: dir.path().join("staging"),
            db_path: dir.path().join("m.db"),
            secure_db_path: dir.path().join("s.db"),
        };
        let cfg = UpdatesCfg {
            enabled,
            ..UpdatesCfg::default()
        };
        let c = UpdateController::new(
            cfg,
            layout,
            Trust::production(),
            dir.path().join("prro.toml"),
        );
        (dir, c)
    }

    fn staged(urgency: Urgency) -> Staged {
        Staged {
            release: Release {
                version: Version {
                    major: 9,
                    minor: 0,
                    patch: 0,
                },
                urgency,
                package_url: "p".into(),
                package_size: 1,
                package_sha256: [0; 32],
                min_from_version: None,
                issued_at: "x".into(),
                notes: String::new(),
                target: "t".into(),
            },
            package: "/nonexistent".into(),
            second_signature: SecondSignature::Enough { keys: 2, needed: 2 },
        }
    }

    /// Review B2 (a): a start that awaits confirmation but finds another phase in the state
    /// file does not serve.
    #[tokio::test]
    async fn a_pending_confirmation_over_a_foreign_phase_refuses_to_serve() {
        let (_dir, c) = controller(true);
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        for phase in [
            state::Phase::RollingBack,
            state::Phase::RolledBack,
            state::Phase::NotInstalled,
            state::Phase::Confirmed,
        ] {
            state::store(
                &c.layout().state_file(),
                &state::UpdateState {
                    schema_version: state::STATE_SCHEMA_VERSION,
                    phase,
                    from_version: "0.1.0".into(),
                    to_version: "0.2.0".into(),
                    urgency: "urgent".into(),
                    package: None,
                    package_sha256: None,
                    issued_at: None,
                    backup_main: None,
                    backup_secure: None,
                    db_path: "m.db".into(),
                    secure_db_path: "s.db".into(),
                    attempts: 1,
                    db_restored: false,
                    last_result: None,
                    updated_at: String::new(),
                    failed_package: None,
                    rollback_retries: None,
                },
            )
            .unwrap();
            c.set_confirm_pending(true);
            let r = c.confirm_if_pending(&pool).await;
            assert!(r.is_err(), "{phase:?}: {r:?}");
            // Nothing pending: nothing to refuse.
            assert!(c.confirm_if_pending(&pool).await.is_ok());
        }
    }

    #[test]
    fn an_older_manifest_is_a_replay() {
        assert!(issued_before(
            "2026-12-10T00:00:00Z",
            "2026-12-11T00:00:00Z"
        ));
        assert!(!issued_before(
            "2026-12-11T00:00:00Z",
            "2026-12-11T00:00:00Z"
        ));
        assert!(!issued_before(
            "2026-12-12T00:00:00+02:00",
            "2026-12-11T00:00:00Z"
        ));
        assert!(issued_before("garbage", "2026-12-11T00:00:00Z"));
    }

    /// Review S2: a source that never answers must not hold the service's stop.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stalled_update_source_does_not_hold_the_stop() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for s in listener.incoming().flatten() {
                held.push(s); // accepted, never answered
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let (_, public) = crate::update::manifest::generate_key_pair().unwrap();
        let c = UpdateController::new(
            UpdatesCfg {
                enabled: true,
                manifest_url: Some(format!("http://{addr}/rel/manifest.json")),
                ..UpdatesCfg::default()
            },
            Layout {
                exe: dir.path().join("prro"),
                staging_dir: dir.path().join("staging"),
                db_path: dir.path().join("m.db"),
                secure_db_path: dir.path().join("s.db"),
            },
            Trust::for_test(vec![public], "0.0.1".parse().unwrap(), "t"),
            dir.path().join("prro.toml"),
        );
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!looping.is_finished(), "the check is under way");
        stop.send_replace(true);
        // A read in progress waits at most `fetch::READ_TIMEOUT`; the stop joins it.
        let ended =
            tokio::time::timeout(fetch::READ_TIMEOUT + Duration::from_secs(5), looping).await;
        assert!(ended.is_ok(), "the stop waited for the stalled check");
    }

    async fn attach(c: &UpdateController, s: Snapshot) {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        c.attach(Arc::new(Fixed(s)), pool);
    }

    /// [`attach`] with the controller's own migrated database (`layout.db_path`) — what the loop
    /// reads the automatic-install switch from. Returns the pool.
    async fn attach_migrated(c: &UpdateController, s: Snapshot) -> sqlx::SqlitePool {
        let pool = crate::db::open_pool(&c.layout().db_path).await.unwrap();
        c.attach(Arc::new(Fixed(s)), pool.clone());
        pool
    }

    fn open_shift() -> Snapshot {
        Snapshot {
            unclosed_shifts: vec![("4000000001".into(), "OPENED".into())],
            ..Snapshot::default()
        }
    }

    /// The operator's `install` goes through the same decision as the loop: every case of
    /// the table, the same answer.
    #[tokio::test]
    async fn the_operators_install_uses_the_same_decision() {
        for urgency in [Urgency::Normal, Urgency::Urgent] {
            for shift in [false, true] {
                for (writes, docs, reservations, reissues, actions) in [
                    (0, 0, 0, 0, 0),
                    (1, 0, 0, 0, 0),
                    (0, 1, 0, 0, 0),
                    (0, 0, 1, 0, 0),
                    (0, 0, 0, 1, 0),
                    (0, 0, 0, 0, 1),
                    (1, 1, 1, 1, 1),
                ] {
                    let snapshot = Snapshot {
                        write_paths_running: writes,
                        documents_in_flight: docs,
                        reservations_pending: reservations,
                        reissues_pending: reissues,
                        operator_actions_running: actions,
                        unclosed_shifts: if shift {
                            open_shift().unclosed_shifts
                        } else {
                            vec![]
                        },
                    };
                    let (_dir, c) = controller(true);
                    attach(&c, snapshot.clone()).await;
                    c.set_staged(Some(staged(urgency)));
                    let answer = c.install().await;
                    let allowed = decide(urgency, &snapshot) == Decision::InstallNow;
                    assert_eq!(
                        answer.is_ok(),
                        allowed,
                        "{urgency:?} {snapshot:?}: {answer:?}"
                    );
                    assert_eq!(c.take_install_request().is_some(), allowed);
                }
            }
        }
    }

    /// The service stopped (`detach`): its probe is let go, so nothing is installed by it any
    /// more — an install asked for now is refused, never "allowed" by a stopped service.
    #[tokio::test]
    async fn a_detached_controller_installs_nothing() {
        let (_dir, c) = controller(true);
        attach(&c, Snapshot::default()).await;
        c.set_staged(Some(staged(Urgency::Urgent)));
        c.detach();
        let r = c.install().await;
        assert!(
            r.as_ref().unwrap_err().line().contains("not serving"),
            "{r:?}"
        );
        assert!(c.take_install_request().is_none());
    }

    /// The second key: every [`publish`] countersigns with it (`.sig2`), and every [`rooted`]
    /// trust holds it in its rehearsal root beside the release key.
    fn second_key() -> &'static (Vec<u8>, [u8; 32]) {
        static KEY: std::sync::OnceLock<(Vec<u8>, [u8; 32])> = std::sync::OnceLock::new();
        KEY.get_or_init(|| crate::update::manifest::generate_key_pair().unwrap())
    }

    /// A test trust: `public` is the old rule's one key, and the rehearsal root is `public` and
    /// [`second_key`] — what a release [`publish`] serves needs to be installed.
    fn rooted(public: [u8; 32]) -> Trust {
        Trust::for_test(vec![public], "0.0.1".parse().unwrap(), "t")
            .with_root(TrustRoot::rehearsal(vec![public, second_key().1]))
    }

    /// A release `version` of the package `body`, signed with `pkcs8`, countersigned with
    /// [`second_key`] (`.sig2`), served under `/rel/`.
    async fn publish(server: &wiremock::MockServer, pkcs8: &[u8], version: &str, body: &[u8]) {
        let second = line_over(&second_key().0, version, body);
        publish_signed(server, pkcs8, version, body, lines(&second)).await;
    }

    /// [`publish`] with `.sig2` answering `second` (`None`: not there — the source answers
    /// 404).
    async fn publish_signed(
        server: &wiremock::MockServer,
        pkcs8: &[u8],
        version: &str,
        body: &[u8],
        second: Option<ResponseTemplate>,
    ) {
        use wiremock::matchers::{method, path};
        use wiremock::Mock;
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        std::fs::write(&pkg, body).unwrap();
        let name = format!("pkg-{version}");
        let manifest = crate::update::manifest::manifest_for_package(
            &pkg,
            &crate::update::manifest::ReleaseFacts {
                version: version.parse().unwrap(),
                urgency: Urgency::Urgent,
                package_url: name.clone(),
                target: "t".into(),
                min_from_version: None,
                notes: String::new(),
                issued_at: "2026-12-11T00:00:00Z".into(),
            },
        )
        .unwrap();
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let sig = crate::update::manifest::sign_manifest(pkcs8, &bytes).unwrap();
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/rel/manifest.json"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rel/manifest.json.sig"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sig))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/rel/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
            .mount(server)
            .await;
        if let Some(answer) = second {
            Mock::given(method("GET"))
                .and(path("/rel/manifest.json.sig2"))
                .respond_with(answer)
                .mount(server)
                .await;
        }
    }

    /// A newer release replaces the staged one: the check downloads and stages it. The staged
    /// release is kept only while the source offers that same release.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_newer_release_replaces_the_staged_one() {
        let server = wiremock::MockServer::start().await;
        let (pkcs8, public) = crate::update::manifest::generate_key_pair().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let c = UpdateController::new(
            UpdatesCfg {
                enabled: true,
                manifest_url: Some(format!("{}/rel/manifest.json", server.uri())),
                ..UpdatesCfg::default()
            },
            Layout {
                exe: dir.path().join("prro"),
                staging_dir: dir.path().join("staging"),
                db_path: dir.path().join("m.db"),
                secure_db_path: dir.path().join("s.db"),
            },
            rooted(public),
            dir.path().join("prro.toml"),
        );
        publish(&server, &pkcs8, "0.2.0", b"package two").await;
        let r = c.check().await;
        assert!(
            r.as_ref()
                .unwrap()
                .contains("downloaded, verified and staged"),
            "{r:?}"
        );
        assert_eq!(c.staged().unwrap().release.version.to_string(), "0.2.0");
        let r = c.check().await;
        assert_eq!(r, Ok("0.2.0 (urgent) is staged".to_string()));

        publish(&server, &pkcs8, "0.3.0", b"package three").await;
        let r = c.check().await;
        assert!(
            r.as_ref()
                .unwrap()
                .contains("downloaded, verified and staged"),
            "{r:?}"
        );
        let staged = c.staged().unwrap();
        assert_eq!(staged.release.version.to_string(), "0.3.0");
        assert_eq!(std::fs::read(&staged.package).unwrap(), b"package three");
    }

    /// Busy for the first `n` looks, then quiet.
    struct BusyFor(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl QuietProbe for BusyFor {
        async fn snapshot(&self) -> anyhow::Result<Snapshot> {
            let busy = self
                .0
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            Ok(Snapshot {
                documents_in_flight: u64::from(busy),
                ..Snapshot::default()
            })
        }
    }

    /// Work in flight makes the loop wait (within `quiet_wait_secs`), not give up: once it is
    /// quiet, the staged release is asked to be installed.
    #[tokio::test]
    async fn the_loop_waits_for_quiet_then_installs() {
        let (_dir, c) = controller(false);
        // A migrated database: the loop reads the automatic-install switch from it (no row —
        // automatic).
        let pool = crate::db::open_pool(&c.layout().db_path).await.unwrap();
        c.attach(
            Arc::new(BusyFor(std::sync::atomic::AtomicUsize::new(2))),
            pool,
        );
        c.set_staged(Some(staged(Urgency::Urgent)));
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        tokio::time::timeout(Duration::from_secs(10), c.install_requested())
            .await
            .expect("installed once quiet");
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    /// The stop waits for the blocking part of a check in progress: when the loop has ended,
    /// a stalled request to the source is over too — nothing of the check is left running.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_stop_waits_for_a_check_in_progress_to_end() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let closed = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&closed);
        std::thread::spawn(move || {
            if let Some(mut s) = listener.incoming().flatten().next() {
                // Never answered: read until the client lets go of the connection.
                let mut buf = [0u8; 1024];
                while matches!(s.read(&mut buf), Ok(n) if n > 0) {}
                seen.store(true, Ordering::SeqCst);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let (_, public) = crate::update::manifest::generate_key_pair().unwrap();
        let c = UpdateController::new(
            UpdatesCfg {
                enabled: true,
                manifest_url: Some(format!("http://{addr}/rel/manifest.json")),
                ..UpdatesCfg::default()
            },
            Layout {
                exe: dir.path().join("prro"),
                staging_dir: dir.path().join("staging"),
                db_path: dir.path().join("m.db"),
                secure_db_path: dir.path().join("s.db"),
            },
            Trust::for_test(vec![public], "0.0.1".parse().unwrap(), "t"),
            dir.path().join("prro.toml"),
        );
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        tokio::time::sleep(Duration::from_millis(500)).await;
        stop.send_replace(true);
        tokio::time::timeout(fetch::READ_TIMEOUT + Duration::from_secs(5), looping)
            .await
            .expect("the stop ends the loop")
            .unwrap()
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while !closed.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            closed.load(Ordering::SeqCst),
            "the loop ended while its request to the source was still open"
        );
    }

    /// What the supervisor starts the loop by: the config's switch, as written.
    #[test]
    fn enabled_is_the_configs_switch() {
        assert!(controller(true).1.enabled());
        assert!(!controller(false).1.enabled());
    }

    /// The loop asks for the install of a staged release by itself once the rules allow it —
    /// and only once: a later check, the install already asked for, does not ask again.
    #[tokio::test]
    async fn the_loop_asks_for_the_install_of_a_staged_release_once() {
        // Updates off: each check refuses at once, without the network.
        let (_dir, c) = controller(false);
        attach_migrated(&c, Snapshot::default()).await;
        c.set_staged(Some(staged(Urgency::Urgent)));
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        tokio::time::timeout(Duration::from_secs(10), c.install_requested())
            .await
            .expect("the loop asked for the install");
        let asked = c.status().last_result.unwrap_or_default();
        assert!(asked.starts_with("installing 9.0.0"), "{asked}");
        let first = c.status().last_check;
        c.check_soon();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while c.status().last_check == first {
            assert!(tokio::time::Instant::now() < deadline, "no second check");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let last = c.status().last_result.unwrap_or_default();
        assert!(last.contains("updates are disabled"), "asked again: {last}");
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn install_without_a_staged_release_or_a_serving_service_is_refused() {
        let (_dir, c) = controller(true);
        assert!(c
            .install()
            .await
            .unwrap_err()
            .line()
            .contains("nothing is staged"));
        c.set_staged(Some(staged(Urgency::Urgent)));
        assert!(c
            .install()
            .await
            .unwrap_err()
            .line()
            .contains("not serving"));
        assert!(c.take_install_request().is_none());
    }

    #[tokio::test]
    async fn install_requested_resolves_only_after_an_allowed_install() {
        let (_dir, c) = controller(true);
        attach(&c, open_shift()).await;
        c.set_staged(Some(staged(Urgency::Normal)));
        assert!(c.install().await.is_err());
        let waited = tokio::time::timeout(Duration::from_millis(100), c.install_requested()).await;
        assert!(waited.is_err(), "no install was asked for");
        c.set_staged(Some(staged(Urgency::Urgent)));
        assert!(c.install().await.is_ok());
        tokio::time::timeout(Duration::from_secs(1), c.install_requested())
            .await
            .expect("asked for");
    }

    #[tokio::test]
    async fn disabled_does_nothing_and_never_asks_the_network() {
        let (_dir, c) = controller(false);
        let r = c.check().await;
        assert!(r.unwrap_err().contains("disabled"));
        let st = c.status();
        assert!(!st.enabled);
        assert_eq!(st.staged_version, None);
        assert!(st.last_result.unwrap().contains("disabled"));
    }

    #[tokio::test]
    async fn enabled_without_an_address_or_a_key_does_nothing() {
        let (_dir, c) = controller(true);
        assert!(c.check().await.unwrap_err().contains("manifest_url"));
        let dir = tempfile::tempdir().unwrap();
        let layout = c.layout().clone();
        let with_url = UpdateController::new(
            UpdatesCfg {
                enabled: true,
                // Never contacted: the empty key list refuses first.
                manifest_url: Some("http://127.0.0.1:9/manifest.json".into()),
                ..UpdatesCfg::default()
            },
            layout,
            // A build without a release key (the production list holds one from 2026-12-16).
            Trust::for_test(vec![], "0.0.1".parse().unwrap(), "t"),
            dir.path().join("prro.toml"),
        );
        let r = with_url.check().await.unwrap_err();
        assert!(r.contains("no release key"), "{r}");
    }

    /// The log lines of this thread, kept for the test to read.
    #[derive(Clone, Default)]
    struct LogCapture(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogCapture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl LogCapture {
        fn text(&self) -> String {
            String::from_utf8_lossy(&lock(&self.0)).into_owned()
        }
    }

    /// Defence in depth: an update source whose address carries credentials (refused when the
    /// config is read; built here directly) never puts them into what a failed check records,
    /// what `status` prints or what the loop logs — the address itself is still named.
    #[tokio::test]
    async fn a_failed_check_records_prints_and_logs_no_credentials() {
        const SECRET: &str = "LOGPROBE7170";
        let capture = LogCapture::default();
        let _log = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(capture.clone())
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .finish(),
        );
        let dir = tempfile::tempdir().unwrap();
        let (_, public) = crate::update::manifest::generate_key_pair().unwrap();
        // Nothing listens on the discard port: the request fails at once, on this computer.
        let c = UpdateController::new(
            UpdatesCfg {
                enabled: true,
                manifest_url: Some(format!("http://upd:{SECRET}@127.0.0.1:9/rel/manifest.json")),
                ..UpdatesCfg::default()
            },
            Layout {
                exe: dir.path().join("prro"),
                staging_dir: dir.path().join("staging"),
                db_path: dir.path().join("m.db"),
                secure_db_path: dir.path().join("s.db"),
            },
            Trust::for_test(vec![public], "0.0.1".parse().unwrap(), "t"),
            dir.path().join("prro.toml"),
        );
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !capture.text().contains("update check:") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no check logged: {}",
                capture.text()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
        let status = c.status();
        let last = status.last_result.clone().expect("recorded");
        assert!(
            last.contains("http://127.0.0.1:9/rel/manifest.json"),
            "{last}"
        );
        for (what, text) in [
            ("last_result", last),
            ("status", status.lines().join("\n")),
            ("log", capture.text()),
        ] {
            assert!(!text.contains(SECRET), "{what}: {text}");
        }
    }

    /// A check that got no answer from the update source — no internet, at every check — is said in
    /// the log and is no warning, which the problem journal would count as our defect.
    #[tokio::test]
    async fn a_check_without_an_answer_is_no_problem_of_the_journal() {
        use tracing_subscriber::layer::SubscriberExt;
        let capture = LogCapture::default();
        let _log = tracing::subscriber::set_default(
            tracing_subscriber::registry()
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_writer(capture.clone())
                        .with_ansi(false),
                )
                .with(crate::telemetry::logs::ErrorCountLayer),
        );
        let dir = tempfile::tempdir().unwrap();
        let (_, public) = crate::update::manifest::generate_key_pair().unwrap();
        // Nothing listens on the discard port: the request fails at once, on this computer.
        let c = UpdateController::new(
            UpdatesCfg {
                enabled: true,
                manifest_url: Some("http://127.0.0.1:9/rel/manifest.json".into()),
                ..UpdatesCfg::default()
            },
            Layout {
                exe: dir.path().join("prro"),
                staging_dir: dir.path().join("staging"),
                db_path: dir.path().join("m.db"),
                secure_db_path: dir.path().join("s.db"),
            },
            Trust::for_test(vec![public], "0.0.1".parse().unwrap(), "t"),
            dir.path().join("prro.toml"),
        );
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !capture.text().contains("update check:") {
            assert!(tokio::time::Instant::now() < deadline, "no check logged");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
        let counted: Vec<String> = crate::telemetry::logs::snapshot()
            .into_iter()
            .filter(|s| s.target == "prro::update")
            .map(|s| s.location)
            .collect();
        assert_eq!(counted, Vec::<String>::new());
    }

    /// `status` with the service stopped names the update source without credentials too.
    #[test]
    fn the_stopped_services_status_names_the_source_without_credentials() {
        const SECRET: &str = "OFFPROBE8180";
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::AppConfig::from_toml(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"var/m.db\"\n\
             secure_db_path = \"var/s.db\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n",
        )
        .unwrap();
        // Refused when the config is read; set here directly.
        cfg.updates.manifest_url = Some(format!("https://upd:{SECRET}@u.example/m.json"));
        let layout = Layout {
            exe: dir.path().join("prro"),
            staging_dir: dir.path().join("staging"),
            db_path: dir.path().join("m.db"),
            secure_db_path: dir.path().join("s.db"),
        };
        let lines = offline_status(&cfg, &layout, None).lines();
        assert!(
            lines
                .iter()
                .any(|l| l == "manifest_url=https://u.example/m.json"),
            "{lines:?}"
        );
        assert!(!lines.join("\n").contains(SECRET), "{lines:?}");
    }

    #[test]
    fn an_old_config_without_the_updates_section_loads_with_updates_off() {
        let cfg = crate::config::AppConfig::from_toml(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"var/m.db\"\n\
             secure_db_path = \"var/s.db\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n",
        )
        .unwrap();
        assert_eq!(cfg.updates, UpdatesCfg::default());
        assert!(!cfg.updates.enabled);
        assert_eq!(cfg.updates.manifest_url, None);
        assert_eq!(
            cfg.updates.staging_dir_for(&cfg.database.db_path),
            PathBuf::from("var/updates")
        );
        let with = crate::config::AppConfig::from_toml(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"var/m.db\"\n\
             secure_db_path = \"var/s.db\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n\
             \n[updates]\nenabled = true\nmanifest_url = \"https://u.example/m.json\"\n\
             check_interval_secs = 5\nrestart = \"exit\"\n",
        )
        .unwrap();
        assert!(with.updates.enabled);
        assert_eq!(with.updates.clamped_check_interval_secs(), 60);
        assert_eq!(with.updates.restart, crate::config::RestartMode::Exit);
    }

    // ─── a package that failed is not taken again by itself ───

    /// A controller over the source `server`, its files in a folder of its own, attached to a
    /// quiet service whose audit rows go to a migrated database; its trust is [`rooted`] (a
    /// release [`publish`] serves has its two signatures).
    async fn sourced(
        server: &wiremock::MockServer,
        public: [u8; 32],
    ) -> (tempfile::TempDir, Arc<UpdateController>, sqlx::SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let c = UpdateController::new(
            UpdatesCfg {
                enabled: true,
                manifest_url: Some(format!("{}/rel/manifest.json", server.uri())),
                ..UpdatesCfg::default()
            },
            Layout {
                exe: dir.path().join("prro"),
                staging_dir: dir.path().join("staging"),
                db_path: dir.path().join("m.db"),
                secure_db_path: dir.path().join("s.db"),
            },
            rooted(public),
            dir.path().join("prro.toml"),
        );
        let pool = crate::db::open_pool(&dir.path().join("m.db"))
            .await
            .unwrap();
        c.attach(Arc::new(Fixed(Snapshot::default())), pool.clone());
        (dir, c, pool)
    }

    /// The state file an install leaves after the package `body` of 0.2.0 failed for `why`
    /// (`state::failure`). The package's SHA-256 (hex).
    fn remember_failed(c: &UpdateController, body: &[u8], why: &str) -> String {
        let hashed = c.layout().staging_dir.with_file_name("hashed");
        std::fs::write(&hashed, body).unwrap();
        let hash = crate::update::manifest::to_hex(
            &crate::update::manifest::sha256_file(&hashed).unwrap(),
        );
        let phase = if why == state::failure::ROLLED_BACK {
            state::Phase::RolledBack
        } else {
            state::Phase::NotInstalled
        };
        state::store(
            &c.layout().state_file(),
            &state::UpdateState {
                schema_version: state::STATE_SCHEMA_VERSION,
                phase,
                from_version: "0.0.1".into(),
                to_version: "0.2.0".into(),
                urgency: "urgent".into(),
                package: None,
                package_sha256: Some(hash.clone()),
                issued_at: Some("2026-12-11T00:00:00Z".into()),
                backup_main: None,
                backup_secure: None,
                db_path: "m.db".into(),
                secure_db_path: "s.db".into(),
                attempts: 0,
                db_restored: false,
                last_result: Some("exit 3".into()),
                updated_at: String::new(),
                failed_package: Some(state::FailedPackage {
                    package_sha256: hash.clone(),
                    version: "0.2.0".into(),
                    why: why.into(),
                    detail: "exit 3".into(),
                    at: "2026-12-19T10:00:00+00:00".into(),
                }),
                rollback_retries: None,
            },
        )
        .unwrap();
        hash
    }

    /// How often the source was asked for the package of `version` (since its last `publish`).
    async fn package_requests(server: &wiremock::MockServer, version: &str) -> usize {
        let wanted = format!("/rel/pkg-{version}");
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path() == wanted)
            .count()
    }

    async fn not_retried_rows(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
            .bind(events::NOT_RETRIED)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// A release whose package failed its pre-flight — or was rolled back — is not taken
    /// again by the ordinary check: nothing is downloaded or staged; the one-line answer names
    /// the release, its package, what happened, and how to try it once more; ONE audit row is
    /// written for it, not one per check; `status` names it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_check_does_not_take_a_failed_package_again() {
        for why in [
            state::failure::PREFLIGHT_FAILED,
            state::failure::ROLLED_BACK,
        ] {
            let server = wiremock::MockServer::start().await;
            let (pkcs8, public) = crate::update::manifest::generate_key_pair().unwrap();
            let (_dir, c, pool) = sourced(&server, public).await;
            publish(&server, &pkcs8, "0.2.0", b"package two").await;
            let hash = remember_failed(&c, b"package two", why);
            let words = state::FailedPackage {
                why: why.into(),
                ..state::FailedPackage::default()
            }
            .why_in_words();
            for _ in 0..3 {
                let r = c.check().await.unwrap_err();
                for said in [
                    "release 0.2.0",
                    &hash[..12],
                    words.as_str(),
                    "not tried again",
                    "prro admin update check --retry-failed",
                    "another package",
                ] {
                    assert!(r.contains(said), "{why}: {said:?} not in: {r}");
                }
            }
            assert_eq!(package_requests(&server, "0.2.0").await, 0, "{why}");
            assert!(c.staged().is_none(), "{why}");
            assert_eq!(not_retried_rows(&pool).await, 1, "{why}");
            let status = c.status();
            assert!(
                status
                    .failed_package
                    .as_deref()
                    .is_some_and(|f| f.starts_with("0.2.0 ") && f.contains(&hash[..12])),
                "{status:?}"
            );
            assert!(
                status
                    .lines()
                    .iter()
                    .any(|l| l.starts_with("failed_package=0.2.0 ")),
                "{:?}",
                status.lines()
            );
        }
    }

    /// A release with ANOTHER package (here: the same version, rebuilt) is taken as usual.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_release_with_another_package_is_taken() {
        let server = wiremock::MockServer::start().await;
        let (pkcs8, public) = crate::update::manifest::generate_key_pair().unwrap();
        let (_dir, c, pool) = sourced(&server, public).await;
        publish(&server, &pkcs8, "0.2.0", b"package two, rebuilt").await;
        remember_failed(&c, b"package two", state::failure::PREFLIGHT_FAILED);
        let r = c.check().await;
        assert!(
            r.as_ref()
                .unwrap()
                .contains("downloaded, verified and staged"),
            "{r:?}"
        );
        assert_eq!(package_requests(&server, "0.2.0").await, 1);
        let staged = c.staged().unwrap();
        assert_eq!(
            std::fs::read(&staged.package).unwrap(),
            b"package two, rebuilt"
        );
        assert_eq!(not_retried_rows(&pool).await, 0);
    }

    /// The operator's explicit retry takes the failed package once more — downloaded and
    /// staged — and only that once: the next check finds it staged (nothing downloaded), and
    /// after the attempt failed again the ordinary check refuses it as before.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_operators_retry_takes_a_failed_package_exactly_once_more() {
        let server = wiremock::MockServer::start().await;
        let (pkcs8, public) = crate::update::manifest::generate_key_pair().unwrap();
        let (_dir, c, _pool) = sourced(&server, public).await;
        publish(&server, &pkcs8, "0.2.0", b"package two").await;
        remember_failed(&c, b"package two", state::failure::ROLLED_BACK);
        let r = c.check_retrying_failed().await;
        let line = r.as_ref().unwrap();
        assert!(line.contains("downloaded, verified and staged"), "{r:?}");
        assert!(line.contains("once more"), "{r:?}");
        assert_eq!(package_requests(&server, "0.2.0").await, 1);
        assert_eq!(c.staged().unwrap().release.version.to_string(), "0.2.0");
        assert_eq!(c.check().await, Ok("0.2.0 (urgent) is staged".to_string()));
        assert_eq!(package_requests(&server, "0.2.0").await, 1);
        // The attempt failed again: the install remembered the package again, and the service
        // serves on with a new controller (nothing staged).
        c.set_staged(None);
        remember_failed(&c, b"package two", state::failure::PREFLIGHT_FAILED);
        let r = c.check().await.unwrap_err();
        assert!(r.contains("not tried again"), "{r}");
        assert_eq!(package_requests(&server, "0.2.0").await, 1);
    }

    /// The loop goes through the same check: a failed package is not downloaded and no install
    /// is asked for (the service is not stopped for it); a release with another package is
    /// downloaded and its install asked for.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_loop_does_not_take_a_failed_package_again() {
        let server = wiremock::MockServer::start().await;
        let (pkcs8, public) = crate::update::manifest::generate_key_pair().unwrap();
        let (_dir, c, _pool) = sourced(&server, public).await;
        publish(&server, &pkcs8, "0.2.0", b"package two").await;
        remember_failed(&c, b"package two", state::failure::PREFLIGHT_FAILED);
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while c.status().last_check.is_none() {
            assert!(tokio::time::Instant::now() < deadline, "no check");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let asked = tokio::time::timeout(Duration::from_millis(700), c.install_requested()).await;
        assert!(
            asked.is_err(),
            "an install of the failed package was asked for"
        );
        let last = c.status().last_result.unwrap_or_default();
        assert!(last.contains("not tried again"), "{last}");
        assert_eq!(package_requests(&server, "0.2.0").await, 0);

        publish(&server, &pkcs8, "0.2.0", b"package two, rebuilt").await;
        c.check_soon();
        tokio::time::timeout(Duration::from_secs(10), c.install_requested())
            .await
            .expect("another package is downloaded and its install asked for");
        let asked = c.take_install_request().unwrap();
        assert_eq!(
            std::fs::read(&asked.package).unwrap(),
            b"package two, rebuilt"
        );
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    /// The command line: `check` does not retry (exit 69, the one line); `check
    /// --retry-failed` does (exit 0). Its request body is `{"command":"check-retry-failed"}`.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_command_lines_check_does_not_retry_and_its_retry_does() {
        let server = wiremock::MockServer::start().await;
        let (pkcs8, public) = crate::update::manifest::generate_key_pair().unwrap();
        let (_dir, c, _pool) = sourced(&server, public).await;
        publish(&server, &pkcs8, "0.2.0", b"package two").await;
        remember_failed(&c, b"package two", state::failure::PREFLIGHT_FAILED);
        let plain = answer(&c, UpdateRequest::Check).await;
        assert_eq!(plain.exit_code, 69, "{plain:?}");
        assert!(
            plain
                .stderr
                .join("\n")
                .contains("prro admin update check: release 0.2.0"),
            "{plain:?}"
        );
        assert_eq!(package_requests(&server, "0.2.0").await, 0);
        let retry = answer(&c, UpdateRequest::CheckRetryFailed).await;
        assert_eq!(retry.exit_code, 0, "{retry:?}");
        assert!(
            retry
                .stdout
                .join("\n")
                .contains("UPDATE_CHECK OK 0.2.0 (urgent) is downloaded"),
            "{retry:?}"
        );
        assert_eq!(package_requests(&server, "0.2.0").await, 1);
        let body = serde_json::to_string(&UpdateRequest::CheckRetryFailed).unwrap();
        assert_eq!(body, r#"{"command":"check-retry-failed"}"#);
        assert_eq!(
            UpdateRequest::from_body(body.as_bytes()),
            Some(UpdateRequest::CheckRetryFailed)
        );
        assert_eq!(
            UpdateRequest::CheckRetryFailed.command(),
            "update check --retry-failed"
        );
    }

    /// `status` with the service stopped names the failed package too.
    #[test]
    fn the_stopped_services_status_names_a_failed_package() {
        let (dir, c) = controller(true);
        let hash = remember_failed(&c, b"package two", state::failure::ROLLED_BACK);
        let cfg = crate::config::AppConfig::from_toml(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"var/m.db\"\n\
             secure_db_path = \"var/s.db\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n",
        )
        .unwrap();
        let shown = offline_status(&cfg, c.layout(), None)
            .failed_package
            .unwrap_or_default();
        assert!(shown.starts_with("0.2.0 "), "{shown}");
        assert!(shown.contains(&hash[..12]), "{shown}");
        assert!(shown.contains("rolled back"), "{shown}");
        drop(dir);
    }

    // ─── the second signature (design §12.2) — REQUIRED: a release is downloaded, staged and
    // installed only when two distinct keys of the trust root sign it; anything else waits —
    // nothing downloaded, nothing staged, nothing remembered as failed — and is asked again at
    // the next check. (The `_where_required_will_refuse` names were given when this was only
    // observed; "required" is this build.) ───

    use crate::update::manifest::TrustRoot;
    use wiremock::ResponseTemplate;

    /// Three throwaway keys: A signs `.sig` (it is also the one key of the old rule), B and C
    /// may sign `.sig2`; the rehearsal root is {A, B, C}, two needed.
    struct Keys {
        a: (Vec<u8>, [u8; 32]),
        b: (Vec<u8>, [u8; 32]),
        c: (Vec<u8>, [u8; 32]),
    }

    impl Keys {
        fn new() -> Self {
            let k = || crate::update::manifest::generate_key_pair().unwrap();
            Self {
                a: k(),
                b: k(),
                c: k(),
            }
        }

        fn root(&self) -> TrustRoot {
            TrustRoot::rehearsal(vec![self.a.1, self.b.1, self.c.1])
        }
    }

    /// The bytes `publish` serves as the manifest of release `version` of the package `body`.
    fn published_manifest(version: &str, body: &[u8]) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        std::fs::write(&pkg, body).unwrap();
        let manifest = crate::update::manifest::manifest_for_package(
            &pkg,
            &crate::update::manifest::ReleaseFacts {
                version: version.parse().unwrap(),
                urgency: Urgency::Urgent,
                package_url: format!("pkg-{version}"),
                target: "t".into(),
                min_from_version: None,
                notes: String::new(),
                issued_at: "2026-12-11T00:00:00Z".into(),
            },
        )
        .unwrap();
        serde_json::to_vec(&manifest).unwrap()
    }

    /// `key`'s signature line over the manifest `publish` serves for `version` / `body`.
    fn line_over(key: &[u8], version: &str, body: &[u8]) -> String {
        crate::update::manifest::sign_manifest(key, &published_manifest(version, body)).unwrap()
    }

    /// Release `version` of `body` as `publish` serves it (`.sig` by A), and `.sig2`
    /// answering `second` (`None`: not there — the source answers 404).
    async fn publish_with_second(
        server: &wiremock::MockServer,
        keys: &Keys,
        version: &str,
        body: &[u8],
        second: Option<ResponseTemplate>,
    ) {
        publish_signed(server, &keys.a.0, version, body, second).await;
    }

    fn lines(text: &str) -> Option<ResponseTemplate> {
        Some(ResponseTemplate::new(200).set_body_string(text))
    }

    /// [`sourced`] whose trust carries the rehearsal root of `keys` (A is the old rule's key).
    async fn sourced_rooted(
        server: &wiremock::MockServer,
        keys: &Keys,
    ) -> (tempfile::TempDir, Arc<UpdateController>, sqlx::SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let c = UpdateController::new(
            UpdatesCfg {
                enabled: true,
                manifest_url: Some(format!("{}/rel/manifest.json", server.uri())),
                ..UpdatesCfg::default()
            },
            Layout {
                exe: dir.path().join("prro"),
                staging_dir: dir.path().join("staging"),
                db_path: dir.path().join("m.db"),
                secure_db_path: dir.path().join("s.db"),
            },
            Trust::for_test(vec![keys.a.1], "0.0.1".parse().unwrap(), "t").with_root(keys.root()),
            dir.path().join("prro.toml"),
        );
        let pool = crate::db::open_pool(&dir.path().join("m.db"))
            .await
            .unwrap();
        c.attach(Arc::new(Fixed(Snapshot::default())), pool.clone());
        (dir, c, pool)
    }

    async fn second_file_requests(server: &wiremock::MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path() == "/rel/manifest.json.sig2")
            .count()
    }

    /// The `UPDATE_SECOND_SIGNATURE` rows: (severity, payload), oldest first.
    async fn second_signature_rows(pool: &sqlx::SqlitePool) -> Vec<(String, serde_json::Value)> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT severity, event_payload_json FROM audit_log \
             WHERE entity_type = 'update' AND event_type = ? ORDER BY audit_id",
        )
        .bind(events::SECOND_SIGNATURE)
        .fetch_all(pool)
        .await
        .unwrap();
        rows.into_iter()
            .map(|(severity, p)| (severity, serde_json::from_str(&p).unwrap()))
            .collect()
    }

    const STAGED: &str = "0.2.0 (urgent) is downloaded, verified and staged";

    /// Check, and see the release staged exactly as without a second file: the same answer,
    /// the package in place.
    async fn staged_as_before(c: &UpdateController, body: &[u8]) {
        assert_eq!(c.check().await, Ok(STAGED.to_string()));
        let staged = c.staged().expect("staged");
        assert_eq!(staged.release.version.to_string(), "0.2.0");
        assert_eq!(std::fs::read(&staged.package).unwrap(), body);
        assert_eq!(c.status().last_result.as_deref(), Some(STAGED));
    }

    /// The check's answer for release 0.2.0 waiting for its second signature, `why` being what
    /// it waits for.
    fn waiting(why: &str) -> String {
        format!(
            "release 0.2.0 waits for the second signature ({why}): it is downloaded and installed \
             only when 2 distinct keys of the trust root sign its manifest; nothing was changed"
        )
    }

    /// Nothing of release 0.2.0 was taken: the source was never asked for its package,
    /// nothing is staged and no package is in the staging folder, no install was asked for
    /// (the service is not stopped), and nothing is remembered as failed.
    async fn nothing_taken(c: &UpdateController, server: &wiremock::MockServer) {
        assert_eq!(package_requests(server, "0.2.0").await, 0, "the package");
        assert!(c.staged().is_none(), "staged");
        let staging: Vec<_> = std::fs::read_dir(&c.layout().staging_dir)
            .map(|d| d.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        assert!(staging.is_empty(), "in the staging folder: {staging:?}");
        assert!(
            c.take_install_request().is_none(),
            "an install was asked for"
        );
        let failed = state::load(&c.layout().state_file())
            .unwrap()
            .and_then(|s| s.failed_package);
        assert_eq!(failed, None, "remembered as failed");
    }

    /// Check, and see release 0.2.0 WAIT for its second signature: the check refuses with
    /// what it waits for (returned), the status says it, and nothing was taken.
    async fn waits(c: &UpdateController, server: &wiremock::MockServer) -> String {
        let r = c.check().await.expect_err("waits");
        let why = r
            .strip_prefix("release 0.2.0 waits for the second signature (")
            .and_then(|rest| rest.rsplit_once("): it is downloaded"))
            .map(|(why, _)| why.to_string())
            .unwrap_or_else(|| panic!("not the waiting answer: {r}"));
        assert_eq!(r, waiting(&why));
        assert_eq!(c.status().last_result, Some(r));
        assert_eq!(
            c.status().install_waits,
            Some(format!("0.2.0 waits for the second signature ({why})"))
        );
        nothing_taken(c, server).await;
        why
    }

    /// A in `.sig`, B in `.sig2`: staged as before, reported "enough" (and audited once, as
    /// information). Required: accepted as well.
    #[tokio::test(flavor = "multi_thread")]
    async fn another_root_keys_line_is_reported_enough_where_required_will_accept() {
        let server = wiremock::MockServer::start().await;
        let keys = Keys::new();
        let (_dir, c, pool) = sourced_rooted(&server, &keys).await;
        let b_line = line_over(&keys.b.0, "0.2.0", b"package two");
        publish_with_second(&server, &keys, "0.2.0", b"package two", lines(&b_line)).await;
        staged_as_before(&c, b"package two").await;
        let shown = "0.2.0: enough: 2 distinct keys of the trust root verify (2 needed)";
        assert_eq!(c.status().second_signature.as_deref(), Some(shown));
        assert!(
            c.status()
                .lines()
                .contains(&format!("second_signature={shown}")),
            "{:?}",
            c.status().lines()
        );
        let rows = second_signature_rows(&pool).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        let (severity, payload) = &rows[0];
        assert_eq!(severity, "INFO");
        assert_eq!(payload["result"], "enough");
        assert_eq!(payload["keys"], 2);
        assert_eq!(payload["needed"], 2);
        assert_eq!(payload["version"], "0.2.0");
        assert_eq!(payload["required"], true);
        // Enough: nothing waits.
        assert_eq!(c.status().install_waits, None);
        assert!(
            !c.status().lines().iter().any(|l| l.starts_with("install=")),
            "{:?}",
            c.status().lines()
        );
        let manifest = published_manifest("0.2.0", b"package two");
        assert_eq!(
            payload["manifest_sha256"],
            crate::update::manifest::to_hex(&<sha2::Sha256 as sha2::Digest>::digest(&manifest))
        );
        // B and C, with A's line elsewhere: still enough.
        let c_line = line_over(&keys.c.0, "0.3.0", b"package three");
        let b_line = line_over(&keys.b.0, "0.3.0", b"package three");
        publish_with_second(
            &server,
            &keys,
            "0.3.0",
            b"package three",
            lines(&(b_line + &c_line)),
        )
        .await;
        assert!(c.check().await.unwrap().contains("staged"));
        assert_eq!(
            c.status().second_signature.as_deref(),
            Some("0.3.0: enough: 3 distinct keys of the trust root verify (2 needed)")
        );
    }

    /// No `.sig2` at the source: reported "missing", audited as a warning — and refused: the
    /// release waits (nothing downloaded, staged or remembered as failed).
    #[tokio::test(flavor = "multi_thread")]
    async fn no_second_file_is_reported_missing_where_required_will_refuse() {
        let server = wiremock::MockServer::start().await;
        let keys = Keys::new();
        let (_dir, c, pool) = sourced_rooted(&server, &keys).await;
        publish_with_second(&server, &keys, "0.2.0", b"package two", None).await;
        assert_eq!(waits(&c, &server).await, "missing");
        assert_eq!(
            c.status().second_signature.as_deref(),
            Some("0.2.0: missing: the update source has no second signature file (.sig2)")
        );
        assert!(
            c.status()
                .lines()
                .contains(&"install=0.2.0 waits for the second signature (missing)".to_string()),
            "{:?}",
            c.status().lines()
        );
        assert_eq!(second_file_requests(&server).await, 1);
        let rows = second_signature_rows(&pool).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].0, "WARNING");
        assert_eq!(rows[0].1["result"], "missing");
        assert_eq!(rows[0].1["keys"], serde_json::Value::Null);
        assert_eq!(rows[0].1["required"], true);
    }

    /// A malformed `.sig2` (a known algorithm's line that is not 128 hex digits; a file over
    /// 64 KiB): reported refused with the reason — and the release waits.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_malformed_second_file_is_reported_refused_where_required_will_refuse() {
        for (second, says, why) in [
            (
                "ed25519 00\n".to_string(),
                "0.2.0: second signature file refused: line 1 of the signature file: an \
                 `ed25519` signature is 128 hex digits",
                "refused: line 1 of the signature file: an `ed25519` signature is 128 hex digits",
            ),
            (
                format!("x {}\n", "00".repeat(40_000)),
                "0.2.0: second signature file refused: larger than 65536 bytes",
                "refused: larger than 65536 bytes",
            ),
        ] {
            let server = wiremock::MockServer::start().await;
            let keys = Keys::new();
            let (_dir, c, pool) = sourced_rooted(&server, &keys).await;
            publish_with_second(&server, &keys, "0.2.0", b"package two", lines(&second)).await;
            assert_eq!(waits(&c, &server).await, why);
            assert_eq!(c.status().second_signature.as_deref(), Some(says));
            let rows = second_signature_rows(&pool).await;
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0].1["result"], "refused");
        }
    }

    /// A again in `.sig2` (the same key twice), or a key outside the root: reported "not
    /// enough: 1" — and the release waits (`not enough: 1 of 2`).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_same_key_twice_is_reported_not_enough_1_where_required_will_refuse() {
        let stranger = crate::update::manifest::generate_key_pair().unwrap();
        for by in ["A again", "a stranger"] {
            let server = wiremock::MockServer::start().await;
            let keys = Keys::new();
            let (_dir, c, pool) = sourced_rooted(&server, &keys).await;
            let signer = if by == "A again" {
                &keys.a.0
            } else {
                &stranger.0
            };
            let second = line_over(signer, "0.2.0", b"package two");
            publish_with_second(&server, &keys, "0.2.0", b"package two", lines(&second)).await;
            assert_eq!(waits(&c, &server).await, "not enough: 1 of 2", "{by}");
            assert_eq!(
                c.status().second_signature.as_deref(),
                Some("0.2.0: not enough: 1 distinct key of the trust root verifies (2 needed)"),
                "{by}"
            );
            assert!(
                c.status().lines().contains(
                    &"install=0.2.0 waits for the second signature (not enough: 1 of 2)"
                        .to_string()
                ),
                "{by}: {:?}",
                c.status().lines()
            );
            let rows = second_signature_rows(&pool).await;
            assert_eq!(rows.len(), 1, "{by}: {rows:?}");
            assert_eq!(rows[0].0, "WARNING", "{by}");
            assert_eq!(rows[0].1["result"], "not_enough", "{by}");
            assert_eq!(rows[0].1["keys"], 1, "{by}");
        }
    }

    /// A source with no `.sig2`, one that FAILS (500) on it or HANGS: the release waits —
    /// nothing downloaded, nothing staged, no install asked for whether the service is quiet or
    /// not, nothing remembered as failed; the operator's `install` says it waits for the second
    /// signature.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failing_or_hanging_second_file_changes_nothing_where_required_will_refuse() {
        for (name, second) in [
            ("none", None),
            ("failing", Some(ResponseTemplate::new(500))),
            (
                // Silent past the per-read timeout (`fetch::READ_TIMEOUT`, 5 s).
                "hanging",
                Some(
                    ResponseTemplate::new(200)
                        .set_body_string("ed25519 00\n")
                        .set_delay(fetch::READ_TIMEOUT + Duration::from_secs(3)),
                ),
            ),
        ] {
            for quiet in [true, false] {
                let server = wiremock::MockServer::start().await;
                let keys = Keys::new();
                let (_dir, c, pool) = sourced_rooted(&server, &keys).await;
                let snapshot = if quiet {
                    Snapshot::default()
                } else {
                    Snapshot {
                        documents_in_flight: 1,
                        ..Snapshot::default()
                    }
                };
                c.attach(Arc::new(Fixed(snapshot.clone())), pool);
                publish_with_second(&server, &keys, "0.2.0", b"package two", second.clone()).await;
                let why = waits(&c, &server).await;
                match name {
                    "none" => assert_eq!(why, "missing"),
                    _ => assert!(why.starts_with("not fetched: "), "{name}: {why}"),
                }
                let answer = c.install().await;
                assert_eq!(
                    answer,
                    Err(Withheld::SecondSignature {
                        version: "0.2.0".parse().unwrap(),
                        why: why.clone()
                    }),
                    "{name} quiet={quiet}"
                );
                assert_eq!(answer.unwrap_err().exit_code(), EXIT_SECOND_SIGNATURE);
                nothing_taken(&c, &server).await;
                let shown = c.status().second_signature.unwrap_or_default();
                let expected = match name {
                    "none" => "0.2.0: missing",
                    _ => "0.2.0: second signature file could not be fetched: ",
                };
                assert!(shown.starts_with(expected), "{name}: {shown}");
            }
        }
    }

    /// A release whose second signature is enough: its second file is asked ONCE per run of
    /// the service — a later check of the same release asks nothing more and writes no second
    /// row ("enough" is a fact about those bytes) — and asked again for the next release. (A
    /// release that WAITS is asked at every check: `a_waiting_release_is_asked_again_at_every_
    /// check_and_audited_once`.)
    #[tokio::test(flavor = "multi_thread")]
    async fn the_second_file_of_a_release_with_enough_signatures_is_asked_and_audited_once() {
        let server = wiremock::MockServer::start().await;
        let keys = Keys::new();
        let (_dir, c, pool) = sourced_rooted(&server, &keys).await;
        let b_line = line_over(&keys.b.0, "0.2.0", b"package two");
        publish_with_second(&server, &keys, "0.2.0", b"package two", lines(&b_line)).await;
        staged_as_before(&c, b"package two").await;
        assert_eq!(c.check().await, Ok("0.2.0 (urgent) is staged".to_string()));
        assert_eq!(c.check().await, Ok("0.2.0 (urgent) is staged".to_string()));
        assert_eq!(second_file_requests(&server).await, 1);
        assert_eq!(second_signature_rows(&pool).await.len(), 1);

        // The next release: asked again — its own answer replaces the last one.
        let c_line = line_over(&keys.c.0, "0.3.0", b"package three");
        publish_with_second(&server, &keys, "0.3.0", b"package three", lines(&c_line)).await;
        assert!(c.check().await.unwrap().contains("staged"));
        assert!(c.check().await.unwrap().contains("is staged"));
        assert_eq!(second_file_requests(&server).await, 1);
        assert_eq!(
            c.status().second_signature.as_deref(),
            Some("0.3.0: enough: 2 distinct keys of the trust root verify (2 needed)")
        );
        let rows = second_signature_rows(&pool).await;
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[1].1["version"], "0.3.0");
    }

    /// A release that WAITS for its second signature is asked for it again at EVERY check — an
    /// earlier answer is never kept — yet audited once per answer (the row the problem journal
    /// takes it from is not one per check), and never downloaded meanwhile.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_release_is_asked_again_at_every_check_and_audited_once() {
        let server = wiremock::MockServer::start().await;
        let keys = Keys::new();
        let (_dir, c, pool) = sourced_rooted(&server, &keys).await;
        publish_with_second(&server, &keys, "0.2.0", b"package two", None).await;
        for n in 1..=3 {
            assert_eq!(waits(&c, &server).await, "missing");
            assert_eq!(second_file_requests(&server).await, n);
        }
        let rows = second_signature_rows(&pool).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].1["result"], "missing");
    }

    /// A fetch that failed is asked again at the next check (the network may come back); while
    /// it keeps failing there is one row, not one per check; when it succeeds, a row for the new
    /// answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_fetch_of_the_second_file_is_asked_again_and_audited_once_per_answer() {
        let server = wiremock::MockServer::start().await;
        let keys = Keys::new();
        let (_dir, c, pool) = sourced_rooted(&server, &keys).await;
        publish_with_second(
            &server,
            &keys,
            "0.2.0",
            b"package two",
            Some(ResponseTemplate::new(503)),
        )
        .await;
        assert!(waits(&c, &server).await.starts_with("not fetched: "));
        assert!(waits(&c, &server).await.starts_with("not fetched: "));
        assert_eq!(second_file_requests(&server).await, 2);
        let rows = second_signature_rows(&pool).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].1["result"], "unfetchable");

        // The same release, now with its second file: asked a third time — installed now — a
        // second row.
        let b_line = line_over(&keys.b.0, "0.2.0", b"package two");
        publish_with_second(&server, &keys, "0.2.0", b"package two", lines(&b_line)).await;
        staged_as_before(&c, b"package two").await;
        assert_eq!(second_file_requests(&server).await, 1);
        assert_eq!(
            c.status().second_signature.as_deref(),
            Some("0.2.0: enough: 2 distinct keys of the trust root verify (2 needed)")
        );
        let rows = second_signature_rows(&pool).await;
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[1].1["result"], "enough");
        // And then not again.
        assert_eq!(c.check().await, Ok("0.2.0 (urgent) is staged".to_string()));
        assert_eq!(second_file_requests(&server).await, 1);
    }

    /// The second file is asked only for a manifest ACCEPTED by today's rule: not for a
    /// release that is not newer (up to date), not for one whose signature does not verify.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_release_not_accepted_by_todays_rule_is_never_asked_for_a_second_file() {
        let server = wiremock::MockServer::start().await;
        let keys = Keys::new();
        let (_dir, c, _pool) = sourced_rooted(&server, &keys).await;
        let b_line = line_over(&keys.b.0, "0.0.1", b"same version");
        publish_with_second(&server, &keys, "0.0.1", b"same version", lines(&b_line)).await;
        assert_eq!(c.check().await, Ok("up to date (0.0.1)".to_string()));
        assert_eq!(second_file_requests(&server).await, 0);
        // Signed by B alone (not the old rule's key): refused, as before.
        publish(&server, &keys.b.0, "0.2.0", b"package two").await;
        assert!(c.check().await.unwrap_err().contains("release refused"));
        assert_eq!(second_file_requests(&server).await, 0);
        assert_eq!(c.status().second_signature, None);
        assert!(c
            .status()
            .lines()
            .contains(&"second_signature=-".to_string()));
    }

    /// The `UPDATE_INSTALL_REFUSED_SECOND_SIGNATURE` rows' payloads, oldest first.
    async fn install_refused_rows(pool: &sqlx::SqlitePool) -> Vec<serde_json::Value> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT event_payload_json FROM audit_log \
             WHERE entity_type = 'update' AND event_type = ? ORDER BY audit_id",
        )
        .bind(events::INSTALL_REFUSED_SECOND_SIGNATURE)
        .fetch_all(pool)
        .await
        .unwrap();
        rows.iter()
            .map(|p| serde_json::from_str(p).unwrap())
            .collect()
    }

    /// Wait until the loop's check has recorded a result that starts with `prefix`; return it.
    async fn the_loops_check(c: &UpdateController, prefix: &str) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let last = c.status().last_result.unwrap_or_default();
            if last.starts_with(prefix) {
                return last;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the loop did not check: {last}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// `.sig` by A and `.sig2` by B — or by C: two distinct keys of the root. Installed by each
    /// path: the loop by itself, and the operator's `check` + `install` (the command line's
    /// `answer`; the admin page's button is the same `install_by_operator` —
    /// `tests/admin_ui_update.rs`).
    #[tokio::test(flavor = "multi_thread")]
    async fn two_keys_of_the_root_are_installed_by_the_loop_and_by_the_operator() {
        let keys = Keys::new();
        for second in [&keys.b.0, &keys.c.0] {
            // The loop.
            let server = wiremock::MockServer::start().await;
            let (_dir, c, _pool) = sourced_rooted(&server, &keys).await;
            let line = line_over(second, "0.2.0", b"package two");
            publish_with_second(&server, &keys, "0.2.0", b"package two", lines(&line)).await;
            let (stop, rx) = watch::channel(false);
            c.check_soon();
            let looping = c.clone().spawn_loop(rx);
            tokio::time::timeout(Duration::from_secs(20), c.install_requested())
                .await
                .expect("the loop installs it");
            let asked = c.take_install_request().expect("asked for");
            assert_eq!(asked.release.version.to_string(), "0.2.0");
            assert_eq!(std::fs::read(&asked.package).unwrap(), b"package two");
            assert_eq!(
                asked.second_signature,
                SecondSignature::Enough { keys: 2, needed: 2 }
            );
            assert_eq!(package_requests(&server, "0.2.0").await, 1);
            stop.send_replace(true);
            looping.await.unwrap().unwrap();

            // The operator's command line.
            let server = wiremock::MockServer::start().await;
            let (_dir, c, pool) = sourced_rooted(&server, &keys).await;
            publish_with_second(&server, &keys, "0.2.0", b"package two", lines(&line)).await;
            let checked = answer(&c, UpdateRequest::Check).await;
            assert_eq!(
                checked.stdout,
                vec![format!("UPDATE_CHECK OK {STAGED}")],
                "{checked:?}"
            );
            let installed = answer(&c, UpdateRequest::Install).await;
            assert_eq!(installed.exit_code, 0, "{installed:?}");
            assert!(
                installed.stdout[0].starts_with("UPDATE_INSTALL OK installing 0.2.0"),
                "{installed:?}"
            );
            assert_eq!(
                c.take_install_request()
                    .expect("asked for")
                    .release
                    .version
                    .to_string(),
                "0.2.0"
            );
            assert!(install_refused_rows(&pool).await.is_empty());
        }
    }

    /// `.sig2` missing, by A again (the same key twice), by a key outside the root, malformed,
    /// too large, or not fetched (500): the release is installed by NO path — the loop asks for
    /// nothing, the operator's `check` refuses (69) and `install` refuses (77, an audit row of
    /// its own) — and on each: the package never asked of the source, nothing staged, the
    /// service never asked to stop, nothing remembered as failed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_signature_that_is_not_enough_installs_nothing_on_any_path() {
        let keys = Keys::new();
        let stranger = crate::update::manifest::generate_key_pair().unwrap();
        let cases: Vec<(&str, Option<ResponseTemplate>, &str)> = vec![
            ("missing", None, "missing"),
            (
                "A again",
                lines(&line_over(&keys.a.0, "0.2.0", b"package two")),
                "not enough: 1 of 2",
            ),
            (
                "a stranger",
                lines(&line_over(&stranger.0, "0.2.0", b"package two")),
                "not enough: 1 of 2",
            ),
            (
                "malformed",
                lines("ed25519 00\n"),
                "refused: line 1 of the signature file: an `ed25519` signature is 128 hex digits",
            ),
            (
                "too large",
                lines(&format!("x {}\n", "00".repeat(40_000))),
                "refused: larger than 65536 bytes",
            ),
            (
                "not fetched",
                Some(ResponseTemplate::new(500)),
                "not fetched: ",
            ),
        ];
        let matches = |why: &str, expected: &str| {
            if expected.ends_with(": ") {
                why.starts_with(expected)
            } else {
                why == expected
            }
        };
        for (name, second, expected) in cases {
            // The loop: it checks, and asks for nothing.
            let server = wiremock::MockServer::start().await;
            let (_dir, c, _pool) = sourced_rooted(&server, &keys).await;
            publish_with_second(&server, &keys, "0.2.0", b"package two", second.clone()).await;
            let (stop, rx) = watch::channel(false);
            c.check_soon();
            let looping = c.clone().spawn_loop(rx);
            let last = the_loops_check(&c, "release 0.2.0 waits for the second signature").await;
            let asked =
                tokio::time::timeout(Duration::from_millis(500), c.install_requested()).await;
            assert!(asked.is_err(), "{name}: the loop asked for an install");
            stop.send_replace(true);
            looping.await.unwrap().unwrap();
            let why = c.status().install_waits.unwrap_or_default();
            let why = why
                .strip_prefix("0.2.0 waits for the second signature (")
                .and_then(|w| w.strip_suffix(')'))
                .unwrap_or_else(|| panic!("{name}: {why}"))
                .to_string();
            assert!(matches(&why, expected), "{name}: {why}");
            assert_eq!(last, waiting(&why), "{name}");
            nothing_taken(&c, &server).await;

            // The operator's command line: `check`, then `install`.
            let server = wiremock::MockServer::start().await;
            let (_dir, c, pool) = sourced_rooted(&server, &keys).await;
            publish_with_second(&server, &keys, "0.2.0", b"package two", second).await;
            let checked = answer(&c, UpdateRequest::Check).await;
            assert_eq!(checked.exit_code, 69, "{name}: {checked:?}");
            let shown = c.status().install_waits.unwrap_or_default();
            let why = shown
                .strip_prefix("0.2.0 waits for the second signature (")
                .and_then(|w| w.strip_suffix(')'))
                .unwrap_or_else(|| panic!("{name}: {shown}"))
                .to_string();
            assert!(matches(&why, expected), "{name}: {why}");
            assert_eq!(
                checked.stderr,
                vec![format!("prro admin update check: {}", waiting(&why))],
                "{name}"
            );
            let refused = answer(&c, UpdateRequest::Install).await;
            assert_eq!(
                refused.exit_code, EXIT_SECOND_SIGNATURE,
                "{name}: {refused:?}"
            );
            assert_eq!(
                refused.stderr,
                vec![format!("prro admin update install: {}", waiting(&why))],
                "{name}"
            );
            nothing_taken(&c, &server).await;
            assert_eq!(
                install_refused_rows(&pool).await,
                vec![serde_json::json!({ "version": "0.2.0", "why": why, "via": "cli" })],
                "{name}"
            );
        }
    }

    /// The operator's `check --retry-failed` (the admin page's «Спробувати ще раз» is the same
    /// call) does not take a release that waits for its second signature either: the package is
    /// not asked of the source, nothing is staged, and the failed package it remembers is left
    /// as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_operators_retry_does_not_take_a_release_that_waits() {
        let server = wiremock::MockServer::start().await;
        let keys = Keys::new();
        let (_dir, c, _pool) = sourced_rooted(&server, &keys).await;
        publish_with_second(&server, &keys, "0.2.0", b"package two", None).await;
        let hash = remember_failed(&c, b"package two", state::failure::PREFLIGHT_FAILED);
        let before = state::load(&c.layout().state_file()).unwrap();
        let retried = answer(&c, UpdateRequest::CheckRetryFailed).await;
        assert_eq!(retried.exit_code, 69, "{retried:?}");
        assert_eq!(
            retried.stderr,
            vec![format!(
                "prro admin update check --retry-failed: {}",
                waiting("missing")
            )]
        );
        assert_eq!(package_requests(&server, "0.2.0").await, 0);
        assert!(c.staged().is_none());
        let after = state::load(&c.layout().state_file()).unwrap();
        assert_eq!(after, before);
        assert_eq!(
            after
                .and_then(|s| s.failed_package)
                .map(|f| f.package_sha256),
            Some(hash)
        );
    }

    /// Run the loop over a release whose `.sig2` answers `first(keys)`: it waits; then the
    /// source's `.sig2` becomes B's line over the SAME manifest, and the next check of the same
    /// loop — no restart, no new version — downloads it and asks for its install.
    async fn waits_then_is_installed_at_the_next_check(
        first: fn(&Keys) -> Option<ResponseTemplate>,
    ) {
        let server = wiremock::MockServer::start().await;
        let keys = Keys::new();
        let (_dir, c, _pool) = sourced_rooted(&server, &keys).await;
        publish_with_second(&server, &keys, "0.2.0", b"package two", first(&keys)).await;
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        the_loops_check(&c, "release 0.2.0 waits for the second signature").await;
        let asked = tokio::time::timeout(Duration::from_millis(300), c.install_requested()).await;
        assert!(asked.is_err(), "installed while it waited");
        assert_eq!(package_requests(&server, "0.2.0").await, 0);

        let b_line = line_over(&keys.b.0, "0.2.0", b"package two");
        publish_with_second(&server, &keys, "0.2.0", b"package two", lines(&b_line)).await;
        c.check_soon();
        tokio::time::timeout(Duration::from_secs(20), c.install_requested())
            .await
            .expect("installed at the next check");
        let asked = c.take_install_request().expect("asked for");
        assert_eq!(std::fs::read(&asked.package).unwrap(), b"package two");
        assert_eq!(package_requests(&server, "0.2.0").await, 1);
        assert_eq!(c.status().install_waits, None);
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    /// Missing → the second file is published → the next check installs, with no restart in
    /// between (an earlier "missing" is never kept for a later check).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_file_published_later_is_installed_at_the_next_check() {
        waits_then_is_installed_at_the_next_check(|_| None).await;
    }

    /// Not enough (A again) → the second file is replaced by a good one → the next check
    /// installs.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_file_replaced_by_a_good_one_is_installed_at_the_next_check() {
        waits_then_is_installed_at_the_next_check(|k| {
            lines(&line_over(&k.a.0, "0.2.0", b"package two"))
        })
        .await;
    }

    /// "Only by the button" ON: the loop checks but downloads nothing without the second
    /// signature, and the operator's `install` refuses it (77); with the second signature the
    /// loop downloads and stages it — and still does not install it — and the operator's
    /// `install` does.
    #[tokio::test(flavor = "multi_thread")]
    async fn with_the_ban_on_the_operator_installs_only_with_the_second_signature() {
        let server = wiremock::MockServer::start().await;
        let keys = Keys::new();
        let (_dir, c, pool) = sourced_rooted(&server, &keys).await;
        ban(&pool).await;
        publish_with_second(&server, &keys, "0.2.0", b"package two", None).await;
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        the_loops_check(&c, "release 0.2.0 waits for the second signature").await;
        let refused = answer(&c, UpdateRequest::Install).await;
        assert_eq!(refused.exit_code, EXIT_SECOND_SIGNATURE, "{refused:?}");
        nothing_taken(&c, &server).await;

        let b_line = line_over(&keys.b.0, "0.2.0", b"package two");
        publish_with_second(&server, &keys, "0.2.0", b"package two", lines(&b_line)).await;
        c.check_soon();
        assert_eq!(the_loops_look(&c).await, WAITS_FOR_OPERATOR);
        assert!(c.staged().is_some(), "downloaded and staged");
        let asked = tokio::time::timeout(Duration::from_millis(300), c.install_requested()).await;
        assert!(asked.is_err(), "the loop installed over the ban");
        let installed = answer(&c, UpdateRequest::Install).await;
        assert_eq!(installed.exit_code, 0, "{installed:?}");
        assert!(c.take_install_request().is_some());
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    /// A manifest the old rule refuses — `.sig` by B, not by the old rule's key A — is refused
    /// as before, whatever `.sig2` says (here B and C: two keys of the root): the second file
    /// is not asked, nothing is downloaded, and nothing is said to wait.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_manifest_the_old_rule_refuses_is_refused_whatever_the_second_file_says() {
        let server = wiremock::MockServer::start().await;
        let keys = Keys::new();
        let (_dir, c, _pool) = sourced_rooted(&server, &keys).await;
        let both = line_over(&keys.b.0, "0.2.0", b"package two")
            + &line_over(&keys.c.0, "0.2.0", b"package two");
        publish_signed(&server, &keys.b.0, "0.2.0", b"package two", lines(&both)).await;
        assert_eq!(
            c.check().await,
            Err(
                "release refused: the manifest's signature does not verify with any release key"
                    .to_string()
            )
        );
        assert_eq!(second_file_requests(&server).await, 0);
        assert_eq!(package_requests(&server, "0.2.0").await, 0);
        assert!(c.staged().is_none());
        assert_eq!(c.status().second_signature, None);
        assert_eq!(c.status().install_waits, None);
        assert_eq!(
            c.install().await,
            Err(Withheld::NotNow(
                "nothing is staged: run `check` first".into()
            ))
        );
    }

    /// A replayed manifest (issued before the last release this gateway went to install) is
    /// refused by the old rules before its second file is asked.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replayed_manifest_is_refused_before_its_second_file_is_asked() {
        let server = wiremock::MockServer::start().await;
        let keys = Keys::new();
        let (_dir, c, _pool) = sourced_rooted(&server, &keys).await;
        let b_line = line_over(&keys.b.0, "0.2.0", b"package two");
        publish_with_second(&server, &keys, "0.2.0", b"package two", lines(&b_line)).await;
        remember_failed(&c, b"another package", state::failure::PREFLIGHT_FAILED);
        let mut st = state::load(&c.layout().state_file()).unwrap().unwrap();
        st.issued_at = Some("2026-12-12T00:00:00Z".into());
        state::store(&c.layout().state_file(), &st).unwrap();
        let r = c.check().await.unwrap_err();
        assert!(
            r.starts_with("release refused: issued at 2026-12-11T00:00:00Z, before"),
            "{r}"
        );
        assert_eq!(second_file_requests(&server).await, 0);
        assert_eq!(package_requests(&server, "0.2.0").await, 0);
    }

    /// The PRODUCTION root (no seam) and throwaway keys: A in `.sig` (the old rule's key in this
    /// test trust), B and C in `.sig2` — none of them is a key of the compiled-in root, so it
    /// is never installed: "not enough: 0 of 2", nothing downloaded.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_production_root_never_installs_a_release_of_throwaway_keys() {
        let server = wiremock::MockServer::start().await;
        let keys = Keys::new();
        let dir = tempfile::tempdir().unwrap();
        let c = UpdateController::new(
            UpdatesCfg {
                enabled: true,
                manifest_url: Some(format!("{}/rel/manifest.json", server.uri())),
                ..UpdatesCfg::default()
            },
            Layout {
                exe: dir.path().join("prro"),
                staging_dir: dir.path().join("staging"),
                db_path: dir.path().join("m.db"),
                secure_db_path: dir.path().join("s.db"),
            },
            Trust::for_test(vec![keys.a.1], "0.0.1".parse().unwrap(), "t"),
            dir.path().join("prro.toml"),
        );
        assert_eq!(c.trust().root(), &TrustRoot::production());
        let pool = attach_migrated(&c, Snapshot::default()).await;
        let both = line_over(&keys.b.0, "0.2.0", b"package two")
            + &line_over(&keys.c.0, "0.2.0", b"package two");
        publish_with_second(&server, &keys, "0.2.0", b"package two", lines(&both)).await;
        assert_eq!(waits(&c, &server).await, "not enough: 0 of 2");
        let refused = answer(&c, UpdateRequest::Install).await;
        assert_eq!(refused.exit_code, EXIT_SECOND_SIGNATURE, "{refused:?}");
        nothing_taken(&c, &server).await;
        assert_eq!(install_refused_rows(&pool).await.len(), 1);
    }

    /// A staged release whose second signature is not enough (only the test seam can stage
    /// one: the check never does) is not installed — by the operator's `install` (77, the
    /// command line's words) nor by the loop — whatever the rules say; "enough" is.
    #[tokio::test]
    async fn a_staged_release_is_installed_only_when_its_second_signature_is_enough() {
        for (answer_was, waits) in [
            (
                SecondSignature::NotEnough { keys: 1, needed: 2 },
                Some("not enough: 1 of 2"),
            ),
            (SecondSignature::Missing, Some("missing")),
            (
                SecondSignature::Refused("the signature file is empty".into()),
                Some("refused: the signature file is empty"),
            ),
            (
                SecondSignature::Unfetchable("timed out".into()),
                Some("not fetched: timed out"),
            ),
            (SecondSignature::Enough { keys: 2, needed: 2 }, None),
        ] {
            let (_dir, c) = controller(true);
            let pool = attach_migrated(&c, Snapshot::default()).await;
            let mut held = staged(Urgency::Urgent);
            held.second_signature = answer_was.clone();
            c.set_staged(Some(held.clone()));
            let cli = answer(&c, UpdateRequest::Install).await;
            match waits {
                Some(why) => {
                    let line = format!(
                        "release 9.0.0 waits for the second signature ({why}): it is downloaded \
                         and installed only when 2 distinct keys of the trust root sign its \
                         manifest; nothing was changed"
                    );
                    assert_eq!(cli.exit_code, EXIT_SECOND_SIGNATURE, "{answer_was:?}");
                    assert_eq!(
                        cli.stderr,
                        vec![format!("prro admin update install: {line}")]
                    );
                    assert!(c.take_install_request().is_none(), "{answer_was:?}");
                    assert_eq!(
                        install_refused_rows(&pool).await,
                        vec![serde_json::json!({ "version": "9.0.0", "why": why, "via": "cli" })]
                    );
                    // The loop: it looks, refuses, and records why.
                    let (stop, rx) = watch::channel(false);
                    c.check_soon();
                    let looping = c.clone().spawn_loop(rx);
                    assert_eq!(the_loops_check(&c, "release 9.0.0").await, line);
                    let asked =
                        tokio::time::timeout(Duration::from_millis(300), c.install_requested())
                            .await;
                    assert!(asked.is_err(), "{answer_was:?}: the loop installed it");
                    stop.send_replace(true);
                    looping.await.unwrap().unwrap();
                }
                None => {
                    assert_eq!(cli.exit_code, 0, "{cli:?}");
                    assert_eq!(c.take_install_request(), Some(held));
                    assert!(install_refused_rows(&pool).await.is_empty());
                }
            }
        }
    }

    /// The status lines and the refusals, exactly: after a check that found no `.sig2`, the
    /// `install=` line follows `second_signature=`; the operator's `install` says the release
    /// waits (77, distinct from "nothing staged", 75); and once enough, no `install=` line.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_status_and_the_refusals_say_what_the_release_waits_for() {
        let server = wiremock::MockServer::start().await;
        let keys = Keys::new();
        let (_dir, c, _pool) = sourced_rooted(&server, &keys).await;
        let nothing = answer(&c, UpdateRequest::Install).await;
        assert_eq!(nothing.exit_code, 75, "{nothing:?}");
        assert_eq!(
            nothing.stderr,
            vec!["prro admin update install: nothing is staged: run `check` first".to_string()]
        );
        publish_with_second(&server, &keys, "0.2.0", b"package two", None).await;
        answer(&c, UpdateRequest::Check).await;
        let status = answer(&c, UpdateRequest::Status).await.stdout;
        let at = status
            .iter()
            .position(|l| l.starts_with("second_signature="))
            .expect("second_signature=");
        assert_eq!(
            status[at..at + 2],
            [
                "second_signature=0.2.0: missing: the update source has no second signature \
                 file (.sig2)"
                    .to_string(),
                "install=0.2.0 waits for the second signature (missing)".to_string(),
            ]
        );
        let refused = answer(&c, UpdateRequest::Install).await;
        assert_eq!(refused.exit_code, 77);
        assert_eq!(
            refused.stderr,
            vec![
                "prro admin update install: release 0.2.0 waits for the second signature \
                 (missing): it is downloaded and installed only when 2 distinct keys of the \
                 trust root sign its manifest; nothing was changed"
                    .to_string()
            ]
        );
        let b_line = line_over(&keys.b.0, "0.2.0", b"package two");
        publish_with_second(&server, &keys, "0.2.0", b"package two", lines(&b_line)).await;
        answer(&c, UpdateRequest::Check).await;
        let status = answer(&c, UpdateRequest::Status).await.stdout;
        assert!(
            !status.iter().any(|l| l.starts_with("install=")),
            "{status:?}"
        );
    }

    // ─── "only by the button" (`auto_install`): with the client's ban on, the loop never
    // installs; the operator's `install` keeps its rules. ───

    /// Ban the loop's own install in `pool` (as the command line would).
    async fn ban(pool: &sqlx::SqlitePool) {
        let set = auto_install::set(pool, AutoInstall::OnRequest, auto_install::VIA_CLI)
            .await
            .unwrap();
        assert!(matches!(set, auto_install::Set::Changed { .. }), "{set:?}");
    }

    /// Wait until the loop has looked at the staged release — it recorded either that it waits
    /// for the operator or that it asked for the install — and return what it recorded.
    async fn the_loops_look(c: &UpdateController) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let last = c.status().last_result.unwrap_or_default();
            if last == WAITS_FOR_OPERATOR || last.starts_with("installing ") {
                return last;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the loop did not look: {last}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Run the loop over a staged release of `urgency`, the ban ON, the service's probe `probe`;
    /// return what the loop recorded. Updates are off in the config: each check refuses at once,
    /// without the network, and the loop goes on to the staged release.
    async fn banned_loop(urgency: Urgency, probe: Arc<dyn QuietProbe>) -> String {
        let (_dir, c) = controller(false);
        let pool = crate::db::open_pool(&c.layout().db_path).await.unwrap();
        c.attach(probe, pool.clone());
        ban(&pool).await;
        c.set_staged(Some(staged(urgency)));
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        let look = the_loops_look(&c).await;
        let asked = tokio::time::timeout(Duration::from_millis(300), c.install_requested()).await;
        assert!(
            asked.is_err(),
            "{urgency:?}: the loop asked for the install"
        );
        assert!(c.take_install_request().is_none(), "{urgency:?}");
        // Still staged, and shown as waiting for the operator.
        let status = c.status_with_switch(&pool).await;
        assert_eq!(status.staged_version.as_deref(), Some("9.0.0"));
        assert_eq!(
            status.waiting_for_operator(),
            Some(format!("9.0.0 ({})", urgency.as_str()))
        );
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
        look
    }

    /// The ban on: a NORMAL release, nothing in flight and no shift open (the rules would
    /// install it now) — the loop does not ask for its install; it says it waits for the
    /// operator.
    #[tokio::test]
    async fn with_the_ban_on_the_loop_never_installs_a_normal_release() {
        let quiet = Snapshot::default();
        assert_eq!(decide(Urgency::Normal, &quiet), Decision::InstallNow);
        let look = banned_loop(Urgency::Normal, Arc::new(Fixed(quiet))).await;
        assert_eq!(look, WAITS_FOR_OPERATOR);
    }

    /// The ban on: an URGENT release, a shift open, nothing in flight (the rules would install
    /// it now) — not installed.
    #[tokio::test]
    async fn with_the_ban_on_the_loop_never_installs_an_urgent_release() {
        let shift_open = open_shift();
        assert_eq!(decide(Urgency::Urgent, &shift_open), Decision::InstallNow);
        let look = banned_loop(Urgency::Urgent, Arc::new(Fixed(shift_open))).await;
        assert_eq!(look, WAITS_FOR_OPERATOR);
    }

    /// The ban on: work in flight for the first looks, then a quiet moment (the loop without
    /// the ban waits for it and installs — `the_loop_waits_for_quiet_then_installs`) — not
    /// installed.
    #[tokio::test]
    async fn with_the_ban_on_the_loop_never_installs_at_a_quiet_moment() {
        let look = banned_loop(
            Urgency::Urgent,
            Arc::new(BusyFor(std::sync::atomic::AtomicUsize::new(2))),
        )
        .await;
        assert_eq!(look, WAITS_FOR_OPERATOR);
    }

    /// Busy until the test lets it be quiet; counts its looks.
    struct BusyUntil {
        busy: AtomicBool,
        looks: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl QuietProbe for BusyUntil {
        async fn snapshot(&self) -> anyhow::Result<Snapshot> {
            self.looks.fetch_add(1, Ordering::SeqCst);
            Ok(Snapshot {
                documents_in_flight: u64::from(self.busy.load(Ordering::SeqCst)),
                ..Snapshot::default()
            })
        }
    }

    /// The switch is read when the loop is about to install, not once: the loop waits for a
    /// quiet moment (no ban yet), the ban is switched ON meanwhile, then it becomes quiet —
    /// nothing is installed.
    #[tokio::test]
    async fn a_ban_switched_on_while_the_loop_waits_for_quiet_holds() {
        let (_dir, c) = controller(false);
        let pool = crate::db::open_pool(&c.layout().db_path).await.unwrap();
        let probe = Arc::new(BusyUntil {
            busy: AtomicBool::new(true),
            looks: std::sync::atomic::AtomicUsize::new(0),
        });
        c.attach(probe.clone(), pool.clone());
        c.set_staged(Some(staged(Urgency::Urgent)));
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while probe.looks.load(Ordering::SeqCst) < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the loop never looked"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        ban(&pool).await;
        probe.busy.store(false, Ordering::SeqCst);
        assert_eq!(the_loops_look(&c).await, WAITS_FOR_OPERATOR);
        let asked = tokio::time::timeout(Duration::from_millis(300), c.install_requested()).await;
        assert!(asked.is_err(), "installed over the ban");
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    /// A switch the loop cannot read withholds the loop's install (the safe side), and says why.
    #[tokio::test]
    async fn a_switch_that_cannot_be_read_withholds_the_loops_install() {
        let (_dir, c) = controller(false);
        let pool = attach_migrated(&c, Snapshot::default()).await;
        sqlx::query("DROP TABLE gateway_meta")
            .execute(&pool)
            .await
            .unwrap();
        c.set_staged(Some(staged(Urgency::Urgent)));
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let last = loop {
            let last = c.status().last_result.unwrap_or_default();
            if last.starts_with("not installed by itself") || last.starts_with("installing ") {
                break last;
            }
            assert!(tokio::time::Instant::now() < deadline, "no look: {last}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(
            last.starts_with(
                "not installed by itself: the automatic-install switch could not be read"
            ),
            "{last}"
        );
        assert!(c.take_install_request().is_none());
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    /// The operator's `install` with the ban on goes through exactly the decision it always
    /// did: allowed where the rules allow (installed), refused where they refuse (an open shift
    /// for a normal release, anything in flight) — the same table as
    /// `the_operators_install_uses_the_same_decision`, through `install` and the command line's
    /// `answer` alike.
    #[tokio::test]
    async fn the_operators_install_with_the_ban_on_keeps_its_rules() {
        let (_dir, c) = controller(true);
        let pool = attach_migrated(&c, Snapshot::default()).await;
        ban(&pool).await;
        for urgency in [Urgency::Normal, Urgency::Urgent] {
            for shift in [false, true] {
                for (writes, docs, actions) in [(0, 0, 0), (1, 0, 0), (0, 1, 0), (0, 0, 1)] {
                    let snapshot = Snapshot {
                        write_paths_running: writes,
                        documents_in_flight: docs,
                        operator_actions_running: actions,
                        unclosed_shifts: if shift {
                            open_shift().unclosed_shifts
                        } else {
                            vec![]
                        },
                        ..Snapshot::default()
                    };
                    let allowed = decide(urgency, &snapshot) == Decision::InstallNow;
                    c.attach(Arc::new(Fixed(snapshot.clone())), pool.clone());
                    c.set_staged(Some(staged(urgency)));
                    let answer_now = c.install().await;
                    assert_eq!(
                        answer_now.is_ok(),
                        allowed,
                        "{urgency:?} {snapshot:?}: {answer_now:?}"
                    );
                    assert_eq!(c.take_install_request().is_some(), allowed);
                    let cli = answer(&c, UpdateRequest::Install).await;
                    assert_eq!(
                        cli.exit_code,
                        if allowed { 0 } else { 75 },
                        "{urgency:?} {snapshot:?}: {cli:?}"
                    );
                    assert_eq!(c.take_install_request().is_some(), allowed);
                }
            }
        }
        // The ban is still on: the operator's installs did not touch it.
        assert_eq!(
            auto_install::mode(&pool).await.unwrap(),
            AutoInstall::OnRequest
        );
    }

    /// Lifting the ban lets the loop install the release that waited, at its next look.
    #[tokio::test]
    async fn lifting_the_ban_lets_the_loop_install_the_waiting_release() {
        let (_dir, c) = controller(false);
        let pool = attach_migrated(&c, Snapshot::default()).await;
        ban(&pool).await;
        c.set_staged(Some(staged(Urgency::Normal)));
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        assert_eq!(the_loops_look(&c).await, WAITS_FOR_OPERATOR);
        assert!(c.take_install_request().is_none());

        let lifted = answer(&c, UpdateRequest::AutoOn).await;
        assert_eq!(lifted.exit_code, 0, "{lifted:?}");
        c.check_soon();
        tokio::time::timeout(Duration::from_secs(10), c.install_requested())
            .await
            .expect("the waiting release is installed once the ban is lifted");
        let asked = c.take_install_request().expect("asked for");
        assert_eq!(asked.release.version.to_string(), "9.0.0");
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    /// The switch lives in the database: a new controller over the same database (a restart of
    /// the gateway) finds the ban on, shows it, and its loop does not install.
    #[tokio::test]
    async fn the_ban_survives_a_restart() {
        let (dir, first) = controller(false);
        let pool = attach_migrated(&first, Snapshot::default()).await;
        ban(&pool).await;
        first.detach();
        drop(first);
        pool.close().await;

        let restarted = UpdateController::new(
            UpdatesCfg::default(),
            Layout {
                exe: dir.path().join("prro"),
                staging_dir: dir.path().join("staging"),
                db_path: dir.path().join("m.db"),
                secure_db_path: dir.path().join("s.db"),
            },
            Trust::production(),
            dir.path().join("prro.toml"),
        );
        let pool = attach_migrated(&restarted, Snapshot::default()).await;
        assert_eq!(
            restarted.status_with_switch(&pool).await.auto_install,
            Some(AutoInstall::OnRequest)
        );
        restarted.set_staged(Some(staged(Urgency::Urgent)));
        let (stop, rx) = watch::channel(false);
        restarted.check_soon();
        let looping = restarted.clone().spawn_loop(rx);
        assert_eq!(the_loops_look(&restarted).await, WAITS_FOR_OPERATOR);
        assert!(restarted.take_install_request().is_none());
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    /// No setting at all (a database that never saw the switch) is automatic: the status says
    /// `on`, and the loop installs as it always did.
    #[tokio::test]
    async fn no_setting_is_automatic() {
        let (_dir, c) = controller(false);
        let pool = attach_migrated(&c, Snapshot::default()).await;
        let status = c.status_with_switch(&pool).await;
        assert_eq!(status.auto_install, Some(AutoInstall::Automatic));
        assert!(status.lines().contains(&"auto_install=on".to_string()));
        c.set_staged(Some(staged(Urgency::Urgent)));
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        assert!(the_loops_look(&c).await.starts_with("installing 9.0.0"));
        assert!(c.take_install_request().is_some());
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    /// The `UPDATE_AUTO_INSTALL_SET` rows' payloads, oldest first.
    async fn switch_rows(pool: &sqlx::SqlitePool) -> Vec<serde_json::Value> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT event_payload_json FROM audit_log \
             WHERE entity_type = 'update' AND event_type = ? ORDER BY audit_id",
        )
        .bind(events::AUTO_INSTALL_SET)
        .fetch_all(pool)
        .await
        .unwrap();
        rows.iter()
            .map(|p| serde_json::from_str(p).unwrap())
            .collect()
    }

    /// The command line in the service (`answer`, what the control channel runs): `auto off`
    /// moves the switch and writes ONE audit row (entrance `cli`); the same again says so and
    /// writes none; `auto on` moves it back. The request bodies are `{"command":"auto-on"}` /
    /// `{"command":"auto-off"}`, nothing more.
    #[tokio::test]
    async fn the_command_lines_auto_moves_the_switch_in_the_service() {
        let (_dir, c) = controller(true);
        let pool = attach_migrated(&c, Snapshot::default()).await;
        let off = answer(&c, UpdateRequest::AutoOff).await;
        assert_eq!(off.exit_code, 0, "{off:?}");
        assert_eq!(off.stdout.len(), 1, "{off:?}");
        assert!(
            off.stdout[0].starts_with("UPDATE_AUTO_INSTALL OK off (was on): "),
            "{off:?}"
        );
        assert_eq!(
            auto_install::mode(&pool).await.unwrap(),
            AutoInstall::OnRequest
        );
        assert_eq!(
            switch_rows(&pool).await,
            vec![serde_json::json!({ "from": "on", "to": "off", "via": "cli" })]
        );
        let again = answer(&c, UpdateRequest::AutoOff).await;
        assert_eq!(again.exit_code, 0, "{again:?}");
        assert_eq!(
            again.stdout,
            vec!["UPDATE_AUTO_INSTALL OK already off: nothing changed".to_string()]
        );
        assert_eq!(switch_rows(&pool).await.len(), 1);
        let status = answer(&c, UpdateRequest::Status).await;
        assert!(
            status.stdout.contains(&"auto_install=off".to_string()),
            "{status:?}"
        );
        let on = answer(&c, UpdateRequest::AutoOn).await;
        assert!(
            on.stdout[0].starts_with("UPDATE_AUTO_INSTALL OK on (was off): "),
            "{on:?}"
        );
        assert_eq!(
            auto_install::mode(&pool).await.unwrap(),
            AutoInstall::Automatic
        );
        assert_eq!(switch_rows(&pool).await.len(), 2);

        for (request, body, command) in [
            (
                UpdateRequest::AutoOn,
                r#"{"command":"auto-on"}"#,
                "update auto on",
            ),
            (
                UpdateRequest::AutoOff,
                r#"{"command":"auto-off"}"#,
                "update auto off",
            ),
        ] {
            assert_eq!(serde_json::to_string(&request).unwrap(), body);
            assert_eq!(request.command(), command);
            assert_eq!(UpdateRequest::from_body(body.as_bytes()), Some(request));
        }
        assert_eq!(
            UpdateRequest::from_body(br#"{"command":"auto-off","auto_install":true}"#),
            None
        );
        // A service that is not serving (no database attached) changes nothing.
        c.detach();
        let detached = answer(&c, UpdateRequest::AutoOff).await;
        assert_eq!(detached.exit_code, 69, "{detached:?}");
        assert_eq!(
            auto_install::mode(&pool).await.unwrap(),
            AutoInstall::Automatic
        );
    }

    /// The command line with the service STOPPED (`run_command`): `auto off` is set in the
    /// database itself — the same implementation, the same audit row — and `status` reads it.
    #[tokio::test]
    async fn the_command_lines_auto_with_the_service_stopped_sets_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("prro.toml");
        std::fs::write(
            &config,
            format!(
                "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = '{}'\n\
                 secure_db_path = '{}'\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n",
                dir.path().join("m.db").display(),
                dir.path().join("s.db").display()
            ),
        )
        .unwrap();
        // Never started: no database yet — `status` cannot read the switch, and says so.
        let before = run_command(&config, UpdateRequest::Status).await;
        assert_eq!(before.exit_code, 0, "{before:?}");
        assert!(
            before.stdout.contains(&"auto_install=-".to_string()),
            "{before:?}"
        );
        let off = run_command(&config, UpdateRequest::AutoOff).await;
        assert_eq!(off.exit_code, 0, "{off:?}");
        assert!(
            off.stdout[0].starts_with("UPDATE_AUTO_INSTALL OK off (was on): "),
            "{off:?}"
        );
        let again = run_command(&config, UpdateRequest::AutoOff).await;
        assert_eq!(
            again.stdout,
            vec!["UPDATE_AUTO_INSTALL OK already off: nothing changed".to_string()]
        );
        let status = run_command(&config, UpdateRequest::Status).await;
        assert_eq!(status.exit_code, 0, "{status:?}");
        assert!(
            status.stdout.contains(&"auto_install=off".to_string()),
            "{status:?}"
        );
        let pool = crate::db::open_pool(&dir.path().join("m.db"))
            .await
            .unwrap();
        assert_eq!(
            auto_install::mode(&pool).await.unwrap(),
            AutoInstall::OnRequest
        );
        assert_eq!(
            switch_rows(&pool).await,
            vec![serde_json::json!({ "from": "on", "to": "off", "via": "cli" })]
        );
        pool.close().await;
        let on = run_command(&config, UpdateRequest::AutoOn).await;
        assert!(
            on.stdout[0].starts_with("UPDATE_AUTO_INSTALL OK on (was off): "),
            "{on:?}"
        );
        let status = run_command(&config, UpdateRequest::Status).await;
        assert!(
            status.stdout.contains(&"auto_install=on".to_string()),
            "{status:?}"
        );
    }

    /// A manifest cannot move the switch: a signed release whose manifest carries extra members
    /// (`"auto_install": true`, `"install": "now"`) is staged as usual — and, the ban on, NOT
    /// installed by the loop; the switch and its audit trail are as the operator left them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_manifest_cannot_switch_the_ban_off() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        let (pkcs8, public) = crate::update::manifest::generate_key_pair().unwrap();
        let (_dir, c, pool) = sourced(&server, public).await;
        ban(&pool).await;
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&published_manifest("0.2.0", b"package two")).unwrap();
        manifest["auto_install"] = serde_json::json!(true);
        manifest["install"] = serde_json::json!("now");
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let sig = crate::update::manifest::sign_manifest(&pkcs8, &bytes).unwrap();
        let sig2 = crate::update::manifest::sign_manifest(&second_key().0, &bytes).unwrap();
        for (p, b) in [
            ("/rel/manifest.json", bytes.clone()),
            ("/rel/manifest.json.sig", sig.into_bytes()),
            ("/rel/manifest.json.sig2", sig2.into_bytes()),
            ("/rel/pkg-0.2.0", b"package two".to_vec()),
        ] {
            Mock::given(method("GET"))
                .and(path(p))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(b))
                .mount(&server)
                .await;
        }
        let (stop, rx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(rx);
        assert_eq!(the_loops_look(&c).await, WAITS_FOR_OPERATOR);
        assert_eq!(
            c.staged().expect("staged").release.version.to_string(),
            "0.2.0"
        );
        let asked = tokio::time::timeout(Duration::from_millis(300), c.install_requested()).await;
        assert!(asked.is_err(), "a manifest switched the ban off");
        assert_eq!(
            auto_install::mode(&pool).await.unwrap(),
            AutoInstall::OnRequest
        );
        assert_eq!(
            crate::problems::store::meta_get(&pool, auto_install::META_KEY)
                .await
                .unwrap()
                .as_deref(),
            Some("off")
        );
        assert_eq!(switch_rows(&pool).await.len(), 1, "only the operator's own");
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    /// The status lines in both modes: the lines of before, in their order and wording, then
    /// `auto_install=on|off`; with the ban on and a release staged, one more line saying it
    /// waits for the operator. Unknown (not read): `auto_install=-`.
    #[test]
    fn the_status_lines_name_the_mode_and_what_waits() {
        let (_dir, c) = controller(true);
        let before = c.status().lines();
        assert_eq!(before.len(), 12, "{before:?}");
        assert_eq!(before[10], "second_signature=-");
        assert_eq!(before[11], "auto_install=-");
        c.set_staged(Some(staged(Urgency::Urgent)));
        let base = c.status();
        let with = |mode: Option<AutoInstall>| Status {
            auto_install: mode,
            ..base.clone()
        };
        let automatic = with(Some(AutoInstall::Automatic)).lines();
        assert_eq!(automatic[..11], base.lines()[..11]);
        assert_eq!(automatic[4], "staged=9.0.0 (urgent)");
        assert_eq!(automatic[11..], ["auto_install=on".to_string()]);
        assert_eq!(
            with(Some(AutoInstall::Automatic)).waiting_for_operator(),
            None
        );
        let banned = with(Some(AutoInstall::OnRequest)).lines();
        assert_eq!(banned[..11], base.lines()[..11]);
        assert_eq!(
            banned[11..],
            [
                "auto_install=off".to_string(),
                "waiting_for_operator=9.0.0 (urgent): installed only on the operator's request \
                 (prro admin update install, by the same rules)"
                    .to_string()
            ]
        );
        // The ban on, nothing staged: nothing waits.
        c.set_staged(None);
        let nothing = Status {
            auto_install: Some(AutoInstall::OnRequest),
            ..c.status()
        };
        assert_eq!(nothing.waiting_for_operator(), None);
        assert_eq!(nothing.lines()[11..], ["auto_install=off".to_string()]);
        // The stopped service's status names the mode it was given.
        let cfg = crate::config::AppConfig::from_toml(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"var/m.db\"\n\
             secure_db_path = \"var/s.db\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n",
        )
        .unwrap();
        for (mode, line) in [
            (Some(AutoInstall::Automatic), "auto_install=on"),
            (Some(AutoInstall::OnRequest), "auto_install=off"),
            (None, "auto_install=-"),
        ] {
            let lines = offline_status(&cfg, c.layout(), mode).lines();
            assert_eq!(lines.last().map(String::as_str), Some(line), "{lines:?}");
        }
    }

    /// The production trust's root is the compiled-in one (keys A, B and C, two needed): the
    /// root this build judges the second signature by — and requires.
    #[test]
    fn the_production_trust_observes_against_the_compiled_in_root() {
        let root = Trust::production().root().clone();
        assert_eq!(root, TrustRoot::production());
        assert_eq!(root.threshold(), 2);
        assert_eq!(
            Trust::for_test(vec![], "0.0.1".parse().unwrap(), "t").root(),
            &TrustRoot::production()
        );
    }

    // ─── review 2026-12-20: every refusal of a release is audited ───

    /// The reasons of the `UPDATE_REFUSED` rows, in order.
    async fn refused_rows(pool: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT json_extract(event_payload_json, '$.reason') FROM audit_log \
             WHERE event_type = ? ORDER BY audit_id",
        )
        .bind(events::REFUSED)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    /// [`publish`], except that the source serves `served` as the package of a manifest made
    /// for `body` (a package that is not the manifest's), or nothing (`None`: 404).
    async fn publish_serving(
        server: &wiremock::MockServer,
        pkcs8: &[u8],
        body: &[u8],
        served: Option<&[u8]>,
    ) {
        use wiremock::matchers::{method, path};
        use wiremock::Mock;
        let bytes = published_manifest("0.2.0", body);
        let sig = crate::update::manifest::sign_manifest(pkcs8, &bytes).unwrap();
        let second = line_over(&second_key().0, "0.2.0", body);
        server.reset().await;
        for (p, answer) in [
            (
                "/rel/manifest.json",
                ResponseTemplate::new(200).set_body_bytes(bytes),
            ),
            (
                "/rel/manifest.json.sig",
                ResponseTemplate::new(200).set_body_string(sig),
            ),
            (
                "/rel/manifest.json.sig2",
                ResponseTemplate::new(200).set_body_string(second),
            ),
            (
                "/rel/pkg-0.2.0",
                match served {
                    Some(b) => ResponseTemplate::new(200).set_body_bytes(b.to_vec()),
                    None => ResponseTemplate::new(404),
                },
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(p))
                .respond_with(answer)
                .mount(server)
                .await;
        }
    }

    /// A REPLAYED manifest (issued before the last release this gateway went to install) and a
    /// downloaded package whose size or SHA-256 is not the manifest's are refusals of the
    /// release: refused, nothing staged, one `UPDATE_REFUSED` row each, with the reason. A
    /// package the source does not give (here 404) is not a refusal of the release — no row,
    /// tried again at the next check.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replay_and_a_package_that_is_not_the_manifests_are_audited_refused() {
        let server = wiremock::MockServer::start().await;
        let (pkcs8, public) = crate::update::manifest::generate_key_pair().unwrap();
        let (_dir, c, pool) = sourced(&server, public).await;
        publish(&server, &pkcs8, "0.2.0", b"package two").await;
        remember_failed(&c, b"another package", state::failure::PREFLIGHT_FAILED);
        let mut st = state::load(&c.layout().state_file()).unwrap().unwrap();
        st.issued_at = Some("2026-12-12T00:00:00Z".into());
        state::store(&c.layout().state_file(), &st).unwrap();
        let r = c.check().await.unwrap_err();
        assert!(r.starts_with("release refused: issued at"), "{r}");
        let rows = refused_rows(&pool).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(
            rows[0].contains("issued at 2026-12-11T00:00:00Z, before the last release taken"),
            "{rows:?}"
        );
        std::fs::remove_file(c.layout().state_file()).unwrap();
        // The same length, other bytes; and longer (the download takes the manifest's size —
        // the rest is never read — so it differs as well).
        for served in [&b"package 2wo"[..], &b"PACKAGE TWO, and more"[..]] {
            publish_serving(&server, &pkcs8, b"package two", Some(served)).await;
            let r = c.check().await.unwrap_err();
            assert!(
                r.starts_with("release refused: ") && r.contains("SHA-256 differs"),
                "{r}"
            );
            assert!(c.staged().is_none());
            let rows = refused_rows(&pool).await;
            assert!(
                rows.last().is_some_and(|w| w.contains("SHA-256 differs")),
                "{rows:?}"
            );
        }
        assert_eq!(refused_rows(&pool).await.len(), 3);
        // Shorter (a download that stopped: resumed at the next check) or not there at all.
        for served in [Some(&b"package"[..]), None] {
            publish_serving(&server, &pkcs8, b"package two", served).await;
            let r = c.check().await.unwrap_err();
            assert!(!r.starts_with("release refused"), "{r}");
        }
        assert_eq!(
            refused_rows(&pool).await.len(),
            3,
            "not refusals of the release"
        );
    }

    /// What the document no longer calls a refusal: a build with no release key compiled in
    /// (it never updates itself) and a release not newer than the running one ("up to date")
    /// leave no `UPDATE_REFUSED` row.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_key_and_up_to_date_are_not_refusals_of_a_release() {
        let server = wiremock::MockServer::start().await;
        let (pkcs8, public) = crate::update::manifest::generate_key_pair().unwrap();
        let (_dir, c, pool) = sourced(&server, public).await;
        publish(&server, &pkcs8, "0.0.1", b"the running version").await;
        assert_eq!(c.check().await, Ok("up to date (0.0.1)".to_string()));
        let keyless = UpdateController::new(
            UpdatesCfg {
                enabled: true,
                manifest_url: Some(format!("{}/rel/manifest.json", server.uri())),
                ..UpdatesCfg::default()
            },
            c.layout().clone(),
            Trust::for_test(vec![], "0.0.1".parse().unwrap(), "t"),
            c.layout().exe.with_file_name("prro.toml"),
        );
        keyless.attach(Arc::new(Fixed(Snapshot::default())), pool.clone());
        assert!(keyless
            .check()
            .await
            .unwrap_err()
            .contains("no release key"));
        assert_eq!(refused_rows(&pool).await, Vec::<String>::new());
    }

    // ─── slice G part 1: what the status route says of a release waiting for its moment ───

    /// A probe the test changes while the loop looks.
    struct Switchable(Mutex<Snapshot>);

    #[async_trait::async_trait]
    impl QuietProbe for Switchable {
        async fn snapshot(&self) -> anyhow::Result<Snapshot> {
            Ok(lock(&self.0).clone())
        }
    }

    /// Wait until the published note satisfies `ok`; return it.
    async fn note_until(
        rx: &mut watch::Receiver<Option<PendingRestart>>,
        ok: impl Fn(&Option<PendingRestart>) -> bool,
    ) -> Option<PendingRestart> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let now = rx.borrow_and_update().clone();
                if ok(&now) {
                    return now;
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .expect("the note was never published")
    }

    /// The staged release waiting for its moment is published — version, since when, what it
    /// waits for — and shown in `status`: a normal release over an open shift waits for the
    /// shift; with only a document on its way it waits for the document (the same "since");
    /// once its install is asked for, nothing waits.
    #[tokio::test]
    async fn a_waiting_release_is_published_with_what_it_waits_for() {
        let (_dir, c) = controller(false);
        let probe = Arc::new(Switchable(Mutex::new(open_shift())));
        let pool = crate::db::open_pool(&c.layout().db_path).await.unwrap();
        c.attach(probe.clone(), pool);
        let (tx, mut rx) = watch::channel(None::<PendingRestart>);
        c.publish_pending_restart_to(Arc::new(tx));
        c.set_staged(Some(staged(Urgency::Normal)));
        let (stop, srx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(srx);

        let shift = note_until(&mut rx, Option::is_some).await.unwrap();
        assert_eq!(shift.reason, "update");
        assert_eq!(shift.version.as_deref(), Some("9.0.0"));
        assert_eq!(shift.waits_for, WAITS_FOR_SHIFT);
        assert!(
            chrono::DateTime::parse_from_rfc3339(&shift.since).is_ok(),
            "{shift:?}"
        );
        assert_eq!(
            c.status().waiting,
            Some((
                "9.0.0".to_string(),
                shift.since.clone(),
                WAITS_FOR_SHIFT.to_string()
            ))
        );

        // The shift closed; a document is on its way: the loop waits for it, the same "since".
        *lock(&probe.0) = Snapshot {
            documents_in_flight: 1,
            ..Snapshot::default()
        };
        c.check_soon();
        let document = note_until(&mut rx, |n| {
            n.as_ref()
                .is_some_and(|n| n.waits_for == WAITS_FOR_DOCUMENT)
        })
        .await
        .unwrap();
        assert_eq!(
            document.since, shift.since,
            "it waits since it was first found waiting"
        );

        // Quiet: the install is asked for, nothing waits any more.
        *lock(&probe.0) = Snapshot::default();
        note_until(&mut rx, Option::is_none).await;
        tokio::time::timeout(Duration::from_secs(10), c.install_requested())
            .await
            .expect("installed once quiet");
        assert_eq!(c.status().waiting, None);
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    /// The ban on: the staged release waits for the operator — so the status route says.
    #[tokio::test]
    async fn with_the_ban_on_the_waiting_release_waits_for_the_operator() {
        let (_dir, c) = controller(false);
        let pool = crate::db::open_pool(&c.layout().db_path).await.unwrap();
        c.attach(Arc::new(Fixed(Snapshot::default())), pool.clone());
        ban(&pool).await;
        let (tx, mut rx) = watch::channel(None::<PendingRestart>);
        c.publish_pending_restart_to(Arc::new(tx));
        c.set_staged(Some(staged(Urgency::Urgent)));
        let (stop, srx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(srx);
        let note = note_until(&mut rx, Option::is_some).await.unwrap();
        assert_eq!(note.waits_for, WAITS_FOR_OPERATOR_REQUEST);
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    /// "Since" is the moment the loop first found THIS release waiting: the same release that
    /// keeps waiting — whatever for — keeps it; another release found waiting starts its own.
    /// It is shown to the second, so two looks within one second cannot tell the two apart:
    /// the first moment is set an hour back in the controller's record, not waited for.
    #[test]
    fn the_same_release_keeps_its_since_and_another_one_starts_anew() {
        let (_dir, c) = controller(false);
        let (tx, rx) = watch::channel(None::<PendingRestart>);
        c.publish_pending_restart_to(Arc::new(tx));
        let nine: Version = "9.0.0".parse().unwrap();
        let ten: Version = "10.0.0".parse().unwrap();
        let an_hour_ago = chrono::Utc::now() - chrono::Duration::hours(1);
        let first = an_hour_ago.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        *lock(&c.waiting) = Some(Waiting {
            version: nine,
            since: an_hour_ago,
            waits_for: WAITS_FOR_SHIFT,
        });

        // The same release, still waiting — now for a document: the same "since".
        c.note_waiting(Some(nine), Some(WAITS_FOR_DOCUMENT));
        assert_eq!(
            c.status().waiting,
            Some((
                "9.0.0".to_string(),
                first.clone(),
                WAITS_FOR_DOCUMENT.to_string()
            )),
            "the same release keeps the moment it was first found waiting"
        );
        assert_eq!(
            rx.borrow()
                .as_ref()
                .map(|n| (n.since.clone(), n.waits_for.clone())),
            Some((first.clone(), WAITS_FOR_DOCUMENT.to_string())),
            "and the status route shows it"
        );

        // Another release found waiting: its own "since", from this look.
        let before = chrono::Utc::now();
        c.note_waiting(Some(ten), Some(WAITS_FOR_SHIFT));
        let found = lock(&c.waiting).clone().expect("it waits");
        assert_eq!(found.version, ten);
        assert!(
            found.since >= before,
            "another release starts anew: {found:?}"
        );
        let (version, since, waits_for) = c.status().waiting.expect("it waits");
        assert_eq!(
            (version.as_str(), waits_for.as_str()),
            ("10.0.0", WAITS_FOR_SHIFT)
        );
        assert_ne!(since, first, "not the moment of the release before it");
        assert_eq!(rx.borrow().as_ref().map(|n| n.since.clone()), Some(since));
    }

    // ─── slice G part 2: WHEN a release installs ───

    async fn manifest_requests(server: &wiremock::MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path() == "/rel/manifest.json")
            .count()
    }

    /// A NORMAL release `version` of `body`, served under `/rel/` with its two signatures.
    async fn publish_normal(
        server: &wiremock::MockServer,
        pkcs8: &[u8],
        version: &str,
        body: &[u8],
    ) {
        use wiremock::matchers::{method, path};
        use wiremock::Mock;
        let (bytes, sig, sig2) = signed_release(pkcs8, version, Urgency::Normal, "t", body);
        server.reset().await;
        for (p, b) in [
            ("/rel/manifest.json", bytes),
            ("/rel/manifest.json.sig", sig.into_bytes()),
            ("/rel/manifest.json.sig2", sig2.into_bytes()),
            (&*format!("/rel/pkg-{version}"), body.to_vec()),
        ] {
            Mock::given(method("GET"))
                .and(path(p))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(b))
                .mount(server)
                .await;
        }
    }

    /// A release's signed files: the manifest's bytes, `.sig` by `pkcs8`, `.sig2` by
    /// [`second_key`].
    fn signed_release(
        pkcs8: &[u8],
        version: &str,
        urgency: Urgency,
        target: &str,
        body: &[u8],
    ) -> (Vec<u8>, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        std::fs::write(&pkg, body).unwrap();
        let manifest = crate::update::manifest::manifest_for_package(
            &pkg,
            &crate::update::manifest::ReleaseFacts {
                version: version.parse().unwrap(),
                urgency,
                package_url: format!("pkg-{version}"),
                target: target.into(),
                min_from_version: None,
                notes: String::new(),
                issued_at: "2026-12-11T00:00:00Z".into(),
            },
        )
        .unwrap();
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let sig = crate::update::manifest::sign_manifest(pkcs8, &bytes).unwrap();
        let sig2 = crate::update::manifest::sign_manifest(&second_key().0, &bytes).unwrap();
        (bytes, sig, sig2)
    }

    /// "The ledger became quiet": a shift closed — the loop looks at the staged normal release
    /// AT ONCE (not after the interval), without asking the source, and installs it; with a
    /// shift of another register still open, the same look installs nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_shift_closed_makes_the_loop_look_at_once_without_the_source() {
        let server = wiremock::MockServer::start().await;
        let (pkcs8, public) = crate::update::manifest::generate_key_pair().unwrap();
        let (_dir, c, pool) = sourced(&server, public).await;
        let probe = Arc::new(Switchable(Mutex::new(open_shift())));
        c.attach(probe.clone(), pool);
        publish_normal(&server, &pkcs8, "0.2.0", b"package two").await;
        let (stop, srx) = watch::channel(false);
        c.check_soon();
        let looping = c.clone().spawn_loop(srx);
        // The first check stages it; it waits for the shift.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while c.status().waiting.is_none() {
            assert!(tokio::time::Instant::now() < deadline, "never staged");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let asked = manifest_requests(&server).await;
        assert_eq!(asked, 1);

        // Another register's shift is still open: a pulse makes the loop look, nothing more.
        *lock(&probe.0) = Snapshot {
            unclosed_shifts: vec![("4000000002".into(), "OPENED".into())],
            ..Snapshot::default()
        };
        let before = c.status().last_check;
        crate::db::ledger_signal::pulse();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while c.status().last_check == before {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the pulse made no look"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let none = tokio::time::timeout(Duration::from_millis(500), c.install_requested()).await;
        assert!(
            none.is_err(),
            "installed over another register's open shift"
        );

        // Every shift closed: the pulse installs it, the source not asked again.
        *lock(&probe.0) = Snapshot::default();
        crate::db::ledger_signal::pulse();
        tokio::time::timeout(Duration::from_secs(5), c.install_requested())
            .await
            .expect("installed at once, not after the interval");
        assert_eq!(
            manifest_requests(&server).await,
            asked,
            "a look, not a check"
        );
        stop.send_replace(true);
        looping.await.unwrap().unwrap();
    }

    /// A controller of a start, its staged release on disk as a check leaves it — the package
    /// at `<staging>/prro-<version>.pkg` and its signed files in `<staging>/staged/` — over a
    /// migrated database (nothing attached: a start attaches nothing yet).
    struct AtStart {
        _dir: tempfile::TempDir,
        c: Arc<UpdateController>,
        pool: sqlx::SqlitePool,
        body: Vec<u8>,
    }

    impl AtStart {
        async fn new(cfg: UpdatesCfg) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (pkcs8, public) = release_key();
            let c = UpdateController::new(
                cfg,
                Layout {
                    exe: dir.path().join("prro"),
                    staging_dir: dir.path().join("staging"),
                    db_path: dir.path().join("m.db"),
                    secure_db_path: dir.path().join("s.db"),
                },
                rooted(public),
                dir.path().join("prro.toml"),
            );
            let pool = crate::db::open_pool(&dir.path().join("m.db"))
                .await
                .unwrap();
            let at = Self {
                _dir: dir,
                c,
                pool,
                body: b"the new program".to_vec(),
            };
            at.stage(&pkcs8, "0.2.0", Urgency::Normal, "t");
            at.c.allow_install_at_start(true);
            at
        }

        /// Stage release `version` on disk (its files as a check keeps them).
        fn stage(&self, pkcs8: &[u8], version: &str, urgency: Urgency, target: &str) {
            let staging = &self.c.layout().staging_dir;
            std::fs::create_dir_all(staging).unwrap();
            std::fs::write(staging.join(format!("prro-{version}.pkg")), &self.body).unwrap();
            let (bytes, sig, sig2) = signed_release(pkcs8, version, urgency, target, &self.body);
            super::super::staged_release::store(
                &super::super::staged_release::dir_in(staging),
                &bytes,
                &sig,
                sig2.as_bytes(),
            )
            .unwrap();
        }

        fn staged_dir(&self) -> PathBuf {
            super::super::staged_release::dir_in(&self.c.layout().staging_dir)
        }

        async fn open_shift(&self) {
            crate::db::repositories::fiscal_number_config::insert(
                &self.pool,
                &crate::db::repositories::fiscal_number_config::NewFnConfig {
                    fiscal_number: "4000000001".into(),
                    tax_number: "12345678".into(),
                    vat_payer_inn: None,
                    fiscal_mode: crate::db::models::enums::FiscalMode::Test,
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
            sqlx::query(
                "INSERT INTO shifts (shift_id, fiscal_number, state, open_mode, cash_balance_kop, \
                 opened_by_cashier_id) VALUES (?, '4000000001', 'OPENED', 'ONLINE', 0, 'c')",
            )
            .bind([7u8; 16].as_slice())
            .execute(&self.pool)
            .await
            .unwrap();
        }

        async fn start(&self) -> bool {
            self.c.install_at_start(&self.pool).await
        }
    }

    /// The release key every [`AtStart`] signs with.
    fn release_key() -> (Vec<u8>, [u8; 32]) {
        static KEY: std::sync::OnceLock<(Vec<u8>, [u8; 32])> = std::sync::OnceLock::new();
        KEY.get_or_init(|| crate::update::manifest::generate_key_pair().unwrap())
            .clone()
    }

    fn enabled() -> UpdatesCfg {
        UpdatesCfg {
            enabled: true,
            ..UpdatesCfg::default()
        }
    }

    /// A release staged before the start, no shift open: verified again and asked for before
    /// anything is served — once: the same start does not try again.
    #[tokio::test]
    async fn a_release_staged_before_the_start_is_installed_before_serving() {
        let at = AtStart::new(enabled()).await;
        assert!(at.start().await, "{:?}", at.c.status().last_result);
        let asked = at.c.take_install_request().expect("asked for");
        assert_eq!(asked.release.version.to_string(), "0.2.0");
        assert_eq!(asked.release.urgency, Urgency::Normal);
        assert_eq!(std::fs::read(&asked.package).unwrap(), at.body);
        // Asked for by the one install the loop and the operator use.
        assert!(at
            .c
            .status()
            .last_result
            .unwrap_or_default()
            .starts_with("installing 0.2.0"));
        assert!(!at.start().await, "one attempt per start");
        assert!(at.c.take_install_request().is_none());
    }

    /// Not allowed for this start (another round of the process, or a controller of no start):
    /// nothing.
    #[tokio::test]
    async fn a_start_not_allowed_installs_nothing() {
        let at = AtStart::new(enabled()).await;
        at.c.allow_install_at_start(false);
        assert!(!at.start().await);
        assert!(at.c.take_install_request().is_none());
    }

    /// A shift open: a normal release waits (staged, for the loop); an urgent one installs.
    #[tokio::test]
    async fn with_a_shift_open_a_normal_release_waits_and_an_urgent_one_installs() {
        let at = AtStart::new(enabled()).await;
        at.open_shift().await;
        assert!(!at.start().await);
        assert!(at.c.take_install_request().is_none());
        assert_eq!(
            at.c.staged().map(|s| s.release.version.to_string()),
            Some("0.2.0".into()),
            "staged for the loop"
        );
        assert!(at
            .c
            .status()
            .last_result
            .unwrap_or_default()
            .starts_with("not installed at the start: a normal update waits for every shift"));
        let at = AtStart::new(enabled()).await;
        at.open_shift().await;
        at.stage(&release_key().0, "0.3.0", Urgency::Urgent, "t");
        assert!(at.start().await);
        assert_eq!(
            at.c.take_install_request()
                .unwrap()
                .release
                .version
                .to_string(),
            "0.3.0"
        );
    }

    /// A package that failed its pre-flight or was rolled back is not tried again at the start.
    #[tokio::test]
    async fn a_failed_or_rolled_back_package_is_not_tried_at_the_start() {
        for why in [
            state::failure::ROLLED_BACK,
            state::failure::PREFLIGHT_FAILED,
        ] {
            let at = AtStart::new(enabled()).await;
            remember_failed(&at.c, &at.body, why);
            assert!(!at.start().await, "{why}");
            assert!(at.c.take_install_request().is_none(), "{why}");
        }
    }

    /// "Only by the button" and `[updates] enabled = false` are honoured at the start.
    #[tokio::test]
    async fn the_button_and_updates_off_install_nothing_at_the_start() {
        let at = AtStart::new(enabled()).await;
        ban(&at.pool).await;
        assert!(!at.start().await);
        assert!(at.c.take_install_request().is_none());
        let at = AtStart::new(UpdatesCfg::default()).await;
        assert!(!at.start().await);
        assert!(at.c.take_install_request().is_none());
    }

    /// The staged files absent, incomplete, or their package not the manifest's: nothing at the
    /// start (the loop downloads later).
    #[tokio::test]
    async fn an_absent_or_incomplete_staged_release_installs_nothing() {
        let at = AtStart::new(enabled()).await;
        std::fs::remove_file(at.staged_dir().join("manifest.json.sig2")).unwrap();
        assert!(!at.start().await, "no second signature file");
        let at = AtStart::new(enabled()).await;
        std::fs::remove_file(at.c.layout().staging_dir.join("prro-0.2.0.pkg")).unwrap();
        assert!(!at.start().await, "no package");
        let at = AtStart::new(enabled()).await;
        std::fs::write(
            at.c.layout().staging_dir.join("prro-0.2.0.pkg"),
            b"the new progrAm",
        )
        .unwrap();
        assert!(!at.start().await, "another package");
        assert!(at.c.take_install_request().is_none());
    }

    /// A tampered staged release is refused at the start exactly as the check refuses it: one
    /// signature only, another target, a version not above the running one, a manifest changed
    /// after it was signed.
    #[tokio::test]
    async fn a_tampered_staged_release_is_refused_at_the_start() {
        let at = AtStart::new(enabled()).await;
        std::fs::write(at.staged_dir().join("manifest.json.sig2"), b"").unwrap();
        assert!(!at.start().await, "one signature");
        let at = AtStart::new(enabled()).await;
        at.stage(&release_key().0, "0.2.0", Urgency::Normal, "another-target");
        assert!(!at.start().await, "another target");
        let at = AtStart::new(enabled()).await;
        at.stage(&release_key().0, "0.0.1", Urgency::Normal, "t");
        assert!(!at.start().await, "not newer");
        let at = AtStart::new(enabled()).await;
        let manifest = at.staged_dir().join("manifest.json");
        let changed = String::from_utf8(std::fs::read(&manifest).unwrap())
            .unwrap()
            .replace("\"normal\"", "\"urgent\"");
        std::fs::write(&manifest, changed).unwrap();
        assert!(!at.start().await, "changed after signing");
        // The untouched one is taken (the stand itself is good).
        let at = AtStart::new(enabled()).await;
        assert!(at.start().await);
    }

    async fn waited_rows(pool: &sqlx::SqlitePool) -> Vec<serde_json::Value> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT event_payload_json FROM audit_log WHERE event_type = ? AND severity = 'WARNING' \
             ORDER BY audit_id",
        )
        .bind(events::WAITED_FOR_CLOSED_SHIFT)
        .fetch_all(pool)
        .await
        .unwrap();
        rows.iter()
            .map(|p| serde_json::from_str(p).unwrap())
            .collect()
    }

    async fn pending_since_is(pool: &sqlx::SqlitePool, at: chrono::DateTime<chrono::Utc>) {
        crate::problems::store::meta_set(pool, pending::SINCE_KEY, &at.to_rfc3339())
            .await
            .unwrap();
    }

    /// A normal release over an open shift, pending since `days` ago (negative: in the future).
    async fn waiting_for(
        days: i64,
        cfg: UpdatesCfg,
    ) -> (tempfile::TempDir, Arc<UpdateController>, sqlx::SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let c = UpdateController::new(
            cfg,
            Layout {
                exe: dir.path().join("prro"),
                staging_dir: dir.path().join("staging"),
                db_path: dir.path().join("m.db"),
                secure_db_path: dir.path().join("s.db"),
            },
            Trust::production(),
            dir.path().join("prro.toml"),
        );
        let pool = attach_migrated(&c, open_shift()).await;
        c.set_staged(Some(staged(Urgency::Normal)));
        pending_since_is(&pool, chrono::Utc::now() - chrono::Duration::days(days)).await;
        (dir, c, pool)
    }

    /// 3 days: before the threshold the normal release waits for the shift; after it, it
    /// installs between documents with the shift open — as an urgent one (it still waits for a
    /// document in flight) — and the journal entry is written ONCE.
    #[tokio::test]
    async fn a_normal_release_waiting_three_days_installs_as_an_urgent_one_reported_once() {
        let (_dir, c, pool) = waiting_for(2, enabled()).await;
        let (staged, decision) = c.evaluate().await.unwrap().unwrap();
        assert!(
            matches!(decision, Decision::WaitForShiftsToClose(_)),
            "{decision:?}"
        );
        assert_eq!(staged.release.urgency, Urgency::Normal);
        assert!(waited_rows(&pool).await.is_empty());

        let (_dir, c, pool) = waiting_for(4, enabled()).await;
        let (staged, decision) = c.evaluate().await.unwrap().unwrap();
        assert_eq!(decision, Decision::InstallNow);
        assert_eq!(
            staged.release.urgency,
            Urgency::Urgent,
            "taken as an urgent one"
        );
        assert!(c.install().await.is_ok());
        assert_eq!(
            c.take_install_request().unwrap().release.urgency,
            Urgency::Urgent,
            "the install decides again as urgent"
        );
        // The staged release itself is unchanged (the next check finds it staged as it is).
        assert_eq!(c.staged().unwrap().release.urgency, Urgency::Normal);
        let rows = waited_rows(&pool).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["version"], "9.0.0");
        assert_eq!(rows[0]["code"], "V9_0_0");
        assert_eq!(rows[0]["days"], 4);
        // Looked at again: reported once.
        c.evaluate().await.unwrap();
        assert_eq!(waited_rows(&pool).await.len(), 1);

        // Urgent semantics: still never over a document in flight.
        c.attach(
            Arc::new(Fixed(Snapshot {
                documents_in_flight: 1,
                ..open_shift()
            })),
            pool.clone(),
        );
        let (_, decision) = c.evaluate().await.unwrap().unwrap();
        assert!(
            matches!(decision, Decision::WaitForQuiet(_)),
            "{decision:?}"
        );
    }

    /// Reported once PER RELEASE: a newer release that takes over a long wait (the wait is of
    /// an update pending, which a newer release inherits) is reported too — once — and the
    /// release reported before it is not reported again.
    #[tokio::test]
    async fn a_newer_release_inheriting_a_long_wait_is_reported_once_too() {
        let (_dir, c, pool) = waiting_for(4, enabled()).await;
        c.evaluate().await.unwrap();
        assert_eq!(waited_rows(&pool).await.len(), 1);

        let mut newer = staged(Urgency::Normal);
        newer.release.version = "9.1.0".parse().unwrap();
        c.set_staged(Some(newer));
        let (taken, decision) = c.evaluate().await.unwrap().unwrap();
        assert_eq!(decision, Decision::InstallNow);
        assert_eq!(
            taken.release.urgency,
            Urgency::Urgent,
            "taken as an urgent one"
        );
        let rows = waited_rows(&pool).await;
        assert_eq!(rows.len(), 2, "the newer release is reported too: {rows:?}");
        assert_eq!(rows[0]["version"], "9.0.0");
        assert_eq!(rows[1]["version"], "9.1.0");
        assert_eq!(rows[1]["code"], "V9_1_0");
        assert_eq!(rows[1]["days"], 4, "the inherited wait");

        // Looked at again: neither is reported a second time.
        c.evaluate().await.unwrap();
        assert_eq!(waited_rows(&pool).await.len(), 2);
    }

    /// `escalate_after_days = 0`: never.
    #[tokio::test]
    async fn escalate_after_zero_days_never_escalates() {
        let (_dir, c, pool) = waiting_for(
            30,
            UpdatesCfg {
                escalate_after_days: 0,
                ..enabled()
            },
        )
        .await;
        let (_, decision) = c.evaluate().await.unwrap().unwrap();
        assert!(
            matches!(decision, Decision::WaitForShiftsToClose(_)),
            "{decision:?}"
        );
        assert!(waited_rows(&pool).await.is_empty());
    }

    /// A clock set back: a "first seen" in the future neither makes the release wait forever nor
    /// install at once — the count starts again now.
    #[tokio::test]
    async fn a_clock_set_back_starts_the_count_again() {
        let (_dir, c, pool) = waiting_for(-5, enabled()).await;
        let before = chrono::Utc::now();
        let (_, decision) = c.evaluate().await.unwrap().unwrap();
        assert!(
            matches!(decision, Decision::WaitForShiftsToClose(_)),
            "{decision:?}"
        );
        let stored = crate::problems::store::meta_get(&pool, pending::SINCE_KEY)
            .await
            .unwrap()
            .unwrap();
        let stored = chrono::DateTime::parse_from_rfc3339(&stored).unwrap();
        assert!(stored >= before && stored <= chrono::Utc::now(), "{stored}");
        // Three days on (the count restarted from the corrected clock): it escalates.
        pending_since_is(&pool, chrono::Utc::now() - chrono::Duration::days(3)).await;
        let (_, decision) = c.evaluate().await.unwrap().unwrap();
        assert_eq!(decision, Decision::InstallNow);
    }

    /// The first time is kept while a release is pending — a newer one inherits the wait — and
    /// cleared when nothing newer is offered, or a release is installed (confirmed).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_wait_is_of_an_update_pending_and_ends_when_one_is_installed() {
        let server = wiremock::MockServer::start().await;
        let (pkcs8, public) = crate::update::manifest::generate_key_pair().unwrap();
        let (_dir, c, pool) = sourced(&server, public).await;
        assert_eq!(since_in(&pool).await, None);
        publish_normal(&server, &pkcs8, "0.2.0", b"package two").await;
        c.check().await.unwrap();
        let first = since_in(&pool).await.expect("noted when staged");
        publish_normal(&server, &pkcs8, "0.3.0", b"package three").await;
        c.check().await.unwrap();
        assert_eq!(
            since_in(&pool).await.as_ref(),
            Some(&first),
            "a newer release inherits the wait"
        );
        publish_normal(&server, &pkcs8, "0.0.1", b"the running one").await;
        assert!(c.check().await.unwrap().starts_with("up to date"));
        assert_eq!(since_in(&pool).await, None, "nothing newer: the wait ends");

        // Installed: the new program's confirmation ends it.
        pending_since_is(&pool, chrono::Utc::now()).await;
        state::store(
            &c.layout().state_file(),
            &state::UpdateState {
                schema_version: state::STATE_SCHEMA_VERSION,
                phase: state::Phase::AwaitingConfirmation,
                from_version: "0.0.1".into(),
                to_version: "0.2.0".into(),
                urgency: "normal".into(),
                package: None,
                package_sha256: None,
                issued_at: None,
                backup_main: None,
                backup_secure: None,
                db_path: "m.db".into(),
                secure_db_path: "s.db".into(),
                attempts: 1,
                db_restored: false,
                last_result: None,
                updated_at: String::new(),
                failed_package: None,
                rollback_retries: None,
            },
        )
        .unwrap();
        c.set_confirm_pending(true);
        c.confirm_if_pending(&pool).await.unwrap();
        assert_eq!(since_in(&pool).await, None, "installed: the wait ends");
    }

    /// A check that stages a release keeps its signed files beside the package, as fetched —
    /// the `.sig2` with them: the next start of the program (a new controller over the same
    /// folders, nothing staged in its memory) verifies them again and asks for the install
    /// before it serves. Without them every restart would leave the release to the loop.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_release_staged_by_a_check_is_installed_by_the_next_start() {
        let server = wiremock::MockServer::start().await;
        let (pkcs8, public) = crate::update::manifest::generate_key_pair().unwrap();
        let (dir, c, pool) = sourced(&server, public).await;
        publish_normal(&server, &pkcs8, "0.2.0", b"package two").await;
        c.check().await.unwrap();
        assert_eq!(
            c.staged().map(|s| s.release.version.to_string()).as_deref(),
            Some("0.2.0")
        );
        let (_, _, second) = super::super::staged_release::load(
            &super::super::staged_release::dir_in(&c.layout().staging_dir),
        )
        .expect("the signed files are kept");
        assert!(!second.is_empty(), "the second signature file is kept too");

        let next = UpdateController::new(
            UpdatesCfg {
                enabled: true,
                ..UpdatesCfg::default()
            },
            c.layout().clone(),
            rooted(public),
            dir.path().join("prro.toml"),
        );
        next.allow_install_at_start(true);
        assert!(
            next.install_at_start(&pool).await,
            "{:?}",
            next.status().last_result
        );
        assert_eq!(
            next.take_install_request()
                .map(|s| s.release.version.to_string())
                .as_deref(),
            Some("0.2.0")
        );
    }

    async fn since_in(pool: &sqlx::SqlitePool) -> Option<String> {
        crate::problems::store::meta_get(pool, pending::SINCE_KEY)
            .await
            .unwrap()
    }
}
