//! The listeners and one task per connection: peek at the ClientHello, refuse what is out of
//! scope, then [`Route::Pass`] (raw TCP to the test server) or [`Route::Bridge`] (TLS 1.3 to
//! the test server, TLS 1.2 to the client, plaintext piped between them).
//!
//! Two listeners, both on loopback ([`Listener`]):
//!
//! * **9443** — the PRRO API: [`route`] decides pass or bridge.
//! * **443** — the web cabinet, for a browser on this computer (the hosts line sends the WHOLE
//!   name here): pass ONLY, whatever the client offers; the bridge never terminates TLS on it.
//!   The same SNI rule. If the port cannot be bound (something else holds it), that is written
//!   to the journal once and 9443 serves on.
//!
//! The two decisions that matter for safety each live in ONE function: [`route_for`] (443 →
//! pass; 9443: TLS 1.3 offered → pass, anything else → bridge) and [`upstream_tls`] (the
//! upstream leg: TLS 1.3 only, the server certificate verified against the trust store for the
//! test server's name — there is no other way the bridge builds a client config, and none that
//! skips the check).
//!
//! A stop ([`Bridge::serve`]): the listeners close at once; open connections get
//! [`Timeouts::drain`] to finish by themselves; the rest are closed; then the journal says so.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::crypto::CryptoProvider;
use rustls::pki_types::ServerName;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::certs::{Identity, SERVER_KEY};
use crate::hello::{self, Hello, Parsed};
use crate::log::Log;
use crate::scope::{self, Upstream, UPSTREAM_NAME, UPSTREAM_PORT, WEB_PORT};

/// One read: the most bytes moved at once.
const PIPE_BUFFER: usize = 16 * 1024;
/// While the ClientHello is incomplete, how long to wait before looking again (a peek sees the
/// same bytes until more arrive).
const PEEK_AGAIN: Duration = Duration::from_millis(5);
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
/// After the drain, how long the connections still open may take to close and log.
pub const STOP_WAIT: Duration = Duration::from_secs(5);

/// How long each step may take.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    /// From the TCP connect to a complete ClientHello.
    pub hello: Duration,
    /// A TCP connect to one upstream address.
    pub connect: Duration,
    /// One TLS handshake (each leg).
    pub handshake: Duration,
    /// After one side ended its stream (passed on), how long the other may stay open.
    pub half_close_grace: Duration,
    /// After a stop, how long open connections may take to finish by themselves before they
    /// are closed.
    pub drain: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            hello: Duration::from_secs(10),
            connect: Duration::from_secs(10),
            handshake: Duration::from_secs(15),
            half_close_grace: Duration::from_secs(30),
            drain: Duration::from_secs(5),
        }
    }
}

pub struct Config {
    /// The 9443 listener (pass or bridge). Loopback; port 0: any free port.
    pub listen: SocketAddr,
    /// The 443 listener (pass only), or none.
    pub listen_web: Option<SocketAddr>,
    /// The 443 listener must be up or the bridge does not start: with `--manage-hosts` the
    /// hosts line sends the WHOLE name here, so it may be in place only while BOTH listeners
    /// are — a dead 443 would cut off the web cabinet in a browser on this computer while the
    /// service "runs". (Without it, a taken 443 is written to the journal and 9443 serves on.)
    pub web_required: bool,
    pub upstream: Upstream,
    pub identity: Identity,
    pub timeouts: Timeouts,
}

/// Which listener a connection came in on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listener {
    /// The PRRO API: pass TLS 1.3 clients, bridge the others. Upstream port 9443.
    Api,
    /// The web cabinet: pass only. Upstream port 443.
    Web,
}

impl Listener {
    /// For the journal (`listener=9443`): the role, whatever port was actually bound.
    pub fn label(self) -> &'static str {
        match self {
            Listener::Api => "9443",
            Listener::Web => "443",
        }
    }

    pub fn upstream_port(self) -> u16 {
        match self {
            Listener::Api => UPSTREAM_PORT,
            Listener::Web => WEB_PORT,
        }
    }
}

