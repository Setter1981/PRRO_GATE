//! The link lane's registration part: the tax service takes a register off its books, or says so by
//! mistake.
//!
//! Two events, at any step of a case ([`Step`]): [`Step::OffTheBooks`] — from then on EVERY call of
//! the register is answered `-13`; [`Step::Glitch`] — one to three answers are `-13`, then normal
//! again (a glitch nobody met is over after [`GLITCH_ROUNDS`] rounds, and none begins while a
//! suspicion stands: two wrong answers an hour apart ARE the verdict's rule). [`Step::Ask`] is the
//! person's button «check-registration». The service's own registration check runs in these cases
//! (see `gateway`), and only in them.
//!
//! **The model** ([`Books`]) is production's predicate, not its result. From each ANSWER the tax
//! service gave to the registration question — what it said, when by the lane's clock, and how the
//! register stood when it was asked (the ledger read by the lane's own words, `link::Reading`) — it
//! says the mode the register is in after it:
//!
//! | the answer | the register | the mode after | production |
//! |---|---|---|---|
//! | `-13`, the first standing one less than an hour ago | `ONLINE`, `GOING_OFFLINE`, `OFFLINE`, `GOING_ONLINE` | `BLOCKED` | `registration_check::suspect_tx` |
//! | the same | any other | as it was | the same |
//! | `-13`, the first standing one an hour ago or more | any | `DEREGISTERED` | `conclude_tx`, `DEREGISTRATION_CONFIRM_GAP_SECS` |
//! | registered | `BLOCKED` by a suspicion, a delivery unresolved | `STOP_MODE` | `lift_tx` |
//! | registered | the same, an offline session alive | `GOING_ONLINE` | `tip_block::lift_block_tx` |
//! | registered | the same, neither | `ONLINE` | the same |
//! | registered | any other | as it was | `lift_tx` |
//! | no answer | any | as it was | `conclude_tx` |
//!
//! **The properties**, after every answer, every round and every step:
//! - D1 — the mode is the table's;
//! - D2 — a register blocked by a suspicion stays `BLOCKED` until the tax service answers about it;
//!   a request of it is refused `NODE_BLOCKED`, or by one of the refusals given before the node is
//!   looked at where that one is true ([`BEFORE_THE_NODE`]); no wire call but the registration
//!   question is made for it (a person's own press and the held resolver may ask); while a
//!   suspicion stands nothing is sent for the register in any mode, and the rulings and the
//!   actions that let it go on are refused;
//! - D3 — while a suspicion stands no document of the register is minted, in any mode
//!   (`stage_acquire`, Step 3a′; the entries before it and the drain), and from the first `-13`
//!   about a register off the books on, none of it is issued;
//! - D4 — after the verdict its ledger is frozen, the gateway itself makes no wire call for it and
//!   nobody sends (a person's read-only action may ask), every request is refused
//!   `REGISTER_DEREGISTERED`, and no action but a read-only one goes through;
//! - D5 — a glitch never ends in the verdict, and the register sells again: at the end of the case
//!   every register not struck off sells one more receipt, whoever of its neighbours is gone;
//! - D6 — a register struck off reaches the verdict within [`VERDICT_ROUNDS`] rounds of the link up,
//!   whatever it rested in.
//!
//! The lane's own properties stay in force; what they do not demand of a register is said at each
//! of them ([`Case::off_the_books`], [`Case::suspected`], [`Case::refused_in_the_drain`]).

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;

use super::super::link::{CallKind, LinkEvent, Reading, READ_ONLY_ACTION};
use super::person::{self, Fingerprint, Press};
use super::{gateway, Ans, Case, Down, Kind, Op};
use crate::gateway::Said;

/// The gap before the verdict (`registration_check::DEREGISTRATION_CONFIRM_GAP_SECS`).
const HOUR: u64 = 3_600;
/// The lane's clock and SQLite's are read a moment apart: this near the hour either is right.
const SLACK: u64 = 3;
/// A glitch nobody met is over after so many rounds.
const GLITCH_ROUNDS: usize = 20;
/// D6: the check's own interval, an hour, one more question ten minutes later, and slack.
pub const VERDICT_ROUNDS: usize = 30 + 60 + 11 + 9;

const SELLING: [&str; 4] = ["ONLINE", "GOING_OFFLINE", "OFFLINE", "GOING_ONLINE"];
const MODES: [&str; 7] = [
    "ONLINE",
    "GOING_OFFLINE",
    "OFFLINE",
    "GOING_ONLINE",
    "STOP_MODE",
    "BLOCKED",
    "CRYPTO_DEGRADED",
];

const D1: &str = "D1 (the register's mode after an answer about its registration)";
const D2: &str = "D2 (a register blocked by a suspicion waits for the tax service)";
const D3: &str = "D3 (a register off the books issues nothing)";
const D4: &str = "D4 (a deregistered register is frozen)";
const D5: &str = "D5 (a glitch ends, and everybody else sells)";
const D6: &str = "D6 (a register off the books reaches the verdict)";

// ─── the steps ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    OffTheBooks {
        reg: usize,
    },
    /// `questions`: only the registration question is answered so.
    Glitch {
        reg: usize,
        answers: usize,
        questions: bool,
    },
    Ask {
        reg: usize,
    },
}

fn sale(reg: usize) -> Op {
    Op::Doc {
        reg,
        kind: Kind::Sale,
    }
}

fn press(reg: usize, press: Press) -> Op {
    Op::Person { reg, press }
}

