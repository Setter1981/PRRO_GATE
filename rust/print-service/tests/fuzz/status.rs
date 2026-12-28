//! Lane S: what is said of a printer. A printer on a serial port or on USB has paper or has not, and
//! answers `DLE EOT` in time, late, with nonsense or not at all; a USB printer's port status is true,
//! says that all is well whatever is the matter, or cannot be had. A look, and a job that is sent only
//! to a printer that is ready, say what was so when it was asked — or that it is not known.
//!
//! What cannot be checked here: that the bits mean this on a real printer. The tables below are from
//! memory, as the service's are.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use print_contract::v2::SerialPortInfo;
use print_service::config::Platform;
use print_service::printers::{device_of, Registry, Systems};
use print_service::serial::{Lines, SerialError, SerialPort, SerialSettings, SerialSystem};
use print_service::status::ANSWER;
use print_service::usb::{UsbDevice, UsbSystem};
use print_service::{api, Settings};
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;
use serde_json::{json, Value};

use crate::common::{check, ok, post_json, seeds, virtually, word, Tally, Verdict};

/// What is the matter with the printer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct State {
    offline: bool,
    cover: bool,
    paper_out: bool,
    error: bool,
    cutter: bool,
    paper_low: bool,
}

impl State {
    /// The four answers.
    fn answers(&self) -> [u8; 4] {
        let bit = |on: bool, bits: u8| if on { bits } else { 0 };
        [
            bit(self.offline, 0x08),
            bit(self.cover, 0x04) | bit(self.paper_out, 0x20) | bit(self.error, 0x40),
            bit(self.cutter, 0x08) | bit(self.error, 0x20),
            bit(self.paper_low, 0x0C) | bit(self.paper_out, 0x60),
        ]
        .map(|bits| 0x12 | bits)
    }

    /// What keeps it from printing, in the contract's words.
    fn faults(&self) -> Vec<&'static str> {
        let all = [
            (self.offline, "offline"),
            (self.cover, "cover_open"),
            (self.paper_out, "paper_out"),
            (self.error, "error"),
            (self.cutter, "cutter_error"),
        ];
        let words = all.into_iter().filter(|(on, _)| *on);
        words.map(|(_, word)| word).collect()
    }
}

/// The port status of a USB printer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortStatus {
    None,
    /// The one that means that nothing is wrong, always.
    Fine,
    True,
}

/// How it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answers {
    /// Each question in so many milliseconds; in time or not.
    After(u64),
    /// So many questions, and then none.
    Stops(usize),
    /// With a byte that is no answer.
    Nonsense(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum What {
    Look,
    /// `again`: the job of the last time, by its id.
    Job {
        checked: bool,
        again: bool,
    },
}

#[derive(Debug, Clone)]
struct Step {
    /// Milliseconds after the last one.
    after: u64,
    state: State,
    answers: Answers,
    /// What the printer has said of itself before anybody asked.
    unasked: Vec<u8>,
    /// Whether the profile says how the printer is asked.
    asks: bool,
    keep: bool,
    /// Whether the flow control obeys CTS, and whether that is low. (Not on USB.)
    obeyed: bool,
    low: bool,
    /// On USB only.
    port: PortStatus,
    what: What,
}

impl Step {
    /// What the port status says is wrong; `None`: there is none.
    fn by_port(&self) -> Option<Vec<&'static str>> {
        let State {
            paper_out,
            offline,
            error,
            ..
        } = self.state;
        let all = [(paper_out, "paper_out"), (offline, "offline"), (error, "error")];
        let wrong = all.into_iter().filter(|(on, _)| *on).map(|(_, word)| word);
        match self.port {
            PortStatus::None => None,
            PortStatus::Fine => Some(Vec::new()),
            PortStatus::True => Some(wrong.collect()),
        }
    }
}

