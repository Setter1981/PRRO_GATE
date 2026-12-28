//! Lane U: which USB printer gets the job. Printers of two models, some with one serial number and
//! some with none, are plugged in, pulled out, moved to another socket and held by other programs;
//! the system gives the first free device file to the one that comes, so the file of a printer that
//! went is soon another one's. A job is on the printer its description means, whole or up to where the
//! printer was pulled out, and on no other; what cannot be told, held or opened is said by its name.
//!
//! The printers here are the test's own; the calls of the systems are not driven.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::{reason, v2};
use print_service::config::Platform;
use print_service::printers::{device_of, Registry, Systems};
use print_service::serial::{Fault, Lines, SerialError, SerialPort, Step as At};
use print_service::usb::{UsbDevice, UsbSystem};
use print_service::{api, Settings};
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;
use serde_json::{json, Value};

use crate::common::{check_kinds, get,ok, post_json, seeds, virtually, word, Tally, Verdict};

/// The printers there are: the model and the serial number.
const PRINTERS: [(u16, Option<&str>); 6] = [
    (1, Some("J1")),
    (1, Some("J2")),
    (1, Some("0000")),
    (1, Some("0000")),
    (1, None),
    (2, None),
];

const SOCKETS: usize = 5;

fn socket(n: usize) -> String {
    format!("1-1.{n}")
}

#[derive(Debug, Clone, Copy)]
enum Change {
    /// Into a socket; what is in it is pulled out, and the printer itself, if it is in another.
    Plug(usize, usize),
    Pull(usize),
    /// Another program opened it, or closed it.
    Held(usize, bool),
    /// Another driver has it, or not any more.
    Taken(usize, bool),
    /// What its port status says from now on; `None`: it cannot be had.
    Says(usize, Option<u8>),
}

/// How a request says which printer it means.
#[derive(Debug, Clone, Copy)]
struct Means {
    printer: usize,
    serial: Option<Serial>,
    socket: Option<Socket>,
    keep: bool,
}

#[derive(Debug, Clone, Copy)]
enum Serial {
    Its,
    /// The same in small letters.
    Small,
    /// Of no printer.
    Wrong,
}

#[derive(Debug, Clone, Copy)]
enum Socket {
    /// Where the printer is now.
    Its,
    Of(usize),
}

#[derive(Debug, Clone, Copy)]
enum Ask {
    Job {
        means: Means,
        /// Only for a printer that is ready.
        checked: bool,
        /// The printer is pulled out when it has so many bytes of the job.
        pulled: Option<usize>,
    },
    Look(Means),
    List,
}

type Step = (Vec<Change>, Ask);

fn change() -> impl Strategy<Value = Change> {
    let printer = || 0..PRINTERS.len();
    let byte = select(&[None, Some(0x18), Some(0x18), Some(0x38), Some(0x00)][..]);
    prop_oneof![
        8 => (printer(), 0..SOCKETS).prop_map(|(p, s)| Change::Plug(p, s)),
        3 => printer().prop_map(Change::Pull),
        2 => (printer(), any::<bool>()).prop_map(|(p, on)| Change::Held(p, on)),
        2 => (printer(), any::<bool>()).prop_map(|(p, on)| Change::Taken(p, on)),
        2 => (printer(), byte).prop_map(|(p, byte)| Change::Says(p, byte)),
    ]
}

fn means() -> impl Strategy<Value = Means> {
    let serial = prop_oneof![
        6 => Just(Some(Serial::Its)),
        1 => Just(Some(Serial::Small)),
        1 => Just(Some(Serial::Wrong)),
        5 => Just(None),
    ];
    let socket = prop_oneof![
        3 => Just(Some(Socket::Its)),
        1 => (0..SOCKETS).prop_map(|n| Some(Socket::Of(n))),
        4 => Just(None),
    ];
    let keep = proptest::bool::weighted(0.6);
    (0..PRINTERS.len(), serial, socket, keep).prop_map(|(printer, serial, socket, keep)| Means {
        printer,
        serial,
        socket,
        keep,
    })
}