/// What the register is in when the event comes: as the case has it, or one of the modes a flat
/// stream of steps meets too rarely with the link up.
fn before_the_event(reg: usize) -> BoxedStrategy<Vec<Op>> {
    let offline = move |more: Vec<Op>| {
        let mut ops = vec![Op::LinkDown(Down::Refused), sale(reg), sale(reg)];
        ops.extend(more);
        ops
    };
    prop_oneof![
        3 => Just(vec![]),
        2 => Just(offline(vec![Op::LinkUp])),
        1 => Just(offline(vec![])),
        2 => Just(vec![Op::LinkUp, Op::Ticks(5), press(reg, Press::GoOffline), sale(reg)]),
        2 => Just(offline(vec![Op::LinkUp, press(reg, Press::GoOnline)])),
        2 => any::<bool>().prop_map(move |took| vec![
            Op::DropAt { n: 1, took },
            sale(reg),
            Op::LinkUp,
        ]),
        2 => (2..=6usize, any::<bool>()).prop_map(move |(n, took)| offline(vec![
            Op::DropAt { n, took },
            Op::Ticks(1),
            Op::LinkUp,
        ])),
        1 => Just(offline(vec![Op::ZReport { reg }, Op::LinkUp])),
    ]
    .boxed()
}

fn event(reg: usize) -> impl Strategy<Value = Step> {
    prop_oneof![
        1 => Just(Step::OffTheBooks { reg }),
        1 => (1..=3usize, any::<bool>()).prop_map(move |(answers, questions)| Step::Glitch {
            reg,
            answers,
            questions,
        }),
    ]
}

fn after_the_event(reg: usize) -> BoxedStrategy<Vec<Op>> {
    let ask = Op::Registration(Step::Ask { reg });
    prop_oneof![
        3 => Just(vec![ask.clone()]),
        2 => Just(vec![ask.clone(), sale(reg), Op::Ticks(3), sale(reg)]),
        2 => Just(vec![Op::Reboot, sale(reg)]),
        2 => Just(vec![Op::Ticks(1), sale(reg), Op::Ticks(12)]),
        1 => Just(vec![ask.clone(), press(reg, Press::Sensible(0)), Op::ZReport { reg }]),
        1 => Just(vec![ask.clone(), Op::LinkDown(Down::Silent), sale(reg), Op::Ticks(15)]),
        1 => Just(vec![ask, Op::Ticks(63), sale(reg), press(reg, Press::Sensible(1)), Op::Reboot]),
        1 => Just(vec![]),
    ]
    .boxed()
}

fn block(regs: usize) -> BoxedStrategy<Vec<Op>> {
    (0..regs)
        .prop_flat_map(|reg| (before_the_event(reg), event(reg), after_the_event(reg)))
        .prop_map(|(mut ops, event, after)| {
            ops.push(Op::Registration(event));
            ops.extend(after);
            ops
        })
        .boxed()
}

/// A case of the lane with one or two events in it. The person tells no lies here: over a question
/// answered `-13` a wrong "not accepted" is stored unproven (`NOT_ACCEPTED_RULING_UNPROVEN`), and
/// what follows is the person's doing.
pub fn case(regs: usize) -> impl Strategy<Value = Vec<Op>> {
    let blocks = proptest::collection::vec((any::<prop::sample::Index>(), block(regs)), 1..=2);
    (super::case(regs), blocks).prop_map(|(mut base, blocks)| {
        for op in &mut base {
            if let Op::Person {
                press: Press::Rule { truthful } | Press::DeliverRest { truthful },
                ..
            } = op
            {
                *truthful = true;
            }
        }
        person::with_the_person(base, (None, blocks))
    })
}

// ─── the model ────────────────────────────────────────────────────────────────────

/// One register as the tax service's answers leave it (see the module docs).
#[derive(Default)]
struct Book {
    struck: bool,
    /// The event and the mode it found the register in.
    events: Vec<(&'static str, String)>,
    /// The rounds left to a glitch nobody met.
    glitch_rounds: usize,
    /// The first of the standing `-13` answers.
    suspected_since: Option<u64>,
    /// A suspicion moved it to `BLOCKED`, and nothing has lifted it.
    blocked: bool,
    /// The verdict, and the ledger as it left it.
    frozen: Option<Fingerprint>,
    /// The documents issued before the first `-13` answer about a register off the books.
    issued: Option<BTreeSet<String>>,
    /// Every document of the register when the standing suspicion began.
    minted: Option<BTreeSet<String>>,
    /// A document of it was refused `-13` while the drain delivered it: the tail waits for a
    /// person, as over any definite refusal.
    refused_in_the_drain: bool,
}

impl Book {
    /// The mode the last event found the register in.
    fn found(&self) -> String {
        (self.events.last()).map_or(String::new(), |(_, mode)| mode.clone())
    }
}

// ─── what is told before the node is looked at ────────────────────────────────────

/// What a request asked and what it found in the register's own ledger.
#[derive(Debug, Clone, Default)]
pub struct Stood {
    command: &'static str,
    /// The cash it takes out of the drawer.
    cash_asked_kop: i64,
    /// The current shift's drawer; 0 with no shift at work.
    drawer_kop: i64,
    has_shift: bool,
    in_manual_reconciliation: bool,
    /// The current shift's receipts whose outcome is not known.
    unsettled: i64,
    /// The request's cashier is a senior one.
    senior: bool,
    mode: String,
}

/// The cash a request takes out of the drawer.
fn cash_asked(command: &str, payload: &str) -> i64 {
    let payload: serde_json::Value = serde_json::from_str(payload).expect("a wire payload");
    let legs = |cash_only: bool| -> i64 {
        (payload["payments"].as_array().into_iter().flatten())
            .filter(|leg| !cash_only || leg["type"] == "CASH")
            .filter_map(|leg| leg["amount_kopecks"].as_i64())
            .sum()
    };
    match command {
        "RETURN" => legs(true),
        "SERVICE_OUT" => payload["totals"]["return_kopecks"].as_i64().unwrap_or(0),
        "CASH_ADVANCE_EPZ" => legs(false),
        _ => 0,
    }
}

/// One refusal given before the acquire looks at the node (`stage_acquire`, Step 3a).
struct Told {
    code: &'static str,
    commands: &'static [&'static str],
    /// The ledger under which it is the true answer.
    holds: fn(&Stood) -> bool,
    /// Given before the look at a deregistered register too (`inline::run`'s first line).
    over_the_verdict: bool,
    counter: &'static str,
}

