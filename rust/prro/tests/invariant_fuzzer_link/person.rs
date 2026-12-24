//! The support person in the link lane (bd `PRRO_GATE-1v1`, step 4): the buttons as generated
//! steps ([`Op::Person`]), the properties P7, P8 and P9, the ONE table of remedies
//! ([`REMEDIES`]) and the counters of what was pressed.
//!
//! **The presses** ([`Press`]) — `reset-stop-mode`, `recheck-tip`, `check-held`,
//! `retry-delivery`, `resume-delivery`, `go-offline`, `go-online`, `adopt-register`,
//! `check-before-deregistration` and four rulings of `resolve-operator-pending` (the fourth, "not
//! accepted — deliver the rest", in blocks of its own: [`rest_block`]), at any point of a case,
//! always through the service's ONE action runner ([`gateway::Lane::press`]). Not generated:
//! `request-offline-codes`, and the `mac-reseed` ruling — pressed only as the remedy of
//! [`Cause::ChainRefused`]. Most presses are "sensible"
//! ([`Case::sensible`]: the buttons whose precondition the lane sees met), a smaller share out of
//! place, a small share ([`UNTRUTHFUL_WEIGHT`]) rulings that say the opposite of the truth. A
//! ruling is truthful when it says what the simulated server holds: `accepted` with the server's
//! own id when it holds the document, else `not-accepted` (an online document) /
//! `not-accepted-offline` or `not-accepted-offline-deliver-rest` (an offline one).
//!
//! **Untruthful rulings** (`PRRO_GATE-tidi`: decided, not built) fail nothing by themselves: a
//! register whose untruthful ruling the gateway STORED leaves P2–P6 and P9 from that step on (P3,
//! P4 and P6 too: an answer, a refusal or a Critical row over a ledger a person bent to a lie is
//! no statement about the gateway); P1, P7, P8 and P12 go on (P12 has a mask of its own for the
//! document so ruled: [`super::terminal`]). A refused one leaves nothing
//! behind — P7 proves it — so its register stays. What the gateway did with each is counted.
//!
//! **P7** — an action that answers a refusal changes nothing: the register's [`fingerprint`] is
//! the same before and after. One exception, the product's own text (admin-runbook §3.5: "every
//! ruling first put the classic stop back … an action that is refused or gets no answer leaves the
//! register stopped"): a refused ruling or `retry-delivery` over a hold moves the mode `OFFLINE` →
//! `STOP_MODE`, and only that.
//!
//! **P8** — `check-before-deregistration` always, `check-held` with nothing held: the same
//! fingerprint whatever the answer. `check-held` over a hold is NOT read-only: it runs the held
//! resolver's own pass, which may accept the document, send it again or put the classic stop back;
//! when it answers "the hold stays" P7's rule is applied to it with the same exception.
//!
//! **P9** — [`Case::p9_late_remedies`]: at the settle a register a person pressed something on,
//! still not WORKING after [`super::B`] rounds, must have a named cause, the cause a remedy in
//! [`REMEDIES`], and the remedy must bring it back within as many rounds again. A register no
//! person touched keeps P5 as it was: nothing but G3 and G4 is pressed for it.

use std::collections::{BTreeMap, HashMap, HashSet};

use proptest::prelude::*;
use sqlx::SqlitePool;

use prro::operator_actions::ActionRequest;

use super::{active_hold, is_shift_doc, Ans, Case, Down, Gaps, Hold, Kind, Op, Shift, B, G4_WAIT};
use crate::gateway::{self, Said};
use crate::link::LinkState;

/// Do the "read answers" lanes (`tests/invariant_fuzzer_reads.rs`, which draw their steps from
/// [`super::block`]) get the person's steps too? Not yet: their known findings are stated for
/// registers nobody presses anything on. (Switched on, P7 and P8 stay with the link lane: those
/// lanes break the answers an action reads.)
pub const PERSON_STEPS_IN_READ_LANES: bool = false;

/// The share of untruthful rulings among the presses, against [`SENSIBLE_WEIGHT`] and
/// [`OUT_OF_PLACE_WEIGHT`]. 0 switches them off.
pub const UNTRUTHFUL_WEIGHT: u32 = 6;
/// The share of the presses whose precondition the lane sees met.
pub const SENSIBLE_WEIGHT: u32 = 66;
/// The share of the presses made whatever the register's state is.
pub const OUT_OF_PLACE_WEIGHT: u32 = 28;

/// The id of an untruthful `accepted`: a number the server never gave.
const MADE_UP_NUMBER: &str = "9990000001";

// ─── the presses ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ruling {
    Accepted,
    NotAccepted,
    NotAcceptedOffline,
    /// "Not accepted — deliver the rest": the documents behind the held one are kept, re-chained
    /// at the next drain and delivered.
    DeliverRest,
    /// The new chain seed, over an online document refused for the chain: only as a remedy
    /// ([`Cause::ChainRefused`]), never drawn.
    MacReseed,
}

impl Ruling {
    fn resolution(self) -> &'static str {
        match self {
            Ruling::MacReseed => "mac-reseed",
            Ruling::DeliverRest => "not-accepted-offline-deliver-rest",
            Ruling::Accepted => "accepted",
            Ruling::NotAccepted => "not-accepted",
            Ruling::NotAcceptedOffline => "not-accepted-offline",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Ruling::Accepted => "ruling accepted",
            Ruling::NotAccepted => "ruling not-accepted",
            Ruling::NotAcceptedOffline => "ruling not-accepted-offline",
            Ruling::DeliverRest => "ruling deliver-the-rest",
            Ruling::MacReseed => "ruling mac-reseed",
        }
    }
}

/// One press of the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    /// One of the buttons whose precondition the lane sees met at that moment (the `k`-th, modulo
    /// how many there are).
    Sensible(usize),
    ResetStopMode,
    RecheckTip,
    CheckHeld,
    RetryDelivery,
    ResumeDelivery,
    GoOffline,
    GoOnline,
    AdoptRegister,
    CheckBeforeDeregistration,
    /// The ruling on the document held now — what the server holds, or the opposite. With nothing
    /// held: `accepted` on the register's last reservation, long resolved.
    Rule {
        truthful: bool,
    },
    /// As [`Press::Rule`], but where that one says "not accepted (offline)" this one says "not
    /// accepted — deliver the rest"; over an online hold too, out of place (the product refuses it
    /// by name). Drawn only by [`rest_block`], after every other draw: a committed seed keeps its
    /// presses.
    DeliverRest {
        truthful: bool,
    },
    /// A ruling out of place: over a hold the server does not have, the button of the OTHER
    /// origin; else the ruling on a reservation already resolved (or none).
    RuleOutOfPlace(Ruling),
    /// The `mac-reseed` ruling over the document held now, with the seed the tax service's latest
    /// check gives (never drawn: a remedy only).
    MacReseed,
    /// Not a button and never generated: the Z a SENIOR cashier sends from the POS, the way out
    /// the product names for a shift whose own Z a ruling cancelled (admin-runbook §3.3).
    SeniorCashiersZ,
}

fn button() -> impl Strategy<Value = Press> {
    prop_oneof![
        Just(Press::ResetStopMode),
        Just(Press::RecheckTip),
        Just(Press::CheckHeld),
        Just(Press::RetryDelivery),
        Just(Press::ResumeDelivery),
        Just(Press::GoOffline),
        Just(Press::GoOnline),
        Just(Press::AdoptRegister),
        Just(Press::CheckBeforeDeregistration),
        prop_oneof![
            Just(Ruling::Accepted),
            Just(Ruling::NotAccepted),
            Just(Ruling::NotAcceptedOffline),
        ]
        .prop_map(Press::RuleOutOfPlace),
    ]
}

/// A weighted choice in which an option of weight 0 is left out (`prop_oneof!` refuses it).
fn weighted(options: Vec<(u32, BoxedStrategy<Press>)>) -> BoxedStrategy<Press> {
    proptest::strategy::Union::new_weighted(options.into_iter().filter(|(w, _)| *w > 0).collect())
        .boxed()
}

fn press() -> BoxedStrategy<Press> {
    weighted(vec![
        (
            SENSIBLE_WEIGHT,
            (0..60usize).prop_map(Press::Sensible).boxed(),
        ),
        (OUT_OF_PLACE_WEIGHT, button().boxed()),
        (
            UNTRUTHFUL_WEIGHT,
            Just(Press::Rule { truthful: false }).boxed(),
        ),
    ])
}

/// A press over a document just held. The untruthful share keeps [`UNTRUTHFUL_WEIGHT`]'s
/// proportion.
fn press_over_a_hold() -> BoxedStrategy<Press> {
    weighted(vec![
        (40, Just(Press::Rule { truthful: true }).boxed()),
        (18, Just(Press::RetryDelivery).boxed()),
        (18, Just(Press::CheckHeld).boxed()),
        (18, button().boxed()),
        (
            UNTRUTHFUL_WEIGHT,
            Just(Press::Rule { truthful: false }).boxed(),
        ),
    ])
}

