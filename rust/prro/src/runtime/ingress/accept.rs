//! The server of an ingress listener: it takes the connections of one socket and serves a router on
//! them, as `axum::serve` does (its graceful stop included), and adds what a listener needs before a
//! computer other than this one may reach it:
//!
//! * **limits** ([`Limits`]) — how long a request's headers and its body may take, and how many
//!   connections are served at once: in all, and to callers on other computers. There is NO limit on
//!   answering: a document's answer may take as long as the tax service does, and an answer cut short
//!   is a lost answer for the calling program;
//! * **where a request came from** ([`Connection`]) — put on every request, for
//!   [`super::callers`];
//! * **another address on the same port** ([`Order`]) — the socket is replaced while the connections
//!   go on. The same port cannot be bound twice (`0.0.0.0:P` beside `127.0.0.1:P`), so the old
//!   socket is closed first and the new one is bound in the next statement, with nothing awaited
//!   between them; one that cannot be bound leaves the old address in force. If another program took
//!   that one in between too, the listener is left without a socket and waits for the next order: one
//!   register's port is not a reason to stop the gateway.
//!
//! HTTP/1.1 only, as every calling program speaks.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::{Extension, Router};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};

use super::callers::Said;
use super::fronts::bind_page_listener;

/// What one listener lets its callers take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// From the moment a connection waits for a request until its headers are read whole; so also
    /// how long a connection may stay open with nothing asked.
    pub headers: Duration,
    /// Reading a request's body, from its headers on.
    pub body: Duration,
    /// Connections served at once; the next one waits in the system's queue until one ends.
    pub connections: usize,
    /// Of [`Self::connections`], the places no other computer gets. One that comes when the rest are
    /// taken is closed at once: it must not wait in the queue this computer's programs stand in.
    pub kept_for_this_computer: usize,
    /// The places one address of another computer may hold; its next connection is closed at once.
    pub from_one_address: usize,
}

impl Limits {
    /// * `headers`, 120 s — longer than calling programs keep an unused connection of their own
    ///   (.NET: 100 s), so it is the program that closes it, and a document is not sent into a
    ///   connection the gateway is just closing.
    /// * `body`, 60 s — a receipt is a few KB, the most a request may have is 1 MiB: a minute is
    ///   enough on a bad link.
    /// * `connections`, 128 — a register has a few calling programs with a connection or two each;
    ///   128 bodies of 1 MiB still fit into the memory of a till's computer.
    /// * `kept_for_this_computer`, 16 — enough for every program of the gateway's own computer: one
    ///   port serves it and the network, and a fault on another computer must not stop its till.
    /// * `from_one_address`, 32 — far above what a till needs, also when several stand behind one
    ///   address; and one computer that never closes its connections leaves the others most of them.
    pub const DEFAULT: Limits = Limits {
        headers: Duration::from_secs(120),
        body: Duration::from_secs(60),
        connections: 128,
        kept_for_this_computer: 16,
        from_one_address: 32,
    };
}

/// The connection a request came by, as a request extension. A router called without this server
/// (a test) has none.
#[derive(Debug, Clone, Copy)]
pub struct Connection {
    pub peer: SocketAddr,
    /// Taken by a socket that answers on the network, not on this computer only. The listener's
    /// address says so, never the caller's.
    pub on_network: bool,
    pub limits: Limits,
}

/// An order to answer at `to` instead ([`super::fronts::ListenerFronts::answer_at`]).
pub(super) struct Order {
    pub to: SocketAddr,
    /// The listener's own address ([`moved`]).
    pub own: SocketAddr,
    /// Where the listener answers now: changed before `done` is told.
    pub at: Arc<Mutex<Option<SocketAddr>>>,
    pub done: oneshot::Sender<io::Result<()>>,
}

/// Bind `to` in place of `listener`. `Err` — `to` cannot be bound: the socket is at the old address
/// again (a listener that had none — at `own`), and `None` when that cannot be bound either.
pub(super) fn moved(
    listener: Option<TcpListener>,
    to: SocketAddr,
    own: SocketAddr,
) -> (Option<TcpListener>, io::Result<()>) {
    let from = address_of(&listener).unwrap_or(own);
    drop(listener);
    match bind_page_listener(to) {
        Ok(new) => (Some(new), Ok(())),
        Err(why) => (bind_page_listener(from).ok(), Err(why)),
    }
}

/// Where `listener` answers; `None` — nowhere.
pub(super) fn address_of(listener: &Option<TcpListener>) -> Option<SocketAddr> {
    listener.as_ref().and_then(|l| l.local_addr().ok())
}

/// Serve `router` on `listener` until `stop` resolves; then no new connection is taken, an idle one
/// is closed, and a request being answered finishes.
pub async fn serve(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    stop: impl Future<Output = ()>,
) {
    let (_, nobody) = mpsc::channel(1);
    serve_with_orders(Some(listener), router, limits, nobody, stop).await;
}

pub(super) async fn serve_with_orders(
    listener: Option<TcpListener>,
    router: Router,
    limits: Limits,
    orders: mpsc::Receiver<Order>,
    stop: impl Future<Output = ()>,
) {
    let places = Places::of(limits);
    let (closing, _) = watch::channel(false);
    take_connections(listener, router, limits, orders, stop, &places, &closing).await;
    closing.send_replace(true);
    // Every connection gives its place back when it ends.
    for _ in 0..limits.connections {
        match places.all.acquire().await {
            Ok(place) => place.forget(),
            Err(_) => break,
        }
    }
}