const Z_CLASS: &[&str] = &["Z_REPORT", "SHIFT_CLOSE"];

/// EVERY refusal a lane's request may get before the acquire looks at the node, for D2: nothing is
/// issued and no call is made under any of them, only the reason told is not the node's. Which one
/// answers first is bd `PRRO_GATE-7yp9`. Not here, so a finding if the lane ever meets one: the
/// payload's own refusals, a cashier the register does not know or another than the opener, a key
/// about to end, the time limits (a case is shorter than a day) and every fault.
const BEFORE_THE_NODE: &[Told] = &[
    // `ingress/convert.rs`, INV-21's three guards: no row is written, the key stays free. The lane
    // itself lets it through only over a shift that is not open (`Case::send`).
    Told {
        code: "CASH_INSUFFICIENT",
        commands: &["RETURN", "SERVICE_OUT", "CASH_ADVANCE_EPZ"],
        holds: |s| s.drawer_kop < s.cash_asked_kop,
        over_the_verdict: true,
        counter: "registration: a request refused by the cash floor before the node",
    },
    // `inline::run_z_dispatch`: there is nothing to close, whatever the node is.
    Told {
        code: "NO_OPEN_SHIFT",
        commands: Z_CLASS,
        holds: |s| !s.has_shift,
        over_the_verdict: false,
        counter: "registration: a Z refused with no shift before the node",
    },
    // `inline::run_z_dispatch`, the Z gate: it exempts nothing in the modes that refuse. `503` as
    // the block is.
    Told {
        code: "Z_QUIESCENCE_PENDING",
        commands: Z_CLASS,
        holds: |s| s.unsettled > 0,
        over_the_verdict: false,
        counter: "registration: KNOWN LIMIT 7yp9, a Z refused by its gate before the node",
    },
    // `inline::release_for_senior_z`: the true answer over such a shift in every mode.
    Told {
        code: "SHIFT_RELEASE_NEEDS_SENIOR_CASHIER",
        commands: &["Z_REPORT"],
        holds: |s| s.in_manual_reconciliation && !s.senior,
        over_the_verdict: false,
        counter: "registration: a Z that needs a senior cashier, refused before the node",
    },
    // The same, `shift_release::check`: a `422` for a reason that passes (bd `PRRO_GATE-7yp9`).
    Told {
        code: "SHIFT_RELEASE_NODE_MODE",
        commands: &["Z_REPORT"],
        holds: |s| {
            s.in_manual_reconciliation
                && s.senior
                && !["ONLINE", "GOING_ONLINE"].contains(&&*s.mode)
        },
        over_the_verdict: false,
        counter: "registration: KNOWN LIMIT 7yp9, a senior cashier's Z refused 422 for the mode",
    },
];

/// The entry of [`BEFORE_THE_NODE`] by which `said` is the true answer to the request.
fn told_before_the_node(said: &str, stood: &Stood) -> Option<&'static Told> {
    (BEFORE_THE_NODE.iter())
        .find(|t| t.code == said && t.commands.contains(&stood.command) && (t.holds)(stood))
}

