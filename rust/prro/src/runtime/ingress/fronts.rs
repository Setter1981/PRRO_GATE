//! The listener fronts: the `RestHttp` listeners bound and served by an owner that may outlive
//! one core (one [`crate::App`] and its supervisor round), so that a client always gets an
//! answer while the core is away — before it serves, or after it was stopped.
//!
//! Every listener is served through a front ([`super::server::front`]'s mechanism): a router in
//! the front's slot answers when it is there, an empty slot answers `503 FN_NOT_PROVISIONED`.
//! On top of that the set has ONE general switch, a **fixed refusal** ([`FixedRefusal`]): while
//! it is in force, every route of every listener answers it — `503`, its code, a `Retry-After`
//! header and its text — and touches nothing else: no pool, no write path, no inbox. The core
//! knows nothing of why a refusal is in force; whoever owns the fronts says which and when:
//!
//! * [`ListenerFronts::bind`] may start with one (the owner's "not serving yet");
//! * [`ListenerFronts::serve`] — the core serves: its routers are in the slots, the refusal is
//!   lifted;
//! * [`ListenerFronts::refuse`] — from now on every request gets the refusal; a request already
//!   handed to a core's router finishes with it (it holds its own copy of that router).
//!
//! What a core waits for when it stops ([`ListenerFronts::quiesced`]): no request can reach it
//! any more — a refusal is in force, or every listener stopped serving — and none it was handed
//! is still being answered. The core's graceful stop waits for that under its one shared grace,
//! as it waited for its own ingress servers before (frozen invariant #9).
//!
//! The in-flight count and the refusal live under one mutex, read and written synchronously at
//! a request's entry: a request either saw the refusal, or was counted before the refusal could
//! be put in force — so after [`ListenerFronts::refuse`] returns, nothing new is forwarded, and
//! [`ListenerFronts::quiesced`] sees every request that was.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;

use crate::config::{ListenerCfg, ListenerKind};

use super::dto::PendingRestart;
use super::server::{adapter_error, forward, not_provisioned, FrontActivator};

/// A refusal every route answers while it is in force ([`ListenerFronts::refuse`]): HTTP `503`,
/// `code` as the error envelope's `error_code`, `message` as its `error_message`, and
/// `Retry-After: retry_after_secs`. Nothing was taken: the client repeats the same request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedRefusal {
    pub code: &'static str,
    pub retry_after_secs: u32,
    pub message: &'static str,
}

/// The answer of a fixed refusal: `503`, the usual error envelope, `Retry-After`.
pub fn refusal_response(refusal: &FixedRefusal) -> Response {
    let mut response = adapter_error(
        StatusCode::SERVICE_UNAVAILABLE,
        refusal.code,
        refusal.message.to_string(),
    );
    response
        .headers_mut()
        .insert(RETRY_AFTER, HeaderValue::from(refusal.retry_after_secs));
    response
}

/// What the status route adds of the serving process's own state
/// ([`super::dto::StatusResponse::pending_restart`]): handed to every request a front forwards,
/// as a request extension. A listener served without a front has none.
#[derive(Clone)]
pub struct StatusNotes(watch::Receiver<Option<PendingRestart>>);

impl StatusNotes {
    pub fn new(notes: watch::Receiver<Option<PendingRestart>>) -> Self {
        Self(notes)
    }

    /// The restart that waits now, if any.
    pub fn pending_restart(&self) -> Option<PendingRestart> {
        self.0.borrow().clone()
    }
}