/// The person's block: one press, or a short sequence to a state worth pressing something in —
/// a drain's hold, an online hold (a sale, a Z, a shift open), a closed shift, a register sent
/// offline by the person.
pub fn person_block(regs: usize) -> BoxedStrategy<Vec<Op>> {
    let on = |reg: usize, press: Press| Op::Person { reg, press };
    prop_oneof![
        10 => (0..regs, press()).prop_map(move |(reg, press)| vec![on(reg, press)]),
        5 => (0..regs, 1..=3usize, 2..=5usize, any::<bool>(), 0..=6usize, any::<(bool, bool)>(),
              press_over_a_hold())
            .prop_map(move |(reg, docs, n, took, rounds, (up, z), press)| {
                let mut ops = vec![Op::LinkDown(Down::Refused)];
                ops.extend((0..docs).map(|_| Op::Doc { reg, kind: Kind::Sale }));
                if z {
                    ops.push(Op::ZReport { reg });
                }
                ops.extend([Op::DropAt { n, took }, Op::Ticks(1 + rounds)]);
                if up {
                    ops.push(Op::LinkUp);
                }
                ops.push(on(reg, press));
                ops
            }),
        5 => (0..regs, 0..=2usize, 1..=2usize, any::<bool>(), 0..=4usize, any::<bool>(),
              press_over_a_hold())
            .prop_map(move |(reg, what, n, took, rounds, up, press)| {
                let mut ops = vec![Op::LinkUp, Op::Ticks(3), Op::DropAt { n, took }];
                ops.push(match what {
                    0 => Op::Doc { reg, kind: Kind::Sale },
                    1 => Op::ZReport { reg },
                    _ => Op::ShiftOpen { reg },
                });
                if rounds > 0 {
                    ops.push(Op::Ticks(rounds));
                }
                if up {
                    ops.push(Op::LinkUp);
                }
                ops.push(on(reg, press));
                ops
            }),
        2 => (0..regs, prop_oneof![
                3 => Just(Press::AdoptRegister),
                2 => Just(Press::CheckBeforeDeregistration),
                1 => Just(Press::GoOffline),
              ]).prop_map(move |(reg, press)| vec![
            Op::LinkUp,
            Op::Ticks(3),
            Op::ZReport { reg },
            on(reg, press),
            Op::ShiftOpen { reg },
        ]),
        1 => (0..regs, 2..=4usize, 1..=3usize, any::<bool>(), prop_oneof![
                Just(Press::RetryDelivery),
                Just(Press::CheckHeld),
              ]).prop_map(move |(reg, n, at, took, press)| vec![
            Op::LinkDown(Down::Refused),
            Op::Doc { reg, kind: Kind::Sale },
            Op::DropAt { n, took: false },
            Op::Ticks(4),
            Op::LinkUp,
            Op::Kill { n: at, took },
            on(reg, press),
        ]),
        // A shift opened offline, its delivery dropped (PERSON-2's way in).
        1 => (0..regs, 2..=5usize, any::<bool>(), press_over_a_hold())
            .prop_map(move |(reg, n, took, press)| vec![
                Op::LinkUp,
                Op::Ticks(3),
                Op::ZReport { reg },
                on(reg, Press::GoOffline),
                Op::ShiftOpen { reg },
                Op::DropAt { n, took },
                Op::Ticks(4),
                on(reg, press),
            ]),
        3 => (0..regs, any::<bool>(), any::<bool>(), any::<bool>())
            .prop_map(move |(reg, sale, down, back)| {
                let mut ops = vec![Op::LinkUp, Op::Ticks(3), on(reg, Press::GoOffline)];
                if down {
                    ops.push(Op::LinkDown(Down::Silent));
                }
                if sale {
                    ops.push(Op::Doc { reg, kind: Kind::Sale });
                }
                if back {
                    ops.push(on(reg, Press::GoOnline));
                }
                ops
            }),
    ]
    .boxed()
}

/// A backlog of a session — `before` receipts delivered, one held, `behind` more, the shift's Z
/// after them if `z` — its delivery dropped at the held one, the drain interrupted.
fn held_with_a_tail(reg: usize, before: usize, behind: usize, z: bool, took: bool) -> Vec<Op> {
    let mut ops = vec![Op::LinkUp, Op::Ticks(3), Op::LinkDown(Down::Refused)];
    ops.extend((0..before + 1 + behind).map(|_| Op::Doc {
        reg,
        kind: Kind::Sale,
    }));
    if z {
        ops.push(Op::ZReport { reg });
    }
    // The drain's round: the probe's question, then each document's send and its `lastChk` — the
    // session's BEGIN the 2nd call, the first receipt's send the 4th.
    ops.extend([
        Op::DropAt {
            n: 4 + 2 * before,
            took,
        },
        Op::Ticks(2),
    ]);
    ops
}

/// The fourth ruling's block ([`Press::DeliverRest`]): sensible (truthful, over a receipt of the
/// drain's), out of place (over the session's BEGIN, an offline shift open, an online document,
/// nothing at all) and untruthful, in the shares of [`press`].
pub fn rest_block(regs: usize) -> BoxedStrategy<Vec<Op>> {
    let rest = |reg: usize, truthful: bool| Op::Person {
        reg,
        press: Press::DeliverRest { truthful },
    };
    let sensible = prop_oneof![
        // One behind, or three and more; the shift's own Z among them; the link up before the
        // ruling or after it; now and then a kill inside the tick that re-chains.
        5 => (0..regs, 0..=1usize, prop_oneof![1 => Just(1usize), 2 => 3..=5usize],
              any::<bool>(), any::<bool>(), prop_oneof![3 => Just(None), 2 => (2..=6usize).prop_map(Some)],
              any::<bool>())
            .prop_map(move |(reg, before, behind, z, up, kill, took)| {
                let mut ops = held_with_a_tail(reg, before, behind, z, false);
                if up {
                    ops.push(Op::LinkUp);
                }
                ops.extend([rest(reg, true), Op::LinkUp]);
                if let Some(n) = kill {
                    ops.extend([Op::Kill { n, took }, Op::Ticks(1)]);
                }
                ops.push(Op::Ticks(3));
                ops
            }),
        // ... then the OTHER "not accepted" on a later hold of the same session.
        2 => (0..regs, 2..=4usize, any::<bool>(), 3..=7usize).prop_map(
            move |(reg, behind, z, n)| {
                let mut ops = held_with_a_tail(reg, 0, behind, z, false);
                ops.extend([
                    rest(reg, true),
                    Op::DropAt { n, took: false },
                    Op::Ticks(4),
                    Op::Person {
                        reg,
                        press: Press::Rule { truthful: true },
                    },
                    Op::LinkUp,
                    Op::Ticks(3),
                ]);
                ops
            }
        ),
    ];
    let out_of_place = prop_oneof![
        // The session's BEGIN is held.
        2 => (0..regs, 1..=2usize).prop_map(move |(reg, sales)| {
            let mut ops = vec![Op::LinkUp, Op::Ticks(3), Op::LinkDown(Down::Refused)];
            ops.extend((0..sales).map(|_| Op::Doc { reg, kind: Kind::Sale }));
            ops.extend([Op::DropAt { n: 2, took: false }, Op::Ticks(2), rest(reg, true)]);
            ops
        }),
        // The offline shift open is.
        3 => (0..regs).prop_map(move |reg| vec![
            Op::LinkUp,
            Op::Ticks(3),
            Op::ZReport { reg },
            Op::Person { reg, press: Press::GoOffline },
            Op::ShiftOpen { reg },
            Op::Doc { reg, kind: Kind::Sale },
            Op::DropAt { n: 4, took: false },
            Op::Ticks(2),
            rest(reg, true),
        ]),
        // An online document is.
        2 => (0..regs).prop_map(move |reg| vec![
            Op::LinkUp,
            Op::Ticks(3),
            Op::DropAt { n: 1, took: false },
            Op::Doc { reg, kind: Kind::Sale },
            rest(reg, true),
        ]),
        // Whatever is, or nothing.
        1 => (0..regs).prop_map(move |reg| vec![rest(reg, true)]),
    ];
    let untruthful = (0..regs, 1..=3usize, any::<bool>()).prop_map(move |(reg, behind, z)| {
        let mut ops = held_with_a_tail(reg, 0, behind, z, true);
        ops.extend([rest(reg, false), Op::LinkUp, Op::Ticks(3)]);
        ops
    });
    proptest::strategy::Union::new_weighted(
        [
            (SENSIBLE_WEIGHT, sensible.boxed()),
            (OUT_OF_PLACE_WEIGHT, out_of_place.boxed()),
            (UNTRUTHFUL_WEIGHT, untruthful.boxed()),
        ]
        .into_iter()
        .filter(|(w, _)| *w > 0)
        .collect(),
    )
    .boxed()
}

/// What the person adds to a case: maybe a register that worked under another program before, and
/// up to four blocks, each with its place among the case's steps.
pub type Additions = (Option<usize>, Vec<(prop::sample::Index, Vec<Op>)>);

pub fn additions(regs: usize) -> impl Strategy<Value = Additions> {
    (
        prop_oneof![7 => Just(None), 1 => (0..regs).prop_map(Some)],
        proptest::collection::vec((any::<prop::sample::Index>(), person_block(regs)), 0..=4),
    )
}

/// The case with the person's blocks at their places.
pub fn with_the_person(base: Vec<Op>, (elsewhere, blocks): Additions) -> Vec<Op> {
    let mut placed: Vec<(usize, Vec<Op>)> = blocks
        .into_iter()
        .map(|(at, ops)| (at.index(base.len() + 1), ops))
        .collect();
    placed.sort_by_key(|(at, _)| *at);
    let mut placed = placed.into_iter().peekable();
    let mut out: Vec<Op> = elsewhere
        .map(|reg| Op::OtherProgramBefore { reg })
        .into_iter()
        .collect();
    for (i, op) in base.into_iter().enumerate() {
        while placed.peek().is_some_and(|(at, _)| *at <= i) {
            out.extend(placed.next().expect("peeked").1);
        }
        out.push(op);
    }
    out.extend(placed.flat_map(|(_, ops)| ops));
    out
}

// ─── the register's fingerprint ───────────────────────────────────────────────────

/// The tables a [`fingerprint`] reads — every column of every row of the register: its documents
/// (states, numbers, hashes, shift, session, counters), shifts, offline sessions, delivery
/// reservations, node row (the mode, the shift's projection, the chain seed, the next numbers, the
/// active reservation), offline codes, the chain seed's transitions, the requests, the outbox.
/// NOT in it: the journals (`audit_log`, `transport_trace`, `problems`), the stored files, the
/// settings.
const FINGERPRINT_TABLES: &[&str] = &[
    "fiscal_documents",
    "shifts",
    "offline_sessions",
    "delivery_reservation",
    "node_state",
    "offline_codes",
    "chain_seed_transitions",
    "ingress_inbox",
    "outbox",
];

