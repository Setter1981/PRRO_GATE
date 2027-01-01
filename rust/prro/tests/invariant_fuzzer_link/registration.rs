//! The link lane's registration part: the tax service takes a register off its books, or says so by
//! mistake.
//!
//! Two events, at any step of a case ([`Step`]): [`Step::OffTheBooks`] — from then on EVERY call of
//! the register is answered `-13`; [`Step::Glitch`] — one to three answers are `-13`, then normal
//! again (a glitch nobody met is over after [`GLITCH_ROUNDS`] rounds, and none begins while a
//! suspicion stands: a wrong answer an hour after the first IS half of the verdict's rule).
//! [`Step::Ask`] is the person's button «check-registration»; the other half of the verdict is a
//! person's own press, `deregister` ([`Press::Deregister`], drawn by [`verdict_block`] and pressed
//! by the settle for a register struck off). The service's own registration check runs in these
//! cases (see `gateway`), and only in them. A quarter of them run with
//! `[offline] auto_enter_on_not_registered` on ([`Op::OfflineOnNotRegistered`]).
//!
//! **The model** ([`Books`]) is production's predicate, not its result. From each ANSWER the tax
//! service gave to the registration question — what it said, when by the lane's clock, who asked,
//! and how the register stood when it was asked (the ledger read by the lane's own words,
//! `link::Reading`) — it says the mode the register is in after it:
//!
//! | the answer | who asked | the mode after | production |
//! |---|---|---|---|
//! | `-13` | the service, or a person's `check-registration` | as it was | `registration_check::conclude_tx` |
//! | `-13`, the first standing one an hour ago or more | a person's `deregister` | `DEREGISTERED` | the same, `DEREGISTRATION_CONFIRM_GAP_SECS` |
//! | registered | anybody | as it was | `lift_tx` |
//! | no answer | anybody | as it was | `conclude_tx` |
//!
//! **The properties**, after every answer, every round and every step:
//! - D1 — the mode is the table's;
//! - D2 — while a suspicion stands nothing is sent for the register in any mode, the probe and the
//!   drain make no call at all (the codes' pass only asks about a request whose answer was lost),
//!   the rulings and the actions that let it go on or bring it online are refused; an `ONLINE`
//!   register's request is refused `NODE_BLOCKED`, or by one of the refusals given before the node is
//!   looked at where that one is true ([`BEFORE_THE_NODE`]) — with the config's option on it goes
//!   offline and sells instead, or one row says why not, once per suspicion and reason; an
//!   `OFFLINE` one sells as ever; a register on its way back does not stay `GOING_ONLINE` for a
//!   whole round — but with its session's END made (nothing may follow it in the session, and the
//!   session is not finished under a suspicion: such a register waits for the next word);
//! - D3 — while a suspicion stands no ONLINE document of the register is minted, in any mode
//!   (`stage_acquire`, Step 3a′; the entries before it), and from the first `-13` about a register
//!   off the books on, none of it is delivered;
//! - D4 — after the verdict its ledger is frozen, the gateway itself makes no wire call for it and
//!   nobody sends (a person's read-only action may ask), every request is refused
//!   `REGISTER_DEREGISTERED`, and no action but a read-only one goes through;
//! - D5 — a glitch never ends in the verdict, and the register sells again: at the end of the case
//!   every register not struck off sells one more receipt, whoever of its neighbours is gone;
//! - D6 — the verdict is a person's alone, and every press of `deregister` is answered as the
//!   lane's books say ([`Foreseen`]); a register struck off reaches it within [`VERDICT_ROUNDS`]
//!   rounds of the link up, whatever it rested in, and not before the service's own check was
//!   answered `-13` once more past the hour and left the register as it was;
//! - D7 — a document of a drain answered `-13` waits: its shift is as it was, and the register is
//!   `OFFLINE` after the same round (but for the session's END, which leaves `STOP_MODE`);
//! - D8 — a hold of an ordered offline ([`Press::HoldOffline`]) that was ordered while the suspicion
//!   stood goes with it at "registered"; one ordered before stays;
//! - D9 — a register that version 0.2.5 blocked for a suspicion ([`Step::ByOlderVersion`]) is let out
//!   at the start of this one, to where it belongs, and the suspicion stands.
//!
//! The lane's own properties stay in force; what they do not demand of a register is said at each
//! of them ([`Case::off_the_books`], [`Case::suspected`], [`Case::may_not_sell_unregistered`]).

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;

use super::super::link::{CallKind, Fate, LinkEvent, Reading, DEREGISTRATION, READ_ONLY_ACTION};
use super::person::{self, Fingerprint, Press};
use super::{gateway, Ans, Case, Down, Gaps, Kind, Op};
use crate::gateway::Said;

/// The gap before the verdict (`registration_check::DEREGISTRATION_CONFIRM_GAP_SECS`).
const HOUR: u64 = 3_600;
/// The lane's clock and SQLite's are read a moment apart: this near the hour either is right.
const SLACK: u64 = 3;
/// A glitch nobody met is over after so many rounds.
const GLITCH_ROUNDS: usize = 20;
/// D6: the check's own interval, an hour, one more question ten minutes later, and slack.
pub const VERDICT_ROUNDS: usize = 30 + 60 + 11 + 9;

