//! Lane Q: who prints when. Requests of both versions to several printers at once, printers that
//! fail and hang, waits, displacement, a stop — and after it all, what the devices saw against what
//! the callers were told.
//!
//! Known and allowed, so not generated: a version 1 request that describes the address of a printer
//! the settings name, or one address in two spellings, makes a queue of its own (version 1 as it
//! always was). A look goes to the device past its queue, so a look and a job may be on one device
//! at once.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::Cut;
use print_service::printers::Registry;
use print_service::render::esc;
use print_service::{api, Settings};
use proptest::prelude::*;
use serde_json::{json, Value};

use crate::common::{check_met, get, ok, post_json, seeds, virtually, word, Tally, Verdict};
use crate::fake::{Attempt, Fault, Moment, World, NOT_READY};

const QUEUE_LEN: usize = 3;
const MAX_WAIT: u64 = 3000;
const WRITE_TIMEOUT: u64 = 2000;
/// Longer than any [`Fault::Works`].
const STOP_GRACE: u64 = 1000;
/// Virtual milliseconds an answer may take over its own wait.
const MARGIN: u64 = 5;

/// The printers of a case: what their keys must be, and the addresses requests call them by.
struct Site {
    key: &'static str,
    /// The address of a version 1 request that describes it.
    inline: Option<&'static str>,
    /// The connections of version 2 requests, each another spelling of the same printer.
    spellings: &'static [&'static str],
}

/// The first is `front` of the settings; the last four are there to take places.
const SITES: [Site; 8] = [
    Site {
        key: "tcp:front.shop:9100",
        inline: None,
        spellings: &["front.shop:9100", "Front.Shop.:9100"],
    },
    Site {
        key: "tcp:kitchen.shop:9100",
        inline: Some("kitchen.shop:9100"),
        spellings: &["kitchen.shop:9100", "KITCHEN.shop.:09100"],
    },
    Site {
        key: "tcp:[2001:db8::1]:9100",
        inline: None,
        spellings: &["[2001:db8::1]:9100", "[2001:0DB8:0:0::0001]:9100"],
    },
    Site {
        key: "serial:COM3",
        inline: None,
        spellings: &["COM3", "com3"],
    },
    other("tcp:192.0.2.21:9100", &["192.0.2.21:9100"]),
    other("tcp:192.0.2.22:9100", &["192.0.2.22:9100"]),
    other("tcp:192.0.2.23:9100", &["192.0.2.23:9100"]),
    other("tcp:192.0.2.24:9100", &["192.0.2.24:9100"]),
];

