//! Helpers for the in-process tests: a TLS 1.3-ONLY stub standing in for the test server (its
//! own test CA, reached through `Upstream::for_tests` — a lookup of the tests' own that answers
//! the stub's loopback address, a guard that lets it through, the stubs' ports; the one way to
//! point the bridge anywhere but the real name, and it exists in test builds only), the bridge
//! on free loopback ports in front of it, and the clients. Loopback only; every wait has a
//! deadline.

mod network;

use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{
    ClientConfig, ProtocolVersion, RootCertStore, ServerConfig, SupportedProtocolVersion,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_rustls::client::TlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::bridge::{provider, Bridge, Config, Timeouts};
use crate::certs::{self, Identity, CA_CERT, SERVER_CERT};
use crate::log::Log;
use crate::resolve::{Lookup, Resolver, Timing};
use crate::scope::{Upstream, UPSTREAM_NAME, UPSTREAM_PORT, WEB_PORT};

/// The longest any single wait in a test may take before it fails.
pub(crate) const DEADLINE: Duration = Duration::from_secs(20);

/// A fresh folder under the temp dir, removed at the end.
pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("tls-bridge-test-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn common_name(text: &str) -> DistinguishedName {
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, text);
    name
}

/// A CA of the tests' own (the real test server's CA stands behind the computer's store).
pub(crate) struct TestCa {
    cert: rcgen::Certificate,
    key: KeyPair,
}

impl TestCa {
    pub(crate) fn new(name: &str) -> Self {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.distinguished_name = common_name(name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = params.self_signed(&key).unwrap();
        Self { cert, key }
    }

    pub(crate) fn roots(&self) -> RootCertStore {
        let mut roots = RootCertStore::empty();
        roots.add(self.cert.der().clone()).unwrap();
        roots
    }

    /// The CA certificate as PEM (a root of some other program's bundle).
    pub(crate) fn pem(&self) -> String {
        self.cert.pem()
    }

    /// A server certificate for `name`.
    pub(crate) fn issue(&self, name: &str) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
        let mut params = CertificateParams::new(vec![name.to_owned()]).unwrap();
        params.distinguished_name = common_name(name);
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = params.signed_by(&key, &self.cert, &self.key).unwrap();
        let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der()));
        (cert.der().clone(), key)
    }
}

/// What the stub saw of one completed handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Session {
    pub version: Option<ProtocolVersion>,
    pub alpn: Option<Vec<u8>>,
}

/// The test server's stand-in: TLS 1.3 ONLY, ALPN `h2`, echoes every byte back and ends its
/// stream after the client's.
pub(crate) struct Stub {
    pub addr: SocketAddr,
    pub cert: CertificateDer<'static>,
    /// TCP connections accepted.
    pub accepted: Arc<AtomicUsize>,
    /// One entry per completed handshake.
    pub sessions: mpsc::UnboundedReceiver<Session>,
    task: JoinHandle<()>,
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Stub {
    /// A stub whose certificate is issued by `ca` for `name`.
    pub(crate) async fn start(ca: &TestCa, name: &str) -> Self {
        let (cert, key) = ca.issue(name);
        let mut config = ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        let (tx, sessions) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    continue;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                let acceptor = acceptor.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(socket).await else {
                        return;
                    };
                    let connection = tls.get_ref().1;
                    let _ = tx.send(Session {
                        version: connection.protocol_version(),
                        alpn: connection.alpn_protocol().map(<[u8]>::to_vec),
                    });
                    echo(tls).await;
                });
            }
        });
        Self {
            addr,
            cert,
            accepted,
            sessions,
            task,
        }
    }

    pub(crate) fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    pub(crate) async fn next_session(&mut self) -> Session {
        tokio::time::timeout(DEADLINE, self.sessions.recv())
            .await
            .expect("the stub saw no completed handshake")
            .expect("the stub is gone")
    }
}

async fn echo<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S) {
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if stream.write_all(&buffer[..n]).await.is_err() || stream.flush().await.is_err() {
                    return;
                }
            }
        }
    }
    let _ = stream.shutdown().await;
}

/// The tests' guard: the stub is on loopback, which the real one refuses.
pub(crate) fn allow_all(_: IpAddr) -> Option<String> {
    None
}

