//! «Нова каса» — the guided way of adding a register (the owner, 2026-12-16: the one flat form
//! "is not intuitive"; then: "key first, everything else is fetched"). Three plain
//! server-rendered pages under one step bar — «1 Ключ — 2 Каса — 3 Перевірка»:
//!
//! 1. **Ключ** (`GET /nova-kasa`, the entry of «Нова каса»; `/nova-kasa/klyuch`): the key — one
//!    the gateway knows ([`dps_fill::known_keys`], chosen by its cashier, never its file or
//!    password) or a new one — a key file uploaded with its password (the upload checks of
//!    "Додати касира"; a key that must stay where it lies is given by path on the old form or
//!    the cashier page, not here) — and the register's mode. What
//!    must already be done in the taxpayer's cabinet is folded at the top; below the form, only
//!    what the gateway's LOCAL checks find wrong (the PC-clock check's verdict, the tax-service
//!    addresses and the command API address of its config) — nothing is asked over the network
//!    for it. On «Завантажити дані з ДПС» the key is opened and refused HERE when it cannot be
//!    used (wrong password or unreadable file, an expired or not yet valid certificate — each in
//!    its own words); only then is the tax service asked. The old flat form (`settings`, with
//!    "Заповнити з ДПС") stays on this page, folded, as «Ввести все вручну (стара форма)»: its
//!    routes, fields and behaviour unchanged.
//! 2. **Каса** (`/nova-kasa/kasa`): what the certificate says, then the registers the tax service
//!    listed for the key — asked through [`dps_fill`]'s client under its rules (which server, when
//!    it refuses to ask, asked again on the pick; the `Testing` flag only pre-selects the mode):
//!    closed ones are left out, ones already in this gateway are listed apart, greyed. When the
//!    tax service could not be asked, did not answer, or named no register, the page says which —
//!    and the fields to type the register in are always there.
//! 3. **Перевірка** (`/nova-kasa/perevirka`): one summary, the cashier taken from the key, ONE
//!    button: the register is added by THE function of `prro admin add-fn` ([`cfg::add_fn_by`])
//!    and its cashier by THE function of `prro admin add-operator` ([`register_operator`]); the
//!    result page says what was added — and, when the register was added but the cashier
//!    refused, exactly that, with the way to the register's cashier page.
//!
//! A required value left empty brings the page back with the field marked and a sentence naming
//! it (the forms carry no `required`: the browser's silent refocus is not used).
//!
//! **The draft and the secret.** What the screens chose lives in memory only, in a draft
//! ([`Drafts`]) bound to the admin session that started it (by the hash of its CSRF token): at
//! most [`MAX_DRAFTS`] at once (a new one drops the oldest), [`DRAFT_LIFETIME_MINUTES`] from its
//! start, dropped on completion, when its session ends here (sign-out, a PIN change, the PIN
//! lockout) and on expiry (a timer wipes it even when no request comes — re-armed when a draft is
//! put back), lost on a restart ("почніть спочатку"). Pages carry only its id. A NEW key's
//! password and an uploaded key file stay in it in [`Zeroizing`] buffers until «Додати касу» —
//! never on a page, in a log, an audit row or on disk; the file is written into the keys folder
//! only then (and removed again unless the cashier is registered — also when the request is
//! dropped half-way, [`SavedUpload`]); asking the tax service again copies the key out of the
//! draft and opens it outside the drafts lock. A known key's password stays where it is (the
//! cashier's row).
//!
//! Nothing here touches the write path. Network I/O — the tax service through `dps_fill`'s
//! client, the CA inside `register_operator` — is never inside a database transaction.

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use axum::body::Bytes;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{DateTime, Duration, Utc};
use prro_crypto::interop::prro::containers::ContainerError;
use prro_crypto::interop::prro::jks::JksError;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::cashier::{admin_error_text, key_refusal_text, save_upload, upload_name};
use super::dps_fill::{self, DpsRegister, KnownKey};
use super::forms;
use super::glossary::Tone;
use super::html::{esc, kyiv, Section};
use super::pages::{
    cert_info, internal_error, key_badge, now, session, signed_in_page_in, to_login,
};
use super::pin::constant_time_eq;
use super::security::{random_token, Session};
use super::settings::{
    begin_change, cfg_error_text, codes_hint, listener_not_made, listener_note, listener_port,
    notice, post_guard, register_form, stored_codes, Prefill, LISTENER_PORT_LABEL,
};
use super::{AdminSettings, AdminUiState, AUDIT_ACTOR, MAX_KEY_BYTES};
use crate::admin::{
    open_operator_key, register_operator, AddOperatorInput, KeyRefusal, RegisterOperatorError,
    RegisteredKey,
};
use crate::admin_w4_z0::{self as cfg, AddFnArgs};
use crate::crypto::key_file::{self, CertificateSource, KeyFileError};
use crate::crypto::session::SigningSession;
use crate::db::models::enums::FiscalMode;
use crate::db::repositories::fiscal_number_config;
use crate::runtime::bindings::KeyLoadFailure;
use crate::runtime::clock_check::Verdict;
use crate::runtime::coding::Coding;
use crate::services::offline_sync::auto_replenish;
use crate::services::register_header::HeaderValues;
use crate::services::time_budget::Clock;
use crate::transports::dps_cmd::{
    CmdOutcome, CommandApiAccess, CommandClientSettings, DpsCommandClient, HttpDpsCommandClient,
};

type FormMap = Form<HashMap<String, String>>;

// ───────────────────────────── the drafts ─────────────────────────────

/// How long a draft lives, from its start.
pub const DRAFT_LIFETIME_MINUTES: i64 = 15;
/// How many drafts the gateway keeps at once; a new one drops the oldest.
pub const MAX_DRAFTS: usize = 5;
/// More rows than this — the register list gets its search field.
pub const SEARCH_FROM_ROWS: usize = 8;

/// What a page says when its draft is not there (expired, another session's, never was).
pub const LOST: &str = "Чернетки цієї каси вже немає: вона діє 15 хвилин, зникає після виходу з \
                        адмінки чи перезапуску служби і належить лише тому входу, у якому її \
                        почали. Почніть спочатку.";

/// The session a draft belongs to: the SHA-256 of the session's CSRF token (random, one per
/// session, never shown to another session).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Owner([u8; 32]);

impl Owner {
    pub(super) fn of(sess: &Session) -> Self {
        Self(Sha256::digest(sess.csrf.as_bytes()).into())
    }
}

/// The draft cannot be used: there is none with that id, it is another session's, or it expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Lost;

struct Draft {
    id: String,
    owner: Owner,
    started: DateTime<Utc>,
    chosen: Chosen,
}

/// A draft taken out of the store ([`Drafts::take`]) for «Додати касу»; put back with
/// [`Drafts::put_back`] when nothing was added.
pub(super) struct Taken {
    id: String,
    owner: Owner,
    started: DateTime<Utc>,
    chosen: Chosen,
}

/// Is a draft started at `started` still alive at `now`?
fn alive(started: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now - started <= Duration::minutes(DRAFT_LIFETIME_MINUTES)
}

/// The pending "new register" drafts, in memory only.
pub(super) struct Drafts {
    list: Mutex<Vec<Draft>>,
    /// The page's clock: what a draft put back is judged by ([`Self::put_back`]).
    clock: Arc<dyn Clock>,
    /// When a new draft is wiped at the latest, in real time, whether or not a request comes.
    sweep_after: std::time::Duration,
}

impl Drafts {
    /// The store of a page whose time is `clock`'s.
    pub(super) fn new(clock: Arc<dyn Clock>) -> Self {
        Self::sweeping_after(
            clock,
            std::time::Duration::from_secs(60 * DRAFT_LIFETIME_MINUTES.unsigned_abs()),
        )
    }

    fn sweeping_after(clock: Arc<dyn Clock>, sweep_after: std::time::Duration) -> Self {
        Self {
            list: Mutex::new(Vec::new()),
            clock,
            sweep_after,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Draft>> {
        // Plain data: a panic while holding it leaves nothing half-done worth refusing over.
        self.list.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn find(list: &[Draft], id: &str, owner: Owner) -> Result<usize, Lost> {
        let at = list
            .iter()
            .position(|d| constant_time_eq(d.id.as_bytes(), id.as_bytes()))
            .ok_or(Lost)?;
        if list[at].owner == owner {
            Ok(at)
        } else {
            Err(Lost)
        }
    }

    /// Start a draft of `owner`; returns its id. Expired drafts go first, then the oldest while
    /// there are [`MAX_DRAFTS`].
    pub(super) fn create(
        self: &Arc<Self>,
        owner: Owner,
        now: DateTime<Utc>,
        chosen: Chosen,
    ) -> String {
        let id = random_token();
        {
            let mut list = self.lock();
            list.retain(|d| alive(d.started, now));
            while list.len() >= MAX_DRAFTS {
                list.remove(0);
            }
            list.push(Draft {
                id: id.clone(),
                owner,
                started: now,
                chosen,
            });
        }
        self.sweep_later(id.clone(), self.sweep_after);
        id
    }

    /// Wipe draft `id` `after` this long even if no request comes.
    fn sweep_later(self: &Arc<Self>, id: String, after: std::time::Duration) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let store: Weak<Self> = Arc::downgrade(self);
        runtime.spawn(async move {
            tokio::time::sleep(after).await;
            if let Some(store) = store.upgrade() {
                store.forget(&id);
            }
        });
    }

    /// Run `f` on draft `id` of `owner`.
    pub(super) fn with<R>(
        &self,
        id: &str,
        owner: Owner,
        now: DateTime<Utc>,
        f: impl FnOnce(&mut Chosen) -> R,
    ) -> Result<R, Lost> {
        let mut list = self.lock();
        list.retain(|d| alive(d.started, now));
        let at = Self::find(&list, id, owner)?;
        Ok(f(&mut list[at].chosen))
    }

    /// Take draft `id` of `owner` out of the store.
    pub(super) fn take(&self, id: &str, owner: Owner, now: DateTime<Utc>) -> Result<Taken, Lost> {
        let mut list = self.lock();
        list.retain(|d| alive(d.started, now));
        let at = Self::find(&list, id, owner)?;
        let d = list.remove(at);
        Ok(Taken {
            id: d.id,
            owner: d.owner,
            started: d.started,
            chosen: d.chosen,
        })
    }

    /// Put a taken draft back (nothing came of it). The request held it for a while (the
    /// databases, the settings lock, the keys folder), so its age is judged by the clock NOW,
    /// not by when the request began: an expired draft is dropped here — and wiped with it. One
    /// still alive gets a sweep of its own for the time it has left: the sweep started with it
    /// may have fired while it was out of the store, and found nothing.
    pub(super) fn put_back(self: &Arc<Self>, taken: Taken) {
        let now = self.clock.now_utc();
        let left = taken.started + Duration::minutes(DRAFT_LIFETIME_MINUTES) - now;
        let id = taken.id.clone();
        {
            let mut list = self.lock();
            list.retain(|d| alive(d.started, now));
            if !alive(taken.started, now) {
                return;
            }
            while list.len() >= MAX_DRAFTS {
                list.remove(0);
            }
            let at = list
                .iter()
                .position(|d| d.started > taken.started)
                .unwrap_or(list.len());
            list.insert(
                at,
                Draft {
                    id: taken.id,
                    owner: taken.owner,
                    started: taken.started,
                    chosen: taken.chosen,
                },
            );
        }
        self.sweep_later(id, left.to_std().unwrap_or_default());
    }

    /// Drop every draft of `owner` (sign-out).
    pub(super) fn forget_owner(&self, owner: Owner) {
        self.lock().retain(|d| d.owner != owner);
    }

    fn forget(&self, id: &str) {
        self.lock().retain(|d| d.id != id);
    }

    #[cfg(any(test, feature = "test-support"))]
    fn count(&self) -> usize {
        self.lock().len()
    }
}

/// A session ends (sign-out, a PIN change, the PIN lockout): its drafts go with it.
pub(super) fn forget_session(st: &AdminUiState, sess: &Session) {
    st.inner.drafts.forget_owner(Owner::of(sess));
}

#[cfg(feature = "test-support")]
impl AdminUiState {
    /// How many «Нова каса» drafts are held in memory (tests: a draft is dropped on completion,
    /// sign-out and expiry).
    pub fn new_register_drafts(&self) -> usize {
        self.inner.drafts.count()
    }

    /// Waits until no settings change is in progress (tests: the end of a «Додати касу» whose
    /// request was dropped — its writing task holds the settings lock to the end).
    pub async fn settings_idle(&self) {
        drop(self.inner.settings_gate.lock().await);
    }
}

// ───────────────────────────── what a draft holds ─────────────────────────────

/// What the screens chose. Its `Debug` names no password, no key file, no path.
#[derive(Default)]
pub(super) struct Chosen {
    mode: Option<FiscalMode>,
    key: Option<ChosenKey>,
    /// What the tax service said about the key's registers (or that the register is typed in).
    listed: Option<Listed>,
    register: Option<ChosenRegister>,
}

impl std::fmt::Debug for Chosen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let key = self.key.as_ref().map(|k| match &k.source {
            KeySource::Known(r) => format!("a key the gateway knows (operators row {})", r.row_id),
            KeySource::New { data, .. } => format!(
                "a new key: an uploaded file of {} bytes (name, bytes and password redacted)",
                data.len()
            ),
        });
        f.debug_struct("Chosen")
            .field("mode", &self.mode)
            .field("key", &key)
            .field("listed", &self.listed)
            .field(
                "register",
                &self.register.as_ref().map(|r| r.fiscal_number.as_str()),
            )
            .finish()
    }
}

impl std::fmt::Debug for Draft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Draft")
            .field("started", &self.started)
            .field("chosen", &self.chosen)
            .finish_non_exhaustive()
    }
}

struct ChosenKey {
    shown: KeyShown,
    source: KeySource,
}

#[derive(Clone)]
struct KnownRef {
    row_id: i64,
    name: String,
    operator_id: String,
}

enum KeySource {
    /// A cashier's key the gateway knows — its first operators row; its password stays there.
    Known(KnownRef),
    /// A key file uploaded on the first screen (written into the keys folder only by «Додати
    /// касу»: `name` is the file name it will have there), with its password.
    New {
        name: String,
        data: Zeroizing<Vec<u8>>,
        password: Zeroizing<Vec<u8>>,
    },
}

/// What the key's certificate says — public data only, through the existing readers:
/// [`cert_info`] (holder, issuer, validity) and
/// [`crate::cashier_keys::cert_person_tax_number`] (the holder's tax number).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct KeyShown {
    holder: Option<String>,
    tax_number: Option<String>,
    issuer: Option<String>,
    valid_from: Option<DateTime<Utc>>,
    valid_to: Option<DateTime<Utc>>,
    /// The key file carries no certificate and none lies beside it: the CA is asked for it when
    /// the register is added (inside `register_operator`), so nothing of it is known yet.
    no_certificate: bool,
}

