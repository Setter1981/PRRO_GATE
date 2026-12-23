//! CS-3 S7-1 — `submit_authorized`: the SOLE production wire function (design §0/§2 Layer 3,
//! spec4b §6).
//!
//! It consumes an [`Authorization`] **by value**, verifies the envelope-hash rebind guard + the
//! full 5-binding echo (AO-2) BEFORE any wire I/O, performs EXACTLY ONE `send_chk_observed`, and
//! returns a post-wire [`AttemptObservation`]. Because the token is consumed, no wire-capable value
//! survives the call — the same authorization can never reach the wire twice (P2 Layer 3). A refusal
//! (rebind / binding mismatch) performs ZERO wire I/O.
//!
//! **LIVE since the S7-1 cutover (#336):** `stage_send::run` is the sole production caller —
//! this IS the one wire door.
//!
//! **Slice E1a — the resend door.** [`resubmit_held`] sends a held document's SAME stored bytes
//! again under a sealed [`ResendPermit`] (`delivery_reservation::authorize_resend`), with the same
//! two guards. Both doors reach the wire through the one private `wire` fn, so this file still
//! holds exactly one `send_chk_observed` call site.

use crate::db::repositories::delivery_reservation::{
    AttemptObservation, Authorization, ResendPermit,
};
use crate::services::write_path::shadow_map::map_send_reply;
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::{CheckAck, CheckEnvelope};
use crate::transports::dps::error::DpsError;
use crate::transports::dps::raw_reply::RawSendObservation;
use prro_domain::delivery::{DpsProtocolBinding, EnvelopeHash, SubmissionEvidence};
use prro_domain::enums::DocType;

/// The ONE `send_chk_observed` call site — reached only through [`submit_authorized`] (a first
/// send, under an [`Authorization`]) or [`resubmit_held`] (a held document's same bytes, under a
/// [`ResendPermit`]), each after its guards.
async fn wire(
    channel: &dyn DpsChannel,
    envelope: CheckEnvelope,
) -> (Result<CheckAck, DpsError>, RawSendObservation) {
    channel.send_chk_observed(envelope).await
}

/// Why [`submit_authorized`] refused BEFORE performing any wire I/O. Both variants guarantee ZERO
/// `send_chk_observed` calls — the token is dropped without ever reaching the channel.
#[derive(Debug)]
pub enum SubmitRefused {
    /// The envelope bytes do not hash to the token's `envelope_hash`: the bound bytes were re-bound
    /// after authorization (rebind guard, design §2 Layer 3).
    EnvelopeRebind,
    /// The port's live protocol binding differs from the token's authorized binding (AO-2 echo,
    /// spec4b §4). Checking only protocol id/version is insufficient — the FULL 5-binding is echoed.
    BindingMismatch,
}

/// Perform the sole authorized wire submission (design §0/§2 Layer 3).
///
/// - `channel` — the bound DPS channel; `send_chk_observed` is invoked EXACTLY once.
/// - `port_binding` — the channel's live immutable binding snapshot (the #4B `binding()` value);
///   AO-2 requires it to equal the token's authorized binding.
/// - `auth` — the sealed [`Authorization`], consumed by value.
/// - `envelope` — the already-bound signed wire envelope; `SHA256(check_sign)` must equal the
///   token's `envelope_hash`.
/// - `doc_type` — consumed only by the evidence map for the close/non-close (`-2/-15`) split.
///
/// On success returns the post-wire [`AttemptObservation`] (the authority-bearing value, carrying NO
/// wire capability) PLUS the byte-identical legacy `Result<CheckAck, DpsError>` (CS-3 S7-1 §Q2.1). The
/// caller routes the legacy result through `route_send_result` for the trace/audit drift-pin; the
/// `AttemptObservation` remains the sole value that can gate a (second) wire — which it cannot.
pub async fn submit_authorized(
    channel: &dyn DpsChannel,
    port_binding: &DpsProtocolBinding,
    auth: Authorization,
    envelope: CheckEnvelope,
    doc_type: DocType,
) -> Result<(AttemptObservation, Result<CheckAck, DpsError>), SubmitRefused> {
    // 1. Rebind guard — the wire bytes MUST hash to the authorized envelope hash (design §2 Layer 3).
    //    CS-3 S7-1 (B1): the FULL prost-`gen::Check` hash covering EVERY wire field (`CheckEnvelope::
    //    wire_hash`), NOT just `check_sign` — a `check_sign`-only guard left rro_fn / date_time /
    //    local_number / check_type / id_offline / id_cancel mutable between authorize and send.
    let computed = envelope.wire_hash();
    if &computed != auth.envelope_hash() {
        return Err(SubmitRefused::EnvelopeRebind);
    }

    // 2. AO-2 binding echo — the FULL 5-binding tuple (protocol id + contract + capability +
    //    endpoint), not just id/version. A mismatch returns before any wire I/O.
    let binding_ok = auth.dps_protocol_id() == port_binding.protocol_id.as_str()
        && auth.protocol_contract_version() == i64::from(port_binding.contract_version.0)
        && auth.capability_profile_version()
            == port_binding
                .capability_profile_version
                .map(|v| i64::from(v.0))
        && auth.endpoint_config_revision()
            == port_binding
                .endpoint_config_revision
                .map(|v| i64::from(v.0));
    if !binding_ok {
        return Err(SubmitRefused::BindingMismatch);
    }

    // Snapshot the authorized hash before the token is consumed (step 5) / the envelope is moved.
    let envelope_hash = EnvelopeHash(*auth.envelope_hash());

    // 3. The SOLE wire call. Post-`CALL_STARTED`, evidence is ALWAYS `Started` (SE-1) — even a crash
    //    surfaces as `Started{NoResponse(CrashedBeforeObservation)}`. The `legacy` arm is the
    //    byte-identical former `send_chk` result, surfaced (§Q2.1) so the caller can drive the
    //    trace/audit drift-pin via `route_send_result`; the authoritative evidence is
    //    `observation.evidence()`.
    let (legacy, observation) = wire(channel, envelope).await;

    // 4. Map the transport-minted evidence into the typed `SendResponse` and wrap it as `Started`
    //    over the authorized binding + hash (AO-2 holds by construction: the binding IS auth's).
    let response = map_send_reply(observation.evidence(), doc_type);
    let evidence = SubmissionEvidence::Started {
        response,
        binding: port_binding.clone(),
        envelope_hash,
    };

    // 5. Mint the post-wire observation, CONSUMING the token by value (P2 Layer 3). Surface the legacy
    //    result alongside for the caller's trace/audit routing (§Q2.1).
    Ok((
        AttemptObservation::from_authorization(auth, evidence),
        legacy,
    ))
}

