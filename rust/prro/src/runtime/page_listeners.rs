//! The listeners made on the settings page (`register_listeners`, migration 058), beside the ones
//! of the config file.
//!
//! One port serves one register, so a register added while the service runs needs a listener of
//! its own. The person who adds it is not asked about a port: the gateway takes the next free one
//! ([`reserve`]), keeps it in the table, and serves it at once and after every start.
//!
//! * [`effective`] — the ONE place that puts the two together: the config file's listeners as
//!   they are, then every row that does not clash with them ([`clash`]). A clash is refused when
//!   a row is written; at the start a clashing row is skipped and said (an Error audit row).
//! * [`reserve`] — the port of a new listener, tried by binding it: the socket that proves the
//!   port free IS the listener.
//! * [`PageListeners`] — the listeners of a running service: every look of the registry watch
//!   loop compares the table with what is bound ([`PageListeners::sync`]), and the settings page
//!   hands over the socket it has just reserved ([`PageListeners::save_and_serve`]).
//!
//! A saved port that cannot be bound (another program took it while the gateway was away) keeps
//! nothing else from working: the register is up, its listener is not, the reason is audited and
//! shown on the register's settings page, and the same port is tried again at every look. It is
//! never swapped for another port: the cash-register program was told this one.
//!
//! **The network.** A listener's own address — the config file's or the table's — is always a loopback
//! one. Whether it answers callers on other computers too is a setting of its register
//! (`ingress_caller_settings.accept_network`, migration 061), and what that makes of the address is
//! said in ONE place, [`bind_address`]: every address of the computer, the same port. It holds for the
//! config file's listeners and the page-made ones alike; every look compares it with where the
//! listeners answer and moves what differs ([`ListenerFronts::answer_as`]). One that cannot be moved
//! answers where it did — or nowhere, when another program took that address too in the moment
//! between — and that is audited like a listener that does not serve. It is tried again after
//! [`RETRY_AFTER`]; one whose port is lost, at every look.
//!
//! **HTTPS** is one more setting of the register (`tls`; the certificate — `runtime::ingress::tls`),
//! held by the same looks. With it on, a listener speaks HTTPS or nothing: while its certificate or key
//! is missing, unreadable or not a pair it is not served at all — never in plain HTTP — and the files
//! are read again after [`RETRY_AFTER`]. A certificate near its end or past it is served, and one
//! Warning row a day says so ([`CERTIFICATE_EXPIRES_EVENT`]).
//!
//! Nothing here touches the request flow: a page-made listener is served by the same front, with
//! the same state, as one of the config file.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::SqlitePool;
use thiserror::Error;
use tokio::net::TcpListener;

use crate::admin_w4_z0::CfgAdminError;
use crate::app::App;
use crate::config::{validate_rs2_loopback_binds, AppConfig, ListenerCfg, ListenerKind};
use crate::db::models::enums::{Protocol, Severity};
use crate::db::models::ids::DriverId;
use crate::db::repositories::register_listeners::{self, RegisterListener, KIND_REST_HTTP};
use crate::db::repositories::{audit_log, ingress_callers};
use crate::runtime::bindings::RegistryHandle;
use crate::runtime::ingress::accept::{Answer, Speaks};
use crate::runtime::ingress::firewall::Firewall;
use crate::runtime::ingress::fronts::{bind_page_listener, ListenerFronts};
use crate::runtime::ingress::preflight::preflight_d1_slots;
use crate::runtime::ingress::seam::WritePathEntry;
use crate::runtime::ingress::server::IngressState;
use crate::runtime::ingress::tls::{day, About, Files, Identity};
use crate::runtime::registry_reload::note;

/// The port of the first listener on a gateway that has none (the installation kit's first
/// register port, `windows/setup/rehearsal.ps1`).
pub const FIRST_PORT: u16 = 18080;
/// The lowest port a page-made listener may have (the table's CHECK).
pub const MIN_PORT: u16 = 1024;
/// How many ports are tried for a listener nobody named a port for.
pub const CANDIDATES: usize = 20;

/// The registry audit rows about a page-made listener.
pub const NOT_SERVING_EVENT: &str = "PAGE_LISTENER_NOT_SERVING";
pub const RECOVERED_EVENT: &str = "PAGE_LISTENER_RECOVERED";

/// The daily row of a listener whose certificate is near its end, or past it: a person renews it
/// (`prro admin tls renew`, or files of their own).
pub const CERTIFICATE_EXPIRES_EVENT: &str = "TLS_CERTIFICATE_EXPIRES";