fn shown_of(cert_der: &[u8]) -> KeyShown {
    let info = cert_info(cert_der);
    KeyShown {
        holder: info
            .as_ref()
            .map(|c| c.holder.trim().to_string())
            .filter(|h| !h.is_empty()),
        tax_number: crate::cashier_keys::cert_person_tax_number(cert_der),
        issuer: info.as_ref().map(|c| c.issuer.clone()),
        valid_from: info.as_ref().and_then(|c| c.valid_from),
        valid_to: info.as_ref().and_then(|c| c.valid_to),
        no_certificate: false,
    }
}

/// Why the tax service gave no list.
#[derive(Clone, Debug, PartialEq, Eq)]
enum AskFailure {
    /// Nothing can be asked with this key (no command API address, no certificate to sign
    /// with, a known key that does not open) — the reason in words.
    Forbidden(String),
    /// No answer: no connection, an error status, an answer that cannot be read.
    NoAnswer(String),
    /// It answered: this key has no register (with its own words, when it gave some).
    NoRegisters(Option<String>),
}

#[derive(Clone, Debug)]
enum Listed {
    Registers(Vec<DpsRegister>),
    Failed(AskFailure),
    /// «Ввести дані каси вручну»: nothing was asked.
    Manual,
}

/// The register to add.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ChosenRegister {
    fiscal_number: String,
    tax_number: String,
    vat_payer_inn: String,
    org_name: String,
    point_name: String,
    org_address: String,
    /// Picked from the tax service's directory (not typed).
    from_dps: bool,
    /// The directory's `Testing` flag of the picked register, when it came.
    dps_testing: Option<bool>,
}

impl ChosenRegister {
    fn picked(r: DpsRegister) -> Self {
        let text = |v: Option<String>| v.map(|v| v.trim().to_string()).unwrap_or_default();
        Self {
            fiscal_number: r.fiscal_number,
            tax_number: text(r.tax_number),
            vat_payer_inn: text(r.vat_payer_inn),
            org_name: text(r.org_name),
            point_name: text(r.point_name),
            org_address: text(r.address),
            from_dps: true,
            dps_testing: r.testing,
        }
    }

    /// The mode the directory's flag pre-selects ([`dps_fill::preselected_mode`]); typed — none.
    fn preselected_mode(&self) -> Option<FiscalMode> {
        if self.from_dps {
            dps_fill::preselected_mode(self.dps_testing)
        } else {
            None
        }
    }

    /// The fields [`dps_fill::add_warnings`] reads: a register picked from the directory, and
    /// its flag.
    fn warning_fields(&self) -> HashMap<String, String> {
        let mut form = HashMap::new();
        if self.from_dps {
            form.insert(dps_fill::FROM_DPS_FIELD.to_string(), "1".to_string());
            if let Some(t) = self.dps_testing {
                form.insert(
                    dps_fill::TESTING_FIELD.to_string(),
                    if t { "1" } else { "0" }.to_string(),
                );
            }
        }
        form
    }
}

/// A draft's public part — what the pages are drawn from.
#[derive(Clone, Default)]
struct View {
    mode: Option<FiscalMode>,
    key: Option<KeyView>,
    listed: Option<Listed>,
    register: Option<ChosenRegister>,
}

#[derive(Clone)]
struct KeyView {
    shown: KeyShown,
    known: Option<KnownRef>,
}

impl Chosen {
    fn view(&self) -> View {
        View {
            mode: self.mode,
            key: self.key.as_ref().map(|k| KeyView {
                shown: k.shown.clone(),
                known: match &k.source {
                    KeySource::Known(r) => Some(r.clone()),
                    KeySource::New { .. } => None,
                },
            }),
            listed: self.listed.clone(),
            register: self.register.clone(),
        }
    }

    /// The uploaded key file, when the key is a new one.
    fn upload(&self) -> Option<(&str, &[u8])> {
        match self.key.as_ref().map(|k| &k.source) {
            Some(KeySource::New { name, data, .. }) => Some((name.as_str(), data.as_slice())),
            _ => None,
        }
    }

    /// The new key's password, moved out (the draft is done with).
    fn take_password(&mut self) -> Option<Zeroizing<Vec<u8>>> {
        match self.key.take().map(|k| k.source) {
            Some(KeySource::New { password, .. }) => Some(password),
            _ => None,
        }
    }

    /// What the key is opened from to sign a question to the tax service — copied out of the
    /// draft, so the key is decrypted outside the drafts lock ([`open_key_source`]).
    fn key_source(&self, keys_dir: &FsPath) -> Result<KeyToAsk, String> {
        match self.key.as_ref().map(|k| &k.source) {
            Some(KeySource::Known(r)) => Ok(KeyToAsk::Known(r.row_id)),
            Some(KeySource::New {
                name,
                data,
                password,
            }) => Ok(KeyToAsk::Upload {
                cer_base: keys_dir.join(name),
                data: data.clone(),
                password: password.clone(),
            }),
            None => Err("Оберіть ключ касира.".to_string()),
        }
    }
}

/// A draft's key as copied out of it to ask the tax service with (the secrets in [`Zeroizing`]
/// copies, wiped when dropped).
enum KeyToAsk {
    Known(i64),
    Upload {
        cer_base: PathBuf,
        data: Zeroizing<Vec<u8>>,
        password: Zeroizing<Vec<u8>>,
    },
}

/// Open what [`Chosen::key_source`] copied out — no lock held.
fn open_key_source(source: KeyToAsk) -> Result<AskWith, String> {
    match source {
        KeyToAsk::Known(row_id) => Ok(AskWith::Known(row_id)),
        KeyToAsk::Upload {
            cer_base,
            data,
            password,
        } => open_in_memory(&cer_base, &data, &password).map(AskWith::New),
    }
}

/// How far a draft lets the person go: 1 — the key screen; 2 — the register screen (a key and a
/// mode chosen); 3 — the review (a register too).
fn reachable(v: &View) -> u8 {
    if v.mode.is_none() || v.key.is_none() {
        return 1;
    }
    if v.register.is_none() {
        return 2;
    }
    3
}

// ───────────────────────────── opening a key ─────────────────────────────

const NEW_KEY: &str = "new";
const CURRENT_KEY: &str = "current";

/// The sentence of an expired certificate (the date in Kyiv time).
fn expired_text(valid_to: DateTime<Utc>) -> String {
    format!(
        "Сертифікат ключа закінчився {} (Київ): таким ключем каса не зможе підписувати документи. \
         Візьміть чинний ключ.",
        kyiv(valid_to)
    )
}

/// Why a certificate cannot be used at `now`: it has expired (at `now` or before) or is not
/// valid yet. `None` — it can.
fn validity_refusal(shown: &KeyShown, now: DateTime<Utc>) -> Option<String> {
    if let Some(to) = shown.valid_to.filter(|to| *to <= now) {
        return Some(expired_text(to));
    }
    if let Some(from) = shown.valid_from.filter(|from| *from > now) {
        return Some(format!(
            "Сертифікат ключа ще не діє: він чинний з {} (Київ). Додайте касу з цим ключем після \
             цього часу — або перевірте, чи правильно йде годинник цього комп'ютера.",
            kyiv(from)
        ));
    }
    None
}

/// The loader's refusal in the person's words; an expired certificate with its date.
fn key_text(r: &KeyRefusal) -> String {
    match r {
        KeyRefusal::Expired { valid_to } => expired_text(*valid_to),
        other => key_refusal_text(other),
    }
}

const CER_BESIDE_REFUSED: &str = "Файл сертифіката поруч із ключем (з тією самою назвою) не \
                                  підходить до цього ключа або не читається. Приберіть його або \
                                  покладіть правильний.";

/// Open a key file's bytes with `password` the way the service's loader does —
/// [`key_file::open`] (the container's certificate, else the `.cer` beside `cer_base`), then
/// [`SigningSession::from_extracted`] — but from memory: an uploaded key is not on disk before
/// «Додати касу». `Ok(None)`: it opens, but there is no certificate yet.
fn open_in_memory(
    cer_base: &FsPath,
    data: &[u8],
    password: &[u8],
) -> Result<Option<SigningSession>, String> {
    let not_usable = |f: KeyLoadFailure| key_refusal_text(&KeyRefusal::NotUsable(f));
    let Ok(pw) = std::str::from_utf8(password) else {
        return Err(not_usable(KeyLoadFailure::WrongPassword(
            cer_base.to_path_buf(),
        )));
    };
    let opened = key_file::open(cer_base, data, pw).map_err(|e| match e {
        KeyFileError::Container(ContainerError::Jks(JksError::BadPassword)) => {
            not_usable(KeyLoadFailure::WrongPassword(cer_base.to_path_buf()))
        }
        KeyFileError::Container(other) => not_usable(KeyLoadFailure::Other(other.to_string())),
        KeyFileError::CertificateFileUnreadable { .. }
        | KeyFileError::CertificateFileRefused { .. } => CER_BESIDE_REFUSED.to_string(),
    })?;
    if matches!(opened.certificate, CertificateSource::Missing { .. }) {
        return Ok(None);
    }
    SigningSession::from_extracted(String::new(), opened.key)
        .map(Some)
        .map_err(|_| {
            not_usable(KeyLoadFailure::Other(
                "no signing certificate in key container".to_string(),
            ))
        })
}

/// A new key from the first screen — an uploaded file, with the upload checks of "Додати
/// касира" — opened and its certificate checked. Nothing is written.
fn open_new(
    keys_dir: &FsPath,
    upload: &forms::Part,
    password: Zeroizing<Vec<u8>>,
    now: DateTime<Utc>,
) -> Result<(ChosenKey, Option<SigningSession>), String> {
    let name =
        upload_name(upload.filename.as_deref().unwrap_or_default()).map_err(str::to_string)?;
    if upload.data.len() > MAX_KEY_BYTES {
        return Err(format!(
            "Файл ключа завеликий: ключ займає кілька кілобайтів, а прийнято не більше {} КіБ. \
             Перевірте, що обрано саме файл ключа.",
            MAX_KEY_BYTES / 1024
        ));
    }
    if prro_crypto::interop::prro::containers::detect_format(&upload.data).is_none() {
        return Err(
            "Файл не схожий на ключ, який шлюз уміє відкрити (JKS, PFX, ZS2, Key-6).".to_string(),
        );
    }
    let base = keys_dir.join(&name);
    if base.exists() {
        return Err(format!(
            "У теці ключів уже є файл «{name}». Шлюз не перезаписує ключі: перейменуйте файл."
        ));
    }
    let session = open_in_memory(&base, &upload.data, &password)?;
    let data = Zeroizing::new(upload.data.to_vec());
    let shown = match &session {
        Some(s) => shown_of(s.cert_der()),
        None => KeyShown {
            no_certificate: true,
            ..KeyShown::default()
        },
    };
    if let Some(m) = validity_refusal(&shown, now) {
        return Err(m);
    }
    Ok((
        ChosenKey {
            shown,
            source: KeySource::New {
                name,
                data,
                password,
            },
        },
        session,
    ))
}

const READ_FAILED: &str = "Не вдалося прочитати дані шлюзу — подробиці в журналі служби.";

/// A key the gateway knows, chosen by its row: opened with the service's loader
/// ([`open_operator_key`] — refuses an expired one) and its certificate checked.
async fn open_known(
    st: &AdminUiState,
    s: &AdminSettings,
    choice: &str,
    now: DateTime<Utc>,
) -> Result<(ChosenKey, i64), String> {
    let stale = "Такого ключа в шлюзі немає — оновіть сторінку.";
    let row_id: i64 = choice.parse().map_err(|_| stale.to_string())?;
    let keys = dps_fill::known_keys(&st.inner.secure).await.map_err(|e| {
        tracing::error!(target: "prro::admin_ui", error = %e, "operators");
        READ_FAILED.to_string()
    })?;
    let key = keys
        .into_iter()
        .find(|k| k.id == row_id)
        .ok_or_else(|| stale.to_string())?;
    let password = Coding::decode(&key.key_pass_enc).map_err(|_| {
        format!(
            "Ключ касира «{}» не відкрився — подробиці в журналі служби.",
            key.name
        )
    })?;
    let ctx = open_operator_key(
        s.loader.as_ref(),
        &key.operator_id,
        &key.key_path,
        &password,
        now,
    )
    .await
    .map_err(|r| key_text(&r))?;
    drop(password);
    let shown = shown_of(ctx.session.cert_der());
    drop(ctx);
    if let Some(m) = validity_refusal(&shown, now) {
        return Err(m);
    }
    Ok((
        ChosenKey {
            shown,
            source: KeySource::Known(KnownRef {
                row_id,
                name: key.name,
                operator_id: key.operator_id,
            }),
        },
        row_id,
    ))
}

// ───────────────────────────── asking the tax service ─────────────────────────────

/// What the question is signed with.
enum AskWith {
    /// A key the gateway knows: [`dps_fill`]'s own client for it, under its own rule.
    Known(i64),
    /// A new key's session (`None` — it has no certificate yet).
    New(Option<SigningSession>),
}

/// The name the register being added goes by in the routing check ([`mode_server`]).
const NEW_REGISTER: &str = "нова каса";

/// The registers the key may work with, from the production register directory (`Objects`,
/// read-only) — asked for any key, whichever mode the register will have: the directory lists
/// test registers too, with their `Testing` flag — or why not.
async fn ask(
    st: &AdminUiState,
    s: &AdminSettings,
    with: AskWith,
) -> Result<Vec<DpsRegister>, AskFailure> {
    let client: Box<dyn DpsCommandClient> = match with {
        AskWith::Known(row_id) => {
            let form = HashMap::from([("key".to_string(), row_id.to_string())]);
            dps_fill::client_for_key(st, s, &form)
                .await
                .map_err(AskFailure::Forbidden)?
                .0
        }
        AskWith::New(session) => {
            let Some(url) = s.config.supervisor.dps_command_url() else {
                return Err(AskFailure::Forbidden(
                    "Адресу командного API ДПС не задано (prro.toml, [supervisor.dps] \
                     command_url). Введіть дані каси вручну нижче."
                        .to_string(),
                ));
            };
            let Some(session) = session else {
                return Err(AskFailure::Forbidden(
                    "У файлі ключа немає сертифіката, тож підписати запит до ДПС нема чим. \
                     Сертифікат шлюз отримає в АЦСК, коли ви додасте касу; дані каси введіть \
                     вручну нижче."
                        .to_string(),
                ));
            };
            Box::new(HttpDpsCommandClient::new(
                CommandClientSettings::new(url),
                CommandApiAccess::Production,
                session,
            ))
        }
    };
    match client.objects().await {
        CmdOutcome::Ok(answer) => {
            let list = dps_fill::registers_of(&answer);
            if list.is_empty() {
                Err(AskFailure::NoRegisters(None))
            } else {
                Ok(list)
            }
        }
        CmdOutcome::NotFound => Err(AskFailure::NoRegisters(None)),
        CmdOutcome::NotRegistered(said) => Err(AskFailure::NoRegisters(Some(said))),
        other => Err(AskFailure::NoAnswer(dps_fill::not_answered(&other))),
    }
}