/// The cryptography of both legs: rustls' `ring` provider, as the gateway's.
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Where a connection goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Raw TCP to the test server; the client's TLS is end to end.
    Pass,
    /// TLS terminated here (1.2 to the client), TLS 1.3 to the test server.
    Bridge,
}

/// THE classification on 9443. A client that offers TLS 1.3 goes through untouched; any other
/// is bridged.
pub fn route(hello: &Hello) -> Route {
    if hello.offers_tls13() {
        Route::Pass
    } else {
        Route::Bridge
    }
}

/// THE classification per listener: 443 is pass only, whatever the client offers.
pub fn route_for(listener: Listener, hello: &Hello) -> Route {
    match listener {
        Listener::Api => route(hello),
        Listener::Web => Route::Pass,
    }
}

/// The upstream leg's TLS: 1.3 only, the server's certificate verified against `roots` (and,
/// by rustls, for the name the connection is made to). The ONLY client config the bridge makes.
pub fn upstream_tls(
    provider: &Arc<CryptoProvider>,
    roots: &Arc<RootCertStore>,
    alpn: Vec<Vec<u8>>,
) -> Result<ClientConfig, rustls::Error> {
    let mut config = ClientConfig::builder_with_provider(Arc::clone(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(Arc::clone(roots))
        .with_no_client_auth();
    config.alpn_protocols = alpn;
    Ok(config)
}

/// The client leg's TLS: 1.2, the bridge's certificate, offered only to a ClientHello naming the
/// test server (a second check behind the one made on the peeked ClientHello), and exactly the
/// application protocol the test server chose (or none).
fn client_tls(
    provider: &Arc<CryptoProvider>,
    certified: &Arc<CertifiedKey>,
    alpn: Option<Vec<u8>>,
) -> Result<ServerConfig, rustls::Error> {
    let mut config = ServerConfig::builder_with_provider(Arc::clone(provider))
        .with_protocol_versions(&[&rustls::version::TLS12])?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(OnlyTheTestServer(Arc::clone(certified))));
    config.alpn_protocols = alpn.into_iter().collect();
    Ok(config)
}

#[derive(Debug)]
struct OnlyTheTestServer(Arc<CertifiedKey>);

impl ResolvesServerCert for OnlyTheTestServer {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        scope::name_is_in_scope(hello.server_name()).then(|| Arc::clone(&self.0))
    }
}

/// What the connection tasks share.
struct Shared {
    upstream: Upstream,
    certified: Arc<CertifiedKey>,
    provider: Arc<CryptoProvider>,
    timeouts: Timeouts,
    log: Arc<Log>,
}

/// The bound listeners, not yet serving.
pub struct Bridge {
    api: TcpListener,
    /// `None`: not asked for, or its port could not be bound (written to the journal).
    web: Option<TcpListener>,
    shared: Arc<Shared>,
}