/// `table[row] → column=value …`, every row of the register in [`FINGERPRINT_TABLES`].
pub type Fingerprint = BTreeMap<String, Vec<String>>;

pub async fn fingerprint(pool: &SqlitePool, fn_id: &str) -> Fingerprint {
    let mut out = Fingerprint::new();
    for table in FINGERPRINT_TABLES {
        let columns: Vec<(String, i64)> =
            sqlx::query_as("SELECT name, pk FROM pragma_table_info(?) ORDER BY cid")
                .bind(*table)
                .fetch_all(pool)
                .await
                .unwrap();
        assert!(!columns.is_empty(), "LANE BUG: no table {table}");
        let key: Vec<String> = columns
            .iter()
            .filter(|(_, pk)| *pk > 0)
            .map(|(name, _)| format!("quote(\"{name}\")"))
            .collect();
        let values: Vec<String> = columns
            .iter()
            .map(|(name, _)| format!("'{name}=' || quote(\"{name}\")"))
            .collect();
        let sql = format!(
            "SELECT {}, {} FROM {table} WHERE fiscal_number = ?",
            key.join(" || '/' || "),
            values.join(" || char(31) || ")
        );
        let rows: Vec<(String, String)> = sqlx::query_as(&sql)
            .bind(fn_id)
            .fetch_all(pool)
            .await
            .unwrap();
        for (key, row) in rows {
            out.insert(
                format!("{table}[{key}]"),
                row.split('\u{1f}').map(str::to_string).collect(),
            );
        }
    }
    out
}

/// What differs between two fingerprints: `table[row]: old → new`, one per column.
fn differences(before: &Fingerprint, after: &Fingerprint) -> Vec<String> {
    let mut out = Vec::new();
    for (row, old) in before {
        match after.get(row) {
            None => out.push(format!("{row}: gone")),
            Some(new) => out.extend(
                old.iter()
                    .zip(new)
                    .filter(|(a, b)| a != b)
                    .map(|(a, b)| format!("{row}: {a} -> {b}")),
            ),
        }
    }
    out.extend(
        after
            .iter()
            .filter(|(row, _)| !before.contains_key(*row))
            .map(|(row, new)| format!("{row}: new {new:?}")),
    );
    out
}

/// The product's one documented change under a refusal (see the module docs): the classic stop
/// put back over the held document — taken out of `changes` with the row's `updated_at`, which
/// that change writes too.
fn without_the_stop_put_back(changes: Vec<String>) -> Vec<String> {
    let put_back = |c: &String| {
        c.starts_with("node_state[") && c.ends_with(": mode='OFFLINE' -> mode='STOP_MODE'")
    };
    if !changes.iter().any(put_back) {
        return changes;
    }
    let its_stamp = |c: &String| c.starts_with("node_state[") && c.contains("]: updated_at=");
    changes
        .into_iter()
        .filter(|c| !put_back(c) && !its_stamp(c))
        .collect()
}

// ─── the remedies ─────────────────────────────────────────────────────────────────

/// Why a register needs a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cause {
    /// G3: the held document's wire attempts are spent.
    AttemptsSpent,
    /// G4: an online shift open or Z whose send got no answer rests.
    ShiftDocumentHeld,
    /// The person sent the register offline and nobody has brought it back.
    SentOffline,
    /// An online receipt refused for the chain after a kill at a taken codes request (CODES-2).
    ChainRefused,
    /// An online receipt that never arrived, held behind our own codes request whose answer was
    /// lost (CODES-4).
    HeldBehindOurRequest,
    /// Any other document held for a ruling.
    DocumentHeld,
    /// `STOP_MODE` with nothing held.
    StoppedNothingHeld,
    /// `BLOCKED`.
    Blocked,
    /// A shift in manual reconciliation, nothing held.
    ShiftInManualReconciliation,
}

/// When the settle presses a cause's remedy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// Every round, from the first on, while the cause is there.
    EveryRound,
    /// Once per held document, after this many rounds of the link up.
    Once(usize),
    /// Once, before the settle's first round.
    AtTheStart,
    /// Only for a register that did not come back by itself within [`B`] rounds.
    AfterB,
}

/// One row: the cause, what the person presses, in order, until one is done; where the product
/// tells the person so.
pub struct Remedy {
    pub cause: Cause,
    pub name: &'static str,
    pub when: When,
    pub press: &'static [Press],
    pub told: &'static str,
}

/// The ONE table of what brings a stopped register back. Truthful rulings only.
pub const REMEDIES: &[Remedy] = &[
    Remedy {
        cause: Cause::AttemptsSpent,
        name: "remedy: attempts spent (G3)",
        when: When::EveryRound,
        press: &[Press::RetryDelivery],
        told: "admin-runbook §1 and §3.5 (\"the service's own three attempts are spent: «Передати \
               ще раз»\", \"press again later\"); the maintenance page's «Передати ще раз»",
    },
    Remedy {
        cause: Cause::ShiftDocumentHeld,
        name: "remedy: an online shift document held (G4)",
        when: When::Once(G4_WAIT),
        press: &[Press::Rule { truthful: true }],
        told: "the maintenance page over a held document: «Прийнято ДПС…» / «Не прийнято ДПС…»; \
               admin-runbook §3.4 (\"accepted\" with the number in the cabinet)",
    },
    Remedy {
        cause: Cause::ChainRefused,
        name: "remedy: an online receipt refused for the chain (CODES-2)",
        when: When::Once(G4_WAIT),
        press: &[Press::MacReseed],
        told: "admin-runbook §3.5 (\"The refusal is the chain mismatch (`-12`): `mac-reseed`\"); \
               the maintenance page: \"mac-reseed — only by prro admin resolve-operator-pending\"",
    },
    Remedy {
        cause: Cause::HeldBehindOurRequest,
        name: "remedy: a receipt held behind our own codes request (CODES-4)",
        when: When::Once(G4_WAIT),
        press: &[Press::Rule { truthful: true }],
        told: "the maintenance page over a held document: «Не прийнято ДПС…»",
    },
    Remedy {
        cause: Cause::SentOffline,
        name: "remedy: sent offline by the person",
        when: When::AtTheStart,
        press: &[Press::GoOnline],
        told: "the maintenance page: «Повернутися онлайн»; `prro admin go-online`",
    },
    Remedy {
        cause: Cause::DocumentHeld,
        name: "remedy: a document held",
        when: When::AfterB,
        press: &[
            Press::CheckHeld,
            Press::RetryDelivery,
            // First the ruling that keeps the receipts behind; refused by name where it cannot be
            // given (the session's BEGIN, an offline shift open, an online document).
            Press::DeliverRest { truthful: true },
            Press::Rule { truthful: true },
        ],
        told: "admin-runbook §3.5, \"What you see / what to press\" (`not-accepted-offline` and \
               `not-accepted-offline-deliver-rest`); the maintenance page over a held document: \
               «Перевірити в ДПС», «Передати ще раз», «Прийнято ДПС…», and its two \"not \
               accepted\" buttons (deliver the rest / cancel it)",
    },
    Remedy {
        cause: Cause::StoppedNothingHeld,
        name: "remedy: STOP_MODE with nothing held",
        when: When::AfterB,
        press: &[Press::ResetStopMode],
        told: "admin-runbook §1 and §3.1; the maintenance page: «Зняти стоп»",
    },
    Remedy {
        cause: Cause::Blocked,
        name: "remedy: BLOCKED by the tip guard",
        when: When::AfterB,
        press: &[Press::RecheckTip, Press::AdoptRegister],
        told: "admin-runbook §1 (`recheck-tip`); the maintenance page: «Перевірити в ДПС…», \
               «Прийняти касу заново»",
    },
    Remedy {
        cause: Cause::ShiftInManualReconciliation,
        name: "remedy: a shift in manual reconciliation",
        when: When::AfterB,
        press: &[Press::ResumeDelivery, Press::SeniorCashiersZ],
        told: "admin-runbook §3.4 (step 3; the maintenance page: «Продовжити передачу») and, when \
               it is refused DELIVERY_RESUME_SHIFTS_DOCUMENT_CANCELLED, §3.3 (\"a Z-report by a \
               senior cashier releases the shift\")",
    },
];

/// A finding of the person's steps, known and not fixed: its exact condition, what is admitted
/// under it, its reproduction (an `#[ignore]`d test of `tests/invariant_fuzzer_link.rs`).
pub struct PersonFinding {
    pub id: &'static str,
    pub condition: &'static str,
    pub admitted: &'static str,
    pub reproduction: &'static str,
}

