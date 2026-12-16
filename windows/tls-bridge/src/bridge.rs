//! The listener and one task per connection: peek at the ClientHello, refuse what is out of
//! scope, then [`Route::Pass`] (raw TCP to the test server) or [`Route::Bridge`] (TLS 1.3 to
//! the test server, TLS 1.2 to the client, plaintext piped between them).
//!
//! The two decisions that matter for safety each live in ONE function: [`route`] (TLS 1.3
//! offered → pass, anything else → bridge) and [`upstream_tls`] (the upstream leg: TLS 1.3
//! only, the server certificate verified against the trust store for the test server's name —
//! there is no other way the bridge builds a client config, and none that skips the check).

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
use crate::scope::{self, Upstream, UPSTREAM_NAME, UPSTREAM_PORT};

/// One read: the most bytes moved at once.
const PIPE_BUFFER: usize = 16 * 1024;
/// While the ClientHello is incomplete, how long to wait before looking again (a peek sees the
/// same bytes until more arrive).
const PEEK_AGAIN: Duration = Duration::from_millis(5);
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
/// After a stop, how long the connections may take to close and log.
const STOP_WAIT: Duration = Duration::from_secs(5);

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
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            hello: Duration::from_secs(10),
            connect: Duration::from_secs(10),
            handshake: Duration::from_secs(15),
            half_close_grace: Duration::from_secs(30),
        }
    }
}

pub struct Config {
    /// Loopback; port 0: any free port.
    pub listen: SocketAddr,
    pub upstream: Upstream,
    pub identity: Identity,
    pub timeouts: Timeouts,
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

/// THE classification. A client that offers TLS 1.3 goes through untouched; any other is
/// bridged.
pub fn route(hello: &Hello) -> Route {
    if hello.offers_tls13() {
        Route::Pass
    } else {
        Route::Bridge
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

/// A bound listener, not yet serving.
pub struct Bridge {
    listener: TcpListener,
    shared: Arc<Shared>,
}

impl Bridge {
    /// Loads the server key, binds the listener, logs the start line.
    pub async fn bind(config: Config, log: Arc<Log>) -> Result<Self, String> {
        let provider = provider();
        let signing_key = provider
            .key_provider
            .load_private_key(config.identity.key)
            .map_err(|e| format!("{SERVER_KEY}: {e}"))?;
        let certified = Arc::new(CertifiedKey::new(config.identity.chain, signing_key));
        let listener = TcpListener::bind(config.listen)
            .await
            .map_err(|e| format!("cannot listen on {}: {e}", config.listen))?;
        let local = listener
            .local_addr()
            .map_err(|e| format!("cannot listen on {}: {e}", config.listen))?;
        let addresses: Vec<String> = config
            .upstream
            .addresses()
            .iter()
            .map(SocketAddr::to_string)
            .collect();
        log.line(&format!(
            "start listen={local} upstream={UPSTREAM_NAME}:{UPSTREAM_PORT} -> {} (resolved once, \
             at start) trusted_roots={} pid={}",
            addresses.join(","),
            config.upstream.roots().len(),
            std::process::id()
        ));
        Ok(Self {
            listener,
            shared: Arc::new(Shared {
                upstream: config.upstream,
                certified,
                provider,
                timeouts: config.timeouts,
                log,
            }),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listener
            .local_addr()
            .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 0)))
    }

    /// Serves until `stop` turns true (or its sender is gone): then stops listening, closes
    /// every connection (each logs its line, `end=stop`) and logs the stop.
    pub async fn serve(self, mut stop: watch::Receiver<bool>) {
        let Self { listener, shared } = self;
        let mut connections = JoinSet::new();
        let mut next_id: u64 = 0;
        loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((socket, peer)) => {
                        next_id += 1;
                        connections.spawn(connection(
                            Arc::clone(&shared),
                            socket,
                            peer,
                            next_id,
                            stop.clone(),
                        ));
                    }
                    Err(e) => {
                        shared.log.line(&format!("accept failed: {e}"));
                        tokio::time::sleep(ACCEPT_RETRY).await;
                    }
                },
                () = stopped(&mut stop) => break,
            }
            while connections.try_join_next().is_some() {}
        }
        drop(listener);
        let closed = tokio::time::timeout(STOP_WAIT, async {
            while connections.join_next().await.is_some() {}
        })
        .await
        .is_ok();
        shared.log.line(&format!(
            "stopped (listener closed, connections closed: {closed})"
        ));
    }
}

/// Resolves once a stop is asked for — or when nobody can ask any more (fail closed).
async fn stopped(stop: &mut watch::Receiver<bool>) {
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
            "conn {} {} peer={} offered={} sni={} alpn_offered={} alpn={alpn} c2s={} s2c={} \
             open_for={:.3}s end={end}",
            self.id,
            self.mode.name(),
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

/// One connection, start to log line.
async fn connection(
    shared: Arc<Shared>,
    client: TcpStream,
    peer: SocketAddr,
    id: u64,
    mut stop: watch::Receiver<bool>,
) {
    let opened = Instant::now();
    let mut record = Record {
        id,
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
        () = stopped(&mut stop) => End::Stop,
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
    match route(&hello) {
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

/// A TCP connection to the test server: its addresses in order, the first that answers.
async fn connect_upstream(shared: &Shared) -> Result<TcpStream, String> {
    let mut failures = Vec::new();
    for &address in shared.upstream.addresses() {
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
    Err(failures.join("; "))
}

async fn pass(shared: &Shared, client: TcpStream, record: &mut Record) -> End {
    let server = match connect_upstream(shared).await {
        Ok(server) => server,
        Err(why) => return End::UpstreamUnreachable(why),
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
    let tcp = match connect_upstream(shared).await {
        Ok(tcp) => tcp,
        Err(why) => return End::UpstreamUnreachable(why),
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
    }
}
