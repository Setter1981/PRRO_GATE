//! Lane S: what is said of a printer. A printer on a serial port or on USB has paper or has not, and
//! answers `DLE EOT` in time, late, with nonsense or not at all; a USB printer's port status is true,
//! says that all is well whatever is the matter, or cannot be had. A look, and a job that is sent only
//! to a printer that is ready, say what was so when it was asked — or that it is not known, when any
//! answer did not come in time.
//!
//! An answer that comes later than one second after its question may be taken for a later question's.
//! What is said then is not looked at, and nothing else is let pass: neither a step before it nor one
//! after it.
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

use crate::common::{check_kinds, ok, post_json, seeds, virtually, word, Tally, Verdict};

/// An answer that comes later than so many milliseconds after its question may be taken for a later
/// question's.
const BOUND: u64 = 1000;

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
        let all = [
            (paper_out, "paper_out"),
            (offline, "offline"),
            (error, "error"),
        ];
        let wrong = all.into_iter().filter(|(on, _)| *on).map(|(_, word)| word);
        match self.port {
            PortStatus::None => None,
            PortStatus::Fine => Some(Vec::new()),
            PortStatus::True => Some(wrong.collect()),
        }
    }

    /// Whether every answer comes in time.
    fn is_in_time(&self) -> bool {
        matches!(self.answers, Answers::After(ms) if ms < 500)
    }

    /// A look that asks, at a printer that says nothing by its port or its line.
    fn look(after: u64, state: State, ms: u64, keep: bool) -> Step {
        Step {
            after,
            state,
            answers: Answers::After(ms),
            unasked: Vec::new(),
            asks: true,
            keep,
            obeyed: false,
            low: false,
            port: PortStatus::None,
            what: What::Look,
        }
    }
}

fn state_of(on: [bool; 6]) -> State {
    State {
        offline: on[0],
        cover: on[1],
        paper_out: on[2],
        error: on[3],
        cutter: on[4],
        paper_low: on[5],
    }
}

/// A printer that is well, but for its paper that may be near the end.
fn well() -> impl Strategy<Value = State> {
    any::<bool>().prop_map(|low| state_of([false, false, false, false, false, low]))
}

/// One that has this fault, and maybe others.
fn faulty(fault: usize) -> impl Strategy<Value = State> {
    any::<[bool; 6]>().prop_map(move |mut on| {
        on[fault] = true;
        state_of(on)
    })
}

fn state() -> impl Strategy<Value = State> {
    prop_oneof![2 => well(), 3 => any::<[bool; 6]>().prop_map(state_of)]
}

/// Milliseconds, often by the same clock: then a late answer and a right one come together.
fn ms(from: u64, to: u64) -> impl Strategy<Value = u64> {
    prop_oneof![from..=to, (from / 50..=to / 50).prop_map(|n| n * 50)]
}