/// The modes in which a register works offline.
const WORKS_OFFLINE: [&str; 2] = ["OFFLINE", "GOING_OFFLINE"];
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
const D2: &str = "D2 (under a suspicion nothing is sent, and the register works offline only)";
const D3: &str = "D3 (under a suspicion no online document is made, and none is delivered)";
const D4: &str = "D4 (a deregistered register is frozen)";
const D5: &str = "D5 (a glitch ends, and everybody else sells)";
const D6: &str = "D6 (the verdict is a person's, and a register off the books reaches it)";
const D7: &str = "D7 (a drained document answered -13 waits, and the register goes on offline)";
const D8: &str = "D8 (registered ends a hold ordered under the suspicion, and no other)";
const D9: &str = "D9 (a register blocked by 0.2.5 is let out at the start)";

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
    /// The gateway was version 0.2.5 when the suspicion came, and is updated now: a start over the
    /// ledger it left (nothing with no suspicion, or over a register that was not selling).
    ByOlderVersion {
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

/// The person's `deregister` — each of its answers — and a register that works offline under a
/// suspicion.
fn verdict_block(regs: usize) -> BoxedStrategy<Vec<Op>> {
    let hour = Op::Ticks(62);
    let block = move |reg: usize| {
        let over = press(reg, Press::Deregister);
        let ask = Op::Registration(Step::Ask { reg });
        let gone = Op::Registration(Step::OffTheBooks { reg });
        let glitch = Op::Registration(Step::Glitch {
            reg,
            answers: 1,
            questions: true,
        });
        let refused = Op::LinkDown(Down::Refused);
        let offline = press(reg, Press::GoOffline);
        let held = press(reg, Press::HoldOffline);
        let older = Op::Registration(Step::ByOlderVersion { reg });
        prop_oneof![
            // Not suspected.
            1 => Just(vec![over.clone()]),
            // Too early, then done; and again, over.
            2 => Just(vec![
                Op::LinkUp, gone.clone(), ask.clone(), over.clone(), hour.clone(), over.clone(),
                sale(reg), over.clone(),
            ]),
            // Cannot ask, then done.
            1 => Just(vec![
                Op::LinkUp, gone.clone(), ask.clone(), refused.clone(), hour.clone(), over.clone(),
                Op::LinkUp, over.clone(),
            ]),
            // Registered now.
            1 => Just(vec![
                Op::LinkUp, glitch.clone(), ask.clone(), refused.clone(), hour.clone(), Op::LinkUp,
                over.clone(), sale(reg),
            ]),
            // Sells offline under the suspicion, sent there by the person.
            2 => Just(vec![
                Op::LinkUp, Op::Ticks(3), gone.clone(), ask.clone(), sale(reg), offline.clone(),
                sale(reg), Op::Ticks(3), sale(reg), press(reg, Press::GoOnline), Op::Reboot,
                sale(reg),
            ]),
            1 => Just(vec![
                Op::LinkUp, Op::Ticks(3), glitch.clone(), ask.clone(), offline, sale(reg),
                Op::ZReport { reg }, Op::ShiftOpen { reg }, Op::Ticks(15), sale(reg),
            ]),
            // With a hold: ordered under the suspicion, and before it.
            1 => Just(vec![
                Op::LinkUp, Op::Ticks(3), glitch.clone(), ask.clone(), held.clone(), sale(reg),
                Op::Ticks(12), sale(reg),
            ]),
            1 => Just(vec![
                Op::LinkUp, Op::Ticks(3), held, sale(reg), glitch.clone(), ask.clone(),
                Op::Ticks(12), sale(reg),
            ]),
            // The suspicion came to version 0.2.5, online and offline.
            1 => any::<bool>().prop_map(move |sells_offline| {
                let mut ops = vec![Op::LinkUp, Op::Ticks(3)];
                if sells_offline {
                    ops.extend([press(reg, Press::GoOffline), sale(reg)]);
                }
                ops.extend([glitch.clone(), ask.clone(), older.clone(), sale(reg), Op::Ticks(2)]);
                ops
            }),
        ]
    };
    (0..regs).prop_flat_map(block).boxed()
}

/// The start option of a case ([`Op::OfflineOnNotRegistered`]).
pub fn goes_offline_by_itself(ops: &[Op]) -> bool {
    ops.contains(&Op::OfflineOnNotRegistered)
}

/// A case of the lane with one or two events in it, then maybe the person's verdict and the
/// config's option (drawn after them). The person tells no lies here: over a question
/// answered `-13` a wrong "not accepted" is stored unproven (`NOT_ACCEPTED_RULING_UNPROVEN`), and
/// what follows is the person's doing.
pub fn case(regs: usize) -> impl Strategy<Value = Vec<Op>> {
    let blocks = proptest::collection::vec((any::<prop::sample::Index>(), block(regs)), 1..=2);
    let verdict =
        proptest::collection::vec((any::<prop::sample::Index>(), verdict_block(regs)), 0..=1);
    let option = prop_oneof![3 => Just(false), 1 => Just(true)];
    (super::case(regs), blocks, verdict, option).prop_map(|(mut base, blocks, verdict, option)| {
        for op in &mut base {
            if let Op::Person {
                press: Press::Rule { truthful } | Press::DeliverRest { truthful },
                ..
            } = op
            {
                *truthful = true;
            }
        }
        let ops = person::with_the_person(base, (None, blocks));
        let mut ops = person::with_the_person(ops, (None, verdict));
        if option {
            ops.insert(0, Op::OfflineOnNotRegistered);
        }
        ops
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
    /// The service's own check was answered `-13` again, an hour or more after the first one.
    asked_past_the_hour: bool,
    /// The settle's person has pressed `deregister` too early.
    pressed_early: bool,
    /// The verdict, and the ledger as it left it.
    frozen: Option<Fingerprint>,
    /// The documents delivered before the first `-13` answer about a register off the books.
    delivered: Option<BTreeSet<String>>,
    /// Every online document of the register when the standing suspicion began.
    minted: Option<BTreeSet<String>>,
    /// A shift of it was in manual reconciliation at the last look.
    in_manual: bool,
    /// The hold a person ordered, standing at the last look: was a suspicion standing then?
    hold_under_a_suspicion: Option<bool>,
    /// The audit's end when the standing suspicion was first seen.
    rows_before: i64,
}

/// What the lane's books say a press of `deregister` is answered, taken before it (D6).
#[derive(Debug, Clone)]
pub struct Foreseen {
    /// Refused by one of these, and the tax service not asked; empty — it is asked, and its answer
    /// decides.
    refused: Vec<&'static str>,
    /// This near the hour it may be asked or not.
    either: bool,
    /// The wire calls and the answers so far.
    calls: usize,
    readings: usize,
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
    shift_state: String,
    /// A delivery nobody has resolved rests.
    unresolved: bool,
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
    // The same, `shift_release::release_after_ruling`: its question is asked in every selling mode,
    // and the tax service does not answer it.
    Told {
        code: "SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE",
        commands: &["Z_REPORT"],
        holds: |s| {
            s.in_manual_reconciliation && s.senior && ["ONLINE", "GOING_ONLINE"].contains(&&*s.mode)
        },
        over_the_verdict: false,
        counter: "registration: a senior cashier's Z whose release could not be asked about",
    },
];

/// The entry of [`BEFORE_THE_NODE`] by which `said` is the true answer to the request.
fn told_before_the_node(said: &str, stood: &Stood) -> Option<&'static Told> {
    (BEFORE_THE_NODE.iter())
        .find(|t| t.code == said && t.commands.contains(&stood.command) && (t.holds)(stood))
}

/// Is `said` the cash floor's refusal of a request that takes cash out of the drawer? (P4's
/// admission too: a register stopped over a refused document.)
pub(super) fn is_the_cash_floors(command: &str, said: &str) -> bool {
    (BEFORE_THE_NODE.iter())
        .any(|t| said == "CASH_INSUFFICIENT" && t.code == said && t.commands.contains(&command))
}

/// A sale is never told of an empty drawer, and nothing but the drawer is the cash floor's.
#[test]
fn the_cash_floor_speaks_to_a_request_for_cash_and_to_no_sale() {
    let asked = ["SELL", "RETURN", "SERVICE_IN", "SERVICE_OUT", "Z_REPORT"];
    let told: Vec<&str> = (asked.into_iter())
        .filter(|command| is_the_cash_floors(command, "CASH_INSUFFICIENT"))
        .collect();
    assert_eq!(told, ["RETURN", "SERVICE_OUT"]);
    for said in ["NODE_STOP_MODE", "NO_OPEN_SHIFT", "Z_QUIESCENCE_PENDING"] {
        assert!(!is_the_cash_floors("RETURN", said), "{said}");
        assert!(!is_the_cash_floors("Z_REPORT", said), "{said}");
    }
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
    let not_asked = "SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE";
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
        (not_asked, in_mode("ONLINE"), true),
        (not_asked, in_mode("BLOCKED"), false),
        (not_asked, manual("Z_REPORT", false), false),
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
    /// The config's `auto_enter_on_not_registered`.
    goes_offline: bool,
}

impl Books {
    pub fn of(regs: usize, ops: &[Op]) -> Option<Books> {
        ops.iter()
            .any(|op| matches!(op, Op::Registration(_)))
            .then_some(Books {
                regs: (0..regs).map(|_| Book::default()).collect(),
                kills: 0,
                goes_offline: goes_offline_by_itself(ops),
            })
    }
}

/// The mode after `r` by the table. `None`: this near the hour both are right.
fn after_the_answer(r: &Reading, book: &Book) -> Option<&'static str> {
    let as_it_was = MODES
        .iter()
        .find(|m| **m == r.before.mode)
        .copied()
        .unwrap_or("DEREGISTERED");
    let of_a_verdict = !r.registered && r.phase == DEREGISTRATION;
    match book.suspected_since.map_or(0, |since| r.at_secs - since) {
        g if of_a_verdict && g >= HOUR + SLACK => Some("DEREGISTERED"),
        g if of_a_verdict && g + SLACK > HOUR => None,
        _ => Some(as_it_was),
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

    /// Which registers a suspicion stands over (no verdict yet), one entry per register.
    pub(super) fn suspected_ones(&self) -> Vec<bool> {
        let books = self.books.iter().flat_map(|b| &b.regs);
        books
            .map(|b| b.suspected_since.is_some() && b.frozen.is_none())
            .collect()
    }

    /// The last fresh request found its register deregistered, or suspected in a mode it does not
    /// work offline in: P4 demands no sale of it.
    pub(super) fn may_not_sell_unregistered(&self, reg: usize) -> bool {
        self.book(reg).is_some_and(|b| b.frozen.is_some())
            || (self.suspected(reg) && !WORKS_OFFLINE.contains(&&*self.stood.mode))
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

    /// WORKING, or — a register off the books — over. An `ONLINE` register mints nothing until the
    /// next answer about its registration: not WORKING yet.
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
            Step::ByOlderVersion { reg } => {
                if let Some(mode) = self.sells_under_a_suspicion(reg).await {
                    self.d9_after_the_older_version(reg, &mode).await;
                }
            }
        }
    }

    /// The mode of a register that sells under a suspicion which found it selling.
    async fn sells_under_a_suspicion(&self, reg: usize) -> Option<String> {
        let fn_id = self.fn_of(reg);
        let mode = gateway::node_mode(self.lane.db(), &fn_id).await;
        let found: Option<String> = sqlx::query_scalar(
            "SELECT event_type FROM audit_log WHERE entity_id = ? \
               AND event_type LIKE 'REGISTRATION_NOT_CONFIRMED%' ORDER BY audit_id DESC LIMIT 1",
        )
        .bind(&fn_id)
        .fetch_optional(self.lane.db())
        .await
        .unwrap();
        let sold = found.as_deref() == Some("REGISTRATION_NOT_CONFIRMED");
        let sells = ["ONLINE", "OFFLINE"].contains(&&*mode);
        (self.suspected_ones()[reg] && sold && sells).then_some(mode)
    }

    /// D9 — what version 0.2.5 did at the first `-13` of a register that sells: `BLOCKED`, under
    /// the suspicion's own row. The start lets it out: online with no offline session, to the way
    /// back with one, to the stop over a delivery nobody has resolved.
    async fn d9_after_the_older_version(&mut self, reg: usize, mode: &str) {
        let fn_id = self.fn_of(reg);
        let pool = self.lane.db().clone();
        self.stood_before(reg, "SELL", gateway::CASH_SALE).await;
        let belongs = if self.stood.unresolved {
            "STOP_MODE"
        } else if super::live_sessions(&pool, &fn_id).await > 0 {
            "GOING_ONLINE"
        } else {
            "ONLINE"
        };
        for (sql, rows) in [
            (
                "UPDATE node_state SET mode = 'BLOCKED' WHERE fiscal_number = ?",
                1,
            ),
            (
                "UPDATE audit_log SET event_payload_json = \
                     json_set(event_payload_json, '$.mode_after', 'BLOCKED') \
                 WHERE audit_id = (SELECT MAX(audit_id) FROM audit_log \
                                   WHERE entity_id = ? \
                                     AND event_type = 'REGISTRATION_NOT_CONFIRMED')",
                1,
            ),
        ] {
            let done = sqlx::query(sql).bind(&fn_id).execute(&pool).await.unwrap();
            assert_eq!(
                done.rows_affected(),
                rows,
                "LANE BUG: 0.2.5's ledger: {sql}"
            );
        }
        drop(pool);
        let mark = self.audit_max().await;
        self.lane.reboot().await;
        let let_out: Option<String> = sqlx::query_scalar(
            "SELECT json_extract(event_payload_json, '$.mode_after') FROM audit_log \
             WHERE audit_id > ? AND entity_id = ? \
               AND event_type = 'REGISTRATION_BLOCK_OF_OLDER_VERSION_LIFTED'",
        )
        .bind(mark)
        .bind(&fn_id)
        .fetch_optional(self.lane.db())
        .await
        .unwrap();
        let now = gateway::node_mode(self.lane.db(), &fn_id).await;
        self.note(format!(
            "r{reg}: blocked by 0.2.5 in {mode}; the start let it out to {let_out:?}, now {now}"
        ));
        if let_out.as_deref() != Some(belongs) || now == "BLOCKED" {
            self.fail(
                D9,
                format!("r{reg}: found in {mode}, belongs in {belongs}; let out to {let_out:?}, now {now}"),
            );
        }
        self.person.count(format!(
            "registration: blocked by 0.2.5 in {mode}, let out at the start"
        ));
    }

    /// D8 — a person has ordered a hold.
    pub(super) fn a_hold_is_ordered(&mut self, reg: usize) {
        let suspected = self.suspected(reg);
        if self.books.is_some() {
            self.book_mut(reg).hold_under_a_suspicion = Some(suspected);
        }
    }

    async fn hold_stands(&self, fn_id: &str) -> bool {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM gateway_meta WHERE key = ?)")
            .bind(format!("offline.hold.{fn_id}"))
            .fetch_one(self.lane.db())
            .await
            .unwrap()
    }

    /// D8 — "registered" has ended a suspicion, and a person's hold was there (`under` — ordered
    /// under that suspicion).
    async fn d8_the_hold(&mut self, reg: usize, under: bool) {
        let fn_id = self.fn_of(reg);
        let stands = self.hold_stands(&fn_id).await;
        // Why the last hold of the register was removed: it may have ended by itself meanwhile.
        let why: Option<String> = sqlx::query_scalar(
            "SELECT json_extract(event_payload_json, '$.why') FROM audit_log \
             WHERE entity_id = ? AND event_type = 'OFFLINE_HOLD_REMOVED' AND audit_id > ? \
             ORDER BY audit_id DESC LIMIT 1",
        )
        .bind(&fn_id)
        .bind(self.book(reg).expect("the registration part").rows_before)
        .fetch_optional(self.lane.db())
        .await
        .unwrap();
        let by_the_answer = why.as_deref() == Some("REGISTRATION_CONFIRMED");
        let as_ordered = if under {
            !stands
        } else {
            !by_the_answer && (stands || why.is_some())
        };
        if !as_ordered {
            self.fail(
                D8,
                format!(
                    "r{reg}: ordered under the suspicion: {under}; the hold stands: {stands}, \
                     removed: {why:?}"
                ),
            );
        }
        if by_the_answer {
            self.person
                .count("registration: a hold ordered under a suspicion ends with it");
        } else if stands {
            self.person
                .count("registration: a hold ordered before a suspicion outlives it");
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
            self.a_refused_send(&fn_id, hash, events, alive).await;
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
            let in_manual = self.in_manual(&fn_id).await;
            self.book_mut(reg).in_manual = in_manual;
            if !self.hold_stands(&fn_id).await {
                self.book_mut(reg).hold_under_a_suspicion = None;
            }
            let over = self.book(reg).is_some_and(|b| b.frozen.is_some());
            if over != (mode == "DEREGISTERED") {
                self.fail(
                    D4,
                    format!("r{reg}: over by a person's verdict: {over}; the node says {mode}"),
                );
            }
        }
    }

    async fn in_manual(&self, fn_id: &str) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM shifts WHERE fiscal_number = ? \
                            AND state = 'REQUIRES_MANUAL_RECONCILIATION')",
        )
        .bind(fn_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap()
    }

    /// Which registers are on their way back under a suspicion now, one entry per register.
    pub(super) async fn returning_under_a_suspicion(&self) -> Vec<bool> {
        let mut returning = self.suspected_ones();
        for (reg, it) in returning.iter_mut().enumerate() {
            let mode = gateway::node_mode(self.lane.db(), &self.fn_of(reg)).await;
            *it = *it && mode == "GOING_ONLINE";
        }
        returning
    }

    /// D2 — a round was run whole over a register that was on its way back under a suspicion at its
    /// beginning (`returning`, [`Case::returning_under_a_suspicion`] before it), and the suspicion
    /// still stands: the drain's pass has put it `OFFLINE` again, its session `OPEN`
    /// (`drain_interrupt`, cause `not_registered`). Not where the session's END exists
    /// (an online document: it names no session, and its number is above its BEGIN's), a shift waits
    /// for a person, or no session is alive. (The held pass comes after the drain's: a document it
    /// settles sends an `OFFLINE` register on its way back, until the next round's drain.)
    pub(super) async fn d2_a_round_leaves_none_returning(&mut self, returning: &[bool]) {
        let now = self.suspected_ones();
        for reg in (0..now.len()).filter(|&reg| returning[reg] && now[reg]) {
            let fn_id = self.fn_of(reg);
            let returning: Option<String> = sqlx::query_scalar(
                "SELECT s.state FROM node_state n \
                 JOIN offline_sessions s ON s.fiscal_number = n.fiscal_number \
                                        AND s.state IN ('OPEN', 'DRAINING') \
                 WHERE n.fiscal_number = ? AND n.mode = 'GOING_ONLINE' \
                   AND NOT EXISTS (SELECT 1 FROM fiscal_documents d \
                                   WHERE d.fiscal_number = s.fiscal_number \
                                     AND d.doc_type = 'OFFLINE_SESSION_END' \
                                     AND d.lnd > (SELECT MIN(b.lnd) FROM fiscal_documents b \
                                                  WHERE b.offline_session_id = \
                                                        s.offline_session_id))",
            )
            .bind(&fn_id)
            .fetch_optional(self.lane.db())
            .await
            .unwrap();
            if let Some(session) = returning.filter(|_| !self.book(reg).unwrap().in_manual) {
                self.fail(
                    D2,
                    format!(
                        "r{reg}: still GOING_ONLINE a whole round into a suspicion, its session \
                         {session}: it can neither sell nor deliver"
                    ),
                );
            }
        }
    }

    /// A send refused `-13`: of a drain (D7), or of a request (then the request alone is refused).
    /// `events` — the calls of the look; `alive` — no death in it.
    async fn a_refused_send(
        &mut self,
        fn_id: &str,
        hash: Option<[u8; 32]>,
        events: &[LinkEvent],
        alive: bool,
    ) {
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
            if of_a_session || doc_type == "OFFLINE_SESSION_END" {
                "a drain"
            } else {
                "a request"
            }
        ));
        let answered = (events.iter())
            .find(|e| e.kind == CallKind::Send && e.hash == hash && e.fate == Fate::Served);
        if let Some(answered) =
            answered.filter(|_| of_a_session && doc_type != "OFFLINE_SESSION_END")
        {
            self.d7_a_drained_one(fn_id, &doc_type, answered.phase, alive)
                .await;
        }
    }

    /// D7 — a document of an offline session was answered `-13` in `phase`.
    async fn d7_a_drained_one(&mut self, fn_id: &str, doc_type: &str, phase: &str, alive: bool) {
        let reg = (self.lane.registers.iter())
            .position(|r| r.fn_id == fn_id)
            .expect("a register of the lane");
        let (was_in_manual, struck) =
            (self.book(reg)).map_or((false, false), |b| (b.in_manual, b.struck));
        if !was_in_manual && self.in_manual(fn_id).await {
            self.fail(
                D7,
                format!("r{reg}: a shift went to a person over a {doc_type} answered -13"),
            );
        }
        // A glitch may be over by the held pass of the same round, which then goes on with the hold.
        if struck && alive && matches!(phase, "probe" | "drain") {
            let mode = gateway::node_mode(self.lane.db(), fn_id).await;
            if mode != "OFFLINE" {
                self.fail(
                    D7,
                    format!("r{reg}: {mode} after a {doc_type} answered -13 ({phase})"),
                );
            }
            self.person
                .count("registration: OFFLINE again over a drained document answered -13");
        }
    }

    /// D2, D4 — the wire calls made for a register suspected or deregistered when the look began,
    /// or after the last answer of the look made it so. Over a suspicion, in any mode, nobody
    /// sends; the probe and the drain do not even ask, nor do a request and the codes' pass (but a
    /// senior cashier's Z about the release of its shift, and both of them about the register's own
    /// code request whose answer was lost: `settle_before_document`, `clear_ambiguity`); a person's
    /// action, the held resolver and the convergence may ask. After the verdict only a person's
    /// read-only action asks ([`READ_ONLY_ACTION`]): the gateway itself calls nobody.
    fn d2_d4_wire_calls(&mut self, reg: usize, its: &[&LinkEvent], mine: &[&Reading]) {
        let asks = |e: &LinkEvent| {
            matches!(
                e.kind,
                CallKind::Status | CallKind::LastChk | CallKind::Info
            )
        };
        let only_reads = |e: &LinkEvent| e.phase == READ_ONLY_ACTION && asks(e);
        let about_the_held = |e: &LinkEvent| e.phase == "held" && e.kind == CallKind::LastChk;
        let of_its_codes = self.may_ask_about_its_codes(reg);
        // Of the release of a shift, or of the register's own code request.
        let may_ask = |e: &LinkEvent| {
            e.kind == CallKind::LastChk && (e.phase == "pos:Z_REPORT" || of_its_codes)
        };
        let passes_it_by = |e: &&&LinkEvent| {
            matches!(e.phase, "probe" | "drain")
                || ((e.phase == "codes" || e.phase.starts_with("pos:")) && !may_ask(e))
        };
        let book = self.book(reg).expect("the registration part");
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
            if let Some(e) = its.iter().find(passes_it_by) {
                self.fail(
                    D2,
                    format!(
                        "r{reg}: a wire call of a loop that passes a suspected register by: {e:?}"
                    ),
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
        self.note(format!(
            "r{reg}: asked about its registration ({}): {}; {:?} -> {want:?}, the node {mode}",
            r.phase,
            if r.registered { "registered" } else { "-13" },
            r.before,
        ));
        let over = mode == "DEREGISTERED";
        if let Some(want) = want {
            // Another answer, or a start, may have come after it.
            let judged = last && (alive || want == "DEREGISTERED");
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
            let suspected = self.book(reg).filter(|b| b.suspected_since.is_some());
            if let Some(under) = suspected.and_then(|b| b.hold_under_a_suspicion) {
                self.d8_the_hold(reg, under).await;
            }
            let book = self.book_mut(reg);
            let was_suspected = book.suspected_since.take().is_some();
            book.asked_past_the_hour = false;
            book.minted = None;
            let found = book.found();
            if was_suspected {
                self.person.count(format!(
                    "registration: a glitch over, the register found in {found}"
                ));
                self.person.count(format!(
                    "registration: a suspicion over in {}",
                    r.before.mode
                ));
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
            let minted = self.minted_online(&fn_id).await;
            let rows = self.audit_max().await;
            let book = self.book_mut(reg);
            book.minted = Some(minted);
            book.rows_before = rows;
        }
        let book = self.book_mut(reg);
        let since = *book.suspected_since.get_or_insert(r.at_secs);
        if r.phase == "registration" && r.at_secs - since >= HOUR + SLACK {
            book.asked_past_the_hour = true;
            self.person
                .count("registration: a -13 of the check past the hour, no verdict");
        }
        if struck && self.book(reg).is_some_and(|b| b.delivered.is_none()) {
            let delivered = self.delivered(&fn_id).await;
            self.book_mut(reg).delivered = Some(delivered);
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

    /// The documents of the register that the tax service took, by its own ledger.
    async fn delivered(&self, fn_id: &str) -> BTreeSet<String> {
        (gateway::ledger(self.lane.db(), fn_id).await)
            .into_iter()
            .filter(|d| matches!(d.state.as_str(), "SENT" | "KVT1" | "KVT2" | "ACK"))
            .map(|d| d.document_id)
            .collect()
    }

    /// Every document of the register made for no offline session, whatever became of it.
    async fn minted_online(&self, fn_id: &str) -> BTreeSet<String> {
        sqlx::query_scalar(
            "SELECT lower(hex(document_id)) || ' ' || doc_type FROM fiscal_documents \
             WHERE fiscal_number = ? AND offline_session_id IS NULL",
        )
        .bind(fn_id)
        .fetch_all(self.lane.db())
        .await
        .unwrap()
        .into_iter()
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
                let now = self.minted_online(&fn_id).await;
                if let Some(new) = now.difference(before).next() {
                    self.fail(
                        D3,
                        format!("r{reg}: {new} minted online while a suspicion stands"),
                    );
                }
            }
            if let Some(before) = &book.delivered {
                let now = self.delivered(&fn_id).await;
                if let Some(new) = now.difference(before).next() {
                    let doc = (gateway::ledger(self.lane.db(), &fn_id).await)
                        .into_iter()
                        .find(|d| &d.document_id == new);
                    self.fail(
                        D3,
                        format!("r{reg}: delivered after the first -13: {doc:?}"),
                    );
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

    /// D2, D3, D4 — a new, well-formed request of a register that is suspected or over, by the mode
    /// it found ([`Stood`]). A process that died in the step answers nothing.
    pub(super) async fn d2_d4_the_request(&mut self, reg: usize, ans: &Ans) {
        let died = self
            .books
            .as_ref()
            .is_some_and(|b| b.kills != self.lane.kills);
        let (over, suspected) = self.book(reg).map_or((false, false), |b| {
            (b.frozen.is_some(), b.suspected_since.is_some())
        });
        // An offline document the key did not sign: taken as it should be, and S1's.
        let suspected = suspected && self.nobody_signed_it != Some(super::signing::OFFLINE);
        if over {
            self.refused_by_name(reg, ans, D4, "REGISTER_DEREGISTERED");
        } else if suspected && !(died && *ans == Ans::NoAnswer) {
            match self.stood.mode.as_str() {
                "ONLINE" => self.an_online_one_asks(reg, ans).await,
                mode if WORKS_OFFLINE.contains(&mode) => self.an_offline_one_asks(reg, ans).await,
                _ => self.a_stopped_one_asks(reg, ans),
            }
        }
    }

    /// Refused with `code`, or — before the node is looked at — as [`BEFORE_THE_NODE`] admits.
    fn refused_by_name(&mut self, reg: usize, ans: &Ans, property: &'static str, code: &str) {
        let told = match ans {
            Ans::Refused(said) => told_before_the_node(said, &self.stood),
            _ => None,
        };
        match told.filter(|t| property == D2 || t.over_the_verdict) {
            _ if matches!(ans, Ans::Refused(said) if said == code) => self
                .person
                .count(format!("registration: a request refused {code}")),
            Some(t) => (self.person).count(format!("{} ({})", t.counter, &property[..2])),
            None => self.fail(
                property,
                format!(
                    "r{reg}: a request answered {ans:?}, not refused {code}; it found {:?}",
                    self.stood
                ),
            ),
        }
    }

    /// An `ONLINE` register under a suspicion: refused; with the config's option on it goes offline
    /// for the request where it may work offline (its shift `OPENED`, codes enough, no delivery
    /// unresolved; the month's hours are never spent in a case).
    async fn an_online_one_asks(&mut self, reg: usize, ans: &Ans) {
        let goes_offline = self.books.as_ref().is_some_and(|b| b.goes_offline);
        let mode = gateway::node_mode(self.lane.db(), &self.fn_of(reg)).await;
        if goes_offline && mode == "OFFLINE" {
            self.person
                .count("registration: went offline by itself on a suspicion");
            // From here the request is an offline register's: a shift opened twice is refused so.
            self.an_offline_one_asks(reg, ans).await;
        } else {
            self.an_online_one_is_refused(reg, ans, goes_offline).await;
        }
    }

    async fn an_online_one_is_refused(&mut self, reg: usize, ans: &Ans, goes_offline: bool) {
        let may = goes_offline
            && self.stood.command != "SHIFT_OPEN"
            && self.stood.shift_state == "OPENED"
            && !self.stood.unresolved;
        let refused = matches!(ans, Ans::Refused(said) if said == "NODE_BLOCKED");
        if may && refused && !self.the_pool_is_short(reg, "DPS_UNREACHABLE").await {
            self.fail(
                D2,
                format!(
                    "r{reg}: auto_enter_on_not_registered is on and the register, which may work \
                     offline, refuses {ans:?}; it found {:?}",
                    self.stood
                ),
            );
        }
        if goes_offline && refused {
            self.not_entered_is_told_once(reg, ans).await;
        }
        self.refused_by_name(reg, ans, D2, "NODE_BLOCKED");
    }

    /// D2 — the option is on and the register could not go offline: one row says why, once per
    /// suspicion and reason.
    async fn not_entered_is_told_once(&mut self, reg: usize, ans: &Ans) {
        let told: Vec<(String, i64)> = sqlx::query_as(
            "SELECT COALESCE(json_extract(event_payload_json, '$.why'), '?'), COUNT(*) \
             FROM audit_log \
             WHERE entity_id = ? AND audit_id > ? \
               AND event_type = 'AUTO_GO_OFFLINE_NOT_ENTERED' \
               AND json_extract(event_payload_json, '$.trigger') = 'REGISTRATION_NOT_CONFIRMED' \
             GROUP BY 1",
        )
        .bind(self.fn_of(reg))
        .bind(self.book(reg).expect("the registration part").rows_before)
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        if told.is_empty() || told.iter().any(|(_, rows)| *rows != 1) {
            self.fail(
                D2,
                format!(
                    "r{reg}: auto_enter_on_not_registered is on, a request answered {ans:?}, and \
                     why it did not go offline is told {told:?} (once per reason); it found {:?}",
                    self.stood
                ),
            );
        }
        self.person
            .count("registration: could not go offline by itself on a suspicion");
    }

    /// An `OFFLINE` register works as if nothing were suspected: its receipts are issued offline
    /// (but for the product's own refusals), and nothing is refused for the suspicion.
    async fn an_offline_one_asks(&mut self, reg: usize, ans: &Ans) {
        let receipt = !matches!(
            self.stood.command,
            "SHIFT_OPEN" | "SHIFT_CLOSE" | "Z_REPORT"
        );
        let shift_at_work = matches!(
            self.stood.shift_state.as_str(),
            "OPENED" | "OPENED_LOCAL_PENDING_DRAIN"
        );
        let excused = match ans {
            Ans::Done { offline, .. } => *offline,
            Ans::Refused(said) if said == "NODE_BLOCKED" => false,
            Ans::Refused(said) => {
                !(receipt && shift_at_work)
                    || told_before_the_node(said, &self.stood).is_some()
                    || self.the_pool_is_short(reg, said).await
            }
            Ans::NoAnswer => !receipt,
        };
        if !excused {
            self.fail(
                D2,
                format!(
                    "r{reg}: an offline register's request is answered {ans:?} under a suspicion; \
                     it found {:?}",
                    self.stood
                ),
            );
        }
        self.person.count(match ans {
            Ans::Done { .. } => "registration: served offline under a suspicion",
            _ => "registration: an offline register's own refusal under a suspicion",
        });
    }

    /// Any other mode under a suspicion (a stop, the way back, a block): the mode's own refusal.
    fn a_stopped_one_asks(&mut self, reg: usize, ans: &Ans) {
        match ans {
            Ans::Refused(_) => self
                .person
                .count("registration: a request refused over a stop the suspicion found"),
            Ans::NoAnswer => {}
            Ans::Done { .. } => self.fail(
                D3,
                format!(
                    "r{reg}: a request answered {ans:?} while a suspicion stands; it found {:?}",
                    self.stood
                ),
            ),
        }
    }

    /// What a fresh request finds in the register's own ledger ([`BEFORE_THE_NODE`]).
    pub(super) async fn stood_before(&mut self, reg: usize, command: &'static str, payload: &str) {
        if self.books.is_none() {
            self.stood = Stood::default();
        } else {
            let fn_id = self.fn_of(reg);
            let pool = self.lane.db();
            let (mode, shift_state, has_shift, unresolved): (String, String, bool, bool) =
                sqlx::query_as(
                    "SELECT mode, shift_state, current_shift_id IS NOT NULL, \
                        EXISTS (SELECT 1 FROM delivery_reservation r \
                                WHERE r.fiscal_number = n.fiscal_number \
                                  AND (r.state IN ('RESERVED_NOT_STARTED', 'CALL_STARTED') \
                                       OR (r.state = 'OUTCOME_OBSERVED' \
                                           AND r.apply_state = 'PENDING_APPLY'))) \
                     FROM node_state n WHERE fiscal_number = ?",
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
                shift_state,
                unresolved,
            };
        }
    }

    /// D2, D4 — what an action may do to a register that is suspected or deregistered.
    /// `reads` — the action writes nothing.
    pub(super) fn d2_d4_the_press(&mut self, reg: usize, name: &str, reads: bool, said: Said) {
        let lets_go_on = name.starts_with("ruling ")
            || matches!(
                name,
                "retry-delivery" | "resume-delivery" | "reset-stop-mode" | "go-online"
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

    /// What a press of `deregister` on `reg` must be answered, by the lane's own books.
    pub(super) fn before_a_verdict(&self, reg: usize) -> Foreseen {
        let book = self.book(reg).expect("the registration part");
        let now = self.lane.link.now_secs();
        let gap = book.suspected_since.map(|since| now - since);
        let refused = match (&book.frozen, gap) {
            (Some(_), _) => vec!["REGISTER_DEREGISTERED"],
            (None, None) => vec!["DEREGISTRATION_NOT_SUSPECTED"],
            (None, Some(g)) if g + SLACK <= HOUR => vec!["DEREGISTRATION_TOO_EARLY"],
            (None, Some(_)) => vec![],
        };
        Foreseen {
            refused,
            either: book.frozen.is_none()
                && gap.is_some_and(|g| g + SLACK > HOUR && g < HOUR + SLACK),
            calls: self.lane.link.events_so_far(),
            readings: self.lane.link.readings_so_far().0,
        }
    }

    /// D6 — the press is answered as foreseen: refused by name with nothing asked, or by the tax
    /// service's word given at this very press.
    pub(super) fn d6_the_verdict_is_a_persons(&mut self, reg: usize, was: Foreseen, said: Said) {
        let calls = self.lane.link.events_after(was.calls);
        let (readings, last) = self.lane.link.readings_so_far();
        let answer = last.filter(|_| readings > was.readings);
        let (must, done) = match (was.refused.first(), &answer) {
            (Some(code), None) if calls.is_empty() => (*code, false),
            (Some(_), _) => ("no wire call", false),
            (None, Some(r)) if r.registered => ("REGISTER_IS_REGISTERED", false),
            (None, Some(_)) => ("done", true),
            (None, None) => ("DEREGISTRATION_CHECK_UNAVAILABLE", false),
        };
        let report = &self.person.last_report;
        // As the action's refusal and the deregistered register's name the code.
        let named = |ends: char| report.contains(&format!("{must}{ends}"));
        let as_foreseen = match said {
            Said::Done => done,
            _ => !done && (named(')') || named(':')),
        };
        if !as_foreseen && !was.either {
            self.fail(
                D6,
                format!("r{reg}: deregister answered {said:?} ({report}), not {must}; the calls: {calls:?}"),
            );
        }
        self.person
            .count(format!("registration: deregister answered {must}"));
    }

    /// The settle's person at a register struck off: `deregister` once too early, and again when the
    /// service's own check has been answered `-13` past the hour — and has concluded nothing (D6).
    pub(super) async fn a_person_ends_the_struck_off(&mut self, gaps: &[Gaps]) {
        for reg in 0..self.books.as_ref().map_or(0, |b| b.regs.len()) {
            let now = self.lane.link.now_secs();
            let book = self.book_mut(reg);
            let young = book.suspected_since.is_none_or(|s| now - s + SLACK <= HOUR);
            let early = young && !book.pressed_early;
            if book.struck && book.frozen.is_none() && (early || book.asked_past_the_hour) {
                book.pressed_early |= early;
                self.person_presses(reg, Press::Deregister).await;
                self.after_step(gaps).await;
            }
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
            self.d2_d4_the_request(reg, &ans).await;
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

    /// The Critical row P6 admits: the verdict's, once there is one.
    pub(super) fn registration_admits_row(&self, event: &str) -> bool {
        let mut regs = self.books.iter().flat_map(|b| &b.regs);
        event == "REGISTER_DEREGISTERED" && regs.any(|b| b.frozen.is_some())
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
    "registration: a suspicion over in ONLINE",
    "registration: a suspicion over in OFFLINE",
    "registration: a suspicion over in STOP_MODE",
    "registration: the verdict over ONLINE",
    "registration: the verdict over OFFLINE",
    "registration: the verdict over STOP_MODE",
    "registration: a -13 of the check past the hour, no verdict",
    "registration: deregister answered DEREGISTRATION_NOT_SUSPECTED",
    "registration: deregister answered DEREGISTRATION_TOO_EARLY",
    "registration: deregister answered DEREGISTRATION_CHECK_UNAVAILABLE",
    "registration: deregister answered REGISTER_IS_REGISTERED",
    "registration: deregister answered REGISTER_DEREGISTERED",
    "registration: deregister answered done",
    "registration: served offline under a suspicion",
    "registration: went offline by itself on a suspicion",
    "registration: could not go offline by itself on a suspicion",
    "registration: OFFLINE again over a drained document answered -13",
    "registration: a register on its way back put OFFLINE by a suspicion",
    "registration: a hold ordered under a suspicion ends with it",
    "registration: a hold ordered before a suspicion outlives it",
    "registration: blocked by 0.2.5 in ONLINE, let out at the start",
    "registration: blocked by 0.2.5 in OFFLINE, let out at the start",
    "registration: go-online refused",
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
