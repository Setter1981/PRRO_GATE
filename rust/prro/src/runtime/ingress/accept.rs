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
//!   register's port is not a reason to stop the gateway;
//! * **HTTP or HTTPS** ([`Speaks`]), never both on one port. The same order turns one into the other:
//!   from then on every new connection speaks the new one, a connection with nothing being answered is
//!   closed, and an answer on its way is finished. To a caller that sends plain HTTP to an HTTPS
//!   listener one fixed answer is given ([`HTTPS_REQUIRED`]) in place of the handshake: no router, no
//!   key and no register is asked about it.
//!
//! HTTP/1.1 only, as every calling program speaks.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum::{Extension, Router};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;

use super::callers::Said;
use super::fronts::bind_page_listener;
use super::server::adapter_error;
use super::tls::Identity;

/// The answer to plain HTTP on an HTTPS listener: the caller's address must begin with `https://`.
pub const HTTPS_REQUIRED: &str = "HTTPS_REQUIRED";

/// What a listener speaks on its port.
#[derive(Debug, Clone, PartialEq)]
pub enum Speaks {
    Http,
    Https(Arc<Identity>),
}

/// Where a listener answers, and what it speaks there.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    pub at: SocketAddr,
    pub speaks: Speaks,
}

/// What one listener lets its callers take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The TLS handshake of an HTTPS listener, whole; the place is held from its beginning.
    pub handshake: Duration,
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
    /// * `handshake`, 10 s — two exchanges of a few KB; a caller that has not managed them by then
    ///   only holds a place.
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
        handshake: Duration::from_secs(10),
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

/// An order to answer as `to` says instead ([`super::fronts::ListenerFronts::answer_as`]).
pub(super) struct Order {
    /// `None` — nowhere: the socket is closed.
    pub to: Option<Answer>,
    /// The listener's own address ([`moved`]).
    pub own: SocketAddr,
    /// How the listener answers now: changed before `done` is told.
    pub answers: Arc<Mutex<Option<Answer>>>,
    pub done: oneshot::Sender<io::Result<()>>,
}

/// A socket and what is spoken on it: the part of a listener an order changes.
pub(super) struct Socket {
    pub listener: Option<TcpListener>,
    pub speaks: Speaks,
}

impl Socket {
    /// Do what an order says. What is spoken changes in any case, also when the address does not: a
    /// listener told to speak HTTPS never takes one more connection in plain HTTP.
    pub(super) fn obey(&mut self, to: Option<Answer>, own: SocketAddr) -> io::Result<()> {
        let Some(Answer { at, speaks }) = to else {
            self.listener = None;
            return Ok(());
        };
        self.speaks = speaks;
        if address_of(&self.listener) == Some(at) {
            return Ok(());
        }
        let (now, result) = moved(self.listener.take(), at, own);
        self.listener = now;
        result
    }

    pub(super) fn answers(&self) -> Option<Answer> {
        address_of(&self.listener).map(|at| Answer {
            at,
            speaks: self.speaks.clone(),
        })
    }
}