fn state() -> impl Strategy<Value = State> {
    let faults = any::<[bool; 6]>().prop_map(|on| State {
        offline: on[0],
        cover: on[1],
        paper_out: on[2],
        error: on[3],
        cutter: on[4],
        paper_low: on[5],
    });
    let low = |paper_low| State {
        paper_low,
        ..State::default()
    };
    prop_oneof![2 => any::<bool>().prop_map(low), 3 => faults]
}

fn step() -> impl Strategy<Value = Step> {
    let answers = prop_oneof![
        3 => (0..450u64).prop_map(Answers::After),
        2 => (550..950u64).prop_map(Answers::After),
        1 => (0..4usize).prop_map(Answers::Stops),
        1 => select(&[0x00, 0xFF, 0x11, 0x13, 0x02, 0x92][..]).prop_map(Answers::Nonsense),
    ];
    // Answers of a printer that is well, and of one that is not.
    let unasked = vec(select(&[0x12, 0x12, 0x1A, 0x72, 0x00][..]), 0..6);
    let what = prop_oneof![
        2 => Just(What::Look),
        3 => (proptest::bool::weighted(0.8), any::<bool>())
            .prop_map(|(checked, again)| What::Job { checked, again }),
    ];
    let line = (
        proptest::bool::weighted(0.3),
        proptest::bool::weighted(0.4),
        any::<bool>(),
        proptest::bool::weighted(0.85),
        select(&[PortStatus::None, PortStatus::Fine, PortStatus::True][..]),
    );
    let after = prop_oneof![2 => Just(0), 3 => 0..2000u64];
    (after, state(), answers, unasked, line, what).prop_map(
        |(after, state, answers, unasked, line, what)| {
            let (obeyed, low, keep, asks, port) = line;
            Step {
                after,
                state,
                answers,
                unasked,
                asks,
                keep,
                obeyed,
                low,
                port,
                what,
            }
        },
    )
}

/// Whether the printer is on USB, and what happens to it.
fn steps() -> impl Strategy<Value = (bool, Vec<Step>)> {
    (any::<bool>(), vec(step(), 1..12)).prop_map(|(usb, steps)| {
        let only_its_own = |step: Step| match usb {
            true => Step {
                obeyed: false,
                ..step
            },
            false => Step {
                port: PortStatus::None,
                ..step
            },
        };
        (usb, steps.into_iter().map(only_its_own).collect())
    })
}

struct Seen {
    /// Milliseconds; only a wait for an answer and the time between two steps take any.
    now: u64,
    /// What the printer sent or will have sent, by when it is there.
    coming: Vec<(u64, u8)>,
    step: Step,
    /// How many questions were asked in this step.
    questions: usize,
    /// The jobs of this step.
    got: Vec<Vec<u8>>,
    /// A job has not left the port.
    printing: bool,
    broken: Vec<&'static str>,
}

impl Seen {
    /// Question `n`, from 1.
    fn asked(&mut self, n: usize) {
        if self.printing {
            self.broken.push("asked in the middle of a job");
        }
        self.questions += 1;
        let answer = self.step.state.answers()[n - 1];
        let comes = match self.step.answers {
            Answers::After(ms) => Some((self.now + ms, answer)),
            Answers::Stops(after) => (self.questions <= after).then_some((self.now, answer)),
            Answers::Nonsense(byte) => Some((self.now, byte)),
        };
        self.coming.extend(comes);
        self.coming.sort_by_key(|(at, _)| *at);
    }
}

#[derive(Clone)]
struct Printer(Arc<Mutex<Seen>>);

impl Printer {
    fn with<T>(&self, f: impl FnOnce(&mut Seen) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }
}

impl SerialSystem for Printer {
    fn open(
        &self,
        _port: &str,
        _settings: &SerialSettings,
        _exclusive: bool,
    ) -> Result<Box<dyn SerialPort>, SerialError> {
        Ok(Box::new(self.clone()))
    }

    fn list(&self) -> Result<Vec<SerialPortInfo>, String> {
        Ok(Vec::new())
    }
}