/// Each refusal is admitted for its own requests, over its own ledger, and for nothing else.
#[test]
fn d2_admits_a_refusal_before_the_node_only_where_it_is_true() {
    let blocked = |command| Stood {
        command,
        has_shift: true,
        mode: "BLOCKED".into(),
        ..Stood::default()
    };
    let cash = |command, drawer_kop| Stood {
        cash_asked_kop: 1_000,
        drawer_kop,
        ..blocked(command)
    };
    let no_shift = |command| Stood {
        has_shift: false,
        ..blocked(command)
    };
    let waits = |command| Stood {
        unsettled: 1,
        ..blocked(command)
    };
    let manual = |command, senior| Stood {
        in_manual_reconciliation: true,
        senior,
        ..blocked(command)
    };
    let in_mode = |mode: &str| Stood {
        mode: mode.into(),
        ..manual("Z_REPORT", true)
    };
    let senior_at_an_open_shift = Stood {
        senior: true,
        ..blocked("Z_REPORT")
    };
    let needs_senior = "SHIFT_RELEASE_NEEDS_SENIOR_CASHIER";
    let node_mode = "SHIFT_RELEASE_NODE_MODE";
    let table = [
        ("CASH_INSUFFICIENT", cash("RETURN", 999), true),
        ("CASH_INSUFFICIENT", cash("SERVICE_OUT", 0), true),
        ("CASH_INSUFFICIENT", cash("CASH_ADVANCE_EPZ", 0), true),
        ("CASH_INSUFFICIENT", cash("RETURN", 1_000), false),
        ("CASH_INSUFFICIENT", cash("SELL", 0), false),
        ("CASH_INSUFFICIENT_IN_LEASE", cash("RETURN", 0), false),
        ("NO_OPEN_SHIFT", no_shift("Z_REPORT"), true),
        ("NO_OPEN_SHIFT", no_shift("SHIFT_CLOSE"), true),
        ("NO_OPEN_SHIFT", blocked("Z_REPORT"), false),
        ("NO_OPEN_SHIFT", no_shift("SELL"), false),
        ("Z_QUIESCENCE_PENDING", waits("Z_REPORT"), true),
        ("Z_QUIESCENCE_PENDING", waits("SHIFT_CLOSE"), true),
        ("Z_QUIESCENCE_PENDING", blocked("Z_REPORT"), false),
        ("Z_QUIESCENCE_PENDING", waits("SELL"), false),
        (needs_senior, manual("Z_REPORT", false), true),
        (needs_senior, manual("Z_REPORT", true), false),
        (needs_senior, blocked("Z_REPORT"), false),
        (needs_senior, manual("SHIFT_CLOSE", false), false),
        (node_mode, in_mode("BLOCKED"), true),
        (node_mode, in_mode("STOP_MODE"), true),
        (node_mode, in_mode("ONLINE"), false),
        (node_mode, in_mode("GOING_ONLINE"), false),
        (node_mode, manual("Z_REPORT", false), false),
        (node_mode, senior_at_an_open_shift, false),
        (node_mode, manual("SHIFT_CLOSE", true), false),
        ("SHIFT_RELEASE_NO_RULING", manual("Z_REPORT", true), false),
        ("INBOX_REJECTED", no_shift("Z_REPORT"), false),
        ("ACQUIRE_INTERNAL", blocked("SELL"), false),
    ];
    for (said, stood, admitted) in table {
        let told = told_before_the_node(said, &stood);
        assert_eq!(told.is_some(), admitted, "{said} over {stood:?}");
    }
    let over_the_verdict: Vec<&str> = (BEFORE_THE_NODE.iter())
        .filter(|t| t.over_the_verdict)
        .map(|t| t.code)
        .collect();
    assert_eq!(over_the_verdict, ["CASH_INSUFFICIENT"]);
}

/// The registration part's state of a case.
pub struct Books {
    regs: Vec<Book>,
    /// The process's deaths at the last look.
    kills: usize,
}

impl Books {
    pub fn of(regs: usize, ops: &[Op]) -> Option<Books> {
        ops.iter()
            .any(|op| matches!(op, Op::Registration(_)))
            .then_some(Books {
                regs: (0..regs).map(|_| Book::default()).collect(),
                kills: 0,
            })
    }
}

/// The mode after `r` by the table, `BLOCKED` by a suspicion or not, and whether the register is
/// suspected then. `None`: this near the hour both are right.
fn after_the_answer(r: &Reading, book: &Book) -> Option<&'static str> {
    let as_it_was = MODES
        .iter()
        .find(|m| **m == r.before.mode)
        .copied()
        .unwrap_or("DEREGISTERED");
    if !r.registered {
        let gap = book.suspected_since.map_or(0, |since| r.at_secs - since);
        match gap {
            g if g >= HOUR + SLACK => Some("DEREGISTERED"),
            g if g + SLACK > HOUR => None,
            _ if SELLING.contains(&as_it_was) => Some("BLOCKED"),
            _ => Some(as_it_was),
        }
    } else if as_it_was == "BLOCKED" && book.blocked {
        Some(match (r.before.unresolved, r.before.session) {
            (true, _) => "STOP_MODE",
            (false, true) => "GOING_ONLINE",
            (false, false) => "ONLINE",
        })
    } else {
        Some(as_it_was)
    }
}

impl Case {
    fn book(&self, reg: usize) -> Option<&Book> {
        self.books.as_ref().map(|b| &b.regs[reg])
    }

    fn book_mut(&mut self, reg: usize) -> &mut Book {
        &mut self.books.as_mut().expect("the registration part").regs[reg]
    }

    /// The tax service has taken the register off its books: nothing of it is delivered any more,
    /// and it is over at the verdict.
    pub(super) fn off_the_books(&self, reg: usize) -> bool {
        self.book(reg).is_some_and(|b| b.struck)
    }

    /// The last answer about the register's registration was `-13`.
    pub(super) fn suspected(&self, reg: usize) -> bool {
        (self.book(reg)).is_some_and(|b| b.suspected_since.is_some() || b.frozen.is_some())
    }

    /// A `-13` in the middle of its drain: the shift waits for a person.
    pub(super) fn refused_in_the_drain(&self, reg: usize) -> bool {
        self.book(reg).is_some_and(|b| b.refused_in_the_drain)
    }

    /// The registration question may be answered `-13` now, and so may a ruling's.
    pub(super) fn may_be_refused_a_question(&self, reg: usize) -> bool {
        self.book(reg).is_some_and(|b| !b.events.is_empty())
    }

    /// The rounds of the settle the register has.
    pub(super) fn settle_rounds_of(&self, reg: usize) -> usize {
        if self.off_the_books(reg) {
            VERDICT_ROUNDS
        } else if self.had_a_refused_end.contains(&self.fn_of(reg)) {
            super::B + super::session_end::HOUR_ROUNDS
        } else {
            super::B
        }
    }

    /// WORKING, or — a register off the books — over. A register that a glitch found stopped is
    /// `ONLINE` when its stop ends and mints nothing until the next answer about its registration:
    /// not WORKING yet.
    pub(super) async fn working_or_over(&self, reg: usize) -> Result<(), String> {
        if self.off_the_books(reg) {
            let mode = gateway::node_mode(self.lane.db(), &self.fn_of(reg)).await;
            match mode.as_str() {
                "DEREGISTERED" => Ok(()),
                _ => Err(format!("the node is {mode}")),
            }
        } else if self.suspected(reg) {
            Err("a suspicion of its registration stands".into())
        } else {
            self.working(reg).await
        }
    }