const fn other(key: &'static str, spellings: &'static [&'static str]) -> Site {
    Site {
        key,
        inline: None,
        spellings,
    }
}

const FRONT: usize = 0;
const KITCHEN: usize = 1;

#[derive(Debug, Clone)]
struct Case {
    max_described: usize,
    idle_ms: u64,
    steps: Vec<Step>,
    /// Whether everything is let to finish before the stop.
    settled: bool,
    /// Requests that come while the service stops.
    late: Vec<Ask>,
}

#[derive(Debug, Clone)]
enum Step {
    Together(Vec<Ask>),
    Wait(u64),
    Script(usize, Fault),
}

#[derive(Debug, Clone)]
struct Ask {
    /// Milliseconds after its group.
    after: u64,
    site: usize,
    /// By which version, name, spelling and profile.
    way: usize,
    what: What,
}

impl Ask {
    /// A job in version 1's words, for a printer it has a name or an address for.
    fn by_version_1(&self) -> bool {
        let known = self.site == FRONT || SITES[self.site].inline.is_some();
        known && self.way.is_multiple_of(3) && matches!(self.what, What::Print { .. })
    }

    /// A job in the printer's own bytes, which version 1 has not.
    fn is_raw(&self) -> bool {
        matches!(self.what, What::Print { raw: true, .. }) && !self.by_version_1()
    }
}

#[derive(Debug, Clone)]
enum What {
    Print {
        /// `None`: queue mode.
        wait: Option<u64>,
        id: Option<u8>,
        /// The body every request with this id has, or one of its own.
        same: bool,
        /// See [`Ask::is_raw`].
        raw: bool,
    },
    Look(u64),
    Sheet(u64),
}

fn wait() -> impl Strategy<Value = u64> {
    prop_oneof![Just(0), 1..60u64, 300..1500u64, Just(5000)]
}

fn ask(sites: impl Strategy<Value = usize>) -> impl Strategy<Value = Ask> {
    // Few ids, so that one is given again on the same printer often enough.
    let id = prop_oneof![2 => Just(None), 5 => (0..2u8).prop_map(Some)];
    let raw = proptest::bool::weighted(0.4);
    let what = prop_oneof![
        6 => (proptest::option::of(wait()), id, any::<bool>(), raw)
            .prop_map(|(wait, id, same, raw)| What::Print { wait, id, same, raw }),
        2 => wait().prop_map(What::Look),
        1 => wait().prop_map(What::Sheet),
    ];
    let after = prop_oneof![4 => Just(0), 2 => 1..10u64, 1 => 100..900u64];
    // Every third way is version 1's; so it comes in two of nine more.
    let way = prop_oneof![2 => 0..12usize, 1 => (0..4usize).prop_map(|n| 3 * n)];
    (after, sites, way, what).prop_map(|(after, site, way, what)| Ask {
        after,
        site,
        way,
        what,
    })
}

fn fault() -> impl Strategy<Value = Fault> {
    prop_oneof![
        3 => (0..40u64).prop_map(Fault::Works),
        2 => (100..900u64).prop_map(Fault::Works),
        1 => Just(Fault::Refuses),
        3 => Just(Fault::NotReady),
        1 => (0..1000usize).prop_map(Fault::Breaks),
        3 => (0..1000usize).prop_map(Fault::Hangs),
    ]
}

/// A job for a printer that is ready, while it is not; and the same again, when it may be.
fn turned_away() -> impl Strategy<Value = Vec<Step>> {
    // The two ways with the profile [`CHECKING`] that are not version 1's.
    let way = prop_oneof![Just(CHECKING), Just(CHECKING + 8)];
    (0..4usize, 0..2u8, way, any::<bool>()).prop_map(|(site, id, way, mended)| {
        let asked = Step::Together(vec![Ask {
            after: 0,
            site,
            way,
            what: What::Print {
                wait: Some(1000),
                id: Some(id),
                same: true,
                raw: false,
            },
        }]);
        let then = if mended {
            Fault::Works(3)
        } else {
            Fault::NotReady
        };
        vec![
            Step::Script(site, Fault::NotReady),
            asked.clone(),
            Step::Wait(100),
            Step::Script(site, then),
            asked,
        ]
    })
}

fn case() -> impl Strategy<Value = Case> {
    // Mostly the two that both versions print to, so that their ids meet.
    let near = || ask(prop_oneof![3 => 0..2usize, 2 => 2..4usize, 1 => 4..8usize]);
    let step = prop_oneof![
        5 => proptest::collection::vec(near(), 1..=3).prop_map(Step::Together),
        2 => prop_oneof![1..50u64, 100..1200u64, Just(4000)].prop_map(Step::Wait),
        2 => (0..4usize, fault()).prop_map(|(p, f)| Step::Script(p, f)),
        // Other printers take the places.
        1 => proptest::collection::vec(ask(4..8usize), 2..=4).prop_map(Step::Together),
    ];
    let steps = prop_oneof![9 => step.prop_map(|s| vec![s]), 1 => turned_away()];
    (
        1..=4usize,
        prop_oneof![Just(0), 20..60u64, Just(400), Just(600_000)],
        proptest::collection::vec(steps, 1..16),
        any::<bool>(),
        proptest::collection::vec(near(), 0..4),
    )
        .prop_map(|(max_described, idle_ms, steps, settled, late)| Case {
            max_described,
            idle_ms,
            steps: steps.concat(),
            settled,
            late,
        })
}

/// A request that was answered.
#[derive(Debug)]
struct Told {
    n: usize,
    ask: Ask,
    sent: Moment,
    answered: Moment,
    code: u16,
    answer: Value,
}

impl Told {
    fn key(&self) -> &'static str {
        SITES[self.ask.site].key
    }

    fn reason(&self) -> &str {
        word(&self.answer, "reason_code")
    }

    fn outcome(&self) -> &str {
        word(&self.answer, "outcome")
    }

    fn job_id(&self) -> &str {
        word(&self.answer, "job_id")
    }

    fn is_look(&self) -> bool {
        matches!(self.ask.what, What::Look(_))
    }

    fn refused(&self) -> bool {
        self.outcome() == "refused" || (self.is_look() && self.code != 200)
    }

    /// A job of its own was accepted.
    fn accepted(&self) -> bool {
        !self.is_look() && !self.refused() && self.answer["duplicate"] != true
    }

    /// The wait it asked for; `None`: queue mode.
    fn wait(&self) -> Option<u64> {
        let asked = match self.ask.what {
            What::Print { wait, .. } => wait,
            What::Look(wait) | What::Sheet(wait) => Some(wait),
        };
        asked.map(|w| w.min(MAX_WAIT))
    }

    fn mark(&self) -> Option<String> {
        mark(self.n, &self.ask)
    }

    /// Whether its job ends in the cut of its own profile: the one thing of the profiles that is on
    /// paper with a text this short. (A raw job has no profile.)
    fn cut(&self) -> bool {
        let of_items = self.mark().is_some() && !self.ask.is_raw();
        of_items && self.answer["schema_version"] == 2 && self.ask.way % 4 == CUTTING
    }

    /// Both ask for the same job: one id, one printer, the same on paper. A sheet's id is its own.
    fn asks_the_same(&self, o: &Told) -> bool {
        self.named_alike(o) && self.mark() == o.mark() && self.cut() == o.cut()
    }

    fn named_alike(&self, o: &Told) -> bool {
        self.key() == o.key() && self.job_id() == o.job_id()
    }

    fn of_version_1(&self) -> bool {
        self.answer["schema_version"] == 1
    }

    /// It is a repeat when `o` has its id: by the rule of its own version, whatever `o` came
    /// through. To version 1 the id is enough.
    fn repeats(&self, o: &Told) -> bool {
        self.named_alike(o) && (self.of_version_1() || self.asks_the_same(o))
    }

    /// Called a repeat by version 1, so of any job with its id.
    fn repeated_by_id(&self) -> bool {
        self.of_version_1() && self.answer["duplicate"] == true
    }

    /// The job on the device is what it asked for.
    fn is_of(&self, a: &Attempt) -> bool {
        // The test sheet begins with PRINT TEST.
        let text = self.mark().unwrap_or("PRINT".into());
        let cut = esc::cut(Cut::Partial).unwrap();
        let whole = if self.ask.is_raw() {
            a.bytes == text.as_bytes()
        } else {
            a.has(&text) && (self.mark().is_none() || a.bytes.ends_with(&cut) == self.cut())
        };
        a.key == self.key() && a.job_id == self.job_id() && whole
    }
}

