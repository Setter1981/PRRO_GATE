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
//!
//! The config file's listeners are bound once, by [`ListenerFronts::bind`]. The listeners made on
//! the settings page (`runtime::page_listeners`) join and change while the set serves
//! ([`ListenerFronts::put_page_listener`]): the same front, server, refusal, in-flight count and
//! stop — plus a stop of its own, for the one whose port was changed.
//!
//! Every listener is bound at its own address, a loopback one. It answers on the network too when
//! its register's setting says so (`runtime::page_listeners`): [`ListenerFronts::answer_at`] replaces
//! the socket on the same port, for a listener of either kind, while its connections go on.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;

use crate::config::{IngressCfg, ListenerCfg, ListenerKind};

use super::accept::{self, Limits, Order};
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
#[derive(Clone)]
pub struct FrontPort {
    pub fiscal_number: String,
    /// The listener's own address (the config file's or the table's), a loopback one.
    pub addr: SocketAddr,
    /// The supervised-task / log name of the listener (`ingress:rest:<fn>:<ip>:<port>`).
    pub name: String,
    slot: Arc<watch::Sender<Option<Router>>>,
    /// Where it answers now ([`Self::answers_at`]).
    at: Arc<Mutex<SocketAddr>>,
    orders: mpsc::Sender<Order>,
}

impl FrontPort {
    /// A listener bound at its own address `addr`, and what its server takes its orders from.
    fn new(
        fiscal_number: &str,
        addr: SocketAddr,
        slot: watch::Sender<Option<Router>>,
    ) -> (Self, mpsc::Receiver<Order>) {
        let (orders, taken) = mpsc::channel(1);
        let port = Self {
            fiscal_number: fiscal_number.to_string(),
            addr,
            name: listener_name(fiscal_number, addr),
            slot: Arc::new(slot),
            at: Arc::new(Mutex::new(addr)),
            orders,
        };
        (port, taken)
    }

    /// The address the listener answers at now: its own, or every address of the computer
    /// ([`ListenerFronts::answer_at`]).
    pub fn answers_at(&self) -> SocketAddr {
        *lock(&self.at)
    }

    /// The side that puts a core's router in this listener's slot. The `:source` names it accepts
    /// are the gateway's (`[ingress] sources`), one list for a listener of the config file and a
    /// page-made one: neither can be activated without saying it.
    pub fn activator(&self, sources: &IngressCfg) -> FrontActivator {
        FrontActivator::of(Arc::clone(&self.slot)).accepting(sources)
    }
}

/// A bound listener with its front's router, not served yet.
struct Bound {
    listener: TcpListener,
    router: Router,
    name: String,
    /// A page-made listener's own stop ([`PagePort`]); `None` — it stops with the set only.
    own_stop: Option<watch::Receiver<bool>>,
    orders: mpsc::Receiver<Order>,
}

/// A listener made on the settings page, and its own stop.
struct PagePort {
    port: FrontPort,
    stop: watch::Sender<bool>,
}

/// The listeners made on the settings page.
#[derive(Default)]
struct PagePorts {
    /// At most one per register.
    serving: Vec<PagePort>,
    /// Asked to stop because another took their place; kept while their server still holds the
    /// slot, so that [`ListenerFronts::release`] empties it too.
    replaced: Vec<PagePort>,
}

