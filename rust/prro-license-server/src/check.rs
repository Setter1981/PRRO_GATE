//! The gateways' licence check: who asks, what the register's row becomes, and the licence that
//! is answered. Anyone is answered: a licence names its register, and only the owner's key can
//! run that register.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration as StdDuration;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, FromRequest, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use prro_license_contract::{
    is_fiscal_number, reason, AttachmentState, CheckAnswer, CheckRegister, CheckRequest,
    DealerAnswer, ErrorAnswer, Licence, LicenceKind, RegisterAnswer, RegisterState, SignedLicence,
    CHECK_SCHEMA, LICENCE_SCHEMA, MAX_REGISTERS,
};
use sqlx::SqliteConnection;

use crate::actions::add_client;
use crate::keys::{delegation_in_force, InForce};
use crate::limits::{address_allowed, sender};
use crate::state::{AppState, Shared};
use crate::store::{attachment_word, licences, one_register, Register};
use crate::term::{standing, trial_end, Standing};
use crate::util::{clean, edrpou_ok, install_id_ok, tax_number_ok, ts};

/// The longest a licence is issued for.
pub const LICENCE_DAYS: i64 = 40;
/// A licence with more than this left is answered again instead of a new one.
pub const RENEW_BELOW_DAYS: i64 = 20;
/// A licence is in force from this long before its issue (a trial's: before the trial began), so
/// that a PC whose clock runs slow does not find a fresh one "not yet in force". `issued_at` stays
/// the true moment: the delegation is judged by it.
pub const VALID_FROM_SLACK: Duration = Duration::hours(24);

const BODY_TIMEOUT: StdDuration = StdDuration::from_secs(30);

fn refused(status: StatusCode, code: &str, text: &str) -> Response {
    let body = ErrorAnswer {
        schema: CHECK_SCHEMA,
        reason_code: code.into(),
        reason_text: text.into(),
    };
    (status, Json(body)).into_response()
}

/// The request, or why it is not one (the code and the words).
fn read(body: &[u8]) -> Result<CheckRequest, (&'static str, String)> {
    let bad = |text: String| (reason::BAD_REQUEST, text);
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| bad(format!("not JSON: {e}")))?;
    // The schema first: a request of another schema may have other fields.
    let schema = value.get("schema").and_then(|v| v.as_u64());
    if schema != Some(u64::from(CHECK_SCHEMA)) {
        return Err((reason::BAD_SCHEMA, format!("schema must be {CHECK_SCHEMA}")));
    }
    let r: CheckRequest = serde_json::from_slice(body).map_err(|e| bad(e.to_string()))?;
    if !install_id_ok(&r.install_id) {
        return Err(bad("install_id: 1 to 64 of A-Z a-z 0-9 - _".into()));
    }
    if r.registers.is_empty() || r.registers.len() > MAX_REGISTERS {
        return Err(bad(format!("registers: 1 to {MAX_REGISTERS}")));
    }
    let mut seen = HashSet::new();
    for (i, reg) in r.registers.iter().enumerate() {
        if !is_fiscal_number(&reg.fiscal_number) {
            return Err(bad(format!("registers[{i}].fiscal_number: 10 digits")));
        }
        if !seen.insert(reg.fiscal_number.as_str()) {
            return Err(bad(format!("registers[{i}].fiscal_number: named twice")));
        }
        if !tax_number_ok(&reg.tax_number) {
            return Err(bad(format!("registers[{i}].tax_number: not a tax number")));
        }
    }
    Ok(r)
}

/// `POST /license/v1/check`.
pub async fn handle(State(st): State<Shared>, req: Request) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let ip = sender(&st, peer, req.headers());
    let too_many = |text| {
        refused(
            StatusCode::TOO_MANY_REQUESTS,
            reason::TOO_MANY_REQUESTS,
            text,
        )
    };
    if !address_allowed(&st, ip) {
        return too_many("too many requests from this address");
    }
    let body = match tokio::time::timeout(BODY_TIMEOUT, Bytes::from_request(req, &())).await {
        Ok(Ok(b)) => b,
        Ok(Err(e)) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return refused(
                StatusCode::PAYLOAD_TOO_LARGE,
                reason::TOO_LARGE,
                "the body is over 64 KiB",
            )
        }
        Ok(Err(_)) | Err(_) => {
            return refused(
                StatusCode::BAD_REQUEST,
                reason::BAD_REQUEST,
                "the body did not come",
            )
        }
    };
    let request = match read(&body) {
        Ok(r) => r,
        Err((code, text)) => return refused(StatusCode::BAD_REQUEST, code, &text),
    };
    if !st
        .limits
        .installs
        .take(request.install_id.clone(), st.now())
    {
        return too_many("too many requests from this installation");
    }
    match check(&st, &request, ip).await {
        Ok(answer) => Json(answer).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "licence check failed");
            refused(
                StatusCode::SERVICE_UNAVAILABLE,
                reason::UNAVAILABLE,
                "the server cannot answer now",
            )
        }
    }
}