/// The profile (of [`send`]) with a cut after the job.
const CUTTING: usize = 1;

/// The profile whose jobs are for a printer that is ready.
const CHECKING: usize = 2;

/// The text of a print job, whole on a line of any printer; of a raw one, all of it.
fn mark(n: usize, ask: &Ask) -> Option<String> {
    match &ask.what {
        What::Print {
            id: Some(id),
            same: true,
            ..
        } if ask.is_raw() => Some(format!("@{id}raw;")),
        What::Print {
            id: Some(id),
            same: true,
            ..
        } => Some(format!("@{id};")),
        What::Print { .. } => Some(format!("#{n};")),
        What::Look(_) | What::Sheet(_) => None,
    }
}

/// Send request `n` the way `ask` says.
async fn send(app: &Router, n: usize, ask: &Ask) -> (u16, Value) {
    let site = &SITES[ask.site];
    let version_1 = ask.way.is_multiple_of(3);
    let spelling = site.spellings[ask.way % site.spellings.len()];
    let connection = if site.key.starts_with("serial") {
        json!({"kind": "serial", "port": spelling, "baud": 9600})
    } else {
        json!({"kind": "tcp", "address": spelling})
    };
    let profile = match ask.way % 4 {
        0 => json!({"base": "58mm"}),
        CUTTING => {
            json!({"base": "80mm", "code_page": "cp1251", "feed_after": 2, "cut_after": true})
        }
        CHECKING => json!({"base": "80mm", "chars_per_line": 40, "drawer": true,
            "status": "dle_eot", "check_before_print": true}),
        _ => json!({"base": "58mm", "chars_per_line": 16, "qr": "none"}),
    };
    let described = json!({"connection": connection, "profile": profile});
    match &ask.what {
        What::Print { wait, id, .. } => {
            let name = match (ask.site, site.inline) {
                (FRONT, _) if version_1 => Some(json!("front")),
                (_, Some(address)) if version_1 => {
                    Some(json!({"method": "escpos_tcp", "address": address, "base": "58mm"}))
                }
                _ => None,
            };
            let text = mark(n, ask).unwrap();
            let items = json!([{"kind": "text", "text": text}]);
            let (path, mut body) = match name {
                Some(name) => (
                    "/v1/print",
                    json!({"schema_version": 1, "printer": name, "items": items}),
                ),
                None if ask.is_raw() => {
                    let data = BASE64_STANDARD.encode(text);
                    let body = json!({"schema_version": 2, "connection": connection, "data": data});
                    ("/v2/raw", body)
                }
                None => (
                    "/v2/print",
                    json!({"schema_version": 2, "printer": described, "items": items}),
                ),
            };
            body["mode"] = json!(if wait.is_some() { "wait" } else { "queue" });
            if let Some(ms) = wait {
                body["wait_ms"] = json!(ms);
            }
            if let Some(id) = id {
                body["job_id"] = json!(format!("order-{id}"));
            }
            post_json(app, path, &body).await
        }
        What::Look(ms) if version_1 && ask.site == FRONT => {
            get(app, &format!("/v1/printers/front/status?wait_ms={ms}")).await
        }
        What::Sheet(ms) if version_1 && ask.site == FRONT => {
            let path = format!("/v1/printers/front/test?wait_ms={ms}");
            post_json(app, &path, &Value::Null).await
        }
        What::Look(ms) | What::Sheet(ms) => {
            let body = json!({"schema_version": 2, "printer": described, "wait_ms": ms});
            let path = if matches!(ask.what, What::Look(_)) {
                "/v2/look"
            } else {
                "/v2/test"
            };
            post_json(app, path, &body).await
        }
    }
}