/// The findings of this lane (their conditions: [`Case::dead_end`], [`Case::apply`]). The first
/// two the runbook knows and says of them "none: escalate" (§3.5; bd `PRRO_GATE-1m91`).
pub const PERSON_FINDINGS: &[PersonFinding] = &[
    PersonFinding {
        id: "PERSON-1",
        condition: "the current shift is in manual reconciliation, its own Z was CANCELLED by a \
                    truthful not-accepted-offline on an earlier document, and the tax service \
                    accepted a document of that offline session",
        admitted: "P4: refusals; P9: the settle ends for the register. P1-P3, P6-P8 go on",
        reproduction: "person_1_a_shift_whose_z_a_ruling_cancelled_has_no_way_out",
    },
    PersonFinding {
        id: "PERSON-2",
        condition: "the current shift is in manual reconciliation and its own offline opening was \
                    CANCELLED by a truthful not-accepted-offline on an earlier document",
        admitted: "as PERSON-1",
        reproduction: "person_2_a_shift_whose_opening_a_ruling_cancelled_has_no_way_out",
    },
    PersonFinding {
        id: "PERSON-3",
        condition: "the way out is the senior cashier's Z, but the ruling was given while the \
                    drain was interrupted (the offline session OPEN, not DRAINING): the product \
                    says DELIVERY_RESUME_NOT_A_DRAIN_STOP, \"contact support\"",
        admitted: "P9: the remedy is pressed though the product does not name it",
        reproduction: "person_3_after_an_interrupted_drain_the_way_out_is_not_named",
    },
    PersonFinding {
        id: "PERSON-4",
        condition: "the current shift is in manual reconciliation, its own Z was CANCELLED by a \
                    truthful not-accepted-offline, the tax service accepted nothing of that \
                    session, and an earlier document of the shift (its opening, a receipt, the \
                    END of the session before) rests in SENT / KVT1 / KVT2 with the tax \
                    service's number",
        admitted: "as PERSON-1; P2's end: that document, whose request is answered 202 for good \
                   (in PERSON-1 too)",
        reproduction: "person_4_an_unconfirmed_opening_shuts_the_senior_cashiers_way_out",
    },
    PersonFinding {
        id: "PERSON-5",
        condition: "the current shift is CLOSED (or CLOSING_LOCAL_PENDING_DRAIN) while the tax \
                    service accepted no Z of it: its last Z was CANCELLED by a truthful \
                    not-accepted-offline, and an earlier Z of the same shift, given up by a \
                    ruling before, rests in manual reconciliation",
        admitted: "as PERSON-1",
        reproduction: "person_5_a_shift_is_closed_with_no_z_at_the_tax_service",
    },
    PersonFinding {
        id: "PERSON-6",
        condition: "the current shift is in manual reconciliation, its own Z was CANCELLED by a \
                    truthful not-accepted-offline, the server holds nothing of that session, and an \
                    online document of the shift that the person truthfully ruled not-accepted, and \
                    the server does not hold, rests in manual reconciliation (the ruling writes \
                    nothing but the state: no chain_superseded_at, no other mark, and \
                    shift_release::RULED_OUT_SQL asks for an offline number); and every button of \
                    the table, pressed once, answered the refusal named in REFUSED_IN_PERSON_6. (An \
                    ordinary Z would not be refused for that receipt: the quiescence check wants a \
                    server number on it.)",
        admitted: "as PERSON-1",
        reproduction: "person_6_an_online_receipt_ruled_out_shuts_the_senior_cashiers_way_out",
    },
    PersonFinding {
        id: PERSON_7,
        condition: "a document is refused NODE_GOING_ONLINE, the last press that changed the \
                    register's mode was a go-online that said done, and App::drain_due is false: the \
                    button took a selling OFFLINE register where it does not sell, inside the \
                    drain's back-off (the return-online probe waits for the drain, \
                    admin::go_online_inner does not ask)",
        admitted: "P4: that refusal, while the drain is not due; P5 whole",
        reproduction: "person_7_go_online_inside_the_drains_back_off_stops_the_sales",
    },
];

pub const PERSON_7: &str = "PERSON-7 / PRRO_GATE-65ft";

/// What each button of the table answers in PERSON-6 (one of the names); another answer is red.
const REFUSED_IN_PERSON_6: &[(Press, &[&str])] = &[
    (Press::RetryDelivery, &["DELIVERY_RETRY_NOT_A_DRAIN_HOLD"]),
    // Nothing is held: over the last reservation, resolved long ago.
    (Press::Rule { truthful: true }, &["ACCEPTED_NOT_CONFIRMED"]),
    (
        Press::MacReseed,
        &["reservation is not OUTCOME_OBSERVED / PENDING_APPLY"],
    ),
    (
        Press::DeliverRest { truthful: true },
        &["DELIVER_REST_OVER_SESSION_BEGIN"],
    ),
    (Press::GoOnline, &["expected OFFLINE or GOING_OFFLINE"]),
    (Press::CheckHeld, &["NOTHING_HELD"]),
    (Press::ResetStopMode, &["expected STOP_MODE"]),
    (Press::RecheckTip, &["expected BLOCKED"]),
    (Press::AdoptRegister, &["ADOPT_NODE_MODE"]),
    (
        Press::ResumeDelivery,
        &[
            "DELIVERY_RESUME_SHIFTS_DOCUMENT_CANCELLED",
            // PERSON-3: the ruling was given while the drain was interrupted.
            "DELIVERY_RESUME_NOT_A_DRAIN_STOP",
        ],
    ),
    (
        Press::SeniorCashiersZ,
        &["SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT"],
    ),
];

fn remedy(cause: Cause) -> Option<&'static Remedy> {
    REMEDIES
        .iter()
        .find(|r| r.cause == cause && !r.press.is_empty())
}

// ─── what must be reached ─────────────────────────────────────────────────────────

/// Counted over a run and demanded as the lane's [`super::REACH`]: each action done with its
/// precondition met and refused, each row of the remedy table applied.
pub const PERSON_REACH: &[&str] = &[
    "check-held: done",
    "check-held: nothing held",
    "check-held: the hold stays",
    "retry-delivery: done",
    "retry-delivery: refused",
    "go-offline: done",
    "go-offline: refused",
    "go-online: done",
    "go-online: refused",
    "adopt-register: done",
    "adopt-register: nothing to adopt",
    "adopt-register: refused",
    "check-before-deregistration: done",
    "check-before-deregistration: not yet",
    "ruling accepted: done",
    "ruling accepted: refused",
    "ruling not-accepted: done",
    "ruling not-accepted: refused",
    "ruling not-accepted-offline: done",
    "ruling not-accepted-offline: refused",
    "ruling deliver-the-rest: done",
    "ruling deliver-the-rest: refused",
    "reset-stop-mode: refused",
    "recheck-tip: refused",
    "resume-delivery: refused",
    "remedy: attempts spent (G3)",
    "remedy: sent offline by the person",
    "remedy: a shift in manual reconciliation",
];

/// What the lane cannot bring about, and what is missing; printed with its count, not demanded.
pub const PERSON_NOT_DEMANDED: &[(&str, &str)] = &[
    (
        "reset-stop-mode: done",
        "a stop with nothing held: no link fault makes one",
    ),
    (
        "recheck-tip: done",
        "a block that is no longer true: needs a latest check that comes and goes",
    ),
    (
        "resume-delivery: done",
        "a drain stopped by a REFUSAL, ruled, its post-step lost: the server refuses nothing here",
    ),
    (
        "remedy: a document held",
        "only after B rounds of the link up",
    ),
    ("remedy: STOP_MODE with nothing held", "as reset-stop-mode"),
    ("remedy: BLOCKED by the tip guard", "as recheck-tip"),
    (
        "remedy: an online shift document held (G4)",
        "the resolver sends an online shift open and Z again itself now \
         (AUTO_RESOLVABLE_DOC_TYPES): none rests G4_WAIT rounds of the link up",
    ),
];

/// Counted only: a kill and a never-left send on each kind of request, a kill inside a start.
pub const FAULT_COUNTERS: &[&str] = &[
    "kill on SHIFT_OPEN",
    "kill on Z_REPORT",
    "kill on SELL",
    "kill on RETURN",
    "kill on SERVICE_IN",
    "kill on SERVICE_OUT",
    "kill on CASH_ADVANCE_EPZ",
    "kill inside a start",
    "kill inside a press",
    "never-left send of SHIFT_OPEN",
    "never-left send of Z_REPORT",
    "never-left send of SELL",
    "never-left send of RETURN",
    "never-left send of SERVICE_IN",
    "never-left send of SERVICE_OUT",
    "never-left send of CASH_ADVANCE_EPZ",
];

// ─── the case's part ──────────────────────────────────────────────────────────────

/// The person's part of a case's state.
#[derive(Default)]
pub struct Person {
    /// Registers whose untruthful ruling the gateway stored.
    pub misled: HashSet<usize>,
    /// Documents the server holds that a STORED untruthful ruling says it does not: the ruling
    /// (P12's record).
    pub wrongly_ruled_out: HashMap<String, &'static str>,
    /// Registers a person pressed anything on.
    pressed: HashSet<usize>,
    /// Registers a person sent offline, not seen `ONLINE` since.
    pub sent_offline: HashSet<usize>,
    /// Documents a truthful `not-accepted-offline` gave up: never at the server, never a receipt
    /// again.
    pub given_up: HashSet<String>,
    /// Online documents a truthful `not-accepted` gave up.
    ruled_out_online: HashSet<String>,
    /// PERSON-6: the registers every button of the table was pressed on, each refused by its name.
    no_way_out: HashSet<usize>,
    /// The `audit_id`s written during the presses: `(after, up to)`.
    windows: Vec<(i64, i64)>,
    /// Presses and faults, by name (see [`PERSON_REACH`] and the module docs).
    pub counts: BTreeMap<String, usize>,
    /// Late remedies pressed: the register's cause and the settle's round.
    remedied: HashMap<usize, (&'static Remedy, usize)>,
    /// Kills inside a start already counted.
    kills_in_a_start: usize,
    /// What the last press answered.
    last_report: String,
}

/// The Critical rows an operator action writes itself — P6 admits them inside a press, and
/// nothing else.
const ROWS_OF_A_PRESS: &[&str] = &[
    "ADMIN_STOP_MODE_RESET",
    "ADMIN_GO_OFFLINE",
    "ADMIN_GO_ONLINE",
    "ADMIN_TIP_BLOCK_LIFTED",
    "OPERATOR_COMPLETION",
    // The ruling cancelled the shift's own Z or opening: §3.5's table, the next act is named there.
    "OPERATOR_COMPLETION_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL",
    "SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION",
    "OPERATOR_DELIVERY_RETRY",
    "DELIVERY_RETRY_ACCEPTED",
    "DELIVERY_RESUMED_AFTER_STOP",
    "REGISTER_ADOPTED_FROM_TAX_SERVICE",
];

/// A press made concrete.
struct Action {
    name: &'static str,
    request: ActionRequest,
    /// A ruling on the document held now, and whether it is the truth.
    ruled: Option<(Ruling, bool)>,
}

impl Person {
    pub fn count(&mut self, name: impl Into<String>) {
        *self.counts.entry(name.into()).or_insert(0) += 1;
    }