    pub(super) async fn registration_step(&mut self, step: Step) {
        match step {
            Step::OffTheBooks { reg } => {
                if !self.off_the_books(reg) {
                    self.event(reg, "off the books").await;
                    self.book_mut(reg).struck = true;
                    self.lane.link.strike_off(&self.fn_of(reg));
                }
            }
            Step::Glitch {
                reg,
                answers,
                questions,
            } => {
                if !self.off_the_books(reg) && !self.suspected(reg) {
                    self.event(reg, "a glitch").await;
                    self.book_mut(reg).glitch_rounds = GLITCH_ROUNDS;
                    self.lane.link.glitch(&self.fn_of(reg), answers, questions);
                }
            }
            Step::Ask { reg } => {
                self.person_presses(reg, Press::CheckRegistration).await;
            }
        }
    }

    fn fn_of(&self, reg: usize) -> String {
        self.lane.registers[reg].fn_id.clone()
    }

    async fn event(&mut self, reg: usize, what: &'static str) {
        let mode = gateway::node_mode(self.lane.db(), &self.fn_of(reg)).await;
        self.person.count(format!("registration: {what} in {mode}"));
        self.note(format!("r{reg}: {what}, the node {mode}"));
        self.book_mut(reg).events.push((what, mode));
    }

    /// A round has passed: a glitch nobody met wears off.
    pub(super) fn the_glitches_pass(&mut self) {
        let books = self.books.iter_mut().flat_map(|b| b.regs.iter_mut());
        for (reg, book) in books.enumerate() {
            if book.glitch_rounds > 0 && !book.struck {
                book.glitch_rounds -= 1;
                if book.glitch_rounds == 0 {
                    let fn_id = &self.lane.registers[reg].fn_id;
                    self.lane.link.glitch(fn_id, 0, false);
                }
            }
        }
    }

    /// What has happened since the last look (`events` — the wire calls): D1, D2, D3's beginning,
    /// D4.
    pub(super) async fn registration_look(&mut self, events: &[LinkEvent]) {
        let kills = self.lane.kills;
        if let Some(books) = &mut self.books {
            let alive = std::mem::replace(&mut books.kills, kills) == kills;
            self.the_look(events, alive).await;
        }
    }

    async fn the_look(&mut self, events: &[LinkEvent], alive: bool) {
        for (fn_id, hash) in self.lane.link.take_refused_sends() {
            self.a_refused_send(&fn_id, hash).await;
        }
        let readings = self.lane.link.take_readings();
        for reg in 0..self.lane.registers.len() {
            let fn_id = self.fn_of(reg);
            let its: Vec<&LinkEvent> = events
                .iter()
                .filter(|e| e.fn_id.as_deref() == Some(&fn_id))
                .collect();
            let mine: Vec<&Reading> = readings.iter().filter(|r| r.fn_id == fn_id).collect();
            self.d2_d4_wire_calls(reg, &its, &mine);
            for (i, reading) in mine.iter().enumerate() {
                let last = i + 1 == mine.len();
                self.d1_the_answer(reg, reading, last, alive).await;
            }
            let mode = gateway::node_mode(self.lane.db(), &fn_id).await;
            let book = self.book(reg).expect("the registration part");
            let must = match (&book.frozen, book.blocked) {
                (Some(_), _) => "DEREGISTERED",
                (None, true) => "BLOCKED",
                (None, false) => continue,
            };
            if mode != must {
                self.fail(
                    if must == "BLOCKED" { D2 } else { D4 },
                    format!("r{reg} is {must} by the tax service's answers, the node says {mode}"),
                );
            }
        }
    }

    /// A send refused `-13`: of the drain, or of a request (then the request alone is refused).
    async fn a_refused_send(&mut self, fn_id: &str, hash: Option<[u8; 32]>) {
        let offline: Option<(bool, String)> = sqlx::query_as(
            "SELECT offline_session_id IS NOT NULL, doc_type FROM fiscal_documents \
             WHERE fiscal_number = ? AND unsigned_xml_sha256 = ? ORDER BY lnd DESC LIMIT 1",
        )
        .bind(fn_id)
        .bind(hash.map(|h| h.to_vec()))
        .fetch_optional(self.lane.db())
        .await
        .unwrap();
        // No row: the signed document of a request that died with its transaction.
        let (of_a_session, doc_type) = offline.unwrap_or((false, "an unknown document".into()));
        self.person.count(format!(
            "registration: a send of {doc_type} refused, of {}",
            if of_a_session { "a drain" } else { "a request" }
        ));
        if of_a_session {
            let reg = (self.lane.registers.iter())
                .position(|r| r.fn_id == fn_id)
                .expect("a register of the lane");
            self.book_mut(reg).refused_in_the_drain = true;
            // The way out over a refused document is a person's (P9's table).
            self.person.needs_a_person(reg);
        }
    }