/// The same printer as the only one on USB.
impl UsbSystem for Printer {
    fn list(&self) -> Result<Vec<UsbDevice>, String> {
        Ok(vec![UsbDevice {
            vendor_id: 0x04B8,
            product_id: 0x0202,
            serial: None,
            port_path: Some("1-1".into()),
            id: None,
            path: Some("lp0".into()),
        }])
    }

    fn open(&self, _path: &str) -> Result<Box<dyn SerialPort>, SerialError> {
        Ok(Box::new(self.clone()))
    }
}

impl SerialPort for Printer {
    fn write(&mut self, bytes: &[u8], _deadline: Instant) -> Result<(), SerialError> {
        self.with(|s| match *bytes {
            [0x10, 0x04, n @ 1..=4] => s.asked(usize::from(n)),
            _ => {
                s.printing = true;
                s.got.push(bytes.to_vec());
            }
        });
        Ok(())
    }

    fn drain(&mut self, _deadline: Instant) -> Result<(), SerialError> {
        self.with(|s| s.printing = false);
        Ok(())
    }

    fn lines(&self) -> Result<Lines, SerialError> {
        Ok(self.with(|s| Lines {
            cts: Some(!s.step.low),
            dsr: Some(true),
        }))
    }

    fn forget_input(&mut self) -> Result<(), SerialError> {
        self.with(|s| s.coming.retain(|(at, _)| *at > s.now));
        Ok(())
    }

    fn port_status(&self) -> Result<Option<u8>, SerialError> {
        let wrong = self.with(|s| s.step.by_port());
        Ok(wrong.map(|wrong| {
            let wrong = |word| wrong.contains(&word);
            let bit = |on: bool, bit: u8| if on { bit } else { 0 };
            bit(wrong("paper_out"), 0x20)
                | bit(!wrong("offline"), 0x10)
                | bit(!wrong("error"), 0x08)
        }))
    }

    fn read(&mut self, _deadline: Instant) -> Result<Option<u8>, SerialError> {
        Ok(self.with(|s| {
            let until = s.now + ANSWER.as_millis() as u64;
            match s.coming.first().copied() {
                Some((at, byte)) if at <= until => {
                    s.coming.remove(0);
                    s.now = s.now.max(at);
                    Some(byte)
                }
                _ => {
                    s.now = until;
                    None
                }
            }
        }))
    }
}

/// What the cases must have had.
#[derive(Default)]
struct Met {
    ready: u32,
    not_ready: u32,
    not_known: u32,
    by_port: u32,
    not_sent: u32,
    sent_at_last: u32,
}