/// Things that happen, each time followed by a request. A half of the requests mean what the one
/// before did, for a kept printer to be met again.
fn steps() -> impl Strategy<Value = Vec<Step>> {
    let pulled = prop_oneof![
        8 => Just(None),
        1 => Just(Some(0)),
        1 => (1..30usize).prop_map(Some),
    ];
    let ask = prop_oneof![
        6 => (any::<bool>(), pulled).prop_map(|(checked, pulled)| Some((checked, pulled))),
        2 => Just(None),
    ];
    let list = proptest::bool::weighted(0.1);
    let step = (vec(change(), 0..4), means(), any::<bool>(), ask, list);
    let begin = vec((0..PRINTERS.len(), 0..SOCKETS), 1..5);
    (begin, vec(step, 1..12)).prop_map(|(begin, steps)| {
        let mut last: Option<Means> = None;
        let mut all: Vec<Step> = Vec::new();
        for (mut changes, means, again, ask, list) in steps {
            if all.is_empty() {
                let plugged = begin.iter().map(|&(p, s)| Change::Plug(p, s));
                changes.splice(0..0, plugged);
            }
            let means = last.filter(|_| again).unwrap_or(means);
            last = Some(means);
            let ask = match ask {
                _ if list => Ask::List,
                Some((checked, pulled)) => Ask::Job {
                    means,
                    checked,
                    pulled,
                },
                None => Ask::Look(means),
            };
            all.push((changes, ask));
        }
        all
    })
}

/// The kinds of cases: what [`MET`] counts begins one of them each, and any other steps follow.
fn kinds() -> [BoxedStrategy<Vec<Step>>; 4] {
    let its = |printer, keep| Means {
        printer,
        serial: Some(Serial::Its),
        socket: None,
        keep,
    };
    let job = |means, checked, pulled| Ask::Job {
        means,
        checked,
        pulled,
    };
    // Kept, pulled out, and found in another socket; its file is another printer's by then.
    let again = (0..2usize, 2..PRINTERS.len(), any::<bool>()).prop_map(move |(p, other, checked)| {
        let ask = job(its(p, true), checked, None);
        let moved = vec![
            Change::Pull(p),
            Change::Plug(other, 1),
            Change::Plug(p, 2),
        ];
        vec![(vec![Change::Plug(p, 0)], ask), (moved, ask)]
    });
    // One serial number on two printers; one of them pulled out, and the other another driver's; and
    // then another program's.
    let refused = (2..4usize, any::<bool>()).prop_map(move |(p, checked)| {
        let ask = job(its(p, false), checked, None);
        let two = vec![Change::Plug(2, 0), Change::Plug(3, 1)];
        let taken = vec![Change::Pull(5 - p), Change::Taken(p, true)];
        let held = vec![Change::Taken(p, false), Change::Held(p, true)];
        vec![(two, ask), (taken, ask), (held, ask)]
    });
    // Not ready; and then so, and pulled out in the middle of the job.
    let out = (0..2usize, 1..30usize, any::<bool>()).prop_map(move |(p, taken, keep)| {
        let no_paper = vec![Change::Plug(p, 0), Change::Says(p, Some(0x38))];
        let fine = vec![Change::Says(p, Some(0x18))];
        vec![
            (no_paper, job(its(p, keep), true, None)),
            (fine, job(its(p, keep), false, Some(taken))),
        ]
    });
    let begun = |with: BoxedStrategy<Vec<Step>>| {
        let case = (with, steps()).prop_map(|(with, then)| [with, then].concat());
        case.boxed()
    };
    [
        steps().boxed(),
        begun(again.boxed()),
        begun(refused.boxed()),
        begun(out.boxed()),
    ]
}

/// A printer that is plugged in.
#[derive(Debug, Clone, Copy)]
struct Plugged {
    printer: usize,
    socket: usize,
    /// The number of its device file.
    file: usize,
    /// Which plugging in it is, of all; a change of its driver is one.
    time: usize,
}

#[derive(Clone, Default)]
struct Seen {
    bus: Vec<Plugged>,
    times: usize,
    held: [bool; 6],
    taken: [bool; 6],
    says: [Option<u8>; 6],
    /// The open handles, by the plugging in they were made in.
    open: Vec<usize>,
    /// What each printer got, a write each.
    got: Vec<(usize, Vec<u8>)>,
    /// See [`Ask::Job`].
    pulled: Option<usize>,
    broken: Vec<String>,
}

impl Seen {
    fn at(&self, printer: usize) -> Option<Plugged> {
        self.bus.iter().copied().find(|p| p.printer == printer)
    }

    fn pull(&mut self, printer: usize) {
        self.bus.retain(|p| p.printer != printer);
    }