    /// Is the Critical row `(audit_id, event)` a press's own?
    pub fn wrote(&self, audit_id: i64, event: &str) -> bool {
        ROWS_OF_A_PRESS.contains(&event)
            && self
                .windows
                .iter()
                .any(|(after, upto)| audit_id > *after && audit_id <= *upto)
    }

    pub fn count_kills_in_a_start(&mut self, now: usize) {
        for _ in self.kills_in_a_start..now {
            self.count("kill inside a start");
        }
        self.kills_in_a_start = now;
    }
}

/// The directed reproductions' question: after `ops`, the link up for [`B`] rounds, then every
/// remedy of the table pressed, then [`B`] rounds more — is register 0 WORKING? With its ledger.
pub fn after_every_remedy(ops: &[Op]) -> (Result<(), String>, String) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut case = Case::new(1, ops, None).await;
        case.steps().await;
        case.lane.link.set(LinkState::Up);
        case.rounds(B).await;
        for row in REMEDIES {
            for press in row.press {
                if case.working(0).await.is_err() {
                    case.person_presses(0, *press).await;
                }
            }
        }
        case.rounds(B).await;
        let said = case.working(0).await;
        for d in gateway::ledger(case.lane.db(), &case.lane.registers[0].fn_id).await {
            case.trace.push(format!(
                "ledger: {} {} {} {:?}",
                d.lnd, d.doc_type, d.state, d.server_fiscal_no
            ));
        }
        (said, case.trace.join("\nTRACE   "))
    })
}

impl Case {
    /// The start variant [`Op::OtherProgramBefore`]: the register worked under another program —
    /// the server holds its Z, the ledger is empty. The person adopts it before its first shift.
    pub(super) async fn after_another_program(&mut self, reg: usize) {
        let fn_id = self.lane.registers[reg].fn_id.clone();
        let z = another_programs_z(&fn_id);
        let tip = {
            use sha2::Digest;
            sha2::Sha256::digest(&z).to_vec()
        };
        self.lane
            .link
            .peer(&fn_id)
            .history_from_elsewhere("8880000001", attached_cms(&z), tip);
        let said = self.person_presses(reg, Press::AdoptRegister).await;
        assert_eq!(
            said,
            Some(Said::Done),
            "TRACE LANE BUG: the adoption at the start: {:?}",
            self.trace.last()
        );
    }

    /// Does the server hold the document, and under which id?
    fn number_at_the_server(&self, reg: usize, document_id: &str) -> Option<String> {
        self.lane
            .link
            .peer(&self.lane.registers[reg].fn_id)
            .wire_issues()
            .into_iter()
            .find(|w| w.document_id.as_deref() == Some(document_id))
            .map(|w| w.id)
    }

    async fn manual_reconciliation(&self, reg: usize) -> bool {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM shifts WHERE fiscal_number = ? \
               AND state = 'REQUIRES_MANUAL_RECONCILIATION'",
        )
        .bind(&self.lane.registers[reg].fn_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap()
            > 0
    }

    /// The buttons whose precondition the lane sees met on the register now.
    async fn sensible(&self, reg: usize) -> Vec<Press> {
        let fn_id = self.lane.registers[reg].fn_id.as_str();
        let mode = gateway::node_mode(self.lane.db(), fn_id).await;
        let hold = active_hold(self.lane.db(), fn_id).await;
        let closed: bool = sqlx::query_scalar(
            "SELECT shift_state = 'CLOSED' FROM node_state WHERE fiscal_number = ?",
        )
        .bind(fn_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap();
        let mut out = Vec::new();
        match (&hold, mode.as_str()) {
            (Some(_), _) => out.extend([
                Press::Rule { truthful: true },
                Press::RetryDelivery,
                Press::CheckHeld,
            ]),
            (None, "STOP_MODE") => out.push(Press::ResetStopMode),
            (None, "ONLINE") if closed => {
                out.extend([
                    Press::AdoptRegister,
                    Press::GoOffline,
                    Press::CheckBeforeDeregistration,
                ]);
            }
            (None, "ONLINE") => out.extend([Press::GoOffline, Press::CheckBeforeDeregistration]),
            (None, "OFFLINE" | "GOING_OFFLINE") => out.push(Press::GoOnline),
            _ => {}
        }
        if mode == "BLOCKED" {
            out.extend([Press::RecheckTip, Press::AdoptRegister]);
        }
        if self.manual_reconciliation(reg).await {
            out.push(Press::ResumeDelivery);
        }
        if out.is_empty() {
            out.push(Press::CheckBeforeDeregistration);
        }
        out
    }

    /// The press as the action's own request.
    async fn concrete(&self, reg: usize, press: Press) -> Action {
        let fiscal_number = self.lane.registers[reg].fn_id.clone();
        let reason = "the fuzzer's person".to_string();
        let plain = |name, request| Action {
            name,
            request,
            ruled: None,
        };
        match press {
            Press::Sensible(_) | Press::SeniorCashiersZ => unreachable!("taken before"),
            Press::ResetStopMode => plain(
                "reset-stop-mode",
                ActionRequest::ResetStopMode {
                    fiscal_number,
                    reason,
                },
            ),
            Press::RecheckTip => plain("recheck-tip", ActionRequest::RecheckTip { fiscal_number }),
            Press::CheckHeld => plain("check-held", ActionRequest::CheckHeld { fiscal_number }),
            Press::RetryDelivery => plain(
                "retry-delivery",
                ActionRequest::RetryDelivery { fiscal_number },
            ),
            Press::ResumeDelivery => plain(
                "resume-delivery",
                ActionRequest::ResumeDelivery { fiscal_number },
            ),
            Press::GoOffline => plain(
                "go-offline",
                ActionRequest::GoOffline {
                    fiscal_number,
                    reason,
                },
            ),
            Press::GoOnline => plain(
                "go-online",
                ActionRequest::GoOnline {
                    fiscal_number,
                    reason,
                },
            ),
            Press::AdoptRegister => {
                // The page asks for the consent («Прийняти касу заново») over a register that
                // issued documents here.
                let history: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?",
                )
                .bind(&fiscal_number)
                .fetch_one(self.lane.db())
                .await
                .unwrap();
                plain(
                    "adopt-register",
                    ActionRequest::AdoptRegister {
                        fiscal_number,
                        next_z_number: None,
                        dry_run: false,
                        resume_after_other_program: history > 0,
                    },
                )
            }
            Press::CheckBeforeDeregistration => plain(
                "check-before-deregistration",
                ActionRequest::CheckBeforeDeregistration { fiscal_number },
            ),
            Press::Rule { truthful } | Press::DeliverRest { truthful } => {
                let rest = matches!(press, Press::DeliverRest { .. });
                let Some(hold) = active_hold(self.lane.db(), &fiscal_number).await else {
                    let ruling = if rest {
                        Ruling::DeliverRest
                    } else {
                        Ruling::Accepted
                    };
                    return self.ruling_on_nothing(reg, ruling).await;
                };
                let number = self.number_at_the_server(reg, &hold.document_id);
                let refuse = if rest {
                    Ruling::DeliverRest
                } else if hold.online {
                    Ruling::NotAccepted
                } else {
                    Ruling::NotAcceptedOffline
                };
                match (truthful, number) {
                    (true, Some(id)) => ruling_of(fiscal_number, &hold, Ruling::Accepted, id, true),
                    (true, None) => ruling_of(fiscal_number, &hold, refuse, String::new(), true),
                    (false, Some(_)) => {
                        ruling_of(fiscal_number, &hold, refuse, String::new(), false)
                    }
                    (false, None) => ruling_of(
                        fiscal_number,
                        &hold,
                        Ruling::Accepted,
                        MADE_UP_NUMBER.into(),
                        false,
                    ),
                }
            }
            Press::MacReseed => {
                let Some(hold) = active_hold(self.lane.db(), &fiscal_number).await else {
                    return self.ruling_on_nothing(reg, Ruling::MacReseed).await;
                };
                let tip = self
                    .lane
                    .link
                    .peer(&fiscal_number)
                    .tip()
                    .unwrap_or_default();
                let mut action =
                    ruling_of(fiscal_number, &hold, Ruling::MacReseed, String::new(), true);
                if let ActionRequest::ResolveOperatorPending { mac_seed, .. } = &mut action.request
                {
                    *mac_seed = Some(tip.iter().map(|b| format!("{b:02x}")).collect());
                }
                action
            }
            Press::RuleOutOfPlace(ruling) => {
                let hold = active_hold(self.lane.db(), &fiscal_number).await;
                match hold {
                    Some(h)
                        if ruling != Ruling::Accepted
                            && self.number_at_the_server(reg, &h.document_id).is_none() =>
                    {
                        let other = if h.online {
                            Ruling::NotAcceptedOffline
                        } else {
                            Ruling::NotAccepted
                        };
                        ruling_of(fiscal_number, &h, other, String::new(), true)
                    }
                    _ => self.ruling_on_nothing(reg, ruling).await,
                }
            }
        }
    }