/// A lookup that always answers `ip`.
pub(crate) fn answers(ip: IpAddr) -> Lookup {
    Arc::new(move || Ok(vec![ip]))
}

/// An upstream of the tests: `lookup` for the name, the stubs' ports for 9443 (and 443).
pub(crate) fn test_upstream(
    lookup: Lookup,
    api_port: u16,
    web_port: Option<u16>,
    roots: RootCertStore,
) -> Upstream {
    let mut ports = vec![(UPSTREAM_PORT, api_port)];
    ports.extend(web_port.map(|port| (WEB_PORT, port)));
    let resolver = Resolver::new(lookup, allow_all, "test lookup", Timing::default());
    Upstream::for_tests(resolver, ports, roots)
}

/// The bridge, as `run` makes it, on free loopback ports in front of the stub(s).
pub(crate) struct Running {
    pub addr: SocketAddr,
    /// The 443 listener, when it was asked for and bound.
    pub web_addr: Option<SocketAddr>,
    pub dir: TempDir,
    lines: mpsc::UnboundedReceiver<String>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Running {
    /// `init` into a fresh folder, the identity loaded from it, the upstream injected.
    pub(crate) async fn start(upstream: SocketAddr, roots: RootCertStore) -> Self {
        Self::start_with(upstream, roots, Timeouts::default()).await
    }

    pub(crate) async fn start_with(
        upstream: SocketAddr,
        roots: RootCertStore,
        timeouts: Timeouts,
    ) -> Self {
        let upstream = test_upstream(answers(upstream.ip()), upstream.port(), None, roots);
        Self::launch(upstream, None, timeouts).await
    }

    /// The bridge with this upstream, and the 443 listener on `web` if given.
    pub(crate) async fn launch(
        upstream: Upstream,
        web: Option<SocketAddr>,
        timeouts: Timeouts,
    ) -> Self {
        let dir = TempDir::new("bridge");
        certs::init(dir.path()).unwrap();
        let (log, lines) = Log::capturing();
        let config = Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            listen_web: web,
            web_required: false,
            upstream,
            identity: Identity::load(dir.path()).unwrap(),
            timeouts,
        };
        let bridge = Bridge::bind(config, Arc::new(log)).await.unwrap();
        let addr = bridge.local_addr();
        let web_addr = bridge.web_addr();
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(bridge.serve(stopped));
        let mut running = Self {
            addr,
            web_addr,
            dir,
            lines,
            stop,
            task: Some(task),
        };
        let start = running.line_with(" start listener=9443 ").await;
        assert!(
            start.contains(&format!(" listen={addr} upstream={UPSTREAM_NAME}:9443 ")),
            "{start}"
        );
        assert!(
            start.contains(" resolve=when needed (test lookup; "),
            "{start}"
        );
        running
    }

    /// The next log line containing `needle` (earlier lines without it are skipped).
    pub(crate) async fn line_with(&mut self, needle: &str) -> String {
        let deadline = tokio::time::Instant::now() + DEADLINE;
        loop {
            let line = tokio::time::timeout_at(deadline, self.lines.recv())
                .await
                .unwrap_or_else(|_| panic!("no log line with {needle:?}"))
                .expect("the log is gone");
            if line.contains(needle) {
                return line;
            }
        }
    }

    /// The roots a client gets from `bridge-ca.pem` — the one file handed to it.
    pub(crate) fn bridge_ca(&self) -> RootCertStore {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_file(self.dir.path().join(CA_CERT)).unwrap())
            .unwrap();
        roots
    }

    /// The bridge's server certificate as `init` wrote it.
    pub(crate) fn bridge_cert(&self) -> CertificateDer<'static> {
        CertificateDer::from_pem_file(self.dir.path().join(SERVER_CERT)).unwrap()
    }

    /// Asks for the stop and waits until the bridge has stopped.
    pub(crate) async fn stop(&mut self) {
        let _ = self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            tokio::time::timeout(DEADLINE, task)
                .await
                .expect("the bridge did not stop")
                .unwrap();
        }
    }
}

pub(crate) const TLS12_ONLY: &[&SupportedProtocolVersion] = &[&rustls::version::TLS12];
pub(crate) const TLS13_ONLY: &[&SupportedProtocolVersion] = &[&rustls::version::TLS13];