/// The set of listener fronts (module docs).
pub struct ListenerFronts {
    shared: Arc<Shared>,
    /// The config file's listeners.
    ports: Vec<FrontPort>,
    pages: Mutex<PagePorts>,
    stop: watch::Sender<bool>,
    /// Bound, not served yet; `None` once the set is open ([`Self::open`]).
    bound: Mutex<Option<Vec<Bound>>>,
    servers: Mutex<Vec<JoinHandle<()>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn listener_name(fiscal_number: &str, addr: SocketAddr) -> String {
    format!("ingress:rest:{fiscal_number}:{}:{}", addr.ip(), addr.port())
}

/// Bind a listener for the settings page. The error is the system's own — a port taken by
/// another program is a refusal the person must see. So `SO_REUSEADDR` is set only where it does
/// not hide one: on Windows it would let this socket share a port another program listens on.
pub fn bind_page_listener(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let socket = if addr.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(cfg!(not(windows)))?;
    socket.bind(addr)?;
    socket.listen(1024)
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
            let (port, orders) = FrontPort::new(&fiscal_number, addr, slot);
            waiting.push(Bound {
                listener,
                router: front_router(Arc::clone(&shared), current, fiscal_number.clone()),
                name: port.name.clone(),
                own_stop: None,
                orders,
            });
            tracing::info!(
                target: "prro::runtime::ingress",
                fiscal_number = %fiscal_number,
                %addr,
                "RS-2 ingress listener bound"
            );
            ports.push(port);
        }
        Ok(Self {
            shared,
            ports,
            pages: Mutex::default(),
            stop,
            bound: Mutex::new(Some(waiting)),
            servers: Mutex::new(Vec::new()),
        })
    }

    /// Start serving the bound listeners (once; a second call does nothing). Until then a
    /// connection waits in the listener's backlog, as it did before a supervisor spawned its
    /// ingress servers.
    pub fn open(&self) {
        let waiting = lock(&self.bound).take();
        for bound in waiting.into_iter().flatten() {
            self.start(bound);
        }
    }

    /// Serve one bound listener from now on.
    fn start(&self, bound: Bound) {
        self.shared.lock().servers_live += 1;
        let server = spawn_server(bound, Arc::clone(&self.shared), self.stop.subscribe());
        let mut servers = lock(&self.servers);
        servers.retain(|s| !s.is_finished());
        servers.push(server);
    }

    /// The config file's listeners, in config order.
    pub fn ports(&self) -> &[FrontPort] {
        &self.ports
    }

    /// The config file's listener of `fiscal_number`, if any.
    pub fn port_for(&self, fiscal_number: &str) -> Option<&FrontPort> {
        self.ports.iter().find(|p| p.fiscal_number == fiscal_number)
    }

    /// The listener of `fiscal_number` made on the settings page, if one is bound.
    pub fn page_port(&self, fiscal_number: &str) -> Option<FrontPort> {
        lock(&self.pages)
            .serving
            .iter()
            .find(|p| p.port.fiscal_number == fiscal_number)
            .map(|p| p.port.clone())
    }

    /// Take `listener`, bound at `addr`, as the page-made listener of `fiscal_number`; it serves
    /// at once when the set is open. One the register had before is replaced in this order: the
    /// new one answers — through the router the old one answers with — and only then the old one
    /// is asked to stop: no new connection there, an idle one closed, a request being answered
    /// finishes (axum's graceful shutdown), and the set's stop still waits for it
    /// ([`Self::quiesced`] — one in-flight count for all).
    pub fn put_page_listener(&self, fiscal_number: &str, addr: SocketAddr, listener: TcpListener) {
        let mut pages = lock(&self.pages);
        let old = pages
            .serving
            .iter()
            .position(|p| p.port.fiscal_number == fiscal_number)
            .map(|at| pages.serving.remove(at));
        let served_by = old.as_ref().and_then(|p| p.port.slot.borrow().clone());
        let (slot, current) = watch::channel(served_by);
        let (stop, own_stop) = watch::channel(false);
        let (port, orders) = FrontPort::new(fiscal_number, addr, slot);
        tracing::info!(
            target: "prro::runtime::ingress",
            %fiscal_number,
            %addr,
            "the register's page-made listener is bound"
        );
        let bound = Bound {
            listener,
            router: front_router(Arc::clone(&self.shared), current, fiscal_number.to_string()),
            name: port.name.clone(),
            own_stop: Some(own_stop),
            orders,
        };
        let now = match lock(&self.bound).as_mut() {
            Some(waiting) => {
                waiting.push(bound);
                None
            }
            None => Some(bound),
        };
        if let Some(bound) = now {
            self.start(bound);
        }
        pages.serving.push(PagePort { port, stop });
        if let Some(old) = old {
            old.stop.send_replace(true);
            pages.replaced.retain(|p| !p.port.slot.is_closed());
            pages.replaced.push(old);
        }
    }

    /// Have the listener `port` of this set answer at `to` — another address on its own port —
    /// from now on ([`accept`]: the socket is replaced with nothing awaited in between; the open
    /// connections and the requests being answered go on). `Err` — `to` cannot be bound: the
    /// listener answers where it did.
    pub async fn answer_at(&self, port: &FrontPort, to: SocketAddr) -> std::io::Result<()> {
        if port.answers_at() == to {
            return Ok(());
        }
        if let Some(moved) = self.answer_at_before_it_is_served(port, to) {
            return moved;
        }
        let gone = || std::io::Error::other("the listener does not serve any more");
        let (done, moved) = oneshot::channel();
        let order = Order {
            to,
            at: Arc::clone(&port.at),
            done,
        };
        port.orders.send(order).await.map_err(|_| gone())?;
        moved.await.map_err(|_| gone())?
    }

    /// [`Self::answer_at`] for a listener whose server is not started yet; `None` — it is.
    fn answer_at_before_it_is_served(
        &self,
        port: &FrontPort,
        to: SocketAddr,
    ) -> Option<std::io::Result<()>> {
        let mut bound = lock(&self.bound);
        let waiting = bound.as_mut()?;
        let at = waiting.iter().position(|b| b.name == port.name)?;
        let Bound {
            listener,
            router,
            name,
            own_stop,
            orders,
        } = waiting.remove(at);
        Some(match accept::moved(listener, to) {
            Ok((listener, moved)) => {
                waiting.push(Bound {
                    listener,
                    router,
                    name,
                    own_stop,
                    orders,
                });
                if moved.is_ok() {
                    *lock(&port.at) = to;
                }
                moved
            }
            // As a server that ended by itself: the round fails and is started anew.
            Err(lost) => {
                self.shared.lock().died = true;
                self.shared.changed.notify_waiters();
                Err(lost)
            }
        })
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
        let pages = lock(&self.pages);
        let page_made = pages.serving.iter().chain(&pages.replaced).map(|p| &p.port);
        for port in self.ports.iter().chain(page_made) {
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

/// Resolves once `stop` is true (or its sender is gone).
async fn asked_to_stop(mut stop: watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            break;
        }
    }
}