    fn change(&mut self, change: Change) {
        match change {
            Change::Plug(printer, socket) => {
                self.pull(printer);
                self.bus.retain(|p| p.socket != socket);
                let used = |n: &usize| self.bus.iter().any(|p| p.file == *n);
                let file = (0..).find(|n| !used(n)).unwrap();
                self.times += 1;
                self.bus.push(Plugged {
                    printer,
                    socket,
                    file,
                    time: self.times,
                });
            }
            Change::Pull(printer) => self.pull(printer),
            Change::Held(printer, on) => self.held[printer] = on,
            Change::Taken(printer, on) => {
                self.taken[printer] = on;
                // A driver that lets go of a printer leaves every handle on it dead.
                self.times += 1;
                let its = self.bus.iter_mut().filter(|p| p.printer == printer);
                its.for_each(|p| p.time = self.times);
            }
            Change::Says(printer, byte) => self.says[printer] = byte,
        }
    }
}

#[derive(Clone)]
struct Bus(Arc<Mutex<Seen>>);

impl Bus {
    fn with<T>(&self, f: impl FnOnce(&mut Seen) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }
}

impl UsbSystem for Bus {
    fn list(&self) -> Result<Vec<UsbDevice>, String> {
        let device = |s: &Seen, p: &Plugged| {
            let (model, serial) = PRINTERS[p.printer];
            UsbDevice {
                vendor_id: 0x04B8,
                product_id: model,
                serial: serial.map(String::from),
                port_path: Some(socket(p.socket)),
                id: None,
                path: (!s.taken[p.printer]).then(|| format!("lp{}", p.file)),
            }
        };
        Ok(self.with(|s| s.bus.iter().map(|p| device(s, p)).collect()))
    }

    fn open(&self, path: &str) -> Result<Box<dyn SerialPort>, SerialError> {
        let error = |fault, text: &str| Err(SerialError::new(At::Open, fault, text));
        let opened = self.with(|s| {
            let its = |p: &&Plugged| format!("lp{}", p.file) == path;
            match s.bus.iter().find(its).copied() {
                None => error(Fault::Failed, "no such file"),
                Some(p) if s.held[p.printer] || s.open.contains(&p.time) => {
                    error(Fault::Busy, "held")
                }
                Some(p) => {
                    s.open.push(p.time);
                    Ok(p.time)
                }
            }
        })?;
        Ok(Box::new(Handle {
            bus: self.clone(),
            time: opened,
        }))
    }
}

/// An open printer. It is good as long as that printer stays plugged in.
struct Handle {
    bus: Bus,
    time: usize,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.bus.with(|s| s.open.retain(|t| *t != self.time));
    }
}

impl Handle {
    fn printer(&self, s: &Seen) -> Result<usize, SerialError> {
        let there = s.bus.iter().find(|p| p.time == self.time);
        let gone = SerialError::new(At::Write, Fault::Failed, "no such device");
        there.map(|p| p.printer).ok_or(gone)
    }
}

impl SerialPort for Handle {
    fn write(&mut self, bytes: &[u8], _deadline: Instant) -> Result<(), SerialError> {
        self.bus.with(|s| {
            let printer = self.printer(s)?;
            let pulled = s.pulled.take().filter(|n| *n < bytes.len());
            let taken = pulled.unwrap_or(bytes.len());
            if taken > 0 {
                s.got.push((printer, bytes[..taken].to_vec()));
            }
            if pulled.is_some() {
                s.pull(printer);
                self.printer(s).map_err(|e| e.after(taken))?;
            }
            Ok(())
        })
    }

    fn drain(&mut self, _deadline: Instant) -> Result<(), SerialError> {
        self.bus.with(|s| self.printer(s)).map(|_| ())
    }

    fn lines(&self) -> Result<Lines, SerialError> {
        self.bus
            .with(|s| s.broken.push("a USB printer has no lines".into()));
        Ok(Lines::default())
    }

    fn forget_input(&mut self) -> Result<(), SerialError> {
        Ok(())
    }

    fn read(&mut self, _deadline: Instant) -> Result<Option<u8>, SerialError> {
        Ok(None)
    }

    fn port_status(&self) -> Result<Option<u8>, SerialError> {
        self.bus.with(|s| Ok(s.says[self.printer(s)?]))
    }

    fn still_there(&self) -> Result<(), SerialError> {
        self.bus.with(|s| self.printer(s)).map(|_| ())
    }
}

/// Serial numbers are compared so.
fn small(text: &str) -> String {
    text.to_ascii_lowercase()
}

/// What a description comes to: the plugging in of its printer, or why there is none.
type Who = Result<Plugged, &'static str>;