/// How long a listener that could not be moved to its new address, or whose certificate cannot be
/// used, is left alone before the next try: after the first failure, the second, and every later one.
/// A try to move closes the socket it answers with for a moment ([`ListenerFronts::answer_as`]), so a
/// program that holds the new address for days must not cost this computer's cash program a refused
/// connection every few seconds. The first two are short because the usual cause — a program being
/// closed, a file being replaced — is over by then. A person's `set-network` and `tls` commands and a
/// start begin again from the first.
pub const RETRY_AFTER: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(5 * 60),
];

/// Why a page-made listener cannot be what it says beside the others.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Clash {
    #[error(
        "register {0} already has a listener in the config file ([[listeners]]); the config \
         file's one is used, and it is changed there"
    )]
    ServedByConfigFile(String),
    #[error("port {port} is already the listener of register {fiscal_number}")]
    PortOfRegister { port: u16, fiscal_number: String },
    #[error("port {0} is already the gateway's own (its settings page or control channel)")]
    PortOfGateway(u16),
    #[error("{0}")]
    NotLoopback(String),
    #[error("this program does not know a listener of kind {0:?}")]
    UnknownKind(String),
}

/// Why no port was reserved.
#[derive(Debug, Error)]
pub enum NoPort {
    /// The port asked for is not one a listener may have.
    #[error("port {0} is not between {MIN_PORT} and 65535")]
    OutOfRange(u16),
    #[error(transparent)]
    Clash(#[from] Clash),
    /// The port asked for cannot be bound; `why` is the system's own sentence.
    #[error("port {port} cannot be used: {why}")]
    Busy { port: u16, why: String },
    /// Nobody asked for a port, and none of those tried can be bound.
    #[error("no free port from {first} to {last}: {why}")]
    NoneFree { first: u16, last: u16, why: String },
}

/// One listener of the effective set.
#[derive(Debug, Clone)]
pub struct Effective {
    pub cfg: ListenerCfg,
    /// Made on the settings page; otherwise it is one of the config file.
    pub page_made: bool,
    /// Its register's setting: it answers on the network too ([`load`] reads it).
    pub accept_network: bool,
    /// Its register's setting: it speaks HTTPS ([`load`] reads it).
    pub tls: bool,
}

/// Where a listener whose own address is `own` answers: there, or — `accept_network` — at every
/// address of the computer, on the same port. The ONE place that widens an address.
pub fn bind_address(own: SocketAddr, accept_network: bool) -> SocketAddr {
    let ip: IpAddr = match own.ip() {
        own if !accept_network => own,
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    SocketAddr::new(ip, own.port())
}

/// The address of a listener with what it speaks.
pub fn url(tls: bool, address: impl std::fmt::Display) -> String {
    format!("{}://{address}", if tls { "https" } else { "http" })
}

impl Effective {
    /// Where the listener answers by its settings ([`bind_address`]); `None` — its own address is
    /// not one.
    pub fn answers_at(&self) -> Option<SocketAddr> {
        let ip = self.cfg.bind_ip().ok()?;
        let own = SocketAddr::new(ip, self.cfg.port);
        Some(bind_address(own, self.accept_network))
    }

    /// `address:port`.
    pub fn address(&self) -> String {
        match self.cfg.bind_ip() {
            Ok(ip) => SocketAddr::new(ip, self.cfg.port).to_string(),
            Err(_) => format!("{}:{}", self.cfg.listen_addr, self.cfg.port),
        }
    }

    /// The address as it is written into the cash-register program.
    pub fn url(&self) -> String {
        url(self.tls, self.address())
    }
}

/// What the config file and the table come to together.
#[derive(Debug, Default)]
pub struct EffectiveSet {
    pub listeners: Vec<Effective>,
    /// The rows that are not served, and why.
    pub skipped: Vec<(RegisterListener, Clash)>,
}

impl EffectiveSet {
    /// The `RestHttp` listener that serves `fiscal_number`, if any.
    pub fn rest_for(&self, fiscal_number: &str) -> Option<&Effective> {
        self.listeners
            .iter()
            .find(|l| l.cfg.kind == ListenerKind::RestHttp && l.cfg.fiscal_number == fiscal_number)
    }
}

/// The driver id a page-made listener stamps on its register's commands — the installation kit's
/// own (`pos-<fiscal number>`): the same register has the same one after every start.
fn driver_id_for(fiscal_number: &str) -> String {
    format!("pos-{fiscal_number}")
}

/// The config file wins: a register it serves has no page-made listener.
fn served_by_config_file(config: &AppConfig, fiscal_number: &str) -> Option<Clash> {
    config
        .listeners
        .iter()
        .any(|l| l.kind == ListenerKind::RestHttp && l.fiscal_number == fiscal_number)
        .then(|| Clash::ServedByConfigFile(fiscal_number.to_string()))
}

/// Whether a page-made listener of `fiscal_number` on `port` clashes with the config file or
/// with one of `rows` (a row of the register itself does not count: it is what is changed).
/// One rule for writing a row and for reading them at the start.
fn clash(
    config: &AppConfig,
    rows: &[RegisterListener],
    fiscal_number: &str,
    port: u16,
) -> Option<Clash> {
    if let Some(served) = served_by_config_file(config, fiscal_number) {
        return Some(served);
    }
    let holder = config
        .listeners
        .iter()
        .find(|l| l.port == port)
        .map(|l| &l.fiscal_number)
        .or_else(|| {
            rows.iter()
                .find(|r| r.port == port && r.fiscal_number != fiscal_number)
                .map(|r| &r.fiscal_number)
        });
    if let Some(holder) = holder {
        return Some(Clash::PortOfRegister {
            port,
            fiscal_number: holder.clone(),
        });
    }
    // A listener on one of these would make the gateway's own bind — a start failure — fail.
    let own = [
        config.admin_ui.enabled.then_some(&config.admin_ui.listen),
        config.control.enabled.then_some(&config.control.listen),
    ];
    own.into_iter()
        .flatten()
        .filter_map(|listen| listen.trim().parse::<SocketAddr>().ok())
        .any(|addr| addr.port() == port)
        .then_some(Clash::PortOfGateway(port))
}

/// The effective set: the config file's listeners as they are, then every row that may stand
/// beside them (module docs). Used by the start and by everything that asks while the service
/// runs.
pub fn effective(config: &AppConfig, rows: &[RegisterListener]) -> EffectiveSet {
    let mut set = EffectiveSet {
        listeners: config
            .listeners
            .iter()
            .map(|cfg| Effective {
                cfg: cfg.clone(),
                page_made: false,
                accept_network: false,
                tls: false,
            })
            .collect(),
        skipped: Vec::new(),
    };
    let mut accepted: Vec<RegisterListener> = Vec::new();
    for row in rows {
        let cfg = ListenerCfg {
            kind: ListenerKind::RestHttp,
            port: row.port,
            driver_id: driver_id_for(&row.fiscal_number),
            fiscal_number: row.fiscal_number.clone(),
            listen_addr: row.listen_addr.clone(),
        };
        let refused = if row.kind != KIND_REST_HTTP {
            Some(Clash::UnknownKind(row.kind.clone()))
        } else if let Err(e) = validate_rs2_loopback_binds(std::slice::from_ref(&cfg)) {
            Some(Clash::NotLoopback(e.to_string()))
        } else {
            clash(config, &accepted, &row.fiscal_number, row.port)
        };
        match refused {
            Some(why) => set.skipped.push((row.clone(), why)),
            None => {
                accepted.push(row.clone());
                set.listeners.push(Effective {
                    cfg,
                    page_made: true,
                    accept_network: false,
                    tls: false,
                });
            }
        }
    }
    set
}

/// [`effective`] over the rows as they are now, with which of the listeners answer on the network and
/// which speak HTTPS.
pub async fn load(config: &AppConfig, main: &SqlitePool) -> sqlx::Result<EffectiveSet> {
    let mut set = effective(config, &register_listeners::list_all(main).await?);
    let on_network = ingress_callers::network_registers(main).await?;
    let over_https = ingress_callers::tls_registers(main).await?;
    let rest = |l: &&mut Effective| l.cfg.kind == ListenerKind::RestHttp;
    for l in set.listeners.iter_mut().filter(rest) {
        l.accept_network = on_network.contains(&l.cfg.fiscal_number);
        l.tls = over_https.contains(&l.cfg.fiscal_number);
    }
    Ok(set)
}

/// A port held for a new listener: `listener` is bound to it and listening. Dropped — the port
/// is free again.
#[derive(Debug)]
pub struct Reserved {
    pub addr: SocketAddr,
    listener: TcpListener,
}

/// Reserve the port of a page-made listener of `fiscal_number`, on this computer only. `asked` —
/// the port a person named: that one or a refusal. Otherwise the port after the highest one in
/// use by a `RestHttp` listener ([`FIRST_PORT`] when there is none), and if it cannot be bound the
/// next, [`CANDIDATES`] in all. The socket that proved the port free is the one returned.
pub fn reserve(
    config: &AppConfig,
    rows: &[RegisterListener],
    fiscal_number: &str,
    asked: Option<u16>,
) -> Result<Reserved, NoPort> {
    let bind = |port: u16| {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        bind_page_listener(addr)
            .map(|listener| Reserved { addr, listener })
            .map_err(|e| e.to_string())
    };
    if let Some(port) = asked {
        if port < MIN_PORT {
            return Err(NoPort::OutOfRange(port));
        }
        if let Some(clash) = clash(config, rows, fiscal_number, port) {
            return Err(clash.into());
        }
        return bind(port).map_err(|why| NoPort::Busy { port, why });
    }
    if let Some(served) = served_by_config_file(config, fiscal_number) {
        return Err(served.into());
    }
    let first = effective(config, rows)
        .listeners
        .iter()
        .filter(|l| l.cfg.kind == ListenerKind::RestHttp)
        .map(|l| l.cfg.port)
        .max()
        .and_then(|highest| highest.checked_add(1))
        .unwrap_or(FIRST_PORT)
        .max(MIN_PORT);
    let (mut last, mut why) = (first, String::from("none of them may be used"));
    for port in (first..=u16::MAX)
        .filter(|port| clash(config, rows, fiscal_number, *port).is_none())
        .take(CANDIDATES)
    {
        match bind(port) {
            Ok(reserved) => return Ok(reserved),
            Err(e) => (last, why) = (port, e),
        }
    }
    Err(NoPort::NoneFree { first, last, why })
}

/// The listeners whose next try has its time ([`RETRY_AFTER`]), by register: one whose certificate
/// cannot be used, and one that could not be moved, while it answers where it did.
type Waiting = HashMap<String, Wait>;

/// What a listener was tried for: anything else, or the register's settings written again
/// ([`ingress_callers::written_at`]) — a person's word — ends the wait.
#[derive(Clone, PartialEq)]
struct Tried {
    what: What,
    written_at: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum What {
    Certificate,
    Address(SocketAddr),
}

struct Wait {
    tried: Tried,
    failures: usize,
    next: Instant,
    why: String,
}

impl Wait {
    /// One more failure at `now`; `why` — with when the next try is.
    fn after(before: Option<Wait>, tried: Tried, now: Instant, why: String) -> Wait {
        let same = before.filter(|w| w.tried == tried);
        let failures = same.map_or(0, |w| w.failures) + 1;
        let pause = RETRY_AFTER[failures.min(RETRY_AFTER.len()) - 1];
        Wait {
            tried,
            failures,
            next: now + pause,
            why: format!("{why}; the next try in {} s", pause.as_secs()),
        }
    }

    fn holds(&self, tried: &Tried, now: Instant) -> bool {
        self.tried == *tried && now < self.next
    }
}

/// Why a register's listener does not serve, or does not answer where its settings say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotServing {
    pub cause: Cause,
    /// In the system's own words.
    pub why: String,
}

/// What a person has to put right for it to serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// Its port: somebody else has it, here or on the network's address.
    Port,
    /// The certificate or the key it is to speak HTTPS with.
    Certificate,
    /// Something else: `why` says what.
    Other,
}

impl Cause {
    fn because(self, why: impl std::fmt::Display) -> NotServing {
        NotServing {
            cause: self,
            why: why.to_string(),
        }
    }

