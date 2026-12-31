//! HTTPS on a register's own listener: the actions of a person. Each has ONE implementation, for
//! `prro admin tls …` and for whoever else offers it; what a certificate is — `runtime::ingress::tls`,
//! how the running service takes a change up — `runtime::page_listeners`.
//!
//! The setting (`ingress_caller_settings.tls`) and the audit rows go through the one writer of who may
//! call a register ([`change_callers`]); the certificate and its key are files. The files are changed
//! first: a change that fails after them leaves the listener speaking what it spoke, with a
//! certificate that is whole.
//!
//! Every action is allowed on a register taken off the tax service's record: it still answers its
//! status and prints its receipts, and HTTPS lets nobody in who was not let in and keeps nobody out who
//! was — the callers' keys are the same.
//!
//! `service` in each — the running service's listeners, when the action runs inside it: the change is
//! in force before it returns. Without it (the command line) the running service takes it up at its
//! next look, within seconds.

use std::path::{Path, PathBuf};

use chrono::Utc;
use sqlx::SqlitePool;

use crate::admin_w4_z0::{
    caller_access, change_callers, ensure_fn_in_config, CallerChange, CfgAdminError,
};
use crate::config::AppConfig;
use crate::runtime::ingress::tls::{self, day, About, Files, Pair};
use crate::runtime::page_listeners::{self, PageListeners};

pub const TLS_AUDIT_EVENT: &str = "ADMIN_FN_TLS_SET";
pub const CERTIFICATE_MADE_AUDIT_EVENT: &str = "ADMIN_FN_TLS_CERT_MADE";
pub const CERTIFICATE_INSTALLED_AUDIT_EVENT: &str = "ADMIN_FN_TLS_CERT_INSTALLED";

/// What an audit row tells of a certificate.
fn told(fn_id: &str, about: &About) -> serde_json::Value {
    serde_json::json!({
        "fn": fn_id,
        "fingerprint": about.fingerprint,
        "names": about.names,
        "valid_until": day(&about.valid_until),
        "self_made": about.self_made,
    })
}

async fn write_down(
    main: &SqlitePool,
    fn_id: &str,
    on: Option<bool>,
    event: &'static str,
    payload: serde_json::Value,
    actor: Option<&str>,
) -> Result<(), CfgAdminError> {
    let change = CallerChange::Https { on, event, payload };
    change_callers(main, fn_id, change, actor).await.map(drop)
}

async fn in_force(service: Option<&PageListeners>) {
    if let Some(service) = service {
        service.look_now().await;
    }
}

fn name_forms(given: &[String]) -> Result<Vec<String>, CfgAdminError> {
    let forms: Result<_, tls::Wrong> = given.iter().map(|n| tls::name_form(n)).collect();
    Ok(forms?)
}

fn put(files: &Files, pair: &Pair) -> Result<About, CfgAdminError> {
    files
        .put(pair)
        .map_err(|e| CfgAdminError::CertificateFile(files.folder.clone(), e))?;
    Ok(files.load()?.about)
}

/// Turn HTTPS on. With no certificate there one is made ([`tls::make`]), for `names` too; one that is
/// there is used as it is — refused, nothing changed, when it cannot be, or is not for a name given.
pub async fn tls_on_by(
    main: &SqlitePool,
    fn_id: &str,
    names: &[String],
    actor: Option<&str>,
    service: Option<&PageListeners>,
) -> Result<About, CfgAdminError> {
    ensure_fn_in_config(main, fn_id).await?;
    let given = name_forms(names)?;
    let files = Files::of(main, fn_id);
    let about = if files.absent() {
        let pair = tls::make(fn_id, &tls::names(&given), Utc::now())?;
        let about = put(&files, &pair)?;
        let (event, payload) = (CERTIFICATE_MADE_AUDIT_EVENT, told(fn_id, &about));
        write_down(main, fn_id, None, event, payload, actor).await?;
        about
    } else {
        let identity = files.load().map_err(CfgAdminError::OwnCertificate)?;
        let lacks: Vec<String> = given
            .into_iter()
            .filter(|n| !identity.about.names.contains(n))
            .collect();
        if !lacks.is_empty() {
            return Err(CfgAdminError::CertificateLacksNames(lacks.join(", ")));
        }
        identity.about
    };
    let mut payload = told(fn_id, &about);
    payload["on"] = true.into();
    write_down(main, fn_id, Some(true), TLS_AUDIT_EVENT, payload, actor).await?;
    in_force(service).await;
    Ok(about)
}

