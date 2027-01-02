//! Test scaffolding: the service on a free local port, and stub TCP printers.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use print_service::Settings;
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

/// The service, started in this test's runtime.
pub struct Service {
    pub base: String,
    client: reqwest::Client,
    stop: Option<oneshot::Sender<()>>,
    handle: Option<JoinHandle<std::io::Result<()>>>,
}

impl Service {
    pub async fn start(toml: &str) -> Service {
        let settings = Settings::from_toml(toml).expect("test settings");
        Service::start_with(settings).await
    }

    /// The stub printers are on this computer, where a request may describe none by default.
    pub async fn start_with(settings: Settings) -> Service {
        Service::start_as_is(Settings {
            allow_local_described_printers: true,
            ..settings
        })
        .await
    }

    /// With these settings and nothing else.
    pub async fn start_as_is(settings: Settings) -> Service {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(print_service::serve(settings, listener, async {
            let _ = rx.await;
        }));
        Service {
            base: format!("http://{addr}"),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap(),
            stop: Some(tx),
            handle: Some(handle),
        }
    }

    async fn answer(r: reqwest::Response) -> (u16, Value) {
        let code = r.status().as_u16();
        let v: Value = r.json().await.expect("a JSON answer");
        (code, v)
    }

    pub async fn print(&self, body: Value) -> (u16, Value) {
        let r = self
            .client
            .post(format!("{}/v1/print", self.base))
            .json(&body)
            .send()
            .await
            .expect("POST /v1/print");
        Service::answer(r).await
    }

    pub async fn post_raw(&self, path: &str, body: &str) -> (u16, Value) {
        let r = self
            .client
            .post(format!("{}{path}", self.base))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .expect("POST");
        Service::answer(r).await
    }

    pub async fn get(&self, path: &str) -> (u16, Value) {
        let r = self
            .client
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .expect("GET");
        Service::answer(r).await
    }

    /// An answer as it is sent, byte for byte.
    pub async fn text(&self, path: &str) -> String {
        let asked = self.client.get(format!("{}{path}", self.base));
        let answer = asked.send().await.expect("GET");
        answer.text().await.expect("a text")
    }

    pub async fn post(&self, path: &str) -> (u16, Value) {
        let r = self
            .client
            .post(format!("{}{path}", self.base))
            .send()
            .await
            .expect("POST");
        Service::answer(r).await
    }

