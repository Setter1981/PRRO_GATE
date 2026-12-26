//! Typed error surface for the DPS gRPC transport.
//!
//! Eleven variants cover the failure modes a `DpsChannel` caller has
//! to make routing decisions on (retry now, fall back, mark FN
//! broken, escalate to operator, classify by-id-lookup outcome,
//! reject unsupported queries).  The categories are protocol-shape,
//! not error-source: a `tonic::Status::with_code(GRPC_UNAVAILABLE)`
//! and a TCP connect-refused both surface as `Transport`, because
//! the caller's response is the same — back off + retry. The one call
//! where the two differ and whose caller sees the error only is the
//! request for offline codes: [`DpsError::NeverLeft`].

use prro_domain::delivery::{DecodedResponseDigest, DpsReject, GrpcStatusDigest};
use thiserror::Error;

/// Errors returned by every `DpsChannel` method.
#[derive(Debug, Error)]
pub enum DpsError {
    /// Transport-level failure (TCP / TLS / DNS / per-call deadline /
    /// gRPC `Unavailable` / `DeadlineExceeded`).  Caller should back
    /// off and retry; the FN is not necessarily broken.
    ///
    /// Distinct from [`DpsError::Indeterminate`]: `Transport` means
    /// **no DPS envelope was received at all** — the channel itself
    /// failed before any application-level status could be decoded.
    ///
    /// **R1 — this also covers a reply with no *proven authenticated-peer
    /// provenance*.** A gRPC `Unauthenticated` / `PermissionDenied` over an
    /// UNPROVEN (plaintext) channel is routed here, NOT to
    /// [`DpsError::RemoteStatus`]: without a proven TLS peer the status could be
    /// forged, so no `AuthenticatedPeer` provenance may be claimed.  Only a
    /// TLS-proven channel promotes those two codes to `RemoteStatus`.
    #[error("DPS transport: {0}")]
    Transport(String),

    /// The connection could not be opened: not one byte of the request left. Made by
    /// `ask_offline_codes` ALONE, from the transport evidence a document's send gives beside its
    /// result (`NoResponse{LocalHandshakeFailure}`); every other call gives [`DpsError::Transport`]
    /// for it.
    #[error("DPS transport: {0}")]
    NeverLeft(String),

    /// The DPS peer responded over an established TLS session, but NOT
    /// with a DPS application envelope — e.g. a gRPC `Unauthenticated`
    /// or `PermissionDenied` status emitted by the WAF / gateway before
    /// any fiscal application logic ran.
    ///
    /// Distinct from [`DpsError::Transport`] (no response reached the
    /// peer at all — TCP / TLS / DNS / deadline) and from
    /// [`DpsError::Indeterminate`] (a parsed DPS envelope was received).
    ///
    /// `code` is the tonic `Code` debug string (e.g. `"Unauthenticated"`,
    /// `"PermissionDenied"`).  `message` carries the gRPC status message.
    ///
    /// **Routing — compatibility projection:** currently routes
    /// identically to `Transport` — `ErrorRetryable / TransientRetry`.
    /// This routing arm is a compatibility projection kept identical to
    /// `Transport`, but the slice is NOT behaviour-neutral overall: R1
    /// gated emission on proven TLS (a plaintext `Unauthenticated` now
    /// routes as `Transport`) and consumers (`last_chk_probe` /
    /// `kvt2_confirm` / `dps_error_class`) observe the distinct type.
    /// Slice E (classifier) will differentiate it into `ProbeRequired`
    /// once the full CS-3 surface is wired.  A separate match arm in
    /// `route_dps_error` ensures slice E can change it without touching
    /// the `Transport` arm.
    #[error("DPS remote status ({code}): {message}")]
    RemoteStatus {
        code: String,
        message: String,
        /// Digest of the raw gRPC status reply (code + message + details). The
        /// lossless raw-reply evidence (R3): a later Bridge maps this to
        /// `RemoteStatusEvidence` carrying the SAME digest, never a fabricated one.
        digest: GrpcStatusDigest,
    },

    /// A DPS response envelope was successfully decoded but the status
    /// code does not settle submission certainty — forward progress
    /// was observed on the wire yet the outcome (accepted / rejected)
    /// is unknown.  The canonical case is `ERROR_UNKNOWN (-4)` from
    /// `CheckResponse` / `StatusResponse` / `RroInfoResponse`.
    ///
    /// Distinct from [`DpsError::Transport`] (no envelope received)
    /// and [`DpsError::Server`] (a definitive non-OK server status).
    /// Slice A re-types `-4` here so later slices can distinguish
    /// "possibly submitted" from "definitely not sent" without parsing
    /// error message strings.
    ///
    /// `code` is the raw DPS status integer (`-4` for `ERROR_UNKNOWN`).
    /// `message` carries the server's textual explanation when present.
    #[error("DPS indeterminate (code={code}): {message}")]
    Indeterminate {
        code: i32,
        message: String,
        /// Digest of the parsed DPS response envelope. The lossless raw-reply
        /// evidence (R3): a later Bridge maps this to
        /// `SendIndeterminate::UnknownStatus` carrying the SAME digest, never a
        /// fabricated one.
        digest: DecodedResponseDigest,
    },