impl Bridge {
    /// Loads the server key, binds the listeners (9443 must bind; 443 may fail — the journal
    /// says so and the bridge goes on), logs the start lines. Resolves nothing: the first
    /// question is asked when serving starts.
    pub async fn bind(config: Config, log: Arc<Log>) -> Result<Self, String> {
        let provider = provider();
        let signing_key = provider
            .key_provider
            .load_private_key(config.identity.key)
            .map_err(|e| format!("{SERVER_KEY}: {e}"))?;
        let certified = Arc::new(CertifiedKey::new(config.identity.chain, signing_key));
        let api = TcpListener::bind(config.listen)
            .await
            .map_err(|e| format!("cannot listen on {}: {e}", config.listen))?;
        let local = api
            .local_addr()
            .map_err(|e| format!("cannot listen on {}: {e}", config.listen))?;
        let timing = config.upstream.resolver().timing();
        log.line(&format!(
            "start listener=9443 listen={local} upstream={UPSTREAM_NAME}:{UPSTREAM_PORT} (pass \
             TLS 1.3 clients, bridge the others) resolve=when needed ({}; an answer kept {}s) \
             trusted_roots={} pid={}",
            config.upstream.resolver().how(),
            timing.fresh_for.as_secs(),
            config.upstream.roots().len(),
            std::process::id()
        ));
        let web = match config.listen_web {
            None => None,
            Some(address) => match TcpListener::bind(address).await {
                Ok(web) => {
                    let local = web.local_addr().unwrap_or(address);
                    log.line(&format!(
                        "start listener=443 listen={local} upstream={UPSTREAM_NAME}:{WEB_PORT} \
                         (pass only: the web cabinet, for a browser on this computer)"
                    ));
                    Some(web)
                }
                Err(e) if config.web_required => {
                    return Err(format!(
                        "cannot listen on {address} ({e}): the bridge keeps the hosts line, which \
                         sends all of {UPSTREAM_NAME} here, so it starts only with BOTH listeners \
                         up (another program holds port 443? netstat -ano | findstr :443)"
                    ));
                }
                Err(e) => {
                    log.line(&format!(
                        "listener=443 not started: cannot listen on {address}: {e}. 9443 serves \
                         on; while the hosts line is on, https://{UPSTREAM_NAME} does not open in \
                         a browser on this computer"
                    ));
                    None
                }
            },
        };
        Ok(Self {
            api,
            web,
            shared: Arc::new(Shared {
                upstream: config.upstream,
                certified,
                provider,
                timeouts: config.timeouts,
                log,
            }),
        })
    }

    /// The 9443 listener's address.
    pub fn local_addr(&self) -> SocketAddr {
        self.api
            .local_addr()
            .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 0)))
    }

    /// The 443 listener's address, if it is listening.
    pub fn web_addr(&self) -> Option<SocketAddr> {
        self.web.as_ref().and_then(|web| web.local_addr().ok())
    }

    /// Serves until `stop` turns true (or its sender is gone). Then: the listeners close (no
    /// new connection); open connections get [`Timeouts::drain`] to finish by themselves; the
    /// rest are closed (`end=stop`), each logging its line; then the stop line.
    pub async fn serve(self, mut stop: watch::Receiver<bool>) {
        let Self { api, web, shared } = self;
        // The first question now, so that the journal shows the answer (or why there is none)
        // at start rather than at the first connection.
        let first = Arc::clone(&shared);
        tokio::spawn(async move {
            let _ = first.upstream.addresses(UPSTREAM_PORT, &first.log).await;
        });
        let (close_now, closing) = watch::channel(false);
        let mut connections = JoinSet::new();
        let mut next_id: u64 = 0;
        loop {
            let (accepted, listener) = tokio::select! {
                accepted = api.accept() => (accepted, Listener::Api),
                accepted = accept_if_any(web.as_ref()) => (accepted, Listener::Web),
                () = stopped(&mut stop) => break,
            };
            match accepted {
                Ok((socket, peer)) => {
                    next_id += 1;
                    connections.spawn(connection(
                        Arc::clone(&shared),
                        socket,
                        peer,
                        next_id,
                        listener,
                        closing.clone(),
                    ));
                }
                Err(e) => {
                    shared
                        .log
                        .line(&format!("listener={} accept failed: {e}", listener.label()));
                    tokio::time::sleep(ACCEPT_RETRY).await;
                }
            }
            while connections.try_join_next().is_some() {}
        }
        drop(api);
        drop(web);
        let open = connections.len();
        let _ = tokio::time::timeout(shared.timeouts.drain, join_all(&mut connections)).await;
        let left = connections.len();
        let _ = close_now.send_replace(true);
        let closed = tokio::time::timeout(STOP_WAIT, join_all(&mut connections))
            .await
            .is_ok();
        shared.log.line(&format!(
            "stopped (listeners closed; open at the stop: {open}, finished by themselves: {}, \
             closed by the stop: {left}{})",
            open - left,
            if closed {
                ""
            } else {
                "; not all closed in time"
            }
        ));
    }
}

async fn join_all(connections: &mut JoinSet<()>) {
    while connections.join_next().await.is_some() {}
}