    /// A ruling on a reservation that is not the held one: the register's last resolved, or one
    /// that never was.
    async fn ruling_on_nothing(&self, reg: usize, ruling: Ruling) -> Action {
        let fiscal_number = self.lane.registers[reg].fn_id.clone();
        let resolved: Option<String> = sqlx::query_scalar(
            "SELECT lower(hex(reservation_id)) FROM delivery_reservation r \
             WHERE r.fiscal_number = ?1 AND r.apply_state IS NOT 'PENDING_APPLY' \
               AND r.reservation_id IS NOT (SELECT active_delivery_reservation_id \
                     FROM node_state WHERE fiscal_number = ?1) \
             ORDER BY r.rowid DESC LIMIT 1",
        )
        .bind(&fiscal_number)
        .fetch_optional(self.lane.db())
        .await
        .unwrap();
        Action {
            name: ruling.name(),
            request: ActionRequest::ResolveOperatorPending {
                fiscal_number,
                reservation_id: resolved.unwrap_or_else(|| "00".repeat(16)),
                resolution: ruling.resolution().into(),
                accepted_fiscal_number: (ruling == Ruling::Accepted)
                    .then(|| MADE_UP_NUMBER.to_string()),
                mac_seed: (ruling == Ruling::MacReseed).then(|| "00".repeat(32)),
            },
            ruled: None,
        }
    }

    /// The person presses `press` on register `reg` (P7 and P8 judged, the witness told). `None` —
    /// the process died inside the action.
    pub(super) async fn person_presses(&mut self, reg: usize, press: Press) -> Option<Said> {
        let press = match press {
            Press::Sensible(k) => {
                let buttons = self.sensible(reg).await;
                buttons[k % buttons.len()]
            }
            Press::SeniorCashiersZ => return self.senior_cashiers_z(reg).await,
            other => other,
        };
        let action = self.concrete(reg, press).await;
        let fn_id = self.lane.registers[reg].fn_id.clone();
        let up = self.lane.link.state() == LinkState::Up;
        let hold = active_hold(self.lane.db(), &fn_id).await;
        let cohort = match (&action.ruled, &hold) {
            (Some((Ruling::NotAcceptedOffline, _)), Some(h)) => {
                later_in_the_session(self.lane.db(), &h.document_id).await
            }
            // "Deliver the rest" gives up the held document alone.
            (Some((Ruling::DeliverRest, _)), Some(h)) if !h.online => {
                vec![(h.document_id.clone(), h.doc_type.clone())]
            }
            _ => Vec::new(),
        };
        let mode_before = gateway::node_mode(self.lane.db(), &fn_id).await;
        let before = fingerprint(self.lane.db(), &fn_id).await;
        let mark = self.audit_max().await;
        self.person.pressed.insert(reg);

        let pressed = self.lane.press(action.request.clone()).await;

        let window = (mark, self.audit_max().await);
        self.person.windows.push(window);
        let mode_after = gateway::node_mode(self.lane.db(), &fn_id).await;
        let said = pressed.as_ref().map(|p| p.said);
        self.person.last_report = pressed
            .as_ref()
            .map(|p| p.report.clone())
            .unwrap_or_default();
        self.note(format!(
            "the person: {} on r{reg} ({press:?}; the node {mode_before} -> {mode_after}): {}",
            action.name,
            pressed
                .as_ref()
                .map_or("the process died".to_string(), |p| p.report.clone())
        ));
        for name in super::codes::CODES_REACH {
            let refusal = name.strip_prefix("deliver the rest refused: ");
            // Over the document held now, not over a reservation resolved long ago.
            if action.ruled.is_some()
                && refusal.is_some_and(|code| self.person.last_report.contains(code))
            {
                self.reach.insert(name);
            }
        }
        match said {
            None => self.person.count("kill inside a press"),
            Some(said) => {
                self.person.count(format!(
                    "{}: {}",
                    action.name,
                    match said {
                        Said::Done => "done",
                        Said::NothingToAdopt => "nothing to adopt",
                        Said::NothingHeld => "nothing held",
                        Said::HoldKept => "the hold stays",
                        Said::NotYet => "not yet",
                        Said::Refused => "refused",
                    }
                ));
                let after = fingerprint(self.lane.db(), &fn_id).await;
                self.p7_p8(reg, &action, said, hold.is_some(), &before, &after);
            }
        }
        // Did the action resolve the document held before it? (After a death: the ledger says.)
        let resolved = hold.as_ref().filter(|_| match said {
            Some(Said::Done) => true,
            Some(_) => false,
            None => true,
        });
        let resolved = match (resolved, said) {
            (Some(h), None) => {
                let now = active_hold(self.lane.db(), &fn_id).await;
                let still = now.is_some_and(|n| n.reservation_hex == h.reservation_hex);
                (!still).then(|| h.clone())
            }
            (h, _) => h.cloned(),
        };
        if let (Some((Ruling::NotAccepted, true)), Some(h)) = (&action.ruled, &resolved) {
            self.person.ruled_out_online.insert(h.document_id.clone());
        }
        if let (Some((ruling, false)), Some(h)) = (&action.ruled, &hold) {
            let stored = resolved.is_some();
            self.person.count(format!(
                "untruthful {} on {} document, link {}: {}",
                ruling.name(),
                if h.online { "an online" } else { "a drain's" },
                if up { "up" } else { "down" },
                match &pressed {
                    _ if stored => "STORED".to_string(),
                    Some(p) => format!("refused (exit {})", p.exit_code),
                    None => "the process died, not stored".into(),
                }
            ));
            if stored {
                if *ruling == Ruling::DeliverRest {
                    let window = (mark, self.audit_max().await);
                    self.overruled(reg, &h.document_id, window).await;
                }
                if matches!(
                    ruling,
                    Ruling::NotAccepted | Ruling::NotAcceptedOffline | Ruling::DeliverRest
                ) {
                    self.person
                        .wrongly_ruled_out
                        .insert(h.document_id.clone(), ruling.name());
                }
                self.person.misled.insert(reg);
                return said;
            }
        }
        if self.person.misled.contains(&reg) {
            return said;
        }
        self.witness_after_a_press(reg, &action, said, resolved.as_ref(), &cohort)
            .await;
        // Whatever took the mode out of selling was the press: the register gets P4's K rounds.
        if mode_before != mode_after {
            self.w.regs[reg].sent_online = action.name == "go-online" && said == Some(Said::Done);
            if !matches!(mode_after.as_str(), "ONLINE" | "OFFLINE") {
                self.w.regs[reg].rounds_since_press = Some(0);
            }
        }
        said
    }

    /// [`Press::SeniorCashiersZ`]: the register's cashier is a senior one at the tax service (the
    /// role as the service's refresh caches it), and sends the Z.
    async fn senior_cashiers_z(&mut self, reg: usize) -> Option<Said> {
        use prro::db::repositories::cashier_roles::{replace_for_register, CashierRole};
        let r = &self.lane.registers[reg];
        let role = CashierRole {
            fiscal_number: r.fn_id.clone(),
            cashier_id: r.cashier.clone(),
            senior: true,
            dps_status: Some(1),
            matched_by: "SKI".into(),
            refreshed_at: "2026-12-23T00:00:00Z".into(),
        };
        replace_for_register(self.lane.db(), &role.fiscal_number.clone(), &[role])
            .await
            .unwrap();
        let mark = self.audit_max().await;
        let ans = self.request(reg, "Z_REPORT", gateway::NO_GOODS).await;
        let window = (mark, self.audit_max().await);
        self.person.windows.push(window);
        let idx = self.w.reqs.len() - 1;
        self.p3_answer_is_the_truth(idx, None).await;
        match ans {
            Ans::Done { .. } => Some(Said::Done),
            Ans::Refused(_) => Some(Said::Refused),
            Ans::NoAnswer => None,
        }
    }

    /// The current shift is in manual reconciliation because a truthful ruling cancelled its own
    /// `SHIFT_OPEN` / `Z_REPORT`: that document's type, and whether the tax service accepted a
    /// document of its offline session. Until the person's next act the register sells nothing.
    pub(super) async fn shift_cancelled_by_a_ruling(&self, reg: usize) -> Option<(String, bool)> {
        let rows: Vec<(String, String, bool)> = sqlx::query_as(
            "SELECT lower(hex(fd.document_id)), fd.doc_type, \
                    EXISTS (SELECT 1 FROM fiscal_documents o \
                            WHERE o.offline_session_id = fd.offline_session_id \
                              AND o.server_fiscal_no IS NOT NULL) \
             FROM node_state ns \
             JOIN shifts s ON s.shift_id = ns.current_shift_id \
             JOIN fiscal_documents fd ON fd.shift_id = s.shift_id \
             WHERE ns.fiscal_number = ? AND s.state = 'REQUIRES_MANUAL_RECONCILIATION' \
               AND fd.state = 'CANCELLED' \
               AND fd.doc_type IN ('SHIFT_OPEN', 'Z_REPORT') \
             ORDER BY fd.lnd",
        )
        .bind(&self.lane.registers[reg].fn_id)
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        rows.into_iter()
            .find(|(id, ..)| self.person.given_up.contains(id))
            .map(|(_, doc_type, accepted)| (doc_type, accepted))
    }