/// A client config: these versions, these roots only, these ALPN protocols.
pub(crate) fn client(
    versions: &[&'static SupportedProtocolVersion],
    roots: RootCertStore,
    alpn: &[&[u8]],
) -> ClientConfig {
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    config
}

/// A TLS connection to `addr`, asking for `sni`, over `io` (a TCP stream, or one that
/// trickles).
pub(crate) async fn handshake<IO>(
    io: IO,
    config: ClientConfig,
    sni: &str,
) -> io::Result<TlsStream<IO>>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    let name = ServerName::try_from(sni.to_owned()).unwrap();
    tokio::time::timeout(
        DEADLINE,
        TlsConnector::from(Arc::new(config)).connect(name, io),
    )
    .await
    .expect("the handshake neither finished nor failed in time")
}

pub(crate) async fn tcp(addr: SocketAddr) -> TcpStream {
    let stream = TcpStream::connect(addr).await.unwrap();
    stream.set_nodelay(true).unwrap();
    stream
}

/// The rustls error behind a failed handshake, if it is one.
pub(crate) fn tls_error(error: &io::Error) -> Option<&rustls::Error> {
    error.get_ref()?.downcast_ref::<rustls::Error>()
}

/// Deterministic bytes that are not a repeating short pattern (xorshift).
pub(crate) fn payload(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

/// Sends `data` and reads the echo of it at the same time; returns the stream for more.
pub(crate) async fn echo_through<S>(stream: S, data: &[u8]) -> S
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let sent = data.to_vec();
    let sending = tokio::spawn(async move {
        writer.write_all(&sent).await.unwrap();
        writer.flush().await.unwrap();
        writer
    });
    let mut echoed = vec![0u8; data.len()];
    tokio::time::timeout(DEADLINE, reader.read_exact(&mut echoed))
        .await
        .expect("the echo did not come back in time")
        .expect("reading the echo");
    if let Some(at) = echoed.iter().zip(data).position(|(a, b)| a != b) {
        panic!("the echo differs at byte {at} of {}", data.len());
    }
    let writer = sending.await.unwrap();
    reader.unsplit(writer)
}

/// Ends the client's stream (TLS close_notify, then FIN) and reads to the end the other side
/// passes on.
pub(crate) async fn close<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S) {
    stream.shutdown().await.unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(DEADLINE, stream.read_to_end(&mut rest))
        .await
        .expect("the other side did not end its stream")
        .expect("a clean end");
    assert!(rest.is_empty(), "{} bytes after the close", rest.len());
}

/// Has the peer closed this TCP connection (end of stream or reset), without sending a byte?
pub(crate) async fn assert_closed(mut stream: TcpStream, what: &str) {
    let mut byte = [0u8; 1];
    match tokio::time::timeout(DEADLINE, stream.read(&mut byte)).await {
        Err(_) => panic!("{what}: the bridge did not close the connection"),
        Ok(Ok(0)) | Ok(Err(_)) => {}
        Ok(Ok(n)) => panic!("{what}: {n} byte(s) came back instead of a close"),
    }
}

/// A stream whose first `left` written bytes go out `chunk` bytes at a time, `gap` apart — a
/// ClientHello in several TCP segments.
pub(crate) struct Trickle {
    inner: TcpStream,
    left: usize,
    chunk: usize,
    gap: Duration,
    pause: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl Trickle {
    pub(crate) fn new(inner: TcpStream, left: usize, chunk: usize, gap: Duration) -> Self {
        Self {
            inner,
            left,
            chunk,
            gap,
            pause: None,
        }
    }
}

impl AsyncWrite for Trickle {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.left == 0 {
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        }
        if let Some(pause) = this.pause.as_mut() {
            ready!(pause.as_mut().poll(cx));
            this.pause = None;
        }
        let n = buf.len().min(this.chunk).min(this.left);
        let written = ready!(Pin::new(&mut this.inner).poll_write(cx, &buf[..n]))?;
        this.left -= written;
        if this.left > 0 {
            this.pause = Some(Box::pin(tokio::time::sleep(this.gap)));
        }
        Poll::Ready(Ok(written))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

impl AsyncRead for Trickle {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}