fn listed_of(r: Result<Vec<DpsRegister>, AskFailure>) -> Listed {
    match r {
        Ok(list) => Listed::Registers(list),
        Err(f) => Listed::Failed(f),
    }
}

/// How to ask with the draft's key (a new key opened again from the draft).
fn ask_with_draft(
    st: &AdminUiState,
    id: &str,
    owner: Owner,
    now: DateTime<Utc>,
    keys_dir: &FsPath,
) -> Result<Result<AskWith, String>, Lost> {
    // Copied out under the lock; read and opened after it is released.
    let source = st
        .inner
        .drafts
        .with(id, owner, now, |c| c.key_source(keys_dir))?;
    Ok(source.and_then(open_key_source))
}

async fn in_gateway(st: &AdminUiState, fiscal_number: &str) -> Result<bool, String> {
    fiscal_number_config::get(&st.inner.main, fiscal_number)
        .await
        .map(|row| row.is_some())
        .map_err(|e| {
            tracing::error!(target: "prro::admin_ui", error = %e, "fiscal_number_config");
            READ_FAILED.to_string()
        })
}

// ───────────────────────────── the pages ─────────────────────────────

const STEPS: [(u8, &str, &str); 3] = [
    (1, "/nova-kasa/klyuch", "Ключ"),
    (2, "/nova-kasa/kasa", "Каса"),
    (3, "/nova-kasa/perevirka", "Перевірка"),
];

/// The step bar: the current step marked, the others the draft already reaches linked.
fn step_bar(current: u8, id: Option<&str>, reach: u8) -> String {
    let mut out = String::from("<ol class=\"flow-steps\" aria-label=\"Кроки\">");
    for (n, path, caption) in STEPS {
        let label = format!("<b>{n}</b> {caption}");
        match id {
            _ if n == current => out.push_str(&format!(
                "<li class=\"on\" aria-current=\"step\"><span>{label}</span></li>"
            )),
            Some(id) if n <= reach => out.push_str(&format!(
                "<li class=\"done\"><a href=\"{path}?d={}\">{label}</a></li>",
                esc(id)
            )),
            _ => out.push_str(&format!("<li><span>{label}</span></li>")),
        }
    }
    out.push_str("</ol>");
    out
}

fn head(current: u8, id: Option<&str>, reach: u8) -> String {
    format!("<h1>Нова каса</h1>{}", step_bar(current, id, reach))
}

fn hidden_fields(sess: &Session, id: &str) -> String {
    format!(
        "<input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"d\" \
         value=\"{}\">",
        esc(&sess.csrf),
        esc(id)
    )
}

fn to_step(step: u8, id: &str) -> Response {
    let path = STEPS
        .iter()
        .find(|(n, _, _)| *n == step)
        .map_or("/nova-kasa", |(_, p, _)| *p);
    Redirect::to(&format!("{path}?d={id}")).into_response()
}

fn draft_id(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

async fn flow_page(
    st: &AdminUiState,
    sess: &Session,
    title: &str,
    body: &str,
    status: StatusCode,
) -> Response {
    let mut resp = signed_in_page_in(
        st,
        sess,
        Section::NewRegister,
        title,
        false,
        &format!("<div class=\"flow\">{body}</div>"),
    )
    .await;
    if status != StatusCode::OK && resp.status() == StatusCode::OK {
        *resp.status_mut() = status;
    }
    resp
}

async fn lost(st: &AdminUiState, sess: &Session) -> Response {
    let body = format!(
        "<h1>Нова каса</h1>{}<p><a class=\"btn\" href=\"/nova-kasa\">Почати спочатку</a></p>",
        notice(LOST, Tone::Bad)
    );
    flow_page(st, sess, "Нова каса", &body, StatusCode::GONE).await
}

async fn load(st: &AdminUiState, sess: &Session, id: &str) -> Result<View, Response> {
    match st
        .inner
        .drafts
        .with(id, Owner::of(sess), now(st), |c| c.view())
    {
        Ok(v) => Ok(v),
        Err(Lost) => Err(lost(st, sess).await),
    }
}

// The fields a page may come back for, and their names in a sentence.
const F_KEY: &str = "key_file";
const F_PASSWORD: &str = "password";
const F_MODE: &str = "fiscal_mode";
const F_FN: &str = "fn";
const F_TAX: &str = "tax_number";
const F_NAME: &str = "cashier_name";
const F_INN: &str = "cashier_inn";

fn field_name(field: &str) -> &'static str {
    match field {
        F_KEY => "файл ключа",
        F_PASSWORD => "пароль до ключа",
        F_MODE => "режим каси",
        F_FN => "фіскальний номер каси",
        F_TAX => "податковий номер платника",
        F_NAME => "ім'я касира",
        F_INN => "податковий номер касира",
        _ => "поле",
    }
}

/// "Не заповнено: …" — the missing fields by name.
fn missing_sentence(missing: &[&str]) -> String {
    let names: Vec<&str> = missing.iter().map(|f| field_name(f)).collect();
    format!(
        "Не заповнено: {}. Ці поля позначено на сторінці.",
        names.join(", ")
    )
}

/// The marks of a field the page came back for: its wrapper's class and the input's attribute.
fn mark(missing: &[&str], field: &str) -> (&'static str, &'static str) {
    if missing.contains(&field) {
        (" missing", " aria-invalid=\"true\"")
    } else {
        ("", "")
    }
}

fn checked(on: bool) -> &'static str {
    if on {
        " checked"
    } else {
        ""
    }
}

// ───────────────────────────── 1. Ключ ─────────────────────────────

const PREPARATION: &str = "<details class=\"flow-prep\"><summary>Що має бути зроблено \
    заздалегідь</summary><ol class=\"flow-list\">\
    <li>Касу зареєстровано в електронному кабінеті платника (форма № 1-ПРРО) — у неї є фіскальний \
    номер із 10 цифр.</li>\
    <li>Ключ касира зареєстровано в податковій (форма № 5-ПРРО).</li>\
    <li>Після реєстрації дані в ДПС оновлюються 1–2 години: якщо касу чи ключ зареєстрували щойно, \
    зачекайте — інакше ДПС ще не знатиме про них.</li></ol></details>";

/// What the first screen's form had (put back after a refusal). Never the password or the file.
struct KeyForm {
    choice: String,
    mode: Option<FiscalMode>,
}

/// Host and port of an address (no scheme, no credentials, no path).
fn host_port(address: &str) -> String {
    let shown = super::gateway::host_only(address);
    match shown.split_once("://") {
        Some((_, host_port)) => host_port.to_string(),
        None => shown,
    }
}

/// The tax-service server a register of `mode` would use, by the service's own routing of its
/// config (`environment_guard::route`, the check the service starts with and brings a register
/// up with).
#[derive(Clone, Debug, PartialEq, Eq)]
enum ModeServer {
    /// This server (host and port).
    At(String),
    /// The config names no tax-service address.
    Missing,
    /// The config's address is of the wrong kind for the mode (or cannot be read): the service
    /// would not start with such a register — so it is not added. The address (host and port,
    /// when it can be read) and the sentence that says so.
    Refused { host: Option<String>, why: String },
}

fn mode_server(s: &AdminSettings, mode: FiscalMode) -> ModeServer {
    use crate::runtime::environment_guard::{route, EnvironmentError as E};
    let dps = &s.config.supervisor.dps;
    let endpoint = dps
        .endpoint
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_string();
    if endpoint.is_empty() {
        return ModeServer::Missing;
    }
    // A fiscal register always talks to the main address: it alone is judged for it.
    let test_endpoint = match mode {
        FiscalMode::Prod => None,
        FiscalMode::Test => dps.test_endpoint.as_deref(),
    };
    let refused = |host: Option<String>, why: String| ModeServer::Refused { host, why };
    match route(
        std::iter::once((NEW_REGISTER.to_string(), mode)),
        &endpoint,
        test_endpoint,
    ) {
        Ok(routing) => ModeServer::At(host_port(
            &routing
                .test_route
                .map(|(address, _)| address)
                .unwrap_or(endpoint),
        )),
        Err(E::ProductionRegisterOnTestEndpoint { endpoint, .. }) => {
            let host = host_port(&endpoint);
            refused(
                Some(host.clone()),
                format!(
                    "Для фіскальних кас у налаштуваннях шлюзу вказано тестовий сервер ДПС \
                     ({host}). Фіскальну касу з такою адресою додати не можна. Для \
                     адміністратора: адреса ДПС у prro.toml."
                ),
            )
        }
        Err(
            E::TestRegisterOnOtherEndpoint { endpoint, .. } | E::TestEndpointNotTest { endpoint },
        ) => {
            let host = host_port(&endpoint);
            refused(
                Some(host.clone()),
                format!(
                    "Для тестових кас у налаштуваннях шлюзу вказано робочий (не тестовий) сервер \
                     ДПС ({host}). Тестову касу з такою адресою додати не можна. Для \
                     адміністратора: адреса ДПС у prro.toml."
                ),
            )
        }
        Err(E::UnreadableEndpoint { .. }) => refused(
            None,
            "Адресу сервера ДПС у налаштуваннях шлюзу не вдається прочитати. Касу з такою \
             адресою додати не можна. Для адміністратора: адреса ДПС у prro.toml."
                .to_string(),
        ),
    }
}

/// The servers of both modes, looked up once for a page.
struct Servers {
    prod: ModeServer,
    test: ModeServer,
}

impl Servers {
    fn of(s: &AdminSettings) -> Self {
        Self {
            prod: mode_server(s, FiscalMode::Prod),
            test: mode_server(s, FiscalMode::Test),
        }
    }

    fn of_mode(&self, mode: FiscalMode) -> &ModeServer {
        match mode {
            FiscalMode::Prod => &self.prod,
            FiscalMode::Test => &self.test,
        }
    }

    /// The mode the first screen starts on: «фіскальна» — unless only the test mode can work
    /// with the gateway's settings (a gateway set up for the test server only), so that a visit
    /// does not start on a radio that would be refused. Both or neither: «фіскальна».
    fn preselected(&self) -> FiscalMode {
        match (&self.prod, &self.test) {
            (ModeServer::At(_), _) => FiscalMode::Prod,
            (_, ModeServer::At(_)) => FiscalMode::Test,
            _ => FiscalMode::Prod,
        }
    }

    /// The mode in the owner's words, with the server it works with (plain text: `esc` it).
    fn words(&self, mode: FiscalMode) -> String {
        let lead = match mode {
            FiscalMode::Prod => "фіскальна",
            FiscalMode::Test => "тестова — демо",
        };
        match self.of_mode(mode) {
            ModeServer::At(host)
            | ModeServer::Refused {
                host: Some(host), ..
            } => format!("{lead} ({host})"),
            ModeServer::Missing | ModeServer::Refused { host: None, .. } => {
                format!("{lead} (адресу сервера ДПС не налаштовано)")
            }
        }
    }

    /// Why a register of `mode` cannot be added with this config, if it cannot.
    fn refusal(&self, mode: FiscalMode) -> Option<&str> {
        match self.of_mode(mode) {
            ModeServer::Refused { why, .. } => Some(why.as_str()),
            ModeServer::At(_) | ModeServer::Missing => None,
        }
    }

    /// The two mode radios, fiscal first; `selected` checked; marked when `missing`. A mode the
    /// config makes impossible says why right under its radio.
    fn radios(&self, selected: Option<FiscalMode>, missing: &[&str]) -> String {
        let (c, i) = mark(missing, F_MODE);
        let radio = |mode: FiscalMode, value: &str| {
            let note = self
                .refusal(mode)
                .map(|why| format!("<p class=\"flow-note warn\">{}</p>", esc(why)))
                .unwrap_or_default();
            format!(
                "<label><input type=\"radio\" name=\"fiscal_mode\" value=\"{value}\"{}{i}> {}\
                 </label>{note}",
                checked(selected == Some(mode)),
                esc(&self.words(mode)),
            )
        };
        format!(
            "<fieldset class=\"field{c}\"><legend>Режим каси</legend>{}{}</fieldset>",
            radio(FiscalMode::Prod, "prod"),
            radio(FiscalMode::Test, "test"),
        )
    }
}

/// What the gateway's local checks find wrong — nothing when all is well. No network. (A mode's
/// address problem is said under that mode's radio, [`Servers::radios`].)
fn problems(st: &AdminUiState, s: &AdminSettings) -> String {
    let mut items: Vec<String> = Vec::new();
    if let Some(check) = st.inner.clock_check.as_ref() {
        let status = check.status();
        if let Some(j) = status
            .last
            .as_ref()
            .filter(|j| matches!(j.verdict, Verdict::Skewed))
        {
            items.push(format!(
                "Годинник цього комп'ютера розходиться з годинником ДПС на {} с — виправте час: \
                 ДПС не приймає документів із неправильним часом.",
                (j.skew_ms.unsigned_abs() + 500) / 1000
            ));
        }
        if status.consecutive_failures > 0 {
            items.push(format!(
                "Останні перевірки годинника за ДПС ({}) пройшли без відповіді — можливо, немає \
                 зв'язку з ДПС.",
                status.consecutive_failures
            ));
        }
    }
    if s.config.supervisor.dps_command_url().is_none() {
        items.push(
            "У налаштуваннях шлюзу не вказано адресу довідника кас ДПС, тому завантажити список \
             кас не вдасться — дані каси треба ввести вручну. Для адміністратора: prro.toml, \
             [supervisor.dps] command_url."
                .to_string(),
        );
    }
    if items.is_empty() {
        return String::new();
    }
    let list: String = items
        .iter()
        .map(|i| format!("<li>{}</li>", esc(i)))
        .collect();
    format!(
        "<div class=\"banner warn flow-problems\" role=\"status\"><strong>Налаштування \
         шлюзу:</strong><ul>{list}</ul></div>"
    )
}