    /// The current shift is being closed, or is `CLOSED`, by a Z that a truthful ruling cancelled:
    /// an earlier Z of it, given up too, passed for a live one (PERSON-5). Its state.
    pub(super) async fn closed_without_a_z(&self, reg: usize) -> Option<String> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT lower(hex(z.document_id)), s.state FROM node_state ns \
             JOIN shifts s ON s.shift_id = ns.current_shift_id \
             JOIN fiscal_documents z ON z.shift_id = s.shift_id \
             WHERE ns.fiscal_number = ? AND s.state IN ('CLOSING_LOCAL_PENDING_DRAIN', 'CLOSED') \
               AND z.doc_type = 'Z_REPORT' AND z.state = 'CANCELLED' \
               AND EXISTS (SELECT 1 FROM fiscal_documents e \
                           WHERE e.shift_id = s.shift_id AND e.doc_type = 'Z_REPORT' \
                             AND e.lnd < z.lnd AND e.server_fiscal_no IS NULL \
                             AND e.state = 'REQUIRES_MANUAL_RECONCILIATION') \
               AND NOT EXISTS (SELECT 1 FROM fiscal_documents a \
                               WHERE a.shift_id = s.shift_id AND a.doc_type = 'Z_REPORT' \
                                 AND a.server_fiscal_no IS NOT NULL)",
        )
        .bind(&self.lane.registers[reg].fn_id)
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        rows.into_iter()
            .find(|(id, _)| self.person.given_up.contains(id))
            .map(|(_, state)| state)
    }

    /// PERSON-6's condition on register `reg`, but for the buttons (see [`PERSON_FINDINGS`]). What
    /// the server holds is the server's word; what was ruled, the lane's own record of the presses.
    async fn shut_by_a_receipt_ruled_out(&self, reg: usize) -> bool {
        let Some((doc_type, _)) = self.shift_cancelled_by_a_ruling(reg).await else {
            return false;
        };
        if doc_type != "Z_REPORT" || self.unconfirmed_document(reg).await {
            return false;
        }
        let fn_id = &self.lane.registers[reg].fn_id;
        let held: HashSet<String> = (self.lane.link.peer(fn_id).wire_issues().into_iter())
            .filter_map(|w| w.document_id)
            .collect();
        let of_the_sessions: Vec<(String, String)> = sqlx::query_as(
            "SELECT lower(hex(z.document_id)), lower(hex(fd.document_id)) FROM node_state ns \
             JOIN fiscal_documents z ON z.shift_id = ns.current_shift_id \
              AND z.doc_type = 'Z_REPORT' AND z.state = 'CANCELLED' \
             JOIN fiscal_documents fd ON fd.offline_session_id = z.offline_session_id \
             WHERE ns.fiscal_number = ?",
        )
        .bind(fn_id)
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        let nothing_taken = (of_the_sessions.iter())
            .filter(|(z, _)| self.person.given_up.contains(z))
            .all(|(_, d)| !held.contains(d));
        let resting: Vec<String> = sqlx::query_scalar(
            "SELECT lower(hex(fd.document_id)) FROM node_state ns \
             JOIN fiscal_documents fd ON fd.shift_id = ns.current_shift_id \
             WHERE ns.fiscal_number = ? AND fd.offline_fiscal_no IS NULL \
               AND fd.state = 'REQUIRES_MANUAL_RECONCILIATION'",
        )
        .bind(fn_id)
        .fetch_all(self.lane.db())
        .await
        .unwrap();
        nothing_taken
            && (resting.iter())
                .any(|d| self.person.ruled_out_online.contains(d) && !held.contains(d))
    }

    /// PERSON-6's proof, once per register, in a settle that has had [`G4_WAIT`] rounds: every
    /// button of the table pressed once, each answering the refusal named for it.
    pub(super) async fn every_button_refused(&mut self, rounds: usize) {
        if self.reads.is_some() || rounds < G4_WAIT {
            return;
        }
        for reg in 0..self.lane.registers.len() {
            if self.person.misled.contains(&reg)
                || self.person.no_way_out.contains(&reg)
                || !self.shut_by_a_receipt_ruled_out(reg).await
            {
                continue;
            }
            self.note(format!("PERSON-6 on r{reg}: every button once"));
            let gaps_before = self.all_gaps().await;
            let mut pressed: Vec<Press> = Vec::new();
            for press in REMEDIES.iter().flat_map(|row| row.press) {
                if pressed.contains(press) {
                    continue;
                }
                pressed.push(*press);
                let Some(said) = self.person_presses(reg, *press).await else {
                    // The process died inside the press: from the start next round.
                    self.after_step(&gaps_before).await;
                    return;
                };
                let answer = match (press, self.w.reqs.last().map(|r| &r.ans)) {
                    (Press::SeniorCashiersZ, Some(Ans::Refused(code))) => code.clone(),
                    (Press::SeniorCashiersZ, other) => format!("{other:?}"),
                    _ => self.person.last_report.clone(),
                };
                let names = REFUSED_IN_PERSON_6
                    .iter()
                    .find(|(p, _)| p == press)
                    .map_or(&[][..], |(_, names)| *names);
                if said == Said::Done || !names.iter().any(|n| answer.contains(n)) {
                    self.note_the_last_rows().await;
                    self.fail(
                        P9,
                        format!(
                            "register {reg}: PERSON-6 is not what it was: {press:?} answered \
                             {said:?} {answer}, not one of {names:?}"
                        ),
                    );
                }
            }
            self.person.no_way_out.insert(reg);
            self.person
                .count("PERSON-6: a register left with no way out");
            self.after_step(&gaps_before).await;
        }
    }

    /// Does the register stand in PERSON-1, -2, -4, -5 or -6 (see [`PERSON_FINDINGS`])?
    pub(super) async fn dead_end(&self, reg: usize) -> Option<&'static str> {
        if self.closed_without_a_z(reg).await.as_deref() == Some("CLOSED") {
            return Some("PERSON-5");
        }
        match self.shift_cancelled_by_a_ruling(reg).await? {
            (doc_type, _) if doc_type == "SHIFT_OPEN" => Some("PERSON-2"),
            (_, true) => Some("PERSON-1"),
            (_, false) if self.unconfirmed_document(reg).await => Some("PERSON-4"),
            (_, false) => (self.person.no_way_out.contains(&reg)
                && self.shut_by_a_receipt_ruled_out(reg).await)
                .then_some("PERSON-6"),
        }
    }

    /// Is the document the current shift's?
    pub(super) async fn of_the_current_shift(&self, reg: usize, document_id: &str) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM node_state ns \
                            JOIN fiscal_documents fd ON fd.shift_id = ns.current_shift_id \
                            WHERE ns.fiscal_number = ? AND lower(hex(fd.document_id)) = ?)",
        )
        .bind(&self.lane.registers[reg].fn_id)
        .bind(document_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap()
    }

    /// A document of the current shift with the tax service's number, not confirmed.
    async fn unconfirmed_document(&self, reg: usize) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM node_state ns \
                            JOIN fiscal_documents fd ON fd.shift_id = ns.current_shift_id \
                            WHERE ns.fiscal_number = ? AND fd.server_fiscal_no IS NOT NULL \
                              AND fd.state IN ('SENT', 'KVT1', 'KVT2'))",
        )
        .bind(&self.lane.registers[reg].fn_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap()
    }

    /// P7 and P8 (see the module docs).
    fn p7_p8(
        &self,
        reg: usize,
        action: &Action,
        said: Said,
        held: bool,
        before: &Fingerprint,
        after: &Fingerprint,
    ) {
        let read_only = action.name == "check-before-deregistration" || said == Said::NothingHeld;
        let unchanged = matches!(
            said,
            Said::Refused | Said::NothingToAdopt | Said::HoldKept | Said::NothingHeld
        );
        // The "read answers" lanes press only G3's and G4's buttons, over answers broken on purpose.
        if (!read_only && !unchanged) || self.reads.is_some() {
            return;
        }
        let stop_first = held
            && (action.name.starts_with("ruling ")
                || matches!(action.name, "retry-delivery" | "check-held"));
        let mut changes = differences(before, after);
        if stop_first {
            changes = without_the_stop_put_back(changes);
        }
        if !changes.is_empty() {
            self.fail(
                if read_only {
                    "P8 (a read-only action changes nothing)"
                } else {
                    "P7 (a refused action changes nothing)"
                },
                format!(
                    "{} on r{reg} answered {said:?} and changed:\nTRACE   {}",
                    action.name,
                    changes.join("\nTRACE   ")
                ),
            );
        }
    }

    /// What the person's press tells the witness.
    async fn witness_after_a_press(
        &mut self,
        reg: usize,
        action: &Action,
        said: Option<Said>,
        resolved: Option<&Hold>,
        cohort: &[(String, String)],
    ) {
        if action.name == "go-offline" && said == Some(Said::Done) {
            self.person.sent_offline.insert(reg);
            // The session it opened is to be closed at the tax service: something to deliver.
            self.w.regs[reg].in_delivery = true;
        }
        if action.name == "go-online" && said == Some(Said::Done) {
            self.person.sent_offline.remove(&reg);
        }
        let Some(h) = resolved else { return };
        if matches!(action.ruled, Some((Ruling::MacReseed, _))) {
            self.the_tip_is_explained(reg);
        }
        let given_up = matches!(
            action.ruled,
            Some((
                Ruling::NotAccepted
                    | Ruling::NotAcceptedOffline
                    | Ruling::DeliverRest
                    | Ruling::MacReseed,
                _
            ))
        );
        if !given_up {
            // Accepted (a ruling, a retry, the resolver's pass): an online shift document moves
            // the shift now; an offline one moved it when it was issued.
            if h.online && is_shift_doc(&h.doc_type) {
                self.w.regs[reg].shift = if h.doc_type == "SHIFT_OPEN" {
                    Shift::Open
                } else {
                    Shift::Closed
                };
            }
            return;
        }
        // Given up offline: the held document and every later one of the session. The receipts
        // are no receipts any more (the product: "customers are served again online"); the shift is
        // what it was before the first of its own documents among them.
        let states: HashMap<String, String> =
            gateway::ledger(self.lane.db(), &self.lane.registers[reg].fn_id)
                .await
                .into_iter()
                .map(|d| (d.document_id, d.state))
                .collect();
        for (id, _) in cohort {
            if matches!(
                states.get(id).map(String::as_str),
                Some("CANCELLED" | "REQUIRES_MANUAL_RECONCILIATION")
            ) {
                self.person.given_up.insert(id.clone());
            }
        }
        if !cohort.is_empty() {
            self.w.regs[reg].in_delivery = true;
        }
        if let Some((_, doc_type)) = cohort.iter().find(|(_, t)| is_shift_doc(t)) {
            self.w.regs[reg].shift = if doc_type == "SHIFT_OPEN" {
                Shift::Closed
            } else {
                Shift::Open
            };
        }
    }

    /// The remedies the settle does not wait [`B`] rounds with (see [`When`]), as round `rounds`
    /// starts.
    pub(super) async fn early_remedies(
        &mut self,
        reg: usize,
        rounds: usize,
        ruled: &mut HashSet<String>,
    ) {
        if self.person.misled.contains(&reg) {
            return;
        }
        let gaps = self.gaps(reg).await;
        if self.tip_unexplained(reg) {
            if self.freed_by_a_reseed(reg).await {
                self.early_remedy(reg, Cause::ChainRefused, rounds, &gaps, ruled)
                    .await;
            }
            return;
        }
        if gaps.g3 {
            self.early_remedy(reg, Cause::AttemptsSpent, rounds, &gaps, ruled)
                .await;
        }
        let gaps = self.gaps(reg).await;
        if gaps.g4 {
            self.early_remedy(reg, Cause::ShiftDocumentHeld, rounds, &gaps, ruled)
                .await;
        }
        if rounds >= G4_WAIT && self.held_behind_our_request(reg).await {
            self.one_ruling_behind_our_request(reg, rounds, ruled).await;
        }
        let fn_id = self.lane.registers[reg].fn_id.clone();
        if gaps.hold.is_none()
            && self.person.sent_offline.contains(&reg)
            && gateway::node_mode(self.lane.db(), &fn_id).await == "OFFLINE"
        {
            self.early_remedy(reg, Cause::SentOffline, rounds, &gaps, ruled)
                .await;
        }
    }

    /// CODES-4's one truthful "not accepted" (its condition holds: the caller asked). Refused — red.
    async fn one_ruling_behind_our_request(
        &mut self,
        reg: usize,
        rounds: usize,
        ruled: &mut HashSet<String>,
    ) {
        let gaps = self.gaps(reg).await;
        let before = gaps.hold.as_ref().map(|h| h.reservation_hex.clone());
        if before.as_ref().is_none_or(|h| ruled.contains(h)) {
            return;
        }
        self.findings.insert("CODES-4");
        self.early_remedy(reg, Cause::HeldBehindOurRequest, rounds, &gaps, ruled)
            .await;
        let now = self.gaps(reg).await.hold.map(|h| h.reservation_hex);
        if now == before {
            // The process died inside the press (no answer at all): it was not refused, the person
            // presses again.
            if self.person.last_report.is_empty() {
                if let Some(h) = before {
                    ruled.remove(&h);
                }
                return;
            }
            self.note_the_last_rows().await;
            self.fail(
                P9,
                format!(
                    "register {reg}: the truthful \"not accepted\" of CODES-4 left the hold: {}",
                    self.person.last_report
                ),
            );
        }
        self.person.count("CODES-4: one receipt given up");
    }

    async fn early_remedy(
        &mut self,
        reg: usize,
        cause: Cause,
        rounds: usize,
        gaps: &Gaps,
        ruled: &mut HashSet<String>,
    ) {
        let Some(row) = remedy(cause) else {
            self.no_remedy(reg, cause);
        };
        let now = match row.when {
            When::EveryRound => true,
            When::AtTheStart => rounds == 0,
            When::Once(wait) => {
                rounds >= wait
                    && gaps
                        .hold
                        .as_ref()
                        .is_some_and(|h| ruled.insert(h.reservation_hex.clone()))
            }
            When::AfterB => false,
        };
        if now {
            self.apply(reg, row).await;
        }
    }

    /// Press the row's buttons in order until one is done.
    async fn apply(&mut self, reg: usize, row: &'static Remedy) {
        self.note(format!("{} on r{reg}", row.name));
        self.person.count(row.name);
        for press in row.press {
            // The senior cashier's Z only where the product names it: the refusal before it says so.
            if *press == Press::SeniorCashiersZ {
                let refusal = self.person.last_report.clone();
                let fn_id = self.lane.registers[reg].fn_id.clone();
                let open: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM offline_sessions \
                                    WHERE fiscal_number = ? AND state = 'OPEN')",
                )
                .bind(&fn_id)
                .fetch_one(self.lane.db())
                .await
                .unwrap();
                if refusal.contains("DELIVERY_RESUME_NOT_A_DRAIN_STOP") && open {
                    self.findings.insert("PERSON-3");
                } else if !refusal.contains("a Z-report by a senior cashier releases the shift") {
                    self.fail(
                        P9,
                        format!(
                            "register {reg}: {:?} — the product names no action: {refusal}",
                            row.cause
                        ),
                    );
                }
            }
            if self.person_presses(reg, *press).await == Some(Said::Done) {
                return;
            }
        }
    }

    fn no_remedy(&self, reg: usize, cause: Cause) -> ! {
        self.fail(
            P9,
            format!("register {reg}: {cause:?} — no remedy in the table for this cause"),
        )
    }

    /// P9, for a register still not WORKING `rounds` rounds into the settle (at least [`B`]).
    /// `false` — not a person's register, or one whose own rule ([`When`] other than `AfterB`)
    /// had its rounds: P5 judges it.
    pub(super) async fn p9_late_remedies(&mut self, reg: usize, rounds: usize, why: &str) -> bool {
        if self.reads.is_some() || !self.person.pressed.contains(&reg) {
            return false;
        }
        if let Some((row, at)) = self.person.remedied.get(&reg) {
            if rounds >= at + B {
                let row = *row;
                self.note_the_last_rows().await;
                self.fail(
                    P9,
                    format!(
                        "register {reg}: {:?} — the remedy ({:?}, told by: {}) did not bring it \
                         back within {B} rounds: {why}",
                        row.cause, row.press, row.told
                    ),
                );
            }
            return true;
        }
        let gaps = self.gaps(reg).await;
        if gaps.g3 || gaps.g4 {
            return false;
        }
        let fn_id = self.lane.registers[reg].fn_id.clone();
        let mode = gateway::node_mode(self.lane.db(), &fn_id).await;
        let cause = match mode.as_str() {
            _ if gaps.hold.is_some() => Cause::DocumentHeld,
            "STOP_MODE" => Cause::StoppedNothingHeld,
            "BLOCKED" => Cause::Blocked,
            "OFFLINE" | "GOING_OFFLINE" => Cause::SentOffline,
            _ if self.manual_reconciliation(reg).await => Cause::ShiftInManualReconciliation,
            _ => {
                self.note_the_last_rows().await;
                self.fail(
                    P9,
                    format!(
                        "register {reg} is not WORKING {rounds} rounds after the link came back \
                         and no cause for a person is named: {why}; the node {mode}"
                    ),
                )
            }
        };
        let Some(row) = remedy(cause) else {
            self.no_remedy(reg, cause);
        };
        self.person.remedied.insert(reg, (row, rounds));
        self.apply(reg, row).await;
        true
    }
}