    fn of(clash: &Clash) -> Self {
        match clash {
            Clash::PortOfRegister { .. } | Clash::PortOfGateway(_) => Cause::Port,
            Clash::ServedByConfigFile(_) | Clash::NotLoopback(_) | Clash::UnknownKind(_) => {
                Cause::Other
            }
        }
    }
}

/// How a register's listener answers now, whatever its settings say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InForce {
    pub at: SocketAddr,
    /// The certificate it speaks HTTPS with; `None` — it speaks plain HTTP.
    pub certificate: Option<About>,
}

/// What the listener of `fiscal_number` is to speak: `tls` — its register's setting. `Err` — HTTPS,
/// and there is nothing it could be spoken with: the listener may not be served.
async fn spoken(app: &App, fiscal_number: &str, tls: bool) -> Result<Speaks, String> {
    if !tls {
        return Ok(Speaks::Http);
    }
    match Files::of(app.db(), fiscal_number).load_patiently().await {
        Ok(identity) => Ok(Speaks::Https(Arc::new(identity))),
        Err(e) => Err(format!("HTTPS is on, and the listener is not served: {e}")),
    }
}

/// Make the page-made listeners bound to `fronts` those of the table: bind what is not bound,
/// and what is bound at another port, new one first ([`ListenerFronts::put_page_listener`]); and have
/// every listener, the config file's too, answer where its register's setting says
/// ([`bind_address`]) and speak what it says ([`spoken`]), those of `waiting` when their time has come.
/// Returns why a register's listener is not (or not where the table says), by register.
async fn bind_rows(
    app: &App,
    fronts: &ListenerFronts,
    waiting: &mut Waiting,
    now: Instant,
) -> sqlx::Result<HashMap<String, NotServing>> {
    let set = load(app.config(), app.db()).await?;
    let mut written_at = ingress_callers::written_at(app.db()).await?;
    let mut not_bound: HashMap<String, NotServing> = set
        .skipped
        .into_iter()
        .map(|(row, why)| (row.fiscal_number, Cause::of(&why).because(why)))
        .collect();
    let rest = |l: &&Effective| l.cfg.kind == ListenerKind::RestHttp;
    for l in set.listeners.iter().filter(rest) {
        let fiscal_number = &l.cfg.fiscal_number;
        let port = || {
            if l.page_made {
                fronts.page_port(fiscal_number)
            } else {
                fronts.port_for(fiscal_number).cloned()
            }
        };
        let written_at = written_at.remove(fiscal_number);
        let mut waited = waiting.remove(fiscal_number);
        let trying = |what| Tried {
            what,
            written_at: written_at.clone(),
        };

        let tried = trying(What::Certificate);
        let still = waited.take_if(|w| w.holds(&tried, now));
        let speaks = match still {
            Some(wait) => Err(wait),
            None => spoken(app, fiscal_number, l.tls)
                .await
                .map_err(|why| Wait::after(waited.take(), tried, now, why)),
        };
        let speaks = match speaks {
            Ok(speaks) => speaks,
            Err(wait) => {
                if let Some(port) = port() {
                    // A socket is closed, nothing is bound: there is nothing that could fail.
                    let _ = fronts.answer_as(&port, None).await;
                }
                let why = Cause::Certificate.because(&wait.why);
                not_bound.insert(fiscal_number.clone(), why);
                waiting.insert(fiscal_number.clone(), wait);
                continue;
            }
        };

        if l.page_made {
            let addr = match l.cfg.bind_ip() {
                Ok(ip) => SocketAddr::new(ip, l.cfg.port),
                Err(e) => {
                    not_bound.insert(fiscal_number.clone(), Cause::Other.because(e));
                    continue;
                }
            };
            let now_at = fronts.page_port(fiscal_number).map(|p| p.addr);
            if now_at != Some(addr) {
                match bind_page_listener(addr) {
                    Ok(listener) => {
                        fronts.put_page_listener(fiscal_number, addr, listener, speaks.clone());
                    }
                    Err(e) => {
                        let still = now_at
                            .map(|at| format!(" (still served at {at})"))
                            .unwrap_or_default();
                        let why = Cause::Port.because(format!("{addr}: {e}{still}"));
                        not_bound.insert(fiscal_number.clone(), why);
                    }
                }
            }
        }

        let Some(port) = port() else {
            continue;
        };
        let to = bind_address(port.addr, l.accept_network);
        let tried = trying(What::Address(to));
        let answer = |at| {
            Some(Answer {
                at,
                speaks: speaks.clone(),
            })
        };
        // While the address waits for its time, what is spoken does not.
        let elsewhere = port.answers_at().filter(|at| *at != to);
        if let (Some(at), Some(wait)) = (elsewhere, waited.take_if(|w| w.holds(&tried, now))) {
            let _ = fronts.answer_as(&port, answer(at)).await;
            let why = not_bound.entry(fiscal_number.clone());
            why.or_insert(Cause::Port.because(&wait.why));
            waiting.insert(fiscal_number.clone(), wait);
            continue;
        }
        let Err(e) = fronts.answer_as(&port, answer(to)).await else {
            continue;
        };
        let why = match port.answers_at() {
            Some(at) => {
                let why = format!("{to}: {e} (still served at {at})");
                let wait = Wait::after(waited, tried, now, why);
                let why = wait.why.clone();
                waiting.insert(fiscal_number.clone(), wait);
                why
            }
            // A try costs nobody anything: there is no socket to close.
            None => format!(
                "{to}: {e} (not served at all until the port is free; tried every few seconds)"
            ),
        };
        let not_there = not_bound.entry(fiscal_number.clone());
        not_there.or_insert(Cause::Port.because(why));
    }
    Ok(not_bound)
}