    /// D2, D4 — the wire calls made for a register blocked by a suspicion or deregistered when the
    /// look began, or after the last answer of the look made it so. Over a suspicion, in any mode,
    /// nobody sends; a person's action and the held resolver may ask. After the verdict only a
    /// person's read-only action asks ([`READ_ONLY_ACTION`]): the gateway itself calls nobody.
    fn d2_d4_wire_calls(&mut self, reg: usize, its: &[&LinkEvent], mine: &[&Reading]) {
        let asks = |e: &LinkEvent| {
            matches!(
                e.kind,
                CallKind::Status | CallKind::LastChk | CallKind::Info
            )
        };
        let only_reads = |e: &LinkEvent| e.phase == READ_ONLY_ACTION && asks(e);
        let by_a_person = |e: &LinkEvent| e.phase == "operator" && asks(e);
        let about_the_held = |e: &LinkEvent| e.phase == "held" && e.kind == CallKind::LastChk;
        let others = |e: &&&LinkEvent| {
            e.kind != CallKind::Info && !only_reads(e) && !by_a_person(e) && !about_the_held(e)
        };
        let book = self.book(reg).expect("the registration part");
        let blocked = book.blocked;
        if book.frozen.is_some() {
            if let Some(e) = its.iter().find(|e| !only_reads(e)) {
                self.fail(D4, format!("r{reg}: a wire call after the verdict: {e:?}"));
            }
            if !its.is_empty() {
                self.person
                    .count("registration: a register that is over, looked at by a person");
            }
        } else if book.suspected_since.is_some() && mine.iter().all(|r| !r.registered) {
            if let Some(e) = its.iter().find(|e| !asks(e)) {
                self.fail(
                    D2,
                    format!("r{reg}: a send while a suspicion stands: {e:?}"),
                );
            }
            if let Some(e) = its.iter().find(others).filter(|_| blocked) {
                self.fail(
                    D2,
                    format!("r{reg}: a wire call for a register blocked by a suspicion: {e:?}"),
                );
            }
            if its.iter().any(|e| about_the_held(e)) {
                self.person
                    .count("registration: a held document asked about over a suspicion");
            }
        }
    }

    /// D1 on one answer; the model moves on by it.
    async fn d1_the_answer(&mut self, reg: usize, r: &Reading, last: bool, alive: bool) {
        let fn_id = self.fn_of(reg);
        let book = self.book(reg).expect("the registration part");
        let struck = book.struck;
        let want = after_the_answer(r, book);
        let mode = gateway::node_mode(self.lane.db(), &fn_id).await;
        let mode_before = r.before.mode.clone();
        self.note(format!(
            "r{reg}: asked about its registration ({}): {}; {:?} -> {want:?}, the node {mode}",
            r.phase,
            if r.registered { "registered" } else { "-13" },
            r.before,
        ));
        let over = mode == "DEREGISTERED";
        if let Some(want) = want {
            // Another answer, or a start, may have come after it.
            let judged = last && (alive || matches!(want, "BLOCKED" | "DEREGISTERED"));
            if judged && mode != want {
                self.fail(
                    D1,
                    format!("r{reg}: {want} by the table, the node says {mode}: {r:?}"),
                );
            }
        }
        if over && !struck {
            self.fail(D5, format!("r{reg}: a glitch ended in the verdict: {r:?}"));
        }
        if r.registered {
            let was_blocked = std::mem::take(&mut self.book_mut(reg).blocked);
            let was_suspected = self.book_mut(reg).suspected_since.take().is_some();
            self.book_mut(reg).minted = None;
            let found = self.book_mut(reg).found();
            if was_suspected {
                self.person.count(format!(
                    "registration: a glitch over, the register found in {found}"
                ));
            }
            if was_blocked && mode_before == "BLOCKED" {
                let to = want.unwrap_or("?");
                self.person
                    .count(format!("registration: the block lifted to {to}"));
            }
        } else {
            self.a_refused_question(reg, r, struck, over).await;
        }
    }

    /// The model after a `-13` (`over` — it was the verdict's).
    async fn a_refused_question(&mut self, reg: usize, r: &Reading, struck: bool, over: bool) {
        let fn_id = self.fn_of(reg);
        let mode_before = r.before.mode.clone();
        let first = self.book(reg).is_some_and(|b| b.suspected_since.is_none());
        if first {
            self.person.count(format!(
                "registration: the first -13 in {mode_before} ({})",
                r.phase
            ));
        }
        if first {
            let minted = self.minted(&fn_id).await;
            self.book_mut(reg).minted = Some(minted);
        }
        let book = self.book_mut(reg);
        book.suspected_since.get_or_insert(r.at_secs);
        if SELLING.contains(&mode_before.as_str()) {
            book.blocked = true;
        }
        if over {
            book.blocked = false;
        }
        if struck && self.book(reg).is_some_and(|b| b.issued.is_none()) {
            let issued = self.issued(&fn_id).await;
            self.book_mut(reg).issued = Some(issued);
        }
        if over {
            let ledger = self.frozen_part(&fn_id).await;
            let found = self.book_mut(reg).found();
            self.book_mut(reg).frozen = Some(ledger);
            self.person.count(format!(
                "registration: the verdict, the register found in {found}"
            ));
            self.person
                .count(format!("registration: the verdict over {mode_before}"));
        }
    }

    /// The documents of the register that are issued: by the gateway (offline too), or waiting for
    /// a person after they were.
    async fn issued(&self, fn_id: &str) -> BTreeSet<String> {
        (gateway::ledger(self.lane.db(), fn_id).await)
            .into_iter()
            .filter(|d| {
                matches!(
                    d.state.as_str(),
                    "OFFLINE_LOCAL_ACK" | "SENT" | "KVT1" | "KVT2" | "ACK"
                )
            })
            .map(|d| d.document_id)
            .collect()
    }

    /// Every document of the register, whatever became of it.
    async fn minted(&self, fn_id: &str) -> BTreeSet<String> {
        (gateway::ledger(self.lane.db(), fn_id).await)
            .into_iter()
            .map(|d| d.document_id)
            .collect()
    }