    /// One printer's entry of `GET /v1/printers`.
    pub async fn printer_state(&self, name: &str) -> Value {
        let (_, v) = self.get("/v1/printers").await;
        v["printers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("no printer {name} in {v}"))
    }

    /// Send the stop signal; returns the serve task (await it to see the stop finish).
    pub fn signal_stop(&mut self) -> JoinHandle<std::io::Result<()>> {
        let _ = self.stop.take().unwrap().send(());
        self.handle.take().unwrap()
    }

    /// Stop and wait; returns how long the stop took.
    pub async fn stop(mut self) -> Duration {
        let t = Instant::now();
        let h = self.signal_stop();
        tokio::time::timeout(Duration::from_secs(60), h)
            .await
            .expect("the service stops")
            .unwrap()
            .unwrap();
        t.elapsed()
    }
}

/// A `[[printer]]` entry for a network printer (58 mm base unless `extra` says otherwise).
pub fn tcp(name: &str, address: &str, extra: &str) -> String {
    format!(
        "[[printer]]\nname = \"{name}\"\nmethod = \"escpos_tcp\"\naddress = \"{address}\"\n{}\n",
        with_base(extra)
    )
}

/// A `[[printer]]` entry for a folder printer.
pub fn file(name: &str, dir: &std::path::Path, extra: &str) -> String {
    format!(
        "[[printer]]\nname = \"{name}\"\nmethod = \"file\"\ndir = '{}'\n{}\n",
        dir.display(),
        with_base(extra)
    )
}

/// A `[[printer]]` entry for a Windows printer (method `windows_raw`), named by its Windows name
/// (a TOML literal string: no `'` in it).
pub fn windows(name: &str, printer: &str, extra: &str) -> String {
    format!(
        "[[printer]]\nname = \"{name}\"\nmethod = \"windows_raw\"\nprinter = '{printer}'\n{}\n",
        with_base(extra)
    )
}

fn with_base(extra: &str) -> String {
    if extra.contains("base") {
        extra.to_string()
    } else {
        format!("base = \"58mm\"\n{extra}")
    }
}

/// A print request to a named printer.
pub fn job(printer: &str, mode: &str, items: Value) -> Value {
    serde_json::json!({"schema_version": 1, "printer": printer, "mode": mode, "items": items})
}

/// A version 2 job for the network printer at `address`, that is waited for.
pub fn described_job(address: &str, profile: &Value, items: &Value) -> Value {
    serde_json::json!({
        "schema_version": 2,
        "printer": {"connection": {"kind": "tcp", "address": address}, "profile": profile},
        "mode": "wait",
        "items": items,
    })
}

/// Print a version 2 job: the answer, and the bytes the printer got but `ESC @`, the print area of a
/// 58 mm paper and the code page.
pub async fn printed(stub: &StubPrinter, body: &Value) -> (Value, Vec<u8>) {
    let svc = Service::start("").await;
    let before = stub.jobs().len();
    let (code, a) = svc.post_raw("/v2/print", &body.to_string()).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    let jobs = stub.wait_jobs(before + 1, Duration::from_secs(10)).await;
    let bytes = jobs.last().unwrap();
    let profile = &body["printer"]["profile"];
    let mut init = vec![0x1B, 0x40];
    if profile["base"] == "58mm" {
        let dots = profile["dots_per_line"].as_u64().unwrap_or(384);
        init.extend([0x1D, 0x57, (dots % 256) as u8, (dots / 256) as u8]);
    }
    assert_eq!(bytes[..init.len()], init);
    let page = bytes.windows(2).position(|w| w == [0x1B, 0x74]).unwrap();
    let head = bytes[init.len()..page].to_vec();
    (a, [head, bytes[page + 3..].to_vec()].concat())
}

/// A stub network printer: it accepts connections and, once released (at once for
/// [`StubPrinter::recording`]), reads each connection to its end and records the bytes. Its
/// receive buffer is small, like a real printer's, so a big job fills it and the sender
/// blocks while the stub does not read.
pub struct StubPrinter {
    pub addr: SocketAddr,
    jobs: Arc<Mutex<Vec<Vec<u8>>>>,
    /// The same by the number of the connection each came by.
    numbered: Arc<Mutex<BTreeMap<usize, Vec<u8>>>>,
    connections: Arc<Mutex<usize>>,
    release: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl StubPrinter {
    /// Reads every connection to its end at once.
    pub async fn recording() -> StubPrinter {
        StubPrinter::spawn(true)
    }

    /// Accepts and does not read until [`StubPrinter::release`] (a printer that hangs;
    /// never released = "accepts and never reads").
    pub async fn paused() -> StubPrinter {
        StubPrinter::spawn(false)
    }

    fn spawn(released: bool) -> StubPrinter {
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(64).unwrap();
        let addr = listener.local_addr().unwrap();
        let jobs = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(Mutex::new(0usize));
        let (release, release_rx) = watch::channel(released);
        let numbered = Arc::new(Mutex::new(BTreeMap::new()));
        let (j, c, all) = (jobs.clone(), connections.clone(), numbered.clone());
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut conn, _)) = listener.accept().await else {
                    return;
                };
                let n = {
                    let mut c = c.lock().unwrap();
                    *c += 1;
                    *c
                };
                let (j, all, mut rel) = (j.clone(), all.clone(), release_rx.clone());
                tokio::spawn(async move {
                    let _ = rel.wait_for(|r| *r).await;
                    let mut buf = Vec::new();
                    let _ = conn.read_to_end(&mut buf).await;
                    all.lock().unwrap().insert(n, buf.clone());
                    j.lock().unwrap().push(buf);
                });
            }
        });
        StubPrinter {
            addr,
            numbered,
            jobs,
            connections,
            release,
            task,
        }
    }

    pub fn address(&self) -> String {
        self.addr.to_string()
    }

    pub fn release(&self) {
        self.release.send_replace(true);
    }

    pub fn jobs(&self) -> Vec<Vec<u8>> {
        self.jobs.lock().unwrap().clone()
    }

    /// The recorded jobs in the order their connections came, whichever was read to its end
    /// first; a connection that sent nothing (a look) is left out.
    pub fn jobs_as_they_came(&self) -> Vec<Vec<u8>> {
        let all = self.numbered.lock().unwrap();
        all.values().filter(|j| !j.is_empty()).cloned().collect()
    }

    pub fn connections(&self) -> usize {
        *self.connections.lock().unwrap()
    }

    /// The recorded jobs once there are at least `n` (or after `within`).
    pub async fn wait_jobs(&self, n: usize, within: Duration) -> Vec<Vec<u8>> {
        let deadline = Instant::now() + within;
        loop {
            let jobs = self.jobs();
            if jobs.len() >= n || Instant::now() >= deadline {
                return jobs;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Drop for StubPrinter {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// An address where nobody answers for as long as this value is kept (see [`refusing_address`]).
pub struct Refusing {
    address: String,
    _held: TcpSocket,
}

impl std::ops::Deref for Refusing {
    type Target = str;

    fn deref(&self) -> &str {
        &self.address
    }
}

/// An address where nothing listens: a connection is refused at once (Windows asks a closed port
/// again for about two seconds before it says so). The port is bound and not listening, so that
/// nobody else is given it meanwhile: keep the value to the end of the test.
pub fn refusing_address() -> Refusing {
    let held = TcpSocket::new_v4().unwrap();
    held.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = held.local_addr().unwrap().to_string();
    Refusing {
        address,
        _held: held,
    }
}

/// A listener whose accept queue is full: a new connection gets no answer at all (the
/// connect hangs), like a device that is switched on but does not respond.
pub struct Unanswering {
    pub addr: SocketAddr,
    _listener: TcpListener,
    _fillers: Vec<TcpStream>,
}

impl Unanswering {
    pub async fn new() -> Unanswering {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(0).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut fillers = Vec::new();
        // Fill the accept queue (never accepted) until a connect no longer completes.
        for _ in 0..16 {
            match tokio::time::timeout(Duration::from_millis(300), TcpStream::connect(addr)).await {
                Ok(Ok(s)) => fillers.push(s),
                _ => {
                    return Unanswering {
                        addr,
                        _listener: listener,
                        _fillers: fillers,
                    }
                }
            }
        }
        panic!("the accept queue of {addr} never filled up");
    }

    pub fn address(&self) -> String {
        self.addr.to_string()
    }
}

/// A job big enough to fill a stub's buffers, so its sender blocks while the stub does not
/// read: one text item of `chars` letters.
pub fn big_items(chars: usize) -> Value {
    serde_json::json!([{"kind": "text", "text": "a".repeat(chars)}])
}