const P9: &str = "P9 (every stop that needs a person has a remedy that works)";

fn ruling_of(
    fiscal_number: String,
    hold: &Hold,
    ruling: Ruling,
    number: String,
    truthful: bool,
) -> Action {
    Action {
        name: ruling.name(),
        request: ActionRequest::ResolveOperatorPending {
            fiscal_number,
            reservation_id: hold.reservation_hex.clone(),
            resolution: ruling.resolution().into(),
            accepted_fiscal_number: (ruling == Ruling::Accepted).then_some(number),
            mac_seed: None,
        },
        ruled: Some((ruling, truthful)),
    }
}

/// The document and every later one of its offline session: `(id, type)`, by `lnd`.
async fn later_in_the_session(pool: &SqlitePool, document_id: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT lower(hex(fd.document_id)), fd.doc_type FROM fiscal_documents fd \
         JOIN fiscal_documents held ON lower(hex(held.document_id)) = ? \
          AND held.offline_session_id = fd.offline_session_id AND fd.lnd >= held.lnd \
         ORDER BY fd.lnd",
    )
    .bind(document_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

// ─── another program's document ───────────────────────────────────────────────────

/// A Z as another program writes it (made up): the register's number and taxpayer, windows-1251.
fn another_programs_z(fn_id: &str) -> Vec<u8> {
    let mut xml =
        format!("<?xml version='1.0' encoding='windows-1251'?><RQ V ='1'><DAT FN='{fn_id}' TN='")
            .into_bytes();
    xml.extend_from_slice(&[0xCF, 0xCD, b' ']);
    xml.extend_from_slice(
        b"12345678' DI='18' ZN='0' V='1'><Z NO='7'><M T='0' NM='x' SMI='0' SMO='0'/></Z>\
          <TS>20261212120000</TS></DAT><MAC>ab</MAC></RQ>",
    );
    xml
}

struct StubRawSigner;
impl prro_crypto::cms::RawSigner for StubRawSigner {
    fn sign_digest(&self, _digest: &[u8]) -> Result<Vec<u8>, prro_crypto::cms::SignerError> {
        Ok(vec![0u8; 64])
    }
}

/// An attached CMS around `content` over the committed test certificate, the signature stubbed.
fn attached_cms(content: &[u8]) -> Vec<u8> {
    prro_crypto::cms::CmsSigner {
        cert_der: include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/SELF_SIGNED_ENC_6929.cer"
        )),
        signer: &StubRawSigner,
        profile: prro_crypto::cms::CmsProfile::Dstu4145WithGost34311Pb,
    }
    .sign_with(
        content,
        prro_crypto::cms::CmsBuildOptions {
            attached: true,
            signing_time: Some(std::time::SystemTime::now()),
        },
    )
    .expect("an attached CMS over the committed test certificate")
    .cms_der
}