    /// Authorization-class server response, split by the application-
    /// level DPS status code so callers can route per-doc rejects
    /// (`-1`, `kind = DocumentReject`) separately from per-FN
    /// configuration failures (`-13` / `-14`,
    /// `kind = FiscalNumberNotRegistered`).  Retrying never helps; the
    /// caller's response depends on `kind` (reject the doc vs operator-
    /// escalate the FN).  See ADR-M3-A6 prereq + W0-3 §2.1 for the
    /// routing table that consumes `kind`.
    ///
    /// `kind` covers exactly the application-level CheckResponse /
    /// StatusResponse / RroInfoResponse status codes for which an
    /// authorization-class destination is documented.  Transport-level
    /// authentication failures (gRPC `Unauthenticated` /
    /// `PermissionDenied`) map to [`DpsError::RemoteStatus`] over a
    /// TLS-proven channel, or [`DpsError::Transport`] over a plaintext
    /// one (R1 trust boundary) — never `Authorization` (they have no
    /// DPS status code and would force a synthetic `code = 0` here).
    #[error("DPS authorization {kind:?} (code={code}): {message}")]
    Authorization {
        code: i32,
        kind: AuthorizationKind,
        message: String,
    },

    /// Server-side response decode failed (malformed protobuf, missing
    /// required field, status enum out of range).  Possibly an
    /// upstream contract drift — log loudly + treat as broken FN
    /// until investigated.
    #[error("DPS response decode: {0}")]
    Decode(String),

    /// DPS replied with a non-OK status code from one of the
    /// `CheckResponse::Status` / `StatusResponse::Status` /
    /// `RroInfoResponse::Status` enums (e.g. `ERROR_NOT_OPEN_SHIFT`,
    /// `ERROR_BAD_HASH_PREV`).  `code` is the raw enum value as
    /// emitted on the wire; `message` carries the server's textual
    /// explanation when present.
    #[error("DPS server status {code}: {message}")]
    Server { code: i32, message: String },

    /// `by_server_fiscal_no` absent path: server returned a
    /// well-formed response but no record exists for the FN
    /// (`response.id` empty / documented absent-shape).
    #[error("DPS lookup not found for the requested fiscal id")]
    NotFound,

    /// `by_server_fiscal_no` mismatch path (PRRO_GATE-5js): server's
    /// `lastChk` returned a fiscal id that does NOT match what the
    /// caller expected.  Distinct variant so callers can route this
    /// to a reconciliation flow without pattern-matching on
    /// `Server { code, .. }` substrings.
    #[error("DPS fiscal id mismatch: expected {expected_id}, server returned {actual_id}")]
    ServerFiscalIdMismatch {
        expected_id: String,
        actual_id: String,
    },

    /// Caller asked for a query method DPS does not implement (W0-1
    /// finding: `ByLocalIdentity` has no wire-level RPC; the only
    /// server-side lookup is `lastChk` + id-match).  Distinct from
    /// `NotFound` (which is a runtime outcome) and from `Internal`
    /// (which is a wrapper bug) — `QueryNotSupported` is a typed
    /// "this protocol does not offer that operation" signal.
    #[error("DPS does not support the requested query: {0}")]
    QueryNotSupported(&'static str),

    /// Wrapper-side bug or un-wired path.  Production callers should
    /// never see this; if they do, the channel is mis-configured.
    /// Used during W3 substrate phases for stub paths so they fail
    /// loudly without panicking.
    #[error("DPS wrapper internal: {0}")]
    Internal(String),
}

/// What a failed request for offline codes proves about the request — the classification of a
/// document's send (`prro_domain::delivery`: the evidence and `DpsReject::of_code`), read off the
/// error, which is all this call gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeRequestFailure<'a> {
    /// Not sent: the connection could not be opened.
    NeverLeft,
    /// Definitely refused, by this code.
    Refused { code: i32, message: &'a str },
    /// The tax service may have taken it: no answer after it was sent, or an answer that does not
    /// tell.
    MayHaveBeenTaken,
}

impl DpsError {
    /// See [`CodeRequestFailure`]. A code request closes no shift.
    pub fn code_request_failure(&self) -> CodeRequestFailure<'_> {
        match self {
            DpsError::NeverLeft(_) => CodeRequestFailure::NeverLeft,
            DpsError::Server { code, message } | DpsError::Authorization { code, message, .. }
                if DpsReject::of_code(*code, false).is_some() =>
            {
                CodeRequestFailure::Refused {
                    code: *code,
                    message,
                }
            }
            _ => CodeRequestFailure::MayHaveBeenTaken,
        }
    }
}

/// Sub-classification of [`DpsError::Authorization`] for routing.
///
/// Per ADR-M3-A6 prereq + W0-3 §2.1, M3a write-path routing splits
/// authorization-class server responses by intent:
/// - `DocumentReject` — the server rejected this specific document
///   (cert/signature did not verify the canonical envelope).  Live
///   stage-4-4b: `Sending → Rejected`.
/// - `FiscalNumberNotRegistered` — the FN itself is in a bad
///   registration state with DPS.  Live stage-4-4b:
///   `Sending → ErrorRetryable → RequiresManualReconciliation`.
///
/// `kind` is intentionally a closed set of application-level
/// authorization classes; transport-level gRPC `Unauthenticated` /
/// `PermissionDenied` does not belong here (no DPS status code, and
/// the corrective action is "back off + retry" not "reject doc" or
/// "rotate creds").  See [`DpsError::Authorization`] for the boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorizationKind {
    /// `-1` ERROR_VEREFY: per-document authorization failure.  The
    /// document's signature or content was rejected by DPS for this
    /// specific receipt; FN registration is intact.
    DocumentReject,
    /// `-13` ERROR_NOT_REGISTERED_RRO / `-14` ERROR_NOT_REGISTERED_SIGNER:
    /// per-FN configuration failure.  The FN row or its signer cert is
    /// not registered with DPS; operator must rotate / reconcile creds.
    FiscalNumberNotRegistered,
}