/// Turn HTTPS off: the listener speaks plain HTTP again. The certificate stays, for the next `on`.
pub async fn tls_off_by(
    main: &SqlitePool,
    fn_id: &str,
    actor: Option<&str>,
    service: Option<&PageListeners>,
) -> Result<(), CfgAdminError> {
    let about = Files::of(main, fn_id).about().ok();
    let payload = serde_json::json!({
        "fn": fn_id,
        "on": false,
        "fingerprint": about.map(|a| a.fingerprint),
    });
    write_down(main, fn_id, Some(false), TLS_AUDIT_EVENT, payload, actor).await?;
    in_force(service).await;
    Ok(())
}

/// Make a new certificate in the place of the one there is, which is kept beside once (`.old`). With
/// no name given the new one is for every name of a self-made one it follows, and for the computer's
/// names of today. The calling programs have to trust the new one.
pub async fn renew_by(
    main: &SqlitePool,
    fn_id: &str,
    names: &[String],
    actor: Option<&str>,
    service: Option<&PageListeners>,
) -> Result<About, CfgAdminError> {
    ensure_fn_in_config(main, fn_id).await?;
    let mut given = name_forms(names)?;
    let files = Files::of(main, fn_id);
    let before = files.about().ok();
    if let Some(before) = before.as_ref().filter(|b| given.is_empty() && b.self_made) {
        given.clone_from(&before.names);
    }
    let pair = tls::make(fn_id, &tls::names(&given), Utc::now())?;
    let about = put(&files, &pair)?;
    let mut payload = told(fn_id, &about);
    payload["previous"] = before.map(|b| b.fingerprint).into();
    let event = CERTIFICATE_MADE_AUDIT_EVENT;
    write_down(main, fn_id, None, event, payload, actor).await?;
    in_force(service).await;
    Ok(about)
}

/// Take a person's own certificate (its chain after it) and key, PEM, into use: they are checked and
/// copied, and the files given are not touched. What the register had is kept beside once (`.old`).
pub async fn use_files_by(
    main: &SqlitePool,
    fn_id: &str,
    cert: &Path,
    key: &Path,
    actor: Option<&str>,
    service: Option<&PageListeners>,
) -> Result<About, CfgAdminError> {
    ensure_fn_in_config(main, fn_id).await?;
    let (identity, pair) = tls::read(cert, key)?;
    tls::usable_from_now(&identity.about, Utc::now())?;
    let files = Files::of(main, fn_id);
    let before = files.about().ok();
    let about = put(&files, &pair)?;
    let mut payload = told(fn_id, &about);
    payload["previous"] = before.map(|b| b.fingerprint).into();
    let event = CERTIFICATE_INSTALLED_AUDIT_EVENT;
    write_down(main, fn_id, None, event, payload, actor).await?;
    in_force(service).await;
    Ok(about)
}

/// The PUBLIC certificate of the register's listener (PEM), for the calling programs to trust. Never
/// the key: the text is put together from the certificates alone.
pub async fn public_cert(
    main: &SqlitePool,
    fn_id: &str,
) -> Result<(String, About), CfgAdminError> {
    ensure_fn_in_config(main, fn_id).await?;
    Ok(tls::export(&Files::of(main, fn_id))?)
}

/// Write [`public_cert`] into the new file `out`.
pub async fn export_cert(
    main: &SqlitePool,
    fn_id: &str,
    out: &Path,
) -> Result<About, CfgAdminError> {
    use std::io::Write;

    let (text, about) = public_cert(main, fn_id).await?;
    std::fs::File::create_new(out)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(|e| CfgAdminError::CertificateFile(out.to_path_buf(), e))?;
    Ok(about)
}

/// HTTPS of a register's listener now.
#[derive(Debug)]
pub struct TlsState {
    pub on: bool,
    /// The address for the calling programs; `None` — the register has no listener.
    pub url: Option<String>,
    /// `None` — no certificate was made or installed; `Err` — why the one there cannot be used.
    pub certificate: Option<Result<About, tls::Wrong>>,
}