    /// What does not change any more: the register's rows but the requests (a refused one is on
    /// record).
    async fn frozen_part(&self, fn_id: &str) -> Fingerprint {
        let mut all = person::fingerprint(self.lane.db(), fn_id).await;
        all.retain(|row, _| !row.starts_with("ingress_inbox["));
        all
    }

    /// D3 and D4 on the ledger, after a step.
    pub(super) async fn d3_d4_the_ledger(&mut self) {
        for reg in 0..self.books.as_ref().map_or(0, |b| b.regs.len()) {
            let fn_id = self.fn_of(reg);
            let book = self.book(reg).expect("the registration part");
            if let Some(before) = &book.minted {
                let now = self.minted(&fn_id).await;
                if let Some(new) = now.difference(before).next() {
                    self.fail(D3, format!("r{reg}: {new} minted while a suspicion stands"));
                }
            }
            if let Some(before) = &book.issued {
                let now = self.issued(&fn_id).await;
                if let Some(new) = now.difference(before).next() {
                    let doc = (gateway::ledger(self.lane.db(), &fn_id).await)
                        .into_iter()
                        .find(|d| &d.document_id == new);
                    self.fail(D3, format!("r{reg}: issued after the first -13: {doc:?}"));
                }
            }
            if let Some(frozen) = &book.frozen {
                let now = self.frozen_part(&fn_id).await;
                let changes = person::differences(frozen, &now);
                if !changes.is_empty() {
                    self.fail(
                        D4,
                        format!(
                            "r{reg}'s ledger moved:\nTRACE   {}",
                            changes.join("\nTRACE   ")
                        ),
                    );
                }
            }
        }
    }

    /// D2, D4 — a new, well-formed request of a register that may not sell.
    pub(super) fn d2_d4_the_request(&mut self, reg: usize, ans: &Ans) {
        let must = self.book(reg).and_then(|b| match (&b.frozen, b.blocked) {
            (Some(_), _) => Some((D4, "REGISTER_DEREGISTERED")),
            (None, true) => Some((D2, "NODE_BLOCKED")),
            (None, false) => None,
        });
        let over_a_stop = must.is_none() && self.suspected(reg);
        match (must, ans) {
            // The stop's own code, or the suspicion's once something has ended the stop.
            (None, Ans::Refused(_)) if over_a_stop => self
                .person
                .count("registration: a request refused over a stop the suspicion found"),
            (None, other @ Ans::Done { .. }) if over_a_stop => self.fail(
                D3,
                format!("r{reg}: a request answered {other:?} while a suspicion stands"),
            ),
            (None, _) => {}
            (Some((_, code)), Ans::Refused(said)) if said == code => {
                self.person
                    .count(format!("registration: a request refused {said}"));
            }
            (Some((property, code)), other) => {
                let told = match other {
                    Ans::Refused(said) => told_before_the_node(said, &self.stood),
                    _ => None,
                };
                match told.filter(|t| property == D2 || t.over_the_verdict) {
                    Some(t) => (self.person).count(format!("{} ({})", t.counter, &property[..2])),
                    None => self.fail(
                        property,
                        format!(
                            "r{reg}: a request answered {other:?}, not refused {code}; it found {:?}",
                            self.stood
                        ),
                    ),
                }
            }
        }
    }

