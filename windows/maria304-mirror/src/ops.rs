//! One connection's frames → the operations 1C made, each with what the device answered.
//!
//! The device answers every command before 1C sends the next one; its answer is the frames it
//! sent between the two: `SOFT…` = refused, `DONE` / `READY` / data = accepted, nothing = no
//! answer. On a connection still open, a command whose answer has not ended yet (no `READY`, no
//! `SOFT…`, no later command) ends the cut: it and everything after it wait for the next pass.
//!
//! A receipt is `BCHN` (a return's reference, before its `PREP`), `PREP`, its content and a
//! close (`COMP` / `comp`) the device ACCEPTED. Only `PREP` begins one. Frames the device refused
//! inside a receipt are not part of the device's receipt: they are left out and listed. A refused
//! close leaves the receipt open (1C may close it again or cancel it). `CANC` ends it unmirrored.
//! Queries, the display, the drawer and other frames of no fiscal meaning between a receipt's
//! frames are not part of it.
//!
//! Content with no receipt open (a line, a modifier, a slip …) is a command on its own: it never
//! begins a receipt, so nothing after it is taken for a part of one. An empty `PSDt` (the
//! client's probe) carries nothing and is ignored. A close with no receipt open is a receipt the
//! recording does not hold whole — PARTIAL: it began before the recording or the connection.
//!
//! A shift command (`NREP`, `nrep`, `ZREP`, `NULL`, `CAIO`: [`is_shift_command`]) is always an
//! operation of its own. One the device accepted while a receipt stands open here says the device
//! has no receipt open: the receipt ends there, UNCLOSED, and the command follows it. One the
//! device refused, or did not answer, leaves the receipt open and is reported beside it.
//!
//! On a serial link (`frames`, "A serial link") lines can be missing in the middle: a HOLE. The
//! receipt open across it, and the command whose answer had not ended before it, end there as a
//! [`OpKind::Gap`] — what was in the hole is not guessed at — and what follows stands on its
//! own. The register's `READY` to a probe is not an answer to the command before the probe.

use maria304_driver::bridge::RawFrame;
use maria304_driver::protocol::Command;
use maria304_driver::session::canonical::{opcode_class, CashRounding, OpcodeClass};
use maria304_driver::session::opcodes::{self, Class};

use crate::frames::{Assembled, WireFrame};
use crate::spool::Dir;

/// What the device answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// `DONE`, `READY` or data; the data frames (not `WAIT`, `WRK`, `PRN`, `DONE`, `READY`).
    Accepted(Vec<String>),
    /// The `SOFT…` code.
    Refused(String),
    /// Nothing: the connection ended first.
    Silent,
}

/// One operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Op {
    /// The client frame that ended the operation: its number among the connection's client
    /// frames, from 0.
    pub frame: u64,
    /// Its spool time.
    pub ts: String,
    /// The cashier logged in on the device (`UPAS`, after the password) when it ended.
    pub cashier: Option<String>,
    pub kind: OpKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpKind {
    /// A receipt the device closed.
    Receipt {
        /// Its frames, the close last; none the device refused.
        frames: Vec<RawFrame>,
        /// The text of its `BCHN`, if any.
        return_ref: Option<String>,
        /// The data the device answered the close with.
        answer: Vec<String>,
        /// Begun before the recording or the connection.
        partial: bool,
        /// Frames of it the device refused: (opcode, code).
        dropped: Vec<(String, String)>,
    },
    /// A receipt cancelled (`CANC`).
    Cancelled,
    /// A receipt still open when the connection ended, or when the device accepted a shift
    /// command. Its frame is the receipt's own last one.
    Unclosed,
    /// A command on its own the device accepted.
    Command { text: String, answer: Vec<String> },
    /// A command the device refused.
    Refused { opcode: String, code: String },
    /// A command the device never answered.
    Unanswered { opcode: String },
    /// Lines of the recording are missing inside it: a receipt (its frame is the last one
    /// before the hole), or the command `what`.
    Gap { what: String },
}

/// A connection, cut into operations.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Grouped {
    pub ops: Vec<Op>,
    /// Client frames before this number are settled: in an operation above, or of no fiscal
    /// meaning and outside any receipt still unfinished.
    pub settled: u64,
    /// Client frames of no fiscal meaning: (frame number, opcode).
    pub ignored: Vec<(u64, String)>,
}

