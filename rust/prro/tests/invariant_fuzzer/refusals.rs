//! The refusal's CODE (bd `PRRO_GATE-s3yt`): what the cash program is told decides what it does — the
//! same key again, a new key, or a person — so "the gateway refused, and so did the model" is not
//! enough. The code is read out of the interpreter's answer here and held to the one the model
//! derives from its own state.

use prro::db::models::enums::{DocType, NodeMode, OfflineSessionState, ShiftState};

use crate::interp::{cover, RealOutcome};
use crate::model::{paid_refusal, RefModel};
use crate::op::{L5Kind, Op, Stage, WireResponse};

/// What a step's request is answered, as the model has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Taken: a document, a report — or the step's own crash cut the answer off.
    Taken,
    /// Refused with this code.
    Code(&'static str),
    /// The interpreter sends nothing in this mode of the node, and says so in its own words.
    NotSent,
    /// No request of a cash program or of the automatic Z: a loop, a start, a person, the clock.
    NotARequest,
    /// The model cannot name the code — one of [`EXEMPT`].
    Exempt(&'static str),
}

/// A row already `DONE` run through the write path again: a repeat of a key never gets there in
/// production (the ingress answers it from the ledger), so the code it would meet is nobody's.
const REPLAYED_ROW: &str = "a DONE row run again";
/// The stages are run by hand up to the crash: nobody is answered.
const STAGES_BY_HAND: &str = "a crash between the stages";
/// Held to its first answer where it is sent (`interp::rounded_repeat`, P15).
const REPEAT_OF_A_KEY: &str = "the same key again";

/// Every exemption, with the most of a hundred answered steps it may take in a lane: more, and the
/// lane is red — an exemption does not grow unseen.
pub const EXEMPT: [(&str, u64); 3] = [
    (REPLAYED_ROW, 10),
    (STAGES_BY_HAND, 10),
    (REPEAT_OF_A_KEY, 10),
];

/// What the request of `op` is answered on a register in this state (before the step).
pub fn expected(model: &RefModel, op: &Op) -> Answer {
    match op {
        Op::AdvanceClock(_)
        | Op::Basket(_)
        | Op::Deregister
        | Op::Reboot
        | Op::RepeatReboot
        | Op::GoOnline(_)
        | Op::Drain(_)
        | Op::RepeatDrain
        | Op::GoOnlineWithoutBacklog
        | Op::Replenish(_)
        | Op::HeldResolve(_)
        | Op::OperatorComplete(_) => Answer::NotARequest,
        Op::DuplicateIdemKey => Answer::Exempt(REPLAYED_ROW),
        Op::RoundedRepeat { .. } => Answer::Exempt(REPEAT_OF_A_KEY),
        Op::Crash(Stage::Send | Stage::Kvt1) | Op::CrashSend(_) => {
            of_a_request(model, op, DocType::Sell)
        }
        Op::Crash(_) => Answer::Exempt(STAGES_BY_HAND),
        Op::XReport => model.x_report_refusal().map_or(Answer::Taken, Answer::Code),
        // Not due: under 24 h, no shift a Z may be taken on, or its receipts are not settled — asked
        // again at the next tick. Due, it is a Z like any other.
        Op::AutoZTick => match model.auto_z_equivalent() {
            Some(_) if !model.has_z_quiescence_blocker() => {
                of_a_request(model, op, DocType::ZReport)
            }
            _ => Answer::Code("NotDue"),
        },
        // The interpreter's hand moves the state first (never of a register that is over).
        Op::SellWithClosedShift => {
            let mut forced = model.clone();
            forced.shift_state = ShiftState::Closed;
            of_a_request(&forced, op, DocType::Sell)
        }
        Op::OfflineSellDuringGoingOnline => {
            let mut forced = model.clone();
            if !matches!(
                model.mode,
                NodeMode::StopMode | NodeMode::Blocked | NodeMode::Deregistered
            ) {
                forced.mode = NodeMode::GoingOnline;
            }
            of_a_request(&forced, op, DocType::Sell)
        }
        Op::L5Probe(kind) if model.mode == NodeMode::Online && *kind != L5Kind::Valid => {
            Answer::Code(match kind {
                L5Kind::OverCap => "CashCapExceeded",
                L5Kind::ZeroPrice => "ZeroPriceLine",
                L5Kind::ZeroPayment => "ZeroPaymentAmount",
                L5Kind::Underpaid | L5Kind::Valid => "UnderpaymentRefused",
            })
        }
        Op::OnlineZReport(_) if model.mode == NodeMode::Online => {
            of_a_request(model, op, DocType::ZReport)
        }
        Op::OfflineZReport if model.mode == NodeMode::Offline => {
            of_a_request(model, op, DocType::ZReport)
        }
        // The conversion's refusals come before anything of the register is asked: an empty drawer
        // is `CASH_INSUFFICIENT` on a stopped and on a deregistered register too.
        _ => match (
            paid_refusal(op, model.drawer_as_read()),
            model.time_judged_doc(op),
        ) {
            (Some(code), _) => Answer::Code(code),
            (None, Some(doc)) => of_a_request(model, op, doc),
            (None, None) => Answer::NotSent,
        },
    }
}

/// A request for `doc`: the register's refusals in the model's order, the time limits last of them;
/// then what is refused only after the document was signed.
fn of_a_request(model: &RefModel, op: &Op, doc: DocType) -> Answer {
    let signed_and_refused = || match model.mode {
        NodeMode::Online => {
            let first = op.wire_script().and_then(|script| script.0.first());
            matches!(
                first,
                Some(WireResponse::Reject | WireResponse::NotRegistered)
            )
            .then_some("FISCAL_REJECTED")
        }
        _ => (model.session != Some(OfflineSessionState::Open))
            .then_some("OFFLINE_NO_ACTIVE_SESSION"),
    };
    model
        .refusal_besides_the_limits(doc, model.cash_out_of(op))
        .or_else(|| model.time_refusal_for(op))
        .or_else(signed_and_refused)
        .map_or(Answer::Taken, Answer::Code)
}

/// The gateway's answer to a step is the one the model expected, by its code.
pub fn check(expected: Answer, real: &RealOutcome, op: &Op) {
    let refused = match real {
        RealOutcome::Refused(answer) => Some(answer.as_str()),
        _ => None,
    };
    let code = refused.and_then(code_of_answer);
    let name = first_word(&format!("{op:?}"));
    match expected {
        Answer::NotARequest => {}
        Answer::Exempt(why) => cover(format!("{EXEMPTED}{why}")),
        Answer::NotSent => assert!(
            refused.is_some() && code.is_none(),
            "the refusal's code on {op:?}: the interpreter was to send nothing, but {real:?}"
        ),
        Answer::Taken => {
            assert!(
                refused.is_none(),
                "the refusal's code on {op:?}: the model takes the request, production answered \
                 {real:?}"
            );
            cover(format!("{JUDGED}{name}: taken"));
        }
        Answer::Code(expected) => {
            assert_eq!(
                code.as_deref(),
                Some(expected),
                "the refusal's code on {op:?} (left: told, right: the model's) — {real:?}"
            );
            cover(format!("{JUDGED}{name}: {expected}"));
        }
    }
}

const EXEMPTED: &str = "answer exempt: ";
const JUDGED: &str = "answer judged: ";

/// The run's counters, and [`EXEMPT`]'s shares held. A handful of steps says nothing of a share.
pub fn print_and_hold_the_exemptions(lane: &str) {
    let met = crate::interp::coverage();
    let of = |prefix: &str| -> u64 {
        let ours = met.iter().filter(|(label, _)| label.starts_with(prefix));
        ours.map(|(_, n)| *n as u64).sum()
    };
    let (judged, exempted) = (of(JUDGED), of(EXEMPTED));
    for (label, n) in met.iter().filter(|(label, _)| label.starts_with("answer ")) {
        eprintln!("TRACE {lane} {n:>6}  {label}");
    }
    eprintln!("TRACE {lane}: {judged} answers judged, {exempted} exempt");
    let all = judged + exempted;
    for (why, percent) in EXEMPT {
        let n = of(&format!("{EXEMPTED}{why}"));
        assert!(
            all < 1_000 || n * 100 <= all * percent,
            "{lane}: {n} of {all} answers are exempt from the code check as {why:?} — more than \
             {percent} in a hundred"
        );
    }
}

/// The code the cash program is told, read out of an interpreter's `Refused` text — the write
/// path's error printed with `Debug`, the handler's own code, or the automatic Z's outcome. A
/// conversion's refusal reads as its variant's name (`paid_refusal` names it the same way). `None`:
/// the text names none — the interpreter's own words, no request was made.
///
/// The table is written out here, not taken from production's (`inline_map::code_of`): a code
/// renamed there turns the lanes red.
pub fn code_of_answer(answer: &str) -> Option<String> {
    let told = |code: &str| Some(code.to_string());
    if let Some(outcome) = answer.strip_prefix("auto-Z: ") {
        quoted_after(outcome, "code: \"").or_else(|| (outcome == "NotDue").then(|| outcome.into()))
    } else if let Some((_, after)) = answer.split_once("refused: ") {
        Some(first_word(after))
    } else {
        match first_word(answer).as_str() {
            "ShiftGuardRefused" | "OfflineRefused" | "Internal" => {
                quoted_after(answer, "code: \"")
            }
            "ShiftNotOpen" => told("NO_OPEN_SHIFT"),
            "DpsRejected" => told("FISCAL_REJECTED"),
            "CashierShiftOpenElsewhere" => told("CASHIER_SHIFT_OPEN_ELSEWHERE"),
            "OfflineCodesTooFewForShift" => told("OFFLINE_CODES_TOO_FEW_FOR_SHIFT"),
            "OfflineCodesTooFewToClose" => told("OFFLINE_CODES_TOO_FEW_TO_CLOSE"),
            "SignFailure" => told("SIGN_FAILED"),
            "ZSurfaceNotReady" => told("Z_SURFACE_NOT_READY"),
            "NotImplemented" => told("NOT_IMPLEMENTED"),
            _ => None,
        }
    }
}

fn first_word(text: &str) -> String {
    text.chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

fn quoted_after(text: &str, mark: &str) -> Option<String> {
    let (_, after) = text.split_once(mark)?;
    Some(after.split('"').next().unwrap_or_default().to_string())
}

#[test]
fn the_code_is_read_out_of_every_kind_of_answer() {
    for (answer, code) in [
        (
            "OfflineRefused { request_id: [1], code: \"NODE_BLOCKED\" }",
            Some("NODE_BLOCKED"),
        ),
        (
            "ShiftGuardRefused { request_id: [1], code: \"NO_OPEN_SHIFT\" }",
            Some("NO_OPEN_SHIFT"),
        ),
        ("ShiftNotOpen { request_id: [1] }", Some("NO_OPEN_SHIFT")),
        (
            "DpsRejected { request_id: [1], server_refusal: Some(ServerRefusal { code: -2 }) }",
            Some("FISCAL_REJECTED"),
        ),
        ("x-report refused: NO_OPEN_SHIFT", Some("NO_OPEN_SHIFT")),
        ("422 refused: CASH_INSUFFICIENT", Some("CASH_INSUFFICIENT")),
        (
            "convert refused: CashInsufficient { need_kop: 1 }",
            Some("CashInsufficient"),
        ),
        ("auto-Z: NotDue", Some("NotDue")),
        (
            "auto-Z: Escalated { code: \"FISCAL_REJECTED\" }",
            Some("FISCAL_REJECTED"),
        ),
        ("OnlineEpz: node not Online", None),
    ] {
        assert_eq!(code_of_answer(answer).as_deref(), code, "{answer}");
    }
}