/// By the words of the contract: the serial number says which one; the socket, when no serial number
/// is given, or among those that share it.
fn who(s: &Seen, model: u16, serial: Option<&str>, place: Option<&str>) -> Who {
    let mut fit = s.bus.clone();
    fit.retain(|p| PRINTERS[p.printer].0 == model);
    if let Some(serial) = serial {
        fit.retain(|p| PRINTERS[p.printer].1.map(small) == Some(small(serial)));
    }
    if serial.is_none() || fit.len() > 1 {
        fit.retain(|p| place.is_none_or(|place| socket(p.socket) == place));
    }
    match fit[..] {
        [] => Err(reason::DEVICE_CONNECT),
        [one] if s.taken[one.printer] => Err(v2::reason::USB_INTERFACE_TAKEN),
        // By the service itself, for another description: a description comes to its own handle first.
        [one] if s.open.contains(&one.time) => Err(v2::reason::USB_DESCRIBED_TWICE),
        [one] if s.held[one.printer] => Err(v2::reason::DEVICE_BUSY),
        [one] => Ok(one),
        _ => Err(v2::reason::USB_AMBIGUOUS),
    }
}

/// The model, the serial number and the socket in a connection.
fn said(connection: &Value) -> (u16, Option<String>, Option<String>) {
    let field = |name: &str| connection[name].as_str().map(String::from);
    let model = connection["product_id"].as_u64().unwrap() as u16;
    (model, field("serial"), field("port_path"))
}

/// What the port status of `printer` says: ready or not, or nothing.
fn says(s: &Seen, printer: usize) -> &'static str {
    match s.says[printer] {
        None => "unknown",
        Some(0x18) => "yes",
        Some(_) => "no",
    }
}

const MET: [&str; 8] = [
    "a job on the right one of several",
    "a kept printer that was pulled out, found again",
    "and its file was another printer's by then",
    "a description that fits several",
    "a printer another driver has",
    "a printer that is held",
    "a job for a printer that is not ready",
    "a printer pulled out in the middle of a job",
];

struct Run {
    app: Router,
    bus: Bus,
    /// The kept handles, by the description: the plugging in and the file.
    kept: BTreeMap<String, Plugged>,
    met: [u32; 8],
}

impl Run {
    /// The connection as a request has it.
    fn connection(&self, m: &Means) -> Value {
        let (model, its) = PRINTERS[m.printer];
        let serial = m.serial.and_then(|s| match s {
            Serial::Its => its.map(String::from),
            Serial::Small => its.map(small),
            Serial::Wrong => Some("J9".to_string()),
        });
        let place = m.socket.and_then(|p| match p {
            Socket::Its => self.bus.with(|s| s.at(m.printer)).map(|p| p.socket),
            Socket::Of(n) => Some(n),
        });
        let hold = if m.keep { "keep_open" } else { "per_job" };
        let mut c = json!({"kind": "usb", "vendor_id": 0x04B8, "product_id": model, "hold": hold});
        if let Some(serial) = serial {
            c["serial"] = json!(serial);
        }
        if let Some(place) = place {
            c["port_path"] = json!(socket(place));
        }
        c
    }

    /// The connection, its description alone, the printer the service must come to, and whether that is
    /// the kept one. One that was kept and is gone is kept no more.
    fn target(&mut self, m: &Means) -> (Value, String, Who, bool) {
        let c = self.connection(m);
        let (model, serial, place) = said(&c);
        let key = format!("{model} {serial:?} {place:?}").to_ascii_lowercase();
        let kept = self.kept.get(&key).copied();
        let bus = self.bus.clone();
        let who = |s: &Seen| who(s, model, serial.as_deref(), place.as_deref());
        let (is_there, found, file_of) = bus.with(|s| {
            let there = |k: &Plugged| s.bus.iter().any(|p| p.time == k.time);
            let another = |k: &Plugged| s.bus.iter().any(|p| p.file == k.file);
            (
                kept.filter(there),
                who(s),
                kept.is_some_and(|k| another(&k)),
            )
        });
        if kept.is_some() && is_there.is_none() {
            self.kept.remove(&key);
            self.met[1] += u32::from(found.is_ok());
            self.met[2] += u32::from(found.is_ok() && file_of);
        }
        (c, key, is_there.map_or(found, Ok), is_there.is_some())
    }