/// Send it, and keep what was answered and when.
async fn told(app: &Router, world: &World, n: usize, ask: Ask) -> Told {
    let sent = world.tick();
    let (code, answer) = send(app, n, &ask).await;
    Told {
        n,
        ask,
        sent,
        answered: world.tick(),
        code,
        answer,
    }
}

/// What came of a case.
struct Story {
    told: Vec<Told>,
    attempts: Vec<Attempt>,
    /// When the stop began.
    stop: Moment,
}

/// The settings with their one printer.
fn with_front() -> Settings {
    let front = "[[printer]]\nname = \"front\"\nmethod = \"escpos_tcp\"\n\
                 address = \"front.shop:9100\"\nbase = \"58mm\"";
    Settings {
        allow_inline_printer: true,
        ..Settings::from_toml(front).unwrap()
    }
}

async fn run(case: &Case) -> Result<(Arc<World>, Story), String> {
    let mut settings = with_front();
    settings.queue_len = QUEUE_LEN;
    settings.max_wait = Duration::from_millis(MAX_WAIT);
    settings.write_timeout = Duration::from_millis(WRITE_TIMEOUT);
    settings.stop_grace = Duration::from_millis(STOP_GRACE);
    settings.idle_printer = Duration::from_millis(case.idle_ms);
    settings.max_described_printers = case.max_described;

    let world = World::new();
    let reg = Registry::start_on(&settings, world.systems());
    let app = api::router(reg.clone());
    let mut asks = 0;
    let mut waiting = Vec::new();
    // Version 1 has described the kitchen's printer: it stays then, and takes no described one's
    // place.
    let of_version_1 = Arc::new(AtomicBool::new(false));
    let mut fire = |ask: &Ask| {
        let (n, ask) = (asks, ask.clone());
        asks += 1;
        let (app, world, of_version_1) = (app.clone(), world.clone(), of_version_1.clone());
        waiting.push(tokio::spawn(async move {
            if ask.after > 0 {
                tokio::time::sleep(Duration::from_millis(ask.after)).await;
            }
            if ask.site == KITCHEN && ask.by_version_1() {
                of_version_1.store(true, Ordering::SeqCst);
            }
            told(&app, &world, n, ask).await
        }));
    };
    for step in &case.steps {
        match step {
            Step::Together(group) => group.iter().for_each(&mut fire),
            Step::Wait(ms) => tokio::time::sleep(Duration::from_millis(*ms)).await,
            Step::Script(site, fault) => world.set(SITES[*site].key, *fault),
        }
        // The worker of a printer that gave its place ends at once, but it must get its turn.
        tokio::time::sleep(Duration::from_millis(1)).await;
        let live: BTreeSet<String> = world.live();
        let kitchen_stays = of_version_1.load(Ordering::SeqCst);
        let described = |key: &&String| {
            **key != SITES[FRONT].key && !(kitchen_stays && **key == SITES[KITCHEN].key)
        };
        let kept = live.iter().filter(described).count();
        ok(kept <= case.max_described, || {
            format!("{kept} described printers are kept: {live:?}")
        })?;
    }
    if case.settled {
        // Every job there can be, each as slow as a printer may be.
        tokio::time::sleep(Duration::from_secs(300)).await;
    }
    let stop = world.tick();
    reg.begin_stop();
    case.late.iter().for_each(&mut fire);
    reg.join_workers().await;
    let took = world.tick().ms - stop.ms;
    ok(took <= STOP_GRACE + MARGIN, || {
        format!("the stop took {took} ms")
    })?;
    let mut told = Vec::new();
    for w in waiting {
        let answered = w.await;
        told.push(answered.map_err(|e| format!("a request was not answered: {e}"))?);
    }
    drop(app);
    drop(reg);
    tokio::time::sleep(Duration::from_millis(1)).await;
    let left = world.live();
    ok(left.is_empty(), || {
        format!("after the stop there still are {left:?}")
    })?;
    let attempts = world.attempts();
    Ok((
        world,
        Story {
            told,
            attempts,
            stop,
        },
    ))
}

impl Story {
    /// The jobs `t`'s answer may be about, on its printer: one, unless the same job was asked for,
    /// then another one with its id, then the first again.
    fn jobs_of(&self, t: &Told) -> Vec<&Attempt> {
        let named = |a: &Attempt| a.key == t.key() && a.job_id == t.job_id();
        let its = |a: &&Attempt| t.is_of(a) || (t.repeated_by_id() && named(a));
        self.attempts.iter().filter(its).collect()
    }