async fn take_connections(
    mut listener: Option<TcpListener>,
    router: Router,
    limits: Limits,
    mut orders: mpsc::Receiver<Order>,
    stop: impl Future<Output = ()>,
    places: &Places,
    closing: &watch::Sender<bool>,
) {
    tokio::pin!(stop);
    loop {
        tokio::select! {
            () = &mut stop => return,
            Some(Order { to, own, at, done }) = orders.recv() => {
                let (now, result) = moved(listener, to, own);
                listener = now;
                *lock(&at) = address_of(&listener);
                let _ = done.send(result);
            }
            (place, stream, peer) = next(listener.as_ref(), places) => {
                // An address that cannot be told is taken for the network's.
                let on_network = !address_of(&listener).is_some_and(|at| at.ip().is_loopback());
                let from = Connection { peer, on_network, limits };
                tokio::spawn(converse(stream, router.clone(), from, place, closing.subscribe()));
            }
        }
    }
}

/// The next connection that has a place. Without a socket there is none.
async fn next(
    listener: Option<&TcpListener>,
    places: &Places,
) -> (Place, TcpStream, SocketAddr) {
    let Some(listener) = listener else {
        return std::future::pending().await;
    };
    let place = match Arc::clone(&places.all).acquire_owned().await {
        Ok(place) => place,
        // Never closed.
        Err(_) => std::future::pending().await,
    };
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let ip = peer.ip().to_canonical();
                if ip.is_loopback() {
                    return ((place, None), stream, peer);
                }
                match Guests::seat(&places.guests, ip, places.limits, Instant::now()) {
                    Some(guest) => return ((place, Some(guest)), stream, peer),
                    None => drop(stream),
                }
            }
            // The caller's own hurry; the next one is waited for.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                ) => {}
            // As axum does: the process may be out of files for a moment.
            Err(e) => {
                tracing::error!(target: "prro::runtime::ingress", error = %e, "a connection could not be accepted");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// The places of one listener.
struct Places {
    all: Arc<Semaphore>,
    guests: Arc<Mutex<Guests>>,
    limits: Limits,
}

impl Places {
    fn of(limits: Limits) -> Self {
        Self {
            all: Arc::new(Semaphore::new(limits.connections)),
            guests: Arc::default(),
            limits,
        }
    }
}

/// A connection's place, given back when it ends: one of all, and — a caller on another computer —
/// one of theirs.
type Place = (OwnedSemaphorePermit, Option<Guest>);

/// The places callers on other computers hold, by address.
#[derive(Default)]
struct Guests {
    held: HashMap<IpAddr, usize>,
    said: Said,
}

struct Guest {
    ip: IpAddr,
    guests: Arc<Mutex<Guests>>,
}

impl Guests {
    /// A place for one more connection from `ip`; `None` — there is none for it, and that is said in
    /// the program's log once in a while per address.
    fn seat(
        guests: &Arc<Mutex<Guests>>,
        ip: IpAddr,
        limits: Limits,
        now: Instant,
    ) -> Option<Guest> {
        let mut this = lock(guests);
        let all: usize = this.held.values().sum();
        let own = this.held.get(&ip).copied().unwrap_or(0);
        let for_guests = limits
            .connections
            .saturating_sub(limits.kept_for_this_computer);
        if all < for_guests && own < limits.from_one_address {
            this.held.insert(ip, own + 1);
            return Some(Guest {
                ip,
                guests: Arc::clone(guests),
            });
        }
        if this.said.is_new("NO_PLACE", Some(&ip.to_string()), now) {
            tracing::warn!(
                target: "prro::runtime::ingress",
                peer = %ip,
                held_by_it = own,
                held_by_other_computers = all,
                "a connection from another computer was closed: it has no place left"
            );
        }
        None
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        let mut guests = lock(&self.guests);
        if let Some(held) = guests.held.get_mut(&self.ip) {
            *held -= 1;
            if *held == 0 {
                guests.held.remove(&self.ip);
            }
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// One connection, until it ends.
async fn converse(
    stream: TcpStream,
    router: Router,
    from: Connection,
    place: Place,
    mut closing: watch::Receiver<bool>,
) {
    let _place = place;
    let mut http = auto::Builder::new(TokioExecutor::new()).http1_only();
    http.http1()
        .timer(TokioTimer::new())
        .header_read_timeout(from.limits.headers);
    let service = TowerToHyperService::new(router.layer(Extension(from)));
    let connection = http.serve_connection(TokioIo::new(stream), service);
    tokio::pin!(connection);
    let asked_to_close = async {
        let _ = closing.wait_for(|closing| *closing).await;
    };
    let ended = tokio::select! {
        ended = connection.as_mut() => ended,
        () = asked_to_close => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    if let Err(e) = ended {
        tracing::debug!(target: "prro::runtime::ingress", peer = %from.peer, error = %e, "a connection ended with an error");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One address may fill its own share and no more; the others still get theirs, up to what is
    /// kept for this computer; a place comes back when its connection ends.
    #[test]
    fn the_places_of_other_computers() {
        let guests = Arc::default();
        let seat = |last: u8| {
            let ip = IpAddr::from([192, 0, 2, last]);
            Guests::seat(&guests, ip, Limits::DEFAULT, Instant::now())
        };
        let mut first: Vec<Guest> = (0..32).map(|_| seat(1).expect("its share")).collect();
        assert!(seat(1).is_none(), "the 33rd connection of one address");
        let mut others: Vec<Guest> = (0..80)
            .map(|n| seat(2 + n / 32).expect("another address has its own share"))
            .collect();
        assert!(seat(9).is_none(), "112 in all: 16 are kept");

        others.pop();
        assert!(seat(1).is_none(), "its own share is still full");
        let ninth = seat(9).expect("a place came back");
        assert!(seat(9).is_none());
        first.pop();
        assert!(seat(1).is_some());

        drop((first, others, ninth));
        assert!(lock(&guests).held.is_empty(), "nothing is kept of the gone");
    }
}