    async fn job(&mut self, m: &Means, n: usize, checked: bool, pulled: Option<usize>) -> Verdict {
        let (connection, key, mut found, had) = self.target(m);
        let text = format!("#{n};");
        // A plain job comes as raw bytes, whose number is known.
        let data = [text.as_bytes(), &[b'x'; 30]].concat();
        let (path, mut body) = if checked {
            let profile = json!({"base": "80mm", "check_before_print": true});
            let printer = json!({"connection": connection, "profile": profile});
            let items = json!([{"kind": "text", "text": text}]);
            ("/v2/print", json!({"printer": printer, "items": items}))
        } else {
            let data = BASE64_STANDARD.encode(&data);
            ("/v2/raw", json!({"connection": connection, "data": data}))
        };
        body["schema_version"] = json!(2);
        body["mode"] = json!("wait");
        let mut pulled = pulled.filter(|n| !checked && *n < data.len() && found.is_ok());
        self.bus.with(|s| {
            s.pulled = pulled;
            s.got.clear();
        });
        let mut bus = self.bus.with(|s| s.clone());
        let one_of = bus.bus.len();
        if let (Ok(p), Some(0), true) = (found, pulled, had) {
            // The kept one takes nothing: it is looked for once more, without the one that is gone.
            bus.pull(p.printer);
            let (model, serial, place) = said(&connection);
            found = who(&bus, model, serial.as_deref(), place.as_deref());
            pulled = None;
        }
        let ready = found.map(|p| says(&bus, p.printer));
        // On paper: the printer, and how much of the job.
        let (want, paper) = match (found, pulled) {
            _ if checked && matches!(ready, Ok("no") | Err(reason::DEVICE_CONNECT)) => {
                (("not_ready", ""), None)
            }
            (Err(why), _) => (("failed", why), None),
            (Ok(p), None) => (("printed", ""), Some((p.printer, None))),
            (Ok(p), Some(taken)) => {
                self.met[7] += u32::from(taken > 0);
                let part = (taken > 0).then_some((p.printer, Some(taken)));
                (("failed", reason::DEVICE_WRITE), part)
            }
        };
        let (_, a) = post_json(&self.app, path, &body).await;
        let told = (word(&a, "outcome"), word(&a, "reason_code"));
        ok(told == want, || format!("not {want:?}: {a}"))?;
        let got = self.bus.with(|s| s.got.clone());
        let right = match (&paper, &got[..]) {
            (None, []) => true,
            (Some((printer, None)), [(on, bytes)]) => {
                let whole = bytes.windows(text.len()).any(|w| w == text.as_bytes());
                on == printer && whole && (checked || *bytes == data)
            }
            (Some((printer, Some(taken))), [(on, bytes)]) => {
                on == printer && *bytes == data[..*taken]
            }
            _ => false,
        };
        ok(right, || format!("{got:?} instead of {paper:?}: {a}"))?;
        if want.1 == v2::reason::USB_AMBIGUOUS {
            self.met[3] += 1;
            self.names_the_sockets(&connection, word(&a, "reason_text"))?;
        }
        self.met[0] += u32::from(want.0 == "printed" && one_of > 1);
        self.met[4] += u32::from(want.1 == v2::reason::USB_INTERFACE_TAKEN);
        let held = [v2::reason::DEVICE_BUSY, v2::reason::USB_DESCRIBED_TWICE];
        self.met[5] += u32::from(held.contains(&want.1));
        self.met[6] += u32::from(want.0 == "not_ready" && found.is_ok());
        self.kept.remove(&key);
        if let (Ok(p), true, true) = (found, m.keep, want.0 != "failed") {
            self.kept.insert(key, p);
        }
        Ok(())
    }

    /// The refusal names the socket of each printer that fits.
    fn names_the_sockets(&self, c: &Value, text: &str) -> Verdict {
        let (model, serial, _) = said(c);
        let fits = |p: &&Plugged| {
            let (its_model, its) = PRINTERS[p.printer];
            let same = |s: &String| its.map(small) == Some(small(s));
            its_model == model && serial.as_ref().is_none_or(same)
        };
        let sockets: Vec<String> = self.bus.with(|s| {
            let fit = s.bus.iter().filter(fits);
            fit.map(|p| socket(p.socket)).collect()
        });
        ok(sockets.iter().all(|s| text.contains(s.as_str())), || {
            format!("{text:?} does not name {sockets:?}")
        })
    }