/// The next connection on `listener`, or never when there is none.
async fn accept_if_any(listener: Option<&TcpListener>) -> std::io::Result<(TcpStream, SocketAddr)> {
    match listener {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}

/// Resolves once a stop is asked for — or when nobody can ask any more (fail closed).
pub async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|asked| *asked).await;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Not carried (refused, or closed before a decision).
    Refused,
    Pass,
    Bridge,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Refused => "refused",
            Mode::Pass => "pass",
            Mode::Bridge => "bridge",
        }
    }
}

/// How a connection ended — the `end=` of its line.
#[derive(Debug)]
enum End {
    /// The client ended its stream first, then the server (`clean`: with TLS close_notify, or
    /// a plain TCP end in `pass`).
    ClientClosed {
        clean: bool,
    },
    ServerClosed {
        clean: bool,
    },
    ClientError(String),
    ServerError(String),
    HalfCloseTimeout,
    Stop,
    Refused(String),
    /// DNS has given no usable address yet (no network, or only addresses of this computer).
    NoUpstreamAddress(String),
    UpstreamUnreachable(String),
    UpstreamTls(String),
    ClientTls(String),
    AlpnMismatch(String),
    Internal(String),
}

impl std::fmt::Display for End {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let unclean = |clean: bool| if clean { "" } else { " (without close_notify)" };
        match self {
            End::ClientClosed { clean } => write!(f, "client-closed{}", unclean(*clean)),
            End::ServerClosed { clean } => write!(f, "server-closed{}", unclean(*clean)),
            End::ClientError(e) => write!(f, "client-error ({e})"),
            End::ServerError(e) => write!(f, "server-error ({e})"),
            End::HalfCloseTimeout => write!(f, "half-close-timeout"),
            End::Stop => write!(f, "stop"),
            End::Refused(why) => write!(f, "refused ({why})"),
            End::NoUpstreamAddress(why) => write!(f, "no-upstream-address ({why})"),
            End::UpstreamUnreachable(why) => write!(f, "upstream-unreachable ({why})"),
            End::UpstreamTls(why) => write!(f, "upstream-tls-failed ({why})"),
            End::ClientTls(why) => write!(f, "client-tls-failed ({why})"),
            End::AlpnMismatch(why) => write!(f, "alpn-mismatch ({why})"),
            End::Internal(why) => write!(f, "internal-error ({why})"),
        }
    }
}

/// One connection's facts, for its line.
struct Record {
    id: u64,
    listener: Listener,
    peer: SocketAddr,
    mode: Mode,
    offered: Option<u16>,
    server_name: Option<String>,
    alpn_offered: Vec<Vec<u8>>,
    /// Bridge only: the protocol both legs agreed on (`Some(None)`: none).
    alpn: Option<Option<Vec<u8>>>,
    /// Bytes passed on: in `pass` the TLS bytes, in `bridge` the decrypted ones.
    c2s: u64,
    s2c: u64,
}

impl Record {
    fn line(&self, end: &End, open_for: Duration) -> String {
        let alpn = match (self.mode, &self.alpn) {
            (Mode::Pass, _) => "end-to-end".to_owned(),
            (_, Some(Some(protocol))) => hello::protocol_text(protocol),
            (_, Some(None)) => "none".to_owned(),
            (_, None) => "-".to_owned(),
        };
        let offered: Vec<String> = self
            .alpn_offered
            .iter()
            .map(|p| hello::protocol_text(p.as_slice()))
            .collect();
        format!(
            "conn {} {} listener={} peer={} offered={} sni={} alpn_offered={} alpn={alpn} c2s={} \
             s2c={} open_for={:.3}s end={end}",
            self.id,
            self.mode.name(),
            self.listener.label(),
            self.peer,
            self.offered
                .map_or_else(|| "-".to_owned(), hello::version_name),
            self.server_name.as_deref().unwrap_or("-"),
            if offered.is_empty() {
                "-".to_owned()
            } else {
                offered.join(",")
            },
            self.c2s,
            self.s2c,
            open_for.as_secs_f64(),
        )
    }
}