#[allow(clippy::too_many_arguments)]
fn key_screen(
    sess: &Session,
    draft: Option<(&str, &View)>,
    keys: &[KnownKey],
    typed: &KeyForm,
    refusal: Option<&str>,
    missing: &[&str],
    servers: &Servers,
    can_ask: bool,
    problems: &str,
    old_form: Option<&str>,
) -> String {
    let id = draft.map(|(id, _)| id);
    let reach = draft.map_or(1, |(_, v)| reachable(v));
    let current = draft.and_then(|(_, v)| v.key.as_ref());
    let mut out = head(1, id, reach);
    out.push_str(PREPARATION);
    if let Some(m) = refusal {
        out.push_str(&notice(m, Tone::Bad));
    }
    let d_field = id
        .map(|id| format!("<input type=\"hidden\" name=\"d\" value=\"{}\">", esc(id)))
        .unwrap_or_default();
    let selected = |v: &str| if typed.choice == v { " selected" } else { "" };
    let mut options = String::new();
    if let Some(k) = current {
        options.push_str(&format!(
            "<option value=\"{CURRENT_KEY}\"{}>Обраний раніше: {}</option>",
            selected(CURRENT_KEY),
            esc(&holder_words(&k.shown))
        ));
    }
    for k in keys {
        let v = k.id.to_string();
        options.push_str(&format!(
            "<option value=\"{v}\"{}>{} — каси {}</option>",
            selected(&v),
            esc(&k.name),
            esc(&k.registers.join(", "))
        ));
    }
    let choose = if options.is_empty() {
        format!("<input type=\"hidden\" name=\"key\" value=\"{NEW_KEY}\">")
    } else {
        format!(
            "<div class=\"field\"><label for=\"nk-key\">Ключ касира</label>\
             <select id=\"nk-key\" name=\"key\">{options}<option value=\"{NEW_KEY}\"{}>Новий ключ — \
             вказати файл нижче</option></select></div>",
            selected(NEW_KEY)
        )
    };
    let (key_c, key_i) = mark(missing, F_KEY);
    let (pw_c, pw_i) = mark(missing, F_PASSWORD);
    let radios = servers.radios(typed.mode, missing);
    // Without the command API's address the tax service cannot be asked: the button that would
    // ask is shown, but disabled, and typing the register in is the way.
    let buttons = if can_ask {
        "<button type=\"submit\">Завантажити дані з ДПС</button>\
         <button type=\"submit\" class=\"link\" name=\"vruchnu\" value=\"1\">Ввести дані каси \
         вручну</button>"
    } else {
        "<button type=\"submit\" class=\"secondary\" disabled>Завантажити дані з ДПС</button>\
         <button type=\"submit\" name=\"vruchnu\" value=\"1\">Ввести дані каси вручну</button>"
    };
    out.push_str(&format!(
        "<form method=\"post\" action=\"/nova-kasa/klyuch\" enctype=\"multipart/form-data\" \
         class=\"card flow-form\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">{d_field}{choose}\
         <div class=\"field{key_c}\"><label for=\"nk-file\">Файл нового ключа (JKS, PFX, ZS2 \
         або Key-6, до {kib} КіБ)</label>\
         <input id=\"nk-file\" name=\"key_file\" type=\"file\"{key_i}></div>\
         <div class=\"field{pw_c}\"><label for=\"nk-pw\">Пароль до ключа (для ключа зі списку не \
         потрібен)</label>\
         <input id=\"nk-pw\" name=\"password\" type=\"password\" autocomplete=\"off\"{pw_i}></div>\
         {radios}{problems}\
         <div class=\"flow-actions\">{buttons}</div></form>",
        csrf = esc(&sess.csrf),
        kib = MAX_KEY_BYTES / 1024,
    ));
    if let Some(old) = old_form {
        out.push_str(&format!(
            "<details class=\"flow-old\" id=\"stara-forma\"><summary>Ввести все вручну (стара \
             форма)</summary>{old}</details>"
        ));
    }
    out
}

fn holder_words(k: &KeyShown) -> String {
    if k.no_certificate {
        return "ключ без сертифіката (його буде отримано в АЦСК)".to_string();
    }
    k.holder
        .clone()
        .unwrap_or_else(|| "власника в сертифікаті не названо".to_string())
}

#[allow(clippy::too_many_arguments)]
async fn key_response(
    st: &AdminUiState,
    sess: &Session,
    draft: Option<(&str, &View)>,
    typed: &KeyForm,
    refusal: Option<&str>,
    missing: &[&str],
    status: StatusCode,
) -> Response {
    let Some(s) = st.inner.settings.as_ref() else {
        return Redirect::to("/nova-kasa").into_response();
    };
    let keys = match dps_fill::known_keys(&st.inner.secure).await {
        Ok(k) => k,
        Err(e) => return internal_error("operators", &e),
    };
    // The old flat form — on the entry page only, folded.
    let old = draft.is_none().then(|| {
        format!(
            "{}{}",
            register_form(
                sess,
                &Prefill::default(),
                &s.config.offline.auto_replenish()
            ),
            dps_fill::card(sess, &keys)
        )
    });
    let body = key_screen(
        sess,
        draft,
        &keys,
        typed,
        refusal,
        missing,
        &Servers::of(s),
        s.config.supervisor.dps_command_url().is_some(),
        &problems(st, s),
        old.as_deref(),
    );
    flow_page(st, sess, "Нова каса — ключ", &body, status).await
}

/// `GET /nova-kasa` (through `settings::new_register_form`) — the entry page.
pub(super) async fn start(st: &AdminUiState, sess: &Session) -> Response {
    // «фіскальна» by default: a working register is the common case (the owner, 2026-12-16) —
    // unless only the test mode can work with the gateway's settings.
    let mode = st
        .inner
        .settings
        .as_ref()
        .map_or(FiscalMode::Prod, |s| Servers::of(s).preselected());
    let typed = KeyForm {
        choice: NEW_KEY.to_string(),
        mode: Some(mode),
    };
    key_response(st, sess, None, &typed, None, &[], StatusCode::OK).await
}

/// `GET /nova-kasa/klyuch?d=…` — the key screen of a draft.
pub(super) async fn key_page(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    let Some(id) = draft_id(q.get("d").map(String::as_str)) else {
        return Redirect::to("/nova-kasa").into_response();
    };
    let view = match load(&st, &sess, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let typed = KeyForm {
        choice: if view.key.is_some() {
            CURRENT_KEY
        } else {
            NEW_KEY
        }
        .to_string(),
        mode: view.mode,
    };
    key_response(
        &st,
        &sess,
        Some((id.as_str(), &view)),
        &typed,
        None,
        &[],
        StatusCode::OK,
    )
    .await
}

/// A refusal of the first screen, with what must be given again when a new key's file came with
/// it: the gateway keeps neither the password nor the file of a refused key.
fn again(m: &str, retype: bool) -> String {
    if retype {
        format!("{m} Файл ключа й пароль шлюз не зберігає — вкажіть їх ще раз.")
    } else {
        m.to_string()
    }
}

/// `POST /nova-kasa/klyuch` (multipart) — open the key, then ask the tax service (or not, for
/// «Ввести дані каси вручну»).
pub(super) async fn key_post(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if session(&st, &headers).is_none() {
        return to_login();
    }
    let parsed = forms::boundary(&headers)
        .ok_or("Форму надіслано в незрозумілому вигляді. Оновіть сторінку й спробуйте ще раз.")
        .and_then(|b| forms::parse(&body, &b));
    drop(body);
    let form = match parsed {
        Ok(m) => m,
        // Without a readable form there is no CSRF token either: refused as forged.
        Err(m) => return super::forbidden(m),
    };
    let (sess, s) = match post_guard(&st, &headers, form.text("csrf")).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let owner = Owner::of(&sess);
    let now = now(&st);
    let id = draft_id(form.text("d"));
    let prior = match id.as_deref() {
        None => None,
        Some(id) => match st.inner.drafts.with(id, owner, now, |c| c.view()) {
            Ok(v) => Some(v),
            Err(Lost) => return lost(&st, &sess).await,
        },
    };
    let typed = KeyForm {
        choice: form
            .text("key")
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .unwrap_or(NEW_KEY)
            .to_string(),
        mode: form
            .text("fiscal_mode")
            .and_then(|m| FiscalMode::from_sql_str(m.trim())),
    };
    let manual = form.part("vruchnu").is_some();
    let password: Zeroizing<Vec<u8>> = Zeroizing::new(
        form.part("password")
            .map(|p| p.data.to_vec())
            .unwrap_or_default(),
    );
    let upload = form.part("key_file").filter(|p| {
        p.filename.as_deref().is_some_and(|n| !n.trim().is_empty()) || !p.data.is_empty()
    });
    let draft = id.as_deref().zip(prior.as_ref());
    macro_rules! refuse {
        ($m:expr, $missing:expr) => {{
            let m: &str = $m;
            return key_response(
                &st,
                &sess,
                draft,
                &typed,
                Some(m),
                $missing,
                StatusCode::BAD_REQUEST,
            )
            .await;
        }};
    }
    let new_key = typed.choice == NEW_KEY;
    let retype = new_key && upload.is_some();
    let mut missing = Vec::new();
    if new_key && upload.is_none() {
        missing.push(F_KEY);
    }
    if new_key && password.iter().all(|b| b.is_ascii_whitespace()) {
        missing.push(F_PASSWORD);
    }
    if typed.mode.is_none() {
        missing.push(F_MODE);
    }
    if !missing.is_empty() {
        refuse!(&again(&missing_sentence(&missing), retype), &missing);
    }
    if !new_key && upload.is_some() {
        refuse!(
            "Оберіть щось одне: ключ зі списку або файл нового ключа (тоді в списку — «Новий \
             ключ»).",
            &[F_KEY]
        );
    }
    let Some(mode) = typed.mode else {
        refuse!(&missing_sentence(&[F_MODE]), &[F_MODE])
    };
    // A register the service would not start with (its mode and the configured address of
    // that mode are not of one kind) is not even begun.
    if let ModeServer::Refused { why, .. } = mode_server(s, mode) {
        refuse!(&again(&why, retype), &[F_MODE]);
    }

    // The key, opened and checked — refused here, before anything else.
    let opened: Result<(Option<ChosenKey>, Option<AskWith>), String> = if new_key {
        match upload {
            Some(file) => open_new(&s.keys_dir, file, password, now)
                .map(|(k, session)| (Some(k), Some(AskWith::New(session)))),
            None => Err(missing_sentence(&[F_KEY])),
        }
    } else if typed.choice == CURRENT_KEY {
        match prior.as_ref().and_then(|v| v.key.as_ref()) {
            Some(k) => Ok((None, k.known.as_ref().map(|r| AskWith::Known(r.row_id)))),
            None => Err("Оберіть ключ касира.".to_string()),
        }
    } else {
        open_known(&st, s, &typed.choice, now)
            .await
            .map(|(k, row_id)| (Some(k), Some(AskWith::Known(row_id))))
    };
    let (chosen_key, ask_with) = match opened {
        Ok(x) => x,
        Err(m) => refuse!(&again(&m, retype), &[]),
    };

    let id = match id {
        Some(id) => {
            let stored = st.inner.drafts.with(&id, owner, now, move |c| {
                c.mode = Some(mode);
                if let Some(k) = chosen_key {
                    c.key = Some(k);
                }
                c.listed = None;
                c.register = None;
            });
            if stored.is_err() {
                return lost(&st, &sess).await;
            }
            id
        }
        None => st.inner.drafts.create(
            owner,
            now,
            Chosen {
                mode: Some(mode),
                key: chosen_key,
                listed: None,
                register: None,
            },
        ),
    };

    let listed = if manual {
        Listed::Manual
    } else {
        let with = match ask_with {
            Some(w) => Ok(w),
            None => match ask_with_draft(&st, &id, owner, now, &s.keys_dir) {
                Ok(w) => w,
                Err(Lost) => return lost(&st, &sess).await,
            },
        };
        match with {
            Ok(w) => listed_of(ask(&st, s, w).await),
            Err(m) => Listed::Failed(AskFailure::Forbidden(m)),
        }
    };
    if st
        .inner
        .drafts
        .with(&id, owner, now, |c| c.listed = Some(listed))
        .is_err()
    {
        return lost(&st, &sess).await;
    }
    to_step(2, &id)
}

// ───────────────────────────── 2. Каса ─────────────────────────────

/// The line of what the key's certificate says.
fn key_line(k: &KeyView) -> String {
    if k.shown.no_certificate {
        return "<p class=\"flow-key\">Ключ відкрито. Сертифіката в ньому немає — шлюз отримає його \
                в АЦСК, коли ви додасте касу (потрібен інтернет).</p>"
            .to_string();
    }
    let mut parts = vec![format!("<b>{}</b>", esc(&holder_words(&k.shown)))];
    if let Some(t) = &k.shown.tax_number {
        parts.push(format!(
            "податковий номер <span class=\"mono\">{}</span>",
            esc(t)
        ));
    }
    if let Some(to) = k.shown.valid_to {
        parts.push(format!("дійсний до {}", esc(&kyiv(to))));
    }
    format!("<p class=\"flow-key\">Ключ: {}</p>", parts.join(" · "))
}

/// The register fields typed on the second screen (or pre-filled).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ManualForm {
    fiscal_number: String,
    tax_number: String,
    vat_payer_inn: String,
    org_name: String,
    point_name: String,
    org_address: String,
}

impl ManualForm {
    /// A register typed before, else the tax number and the name the certificate gives.
    fn prefilled(view: &View) -> Self {
        if let Some(r) = view.register.as_ref().filter(|r| !r.from_dps) {
            return Self {
                fiscal_number: r.fiscal_number.clone(),
                tax_number: r.tax_number.clone(),
                vat_payer_inn: r.vat_payer_inn.clone(),
                org_name: r.org_name.clone(),
                point_name: r.point_name.clone(),
                org_address: r.org_address.clone(),
            };
        }
        let shown = view
            .key
            .as_ref()
            .map(|k| &k.shown)
            .filter(|s| !s.no_certificate);
        Self {
            tax_number: shown.and_then(|s| s.tax_number.clone()).unwrap_or_default(),
            org_name: shown.and_then(|s| s.holder.clone()).unwrap_or_default(),
            ..Self::default()
        }
    }

    fn typed(form: &HashMap<String, String>) -> Self {
        let field = |k: &str| {
            form.get(k)
                .map(|v| v.trim().to_string())
                .unwrap_or_default()
        };
        Self {
            fiscal_number: field(F_FN),
            tax_number: field(F_TAX),
            vat_payer_inn: field("vat_payer_inn"),
            org_name: field("org_name"),
            point_name: field("point_name"),
            org_address: field("org_address"),
        }
    }
}

fn place_of(r: &DpsRegister) -> String {
    let parts: Vec<&str> = [r.point_name.as_deref(), r.address.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        "точку не названо".to_string()
    } else {
        parts.join(" · ")
    }
}

fn register_name(r: &DpsRegister) -> String {
    r.name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(|n| format!(" · {}", esc(n)))
        .unwrap_or_default()
}

fn choice_row(r: &DpsRegister) -> String {
    format!(
        "<label class=\"flow-choice\"><input type=\"radio\" name=\"fn\" value=\"{f}\">\
         <span><b class=\"mono\">{f}</b>{name}<span class=\"small\">{place}</span>{flag}</span>\
         </label>",
        f = esc(&r.fiscal_number),
        name = register_name(r),
        place = esc(&place_of(r)),
        flag = if r.testing == Some(true) {
            format!(
                "<span class=\"small\">{}</span>",
                esc(dps_fill::TESTING_NOTE)
            )
        } else {
            String::new()
        },
    )
}

