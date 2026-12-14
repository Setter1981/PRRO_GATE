//! The signer guard with the signer's role known (`enforce_signer_cashier_match_with_role`).
//!
//! Cashier roles: inside a shift every document but its close is the opener's alone — a sale,
//! a return, a cash advance AND service cash in / out, senior or not (operator decision
//! 2026-12-13, E39: the tax service refused a senior cashier's service cash in another's
//! shift; the 2026-12-06 senior exception for service cash is withdrawn). The guard is asked
//! directly here, so the rule is pinned on the guard itself and not only through the caller
//! that feeds it.

#![allow(dead_code)]

use prro::db::models::enums::{DocState, DocType, ShiftState};
use prro::db::models::ids::{CashierId, DocumentId, ShiftId};
use prro::db::repositories::fiscal_documents::SendInputs;
use prro::db::repositories::shifts::ShiftRow;
use prro::services::write_path::signer_guard::{
    enforce_signer_cashier_match, enforce_signer_cashier_match_with_role, SignerCashierMismatch,
};

fn cashier(id: &str) -> CashierId {
    CashierId::new(id).expect("valid cashier id")
}

fn sample_inputs(
    doc_type: DocType,
    signer: Option<CashierId>,
    shift_id: Option<ShiftId>,
) -> SendInputs {
    sample_inputs_with_fn(doc_type, signer, shift_id, "1234567890")
}

fn sample_inputs_with_fn(
    doc_type: DocType,
    signer: Option<CashierId>,
    shift_id: Option<ShiftId>,
    fn_id: &str,
) -> SendInputs {
    SendInputs {
        state: DocState::Signed,
        fiscal_number: fn_id.into(),
        lnd: 1,
        doc_type,
        business_ts: "2026-05-19T12:00:00Z".into(),
        backend_profile_id: "b1".into(),
        transport_profile_id: "t1".into(),
        offline_fiscal_no: None,
        document_id: DocumentId::new(),
        shift_id,
        signed_by_cashier_id: signer,
        // A.3 — chain fields; signer-guard tests don't exercise the advance.
        previous_hash: None,
        unsigned_xml_sha256: None,
        mac_recovery_attempts: 0,
        offline_dps_code: None,
        return_check_number: None,
    }
}

fn sample_shift(opened_by: CashierId) -> ShiftRow {
    sample_shift_with_fn(opened_by, "1234567890")
}

fn sample_shift_with_fn(opened_by: CashierId, fn_id: &str) -> ShiftRow {
    ShiftRow {
        shift_id: ShiftId::new(),
        fiscal_number: fn_id.into(),
        serial: None,
        state: ShiftState::Opened,
        cash_balance_kop: 0,
        opened_by_cashier_id: opened_by,
    }
}

/// MED-C3-1 helper: produce aligned `(SendInputs, ShiftRow)` so the
/// shift_id + fiscal_number + cashier reach the equality check.
fn aligned(doc_type: DocType, cashier_id: CashierId) -> (SendInputs, ShiftRow) {
    let shift = sample_shift(cashier_id.clone());
    let mut inputs = sample_inputs(doc_type, Some(cashier_id), Some(shift.shift_id));
    inputs.fiscal_number = shift.fiscal_number.clone();
    (inputs, shift)
}

/// A document of `doc_type` in the shift `opener` opened, signed by `signer`.
fn in_others_shift(doc_type: DocType, opener: &str, signer: &str) -> (SendInputs, ShiftRow) {
    let shift = sample_shift(cashier(opener));
    let mut inputs = sample_inputs(doc_type, Some(cashier(signer)), Some(shift.shift_id));
    inputs.fiscal_number = shift.fiscal_number.clone();
    (inputs, shift)
}

const SELLING: [DocType; 3] = [DocType::Sell, DocType::Return, DocType::CashAdvanceEpz];
const SERVICE_CASH: [DocType; 2] = [DocType::ServiceIn, DocType::ServiceOut];

/// The name is kept (the test inventory forbids renames); the answer is now NO — a senior
/// cashier's service cash in another's shift is refused like a sale (E39).
#[test]
fn a_senior_cashier_may_do_service_cash_in_anothers_shift() {
    for doc_type in SERVICE_CASH {
        let (inputs, shift) = in_others_shift(doc_type, "opener", "senior");
        match enforce_signer_cashier_match_with_role(&inputs, Some(&shift), true) {
            Err(SignerCashierMismatch::Mismatch {
                doc_type: refused,
                attempted_signer_id,
                expected_cashier_id,
                ..
            }) => {
                assert_eq!(refused, doc_type);
                assert_eq!(attempted_signer_id.as_str(), "senior");
                assert_eq!(expected_cashier_id.as_str(), "opener");
            }
            other => panic!("{doc_type:?}: got {other:?}"),
        }
    }
}

#[test]
fn a_senior_cashier_may_not_sell_return_or_advance_cash_in_anothers_shift() {
    for doc_type in SELLING {
        let (inputs, shift) = in_others_shift(doc_type, "opener", "senior");
        match enforce_signer_cashier_match_with_role(&inputs, Some(&shift), true) {
            Err(SignerCashierMismatch::Mismatch {
                doc_type: refused, ..
            }) => {
                assert_eq!(refused, doc_type)
            }
            other => panic!("{doc_type:?}: got {other:?}"),
        }
    }
}

#[test]
fn an_ordinary_cashier_may_do_neither_in_anothers_shift() {
    for doc_type in SELLING.into_iter().chain(SERVICE_CASH) {
        let (inputs, shift) = in_others_shift(doc_type, "opener", "other");
        assert!(
            matches!(
                enforce_signer_cashier_match_with_role(&inputs, Some(&shift), false),
                Err(SignerCashierMismatch::Mismatch { .. })
            ),
            "{doc_type:?}"
        );
    }
}

#[test]
fn the_opener_needs_no_role_for_anything() {
    for doc_type in SELLING.into_iter().chain(SERVICE_CASH) {
        for senior in [false, true] {
            let (inputs, shift) = in_others_shift(doc_type, "opener", "opener");
            assert_eq!(
                enforce_signer_cashier_match_with_role(&inputs, Some(&shift), senior),
                Ok(()),
                "{doc_type:?} senior={senior}"
            );
        }
    }
}

#[test]
fn the_role_does_not_excuse_a_missing_signer_or_a_foreign_shift() {
    // No signer named.
    let shift = sample_shift(cashier("opener"));
    let mut inputs = sample_inputs(DocType::ServiceIn, None, Some(shift.shift_id));
    inputs.fiscal_number = shift.fiscal_number.clone();
    assert!(matches!(
        enforce_signer_cashier_match_with_role(&inputs, Some(&shift), true),
        Err(SignerCashierMismatch::SignerIdMissing { .. })
    ));
    // The document belongs to another shift.
    let (inputs, _) = in_others_shift(DocType::ServiceIn, "opener", "senior");
    let another = sample_shift(cashier("opener"));
    assert!(matches!(
        enforce_signer_cashier_match_with_role(&inputs, Some(&another), true),
        Err(SignerCashierMismatch::ShiftIdMismatch { .. })
    ));
}

#[test]
fn without_a_role_the_guard_is_what_it_was() {
    for doc_type in SELLING.into_iter().chain(SERVICE_CASH) {
        for signer in ["opener", "other"] {
            let (inputs, shift) = in_others_shift(doc_type, "opener", signer);
            assert_eq!(
                enforce_signer_cashier_match(&inputs, Some(&shift)),
                enforce_signer_cashier_match_with_role(&inputs, Some(&shift), false),
                "{doc_type:?} {signer}"
            );
        }
    }
}