/// One connection, start to log line. `closing` turns true when the stop's drain is over.
async fn connection(
    shared: Arc<Shared>,
    client: TcpStream,
    peer: SocketAddr,
    id: u64,
    listener: Listener,
    mut closing: watch::Receiver<bool>,
) {
    let opened = Instant::now();
    let mut record = Record {
        id,
        listener,
        peer,
        mode: Mode::Refused,
        offered: None,
        server_name: None,
        alpn_offered: Vec::new(),
        alpn: None,
        c2s: 0,
        s2c: 0,
    };
    let end = tokio::select! {
        end = carry(&shared, client, &mut record) => end,
        () = stopped(&mut closing) => End::Stop,
    };
    shared.log.line(&record.line(&end, opened.elapsed()));
}

async fn carry(shared: &Shared, client: TcpStream, record: &mut Record) -> End {
    let _ = client.set_nodelay(true);
    let hello = match peek_hello(&client, shared.timeouts.hello).await {
        Ok(hello) => hello,
        Err(end) => return end,
    };
    record.offered = Some(hello.max_offered());
    record.server_name.clone_from(&hello.server_name);
    record.alpn_offered.clone_from(&hello.alpn);
    if !scope::name_is_in_scope(hello.server_name.as_deref()) {
        return End::Refused(match &hello.server_name {
            Some(name) => format!("SNI {name} is not {UPSTREAM_NAME}"),
            None => format!("no SNI; only {UPSTREAM_NAME} is served"),
        });
    }
    match route_for(record.listener, &hello) {
        Route::Pass => {
            record.mode = Mode::Pass;
            pass(shared, client, record).await
        }
        Route::Bridge => {
            record.mode = Mode::Bridge;
            bridge(shared, client, hello.alpn, record).await
        }
    }
}

/// The ClientHello, PEEKED: the bytes stay on the socket for whoever reads the stream next.
async fn peek_hello(client: &TcpStream, within: Duration) -> Result<Hello, End> {
    let deadline = Instant::now() + within;
    let mut seen = vec![0u8; hello::MAX_HELLO_BYTES];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let n = match tokio::time::timeout(left, client.peek(&mut seen)).await {
            Err(_) => return Err(no_hello_in_time(within)),
            Ok(Err(e)) => return Err(End::ClientError(e.to_string())),
            Ok(Ok(0)) => return Err(End::Refused("closed before a ClientHello".to_owned())),
            Ok(Ok(n)) => n,
        };
        match hello::parse(&seen[..n]) {
            Parsed::Hello(hello) => return Ok(hello),
            Parsed::NotHello(why) => {
                return Err(End::Refused(format!("not a TLS ClientHello: {why}")));
            }
            Parsed::NeedMore if n == seen.len() => {
                return Err(End::Refused(format!(
                    "ClientHello larger than {} KiB",
                    hello::MAX_HELLO_BYTES / 1024
                )));
            }
            Parsed::NeedMore => {
                // A peek with bytes waiting returns at once, so the deadline is checked here.
                if Instant::now() >= deadline {
                    return Err(no_hello_in_time(within));
                }
                tokio::time::sleep(PEEK_AGAIN).await;
            }
        }
    }
}

fn no_hello_in_time(within: Duration) -> End {
    End::Refused(format!(
        "no complete ClientHello within {:.1}s",
        within.as_secs_f64()
    ))
}

/// A TCP connection to the test server on `listener`'s upstream port: its addresses now (DNS,
/// cached), in order, the first that answers.
async fn connect_upstream(shared: &Shared, listener: Listener) -> Result<TcpStream, End> {
    let addresses = shared
        .upstream
        .addresses(listener.upstream_port(), &shared.log)
        .await
        .map_err(End::NoUpstreamAddress)?;
    let mut failures = Vec::new();
    for address in addresses {
        match tokio::time::timeout(shared.timeouts.connect, TcpStream::connect(address)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Ok(Err(e)) => failures.push(format!("{address}: {e}")),
            Err(_) => failures.push(format!(
                "{address}: no answer within {:.1}s",
                shared.timeouts.connect.as_secs_f64()
            )),
        }
    }
    Err(End::UpstreamUnreachable(failures.join("; ")))
}

