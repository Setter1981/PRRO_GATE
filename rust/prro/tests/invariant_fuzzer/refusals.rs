//! The refusal's CODE (bd `PRRO_GATE-s3yt`): what the cash program is told decides what it does — the
//! same key again, a new key, or a person — so "the gateway refused, and so did the model" is not
//! enough. The code is read out of the interpreter's answer here and held to the one the model
//! derives from its own state.

use crate::interp::{cover, RealOutcome};
use crate::model::RefModel;

/// An X report answers exactly where the model says so, and is refused with the model's code
/// elsewhere ([`RefModel::x_report_refusal`]; it moves nothing, so the state after it is the state
/// it was asked in).
pub fn check_x(model: &RefModel, real: &RealOutcome) {
    let state = model.shift_state;
    let told = match real {
        RealOutcome::XReport { .. } => None,
        RealOutcome::Refused(answer) => {
            Some(code_of_answer(answer).unwrap_or_else(|| panic!("an X report: {answer}")))
        }
        other => panic!("an X report over a shift {state:?} was answered {other:?}"),
    };
    let expected = model.x_report_refusal();
    assert_eq!(
        told.as_deref(),
        expected,
        "an X report over a shift {state:?} (left: the refusal, None — it answered; right: the model)"
    );
    cover(format!("X over {state:?}: {}", expected.unwrap_or("answered")));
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