fn step() -> impl Strategy<Value = Step> {
    let answers = prop_oneof![
        3 => ms(0, 450).prop_map(Answers::After),
        2 => ms(550, BOUND).prop_map(Answers::After),
        1 => ms(BOUND + 50, 2600).prop_map(Answers::After),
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
    let after = prop_oneof![2 => Just(0), 3 => ms(0, 2000)];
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
type Case = (bool, Vec<Step>);

/// These steps, and then others.
fn begun(
    usb: impl Strategy<Value = bool> + 'static,
    with: impl Strategy<Value = Vec<Step>> + 'static,
) -> BoxedStrategy<Case> {
    let case = (usb, with, vec(step(), 1..12)).prop_map(|(usb, with, then)| {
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
        let steps = with.into_iter().chain(then);
        (usb, steps.map(only_its_own).collect())
    });
    case.boxed()
}

/// The kinds of cases. All but the first begin with what is not to be left to chance.
fn kinds() -> [BoxedStrategy<Case>; 5] {
    let soon = || ms(0, 400);
    let in_time = || ms(100, 450);
    // The first answer of a printer that was offline comes within the bound, after the next look has
    // begun or before. That look, at a printer that is well now, says so; and the one after it that it
    // is not.
    let near = (faulty(0), ms(550, BOUND), soon(), well(), in_time());
    let near = (near, 0..5usize, any::<bool>()).prop_flat_map(|(first, fault, keep)| {
        let (offline, late, after, well, answers) = first;
        faulty(fault).prop_map(move |bad| {
            vec![
                Step::look(0, offline, late, keep),
                Step::look(after, well, answers, keep),
                Step::look(0, bad, answers, keep),
            ]
        })
    });
    // It comes beyond the bound, when the next look has just asked and not heard yet.
    let far = (
        faulty(0),
        soon(),
        well(),
        in_time(),
        1..=100u64,
        any::<bool>(),
    );
    let far = far.prop_map(|(offline, after, well, answers, later, keep)| {
        let late = BOUND + after + later;
        vec![
            Step::look(0, offline, late, keep),
            Step::look(after, well, answers, keep),
        ]
    });
    // Its port status says what is wrong with a printer that nobody asks.
    let by_port = select(&[0, 2, 3][..])
        .prop_flat_map(faulty)
        .prop_map(|bad| {
            vec![Step {
                asks: false,
                port: PortStatus::True,
                ..Step::look(0, bad, 0, true)
            }]
        });
    // A job is not sent, and is asked for again when the printer is well.
    let job = (0..5usize).prop_flat_map(faulty);
    let job = (job, well(), in_time()).prop_map(|(bad, well, answers)| {
        let job = |state, again| Step {
            what: What::Job {
                checked: true,
                again,
            },
            ..Step::look(0, state, answers, true)
        };
        vec![job(bad, false), job(well, true)]
    });
    [
        begun(any::<bool>(), Just(Vec::new())),
        begun(any::<bool>(), near),
        begun(any::<bool>(), far),
        begun(Just(true), by_port),
        begun(any::<bool>(), job),
    ]
}

/// A byte the printer sent or will have sent.
#[derive(Debug, Clone, Copy)]
struct Coming {
    at: u64,
    byte: u8,
    /// Which question it answers, of all; 0: none.
    to: usize,
    /// It comes too late, or it has no place any more: one that came too late was taken for it.
    stray: bool,
}

struct Seen {
    /// Milliseconds; only a wait for an answer and the time between two steps take any.
    now: u64,
    /// By when it is there.
    coming: Vec<Coming>,
    step: Step,
    /// How many questions were asked in this step, and in all.
    questions: usize,
    all_questions: usize,
    /// An answer is waited for.
    waited_for: bool,
    /// One was taken for an answer in this step that had no place there ([`Coming::stray`]).
    mistaken: bool,
    /// How many answers came late, but within the bound, and were thrown away.
    near: u32,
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
        self.all_questions += 1;
        self.waited_for = true;
        let answer = self.step.state.answers()[n - 1];
        let comes = match self.step.answers {
            Answers::After(ms) => Some((ms, answer)),
            Answers::Stops(after) => (self.questions <= after).then_some((0, answer)),
            Answers::Nonsense(byte) => Some((0, byte)),
        };
        self.coming.extend(comes.map(|(ms, byte)| Coming {
            at: self.now + ms,
            byte,
            to: self.all_questions,
            stray: ms > BOUND,
        }));
        self.coming.sort_by_key(|c| c.at);
    }

    /// The service has read `c`.
    fn read(&mut self, c: Coming) {
        if !std::mem::take(&mut self.waited_for) {
            self.threw_away(c);
        } else if c.stray {
            self.mistaken = true;
            let its = self.coming.iter_mut().find(|c| c.to == self.all_questions);
            its.into_iter().for_each(|c| c.stray = true);
        }
    }

    fn threw_away(&mut self, c: Coming) {
        self.near += u32::from(c.to > 0 && !c.stray);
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
        self.with(|s| {
            let there = s.coming.partition_point(|c| c.at <= s.now);
            let there: Vec<Coming> = s.coming.drain(..there).collect();
            there.into_iter().for_each(|c| s.threw_away(c));
        });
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
                Some(c) if c.at <= until => {
                    s.coming.remove(0);
                    s.now = s.now.max(c.at);
                    s.read(c);
                    Some(c.byte)
                }
                _ => {
                    (s.now, s.waited_for) = (until, false);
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
    near: u32,
    far: u32,
}

/// Whether `status` is the truth about the printer in this step: all of it when every answer comes in
/// time, and nothing by its answers when one does not.
fn is_true(step: &Step, status: &Value) -> Verdict {
    let mut reasons: Vec<&str> = status["reasons"]
        .as_array()
        .map(|all| all.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut faults = step.state.faults();
    let by_port = step.by_port();
    let (ready, mut want, source) = if step.obeyed && step.low {
        ("no", vec!["offline"], "port_signal")
    } else if step.asks && step.is_in_time() {
        let ready = if faults.is_empty() { "yes" } else { "no" };
        faults.extend(step.state.paper_low.then_some("paper_low"));
        (ready, faults, "printer_answer")
    } else {
        // The port status is no answer of the printer's, and stands without one.
        let silent = step.asks.then_some("no_answer");
        match by_port {
            Some(mut wrong) if !wrong.is_empty() => {
                wrong.extend(silent);
                ("no", wrong, "usb_port_status")
            }
            _ if step.asks => ("unknown", vec!["no_answer"], "printer_answer"),
            Some(_) => ("yes", Vec::new(), "usb_port_status"),
            None => ("unknown", Vec::new(), "none"),
        }
    };
    reasons.sort_unstable();
    want.sort_unstable();
    let said = (word(status, "ready"), reasons, word(status, "source"));
    let want = (ready, want, source);
    ok(said == want, || format!("not {want:?}: {status}"))
}

async fn on_a_printer(usb: bool, steps: &[Step], met: &mut Met) -> Verdict {
    let printer = Printer(Arc::new(Mutex::new(Seen {
        now: 0,
        coming: Vec::new(),
        step: steps[0].clone(),
        questions: 0,
        all_questions: 0,
        waited_for: false,
        mistaken: false,
        near: 0,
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
        printer.with(|s| {
            s.now += step.after;
            let unasked = |byte: &u8| Coming {
                at: s.now,
                byte: *byte,
                to: 0,
                stray: false,
            };
            let unasked: Vec<Coming> = step.unasked.iter().map(unasked).collect();
            s.coming.splice(0..0, unasked);
            s.coming.sort_by_key(|c| c.at);
            (s.step, s.questions, s.mistaken) = (step.clone(), 0, false);
            s.got.clear();
        });
        let on = On {
            app: &app,
            usb,
            printer: &printer,
            step,
        };
        let done = match step.what {
            What::Look => on.look(met).await,
            What::Job { checked, again } => on.job(checked, again, &mut last, met).await,
        };
        done.map_err(here)?;
        let broken = printer.with(|s| s.broken.join("; "));
        ok(broken.is_empty(), || here(broken))?;
        met.far += u32::from(on.is_mistaken());
    }
    met.near = printer.with(|s| s.near);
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
}

impl On<'_> {
    /// An answer that came beyond the bound was taken for another in this step, or one whose place such
    /// a one had taken. This alone lets a status be untrue.
    fn is_mistaken(&self) -> bool {
        self.printer.with(|s| s.mistaken)
    }

    fn is_true(&self, status: &Value) -> Verdict {
        if self.is_mistaken() {
            Ok(())
        } else {
            is_true(self.step, status)
        }
    }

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
        self.is_true(&answer["status"])?;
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
            self.is_true(status)
        } else {
            ok(outcome == "printed" && code == 200, || wrong("not printed"))?;
            let low = step.obeyed && step.low;
            let by_port = step.by_port().is_some_and(|wrong| !wrong.is_empty());
            let by_port = by_port && !(step.asks && step.is_in_time());
            let answered = step.asks && step.is_in_time() && !step.state.faults().is_empty();
            let known = low || ((by_port || answered) && !self.is_mistaken());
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

/// The first answer of a printer that was offline comes after it was given up; the printer is well when
/// it is asked again. On both sides of the bound, by one millisecond.
#[test]
fn an_answer_within_the_bound_is_not_taken_for_a_later_ones() {
    let offline = State {
        offline: true,
        ..State::default()
    };
    for (usb, keep) in [(false, false), (false, true), (true, true)] {
        for late in [501, 700, BOUND, BOUND + 1] {
            let look = |state, ms| Step::look(0, state, ms, keep);
            let steps = [look(offline, late), look(State::default(), 200)];
            let mut met = Met::default();
            virtually(on_a_printer(usb, &steps, &mut met)).unwrap();
            let far = u32::from(late > BOUND);
            assert_eq!((met.near, met.far), (1 - far, far), "{late}");
            assert_eq!(met.not_known, 1, "{late}");
            assert_eq!((met.ready, met.not_ready), (1 - far, far), "{late}");
        }
    }
}

#[test]
fn what_is_said_of_a_printer_was_so_when_it_was_asked() {
    let tallies = [
        "a look says that the printer is ready",
        "a look says that it is not, by its answers",
        "a look says that it is not known",
        "a look says that it is not, by a USB printer's port status",
        "a job is not sent to a printer that is not ready",
        "and is printed when it is asked for again",
        "an answer that comes late, but within the bound, is thrown away",
        "an answer that comes beyond the bound is taken for another",
    ];
    let kinds = kinds();
    let tallies = tallies.map(|what| Tally::of(what, kinds.len() as u32));
    check_kinds(seeds!("status"), &kinds, &tallies.each_ref(), |case| {
        let (usb, steps) = case;
        let mut met = Met::default();
        virtually(on_a_printer(*usb, steps, &mut met))?;
        let Met {
            ready,
            not_ready,
            not_known,
            by_port,
            not_sent,
            sent_at_last,
            near,
            far,
        } = met;
        let job = [not_sent, sent_at_last];
        let times = [[ready, not_ready], [not_known, by_port], job, [near, far]];
        for (tally, n) in tallies.iter().zip(times.concat()) {
            tally.when(n > 0);
        }
        Ok(())
    });
}