/// Bind the table's listeners to the fronts of the serving process as soon as the database is
/// open (`update::serve`): until the core serves they answer what the fronts' owner put in
/// force, like the config file's. Nothing is said here about one that cannot be bound — the
/// supervisor looks again before it serves, and says it.
pub async fn bind_before_the_core(app: &App, fronts: &ListenerFronts) {
    let bound = bind_rows(app, fronts, &mut Waiting::new(), Instant::now()).await;
    if let Err(e) = bound {
        tracing::warn!(target: "prro::runtime::page_listeners", error = %e, "the page-made listeners were not read");
    }
}

/// The page-made listeners of a running service (module docs). Cheap to clone.
#[derive(Clone)]
pub struct PageListeners {
    inner: Arc<Inner>,
    firewall: Firewall,
}

struct Inner {
    app: App,
    fronts: Arc<ListenerFronts>,
    write_path: Arc<dyn WritePathEntry>,
    live: RegistryHandle,
    /// The registers the service serves since its start.
    served_at_start: HashSet<String>,
    /// One look or one change at a time: the watch loop never tries a port the settings page
    /// has just reserved.
    turn: tokio::sync::Mutex<Turn>,
    /// Why a register's listener does not serve, for the settings page.
    not_serving: Mutex<HashMap<String, NotServing>>,
}