/// [`TlsState`] of `fn_id`. Reads only.
pub async fn tls_state(
    cfg: &AppConfig,
    main: &SqlitePool,
    fn_id: &str,
) -> Result<TlsState, CfgAdminError> {
    let access = caller_access(cfg, main, fn_id).await?;
    let files = Files::of(main, fn_id);
    let on = access.settings.tls;
    Ok(TlsState {
        on,
        url: access.answers_at.map(|at| page_listeners::url(on, at)),
        certificate: (!files.absent()).then(|| files.load().map(|identity| identity.about)),
    })
}

/// What `prro admin tls …` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsCommand {
    On { names: Vec<String> },
    Off,
    Show,
    UseFiles { cert: PathBuf, key: PathBuf },
    Renew { names: Vec<String> },
    ExportCert { out: PathBuf },
}

/// Run one [`TlsCommand`] beside a serving gateway (`admin::open_for_settings`) and return what to
/// print.
pub async fn run_tls_command(
    cfg: &Path,
    fn_id: &str,
    command: TlsCommand,
) -> Result<String, CfgAdminError> {
    let cfg_text = std::fs::read_to_string(cfg)
        .map_err(|e| CfgAdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = AppConfig::from_toml(&cfg_text)
        .map_err(|e| CfgAdminError::Infrastructure(format!("parse config: {e}")))?;
    let pools = crate::admin::open_for_settings(&cfg)
        .await
        .map_err(|e| CfgAdminError::Infrastructure(e.to_string()))?;
    let result = tls_command(&cfg, &pools.main, fn_id, command).await;
    pools.secure.close().await;
    pools.main.close().await;
    drop(pools);
    result
}

async fn tls_command(
    cfg: &AppConfig,
    main: &SqlitePool,
    fn_id: &str,
    command: TlsCommand,
) -> Result<String, CfgAdminError> {
    const SOON: &str = "a running gateway takes it up within seconds, no restart is needed\n";
    const TRUST: &str =
        "a calling program has to trust this certificate: give it the file of `prro \
                         admin tls export-cert`, or the fingerprint\n";
    let changed = match command {
        TlsCommand::Show => return Ok(state_text(&tls_state(cfg, main, fn_id).await?)),
        TlsCommand::ExportCert { out } => {
            let about = export_cert(main, fn_id, &out).await?;
            return Ok(format!(
                "the public certificate is in {}\nSHA-256 fingerprint: {}\n",
                out.display(),
                about.fingerprint
            ));
        }
        TlsCommand::On { names } => tls_on_by(main, fn_id, &names, None, None).await.map(drop),
        TlsCommand::Off => tls_off_by(main, fn_id, None, None).await,
        TlsCommand::Renew { names } => renew_by(main, fn_id, &names, None, None).await.map(drop),
        TlsCommand::UseFiles { cert, key } => use_files_by(main, fn_id, &cert, &key, None, None)
            .await
            .map(drop),
    };
    changed?;
    let state = tls_state(cfg, main, fn_id).await?;
    let trust = if state.on { TRUST } else { "" };
    Ok(format!("{}{SOON}{trust}", state_text(&state)))
}

fn state_text(state: &TlsState) -> String {
    let mut text = format!("HTTPS: {}\n", if state.on { "on" } else { "off" });
    match &state.url {
        Some(url) => text.push_str(&format!("the register's listener: {url}\n")),
        None => text.push_str("the register has no listener yet (`prro admin set-listener`)\n"),
    }
    match &state.certificate {
        None => text.push_str("certificate: none (`prro admin tls on` makes one)\n"),
        Some(Err(e)) => text.push_str(&format!("certificate: cannot be used: {e}\n")),
        Some(Ok(about)) => text.push_str(&about_text(about)),
    }
    text
}

fn about_text(about: &About) -> String {
    let whose = if about.self_made {
        "made by the gateway"
    } else {
        "installed by a person"
    };
    let now = Utc::now();
    let end = match about.ends_soon(now) {
        true if about.valid_until <= now => " — IT HAS ENDED, the calling programs refuse it",
        true => " — it ends soon, make or install the next one",
        false => "",
    };
    format!(
        "certificate: {whose}\nSHA-256 fingerprint: {}\nnames: {}\nvalid until: {}{end}\n",
        about.fingerprint,
        about.names.join(", "),
        day(&about.valid_until)
    )
}