fn added_row(r: &DpsRegister) -> String {
    format!(
        "<div class=\"flow-choice off\"><span><b class=\"mono\">{}</b>{}<span class=\"small\">{} \
         · уже в цьому шлюзі</span></span></div>",
        esc(&r.fiscal_number),
        register_name(r),
        esc(&place_of(r)),
    )
}

/// Does `r` match the search (its fiscal number or address contains it, case aside)? An
/// empty search matches all.
fn matches_search(r: &DpsRegister, search: &str) -> bool {
    let q = search.trim().to_lowercase();
    q.is_empty()
        || r.fiscal_number.contains(&q)
        || r.address
            .as_deref()
            .is_some_and(|a| a.to_lowercase().contains(&q))
}

fn failure_html(sess: &Session, id: &str, f: &AskFailure) -> String {
    let (text, tone, retry) = match f {
        AskFailure::Forbidden(why) => (
            format!("Запитати ДПС з цим ключем не можна. {why}"),
            Tone::Warn,
            false,
        ),
        AskFailure::NoAnswer(why) => (format!("Дані з ДПС не завантажено. {why}"), Tone::Bad, true),
        AskFailure::NoRegisters(said) => (
            format!(
                "ДПС відповіла, що для цього ключа кас немає{}. Найчастіше це означає, що ключ \
                 касира ще не зареєстровано в податковій (форма № 5-ПРРО) або заяву ще не \
                 опрацьовано: \
                 дані в ДПС з'являються через 1–2 години після подання. Можна запитати ще раз \
                 пізніше або ввести дані каси вручну.",
                said.as_deref()
                    .map(|s| format!(" («{}»)", s.trim()))
                    .unwrap_or_default()
            ),
            Tone::Warn,
            true,
        ),
    };
    let mut out = notice(&text, tone);
    if retry {
        out.push_str(&format!(
            "<form method=\"post\" action=\"/nova-kasa/kasa/z-dps\" class=\"flow-inline\">{}\
             <button type=\"submit\" class=\"secondary\">Запитати ДПС ще раз</button></form>",
            hidden_fields(sess, id)
        ));
    }
    out
}

