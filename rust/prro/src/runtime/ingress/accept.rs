//! The server of an ingress listener: it takes the connections of one socket and serves a router on
//! them, as `axum::serve` does (its graceful stop included), and adds what a listener needs before a
//! computer other than this one may reach it:
//!
//! * **limits** ([`Limits`]) — how long a request's headers and its body may take, and how many
//!   connections are served at once. There is NO limit on answering: a document's answer may take as
//!   long as the tax service does, and an answer cut short is a lost answer for the calling program;
//! * **where a request came from** ([`Connection`]) — put on every request, for
//!   [`super::callers`];
//! * **another address on the same port** ([`Order`]) — the socket is replaced while the connections
//!   go on. The same port cannot be bound twice (`0.0.0.0:P` beside `127.0.0.1:P`), so the old
//!   socket is closed first and the new one is bound in the next statement, with nothing awaited
//!   between them; one that cannot be bound leaves the old address in force.
//!
//! HTTP/1.1 only, as every calling program speaks.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Extension, Router};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};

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
}

impl Limits {
    /// * `headers`, 120 s — longer than calling programs keep an unused connection of their own
    ///   (.NET: 100 s), so it is the program that closes it, and a document is not sent into a
    ///   connection the gateway is just closing.
    /// * `body`, 60 s — a receipt is a few KB, the most a request may have is 1 MiB: a minute is
    ///   enough on a bad link.
    /// * `connections`, 128 — a register has a few calling programs with a connection or two each;
    ///   128 bodies of 1 MiB still fit into the memory of a till's computer.
    pub const DEFAULT: Limits = Limits {
        headers: Duration::from_secs(120),
        body: Duration::from_secs(60),
        connections: 128,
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
    /// Where the listener answers now: changed before `done` is told.
    pub at: Arc<Mutex<SocketAddr>>,
    pub done: oneshot::Sender<io::Result<()>>,
}

/// Bind `to` in place of `listener`. The outer error: neither the new address nor the old one could
/// be bound, there is no listener any more. The inner one: the old address is in force again.
pub(super) fn moved(
    listener: TcpListener,
    to: SocketAddr,
) -> io::Result<(TcpListener, io::Result<()>)> {
    let from = listener.local_addr()?;
    drop(listener);
    match bind_page_listener(to) {
        Ok(new) => Ok((new, Ok(()))),
        Err(why) => bind_page_listener(from).map(|old| (old, Err(why))),
    }
}

/// Serve `router` on `listener` until `stop` resolves; then no new connection is taken, an idle one
/// is closed, and a request being answered finishes. `Err` — the socket was lost.
pub async fn serve(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    stop: impl Future<Output = ()>,
) -> io::Result<()> {
    let (_, nobody) = mpsc::channel(1);
    serve_with_orders(listener, router, limits, nobody, stop).await
}

pub(super) async fn serve_with_orders(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    orders: mpsc::Receiver<Order>,
    stop: impl Future<Output = ()>,
) -> io::Result<()> {
    let seats = Arc::new(Semaphore::new(limits.connections));
    let (closing, _) = watch::channel(false);
    let ended = take_connections(listener, router, limits, orders, stop, &seats, &closing).await;
    closing.send_replace(true);
    // Every connection gives its seat back when it ends.
    for _ in 0..limits.connections {
        match seats.acquire().await {
            Ok(seat) => seat.forget(),
            Err(_) => break,
        }
    }
    ended
}

async fn take_connections(
    mut listener: TcpListener,
    router: Router,
    limits: Limits,
    mut orders: mpsc::Receiver<Order>,
    stop: impl Future<Output = ()>,
    seats: &Arc<Semaphore>,
    closing: &watch::Sender<bool>,
) -> io::Result<()> {
    tokio::pin!(stop);
    loop {
        tokio::select! {
            () = &mut stop => return Ok(()),
            Some(Order { to, at, done }) = orders.recv() => {
                let (now, result) = moved(listener, to)?;
                listener = now;
                if result.is_ok() {
                    *at.lock().unwrap_or_else(|p| p.into_inner()) = to;
                }
                let _ = done.send(result);
            }
            (seat, stream, peer) = next(&listener, seats) => {
                let on_network = !listener.local_addr()?.ip().is_loopback();
                let from = Connection { peer, on_network, limits };
                tokio::spawn(converse(stream, router.clone(), from, seat, closing.subscribe()));
            }
        }
    }
}

/// The next connection, once there is a seat for it.
async fn next(
    listener: &TcpListener,
    seats: &Arc<Semaphore>,
) -> (OwnedSemaphorePermit, TcpStream, SocketAddr) {
    let seat = match Arc::clone(seats).acquire_owned().await {
        Ok(seat) => seat,
        // Never closed.
        Err(_) => std::future::pending().await,
    };
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => return (seat, stream, peer),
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

/// One connection, until it ends.
async fn converse(
    stream: TcpStream,
    router: Router,
    from: Connection,
    seat: OwnedSemaphorePermit,
    mut closing: watch::Receiver<bool>,
) {
    let _seat = seat;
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