    async fn look(&mut self, m: &Means) -> Verdict {
        let (connection, _, found, _) = self.target(m);
        self.bus.with(|s| s.got.clear());
        let printer = json!({"connection": connection, "profile": {"base": "80mm"}});
        let body = json!({"schema_version": 2, "printer": printer});
        let (code, a) = post_json(&self.app, "/v2/look", &body).await;
        let want = match found {
            Ok(p) => match self.bus.with(|s| says(s, p.printer)) {
                "no" => ("not_ready", "no"),
                ready => ("ready", ready),
            },
            Err(reason::DEVICE_CONNECT) => ("unreachable", "no"),
            Err(_) => ("unknown", "unknown"),
        };
        let told = (word(&a, "state"), word(&a["status"], "ready"));
        ok(code == 200 && told == want, || {
            format!("not {want:?}: {code} {a}")
        })?;
        let got = self.bus.with(|s| s.got.len());
        ok(got == 0, || "a look printed".into())
    }

    /// The list has every printer that is plugged in, and says which can be opened.
    async fn list(&self) -> Verdict {
        let (code, a) = get(&self.app, "/v2/system/usb").await;
        let list: v2::UsbPrinterList =
            serde_json::from_value(a.clone()).map_err(|e| format!("{e}: {code} {a}"))?;
        let mut told = list.printers;
        told.sort_by(|a, b| a.port_path.cmp(&b.port_path));
        let mut want = self.bus.with(|s| {
            let one = |p: &Plugged| {
                let shut = s.taken[p.printer] || s.held[p.printer] || s.open.contains(&p.time);
                (socket(p.socket), PRINTERS[p.printer], !shut)
            };
            s.bus.iter().map(one).collect::<Vec<_>>()
        });
        want.sort();
        let said = told.iter().map(|p| {
            let place = p.port_path.clone().unwrap_or_default();
            (place, (p.product_id, p.serial.as_deref()), p.can_open)
        });
        let right =
            said.eq(want.iter().cloned()) && told.iter().all(|p| p.why_not.is_none() == p.can_open);
        ok(code == 200 && list.supported && right, || {
            format!("{told:?} instead of {want:?}")
        })
    }

    /// Between two requests only the kept printers are open.
    fn only_kept_are_open(&self) -> Verdict {
        let mut kept: Vec<usize> = self.kept.values().map(|p| p.time).collect();
        let (mut open, broken) = self.bus.with(|s| (s.open.clone(), s.broken.join("; ")));
        kept.sort_unstable();
        open.sort_unstable();
        ok(broken.is_empty(), || broken)?;
        ok(open == kept, || format!("open: {open:?}, not {kept:?}"))
    }
}

async fn on_the_bus(steps: &[Step]) -> Result<[u32; 8], String> {
    let bus = Bus(Arc::default());
    let settings = Settings {
        // Of real time: a held printer is tried again so long, and every other job has it from its
        // open to its first byte.
        write_timeout: Duration::from_millis(100),
        // Of the runtime's time, which goes on by hours while a held printer is tried again.
        max_wait: Duration::from_secs(30_000_000),
        idle_printer: Duration::from_secs(30_000_000),
        max_described_printers: 1000,
        ..Settings::default()
    };
    let systems = Systems {
        platform: Platform::Windows,
        spooler: None,
        drawer: None,
        serial: None,
        usb: Some(Arc::new(bus.clone())),
        devices: Arc::new(device_of),
    };
    let reg = Registry::start_on(&settings, systems);
    let mut run = Run {
        app: api::router(reg.clone()),
        bus,
        kept: BTreeMap::new(),
        met: [0; 8],
    };
    for (n, (changes, ask)) in steps.iter().enumerate() {
        for change in changes {
            run.bus.with(|s| s.change(*change));
        }
        let done = match ask {
            Ask::Job {
                means,
                checked,
                pulled,
            } => run.job(means, n, *checked, *pulled).await,
            Ask::Look(means) => run.look(means).await,
            Ask::List => run.list().await,
        };
        done.and_then(|()| run.only_kept_are_open())
            .map_err(|e| format!("step {n}: {e}"))?;
    }
    reg.begin_stop();
    reg.join_workers().await;
    let left = run.bus.with(|s| s.open.len());
    ok(left == 0, || format!("{left} are open after the stop"))?;
    Ok(run.met)
}

#[test]
fn a_job_is_on_the_usb_printer_it_describes_and_on_no_other() {
    let kinds = kinds();
    let tallies = MET.map(|what| Tally::of(what, kinds.len() as u32));
    check_kinds(seeds!("usb"), &kinds, &tallies.each_ref(), |steps| {
        let met = virtually(on_the_bus(steps))?;
        for (tally, n) in tallies.iter().zip(met) {
            tally.when(n > 0);
        }
        Ok(())
    });
}