/// Whether `status` is true of the printer in this step. `surely`: every answer comes in time, and
/// none to an earlier question is on its way.
fn is_true(step: &Step, status: &Value, surely: bool) -> Verdict {
    let reasons: Vec<&str> = status["reasons"]
        .as_array()
        .map(|all| all.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let (ready, source) = (word(status, "ready"), word(status, "source"));
    let faults = step.state.faults();
    let by_port = step.by_port();
    let right = if step.obeyed && step.low {
        (ready, source) == ("no", "port_signal") && reasons == ["offline"]
    } else if !step.asks {
        let said = match by_port.as_deref() {
            None => ("unknown", "none"),
            Some([]) => ("yes", "usb_port_status"),
            Some(_) => ("no", "usb_port_status"),
        };
        (ready, source) == said && reasons == by_port.unwrap_or_default()
    } else if let (false, "usb_port_status", Some(mut wrong)) = (surely, source, by_port.clone()) {
        // The printer itself did not answer.
        let known = !wrong.is_empty();
        wrong.push("no_answer");
        known && ready == "no" && reasons == wrong
    } else {
        let said: Vec<&str> = reasons.iter().copied().filter(|r| *r != "no_answer").collect();
        let whole = said.len() == reasons.len();
        let low = said.contains(&"paper_low");
        let true_faults = |r: &&str| faults.contains(r) || (*r == "paper_low" && step.state.paper_low);
        // A printer that was late with an answer, and now gives three of four: the late one is taken
        // for the fourth, which alone says that the paper is near its end. Four came, nobody can
        // tell.
        let missed = !surely && step.answers == Answers::Stops(3) && !low;
        let known = match ready {
            "yes" => whole && faults.is_empty() && (low == step.state.paper_low || missed),
            "no" => said.iter().any(|r| faults.contains(r)) && said.iter().all(true_faults),
            "unknown" => {
                !surely && reasons == ["no_answer"] && by_port.unwrap_or_default().is_empty()
            }
            _ => false,
        };
        // Nothing is left out when every answer came.
        let all = faults.len() + usize::from(step.state.paper_low);
        known && source == "printer_answer" && (!surely || (whole && said.len() == all))
    };
    ok(right, || format!("not true: {status}"))
}

async fn on_a_printer(usb: bool, steps: &[Step], met: &mut Met) -> Verdict {
    let printer = Printer(Arc::new(Mutex::new(Seen {
        now: 0,
        coming: Vec::new(),
        step: steps[0].clone(),
        questions: 0,
        got: Vec::new(),
        printing: false,
        broken: Vec::new(),
    })));
    let settings = Settings {
        write_timeout: Duration::from_secs(20),
        max_wait: Duration::from_secs(600),
        idle_printer: Duration::from_secs(86_400),
        ..Settings::default()
    };
    let systems = Systems {
        platform: Platform::Windows,
        spooler: None,
        drawer: None,
        serial: Some(Arc::new(printer.clone())),
        usb: Some(Arc::new(printer.clone())),
        devices: Arc::new(device_of),
    };
    let reg = Registry::start_on(&settings, systems);
    let app = api::router(reg.clone());
    // The last job, and whether it is on paper.
    let mut last = (0, false);
    for (n, step) in steps.iter().enumerate() {
        let here = |e: String| format!("step {n}: {e}");
        let late = printer.with(|s| {
            s.now += step.after;
            let now = s.now;
            s.coming.splice(0..0, step.unasked.iter().map(|b| (now, *b)));
            s.coming.sort_by_key(|(at, _)| *at);
            (s.step, s.questions) = (step.clone(), 0);
            s.got.clear();
            s.coming.iter().any(|(at, _)| *at > now)
        });
        let in_time = matches!(step.answers, Answers::After(ms) if ms < 500);
        let surely = in_time && !late;
        let on = On {
            app: &app,
            usb,
            printer: &printer,
            step,
            surely,
        };
        let done = match step.what {
            What::Look => on.look(met).await,
            What::Job { checked, again } => on.job(checked, again, &mut last, met).await,
        };
        done.map_err(here)?;
        let broken = printer.with(|s| s.broken.join("; "));
        ok(broken.is_empty(), || here(broken))?;
    }
    reg.begin_stop();
    reg.join_workers().await;
    Ok(())
}

/// One step on the service.
struct On<'a> {
    app: &'a Router,
    usb: bool,
    printer: &'a Printer,
    step: &'a Step,
    /// See [`is_true`].
    surely: bool,
}