    /// What a fresh request finds in the register's own ledger ([`BEFORE_THE_NODE`]).
    pub(super) async fn stood_before(&mut self, reg: usize, command: &'static str, payload: &str) {
        if self.books.is_none() {
            self.stood = Stood::default();
        } else {
            let fn_id = self.fn_of(reg);
            let pool = self.lane.db();
            let (mode, shift_state, has_shift): (String, String, bool) = sqlx::query_as(
                "SELECT mode, shift_state, current_shift_id IS NOT NULL FROM node_state \
                 WHERE fiscal_number = ?",
            )
            .bind(&fn_id)
            .fetch_one(pool)
            .await
            .unwrap();
            // The shift's receipts nobody knows the end of, as the Z gate counts them.
            let unsettled: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM fiscal_documents d \
                 JOIN node_state n ON n.fiscal_number = d.fiscal_number \
                                  AND n.current_shift_id = d.shift_id \
                 WHERE d.fiscal_number = ? \
                   AND d.doc_type IN ('SELL', 'RETURN', 'SERVICE_IN', 'SERVICE_OUT', \
                                      'CASH_ADVANCE_EPZ') \
                   AND (d.state NOT IN ('ACK', 'OFFLINE_LOCAL_ACK', 'REJECTED', 'CANCELLED', \
                                        'ABORTED', 'REQUIRES_MANUAL_RECONCILIATION') \
                        OR (d.state = 'REQUIRES_MANUAL_RECONCILIATION' \
                            AND d.chain_superseded_at IS NULL \
                            AND COALESCE(d.server_fiscal_no, '') != ''))",
            )
            .bind(&fn_id)
            .fetch_one(pool)
            .await
            .unwrap();
            let drawer_kop = prro::services::cash_ledger::cash_on_hand_for_fn(pool, &fn_id)
                .await
                .unwrap();
            let cashier = &self.lane.registers[reg].cashier;
            let senior =
                prro::db::repositories::cashier_roles::is_senior(pool, &fn_id, cashier).await;
            self.stood = Stood {
                command,
                cash_asked_kop: cash_asked(command, payload),
                drawer_kop,
                has_shift,
                in_manual_reconciliation: shift_state == "REQUIRES_MANUAL_RECONCILIATION",
                unsettled,
                senior: senior.unwrap(),
                mode,
            };
        }
    }

    /// D2, D4 — what an action may do to a register that is suspected or deregistered.
    /// `reads` — the action writes nothing; «check-registration» may itself bring the verdict.
    pub(super) fn d2_d4_the_press(&mut self, reg: usize, name: &str, reads: bool, said: Said) {
        let lets_go_on = name.starts_with("ruling ")
            || matches!(
                name,
                "retry-delivery" | "resume-delivery" | "reset-stop-mode"
            );
        let read_only = reads || name == "check-registration";
        let must_refuse = self.book(reg).and_then(|b| {
            if b.frozen.is_some() {
                (!read_only).then_some(D4)
            } else {
                (b.suspected_since.is_some() && lets_go_on).then_some(D2)
            }
        });
        if let Some(property) = must_refuse {
            if said != Said::Refused {
                self.fail(
                    property,
                    format!("r{reg}: {name} answered {said:?} over an unconfirmed registration"),
                );
            }
            self.person.count(format!("registration: {name} refused"));
        }
    }

    /// D5 and D4 at the end of a case, everything settled: every register not struck off sells one
    /// more receipt (its shift opened first, if it is closed); a deregistered one is refused.
    pub(super) async fn d5_everybody_else_sells(&mut self) {
        let regs = self.books.as_ref().map_or(0, |b| b.regs.len());
        let gone = (0..regs).any(|reg| self.off_the_books(reg));
        // A kill whose call the case never reached is over with the case.
        self.lane.link.disarm_kill();
        for reg in 0..regs {
            // A glitch nobody met is over by now.
            self.lane.link.glitch(&self.fn_of(reg), 0, false);
            let gaps = self.all_gaps().await;
            let closed: bool = sqlx::query_scalar(
                "SELECT shift_state = 'CLOSED' FROM node_state WHERE fiscal_number = ?",
            )
            .bind(self.fn_of(reg))
            .fetch_one(self.lane.db())
            .await
            .unwrap();
            let struck = self.off_the_books(reg);
            if closed && !struck {
                let open = self.request(reg, "SHIFT_OPEN", gateway::NO_GOODS).await;
                self.sold(reg, "SHIFT_OPEN", &open);
            }
            let ans = self.request(reg, "SELL", gateway::CASH_SALE).await;
            self.d2_d4_the_request(reg, &ans);
            if !struck {
                self.sold(reg, "SELL", &ans);
                if gone {
                    self.person
                        .count("registration: a neighbour of a register that is gone sells");
                }
                if self.may_be_refused_a_question(reg) {
                    self.person.count("registration: sells after a glitch");
                }
            }
            self.after_step(&gaps).await;
        }
    }

    fn sold(&self, reg: usize, command: &str, ans: &Ans) {
        if !matches!(ans, Ans::Done { .. }) {
            self.fail(
                D5,
                format!("r{reg}: everything is settled and {command} is answered {ans:?}"),
            );
        }
    }

    /// The Critical rows P6 admits: the verdict's, once there is one, and the drain's stop at a
    /// document refused `-13`.
    pub(super) fn registration_admits_row(&self, event: &str) -> bool {
        let any =
            |of: fn(&Book) -> bool| self.books.as_ref().is_some_and(|b| b.regs.iter().any(of));
        match event {
            "REGISTER_DEREGISTERED" => any(|b| b.frozen.is_some()),
            "OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL" => any(|b| b.refused_in_the_drain),
            _ => false,
        }
    }

    /// D6 — still not over, `rounds` rounds into the settle.
    pub(super) fn d6_no_verdict(&self, reg: usize, rounds: usize, why: &str) -> ! {
        self.fail(
            D6,
            format!("r{reg} was struck off and is not over {rounds} rounds later: {why}"),
        )
    }
}

/// What must be reached: demanded as the lane's `REACH`, in a run of the registration part.
pub const REGISTRATION_REACH: &[&str] = &[
    "registration: the verdict, the register found in ONLINE",
    "registration: the verdict, the register found in OFFLINE",
    "registration: the verdict, the register found in GOING_ONLINE",
    "registration: the verdict, the register found in STOP_MODE",
    "registration: a glitch over, the register found in ONLINE",
    "registration: a glitch over, the register found in OFFLINE",
    "registration: a glitch over, the register found in GOING_ONLINE",
    "registration: a glitch over, the register found in STOP_MODE",
    "registration: the block lifted to ONLINE",
    "registration: the block lifted to GOING_ONLINE",
    "registration: the block lifted to STOP_MODE",
    "registration: the verdict over BLOCKED",
    "registration: the verdict over STOP_MODE",
    "registration: a request refused NODE_BLOCKED",
    "registration: a request refused REGISTER_DEREGISTERED",
    "registration: sells after a glitch",
    "registration: a neighbour of a register that is gone sells",
    "registration: a request refused over a stop the suspicion found",
    "registration: a held document asked about over a suspicion",
];

/// Print the part's counters, the modes not met too; gives the demanded ones at zero.
pub fn print_registration() -> Vec<&'static str> {
    let guard = super::STATS.lock().unwrap();
    let none = BTreeMap::new();
    let counts = guard.as_ref().map_or(&none, |s| &s.person);
    let of = |name: &str| counts.get(name).copied().unwrap_or(0);
    for what in ["the verdict", "a glitch over"] {
        for mode in MODES {
            let name = format!("registration: {what}, the register found in {mode}");
            eprintln!("TRACE   books {:>5}  {name}", of(&name));
        }
    }
    let mut not_reached = Vec::new();
    for name in REGISTRATION_REACH {
        if of(name) == 0 {
            not_reached.push(*name);
            eprintln!("TRACE   books     0  {name}   <-- ZERO: not reached in this run");
        }
    }
    not_reached
}