    /// The accepted requests for the job that `t` asks for, its own among them; for a repeat by the
    /// id alone, those with the id.
    fn firsts(&self, t: &Told) -> Vec<&Told> {
        let its = |o: &Told| t.asks_the_same(o) || (t.repeated_by_id() && t.named_alike(o));
        let its = |o: &&Told| o.accepted() && its(o);
        self.told.iter().filter(its).collect()
    }

    /// The job of `t` when there is no doubt which it is; `Some(None)`: not sent to its printer.
    fn job_of(&self, t: &Told) -> Option<Option<&Attempt>> {
        (self.firsts(t).len() == 1).then(|| self.jobs_of(t).first().copied())
    }

    /// The jobs accepted for a printer.
    fn accepted(&self, key: &str) -> impl Iterator<Item = &Told> {
        let key = key.to_string();
        self.told
            .iter()
            .filter(move |t| t.accepted() && t.key() == key)
    }

    /// Q1, Q4: a job is on paper once, whole, whoever asks for it again; a refused one is not.
    fn once(&self, settled: bool) -> Verdict {
        for t in &self.told {
            if t.is_look() || (t.refused() && !t.job_id().starts_with("order-")) {
                let its = |a: &Attempt| a.key == t.key() && a.job_id == t.job_id();
                ok(!self.attempts.iter().any(its), || {
                    format!("printed all the same: {t:?}")
                })?;
                continue;
            }
            if t.refused() {
                continue;
            }
            let (jobs, firsts) = (self.jobs_of(t), self.firsts(t));
            ok(!firsts.is_empty(), || {
                format!("called a repeat, and of nothing: {t:?}")
            })?;
            ok(jobs.len() <= firsts.len(), || {
                format!("{} times on the printer: {t:?}", jobs.len())
            })?;
            let in_time = |f: &&&Told| f.answered.n < self.stop.n;
            if settled && t.answered.n < self.stop.n {
                let over = jobs.iter().filter(|a| a.ended.is_some()).count();
                ok(over >= firsts.iter().filter(in_time).count(), || {
                    format!("never sent to its printer: {t:?}")
                })?;
            }
            self.known_by_its_id(t)?;
        }
        // The text of a request that was refused is nowhere.
        for t in self.told.iter().filter(|t| !t.accepted()) {
            if let Some(mark) = t.mark().filter(|m| m.starts_with('#')) {
                ok(!self.attempts.iter().any(|a| a.has(&mark)), || {
                    format!("on paper all the same: {t:?}")
                })?;
            }
        }
        for a in &self.attempts {
            ok(self.accepted(&a.key).any(|t| t.is_of(a)), || {
                format!("nobody asked for {a:?}")
            })?;
        }
        Ok(())
    }

    /// Whether a job of `t` was not sent, by `moment`, for its printer was not ready. Which of the
    /// jobs that are the same it was, is not known.
    fn turned_away(&self, t: &Told, moment: Moment) -> bool {
        let away = |a: &&Attempt| a.result_before(moment) == Some(Err(NOT_READY));
        self.jobs_of(t).iter().any(away)
    }

    /// An id is that of the last job accepted with it: the same job again is a repeat, another one is
    /// new to version 2 and a repeat to version 1. A job that its printer was not ready for is
    /// forgotten: asked for again it is new. What was asked for at one moment may have been taken in
    /// either order.
    fn known_by_its_id(&self, t: &Told) -> Verdict {
        let before = |a: &Told, b: &Told| a.answered.n < b.sent.n;
        let of_its_id = |o: &&Told| o.n != t.n && o.accepted() && o.named_alike(t);
        let named: Vec<&Told> = self.told.iter().filter(of_its_id).collect();
        let (same, other): (Vec<&Told>, Vec<&Told>) =
            named.iter().copied().partition(|o| t.repeats(o));
        if t.accepted() {
            // Unless another job may have had the id since. (It may be forgotten by now itself.)
            let another = |o: &Told, f: &Told| !o.asks_the_same(f) && !before(o, f);
            let lost = |f: &Told| {
                self.turned_away(f, t.answered)
                    || named.iter().any(|o| another(o, f) && !before(t, o))
            };
            ok(!same.iter().any(|f| before(f, t) && !lost(f)), || {
                format!("the same job was printed again: {t:?}")
            })?;
        } else {
            // Of one that no other job had taken the id from for sure.
            let taken = |f: &Told| {
                (self.firsts(f).len() == 1 && self.turned_away(f, t.sent))
                    || other.iter().any(|o| before(f, o) && before(o, t))
            };
            ok(same.iter().any(|f| !before(t, f) && !taken(f)), || {
                format!("not a repeat of what the id was last given to: {t:?}")
            })?;
        }
        let said = &t.answer["job_id_reused"];
        let rightly = if *said == true {
            t.accepted() && t.answer["schema_version"] == 2 && other.iter().any(|o| !before(t, o))
        } else {
            // Or the id was that of the same job.
            let new = !other.iter().any(|o| before(o, t)) || same.iter().any(|f| !before(t, f));
            said.is_null() && (new || !t.accepted() || t.answer["schema_version"] == 1)
        };
        ok(rightly, || {
            format!("the answer about the id is not true: {t:?}")
        })
    }