async fn pass(shared: &Shared, client: TcpStream, record: &mut Record) -> End {
    let server = match connect_upstream(shared, record.listener).await {
        Ok(server) => server,
        Err(end) => return end,
    };
    pipe(client, server, record, shared.timeouts.half_close_grace).await
}

/// Upstream first (so the client is never served before the real server is verified), then
/// the client, then the pipe. Any failure closes the client's connection: no fallback.
async fn bridge(
    shared: &Shared,
    client: TcpStream,
    alpn_offered: Vec<Vec<u8>>,
    record: &mut Record,
) -> End {
    let handshake = shared.timeouts.handshake;
    let roots = shared.upstream.roots();
    let upstream_config = match upstream_tls(&shared.provider, roots, alpn_offered) {
        Ok(config) => config,
        Err(e) => return End::Internal(e.to_string()),
    };
    let name = match ServerName::try_from(UPSTREAM_NAME) {
        Ok(name) => name,
        Err(e) => return End::Internal(e.to_string()),
    };
    let tcp = match connect_upstream(shared, record.listener).await {
        Ok(tcp) => tcp,
        Err(end) => return end,
    };
    let connector = TlsConnector::from(Arc::new(upstream_config));
    let server = match tokio::time::timeout(handshake, connector.connect(name, tcp)).await {
        Err(_) => return End::UpstreamTls(no_handshake_in_time(handshake)),
        Ok(Err(e)) => return End::UpstreamTls(e.to_string()),
        Ok(Ok(server)) => server,
    };
    let chosen = server.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);

    let client_config = match client_tls(&shared.provider, &shared.certified, chosen.clone()) {
        Ok(config) => config,
        Err(e) => return End::Internal(e.to_string()),
    };
    let acceptor = TlsAcceptor::from(Arc::new(client_config));
    let client = match tokio::time::timeout(handshake, acceptor.accept(client)).await {
        Err(_) => return End::ClientTls(no_handshake_in_time(handshake)),
        Ok(Err(e)) => return End::ClientTls(e.to_string()),
        Ok(Ok(client)) => client,
    };
    let agreed = client.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
    record.alpn = Some(agreed.clone());
    if agreed != chosen {
        return End::AlpnMismatch(format!(
            "server chose {}, client got {}",
            alpn_text(chosen.as_deref()),
            alpn_text(agreed.as_deref())
        ));
    }
    pipe(client, server, record, shared.timeouts.half_close_grace).await
}

fn alpn_text(protocol: Option<&[u8]>) -> String {
    protocol.map_or_else(|| "none".to_owned(), hello::protocol_text)
}

fn no_handshake_in_time(within: Duration) -> String {
    format!("no handshake within {:.1}s", within.as_secs_f64())
}

/// How one direction ended.
enum Carried {
    /// The reading side ended its stream (`clean`: not a TLS stream cut without close_notify);
    /// the end was passed on to the writing side.
    Eof {
        clean: bool,
    },
    ReadFailed(String),
    WriteFailed(String),
}

/// Which side an error is put down to: [`End::ClientError`] or [`End::ServerError`].
type Blame = fn(String) -> End;