struct OpenReceipt {
    frames: Vec<RawFrame>,
    return_ref: Option<String>,
    dropped: Vec<(String, String)>,
    first: u64,
    /// Its last frame so far — number, time, cashier: where it ends if it is never closed.
    last: (u64, String, Option<String>),
    /// Shift commands the device refused (or did not answer) while it was open. They wait for
    /// the receipt's end, so that nothing of an open receipt counts as dealt with before.
    beside: Vec<Op>,
}

impl OpenReceipt {
    /// The receipt never closed, then the commands beside it — in the order of their frames.
    fn unclosed(self) -> impl Iterator<Item = Op> {
        self.ended(OpKind::Unclosed)
    }

    /// The receipt, ended as `kind` at its last frame, and the commands beside it.
    fn ended(self, kind: OpKind) -> impl Iterator<Item = Op> {
        let (frame, ts, cashier) = self.last;
        let ended = Op {
            frame,
            ts,
            cashier,
            kind,
        };
        let mut ops = self.beside;
        ops.push(ended);
        ops.sort_by_key(|op| op.frame);
        ops.into_iter()
    }
}

/// A command that opens or closes the shift, reports it, or moves service cash. The device takes
/// one between receipts only, so it is never part of a receipt and never lost in one.
fn is_shift_command(opcode: &str) -> bool {
    matches!(opcode, "NREP" | "nrep" | "ZREP" | "NULL" | "CAIO")
}

fn raw(text: &str) -> RawFrame {
    RawFrame {
        opcode: text.chars().take(4).collect(),
        body: text.chars().skip(4).collect(),
    }
}

fn answer_of(frames: &[&WireFrame]) -> Answer {
    let texts: Vec<String> = frames
        .iter()
        .map(|frame| frame.text.trim_end_matches('\0').to_owned())
        .collect();
    if let Some(code) = texts.iter().find(|text| text.starts_with("SOFT")) {
        return Answer::Refused(code.clone());
    }
    let ended = texts.iter().any(|text| text == "DONE" || text == "READY");
    let data: Vec<String> = texts
        .into_iter()
        .filter(|text| !matches!(text.as_str(), "WAIT" | "WRK" | "PRN" | "DONE" | "READY"))
        .collect();
    if ended || !data.is_empty() {
        Answer::Accepted(data)
    } else {
        Answer::Silent
    }
}

/// How far the device was allowed to round the cash along the connection: from client frame
/// number `.0` on, at most `.1` kopecks (`None`: not at all). Before the first entry: not at all.
pub fn cash_rounding(frames: &[WireFrame]) -> Vec<(u64, Option<u64>)> {
    let mut out = Vec::new();
    let mut rounding = CashRounding::default();
    let mut number = 0;
    let mut rest = frames;
    while let Some(start) = rest.iter().position(|frame| frame.dir == Dir::C2d) {
        let (command, after) = (&rest[start], &rest[start + 1..]);
        let end = after
            .iter()
            .position(|frame| frame.dir == Dir::C2d)
            .unwrap_or(after.len());
        if matches!(opcodes::name_of(&command.text), "SZKR" | "PZKR") {
            let replies: Vec<&WireFrame> = after[..end].iter().collect();
            if let Answer::Accepted(data) = answer_of(&replies) {
                rounding.follow(&command.text);
                data.iter().for_each(|text| rounding.follow(text));
                out.push((number, rounding.limit()));
            }
        }
        number += 1;
        rest = &after[end..];
    }
    out
}

/// The rounding allowed at client frame `frame`, from [`cash_rounding`]'s list.
pub fn cash_rounding_at(list: &[(u64, Option<u64>)], frame: u64) -> Option<u64> {
    let after = list.partition_point(|(from, _)| *from <= frame);
    list[..after].last().and_then(|(_, limit)| *limit)
}

/// Leave out of `replies` — the device's frames between a command and the next one — its `READY`
/// to each probe sent among them: the last ones, for it answers in order.
fn without_probe_answers(replies: &mut Vec<&WireFrame>, probes: &[u64], from: u64, to: u64) {
    let among = || probes.iter().filter(|n| (from..to).contains(*n));
    let Some(first) = among().next() else {
        return;
    };
    for _ in among() {
        match replies.last() {
            Some(reply) if reply.text == "READY" && reply.n > *first => replies.pop(),
            _ => break,
        };
    }
}