#[derive(Debug, Default)]
struct State {
    refusal: Option<FixedRefusal>,
    /// Requests handed to a core's router and not answered yet.
    in_flight: usize,
    /// Listener servers still running.
    servers_live: usize,
    /// A server ended without being asked to.
    died: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Notify,
    notes: Option<StatusNotes>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// A request handed to a core's router, counted until its answer is done (or the client left).
struct InFlight(Arc<Shared>);

impl Drop for InFlight {
    fn drop(&mut self) {
        {
            let mut st = self.0.lock();
            st.in_flight = st.in_flight.saturating_sub(1);
        }
        self.0.changed.notify_waiters();
    }
}

/// What a request gets at a front's entry, decided synchronously under the set's mutex.
enum Entry {
    Refuse(FixedRefusal),
    NotProvisioned,
    Forward(Router, InFlight),
}

fn enter(shared: &Arc<Shared>, slot: &watch::Receiver<Option<Router>>) -> Entry {
    let mut st = shared.lock();
    if let Some(refusal) = st.refusal {
        return Entry::Refuse(refusal);
    }
    // The router in force for this request; the borrow ends here, before any await.
    let inner = slot.borrow().clone();
    match inner {
        Some(router) => {
            st.in_flight += 1;
            Entry::Forward(router, InFlight(Arc::clone(shared)))
        }
        None => Entry::NotProvisioned,
    }
}

fn front_router(
    shared: Arc<Shared>,
    slot: watch::Receiver<Option<Router>>,
    fiscal_number: String,
) -> Router {
    Router::new().fallback(move |mut request: axum::extract::Request| {
        let entry = enter(&shared, &slot);
        let notes = shared.notes.clone();
        let fiscal_number = fiscal_number.clone();
        async move {
            match entry {
                Entry::Refuse(refusal) => refusal_response(&refusal),
                Entry::NotProvisioned => not_provisioned(&fiscal_number),
                Entry::Forward(inner, counted) => {
                    if let Some(notes) = notes {
                        request.extensions_mut().insert(notes);
                    }
                    let response = forward(inner, request).await;
                    drop(counted);
                    response
                }
            }
        }
    })
}

/// One bound listener of the set: its fiscal number, address, and the slot its core fills.
pub struct FrontPort {
    pub fiscal_number: String,
    pub addr: SocketAddr,
    /// The supervised-task / log name of the listener (`ingress:rest:<fn>:<ip>:<port>`).
    pub name: String,
    slot: Arc<watch::Sender<Option<Router>>>,
}

impl FrontPort {
    /// The side that puts a core's router in this listener's slot.
    pub fn activator(&self) -> FrontActivator {
        FrontActivator::of(Arc::clone(&self.slot))
    }
}

/// The set of listener fronts (module docs).
pub struct ListenerFronts {
    shared: Arc<Shared>,
    ports: Vec<FrontPort>,
    stop: watch::Sender<bool>,
    /// Bound, not served yet ([`Self::open`]): `(listener, its front's router, its name)`.
    bound: Mutex<Vec<(TcpListener, Router, String)>>,
    servers: Mutex<Vec<JoinHandle<()>>>,
}

/// Bind one `RestHttp` listener as the supervisor always did: `SO_REUSEADDR` (a restart that
/// races a connection in TIME_WAIT must still re-bind the loopback port), then `listen`.
pub fn bind_listener(addr: SocketAddr) -> anyhow::Result<TcpListener> {
    let socket = if addr.is_ipv4() {
        tokio::net::TcpSocket::new_v4()
    } else {
        tokio::net::TcpSocket::new_v6()
    }
    .map_err(|e| anyhow::anyhow!("RS-2 ingress socket {addr}: {e}"))?;
    socket
        .set_reuseaddr(true)
        .map_err(|e| anyhow::anyhow!("RS-2 ingress set_reuseaddr {addr}: {e}"))?;
    socket
        .bind(addr)
        .map_err(|e| anyhow::anyhow!("RS-2 ingress bind {addr}: {e}"))?;
    socket
        .listen(1024)
        .map_err(|e| anyhow::anyhow!("RS-2 ingress listen {addr}: {e}"))
}

impl ListenerFronts {
    /// Bind every `RestHttp` listener of `listeners` and serve it through a front. With
    /// `until_served`, every route answers that refusal until [`Self::serve`]; without, the
    /// fronts answer as empty fronts do until a core fills them. `notes` — what the status route
    /// adds of the owner's state ([`StatusNotes`]). The config checks the supervisor makes
    /// before it binds (the loopback guard, one front per fiscal number) are made here too: a
    /// listener that may not bind fails the whole set, nothing stays bound.
    pub async fn bind(
        listeners: &[ListenerCfg],
        until_served: Option<FixedRefusal>,
        notes: Option<watch::Receiver<Option<PendingRestart>>>,
    ) -> anyhow::Result<Self> {
        crate::config::validate_rs2_loopback_binds(listeners)
            .map_err(|e| anyhow::anyhow!("RS-2 ingress loopback guard: {e}"))?;
        let rest: Vec<&ListenerCfg> = listeners
            .iter()
            .filter(|l| l.kind == ListenerKind::RestHttp)
            .collect();
        let mut seen = std::collections::HashSet::new();
        for l in &rest {
            if !seen.insert(l.fiscal_number.as_str()) {
                anyhow::bail!(
                    "RS-2 ingress: duplicate RestHttp listener for fn {} — exactly one \
                     ingress front per fiscal_number is allowed (single-writer invariant)",
                    l.fiscal_number
                );
            }
        }
        let mut bound = Vec::with_capacity(rest.len());
        for l in rest {
            let ip = l
                .bind_ip()
                .map_err(|e| anyhow::anyhow!("RS-2 ingress bind: {e}"))?;
            let addr = SocketAddr::new(ip, l.port);
            bound.push((l.fiscal_number.clone(), addr, bind_listener(addr)?));
        }
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                refusal: until_served,
                ..State::default()
            }),
            changed: Notify::new(),
            notes: notes.map(StatusNotes::new),
        });
        let (stop, _) = watch::channel(false);
        let mut ports = Vec::with_capacity(bound.len());
        let mut waiting = Vec::with_capacity(bound.len());
        for (fiscal_number, addr, listener) in bound {
            let (slot, current) = watch::channel(None::<Router>);
            let name = format!(
                "ingress:rest:{}:{}:{}",
                fiscal_number,
                addr.ip(),
                addr.port()
            );
            let router = front_router(Arc::clone(&shared), current, fiscal_number.clone());
            waiting.push((listener, router, name.clone()));
            tracing::info!(
                target: "prro::runtime::ingress",
                fiscal_number = %fiscal_number,
                %addr,
                "RS-2 ingress listener bound"
            );
            ports.push(FrontPort {
                fiscal_number,
                addr,
                name,
                slot: Arc::new(slot),
            });
        }
        Ok(Self {
            shared,
            ports,
            stop,
            bound: Mutex::new(waiting),
            servers: Mutex::new(Vec::new()),
        })
    }

    /// Start serving the bound listeners (once; a second call does nothing). Until then a
    /// connection waits in the listener's backlog, as it did before a supervisor spawned its
    /// ingress servers.
    pub fn open(&self) {
        let bound: Vec<_> = self
            .bound
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        if bound.is_empty() {
            return;
        }
        self.shared.lock().servers_live += bound.len();
        let mut servers = self.servers.lock().unwrap_or_else(|p| p.into_inner());
        for (listener, router, name) in bound {
            servers.push(spawn_server(
                listener,
                router,
                Arc::clone(&self.shared),
                self.stop.subscribe(),
                name,
            ));
        }
    }

    /// The bound listeners, in config order.
    pub fn ports(&self) -> &[FrontPort] {
        &self.ports
    }

    /// The bound listener of `fiscal_number`, if any.
    pub fn port_for(&self, fiscal_number: &str) -> Option<&FrontPort> {
        self.ports.iter().find(|p| p.fiscal_number == fiscal_number)
    }

    /// From now on every route of every listener answers `refusal` (module docs). A request
    /// already handed to a core's router finishes with it.
    pub fn refuse(&self, refusal: FixedRefusal) {
        self.shared.lock().refusal = Some(refusal);
        self.shared.changed.notify_waiters();
    }

    /// The refusal in force, if any.
    pub fn refusal(&self) -> Option<FixedRefusal> {
        self.shared.lock().refusal
    }

    /// The core serves: the refusal is lifted; every listener answers through its slot.
    pub fn serve(&self) {
        self.shared.lock().refusal = None;
        self.shared.changed.notify_waiters();
    }

    /// Requests handed to a core's router and not answered yet.
    pub fn in_flight(&self) -> usize {
        self.shared.lock().in_flight
    }

    fn is_quiesced(&self) -> bool {
        let st = self.shared.lock();
        (st.refusal.is_some() || st.servers_live == 0) && st.in_flight == 0
    }

    /// Resolves once no request can reach a core any more — a refusal is in force, or every
    /// listener stopped serving — and none handed to one is still being answered.
    pub async fn quiesced(&self) {
        loop {
            let notified = self.shared.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_quiesced() {
                return;
            }
            notified.await;
        }
    }

    /// Resolves if a listener's server ends without having been asked to stop
    /// ([`Self::stop_servers`]) — never otherwise.
    pub async fn died(&self) {
        loop {
            let notified = self.shared.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.shared.lock().died {
                return;
            }
            notified.await;
        }
    }

    /// Empty every slot: the routers a core put there are dropped (and with them what they hold
    /// of that core). A request already forwarded keeps its own copy. An empty slot answers
    /// `503 FN_NOT_PROVISIONED` unless a refusal is in force.
    pub fn release(&self) {
        for port in &self.ports {
            port.slot.send_replace(None);
        }
    }

    /// The listeners stop serving: no new connection is accepted, an idle one is closed, a
    /// request being answered finishes (axum's graceful shutdown).
    pub fn stop_servers(&self) {
        self.stop.send_replace(true);
    }
}

impl Drop for ListenerFronts {
    /// Whatever still serves ends with the set: its owner is gone (a refusal or an empty front
    /// holds no ledger access, and a core's stop already waited for what it was handed).
    fn drop(&mut self) {
        self.stop.send_replace(true);
        let servers = self.servers.get_mut().unwrap_or_else(|p| p.into_inner());
        for server in servers.drain(..) {
            server.abort();
        }
    }
}

fn spawn_server(
    listener: TcpListener,
    router: Router,
    shared: Arc<Shared>,
    mut stop: watch::Receiver<bool>,
    name: String,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let asked = stop.clone();
        let served = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                while !*stop.borrow_and_update() {
                    if stop.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
        if let Err(e) = &served {
            tracing::error!(target: "prro::runtime::ingress", listener = %name, error = %e, "ingress listener stopped with an error");
        }
        {
            let mut st = shared.lock();
            st.servers_live = st.servers_live.saturating_sub(1);
            if !*asked.borrow() {
                st.died = true;
            }
        }
        shared.changed.notify_waiters();
    })
}