/// Slice E1a — send a held document's SAME stored bytes again, under a [`ResendPermit`] consumed by
/// value (one permit, one wire call).
///
/// The two guards of [`submit_authorized`], against the permit, BEFORE any wire I/O:
///   1. the envelope must hash (`CheckEnvelope::wire_hash`) to the permit's envelope hash — the
///      hash the FIRST send recorded on the reservation ([`SubmitRefused::EnvelopeRebind`]);
///   2. the port's live protocol binding must equal the reservation's bound one, all four
///      components ([`SubmitRefused::BindingMismatch`]).
///
/// Returns the tax service's answer as is, with the transport-minted observation of the call (slice
/// E2: the caller reads from it whether the request never left, as the first send's evidence is
/// read). Nothing here touches the ledger: the attempt was recorded when the permit was minted
/// (`delivery_reservation::authorize_resend`), the caller closes it (`stage_send::resend_held`) and
/// the resolver judges the answer (`held_resolution`).
pub(crate) async fn resubmit_held(
    channel: &dyn DpsChannel,
    port_binding: &DpsProtocolBinding,
    permit: ResendPermit,
    envelope: CheckEnvelope,
) -> Result<(Result<CheckAck, DpsError>, RawSendObservation), SubmitRefused> {
    // 1. Same bytes as the first send — the full prost `gen::Check` hash, every wire field.
    if &envelope.wire_hash() != permit.envelope_hash() {
        return Err(SubmitRefused::EnvelopeRebind);
    }

    // 2. Same binding as the first send — the full tuple, as `submit_authorized` echoes it.
    let binding_ok = permit.dps_protocol_id() == port_binding.protocol_id.as_str()
        && permit.protocol_contract_version() == i64::from(port_binding.contract_version.0)
        && permit.capability_profile_version()
            == port_binding
                .capability_profile_version
                .map(|v| i64::from(v.0))
        && permit.endpoint_config_revision()
            == port_binding
                .endpoint_config_revision
                .map(|v| i64::from(v.0));
    if !binding_ok {
        return Err(SubmitRefused::BindingMismatch);
    }

    // 3. The wire. The permit was moved in and dies here: it cannot reach the wire twice.
    Ok(wire(channel, envelope).await)
}

/// Slice E2 — did a resend's request provably never leave? The first send's rule
/// (`delivery_reservation::is_never_left_evidence`) over the evidence the first send would record
/// for the same observation: the transport-minted reply mapped as [`submit_authorized`] maps it
/// (`map_send_reply`), as `Started` evidence over the same binding and envelope hash, its evidence
/// leaf's columns (`EvidenceDiscriminant::to_columns`, as `stage_send::run` reads them). Pure: the
/// caller (`stage_send::resend_held`) records the answer on the resend's own trace row.
pub(crate) fn resend_never_left(
    observation: &RawSendObservation,
    doc_type: DocType,
    port_binding: &DpsProtocolBinding,
    envelope_hash: [u8; 32],
) -> bool {
    let evidence = SubmissionEvidence::Started {
        response: map_send_reply(observation.evidence(), doc_type),
        binding: port_binding.clone(),
        envelope_hash: EnvelopeHash(envelope_hash),
    };
    let cols = prro_domain::delivery::evidence::EvidenceDiscriminant::from_evidence(&evidence)
        .to_columns();
    crate::db::repositories::delivery_reservation::is_never_left_evidence(
        Some(cols.kind),
        cols.text.as_deref(),
    )
}

/// [`resubmit_held`] for integration tests (the crate's `*_for_testing` seam pattern): its answer.
/// Production code calls [`resubmit_held`] only from `stage_send::resend_held` (pinned by
/// `tests/s7_p2_2_sole_seam.rs`).
#[cfg(any(test, feature = "test-support"))]
pub async fn resubmit_held_for_testing(
    channel: &dyn DpsChannel,
    port_binding: &DpsProtocolBinding,
    permit: ResendPermit,
    envelope: CheckEnvelope,
) -> Result<Result<CheckAck, DpsError>, SubmitRefused> {
    resubmit_held(channel, port_binding, permit, envelope)
        .await
        .map(|(answer, _observation)| answer)
}