    /// Q5: the answer is what had happened by then.
    fn truth(&self) -> Verdict {
        for t in self.told.iter().filter(|t| !t.is_look() && !t.refused()) {
            let jobs = self.jobs_of(t);
            let mut by_then: Vec<_> = jobs.iter().map(|a| a.result_before(t.answered)).collect();
            if jobs.len() < self.firsts(t).len() {
                // One of them did not get to its printer.
                by_then.push(None);
            }
            let true_words = |by_then: Option<Result<(), &str>>| match t.outcome() {
                "printed" => by_then == Some(Ok(())),
                // Version 1 has no word of its own for a printer that was not ready.
                "failed" if t.repeated_by_id() && by_then == Some(Err(NOT_READY)) => {
                    t.reason() == "device_connect"
                }
                "failed" => by_then == Some(Err(t.reason())) && t.reason() != NOT_READY,
                NOT_READY => by_then == Some(Err(NOT_READY)) && t.code == 503,
                // A new job in queue mode is not waited for.
                "queued" => t.wait().is_none() && (t.accepted() || by_then.is_none()),
                "accepted_not_finished" => t.wait().is_some() && by_then.is_none(),
                _ => false,
            };
            ok(by_then.into_iter().any(true_words), || {
                format!("the answer is not true: {t:?}; the job: {jobs:?}")
            })?;
            // What the printer took in part is never called printed.
            let whole = |a: &&Attempt| a.taken == a.bytes.len();
            ok(t.outcome() != "printed" || jobs.iter().any(whole), || {
                format!("printed in part: {t:?}; the job: {jobs:?}")
            })?;
            let away = |a: &&&Attempt| a.ended.is_some_and(|(_, r)| r == Err(NOT_READY));
            ok(jobs.iter().filter(away).all(|a| a.taken == 0), || {
                format!("sent to a printer that is not ready: {t:?}; the job: {jobs:?}")
            })?;
        }
        Ok(())
    }

    /// Q2: a printer's jobs go in the order they were accepted in. How often a raw job was held
    /// against one of items.
    fn order(&self) -> Result<u32, String> {
        let mut mixed = 0;
        for b in self.told.iter().filter(|t| t.accepted()) {
            let Some(Some(second)) = self.job_of(b) else {
                continue;
            };
            for a in self.accepted(b.key()).filter(|a| a.answered.n < b.sent.n) {
                let Some(first) = self.job_of(a) else {
                    continue;
                };
                ok(first.is_some_and(|a| a.begun.n < second.begun.n), || {
                    format!("{b:?} was printed before {a:?}")
                })?;
                mixed += u32::from(a.ask.is_raw() != b.ask.is_raw());
            }
        }
        Ok(mixed)
    }

    /// Q6: nobody waits longer than they asked to, and no printer waits for another one.
    fn in_time(&self) -> Verdict {
        for t in &self.told {
            let took = t.answered.ms - t.sent.ms;
            let most = t.wait().unwrap_or(0) + MARGIN;
            ok(took <= most, || {
                format!("answered after {took} ms, not {most}: {t:?}")
            })?;
            let gave_up = t.outcome() == "accepted_not_finished"
                || (t.is_look() && t.answer["state"] == "unknown");
            let cut_short = took < t.wait().unwrap_or(0) && t.answered.n < self.stop.n;
            ok(!(gave_up && cut_short), || {
                format!("gave up after {took} ms: {t:?}")
            })?;
        }
        for t in self.told.iter().filter(|t| t.accepted()) {
            let Some(Some(job)) = self.job_of(t) else {
                continue;
            };
            let on_it = self.attempts.iter().filter(|a| a.key == job.key);
            let before = on_it
                .filter(|a| a.begun.n < job.begun.n)
                .filter_map(|a| a.ended.map(|(at, _)| at.ms));
            let free = before.max().unwrap_or(0).max(t.sent.ms);
            ok(job.begun.ms <= free + MARGIN, || {
                format!("its printer was free at {free} ms: {job:?}")
            })?;
        }
        Ok(())
    }

    /// Whether `t` keeps its printer busy at some moment of `other`'s being answered.
    fn busy_during(&self, t: &Told, other: &Told) -> bool {
        let job_over = |a: &&&Attempt| a.result_before(other.sent).is_some();
        let over = self.jobs_of(t).iter().filter(job_over).count();
        // The same job may be asked for again, and be a new one, after `other`.
        let firsts = self.firsts(t).into_iter();
        let firsts = firsts.filter(|f| f.sent.n < other.answered.n).count();
        let done = !t.accepted() || over >= firsts;
        let answered = t.answered.n < other.sent.n;
        !t.refused() && t.sent.n < other.answered.n && !(answered && done)
    }