impl On<'_> {
    /// The printer as a request describes it.
    fn described(&self, checked: bool) -> Value {
        let mut profile = json!({"base": "80mm"});
        if self.step.asks {
            profile["status"] = json!("dle_eot");
        }
        if checked {
            profile["check_before_print"] = json!(true);
        }
        let flow = if self.step.obeyed { "rts_cts" } else { "none" };
        let hold = if self.step.keep {
            "keep_open"
        } else {
            "per_job"
        };
        let connection = if self.usb {
            json!({"kind": "usb", "vendor_id": 0x04B8, "product_id": 0x0202, "hold": hold})
        } else {
            json!({"kind": "serial", "port": "COM3", "baud": 9600, "flow": flow, "hold": hold})
        };
        json!({"profile": profile, "connection": connection})
    }

    async fn look(&self, met: &mut Met) -> Verdict {
        let step = self.step;
        let body =
            json!({"schema_version": 2, "wait_ms": 20_000, "printer": self.described(false)});
        let (code, answer) = post_json(self.app, "/v2/look", &body).await;
        ok(code == 200, || format!("{code}: {answer}"))?;
        is_true(step, &answer["status"], self.surely)?;
        let ready = word(&answer["status"], "ready");
        met.ready += u32::from(ready == "yes");
        met.not_known += u32::from(ready == "unknown" && step.asks);
        let source = word(&answer["status"], "source");
        met.not_ready += u32::from(ready == "no" && source == "printer_answer");
        met.by_port += u32::from(ready == "no" && source == "usb_port_status");
        let state = if ready == "no" { "not_ready" } else { "ready" };
        ok(word(&answer, "state") == state, || answer.to_string())?;
        let got = self.printer.with(|s| s.got.len());
        ok(got == 0, || "a look printed".into())
    }

    /// `last`: the last job, and whether it is on paper.
    async fn job(
        &self,
        checked: bool,
        again: bool,
        last: &mut (usize, bool),
        met: &mut Met,
    ) -> Verdict {
        let step = self.step;
        let again = again && last.0 > 0;
        if !again {
            *last = (last.0 + 1, false);
        }
        let text = format!("#{};", last.0);
        let body = json!({"schema_version": 2, "mode": "wait", "job_id": text,
            "printer": self.described(checked), "items": [{"kind": "text", "text": text}]});
        let (code, answer) = post_json(self.app, "/v2/print", &body).await;
        let outcome = word(&answer, "outcome");
        let (got, questions) = self.printer.with(|s| (s.got.clone(), s.questions));
        let wrong = |why: &str| format!("{why}: {code} {answer}, {} jobs got", got.len());
        ok(answer["job_id_reused"].is_null(), || wrong("another job"))?;
        ok((answer["duplicate"] == true) == last.1, || {
            wrong("on paper before, or not")
        })?;
        ok(checked || questions == 0, || {
            wrong("asked, and nobody wanted that")
        })?;
        if last.1 {
            ok(outcome == "printed" && got.is_empty(), || {
                wrong("printed again")
            })
        } else if outcome == "not_ready" {
            met.not_sent += 1;
            ok(got.is_empty(), || wrong("sent to a printer not ready"))?;
            let status = &answer["status"];
            let told = checked && code == 503 && word(status, "ready") == "no";
            ok(told && answer["reason_code"].is_null(), || {
                wrong("told otherwise")
            })?;
            is_true(step, status, self.surely)
        } else {
            ok(outcome == "printed" && code == 200, || wrong("not printed"))?;
            let low = step.obeyed && step.low;
            let by_port = step.by_port().is_some_and(|wrong| !wrong.is_empty());
            let answered = step.asks && self.surely && !step.state.faults().is_empty();
            let known = low || by_port || answered;
            ok(!(checked && known), || wrong("known not to be ready"))?;
            let has_it = |job: &Vec<u8>| job.windows(text.len()).any(|w| w == text.as_bytes());
            ok(got.len() == 1 && got.iter().all(has_it), || {
                wrong("not on paper")
            })?;
            met.sent_at_last += u32::from(again);
            last.1 = true;
            Ok(())
        }
    }
}

#[test]
fn what_is_said_of_a_printer_was_so_when_it_was_asked() {
    let tallies = [
        Tally::of("a look says that the printer is ready"),
        Tally::of("a look says that it is not, by its answers"),
        Tally::of("a look says that it is not known"),
        Tally::of("a look says that it is not, by a USB printer's port status"),
        Tally::of("a job is not sent to a printer that is not ready"),
        Tally::of("and is printed when it is asked for again"),
    ];
    check(seeds!("status"), steps(), |(usb, steps)| {
        let mut met = Met::default();
        virtually(on_a_printer(*usb, steps, &mut met))?;
        let Met {
            ready,
            not_ready,
            not_known,
            by_port,
            not_sent,
            sent_at_last,
        } = met;
        let times = [ready, not_ready, not_known, by_port, not_sent, sent_at_last];
        for (tally, n) in tallies.iter().zip(times) {
            tally.add(n);
        }
        Ok(())
    });
    for tally in tallies {
        tally.once_in(16);
    }
}