fn manual_html(
    hidden: &str,
    f: &ManualForm,
    refusal: Option<&str>,
    missing: &[&str],
    primary: bool,
) -> String {
    let (fn_c, fn_i) = mark(missing, F_FN);
    let (tn_c, tn_i) = mark(missing, F_TAX);
    let form = format!(
        "<form method=\"post\" action=\"/nova-kasa/kasa\" class=\"card flow-form\">{hidden}{heading}{note}\
         <div class=\"field{fn_c}\"><label for=\"nk-fn\">Фіскальний номер каси (10 цифр)</label>\
         <input id=\"nk-fn\" name=\"fn\" inputmode=\"numeric\" value=\"{fiscal}\"{fn_i}></div>\
         <div class=\"field{tn_c}\"><label for=\"nk-tn\">Податковий номер платника (РНОКПП або \
         ЄДРПОУ)</label>\
         <input id=\"nk-tn\" name=\"tax_number\" inputmode=\"numeric\" value=\"{tax}\"{tn_i}>\
         <div class=\"small\">Якщо сертифікат ключа називає податковий номер власника, його вже \
         підставлено — так для ФОП; для юридичної особи впишіть код ЄДРПОУ.</div></div>\
         <div class=\"field\"><label for=\"nk-org\">Назва платника</label>\
         <input id=\"nk-org\" name=\"org_name\" value=\"{org}\"></div>\
         <div class=\"field\"><label for=\"nk-vat\">ІПН платника ПДВ (12 цифр; порожньо — не \
         платник ПДВ)</label>\
         <input id=\"nk-vat\" name=\"vat_payer_inn\" inputmode=\"numeric\" value=\"{vat}\"></div>\
         <div class=\"field\"><label for=\"nk-pt\">Назва точки</label>\
         <input id=\"nk-pt\" name=\"point_name\" value=\"{point}\"></div>\
         <div class=\"field\"><label for=\"nk-adr\">Адреса точки</label>\
         <input id=\"nk-adr\" name=\"org_address\" value=\"{address}\"></div>\
         <div class=\"flow-actions\"><button type=\"submit\"{class}>Далі</button></div></form>",
        heading = if primary { "<h2>Дані каси</h2>" } else { "" },
        note = refusal.map(|m| notice(m, Tone::Bad)).unwrap_or_default(),
        fiscal = esc(&f.fiscal_number),
        tax = esc(&f.tax_number),
        org = esc(&f.org_name),
        vat = esc(&f.vat_payer_inn),
        point = esc(&f.point_name),
        address = esc(&f.org_address),
        class = if primary { "" } else { " class=\"secondary\"" },
    );
    if primary {
        form
    } else {
        format!(
            "<details class=\"flow-more\"{}><summary>Ввести дані каси вручну</summary>{form}\
             </details>",
            if refusal.is_some() { " open" } else { "" }
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn register_screen(
    sess: &Session,
    id: &str,
    view: &View,
    in_gateway: &[String],
    search: &str,
    top: Option<&str>,
    manual: Option<(&ManualForm, &str, &[&str])>,
) -> String {
    let mut out = head(2, Some(id), reachable(view));
    if let Some(k) = &view.key {
        out.push_str(&key_line(k));
    }
    if let Some(m) = top {
        out.push_str(&notice(m, Tone::Bad));
    }
    let hidden = hidden_fields(sess, id);
    let mut manual_primary = true;
    match view.listed.as_ref().unwrap_or(&Listed::Manual) {
        Listed::Registers(list) => {
            let (added, offered): (Vec<&DpsRegister>, Vec<&DpsRegister>) = list
                .iter()
                .filter(|r| !r.closed)
                .partition(|r| in_gateway.contains(&r.fiscal_number));
            if offered.is_empty() && added.is_empty() {
                out.push_str(&failure_html(sess, id, &AskFailure::NoRegisters(None)));
            } else {
                if offered.len() + added.len() > SEARCH_FROM_ROWS {
                    out.push_str(&format!(
                        "<form method=\"get\" action=\"/nova-kasa/kasa\" class=\"flow-search\">\
                         <input type=\"hidden\" name=\"d\" value=\"{}\"><div><label \
                         for=\"nk-q\">Пошук за номером або адресою</label><input id=\"nk-q\" \
                         name=\"q\" value=\"{}\"></div><button type=\"submit\" \
                         class=\"secondary\">Знайти</button></form>",
                        esc(id),
                        esc(search)
                    ));
                }
                if offered.is_empty() {
                    out.push_str(&notice(
                        "Усі відкриті каси цього ключа вже є в цьому шлюзі. Нову касу можна ввести \
                         вручну нижче.",
                        Tone::Info,
                    ));
                } else {
                    manual_primary = false;
                    let rows: String = offered
                        .iter()
                        .filter(|r| matches_search(r, search))
                        .map(|r| choice_row(r))
                        .collect();
                    let rows = if rows.is_empty() {
                        "<p class=\"empty\">За цим пошуком кас не знайдено.</p>".to_string()
                    } else {
                        format!("<div class=\"flow-choices\">{rows}</div>")
                    };
                    out.push_str(&format!(
                        "<form method=\"post\" action=\"/nova-kasa/kasa/obraty\" class=\"card \
                         flow-form\">{hidden}<h2>Каси цього ключа в ДПС</h2>{rows}\
                         <div class=\"flow-actions\"><button type=\"submit\">Далі</button></div>\
                         <p class=\"small\">Це довідник фіскального сервера ДПС. Коли ви оберете \
                         касу, шлюз запитає його ще раз.</p></form>"
                    ));
                }
                let added_rows: String = added
                    .iter()
                    .filter(|r| matches_search(r, search))
                    .map(|r| added_row(r))
                    .collect();
                if !added_rows.is_empty() {
                    out.push_str(&format!(
                        "<div class=\"card\"><h3>Вже додані</h3><div \
                         class=\"flow-choices\">{added_rows}</div></div>"
                    ));
                }
            }
        }
        Listed::Failed(f) => out.push_str(&failure_html(sess, id, f)),
        Listed::Manual => {}
    }
    let prefill = ManualForm::prefilled(view);
    let (form, refusal, missing) = match manual {
        Some((f, r, m)) => (f, Some(r), m),
        None => (&prefill, None, &[][..]),
    };
    out.push_str(&manual_html(
        &hidden,
        form,
        refusal,
        missing,
        manual_primary,
    ));
    out
}

#[allow(clippy::too_many_arguments)]
async fn register_response(
    st: &AdminUiState,
    sess: &Session,
    id: &str,
    view: &View,
    search: &str,
    top: Option<&str>,
    manual: Option<(&ManualForm, &str, &[&str])>,
    status: StatusCode,
) -> Response {
    let in_gateway: Vec<String> = match fiscal_number_config::list_all(&st.inner.main).await {
        Ok(rows) => rows.into_iter().map(|r| r.fiscal_number).collect(),
        Err(e) => return internal_error("fiscal_number_config", &e),
    };
    let body = register_screen(sess, id, view, &in_gateway, search, top, manual);
    flow_page(st, sess, "Нова каса — каса", &body, status).await
}

/// `GET /nova-kasa/kasa?d=…[&q=…]`.
pub(super) async fn register_page(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    let Some(id) = draft_id(q.get("d").map(String::as_str)) else {
        return Redirect::to("/nova-kasa").into_response();
    };
    let view = match load(&st, &sess, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if reachable(&view) < 2 {
        return to_step(reachable(&view), &id);
    }
    let search = q.get("q").map(String::as_str).unwrap_or_default();
    register_response(&st, &sess, &id, &view, search, None, None, StatusCode::OK).await
}

/// A POST of the second or third screen: the session, its token, the settings, the draft.
async fn posted<'a>(
    st: &'a AdminUiState,
    headers: &HeaderMap,
    form: &HashMap<String, String>,
) -> Result<(Session, &'a AdminSettings, String, View), Response> {
    let (sess, s) = post_guard(st, headers, form.get("csrf").map(String::as_str)).await?;
    let Some(id) = draft_id(form.get("d").map(String::as_str)) else {
        return Err(lost(st, &sess).await);
    };
    let view = load(st, &sess, &id).await?;
    Ok((sess, s, id, view))
}

/// `POST /nova-kasa/kasa/z-dps` — ask the tax service again.
pub(super) async fn ask_again_post(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    let (sess, s, id, view) = match posted(&st, &headers, &form).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    if reachable(&view) < 2 {
        return to_step(reachable(&view), &id);
    }
    let owner = Owner::of(&sess);
    let now = now(&st);
    let listed = match ask_with_draft(&st, &id, owner, now, &s.keys_dir) {
        Err(Lost) => return lost(&st, &sess).await,
        Ok(Err(m)) => Listed::Failed(AskFailure::Forbidden(m)),
        Ok(Ok(w)) => listed_of(ask(&st, s, w).await),
    };
    if st
        .inner
        .drafts
        .with(&id, owner, now, |c| c.listed = Some(listed))
        .is_err()
    {
        return lost(&st, &sess).await;
    }
    to_step(2, &id)
}

/// `POST /nova-kasa/kasa/obraty` — one of the listed registers: asked again (what the browser
/// sends back is not the tax service's word), then kept in the draft.
pub(super) async fn pick_post(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    let (sess, s, id, view) = match posted(&st, &headers, &form).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    if reachable(&view) < 2 {
        return to_step(reachable(&view), &id);
    }
    let owner = Owner::of(&sess);
    let now = now(&st);
    let fiscal_number = form
        .get(F_FN)
        .map(|f| f.trim().to_string())
        .unwrap_or_default();
    let picked: Result<ChosenRegister, String> = async {
        if fiscal_number.is_empty() {
            return Err("Оберіть касу зі списку — або введіть її дані вручну.".to_string());
        }
        let with = match ask_with_draft(&st, &id, owner, now, &s.keys_dir) {
            Ok(w) => w?,
            Err(Lost) => return Err(LOST.to_string()),
        };
        let list = ask(&st, s, with).await.map_err(|f| match f {
            AskFailure::Forbidden(m) | AskFailure::NoAnswer(m) => m,
            AskFailure::NoRegisters(_) => {
                "ДПС тепер не називає жодної каси для цього ключа.".to_string()
            }
        })?;
        let register = list
            .into_iter()
            .find(|r| r.fiscal_number == fiscal_number)
            .ok_or_else(|| format!("Каси {fiscal_number} немає серед кас цього ключа в ДПС."))?;
        if register.closed {
            return Err(format!("Каса {fiscal_number} у ДПС закрита."));
        }
        if in_gateway(&st, &fiscal_number).await? {
            return Err(format!("Каса {fiscal_number} уже є в шлюзі."));
        }
        Ok(ChosenRegister::picked(register))
    }
    .await;
    match picked {
        Ok(register) => {
            if st
                .inner
                .drafts
                .with(&id, owner, now, |c| c.register = Some(register))
                .is_err()
            {
                return lost(&st, &sess).await;
            }
            to_step(3, &id)
        }
        Err(m) => {
            register_response(
                &st,
                &sess,
                &id,
                &view,
                "",
                Some(m.as_str()),
                None,
                StatusCode::BAD_REQUEST,
            )
            .await
        }
    }
}

/// Ten digits — `add-fn`'s own rule, said on this screen already.
fn is_fiscal_number(v: &str) -> bool {
    v.len() == 10 && v.bytes().all(|b| b.is_ascii_digit())
}

/// `POST /nova-kasa/kasa` — the register typed in.
pub(super) async fn manual_post(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    let (sess, _s, id, view) = match posted(&st, &headers, &form).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    if reachable(&view) < 2 {
        return to_step(reachable(&view), &id);
    }
    let typed = ManualForm::typed(&form);
    let mut missing = Vec::new();
    if typed.fiscal_number.is_empty() {
        missing.push(F_FN);
    }
    if typed.tax_number.is_empty() {
        missing.push(F_TAX);
    }
    let refusal: Option<(String, Vec<&str>)> = if !missing.is_empty() {
        Some((missing_sentence(&missing), missing))
    } else if !is_fiscal_number(&typed.fiscal_number) {
        Some(("Фіскальний номер — рівно 10 цифр.".to_string(), vec![F_FN]))
    } else {
        match in_gateway(&st, &typed.fiscal_number).await {
            Ok(true) => Some((
                format!("Каса {} уже є в шлюзі.", typed.fiscal_number),
                vec![F_FN],
            )),
            // The rule `add_fn_by` refuses by at the last step, said where the fields are.
            Ok(false) => cfg::check_register_header(&HeaderValues {
                org_name: Some(&typed.org_name),
                point_name: Some(&typed.point_name),
                address: Some(&typed.org_address),
                tax_number: &typed.tax_number,
                vat_number: Some(typed.vat_payer_inn.as_str()).filter(|v| !v.is_empty()),
            })
            .err()
            .map(|e| (cfg_error_text(&e), Vec::new())),
            Err(m) => Some((m, Vec::new())),
        }
    };
    if let Some((m, fields)) = refusal {
        return register_response(
            &st,
            &sess,
            &id,
            &view,
            "",
            None,
            Some((&typed, m.as_str(), fields.as_slice())),
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    let register = ChosenRegister {
        fiscal_number: typed.fiscal_number,
        tax_number: typed.tax_number,
        vat_payer_inn: typed.vat_payer_inn,
        org_name: typed.org_name,
        point_name: typed.point_name,
        org_address: typed.org_address,
        from_dps: false,
        dps_testing: None,
    };
    if st
        .inner
        .drafts
        .with(&id, Owner::of(&sess), now(&st), |c| {
            c.register = Some(register)
        })
        .is_err()
    {
        return lost(&st, &sess).await;
    }
    to_step(3, &id)
}

// ───────────────────────────── 3. Перевірка ─────────────────────────────

/// What the review's form had (put back after a refusal).
#[derive(Clone, Debug, Default)]
struct ReviewForm {
    mode: Option<FiscalMode>,
    cashier_name: String,
    cashier_inn: String,
    offline: bool,
    min: String,
    max: String,
    port: String,
}

impl ReviewForm {
    fn typed(form: &HashMap<String, String>) -> Self {
        let field = |k: &str| {
            form.get(k)
                .map(|v| v.trim().to_string())
                .unwrap_or_default()
        };
        Self {
            mode: form
                .get(F_MODE)
                .and_then(|m| FiscalMode::from_sql_str(m.trim())),
            cashier_name: field(F_NAME),
            cashier_inn: field(F_INN),
            offline: form.contains_key("offline_enabled"),
            min: field("min_offline_codes"),
            max: field("max_offline_codes"),
            port: field("listener_port"),
        }
    }
}

fn dash(v: &str) -> String {
    if v.trim().is_empty() {
        "—".to_string()
    } else {
        esc(v)
    }
}

/// The cashier's tax number as the key gives it: a known cashier's, else the certificate's.
fn key_tax_number(k: &KeyView) -> Option<String> {
    match &k.known {
        Some(r) => Some(r.operator_id.clone()),
        None => k.shown.tax_number.clone(),
    }
}

/// The tax service's directory marks the picked register otherwise than the mode chosen on the
/// first screen (its `Testing` flag says test and «фіскальна» was chosen, or the reverse). No
/// flag, or a register typed in — nothing to disagree with.
fn flag_disagrees(reg: &ChosenRegister, chosen: Option<FiscalMode>) -> bool {
    reg.preselected_mode()
        .is_some_and(|flagged| Some(flagged) != chosen)
}

/// The mode a review adds the register in: the one chosen on the first screen — or, where the
/// tax service's flag disagrees with it, the one chosen again on the review.
fn review_mode(view: &View, reg: &ChosenRegister, typed: &ReviewForm) -> Option<FiscalMode> {
    if flag_disagrees(reg, view.mode) {
        typed.mode
    } else {
        view.mode
    }
}

#[allow(clippy::too_many_arguments)]
fn review_screen(
    sess: &Session,
    id: &str,
    view: &View,
    key: &KeyView,
    reg: &ChosenRegister,
    typed: Option<&ReviewForm>,
    refusal: Option<&str>,
    missing: &[&str],
    servers: &Servers,
    codes: &auto_replenish::Settings,
    now: DateTime<Utc>,
) -> String {
    let mut out = head(3, Some(id), reachable(view));
    if let Some(m) = refusal {
        out.push_str(&notice(m, Tone::Bad));
    }
    // The mode is asked once (first screen) — unless the tax service marks the register otherwise:
    // then it is asked again here, the radios pre-selected by the tax service's flag.
    let disagree = flag_disagrees(reg, view.mode);
    let mode_dl = match (disagree, view.mode) {
        (false, Some(mode)) => format!(
            "<dt>Режим</dt><dd>{} <a href=\"/nova-kasa/klyuch?d={}\">Змінити</a></dd>",
            esc(&servers.words(mode)),
            esc(id)
        ),
        _ => String::new(),
    };
    let mode_block = if disagree {
        let flagged = if reg.dps_testing == Some(true) {
            "тестову (Testing)"
        } else {
            "фіскальну"
        };
        let chosen = match view.mode {
            Some(FiscalMode::Test) => "тестова",
            _ => "фіскальна",
        };
        let selected = match typed {
            Some(t) => t.mode,
            None => reg.preselected_mode(),
        };
        format!(
            "{}{}",
            notice(
                &format!(
                    "ДПС позначає касу {} як {flagged}, а на першому кроці обрано режим «{chosen}». \
                     Оберіть режим ще раз — шлюз не додасть касу в режимі, який розходиться з ДПС, \
                     без вашого вибору.",
                    reg.fiscal_number
                ),
                Tone::Warn
            ),
            servers.radios(selected, missing)
        )
    } else {
        String::new()
    };
    let vat = if reg.vat_payer_inn.trim().is_empty() {
        "не платник ПДВ".to_string()
    } else {
        format!(
            "ІПН платника ПДВ <span class=\"mono\">{}</span>",
            esc(&reg.vat_payer_inn)
        )
    };
    out.push_str(&format!(
        "<div class=\"card\"><h2>Каса</h2><dl>\
         <dt>Фіскальний номер</dt><dd class=\"mono\">{f}</dd>\
         <dt>Платник</dt><dd>{org}<div class=\"small\">податковий номер <span \
         class=\"mono\">{tax}</span> · {vat}</div></dd>\
         <dt>Точка</dt><dd>{point}</dd><dt>Адреса</dt><dd>{address}</dd>\
         <dt>Дані каси</dt><dd>{source}</dd>{mode_dl}</dl>\
         <p class=\"small\"><a href=\"/nova-kasa/kasa?d={d}\">Змінити касу</a></p></div>",
        f = esc(&reg.fiscal_number),
        org = dash(&reg.org_name),
        tax = dash(&reg.tax_number),
        point = dash(&reg.point_name),
        address = dash(&reg.org_address),
        source = if reg.from_dps {
            "з довідника ДПС"
        } else {
            "введено вручну"
        },
        d = esc(id),
    ));
    let name = match typed {
        Some(t) => t.cashier_name.clone(),
        None => key
            .known
            .as_ref()
            .map(|k| k.name.clone())
            .or_else(|| key.shown.holder.clone())
            .unwrap_or_default(),
    };
    let key_dd = if key.shown.no_certificate {
        "<dd>сертифікат буде отримано в АЦСК під час додавання</dd>".to_string()
    } else {
        format!(
            "<dd><div>{}</div>{}</dd>",
            esc(&holder_words(&key.shown)),
            key_badge(key.shown.valid_to, now)
        )
    };
    let (inn_dl, inn_input) = match key_tax_number(key) {
        Some(t) => (
            format!(
                "<dt>Податковий номер касира</dt><dd class=\"mono\">{}</dd>",
                esc(&t)
            ),
            String::new(),
        ),
        None => {
            let (c, i) = mark(missing, F_INN);
            (
                String::new(),
                format!(
                    "<div class=\"field{c}\"><label for=\"nk-inn\">Податковий номер касира \
                     (РНОКПП)</label><input id=\"nk-inn\" name=\"cashier_inn\" \
                     inputmode=\"numeric\" value=\"{}\"{i}><div class=\"small\">Сертифікат ключа \
                     його не називає — впишіть номер власника ключа.</div></div>",
                    esc(typed.map(|t| t.cashier_inn.as_str()).unwrap_or_default())
                ),
            )
        }
    };
    let (name_c, name_i) = mark(missing, F_NAME);
    let offline = typed.is_none_or(|t| t.offline);
    let (min, max) = typed
        .map(|t| (t.min.clone(), t.max.clone()))
        .unwrap_or_else(|| {
            let shown = auto_replenish::codes_in_force(codes, 0, 0);
            (shown.min.to_string(), shown.batch.to_string())
        });
    out.push_str(&format!(
        "<form method=\"post\" action=\"/nova-kasa/perevirka\" class=\"card flow-form\">{hidden}\
         {mode_block}\
         <h2>Касир</h2><dl><dt>Ключ</dt>{key_dd}{inn_dl}</dl>\
         <div class=\"field{name_c}\"><label for=\"nk-name\">Ім'я касира — так його показуватиме \
         адмінка</label><input id=\"nk-name\" name=\"cashier_name\" value=\"{name}\"{name_i}></div>\
         {inn_input}\
         <details class=\"flow-more\"><summary>Додатково</summary><div class=\"flow-form\">\
         <label><input type=\"checkbox\" name=\"offline_enabled\" value=\"1\"{off}> Каса може \
         працювати офлайн</label>\
         <div class=\"field\"><label for=\"nk-min\">Мінімум вільних офлайн-кодів</label>\
         <input id=\"nk-min\" name=\"min_offline_codes\" inputmode=\"numeric\" value=\"{min}\">\
         </div>\
         <div class=\"field\"><label for=\"nk-max\">Скільки кодів просити</label>\
         <input id=\"nk-max\" name=\"max_offline_codes\" inputmode=\"numeric\" value=\"{max}\">\
         <div class=\"small\">{hint}</div></div>\
         <div class=\"field\"><label for=\"nk-port\">{LISTENER_PORT_LABEL}</label>\
         <input id=\"nk-port\" name=\"listener_port\" inputmode=\"numeric\" value=\"{port}\">\
         </div></div></details>\
         <div class=\"flow-actions\"><button type=\"submit\">Додати касу</button></div></form>",
        hidden = hidden_fields(sess, id),
        name = esc(&name),
        off = checked(offline),
        min = esc(&min),
        max = esc(&max),
        hint = codes_hint(codes),
        port = esc(typed.map_or("", |t| t.port.as_str())),
    ));
    out
}

const TITLE_REVIEW: &str = "Нова каса — перевірка";

/// `GET /nova-kasa/perevirka?d=…`.
pub(super) async fn review_page(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    let Some(id) = draft_id(q.get("d").map(String::as_str)) else {
        return Redirect::to("/nova-kasa").into_response();
    };
    let view = match load(&st, &sess, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (Some(key), Some(reg), 3) = (view.key.as_ref(), view.register.as_ref(), reachable(&view))
    else {
        return to_step(reachable(&view), &id);
    };
    let Some(s) = st.inner.settings.as_ref() else {
        return Redirect::to("/nova-kasa").into_response();
    };
    let body = review_screen(
        &sess,
        &id,
        &view,
        key,
        reg,
        None,
        None,
        &[],
        &Servers::of(s),
        &s.config.offline.auto_replenish(),
        now(&st),
    );
    flow_page(&st, &sess, TITLE_REVIEW, &body, StatusCode::OK).await
}

/// `POST /nova-kasa/perevirka` — «Додати касу»: the register by `add-fn`'s function, then its
/// cashier by `add-operator`'s.
pub(super) async fn add_post(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Form(form): FormMap,
) -> Response {
    let (sess, s) = match post_guard(&st, &headers, form.get("csrf").map(String::as_str)).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let owner = Owner::of(&sess);
    let now = now(&st);
    let Some(id) = draft_id(form.get("d").map(String::as_str)) else {
        return lost(&st, &sess).await;
    };
    // Out of the store while the register is added: dropped on completion, put back when
    // nothing was added.
    let taken = match st.inner.drafts.take(&id, owner, now) {
        Ok(t) => t,
        Err(Lost) => return lost(&st, &sess).await,
    };
    let view = taken.chosen.view();
    let reach = reachable(&view);
    let (Some(key), Some(reg), 3) = (view.key.clone(), view.register.clone(), reach) else {
        st.inner.drafts.put_back(taken);
        return to_step(reach, &id);
    };
    let typed = ReviewForm::typed(&form);
    let servers = Servers::of(s);
    let codes = s.config.offline.auto_replenish();
    macro_rules! refuse {
        ($m:expr, $missing:expr) => {{
            let m: &str = $m;
            st.inner.drafts.put_back(taken);
            let body = review_screen(
                &sess,
                &id,
                &view,
                &key,
                &reg,
                Some(&typed),
                Some(m),
                $missing,
                &servers,
                &codes,
                now,
            );
            return flow_page(&st, &sess, TITLE_REVIEW, &body, StatusCode::BAD_REQUEST).await;
        }};
    }

    // What must be there — said before anything is added. The mode is the first screen's,
    // unless the tax service's flag disagreed with it and the review asked for it again (a
    // mode posted otherwise is not read).
    let mode = review_mode(&view, &reg, &typed);
    let cashier_inn = key_tax_number(&key).unwrap_or_else(|| typed.cashier_inn.clone());
    let mut missing = Vec::new();
    if mode.is_none() {
        missing.push(F_MODE);
    }
    if typed.cashier_name.is_empty() {
        missing.push(F_NAME);
    }
    if cashier_inn.is_empty() {
        missing.push(F_INN);
    }
    if !missing.is_empty() {
        refuse!(&missing_sentence(&missing), &missing);
    }
    if let Some(why) = mode.and_then(|m| servers.refusal(m)) {
        let why = why.to_string();
        refuse!(&why, &[F_MODE]);
    }
    let get = |k: &str| form.get(k).map(String::as_str);
    let min = match forms::int(get("min_offline_codes"), "Мінімум вільних офлайн-кодів")
    {
        Ok(v) => v.unwrap_or(0),
        Err(m) => refuse!(&m, &[]),
    };
    let max = match forms::int(get("max_offline_codes"), "Скільки кодів просити")
    {
        Ok(v) => v.unwrap_or(0),
        Err(m) => refuse!(&m, &[]),
    };
    let (min, max) = stored_codes(&codes, min, max);
    let port = match listener_port(&form) {
        Ok(v) => v,
        Err(m) => refuse!(&m, &[]),
    };
    let text = |v: &str| Some(v.trim().to_string()).filter(|v| !v.is_empty());
    let args = AddFnArgs {
        fiscal_number: reg.fiscal_number.clone(),
        tax_number: reg.tax_number.clone(),
        fiscal_mode: mode.map(|m| m.as_str().to_string()).unwrap_or_default(),
        vat_payer_inn: text(&reg.vat_payer_inn),
        org_name: text(&reg.org_name),
        point_name: text(&reg.point_name),
        org_address: text(&reg.org_address),
        no_offline: !typed.offline,
        national_check: false,
        tsp: false,
        min_offline_codes: min,
        max_offline_codes: max,
    };
    let new = match args.into_new_fn_config() {
        Ok(n) => n,
        Err(e) => refuse!(&cfg_error_text(&e), &[]),
    };
    // A register picked from the tax service's list may have no name or address there.
    if let Err(e) = cfg::check_register_header(&HeaderValues::from(&new)) {
        let how = " Поверніться до кроку «Каса» і введіть дані каси вручну.";
        refuse!(&format!("{}{how}", cfg_error_text(&e)), &[]);
    }

    // A known key's file and stored password, looked up again — before anything is added.
    let known: Option<(String, Zeroizing<Vec<u8>>)> = match &key.known {
        None => None,
        Some(k) => {
            let keys = match dps_fill::known_keys(&st.inner.secure).await {
                Ok(keys) => keys,
                Err(e) => {
                    st.inner.drafts.put_back(taken);
                    return internal_error("operators", &e);
                }
            };
            let Some(found) = keys.into_iter().find(|x| x.id == k.row_id) else {
                refuse!("Цього ключа в шлюзі вже немає — оберіть ключ ще раз.", &[])
            };
            match Coding::decode(&found.key_pass_enc) {
                Ok(password) => Some((found.key_path, password)),
                Err(_) => refuse!(
                    "Ключ касира не відкрився — подробиці в журналі служби. Оберіть ключ ще раз.",
                    &[]
                ),
            }
        }
    };

    // The writing part runs as a task of its own, which this request only waits for: a request
    // dropped half-way (the browser gone) must not stop it between the register and its
    // cashier, nor between the cashier and his key file.
    let mode = new.fiscal_mode;
    let writing = tokio::spawn(add_register_and_cashier(
        st.clone(),
        taken,
        new,
        port,
        known,
        (cashier_inn.clone(), typed.cashier_name.clone()),
        now,
    ));
    match writing.await {
        Ok(Finished::Refused(m)) => {
            // Nothing added; the task has put the draft back.
            let body = review_screen(
                &sess,
                &id,
                &view,
                &key,
                &reg,
                Some(&typed),
                Some(&m),
                &[],
                &servers,
                &codes,
                now,
            );
            flow_page(&st, &sess, TITLE_REVIEW, &body, StatusCode::BAD_REQUEST).await
        }
        Ok(Finished::Added {
            listener,
            stored,
            result,
        }) => {
            let added = Added {
                register: &reg,
                mode,
                cashier_name: &typed.cashier_name,
                cashier_inn: &cashier_inn,
                stored,
                listener: &listener,
            };
            added_page(&st, &sess, s, &added, &result, now).await
        }
        Err(e) => internal_error("«Додати касу»", &e),
    }
}

/// What the writing part of «Додати касу» came to.
enum Finished {
    /// Nothing added — the draft is back in the store; why, in words.
    Refused(String),
    /// The register is added; what became of its listener and its cashier.
    Added {
        listener: cfg::AddedListener,
        stored: bool,
        result: Result<RegisteredKey, RegisterOperatorError>,
    },
}

/// The writing part of «Додати касу», a task of its own ([`add_post`] waits for it): the
/// settings lock, held to the end; the uploaded key saved into the keys folder; the register
/// added; the cashier registered; the key file kept, or taken out again. A dropped request does
/// not cut it off. Refused before the register is added: the draft goes back to the store; once
/// it is added, the draft is done with (wiped when dropped).
async fn add_register_and_cashier(
    st: AdminUiState,
    mut taken: Taken,
    new: fiscal_number_config::NewFnConfig,
    port: Option<u16>,
    known: Option<(String, Zeroizing<Vec<u8>>)>,
    (cashier_inn, cashier_name): (String, String),
    now: DateTime<Utc>,
) -> Finished {
    macro_rules! refused {
        ($m:expr) => {{
            let m: String = $m;
            st.inner.drafts.put_back(taken);
            return Finished::Refused(m);
        }};
    }
    let Some(s) = st.inner.settings.as_ref() else {
        refused!("Налаштування шлюзу недоступні.".to_string())
    };
    let changing = match begin_change(&st, s).await {
        Ok(c) => c,
        Err(m) => refused!(m),
    };
    // An uploaded key goes into the keys folder first: refused there, nothing is added. From
    // here until the cashier is registered the file is removed again on every way out — a
    // refusal, an error, or a panic ([`SavedUpload`]).
    let saving = taken
        .chosen
        .upload()
        .map(|(name, data)| save_upload(&s.keys_dir, name, data));
    let saved: Option<SavedUpload> = match saving {
        None => None,
        Some(Ok(path)) => Some(SavedUpload::new(path)),
        Some(Err(m)) => {
            drop(changing);
            refused!(m)
        }
    };
    let key_path = match (&saved, &known) {
        (Some(upload), _) => upload.path.display().to_string(),
        (None, Some((p, _))) => p.clone(),
        (None, None) => {
            drop(changing);
            refused!("Ключ не обрано — поверніться до кроку «Ключ».".to_string())
        }
    };
    // The shared function refuses a register whose mode does not match the kind of the
    // configured tax service address (the service would not start with it); the first screen
    // already refuses that mode, this is the same rule at the point of writing.
    let added = cfg::add_fn_with_listener_by(
        &s.config,
        &st.inner.main,
        &st.inner.secure,
        &new,
        port,
        Some(AUDIT_ACTOR),
        st.inner.page_listeners.as_ref(),
    )
    .await;
    let listener = match added {
        Ok(listener) => listener,
        Err(e) => {
            drop(saved);
            drop(changing);
            refused!(cfg_error_text(&e));
        }
    };

    // The register is in the gateway: the draft is done with (wiped when dropped).
    let password = match (known, taken.chosen.take_password()) {
        (Some((_, p)), _) | (None, Some(p)) => p,
        (None, None) => Zeroizing::new(Vec::new()),
    };
    drop(taken);
    let stored = saved.is_some();
    let result = register_operator(
        &st.inner.main,
        &st.inner.secure,
        s.provider.as_ref(),
        s.loader.as_ref(),
        AddOperatorInput {
            operator_id: cashier_inn,
            name: cashier_name,
            key_path,
            fiscal_number: new.fiscal_number.clone(),
            password,
        },
        now,
        Some(AUDIT_ACTOR),
    )
    .await;
    // Registered: the key file stays. Refused: dropped here, the guard takes it out again.
    if let (Ok(_), Some(upload)) = (&result, saved) {
        upload.keep();
    }
    drop(changing);
    Finished::Added {
        listener,
        stored,
        result,
    }
}

/// A key file «Додати касу» has just written into the keys folder. Until [`Self::keep`] it is
/// removed again when dropped — on a refusal, an error, or the request itself dropped half-way
/// (the browser gone while the CA is asked) — together with a certificate `register_operator`
/// may have fetched and saved beside it (one that was not there when the key was written).
struct SavedUpload {
    path: PathBuf,
    cer: Option<PathBuf>,
    keep: bool,
}

impl SavedUpload {
    fn new(path: PathBuf) -> Self {
        let cer = key_file::certificate_path(&path).filter(|c| !c.exists());
        Self {
            path,
            cer,
            keep: false,
        }
    }

    /// The cashier is registered: the file (and a certificate fetched beside it) stays.
    fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for SavedUpload {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
            if let Some(cer) = &self.cer {
                let _ = std::fs::remove_file(cer);
            }
        }
    }
}

struct Added<'a> {
    register: &'a ChosenRegister,
    mode: FiscalMode,
    cashier_name: &'a str,
    cashier_inn: &'a str,
    stored: bool,
    listener: &'a cfg::AddedListener,
}

/// What «Додати касу» did: the register added — with its cashier, or with the cashier refused
/// and said so.
async fn added_page(
    st: &AdminUiState,
    sess: &Session,
    s: &AdminSettings,
    a: &Added<'_>,
    result: &Result<RegisteredKey, RegisterOperatorError>,
    now: DateTime<Utc>,
) -> Response {
    let fiscal_number = a.register.fiscal_number.as_str();
    let f = esc(fiscal_number);
    let mut top = notice(&format!("Касу {fiscal_number} додано."), Tone::Ok);
    top.push_str(&listener_not_made(a.listener));
    for warning in dps_fill::add_warnings(&a.register.warning_fields(), fiscal_number, a.mode) {
        top.push_str(&notice(&warning, Tone::Warn));
    }
    let register_dl = format!(
        "<dt>Каса</dt><dd class=\"mono\">{f}</dd><dt>Режим</dt><dd>{}</dd>\
         <dt>Платник</dt><dd>{}</dd><dt>Точка</dt><dd>{}</dd>",
        esc(&Servers::of(s).words(a.mode)),
        dash(&a.register.org_name),
        dash(&a.register.point_name)
    );
    let (title, card, next) = match result {
        Ok(key) => {
            let fetched = if key.fetched_certificate.is_some() {
                "<p>Сертифіката у файлі ключа не було — його отримано в АЦСК і збережено поруч із \
                 ключем.</p>"
            } else {
                ""
            };
            let stored = if a.stored {
                "<p>Файл ключа збережено в теці ключів шлюзу.</p>"
            } else {
                ""
            };
            (
                "Касу додано",
                format!(
                    "<dl>{register_dl}<dt>Касир</dt><dd>{}<div class=\"small mono\">РНОКПП {}</div>\
                     </dd><dt>Ключ</dt><dd>{}</dd></dl>{fetched}{stored}\
                     <p>Шлюз підхопить касу і касира сам за кілька секунд — без перезапуску.</p>",
                    esc(a.cashier_name),
                    esc(a.cashier_inn),
                    key_badge(key.valid_to, now)
                ),
                format!(
                    "<p class=\"pager\"><a href=\"/kasa/{f}\">До каси →</a>\
                     <a href=\"/kasa/{f}/kasyr\">Касири та ключі →</a>\
                     <a href=\"/kasa/{f}/obsluhovuvannia\">Прийняти касу з ДПС →</a></p>\
                     <p class=\"small\">«Прийняти касу з ДПС» (сторінка «Обслуговування») — для каси, \
                     яка вже працювала в іншій програмі: шлюз продовжить її ланцюжок документів від \
                     останнього документа в ДПС.</p>"
                ),
            )
        }
        Err(e) => {
            let why = match e {
                RegisterOperatorError::Key(refusal) => key_refusal_text(refusal),
                RegisterOperatorError::Admin(admin) => admin_error_text(admin),
            };
            top.push_str(&notice(&format!("Касира не додано: {why}"), Tone::Bad));
            (
                "Касу додано, касира — ні",
                format!(
                    "<dl>{register_dl}</dl><p><b>Каса не зможе підписувати документи, доки в неї \
                     немає касира з ключем.</b> Додайте касира на сторінці «Касири та ключі» цієї \
                     каси.</p>"
                ),
                format!(
                    "<p class=\"pager\"><a href=\"/kasa/{f}/kasyr\">Додати касира →</a>\
                     <a href=\"/kasa/{f}\">До каси →</a></p>"
                ),
            )
        }
    };
    let body = format!(
        "<h1>{title}</h1>{top}<div class=\"card\">{card}{}</div><h2>Що далі</h2>{next}",
        listener_note(st, s, fiscal_number).await
    );
    flow_page(st, sess, title, &body, StatusCode::OK).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap()
    }

    /// A clock the test sets (to the millisecond).
    struct At(std::sync::Mutex<DateTime<Utc>>);

    impl At {
        fn set(&self, t: DateTime<Utc>) {
            *self.0.lock().unwrap() = t;
        }
    }

    impl Clock for At {
        fn now_utc(&self) -> DateTime<Utc> {
            *self.0.lock().unwrap()
        }
    }

    /// A store whose clock reads `t` until set otherwise.
    fn store_at(t: DateTime<Utc>) -> (Arc<Drafts>, Arc<At>) {
        let clock = Arc::new(At(std::sync::Mutex::new(t)));
        (Arc::new(Drafts::new(clock.clone())), clock)
    }

    fn store() -> Arc<Drafts> {
        store_at(t0()).0
    }

    /// Waits until the timer has wiped every draft: as long as it takes on a busy machine, ten
    /// seconds at most. A fixed sleep of 400 ms was too short there: it reddened an unmutated
    /// baseline of the mutation gate (2026-12-25).
    async fn the_timer_has_wiped(s: &Drafts) {
        let until = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while s.count() != 0 && tokio::time::Instant::now() < until {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    const A: Owner = Owner([1; 32]);
    const B: Owner = Owner([2; 32]);

    /// A draft lives exactly [`DRAFT_LIFETIME_MINUTES`]: still there at the last second, gone
    /// one second later — and gone it stays.
    #[test]
    fn a_draft_lives_fifteen_minutes_to_the_second() {
        let s = store();
        let id = s.create(A, t0(), Chosen::default());
        let edge = t0() + Duration::minutes(DRAFT_LIFETIME_MINUTES);
        assert_eq!(s.with(&id, A, edge, |_| ()), Ok(()));
        assert_eq!(
            s.with(&id, A, edge + Duration::seconds(1), |_| ()),
            Err(Lost)
        );
        assert_eq!(
            s.with(&id, A, t0(), |_| ()),
            Err(Lost),
            "dropped, not hidden"
        );
        assert!(alive(t0(), edge) && !alive(t0(), edge + Duration::seconds(1)));
    }

    /// Only the session that started a draft can use it; another session's attempt changes
    /// nothing and does not drop it.
    #[test]
    fn a_draft_is_its_sessions_only() {
        let s = store();
        let id = s.create(A, t0(), Chosen::default());
        assert_eq!(
            s.with(&id, B, t0(), |c| c.mode = Some(FiscalMode::Prod)),
            Err(Lost)
        );
        assert!(s.take(&id, B, t0()).is_err());
        assert_eq!(s.with(&id, A, t0(), |c| c.mode), Ok(None));
        assert_eq!(s.with("0".repeat(64).as_str(), A, t0(), |_| ()), Err(Lost));
    }

    /// At most [`MAX_DRAFTS`] at once: the next one drops the OLDEST, and only it.
    #[test]
    fn the_oldest_draft_gives_way() {
        let s = store();
        let ids: Vec<String> = (0..MAX_DRAFTS)
            .map(|i| {
                s.create(
                    A,
                    t0() + Duration::seconds(i64::try_from(i).unwrap()),
                    Chosen::default(),
                )
            })
            .collect();
        assert_eq!(s.ids(), ids, "exactly the cap: all kept");
        let later = t0() + Duration::seconds(60);
        let newest = s.create(B, later, Chosen::default());
        let mut expect = ids[1..].to_vec();
        expect.push(newest);
        assert_eq!(s.ids(), expect);
    }

    /// Sign-out drops that session's drafts — the other sessions' stay.
    #[test]
    fn forgetting_an_owner_drops_only_its_drafts() {
        let s = store();
        let a = s.create(A, t0(), Chosen::default());
        let b = s.create(B, t0(), Chosen::default());
        s.forget_owner(A);
        assert_eq!(s.ids(), vec![b.clone()]);
        assert!(s.with(&a, A, t0(), |_| ()).is_err());
        assert!(s.with(&b, B, t0(), |_| ()).is_ok());
    }

    /// A draft taken out is gone from the store; put back, it is there again in its place — but
    /// not one that expired meanwhile (by the store's clock when it is put back).
    #[test]
    fn a_taken_draft_comes_back_unless_it_expired() {
        let (s, clock) = store_at(t0());
        let first = s.create(A, t0(), Chosen::default());
        let second = s.create(A, t0() + Duration::seconds(1), Chosen::default());
        let taken = s.take(&first, A, t0()).unwrap();
        assert_eq!(s.ids(), vec![second.clone()]);
        s.put_back(taken);
        assert_eq!(s.ids(), vec![first.clone(), second.clone()]);
        let taken = s.take(&first, A, t0()).unwrap();
        clock.set(t0() + Duration::minutes(DRAFT_LIFETIME_MINUTES) + Duration::seconds(1));
        s.put_back(taken);
        assert_eq!(s.ids(), vec![second], "the expired one is not put back");
    }

    /// A draft whose deadline passed while it was out of the store (the request held it) is
    /// judged by the clock at the moment it is put back — not by when the request began — and
    /// does not come back.
    #[test]
    fn a_draft_that_expired_while_taken_out_does_not_come_back() {
        let (s, clock) = store_at(t0());
        let first = s.create(A, t0(), Chosen::default());
        let second = s.create(A, t0() + Duration::seconds(1), Chosen::default());
        let taken = s.take(&first, A, t0()).unwrap();
        // One second past the first draft's end — the second, a second younger, still lives.
        clock.set(t0() + Duration::minutes(DRAFT_LIFETIME_MINUTES) + Duration::seconds(1));
        s.put_back(taken);
        assert_eq!(s.ids(), vec![second], "the expired one is not put back");
    }

    /// The timer wipes a draft even when no request comes.
    #[tokio::test]
    async fn the_timer_wipes_a_draft_without_a_request() {
        let clock: Arc<dyn Clock> = Arc::new(At(std::sync::Mutex::new(t0())));
        let s = Arc::new(Drafts::sweeping_after(
            clock,
            std::time::Duration::from_millis(30),
        ));
        s.create(A, t0(), Chosen::default());
        assert_eq!(s.count(), 1);
        the_timer_has_wiped(&s).await;
        assert_eq!(s.count(), 0);
    }

    /// A draft put back gets a sweep of its own, at its deadline: the sweep started with it may
    /// have fired while it was taken out (here it is still 15 minutes away, so only the new one
    /// can wipe it).
    #[tokio::test]
    async fn a_draft_put_back_is_swept_at_its_own_deadline() {
        let deadline = t0() + Duration::minutes(DRAFT_LIFETIME_MINUTES);
        let (s, _clock) = store_at(deadline - Duration::milliseconds(50));
        let id = s.create(A, t0(), Chosen::default());
        let taken = s.take(&id, A, t0()).unwrap();
        s.put_back(taken);
        assert_eq!(s.ids(), vec![id], "still alive: put back");
        the_timer_has_wiped(&s).await;
        assert_eq!(s.count(), 0, "wiped at its deadline");
    }

    /// A key file written by «Додати касу» is removed again when its guard is dropped without
    /// being kept — with a certificate saved beside it afterwards; kept, both stay.
    #[test]
    fn an_uploaded_key_file_goes_unless_kept() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("kasyr.jks");
        let cer = dir.path().join("kasyr.cer");
        std::fs::write(&key, b"KEY").unwrap();
        let guard = SavedUpload::new(key.clone());
        std::fs::write(&cer, b"CERT").unwrap();
        drop(guard);
        assert!(!key.exists() && !cer.exists(), "dropped: both removed");

        std::fs::write(&key, b"KEY").unwrap();
        let guard = SavedUpload::new(key.clone());
        std::fs::write(&cer, b"CERT").unwrap();
        guard.keep();
        assert!(key.exists() && cer.exists(), "kept: both stay");

        // A certificate that was there before the key was written is not the guard's.
        std::fs::remove_file(&key).unwrap();
        std::fs::write(&key, b"KEY").unwrap();
        drop(SavedUpload::new(key.clone()));
        assert!(!key.exists() && cer.exists(), "an older certificate stays");
    }

    /// The key file cap is exact: a file of exactly [`MAX_KEY_BYTES`] is read and judged for what
    /// it is; one byte more is refused as too big.
    #[test]
    fn a_key_file_at_the_cap_is_read_and_one_byte_more_is_too_big() {
        let dir = tempfile::tempdir().unwrap();
        let refusal = |len: usize| {
            let part = forms::Part {
                name: "key_file".to_string(),
                filename: Some("kasyr.jks".to_string()),
                data: Zeroizing::new(vec![0u8; len]),
            };
            open_new(dir.path(), &part, Zeroizing::new(b"secret".to_vec()), t0())
                .err()
                .unwrap_or_default()
        };
        let at_cap = refusal(MAX_KEY_BYTES);
        assert!(
            at_cap.starts_with("Файл не схожий на ключ"),
            "at the cap: read, then judged for what it is: {at_cap}"
        );
        let past = refusal(MAX_KEY_BYTES + 1);
        assert!(
            past.starts_with("Файл ключа завеликий"),
            "one byte past the cap: {past}"
        );
    }

    impl Drafts {
        fn ids(&self) -> Vec<String> {
            self.lock().iter().map(|d| d.id.clone()).collect()
        }
    }

    /// A draft's `Debug` names no password, no key file name or bytes.
    #[test]
    fn a_drafts_debug_hides_the_secret() {
        let password = "Sekret-Pass-90417";
        let c = Chosen {
            mode: Some(FiscalMode::Prod),
            key: Some(ChosenKey {
                shown: KeyShown::default(),
                source: KeySource::New {
                    name: "upload-name.pfx".into(),
                    data: Zeroizing::new(b"KEYBYTES-77".to_vec()),
                    password: Zeroizing::new(password.as_bytes().to_vec()),
                },
            }),
            ..Chosen::default()
        };
        let text = format!("{c:?}");
        for secret in [password, "upload-name", "KEYBYTES"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert!(text.contains("redacted"), "{text}");
        let draft = Draft {
            id: "id-1".into(),
            owner: A,
            started: t0(),
            chosen: c,
        };
        let text = format!("{draft:?}");
        for secret in [password, "upload-name", "KEYBYTES"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert!(text.contains("11 bytes"), "{text}");
    }

    /// A certificate is refused at its last second and before its first one; inside the window
    /// it passes.
    #[test]
    fn the_certificate_window_is_exact() {
        let shown = KeyShown {
            valid_from: Some(t0()),
            valid_to: Some(t0() + Duration::days(10)),
            ..KeyShown::default()
        };
        assert_eq!(
            validity_refusal(&shown, t0()),
            None,
            "from its first second"
        );
        assert_eq!(
            validity_refusal(&shown, t0() + Duration::days(10) - Duration::seconds(1)),
            None
        );
        let expired = validity_refusal(&shown, t0() + Duration::days(10)).unwrap();
        assert!(expired.contains("закінчився 11.12.2026"), "{expired}");
        let early = validity_refusal(&shown, t0() - Duration::seconds(1)).unwrap();
        assert!(
            early.contains("ще не діє") && early.contains("01.12.2026"),
            "{early}"
        );
        assert_eq!(validity_refusal(&KeyShown::default(), t0()), None);
    }

    #[test]
    fn the_step_bar_marks_the_current_step_and_links_what_the_draft_reaches() {
        let bar = step_bar(2, Some("abc"), 3);
        assert_eq!(bar.matches("aria-current=\"step\"").count(), 1, "{bar}");
        assert!(bar.contains("<li class=\"on\" aria-current=\"step\"><span><b>2</b> Каса"));
        assert!(bar.contains("<a href=\"/nova-kasa/klyuch?d=abc\"><b>1</b> Ключ</a>"));
        assert!(bar.contains("<a href=\"/nova-kasa/perevirka?d=abc\"><b>3</b> Перевірка</a>"));
        let bar = step_bar(2, Some("abc"), 2);
        assert!(
            bar.contains("<li><span><b>3</b> Перевірка</span></li>"),
            "{bar}"
        );
        let bar = step_bar(1, None, 3);
        assert!(!bar.contains("<a "), "no draft, no links: {bar}");
    }

    #[test]
    fn how_far_a_draft_reaches() {
        let key = KeyView {
            shown: KeyShown::default(),
            known: None,
        };
        let mut v = View::default();
        assert_eq!(reachable(&v), 1);
        v.mode = Some(FiscalMode::Test);
        assert_eq!(reachable(&v), 1, "a mode without a key");
        v.key = Some(key.clone());
        assert_eq!(reachable(&v), 2);
        v.register = Some(ChosenRegister::default());
        assert_eq!(reachable(&v), 3);
        v.mode = None;
        assert_eq!(reachable(&v), 1, "a key without a mode");
    }

    fn register(fiscal_number: &str, address: Option<&str>) -> DpsRegister {
        DpsRegister {
            fiscal_number: fiscal_number.into(),
            name: None,
            closed: false,
            testing: None,
            tax_number: None,
            vat_payer_inn: None,
            org_name: None,
            point_name: None,
            address: address.map(str::to_string),
        }
    }

    #[test]
    fn the_search_looks_at_the_number_and_the_address() {
        let r = register("4000000123", Some("м. Київ, вул. Шевченка, 7"));
        assert!(matches_search(&r, ""));
        assert!(matches_search(&r, "  "));
        assert!(matches_search(&r, "0001"));
        assert!(matches_search(&r, "шевченка"));
        assert!(!matches_search(&r, "Франка"));
        assert!(!matches_search(&register("4000000123", None), "Київ"));
    }

    #[test]
    fn a_register_in_the_list_names_its_point_and_address() {
        let mut r = register("4000000123", Some(" м. Київ, вул. Шевченка, 7 "));
        r.point_name = Some("Магазин".into());
        assert_eq!(place_of(&r), "Магазин · м. Київ, вул. Шевченка, 7");
        assert!(choice_row(&r).contains("Магазин · м. Київ, вул. Шевченка, 7"));
        assert!(added_row(&r).contains("Магазин · м. Київ, вул. Шевченка, 7 · уже в цьому"));
        // A blank part is left out, not shown as an empty piece between the dots.
        r.point_name = Some("   ".into());
        assert_eq!(place_of(&r), "м. Київ, вул. Шевченка, 7");
        r.point_name = Some("Магазин".into());
        r.address = None;
        assert_eq!(place_of(&r), "Магазин");
        // Nothing to name the place by: said in words, not an empty line.
        r.point_name = None;
        assert_eq!(place_of(&r), "точку не названо");
        r.address = Some(String::new());
        assert_eq!(place_of(&r), "точку не названо");
    }

    /// The second screen's fields: a register typed before comes back as it was typed; else the
    /// tax number and the name are the ones the key's certificate gives, and nothing more.
    #[test]
    fn the_manual_form_is_prefilled_from_a_typed_register_else_from_the_certificate() {
        let key = |no_certificate: bool| KeyView {
            shown: KeyShown {
                holder: Some("ТОВ Ромашка".into()),
                tax_number: Some("12345678".into()),
                no_certificate,
                ..KeyShown::default()
            },
            known: None,
        };
        let typed = ChosenRegister {
            fiscal_number: "4000000123".into(),
            tax_number: "87654321".into(),
            vat_payer_inn: "123456789012".into(),
            org_name: "ФОП Петренко".into(),
            point_name: "Магазин".into(),
            org_address: "м. Київ, вул. Шевченка, 7".into(),
            from_dps: false,
            dps_testing: None,
        };
        // Typed before: every field back as typed — the certificate does not write over it.
        let view = View {
            key: Some(key(false)),
            register: Some(typed.clone()),
            ..View::default()
        };
        assert_eq!(
            ManualForm::prefilled(&view),
            ManualForm {
                fiscal_number: "4000000123".into(),
                tax_number: "87654321".into(),
                vat_payer_inn: "123456789012".into(),
                org_name: "ФОП Петренко".into(),
                point_name: "Магазин".into(),
                org_address: "м. Київ, вул. Шевченка, 7".into(),
            }
        );
        // Picked from the tax service's list: not carried into the typed form — the
        // certificate's tax number and name, the rest empty.
        let from_certificate = ManualForm {
            tax_number: "12345678".into(),
            org_name: "ТОВ Ромашка".into(),
            ..ManualForm::default()
        };
        let view = View {
            key: Some(key(false)),
            register: Some(ChosenRegister {
                from_dps: true,
                ..typed
            }),
            ..View::default()
        };
        assert_eq!(ManualForm::prefilled(&view), from_certificate);
        // No register yet: the same.
        let view = View {
            key: Some(key(false)),
            ..View::default()
        };
        assert_eq!(ManualForm::prefilled(&view), from_certificate);
        // A key without a certificate says nothing about its holder.
        let view = View {
            key: Some(key(true)),
            ..View::default()
        };
        assert_eq!(ManualForm::prefilled(&view), ManualForm::default());
        // No key at all.
        assert_eq!(
            ManualForm::prefilled(&View::default()),
            ManualForm::default()
        );
    }

    #[test]
    fn a_missing_field_is_named_and_marked() {
        assert_eq!(
            missing_sentence(&[F_PASSWORD, F_MODE]),
            "Не заповнено: пароль до ключа, режим каси. Ці поля позначено на сторінці."
        );
        assert_eq!(mark(&[F_FN], F_FN), (" missing", " aria-invalid=\"true\""));
        assert_eq!(mark(&[F_FN], F_TAX), ("", ""));
        assert!(is_fiscal_number("4000000001"));
        assert!(!is_fiscal_number("400000000"));
        assert!(!is_fiscal_number("40000000012"));
        assert!(!is_fiscal_number("40000000x1"));
    }

    #[test]
    fn a_picked_register_preselects_the_mode_and_carries_the_warning_fields() {
        let mut r = register("4000000011", None);
        r.testing = Some(true);
        let picked = ChosenRegister::picked(r);
        assert_eq!(picked.preselected_mode(), Some(FiscalMode::Test));
        let fields = picked.warning_fields();
        assert_eq!(
            fields.get(dps_fill::FROM_DPS_FIELD).map(String::as_str),
            Some("1")
        );
        assert_eq!(
            fields.get(dps_fill::TESTING_FIELD).map(String::as_str),
            Some("1")
        );
        let typed = ChosenRegister {
            dps_testing: Some(true),
            ..ChosenRegister::default()
        };
        assert_eq!(
            typed.preselected_mode(),
            None,
            "typed in: nothing pre-selected"
        );
        assert!(typed.warning_fields().is_empty());
    }
}