    /// Q7, Q8: why requests are refused.
    fn refusals(&self, case: &Case) -> Verdict {
        for t in &self.told {
            let late = t.sent.n > self.stop.n;
            // Version 1 answers a look while it stops, as it always did.
            let v1_look = t.is_look() && t.answer["schema_version"] == 1;
            if late && !v1_look {
                ok(t.reason() == "stopping" && t.code == 503, || {
                    format!("accepted after the stop began: {t:?}")
                })?;
                continue;
            }
            if !t.refused() {
                continue;
            }
            let beside = |o: &&Told| o.n != t.n && self.busy_during(o, t);
            let others = self.told.iter().filter(beside);
            let rightly = match t.reason() {
                "queue_full" => {
                    let queued = others.filter(|o| o.accepted() && o.key() == t.key());
                    queued.count() >= QUEUE_LEN
                }
                "too_many_printers" => {
                    let described = others.filter(|o| o.ask.site != FRONT);
                    let busy: BTreeSet<&str> = described.map(Told::key).collect();
                    busy.len() >= case.max_described
                        && !busy.contains(t.key())
                        && t.ask.site != FRONT
                }
                "stopping" => t.answered.n > self.stop.n,
                _ => false,
            };
            ok(rightly && t.code == 503, || {
                format!("refused for nothing: {t:?}")
            })?;
        }
        let started = |a: &&Attempt| a.begun.n > self.stop.n;
        ok(!self.attempts.iter().any(|a| started(&a)), || {
            "a job was begun after the stop".to_string()
        })?;
        for a in &self.attempts {
            let in_grace = matches!(a.fault, Fault::Works(_));
            ok(!in_grace || a.ended.is_some(), || {
                format!("the stop did not let it finish: {a:?}")
            })?;
        }
        Ok(())
    }

    /// Q9: a look says what the device showed it.
    fn looks(&self, world: &World) -> Verdict {
        let looks = world.looks();
        for t in self.told.iter().filter(|t| t.is_look() && !t.refused()) {
            let state = word(&t.answer, "state");
            let showed_so = |(at, s): (Moment, &str)| at.n < t.answered.n && s == state;
            let its = looks.iter().any(|l| {
                let within = l.key == t.key() && l.begun.n > t.sent.n;
                within && l.ended.is_some_and(showed_so)
            });
            let asked = t.answer["schema_version"] == 2 && t.ask.way % 4 == CHECKING;
            let ready = match state {
                "ready" if asked => "yes",
                "not_ready" | "unreachable" => "no",
                _ => "unknown",
            };
            // Version 1 does not say it.
            let said = t.answer["status"]["ready"].as_str();
            let said_so = said == (t.answer["schema_version"] == 2).then_some(ready);
            let true_words = (its || state == "unknown") && said_so;
            ok(true_words, || format!("the look saw nothing such: {t:?}"))?;
        }
        Ok(())
    }

    /// Q7: a named printer, and one version 1 described, is made once and stays.
    fn made_once(&self, world: &World) -> Verdict {
        let made = world.made();
        let of = |site: usize| made.iter().filter(move |m| m.key == SITES[site].key);
        ok(of(FRONT).count() == 1, || {
            "the named printer was made again".to_string()
        })?;
        let version_1 =
            |t: &&Told| t.ask.site == KITCHEN && t.answer["schema_version"] == 1 && !t.refused();
        let first = self.told.iter().filter(version_1).map(|t| t.answered.n);
        if let Some(since) = first.min() {
            ok(of(KITCHEN).all(|m| m.at.n < since), || {
                "a printer of version 1 was dropped and made again".to_string()
            })?;
        }
        ok(
            made.iter()
                .all(|m| SITES.iter().any(|s| s.key == m.key.as_str())),
            || format!("a printer nobody described: {made:?}"),
        )
    }
}