/// Cut one connection's frames into operations. `closed`: the connection ended.
pub fn group(assembled: &Assembled, closed: bool) -> Grouped {
    let frames = &assembled.frames;
    let client: Vec<usize> = frames
        .iter()
        .enumerate()
        .filter(|(_, frame)| frame.dir == Dir::C2d)
        .map(|(position, _)| position)
        .collect();
    let mut out = Grouped::default();
    let mut receipt: Option<OpenReceipt> = None;
    let mut pending_bchn: Option<(u64, String)> = None;
    let mut cashier: Option<String> = None;
    let mut waiting = false;
    for (number, &position) in client.iter().enumerate() {
        let k = number as u64;
        let next = client.get(number + 1).copied();
        let frame = &frames[position];
        let next_n = next.map_or(u64::MAX, |next| frames[next].n);
        // A hole between this command and the next one.
        let hole = assembled
            .holes
            .iter()
            .find(|hole| (frame.n..next_n).contains(&hole.from));
        let mut replies: Vec<&WireFrame> = frames[position + 1..next.unwrap_or(frames.len())]
            .iter()
            .filter(|frame| frame.dir == Dir::D2c)
            // Past a hole: the answer to a command that may be in it.
            .filter(|frame| hole.is_none_or(|hole| frame.n < hole.from))
            .collect();
        without_probe_answers(&mut replies, &assembled.probes, frame.n, next_n);
        let answered = replies
            .iter()
            .any(|r| r.text.starts_with("READY") || r.text.starts_with("SOFT"));
        if !(closed || next.is_some() || hole.is_some() || answered) {
            waiting = true;
            break;
        }
        let answer = answer_of(&replies);
        let text = frame.text.as_str();
        let opcode: String = text.chars().take(4).collect();
        let op = |kind| Op {
            frame: k,
            ts: frame.ts.clone(),
            cashier: cashier.clone(),
            kind,
        };
        let not_done = |answer: &Answer| match answer {
            Answer::Refused(code) => OpKind::Refused {
                opcode: opcode.clone(),
                code: code.clone(),
            },
            _ => OpKind::Unanswered {
                opcode: opcode.clone(),
            },
        };
        let class = opcode_class(&opcode);
        if hole.is_some() && !answered {
            // What the device answered is in the hole.
            if opcodes::ignored(text) {
                if opcode == "UPAS" {
                    cashier = None;
                }
                out.ignored.push((k, opcode));
            } else {
                match receipt.as_mut() {
                    Some(open) if is_shift_command(&opcode) => {
                        open.beside.push(op(OpKind::Gap { what: opcode }));
                    }
                    // Ended below, with this frame its last.
                    Some(open) => open.last = (k, frame.ts.clone(), cashier.clone()),
                    None => {
                        pending_bchn = None;
                        out.ops.push(op(OpKind::Gap { what: opcode }));
                    }
                }
            }
        } else if is_shift_command(&opcode) {
            if matches!(answer, Answer::Accepted(_)) {
                if let Some(open) = receipt.take() {
                    out.ops.extend(open.unclosed());
                }
            }
            let kind = match &answer {
                Answer::Accepted(data) => OpKind::Command {
                    text: text.to_owned(),
                    answer: data.clone(),
                },
                answer => not_done(answer),
            };
            match receipt.as_mut() {
                Some(open) => open.beside.push(op(kind)),
                None => out.ops.push(op(kind)),
            }
        } else if opcodes::ignored(text) {
            // No part of the receipt — but what was printed in it goes along, for the
            // translator to name in its notes.
            if let (Some(open), Answer::Accepted(_)) = (receipt.as_mut(), &answer) {
                if opcodes::find(&opcode).is_some_and(|group| group.class == Class::NonFiscal) {
                    open.frames.push(raw(text));
                }
            }
            if opcode == "UPAS" {
                cashier = match (&answer, Command::parse_text(text)) {
                    (Answer::Accepted(_), Command::Upas { cashier_id, .. }) => {
                        Some(cashier_id.trim().to_owned())
                    }
                    (Answer::Accepted(_), _) => cashier.clone(),
                    _ => None,
                };
            }
            out.ignored.push((k, opcode));
        } else if let Some(open) = receipt.as_mut() {
            match (class, &answer) {
                (OpcodeClass::ReceiptClose, Answer::Accepted(data)) => {
                    open.frames.push(raw(text));
                    let open = receipt.take().expect("a receipt is open");
                    out.ops.extend(open.beside);
                    out.ops.push(op(OpKind::Receipt {
                        frames: open.frames,
                        return_ref: open.return_ref,
                        answer: data.clone(),
                        partial: false,
                        dropped: open.dropped,
                    }));
                }
                (OpcodeClass::ReceiptCancel, Answer::Accepted(_)) => {
                    let open = receipt.take().expect("a receipt is open");
                    out.ops.extend(open.beside);
                    out.ops.push(op(OpKind::Cancelled));
                }
                (_, Answer::Accepted(_)) => {
                    if class == OpcodeClass::ReturnReference && open.return_ref.is_none() {
                        open.return_ref = Some(text.chars().skip(4).collect());
                    }
                    open.frames.push(raw(text));
                    open.last = (k, frame.ts.clone(), cashier.clone());
                }
                (_, Answer::Refused(code)) => open.dropped.push((opcode, code.clone())),
                (_, Answer::Silent) => open.dropped.push((opcode, "no answer".to_owned())),
            }
        } else {
            match (class, &answer) {
                (OpcodeClass::ReturnReference, Answer::Accepted(_)) => {
                    pending_bchn = Some((k, text.chars().skip(4).collect()));
                }
                (OpcodeClass::ReceiptCancel, Answer::Accepted(_)) => {
                    // 1C cancels defensively; with no receipt open nothing is lost.
                    pending_bchn = None;
                    out.ignored.push((k, opcode));
                }
                (OpcodeClass::ReceiptOpen, Answer::Accepted(_)) => {
                    let mut open = OpenReceipt {
                        frames: Vec::new(),
                        return_ref: None,
                        dropped: Vec::new(),
                        first: k,
                        last: (k, frame.ts.clone(), cashier.clone()),
                        beside: Vec::new(),
                    };
                    if let Some((first, reference)) = pending_bchn.take() {
                        open.frames.push(RawFrame {
                            opcode: "BCHN".to_owned(),
                            body: reference.clone(),
                        });
                        open.return_ref = Some(reference);
                        open.first = first;
                    }
                    open.frames.push(raw(text));
                    receipt = Some(open);
                }
                (OpcodeClass::ReceiptClose, Answer::Accepted(data)) => {
                    out.ops.push(op(OpKind::Receipt {
                        frames: vec![raw(text)],
                        return_ref: None,
                        answer: data.clone(),
                        partial: true,
                        dropped: Vec::new(),
                    }));
                }
                (OpcodeClass::ReceiptContent, Answer::Accepted(_)) if text.trim() == "PSDt" => {
                    out.ignored.push((k, opcode));
                }
                (OpcodeClass::ReceiptContent | OpcodeClass::Other, Answer::Accepted(data)) => {
                    out.ops.push(op(OpKind::Command {
                        text: text.to_owned(),
                        answer: data.clone(),
                    }));
                }
                (_, answer) => out.ops.push(op(not_done(answer))),
            }
        }
        if hole.is_some() {
            let gap = |what: &str| OpKind::Gap {
                what: what.to_owned(),
            };
            if let Some(open) = receipt.take() {
                out.ops.extend(open.ended(gap("receipt")));
            }
            if pending_bchn.take().is_some() {
                out.ops.push(Op {
                    frame: k,
                    ts: frame.ts.clone(),
                    cashier: cashier.clone(),
                    kind: gap("BCHN"),
                });
            }
        }
        out.settled = match (&receipt, &pending_bchn) {
            (Some(open), _) => open.first,
            (None, Some((first, _))) => *first,
            (None, None) => k + 1,
        };
    }
    if closed && !waiting {
        if let Some(open) = receipt {
            out.ops.extend(open.unclosed());
        }
        out.settled = client.len() as u64;
    }
    out
}