/// Bind `to` in place of `listener`. `Err` — `to` cannot be bound: the socket is at the old address
/// again (a listener that had none — at `own`), and `None` when that cannot be bound either.
fn moved(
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
fn address_of(listener: &Option<TcpListener>) -> Option<SocketAddr> {
    listener.as_ref().and_then(|l| l.local_addr().ok())
}

/// Serve `router` on `listener` in plain HTTP until `stop` resolves; then no new connection is taken,
/// an idle one is closed, and a request being answered finishes.
pub async fn serve(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    stop: impl Future<Output = ()>,
) {
    serve_as(listener, Speaks::Http, router, limits, stop).await;
}

/// [`serve`], speaking `speaks`.
pub async fn serve_as(
    listener: TcpListener,
    speaks: Speaks,
    router: Router,
    limits: Limits,
    stop: impl Future<Output = ()>,
) {
    let socket = Socket {
        listener: Some(listener),
        speaks,
    };
    let (_, nobody) = mpsc::channel(1);
    serve_with_orders(socket, router, limits, nobody, stop).await;
}

pub(super) async fn serve_with_orders(
    socket: Socket,
    router: Router,
    limits: Limits,
    orders: mpsc::Receiver<Order>,
    stop: impl Future<Output = ()>,
) {
    let places = Places::of(limits);
    take_connections(socket, router, limits, orders, stop, &places).await;
    // Every connection gives its place back when it ends.
    for _ in 0..limits.connections {
        match places.all.acquire().await {
            Ok(place) => place.forget(),
            Err(_) => break,
        }
    }
}

/// Take connections until `stop` resolves. A connection is asked to close when the sender it was given
/// a receiver of is gone: at the stop, and when what is spoken here changes between HTTP and HTTPS or
/// ends.
async fn take_connections(
    mut socket: Socket,
    router: Router,
    limits: Limits,
    mut orders: mpsc::Receiver<Order>,
    stop: impl Future<Output = ()>,
    places: &Places,
) {
    tokio::pin!(stop);
    let mut open = watch::Sender::new(());
    loop {
        tokio::select! {
            () = &mut stop => return,
            Some(Order { to, own, answers, done }) = orders.recv() => {
                let kind = std::mem::discriminant;
                if to.as_ref().map(|to| kind(&to.speaks)) != Some(kind(&socket.speaks)) {
                    open = watch::Sender::new(());
                }
                let result = socket.obey(to, own);
                *lock(&answers) = socket.answers();
                let _ = done.send(result);
            }
            (place, stream, peer) = next(socket.listener.as_ref(), places) => {
                // An address that cannot be told is taken for the network's.
                let on_network = !address_of(&socket.listener).is_some_and(|at| at.ip().is_loopback());
                let from = Connection { peer, on_network, limits };
                let answered = Answered {
                    speaks: socket.speaks.clone(),
                    router: router.clone(),
                    from,
                    guests: Arc::clone(&places.guests),
                };
                tokio::spawn(answered.converse(stream, place, open.subscribe()));
            }
        }
    }
}

/// The next connection that has a place. Without a socket there is none.
async fn next(listener: Option<&TcpListener>, places: &Places) -> (Place, TcpStream, SocketAddr) {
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

/// Resolves when the connection is asked to close ([`take_connections`]).
async fn asked_to_close(mut open: watch::Receiver<()>) {
    while open.changed().await.is_ok() {}
}

/// How one connection is answered.
struct Answered {
    speaks: Speaks,
    router: Router,
    from: Connection,
    guests: Arc<Mutex<Guests>>,
}

impl Answered {
    /// One connection, until it ends.
    async fn converse(self, stream: TcpStream, place: Place, open: watch::Receiver<()>) {
        let _place = place;
        match &self.speaks {
            Speaks::Http => self.serve(stream, open).await,
            Speaks::Https(identity) => {
                let limit = self.from.limits.handshake;
                let greeted = tokio::select! {
                    greeted = tokio::time::timeout(limit, self.greet(stream, identity)) => greeted,
                    () = asked_to_close(open.clone()) => return,
                };
                let why = match greeted {
                    Ok(Ok(Some(stream))) => return self.serve(stream, open).await,
                    Ok(Ok(None)) => return,
                    Ok(Err(e)) => e.to_string(),
                    Err(late) => late.to_string(),
                };
                tracing::debug!(target: "prro::runtime::ingress", peer = %self.from.peer, error = why, "a connection did not get through the TLS handshake");
            }
        }
    }

    /// The TLS handshake; `None` — the caller speaks plain HTTP and was told not to.
    async fn greet(
        &self,
        stream: TcpStream,
        identity: &Identity,
    ) -> io::Result<Option<TlsStream<TcpStream>>> {
        let mut first = [0; 8];
        // Left where they are: they are the handshake's beginning.
        let read = stream.peek(&mut first).await?;
        if is_http(&first[..read]) {
            self.refuse_plain_http(stream).await?;
            return Ok(None);
        }
        let tls = TlsAcceptor::from(Arc::clone(&identity.config));
        tls.accept(stream).await.map(Some)
    }

    /// `400` [`HTTPS_REQUIRED`], in plain HTTP; what the caller sent is thrown away unread. It is taken
    /// off the connection first, or closing would tear the answer down with it.
    async fn refuse_plain_http(&self, mut stream: TcpStream) -> io::Result<()> {
        let ip = self.from.peer.ip().to_canonical().to_string();
        let is_new = lock(&self.guests)
            .said
            .is_new(HTTPS_REQUIRED, Some(&ip), Instant::now());
        if is_new {
            tracing::warn!(target: "prro::runtime::ingress", peer = %ip, code = HTTPS_REQUIRED, "a program calls an HTTPS listener with http://");
        }
        let answer = adapter_error(
            StatusCode::BAD_REQUEST,
            HTTPS_REQUIRED,
            "this listener speaks HTTPS: the address must begin with https://".to_string(),
        );
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .map_err(io::Error::other)?;
        let head = format!(
            "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(&[head.as_bytes(), &body].concat()).await?;
        stream.shutdown().await?;
        tokio::io::copy(&mut stream, &mut tokio::io::sink()).await?;
        Ok(())
    }

    async fn serve(
        &self,
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        open: watch::Receiver<()>,
    ) {
        let from = self.from;
        let mut http = auto::Builder::new(TokioExecutor::new()).http1_only();
        http.http1()
            .timer(TokioTimer::new())
            .header_read_timeout(from.limits.headers);
        let service = TowerToHyperService::new(self.router.clone().layer(Extension(from)));
        let connection = http.serve_connection(TokioIo::new(stream), service);
        tokio::pin!(connection);
        let ended = tokio::select! {
            ended = connection.as_mut() => ended,
            () = asked_to_close(open) => {
                connection.as_mut().graceful_shutdown();
                connection.await
            }
        };
        if let Err(e) = ended {
            tracing::debug!(target: "prro::runtime::ingress", peer = %from.peer, error = %e, "a connection ended with an error");
        }
    }
}

/// Whether a connection's first bytes begin an HTTP request: a method in capital letters. No TLS
/// record begins with a letter.
fn is_http(first: &[u8]) -> bool {
    const METHODS: [&str; 9] = [
        "GET ", "POST ", "PUT ", "HEAD ", "DELETE ", "OPTIONS ", "PATCH ", "CONNECT ", "TRACE ",
    ];
    // They may have come a letter at a time.
    !first.is_empty()
        && METHODS
            .iter()
            .any(|m| m.as_bytes().starts_with(first) || first.starts_with(m.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_is_told_by_its_first_bytes() {
        for http in ["G", "GET /v1/s", "POST /v1", "OPTIONS "] {
            assert!(is_http(http.as_bytes()), "{http:?}");
        }
        for other in [
            &[0x16, 0x03, 0x01, 0x02][..],
            &[0x80, 0x2e],
            b"get / HT",
            b"",
        ] {
            assert!(!is_http(other), "{other:?}");
        }
    }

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