#[test]
fn every_accepted_job_is_printed_once_and_the_answers_are_true() {
    let reused = Tally::of("an id given to a second job", 16);
    let repeated = Tally::of("a repeat", 32);
    let by_id = Tally::of("another job called a repeat by version 1", 64);
    let mixed = Tally::of("a raw job and one of items in one queue", 16);
    let away = Tally::of("a job its printer was not ready for", 16);
    let again = Tally::of("the same asked for again, and not a repeat", 64);
    let tallies = [&reused, &repeated, &by_id, &mixed, &away, &again];
    check_met(seeds!("queue"), case(), &tallies, |case| {
        let (world, story) = virtually(run(case))?;
        for (count, word) in [(&reused, "job_id_reused"), (&repeated, "duplicate")] {
            count.when(story.told.iter().any(|t| t.answer[word] == true));
        }
        let same = |t: &Told, o: &Told| o.accepted() && t.asks_the_same(o);
        let alone = |t: &&Told| !story.told.iter().any(|o| same(t, o));
        let mut called = story.told.iter().filter(|t| t.repeated_by_id());
        by_id.when(called.any(|t| alone(&t)));
        let turned = |t: &&Told| t.accepted() && story.turned_away(t, story.stop);
        away.when(story.told.iter().any(|t| turned(&t)));
        let twice = |t: &&Told| story.firsts(t).len() > 1 && story.turned_away(t, t.sent);
        again.when(
            story
                .told
                .iter()
                .filter(|t| t.accepted())
                .any(|t| twice(&t)),
        );
        ok(world.broken().is_empty(), || world.broken().join("; "))?;
        story.once(case.settled)?;
        story.truth()?;
        mixed.when(story.order()? > 0);
        story.in_time()?;
        story.refusals(case)?;
        story.looks(&world)?;
        story.made_once(&world)
    });
}

// ── the same on several threads ──────────────────────────────────────────────

/// Clients that ask at once, each for one thing after another, in real time and on several threads:
/// how it goes is another thing every time, and nothing is said here of how long it takes.
#[derive(Debug, Clone)]
struct Race {
    max_described: usize,
    idle_ms: u64,
    faults: Vec<(usize, Fault)>,
    clients: Vec<Vec<Ask>>,
}

fn race() -> impl Strategy<Value = Race> {
    use proptest::collection::vec;
    let fault = prop_oneof![
        5 => (0..3u64).prop_map(Fault::Works),
        1 => Just(Fault::Refuses),
        2 => Just(Fault::NotReady),
        1 => (0..1000usize).prop_map(Fault::Breaks),
        1 => (0..1000usize).prop_map(Fault::Hangs),
    ];
    let at_once = |ask| Ask { after: 0, ..ask };
    let ask = ask(prop_oneof![3 => 0..3usize, 2 => 3..6usize]).prop_map(at_once);
    (
        1..=3usize,
        prop_oneof![3 => Just(0), 1 => 1..4u64],
        vec((0..6usize, fault), 0..4),
        vec(vec(ask, 2..10), 3..8),
    )
        .prop_map(|(max_described, idle_ms, faults, clients)| Race {
            max_described,
            idle_ms,
            faults,
            clients,
        })
}

async fn run_race(case: &Race) -> Result<(Arc<World>, Story), String> {
    let mut settings = with_front();
    settings.queue_len = 2 * QUEUE_LEN;
    settings.max_wait = Duration::from_millis(20);
    settings.write_timeout = Duration::from_millis(5);
    settings.idle_printer = Duration::from_millis(case.idle_ms);
    settings.max_described_printers = case.max_described;

    let world = World::new();
    for (site, fault) in &case.faults {
        world.set(SITES[*site].key, *fault);
    }
    let reg = Registry::start_on(&settings, world.systems());
    let app = api::router(reg.clone());
    let mut clients = Vec::new();
    for (c, asks) in case.clients.iter().cloned().enumerate() {
        let (app, world) = (app.clone(), world.clone());
        clients.push(tokio::spawn(async move {
            let mut answers = Vec::new();
            for (i, ask) in asks.into_iter().enumerate() {
                answers.push(told(&app, &world, 100 * c + i, ask).await);
            }
            answers
        }));
    }
    let mut answers = Vec::new();
    for c in clients {
        let answered = c.await;
        answers.extend(answered.map_err(|e| format!("a request was not answered: {e}"))?);
    }
    // Every job that was accepted is given all the time it may need.
    let accepted = answers.iter().filter(|t| t.accepted()).count();
    let over = || {
        let jobs = world.attempts();
        jobs.len() >= accepted && jobs.iter().all(|a| a.ended.is_some())
    };
    let late = Instant::now() + Duration::from_secs(20);
    while !over() && Instant::now() < late {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let stop = world.tick();
    reg.begin_stop();
    reg.join_workers().await;
    let attempts = world.attempts();
    let story = Story {
        told: answers,
        attempts,
        stop,
    };
    Ok((world, story))
}

#[test]
fn requests_that_race_are_printed_once_and_in_order() {
    let remade = Tally::of("a printer that gave its place and was made again", 16);
    check_met(seeds!("race"), race(), &[&remade], |case| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_time()
            .build()
            .unwrap();
        let (world, story) = runtime.block_on(run_race(case))?;
        let made = world.made();
        let keys: BTreeSet<&str> = made.iter().map(|m| m.key.as_str()).collect();
        remade.when(keys.len() < made.len());
        ok(world.broken().is_empty(), || world.broken().join("; "))?;
        story.once(true)?;
        story.order()?;
        story.made_once(&world)
    });
}