#[derive(Default)]
struct Turn {
    /// The registers brought up since the start (the watch loop's word, [`PageListeners::sync`]).
    brought_up: HashSet<String>,
    waiting: Waiting,
    /// The day a register's [`CERTIFICATE_EXPIRES_EVENT`] was last written for.
    told: HashMap<String, NaiveDate>,
}

impl PageListeners {
    pub fn new(
        app: App,
        fronts: Arc<ListenerFronts>,
        write_path: Arc<dyn WritePathEntry>,
        live: RegistryHandle,
        served_at_start: HashSet<String>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                app,
                fronts,
                write_path,
                live,
                served_at_start,
                turn: tokio::sync::Mutex::default(),
                not_serving: Mutex::default(),
            }),
            firewall: Firewall::of_this_system(),
        }
    }

    /// The same listeners behind another firewall.
    pub fn with_firewall(self, firewall: Firewall) -> Self {
        Self { firewall, ..self }
    }

    /// The firewall of the computer they answer on.
    pub fn firewall(&self) -> &Firewall {
        &self.firewall
    }

    /// Compare the table with what is bound and serve what is not served yet. `known` — the
    /// registers the service serves now. Never an error: what fails is logged, and looked at
    /// again at the next call.
    pub async fn sync(&self, known: &HashSet<String>) {
        self.sync_at(known, Instant::now(), Utc::now()).await;
    }

    /// [`Self::sync`] at the moment `now` of the monotonic clock ([`RETRY_AFTER`] is judged by it) and
    /// `today` of the calendar (a certificate's end is).
    pub async fn sync_at(&self, known: &HashSet<String>, now: Instant, today: DateTime<Utc>) {
        let mut turn = self.inner.turn.lock().await;
        turn.brought_up = known.clone();
        self.look(&mut turn, now).await;
        self.tell_of_ends(&mut turn.told, today).await;
    }

    /// One look now, by whoever has just changed a listener's settings in this process: what was
    /// saved is in force when it returns, or [`Self::why_not_serving`] says why not. Nothing waits
    /// for its next try.
    pub async fn look_now(&self) {
        let mut turn = self.inner.turn.lock().await;
        turn.waiting.clear();
        self.look(&mut turn, Instant::now()).await;
    }

    /// Whether `fiscal_number` has a page-made listener — also one that cannot be bound now
    /// (that is said by itself).
    pub fn has(&self, fiscal_number: &str) -> bool {
        self.inner.fronts.page_port(fiscal_number).is_some()
            || self.why_not_serving(fiscal_number).is_some()
    }

    /// Why the page-made listener of `fiscal_number` does not serve, in the system's own words;
    /// `None` — it serves, or there is none.
    pub fn why_not_serving(&self, fiscal_number: &str) -> Option<String> {
        self.trouble(fiscal_number).map(|t| t.why)
    }

    /// [`Self::why_not_serving`] with what has to be put right.
    pub fn trouble(&self, fiscal_number: &str) -> Option<NotServing> {
        self.not_serving().get(fiscal_number).cloned()
    }

    /// How the listener of `fiscal_number`, of the config file or page-made, answers now; `None` — it
    /// does not answer at all.
    pub fn in_force(&self, fiscal_number: &str) -> Option<InForce> {
        let fronts = &self.inner.fronts;
        let port = fronts.port_for(fiscal_number).cloned();
        let answer = port
            .or_else(|| fronts.page_port(fiscal_number))?
            .answers()?;
        Some(InForce {
            at: answer.at,
            certificate: match &answer.speaks {
                Speaks::Http => None,
                Speaks::Https(identity) => Some(identity.about.clone()),
            },
        })
    }

    fn not_serving(&self) -> std::sync::MutexGuard<'_, HashMap<String, NotServing>> {
        self.inner
            .not_serving
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Save `reserved` as the listener of `fiscal_number` and serve it with the very socket that
    /// was reserved. Not saved — nothing changed, the port is free again. Interrupted between
    /// the two — the next look binds what is saved.
    pub(crate) async fn save_and_serve(
        &self,
        fiscal_number: &str,
        reserved: Reserved,
        actor: Option<&str>,
    ) -> Result<(), CfgAdminError> {
        let mut turn = self.inner.turn.lock().await;
        crate::admin_w4_z0::save_listener(self.inner.app.db(), fiscal_number, reserved.addr, actor)
            .await?;
        let app = &self.inner.app;
        let settings = ingress_callers::settings(app.db(), fiscal_number)
            .await
            .map_err(|e| CfgAdminError::Infrastructure(format!("who may call: {e}")))?;
        // It may not be served now: the look says why.
        if let Ok(speaks) = spoken(app, fiscal_number, settings.tls).await {
            let Reserved { addr, listener } = reserved;
            self.inner
                .fronts
                .put_page_listener(fiscal_number, addr, listener, speaks);
        }
        self.look(&mut turn, Instant::now()).await;
        Ok(())
    }

    /// Write the day's row of every served certificate a person must be told of: once a day, also
    /// after a start.
    async fn tell_of_ends(&self, told: &mut HashMap<String, NaiveDate>, now: DateTime<Utc>) {
        let today = now.date_naive();
        for (fiscal_number, identity) in self.inner.fronts.identities() {
            if !identity.about.ends_soon(now) || told.get(&fiscal_number) == Some(&today) {
                continue;
            }
            match self.tell_of_end(&fiscal_number, &identity, now).await {
                Ok(()) => drop(told.insert(fiscal_number, today)),
                Err(e) => {
                    tracing::warn!(target: "prro::runtime::page_listeners", error = %e, %fiscal_number, "a certificate's end was not written down; tried again at the next look");
                }
            }
        }
    }

    async fn tell_of_end(
        &self,
        fiscal_number: &str,
        identity: &Identity,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        let db = self.inner.app.db();
        let (event, today) = (CERTIFICATE_EXPIRES_EVENT, day(&now));
        if audit_log::said_on(db, fiscal_number, event, &today).await? {
            return Ok(());
        }
        let about = &identity.about;
        let (until, own) = (day(&about.valid_until), about.self_made);
        let over = about.valid_until <= now;
        let end = if over { "ended" } else { "ends" };
        let next = if own {
            "make a new one (`prro admin tls renew`) and give it to the calling programs"
        } else {
            "install the next one (`prro admin tls use-files`)"
        };
        let detail =
            format!("the certificate of the register's HTTPS listener {end} on {until}: {next}");
        let payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "day": today,
            "valid_until": until,
            "fingerprint": about.fingerprint,
            "self_made": own,
            "detail": detail,
        });
        audit_log::append(
            db,
            "registry",
            fiscal_number,
            event,
            Severity::Warning,
            None,
            Some(&payload.to_string()),
        )
        .await
        .map(drop)
    }

    /// One look, under `turn`.
    async fn look(&self, turn: &mut Turn, now: Instant) {
        let Inner { app, fronts, .. } = self.inner.as_ref();
        let mut not_serving = match bind_rows(app, fronts, &mut turn.waiting, now).await {
            Ok(not_bound) => not_bound,
            Err(e) => {
                tracing::warn!(target: "prro::runtime::page_listeners", error = %e, "the page-made listeners were not read; looked at again");
                return;
            }
        };
        self.serve_the_ready(turn, &mut not_serving).await;
        self.say_changes(not_serving).await;
    }

    /// Fill the slot of every bound page-made listener whose register is served: known since
    /// the start, or brought up and with its binding in the registry in force. Its payment slots
    /// are checked first, as a config-file listener's are at the start — but here a register
    /// whose slots are wrong only goes without its listener.
    async fn serve_the_ready(&self, turn: &Turn, not_serving: &mut HashMap<String, NotServing>) {
        let inner = self.inner.as_ref();
        let in_force = inner.live.current();
        let served = inner.served_at_start.iter().chain(
            turn.brought_up
                .difference(&inner.served_at_start)
                .filter(|f| in_force.get(f).is_some()),
        );
        for fiscal_number in served {
            let Some(port) = inner.fronts.page_port(fiscal_number) else {
                continue;
            };
            let activator = port.activator(&inner.app.config().ingress);
            if activator.is_active() {
                continue;
            }
            let ready = async {
                preflight_d1_slots(inner.app.db_secure(), fiscal_number).await?;
                DriverId::new(driver_id_for(fiscal_number)).map_err(anyhow::Error::from)
            }
            .await;
            let driver_id = match ready {
                Ok(driver_id) => driver_id,
                Err(e) => {
                    not_serving.insert(fiscal_number.clone(), Cause::Other.because(e));
                    continue;
                }
            };
            activator.activate(IngressState {
                main_pool: inner.app.db().clone(),
                secure_pool: inner.app.db_secure().clone(),
                listener_fn: fiscal_number.clone(),
                driver_id,
                protocol: Protocol::Rest,
                write_path: Arc::clone(&inner.write_path),
                // The status route reads the key's date from the registry in force.
                key_valid_to: None,
                registry: Some(inner.live.clone()),
            });
            tracing::info!(target: "prro::runtime::page_listeners", listener = %port.name, "the page-made listener serves its register");
            if !inner.served_at_start.contains(fiscal_number) {
                note(
                    &inner.app,
                    fiscal_number,
                    "LISTENER_ACTIVATED",
                    Severity::Info,
                    "the register's page-made listener serves it from now on, without a restart",
                )
                .await;
            }
        }
    }

    /// Keep what does not serve for the settings page, and audit what changed since the last
    /// look — so a port that stays busy is written about once, an address that cannot be taken once
    /// per pause of [`RETRY_AFTER`].
    async fn say_changes(&self, now: HashMap<String, NotServing>) {
        let before = std::mem::replace(&mut *self.not_serving(), now.clone());
        let app = &self.inner.app;
        for (fiscal_number, not_serving) in &now {
            if before.get(fiscal_number) != Some(not_serving) {
                let (event, why) = (NOT_SERVING_EVENT, &not_serving.why);
                note(app, fiscal_number, event, Severity::Error, why).await;
            }
        }
        for fiscal_number in before.keys().filter(|f| !now.contains_key(*f)) {
            let detail = "what kept the register's page-made listener from serving is gone";
            note(app, fiscal_number, RECOVERED_EVENT, Severity::Info, detail).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FN: &str = "4000000001";
    const OTHER: &str = "4000000002";

    /// The settings page at 18090, the control channel at 18091; `more` — further tables.
    fn config(enabled: bool, more: &str) -> AppConfig {
        AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"main.db\"\n\
             secure_db_path = \"secure.db\"\n\n[admin_ui]\nenabled = {enabled}\n\
             listen = \"127.0.0.1:18090\"\n\n[control]\nenabled = {enabled}\n\
             listen = \"127.0.0.1:18091\"\n{more}"
        ))
        .unwrap()
    }

    fn listener(kind: &str, port: u16) -> String {
        format!(
            "\n[[listeners]]\ntype = \"{kind}\"\nport = {port}\ndriver_id = \"drv\"\n\
             fn = \"{OTHER}\"\nlisten_addr = \"127.0.0.1\"\n"
        )
    }

    fn row(fiscal_number: &str, kind: &str, port: u16) -> RegisterListener {
        RegisterListener {
            fiscal_number: fiscal_number.into(),
            kind: kind.into(),
            listen_addr: "127.0.0.1".into(),
            port,
        }
    }

    #[test]
    fn a_port_somebody_has_clashes_and_the_registers_own_does_not() {
        let cfg = config(true, &listener("maria304_tcp", 18082));
        let rows = [
            row(OTHER, KIND_REST_HTTP, 18081),
            row(FN, KIND_REST_HTTP, 18083),
        ];
        let of_other = |port| Clash::PortOfRegister {
            port,
            fiscal_number: OTHER.into(),
        };
        for (port, expected) in [
            (18081, Some(of_other(18081))),
            (18082, Some(of_other(18082))),
            (18083, None),
            (18090, Some(Clash::PortOfGateway(18090))),
            (18091, Some(Clash::PortOfGateway(18091))),
            (18092, None),
        ] {
            assert_eq!(clash(&cfg, &rows, FN, port), expected, "{port}");
        }
        for port in [18090, 18091] {
            assert_eq!(clash(&config(false, ""), &[], FN, port), None, "{port}");
        }
    }

    #[test]
    fn a_row_of_an_unknown_kind_is_skipped_and_the_rest_are_served() {
        let rows = [
            row(OTHER, "maria304_tcp", 18081),
            row(FN, KIND_REST_HTTP, 18082),
        ];
        let set = effective(&config(true, ""), &rows);
        let unknown = Clash::UnknownKind("maria304_tcp".into());
        assert_eq!(set.skipped, vec![(rows[0].clone(), unknown)]);
        assert!(set.rest_for(OTHER).is_none());
        let served = set.rest_for(FN).expect("served");
        assert!(served.page_made);
        assert_eq!(served.address(), "127.0.0.1:18082");
        assert_eq!(served.cfg.driver_id, "pos-4000000001");
    }

    /// The lowest port a person may name, and the first one tried when the highest port in use
    /// leaves none after it.
    #[tokio::test]
    async fn the_ends_of_the_range() {
        let cfg = config(true, "");
        let below = reserve(&cfg, &[], FN, Some(1023));
        assert!(matches!(below, Err(NoPort::OutOfRange(1023))), "{below:?}");
        let lowest = reserve(&cfg, &[], FN, Some(1024));
        assert!(
            matches!(lowest, Ok(_) | Err(NoPort::Busy { .. })),
            "{lowest:?}"
        );

        let last = [row(OTHER, KIND_REST_HTTP, 65535)];
        match reserve(&cfg, &last, FN, None) {
            Ok(reserved) => assert!((18080..18110).contains(&reserved.addr.port())),
            Err(NoPort::NoneFree { first, .. }) => assert_eq!(first, 18080),
            other => panic!("{other:?}"),
        }
    }
}