fn spawn_server(bound: Bound, shared: Arc<Shared>, stop: watch::Receiver<bool>) -> JoinHandle<()> {
    let Bound {
        listener,
        router,
        name,
        own_stop,
        orders,
    } = bound;
    tokio::spawn(async move {
        let (asked, asked_itself) = (stop.clone(), own_stop.clone());
        let stopped = async move {
            match own_stop {
                Some(own_stop) => tokio::select! {
                    () = asked_to_stop(stop) => {}
                    () = asked_to_stop(own_stop) => {}
                },
                None => asked_to_stop(stop).await,
            }
        };
        let served =
            accept::serve_with_orders(listener, router, Limits::DEFAULT, orders, stopped).await;
        if let Err(e) = &served {
            tracing::error!(target: "prro::runtime::ingress", listener = %name, error = %e, "ingress listener stopped with an error");
        }
        {
            let mut st = shared.lock();
            st.servers_live = st.servers_live.saturating_sub(1);
            if !*asked.borrow() && !asked_itself.is_some_and(|own| *own.borrow()) {
                st.died = true;
            }
        }
        shared.changed.notify_waiters();
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FN: &str = "4000000001";

    fn put(fronts: &ListenerFronts) {
        let listener = bind_page_listener("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();
        fronts.put_page_listener(FN, addr, listener);
        let port = fronts.page_port(FN).unwrap();
        assert_eq!(port.addr, addr);
        port.slot.send_replace(Some(Router::new()));
    }

    /// A replaced listener is kept while its server still holds its slot — so a stopping core
    /// is let go of by it too — and forgotten once that server ended; which is no death.
    #[tokio::test]
    async fn a_replaced_listener_is_released_with_the_rest_and_forgotten_once_it_ended() {
        let fronts = ListenerFronts::bind(&[], None, None).await.unwrap();
        fronts.open();
        // No server ran in between: this test's thread is the runtime's only one.
        (0..3).for_each(|_| put(&fronts));
        assert_eq!(lock(&fronts.pages).replaced.len(), 2);
        assert_eq!(lock(&fronts.servers).len(), 3);
        fronts.release();
        {
            let pages = lock(&fronts.pages);
            for p in pages.serving.iter().chain(&pages.replaced) {
                assert!(p.port.slot.borrow().is_none(), "{}", p.port.name);
            }
        }

        while fronts.shared.lock().servers_live > 1 {
            tokio::task::yield_now().await;
        }
        put(&fronts);
        assert_eq!(lock(&fronts.pages).replaced.len(), 1);
        assert!(!fronts.shared.lock().died);
    }
}