/// Both directions until both have ended (or one failed, or the other did not follow an end
/// within `grace`). Bytes are moved unchanged; only their count is kept.
async fn pipe<C, S>(client: C, server: S, record: &mut Record, grace: Duration) -> End
where
    C: AsyncRead + AsyncWrite + Unpin,
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, server_write) = tokio::io::split(server);
    let mut up = std::pin::pin!(one_way(client_read, server_write, &mut record.c2s));
    let mut down = std::pin::pin!(one_way(server_read, client_write, &mut record.s2c));
    let (client_first, first) = tokio::select! {
        carried = &mut up => (true, carried),
        carried = &mut down => (false, carried),
    };
    // A failure reading a side is that side's; a failure writing it is the other side's.
    let (first_side, other_side): (Blame, Blame) = if client_first {
        (End::ClientError, End::ServerError)
    } else {
        (End::ServerError, End::ClientError)
    };
    let clean = match first {
        Carried::Eof { clean } => clean,
        Carried::ReadFailed(e) => return first_side(e),
        Carried::WriteFailed(e) => return other_side(format!("write: {e}")),
    };
    let rest = if client_first {
        tokio::time::timeout(grace, &mut down).await
    } else {
        tokio::time::timeout(grace, &mut up).await
    };
    match rest {
        Err(_) => End::HalfCloseTimeout,
        Ok(Carried::Eof { .. }) if client_first => End::ClientClosed { clean },
        Ok(Carried::Eof { .. }) => End::ServerClosed { clean },
        Ok(Carried::ReadFailed(e)) => other_side(e),
        Ok(Carried::WriteFailed(e)) => first_side(format!("write: {e}")),
    }
}

async fn one_way<R, W>(mut from: R, mut to: W, count: &mut u64) -> Carried
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; PIPE_BUFFER];
    loop {
        let n = match from.read(&mut buffer).await {
            Ok(0) => return pass_on_end(&mut to, true).await,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return pass_on_end(&mut to, false).await;
            }
            Err(e) => return Carried::ReadFailed(e.to_string()),
        };
        if let Err(e) = to.write_all(&buffer[..n]).await {
            return Carried::WriteFailed(e.to_string());
        }
        if let Err(e) = to.flush().await {
            return Carried::WriteFailed(e.to_string());
        }
        *count += n as u64;
    }
}

/// The reading side ended: end the writing side too (a TCP FIN, or close_notify then FIN).
async fn pass_on_end<W: AsyncWrite + Unpin>(to: &mut W, clean: bool) -> Carried {
    let _ = to.shutdown().await;
    Carried::Eof { clean }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello_with(supported_versions: Option<Vec<u16>>) -> Hello {
        Hello {
            legacy_version: 0x0303,
            supported_versions,
            server_name: Some(UPSTREAM_NAME.to_owned()),
            alpn: vec![b"h2".to_vec()],
        }
    }

    #[test]
    fn tls13_offered_passes_anything_else_is_bridged() {
        assert_eq!(route(&hello_with(Some(vec![0x0304]))), Route::Pass);
        assert_eq!(route(&hello_with(Some(vec![0x0304, 0x0303]))), Route::Pass);
        assert_eq!(
            route(&hello_with(Some(vec![0x2a2a, 0x0303, 0x0304]))),
            Route::Pass
        );
        assert_eq!(route(&hello_with(None)), Route::Bridge);
        assert_eq!(route(&hello_with(Some(vec![0x0303]))), Route::Bridge);
        assert_eq!(
            route(&hello_with(Some(vec![0x7f1c, 0x0303]))),
            Route::Bridge
        );
    }

    #[test]
    fn the_web_listener_passes_whatever_is_offered() {
        for versions in [None, Some(vec![0x0303]), Some(vec![0x0304])] {
            let hello = hello_with(versions.clone());
            assert_eq!(
                route_for(Listener::Web, &hello),
                Route::Pass,
                "{versions:?}"
            );
            assert_eq!(
                route_for(Listener::Api, &hello),
                route(&hello),
                "{versions:?}"
            );
        }
        assert_eq!(Listener::Api.upstream_port(), 9443);
        assert_eq!(Listener::Web.upstream_port(), 443);
    }

    #[test]
    fn the_end_reasons_read_plainly() {
        assert_eq!(
            End::ClientClosed { clean: true }.to_string(),
            "client-closed"
        );
        assert_eq!(
            End::ServerClosed { clean: false }.to_string(),
            "server-closed (without close_notify)"
        );
        assert_eq!(
            End::UpstreamTls("x".to_owned()).to_string(),
            "upstream-tls-failed (x)"
        );
        assert_eq!(
            End::NoUpstreamAddress("network down".to_owned()).to_string(),
            "no-upstream-address (network down)"
        );
    }
}