/// Answer a request that was read and allowed. One transaction: all of its registers or none.
pub async fn check(
    st: &AppState,
    request: &CheckRequest,
    ip: Option<IpAddr>,
) -> sqlx::Result<CheckAnswer> {
    let now = st.now();
    let mut tx = st.write().await?;
    let delegation = delegation_in_force(&mut tx, st, now).await?;
    if delegation.is_none() {
        tracing::warn!("no delegation in force: no licence can be issued");
    }
    let mut registers = Vec::with_capacity(request.registers.len());
    for asked in &request.registers {
        let asking = Asking {
            st,
            request,
            asked,
            ip,
            now,
            delegation: delegation.as_ref(),
        };
        registers.push(asking.answer(&mut tx).await?);
    }
    tx.commit().await?;
    Ok(CheckAnswer {
        schema: CHECK_SCHEMA,
        server_time: now,
        registers,
    })
}

/// One register of one request.
struct Asking<'a> {
    st: &'a AppState,
    request: &'a CheckRequest,
    asked: &'a CheckRegister,
    ip: Option<IpAddr>,
    now: DateTime<Utc>,
    delegation: Option<&'a InForce>,
}

impl Asking<'_> {
    fn bare(&self, state: RegisterState, notice: Option<&str>) -> RegisterAnswer {
        RegisterAnswer {
            fiscal_number: self.asked.fiscal_number.clone(),
            state,
            licence: None,
            paid_until: None,
            trial_until: None,
            dealer: None,
            notice: notice.map(str::to_string),
        }
    }

    async fn answer(&self, conn: &mut SqliteConnection) -> sqlx::Result<RegisterAnswer> {
        let known = one_register(conn, &self.asked.fiscal_number).await?;
        // New to us, known only as a test register until now, or asked about by another
        // installation than the one on record (a stranger's, or the gateway's own reinstalled).
        let charged = match &known {
            None => true,
            Some(r) => {
                let own = r.install_id.as_deref() == Some(self.request.install_id.as_str());
                self.asked.production && !(r.production && own)
            }
        };
        let recorded = !charged || self.st.limits.new_registers.take(self.ip, self.now);
        if !self.asked.production {
            // A production register does not become a test one because somebody says so.
            if recorded && known.is_none_or(|r| !r.production) {
                self.seen(conn, None).await?;
            }
            return Ok(self.bare(RegisterState::NotNeeded, None));
        }
        if !recorded {
            // One answer whatever we know of the register: otherwise a stranger who tries the
            // numbers one after another would read out who our clients are and until when they paid.
            return Ok(self.bare(
                RegisterState::None,
                Some("Забагато нових кас з цієї адреси за добу. Спробуйте завтра."),
            ));
        }
        let mut notices = Vec::new();
        let asked = self.asked.tax_number.as_str();
        let owner = known.and_then(|r| r.tax_number);
        if owner.is_none_or(|owner| owner == asked) {
            add_client(conn, asked, self.now).await?;
            self.seen(conn, Some(asked)).await?;
            self.dealer(conn, &mut notices).await?;
            self.begin_trial(conn).await?;
        } else {
            // Somebody who says the register is another's. The number is kept for a person to see;
            // nothing else of the register changes (no trial begins either), and the answer is the
            // owner's licence.
            sqlx::query("UPDATE registers SET tax_number_asked = ? WHERE fiscal_number = ?")
                .bind(asked)
                .bind(&self.asked.fiscal_number)
                .execute(&mut *conn)
                .await?;
            notices
                .push("Каса записана за іншим податковим номером. Зверніться до нас.".to_string());
        }
        let reg = one_register(conn, &self.asked.fiscal_number)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;
        let standing = standing(reg.paid_until, reg.trial_started_at, self.now, self.st.tz);
        let licence = self.licence(conn, &reg, standing).await?;
        if self.delegation.is_none() && licence.is_none() {
            notices.push("Сервер ліцензій тимчасово не видає ліцензій.".to_string());
        }
        Ok(RegisterAnswer {
            fiscal_number: reg.fiscal_number.clone(),
            state: match standing {
                Standing::Term { .. } => RegisterState::Licensed,
                Standing::Trial { .. } => RegisterState::Trial,
                Standing::Nothing => RegisterState::None,
            },
            licence,
            paid_until: reg.paid_until,
            trial_until: reg.trial_started_at.map(trial_end),
            dealer: dealer_answer(&reg),
            notice: (!notices.is_empty()).then(|| notices.join(" ")),
        })
    }

    /// The register's row: made, or "seen again". Whose it is is written once, by its first check
    /// as a production register.
    async fn seen(
        &self,
        conn: &mut SqliteConnection,
        tax_number: Option<&str>,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO registers (fiscal_number, production, tax_number, tax_number_asked, \
             first_seen_at, last_seen_at, gateway_version, install_id) \
             VALUES (?1, ?2, ?3, ?3, ?4, ?4, ?5, ?6) \
             ON CONFLICT (fiscal_number) DO UPDATE SET production = excluded.production, \
             tax_number = COALESCE(registers.tax_number, excluded.tax_number), \
             tax_number_asked = excluded.tax_number_asked, \
             last_seen_at = excluded.last_seen_at, gateway_version = excluded.gateway_version, \
             install_id = excluded.install_id",
        )
        .bind(&self.asked.fiscal_number)
        .bind(self.asked.production)
        .bind(tax_number)
        .bind(ts(self.now))
        .bind(clean(&self.request.gateway_version, 40))
        .bind(&self.request.install_id)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// The dealer this check names. It is a claim nobody verified — whoever knows a fiscal number
    /// can name any dealer — so the client is asked before it is confirmed. Naming changes what
    /// waits for a person, never who the confirmed dealer is.
    async fn dealer(
        &self,
        conn: &mut SqliteConnection,
        notices: &mut Vec<String>,
    ) -> sqlx::Result<()> {
        let Some(named) = self.asked.dealer_named.as_deref().map(str::trim) else {
            return Ok(());
        };
        if !edrpou_ok(named) {
            // A typing error in this field must not cost the client his licence.
            notices.push("ЄДРПОУ дилера має бути з 8 або 10 цифр.".to_string());
            return Ok(());
        }
        let Some(reg) = one_register(conn, &self.asked.fiscal_number).await? else {
            return Ok(());
        };
        let confirmed = reg.dealer.as_ref().map(|d| d.edrpou.as_str());
        let (state, asked) = if confirmed == Some(named) {
            (AttachmentState::Confirmed, None)
        } else if reg.dealer_asked.as_deref() == Some(named) {
            // Waits already, or was refused already.
            return Ok(());
        } else if confirmed.is_some() {
            (AttachmentState::ChangeRequested, Some(named))
        } else {
            (AttachmentState::Requested, Some(named))
        };
        sqlx::query(
            "UPDATE registers SET attachment = ?, dealer_asked = ? WHERE fiscal_number = ?",
        )
        .bind(attachment_word(state))
        .bind(asked)
        .bind(&self.asked.fiscal_number)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Begin the register's trial when it is due one: its first and only by itself (never after
    /// a term a person gave), or one a person gave again. Not while a term is in force, and not
    /// without a delegation: a trial begins with its licence.
    async fn begin_trial(&self, conn: &mut SqliteConnection) -> sqlx::Result<()> {
        let fiscal_number = &self.asked.fiscal_number;
        let Some(reg) = one_register(conn, fiscal_number).await? else {
            return Ok(());
        };
        let here = standing(reg.paid_until, reg.trial_started_at, self.now, self.st.tz);
        if self.delegation.is_none() || here != Standing::Nothing {
            return Ok(());
        }
        let (trials, terms, given): (i64, i64, Option<i64>) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM trials WHERE fiscal_number = ?1), \
             (SELECT COUNT(*) FROM terms WHERE fiscal_number = ?1), \
             (SELECT MIN(id) FROM trials WHERE fiscal_number = ?1 AND started_at IS NULL)",
        )
        .bind(fiscal_number)
        .fetch_one(&mut *conn)
        .await?;
        let now = ts(self.now);
        if let Some(id) = given {
            sqlx::query("UPDATE trials SET started_at = ? WHERE id = ?")
                .bind(&now)
                .bind(id)
                .execute(&mut *conn)
                .await?;
        } else if trials == 0 && terms == 0 {
            sqlx::query(
                "INSERT INTO trials (fiscal_number, given_at, given_by, started_at) \
                 VALUES (?1, ?2, 'check', ?2)",
            )
            .bind(fiscal_number)
            .bind(&now)
            .execute(&mut *conn)
            .await?;
        } else {
            return Ok(());
        }
        sqlx::query("UPDATE registers SET trial_started_at = ? WHERE fiscal_number = ?")
            .bind(&now)
            .bind(fiscal_number)
            .execute(conn)
            .await?;
        Ok(())
    }

    /// The licence to answer: the newest one while it is long enough, otherwise the next one.
    async fn licence(
        &self,
        conn: &mut SqliteConnection,
        reg: &Register,
        standing: Standing,
    ) -> sqlx::Result<Option<SignedLicence>> {
        let now = self.now;
        let (trial_from, ends) = match standing {
            Standing::Term { ends } => (None, ends),
            Standing::Trial { started, ends } => (Some(started), ends),
            Standing::Nothing => return Ok(None),
        };
        let tax_number = reg.tax_number.clone().unwrap_or_default();
        let dealer = reg.dealer.as_ref().map_or("", |d| d.edrpou.as_str());
        let newest = licences(conn, &reg.fiscal_number, 1)
            .await?
            .pop()
            .filter(|l| now <= l.valid_to);
        // It still says whose the register is and who its dealer is.
        let fits = newest
            .as_ref()
            .filter(|l| l.tax_number == tax_number && l.dealer == dealer);
        if let Some(l) = fits {
            if l.valid_to - now > Duration::days(RENEW_BELOW_DAYS) || l.valid_to >= ends {
                return Ok(newest.map(|l| l.signed));
            }
        }
        let Some((delegation, key)) = self.delegation.zip(self.st.key.as_ref()) else {
            return Ok(newest.map(|l| l.signed));
        };
        let valid_to = ends
            .min(now + Duration::days(LICENCE_DAYS))
            .min(delegation.valid_to);
        // The delegation ends before the licence could last longer: nothing would be gained.
        if valid_to <= now || fits.is_some_and(|l| l.valid_to >= valid_to) {
            return Ok(newest.map(|l| l.signed));
        }
        let kind = match trial_from {
            Some(_) => LicenceKind::Trial,
            None => self.kind_of_term(conn).await?,
        };
        let serial: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(serial), 0) + 1 FROM licences")
            .fetch_one(&mut *conn)
            .await?;
        let licence = Licence {
            schema: LICENCE_SCHEMA,
            serial: serial.unsigned_abs(),
            kind,
            fiscal_number: reg.fiscal_number.clone(),
            tax_number,
            dealer: dealer.to_string(),
            valid_from: trial_from.unwrap_or(now) - VALID_FROM_SLACK,
            valid_to,
            issued_at: now,
            features: Vec::new(),
        };
        // The one time a licence is made into text: this text is signed, kept and sent.
        let text = serde_json::to_string(&licence).map_err(|e| sqlx::Error::Encode(e.into()))?;
        let signature = key.sign(&text);
        sqlx::query(
            "INSERT INTO licences (serial, fiscal_number, kind, tax_number, dealer, issued_at, \
             valid_from, valid_to, licence, signature, delegation_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(serial)
        .bind(&licence.fiscal_number)
        .bind(kind_word(kind))
        .bind(&licence.tax_number)
        .bind(&licence.dealer)
        .bind(ts(licence.issued_at))
        .bind(ts(licence.valid_from))
        .bind(ts(licence.valid_to))
        .bind(&text)
        .bind(&signature)
        .bind(delegation.id)
        .execute(conn)
        .await?;
        Ok(Some(SignedLicence {
            licence: text,
            signature,
            delegation: delegation.text.clone(),
            delegation_signature: delegation.signature.clone(),
        }))
    }

    /// `benefit` while the last change of the term was one, otherwise `paid`.
    async fn kind_of_term(&self, conn: &mut SqliteConnection) -> sqlx::Result<LicenceKind> {
        let basis: Option<String> = sqlx::query_scalar(
            "SELECT basis FROM terms WHERE fiscal_number = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(&self.asked.fiscal_number)
        .fetch_optional(conn)
        .await?;
        Ok(match basis.as_deref() {
            Some("benefit") => LicenceKind::Benefit,
            _ => LicenceKind::Paid,
        })
    }
}

fn kind_word(kind: LicenceKind) -> &'static str {
    match kind {
        LicenceKind::Trial => "trial",
        LicenceKind::Paid => "paid",
        LicenceKind::Benefit => "benefit",
        LicenceKind::Unknown => "unknown",
    }
}

fn dealer_answer(reg: &Register) -> Option<DealerAnswer> {
    let state = reg.attachment?;
    let edrpou = match state {
        AttachmentState::Confirmed => reg.dealer.as_ref()?.edrpou.clone(),
        _ => reg.dealer_asked.clone()?,
    };
    Some(DealerAnswer { edrpou, state })
}
