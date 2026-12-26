//! `GrpcDpsChannel` — production `DpsChannel` impl backed by a tonic
//! `ChkIncomeServiceClient`.
//!
//! Holds ONE long-lived `tonic::transport::Channel` (Arc-cloning is
//! cheap; HTTP/2 connections are reused across calls).  Per-call we
//! clone the channel into a fresh `ChkIncomeServiceClient` rather than
//! locking a shared client behind a `Mutex` — tonic clients are
//! designed for this idiom.
//!
//! C3 (this commit) wires the real RPC method bodies + the
//! `tonic::Status` → `DpsError` mapping.  C4 lands the native tonic
//! mock server + integration tests covering the 5 error categories +
//! ByServerFiscalNo match/mismatch/absent triple.

use std::time::Duration;

use async_trait::async_trait;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tonic::Status;

use super::channel::DpsChannel;
use super::digest_framing::{DigestFramer, MsgType};
use super::dto::{
    decode_offline_codes, observe_check_reply, try_decode_check_response,
    try_decode_rro_info_response, try_decode_status_response, CheckAck, CheckEnvelope,
    CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use super::error::DpsError;
use super::gen::chk_income_service_client::ChkIncomeServiceClient;
use super::raw_reply::{
    RawSendObservation, RawSendReply, RawSendReplyKind, TransportAbsence, WireDiagnostics,
};
use prro_domain::delivery::{BoundedText, GrpcStatusDigest, NoResponseCause};

/// Whether this channel proved TLS peer-authentication at connect time (R1).
///
/// Gates the CS-3 Slice A′ trust boundary: a gRPC `Unauthenticated` /
/// `PermissionDenied` status may only be surfaced as [`DpsError::RemoteStatus`]
/// (which the domain reads as `AuthenticatedPeer` provenance) when the channel is
/// `TlsProven`.  Over an `Unproven` (plaintext) channel a MITM could forge those
/// statuses, so they collapse to [`DpsError::Transport`] — no authenticated-peer
/// claim without a proven TLS peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerAuth {
    /// The endpoint scheme parsed as `https` and the channel carries the TLS config, so
    /// EVERY connection it makes — the eager one, any later reconnect, or the first dial of
    /// a lazy channel — authenticates the peer in the TLS handshake before a reply can
    /// arrive.
    TlsProven,
    /// Plaintext (`http`) or otherwise non-TLS transport — the peer identity is
    /// NOT authenticated; no `AuthenticatedPeer` provenance may be claimed.
    Unproven,
}

/// Long-lived gRPC client to a single DPS endpoint.
///
/// Construct with [`GrpcDpsChannel::connect`].  The held `Channel` is
/// cheaply `Clone` (it wraps an `Arc` over the underlying HTTP/2
/// connection pool); per-call we clone it into a fresh
/// `ChkIncomeServiceClient` rather than locking a shared client behind
/// a `Mutex` — tonic clients are designed for this idiom.
#[derive(Debug, Clone)]
pub struct GrpcDpsChannel {
    /// Endpoint URI as supplied to `connect`, kept for diagnostics.
    /// Not used on the hot path — the live HTTP/2 state lives in
    /// `channel`.
    #[allow(dead_code)] // diagnostic logging surface — wired in M3 ops layer
    endpoint: String,
    /// Default per-call deadline.  Applied at TWO layers:
    ///   1. `Endpoint::timeout` at construction (covers connect /
    ///      handshake / generic transport-level stalls).
    ///   2. `tonic::Request::set_timeout` on every per-call request
    ///      (writes the `grpc-timeout` HTTP/2 metadata header that
    ///      tonic 0.12 honours as the gRPC deadline; without this
    ///      the server has no deadline visibility and a hung server
    ///      could keep the call open past `Endpoint::timeout`).
    request_timeout: Duration,
    channel: Channel,
    /// TLS trust fact for this channel (R1) — gates `RemoteStatus` emission.
    peer_auth: PeerAuth,
}

impl GrpcDpsChannel {
    /// Open a long-lived channel to `endpoint` (e.g.
    /// `https://cabinet.tax.gov.ua:9443`).  Eagerly establishes the
    /// HTTP/2 connection so a misconfigured endpoint surfaces a
    /// typed `DpsError::Transport` at construction time instead of
    /// on the first RPC.  Validates the URI and configures the
    /// default per-call deadline.
    pub async fn connect(endpoint: &str, request_timeout: Duration) -> Result<Self, DpsError> {
        let (ep, peer_auth) = Self::endpoint_for(endpoint, request_timeout)?;
        let channel = ep
            .connect()
            .await
            .map_err(|e| DpsError::Transport(format!("connect: {e}")))?;
        Ok(Self {
            endpoint: endpoint.to_string(),
            request_timeout,
            channel,
            peer_auth,
        })
    }

    /// Build the channel WITHOUT dialling: the first RPC establishes the connection, and a
    /// failed dial surfaces on that RPC as `DpsError::Transport` — the same thing a channel
    /// built by [`Self::connect`] does after it loses its connection.
    ///
    /// For the one caller that must come up while DPS is unreachable (the runtime
    /// supervisor: a register rebooted during an outage still has to sell offline). The
    /// endpoint is validated and TLS is configured exactly as in `connect`, so a malformed
    /// endpoint is still refused here, at construction.
    ///
    /// Must be called from within a Tokio runtime (tonic spawns the channel's worker).
    pub fn connect_lazy(endpoint: &str, request_timeout: Duration) -> Result<Self, DpsError> {
        let (ep, peer_auth) = Self::endpoint_for(endpoint, request_timeout)?;
        Ok(Self {
            endpoint: endpoint.to_string(),
            request_timeout,
            channel: ep.connect_lazy(),
            peer_auth,
        })
    }

    /// The validated, TLS-configured endpoint and its trust fact — shared by the eager and
    /// the lazy constructor so the two can never disagree on TLS.
    fn endpoint_for(
        endpoint: &str,
        request_timeout: Duration,
    ) -> Result<(Endpoint, PeerAuth), DpsError> {
        let mut ep = Endpoint::from_shared(endpoint.to_string())
            .map_err(|e| DpsError::Transport(format!("invalid endpoint URI: {e}")))?
            .timeout(request_timeout)
            .connect_timeout(request_timeout);
        // **TLS fix 2026-05-25 (smoke A/B root cause)**: `https://`
        // endpoints require explicit `tls_config(...)` on tonic 0.12
        // — without it the channel silently fails з "transport error"
        // on first RPC.  `with_native_roots()` mirrors Python
        // grpc.ssl_channel_credentials(root_certificates=None) behavior
        // (uses OS native trust store).  Plain `http://` endpoints
        // unaffected (used by in-process mock tests in
        // dps_channel_smoke.rs).
        // R1: derive the TLS trust fact from the PARSED URI scheme (tonic parsed the
        // endpoint in `from_shared` above), NEVER a string prefix — a malformed or
        // non-`https` scheme can never be mistaken for a TLS channel.  `https` →
        // configure TLS (native roots, per the 2026-05-25 smoke fix) and mark the peer
        // TLS-proven; anything else (plaintext `http`, used by the in-process mock in
        // dps_channel_smoke.rs) stays `Unproven`, so no `AuthenticatedPeer` claim is made.
        let peer_auth = if ep.uri().scheme_str() == Some("https") {
            ep = ep
                .tls_config(ClientTlsConfig::new().with_native_roots())
                .map_err(|e| DpsError::Transport(format!("tls config: {e}")))?;
            PeerAuth::TlsProven
        } else {
            PeerAuth::Unproven
        };
        Ok((ep, peer_auth))
    }

    /// Build a fresh per-call client by cloning the long-lived
    /// channel.  Channel clone is an Arc bump; no new TCP / HTTP/2
    /// state is allocated.
    fn client(&self) -> ChkIncomeServiceClient<Channel> {
        ChkIncomeServiceClient::new(self.channel.clone())
    }

    /// Wrap a request payload in a `tonic::Request` with the
    /// `grpc-timeout` metadata header set to `self.request_timeout`.
    /// `Endpoint::timeout` alone is not enough — it covers transport
    /// stalls but does NOT write the gRPC deadline header, so a
    /// server that holds a unary call open indefinitely could blow
    /// past the configured deadline.  `Request::set_timeout` is the
    /// tonic 0.12-documented way to set the gRPC deadline (W0-1
    /// review finding).
    fn request<T>(&self, payload: T) -> tonic::Request<T> {
        let mut req = tonic::Request::new(payload);
        req.set_timeout(self.request_timeout);
        req
    }
}

/// Map a `tonic::Status` (gRPC-level error) to a `DpsError`, gated by the channel's
/// TLS trust fact (R1).
///
/// **The law (CS-3 Slice A′ corrected by R1):**
/// ```text
/// RemoteStatus  ⇔  code ∈ {Unauthenticated, PermissionDenied}  ∧  TLS peer-auth proven
/// ```
/// - `Unauthenticated | PermissionDenied` **over a `TlsProven` channel** →
///   [`DpsError::RemoteStatus`]: an authenticated TLS peer (WAF / gateway) returned a
///   status, not a transport silence.  They have no DPS application envelope and no DPS
///   status code, so they cannot map to [`DpsError::Authorization`] (which needs a typed
///   `AuthorizationKind` from a parsed envelope).  A separate variant lets the classifier
///   differentiate them from genuine transport absences without parsing error strings.
/// - **The same two codes over an `Unproven` (plaintext) channel** → [`DpsError::Transport`]:
///   without a proven TLS peer, a plaintext MITM could forge those statuses, so no
///   `AuthenticatedPeer` provenance may be claimed (provenance-forgery fix, R1).
/// - **Everything else** (DeadlineExceeded, Unavailable, Internal, Unknown, connection
///   errors, …) → [`DpsError::Transport`].
///
/// The application-level [`DpsError::Authorization`] variant remains reserved for
/// documented DPS status codes from parsed `CheckResponse` / `StatusResponse` /
/// `RroInfoResponse` envelopes.
fn map_tonic_status(s: Status, peer_auth: PeerAuth) -> DpsError {
    match s.code() {
        tonic::Code::Unauthenticated | tonic::Code::PermissionDenied
            if peer_auth == PeerAuth::TlsProven =>
        {
            // R3: fingerprint the actual status reply as lossless raw-reply evidence.
            let digest = status_digest(&s);
            DpsError::RemoteStatus {
                code: format!("{:?}", s.code()),
                message: s.message().to_string(),
                digest,
            }
        }
        _ => DpsError::Transport(format!("gRPC {:?}: {}", s.code(), s.message())),
    }
}

/// Byte-exact framed digest of a gRPC status reply (`{code, message, details}`) — the
/// decoded-content evidence for [`DpsError::RemoteStatus`] (CS-3 3.2, spec §4.1). For an
/// authenticated-peer error status the status IS the reply. `code` is the **canonical gRPC numeric
/// code** (`tonic::Code as i32` → `i64`-be), NOT a `Debug` string. This is the SOLE mint of a
/// `GrpcStatusDigest` (source-gated to this decoder module — PR1 pin 5).
fn status_digest(s: &Status) -> GrpcStatusDigest {
    let mut f = DigestFramer::new(MsgType::GrpcStatus);
    f.field_int(s.code() as i32 as i64)
        .field_str(s.message())
        .field_bytes(s.details());
    GrpcStatusDigest::from_transport_digest(f.finalize())
}

/// CS-3 3.2 PR2 pin3 — the transport-error leg of the shadow projection (spec §4.3 branches 8/9).
/// Mirrors `map_tonic_status`'s EXACT TLS gate (R1 trust boundary): only a `TlsProven`
/// `Unauthenticated`/`PermissionDenied` yields `RemoteAuthStatus` (an authenticated non-DPS peer);
/// a plaintext MITM could forge those, so over an `Unproven` channel they collapse to the
/// same `NoResponse{CallFailed…}` as every other transport absence — no `AuthenticatedPeer` claim
/// without a proven TLS peer. `WireDiagnostics` preserves the gRPC code/message for trace/audit
/// (non-authority). Borrows `&s` so the caller can move the `Status` into `map_tonic_status` after.
fn observe_tonic_status(s: &Status, peer_auth: PeerAuth) -> (RawSendReply, WireDiagnostics) {
    // §4.3 (consolidated-audit B3): `observe_tonic_status` ALWAYS receives a RETURNED tonic `Status`
    // (the `Err` arm of `send_chk_v2().await`), i.e. §4.3 ROW 9. A returned status does NOT prove a
    // genuine absence of reply, so it never mints `Timeout`/`Cancelled` (tonic surfaces even
    // deadline/unavailable AS a returned `Status`). Only a TLS-proven
    // `Unauthenticated`/`PermissionDenied` is special (an authenticated non-DPS peer, row 8).
    //
    // ONE exception, and it is not a reply: a status tonic built ITSELF from a failure to open the
    // connection ([`failed_before_request_written`]) — the request never reached any connection, so
    // its cause is `LocalHandshakeFailure` ("TCP/TLS/DNS never established a session"). EVERY other
    // returned status → `CallFailedWithoutTrustedDpsEnvelope` (the honest "no trusted DPS envelope"
    // cause, bytes may have left). Both route as `map_tonic_status` does (→ `Transport`).
    let evidence = match s.code() {
        tonic::Code::Unauthenticated | tonic::Code::PermissionDenied
            if peer_auth == PeerAuth::TlsProven =>
        {
            RawSendReply::remote_auth_status(status_digest(s))
        }
        _ if failed_before_request_written(s) => {
            RawSendReply::no_response(TransportAbsence::LocalHandshakeFailure)
        }
        _ => RawSendReply::no_response(TransportAbsence::CallFailedWithoutTrustedDpsEnvelope),
    };
    let diag = WireDiagnostics {
        status_code: None,
        grpc_code: Some(format!("{:?}", s.code())),
        message: Some(BoundedText::from_truncating(s.message())),
    };
    (evidence, diag)
}

/// The error of a code request's failed call. Its caller gets no evidence beside the error, so what
/// the document's observer ([`observe_tonic_status`]) says of the same status — the request never
/// left — is carried by the error itself.
fn map_code_request_status(s: Status, peer_auth: PeerAuth) -> DpsError {
    let (evidence, _) = observe_tonic_status(&s, peer_auth);
    match evidence.kind() {
        RawSendReplyKind::NoResponse {
            cause: NoResponseCause::LocalHandshakeFailure,
        } => DpsError::NeverLeft(format!("gRPC {:?}: {}", s.code(), s.message())),
        _ => map_tonic_status(s, peer_auth),
    }
}

/// Did the call fail while the connection to the server was being OPENED, so that the request was
/// never handed to any connection (not one byte of it written)?
///
/// True exactly when tonic's own [`tonic::ConnectError`] is in the status's source chain. tonic
/// (0.12) wraps in it ONLY the failures of its connector — the TCP connect (refused, unreachable,
/// name not resolved, connect timeout) and, for `https`, the TLS handshake (an end of stream from a
/// relay that accepts TCP and closes, a TLS alert, an untrusted certificate, a non-TLS answer)
/// (`transport/channel/service/connector.rs`). Such a failure happens in the channel's
/// `Reconnect::poll_ready`; the request's `call` then returns the stored error WITHOUT calling the
/// connection (`reconnect.rs`, `call`), so the request is dropped unsent. A failure on an
/// ESTABLISHED connection (the HTTP/2 stream reset, the connection closing after the request was
/// queued, a deadline) never carries a `ConnectError` — it stays ambiguous (bytes may have left).
fn failed_before_request_written(s: &Status) -> bool {
    let mut source = std::error::Error::source(s);
    while let Some(e) = source {
        if e.is::<tonic::ConnectError>() {
            return true;
        }
        source = e.source();
    }
    false
}

/// Test-support: the `(legacy, observation)` pair the production `send_chk_observed` returns for a
/// send whose connection could not be opened — built from the status tonic itself builds for a
/// connect failure (`Status::from_error` over a `tonic::ConnectError`) and run through the SAME
/// production observer ([`observe_tonic_status`], [`map_tonic_status`]). So a scripted mock (the
/// invariant fuzzer's never-left leaf, directed tests) carries the transport-minted
/// `NoResponse{LocalHandshakeFailure}` evidence, not a fabricated one.
#[cfg(any(test, feature = "test-support"))]
pub fn scripted_connect_failure_observation() -> (Result<CheckAck, DpsError>, RawSendObservation) {
    let status = scripted_connect_failure();
    let (raw, diag) = observe_tonic_status(&status, PeerAuth::TlsProven);
    let legacy = Err(map_tonic_status(status, PeerAuth::TlsProven));
    (legacy, RawSendObservation::new(raw, diag))
}

/// Test-support: the error the production `ask_offline_codes` returns for the same refused
/// connection ([`map_code_request_status`]).
#[cfg(any(test, feature = "test-support"))]
pub fn scripted_connect_failure_of_a_code_request() -> DpsError {
    map_code_request_status(scripted_connect_failure(), PeerAuth::TlsProven)
}

/// The status tonic builds for a connection refused.
#[cfg(any(test, feature = "test-support"))]
fn scripted_connect_failure() -> Status {
    let refused = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "connection refused");
    Status::from_error(Box::new(tonic::ConnectError(Box::new(refused))))
}

/// Can a connection to `endpoint` be opened exactly as the gRPC channel opens one — the TCP
/// connect, then (for `https`) the TLS handshake with the channel's own TLS configuration (the
/// endpoint's name, the native roots: [`GrpcDpsChannel::endpoint_for`]), then the HTTP/2 preface?
/// No request is sent. A server that accepts TCP and closes it, or answers without TLS, is NOT
/// reachable. Bounded by `timeout` as a whole. The connection is dropped at once.
pub async fn connection_opens(endpoint: &str, timeout: Duration) -> bool {
    crate::db::tx::assert_not_in_with_immediate("dps connection probe");
    let Ok((ep, _peer_auth)) = GrpcDpsChannel::endpoint_for(endpoint, timeout) else {
        return false;
    };
    matches!(tokio::time::timeout(timeout, ep.connect()).await, Ok(Ok(_)))
}

#[async_trait]
impl DpsChannel for GrpcDpsChannel {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        crate::db::tx::assert_not_in_with_immediate("send_chk");
        let req = self.request(envelope.into());
        let resp = self
            .client()
            .send_chk_v2(req)
            .await
            .map_err(|s| map_tonic_status(s, self.peer_auth))?;
        try_decode_check_response(resp.into_inner())
    }

    /// CS-3 3.2 PR2 pin3 — the single-RPC fan-out (spec §4.2). Production override of the
    /// `DpsChannel` default: EXACTLY ONE physical `send_chk_v2` RPC + ONE decode, projected into
    /// BOTH the legacy `Result<CheckAck, DpsError>` (byte-identical to `send_chk` — same decode on
    /// the same reply) AND the total transport-minted `RawSendObservation`. A second wire call
    /// would be a fiscal double-issue; there is none — no retry/fallback in either arm.
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        crate::db::tx::assert_not_in_with_immediate("send_chk_observed");
        let req = self.request(envelope.into());
        match self.client().send_chk_v2(req).await {
            Ok(resp) => {
                let (legacy, raw, diag) = observe_check_reply(resp.into_inner());
                (legacy, RawSendObservation::new(raw, diag))
            }
            Err(status) => {
                // Build the shadow FIRST (borrows `&status`), THEN move `status` into
                // `map_tonic_status` — so `map_tonic_status` and its 6 other callers stay
                // byte-untouched (no `&Status` widening).
                let (raw, diag) = observe_tonic_status(&status, self.peer_auth);
                let legacy = Err(map_tonic_status(status, self.peer_auth));
                (legacy, RawSendObservation::new(raw, diag))
            }
        }
    }

    async fn last_chk(&self, fn_sign: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        crate::db::tx::assert_not_in_with_immediate("last_chk");
        let req = self.request(fn_sign.into());
        let resp = self
            .client()
            .last_chk(req)
            .await
            .map_err(|s| map_tonic_status(s, self.peer_auth))?;
        try_decode_check_response(resp.into_inner())
    }

    async fn ping(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        crate::db::tx::assert_not_in_with_immediate("ping");
        let req = self.request(envelope.into());
        let resp = self
            .client()
            .ping(req)
            .await
            .map_err(|s| map_tonic_status(s, self.peer_auth))?;
        try_decode_check_response(resp.into_inner())
    }

    async fn status_rro(&self, fn_sign: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        crate::db::tx::assert_not_in_with_immediate("status_rro");
        let req = self.request(fn_sign.into());
        let resp = self
            .client()
            .status_rro(req)
            .await
            .map_err(|s| map_tonic_status(s, self.peer_auth))?;
        try_decode_status_response(resp.into_inner())
    }

    async fn info_rro(&self, fn_sign: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        crate::db::tx::assert_not_in_with_immediate("info_rro");
        let req = self.request(fn_sign.into());
        let resp = self
            .client()
            .info_rro(req)
            .await
            .map_err(|s| map_tonic_status(s, self.peer_auth))?;
        try_decode_rro_info_response(resp.into_inner())
    }

    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        crate::db::tx::assert_not_in_with_immediate("ask_offline_codes");
        // T=112 rides the same sendChkV2 RPC as send_chk (live-proven 2026-07-07:
        // typCheck=3 / ServiceChk on sendChkV2 returned CheckAck with data_sign
        // containing CMS-wrapped offline-code XML).
        let req = self.request(envelope.into());
        let resp = self
            .client()
            .send_chk_v2(req)
            .await
            .map_err(|s| map_code_request_status(s, self.peer_auth))?;
        let ack = try_decode_check_response(resp.into_inner())?;
        decode_offline_codes(&ack.data_sign)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transports::dps::error::DpsError;

    // RP4B-4: map_tonic_status split — Unauthenticated / PermissionDenied
    // MUST yield RemoteStatus; deadline / unavailable MUST yield Transport.

    #[test]
    fn rp4b4_unauthenticated_yields_remote_status() {
        let s = Status::unauthenticated("invalid token");
        let err = map_tonic_status(s, PeerAuth::TlsProven);
        assert!(
            matches!(err, DpsError::RemoteStatus { .. }),
            "expected RemoteStatus, got {err:?}"
        );
        if let DpsError::RemoteStatus { code, message, .. } = err {
            assert_eq!(code, "Unauthenticated");
            assert_eq!(message, "invalid token");
        }
    }

    #[test]
    fn rp4b4_permission_denied_yields_remote_status() {
        let s = Status::permission_denied("cert mismatch");
        let err = map_tonic_status(s, PeerAuth::TlsProven);
        assert!(
            matches!(err, DpsError::RemoteStatus { .. }),
            "expected RemoteStatus, got {err:?}"
        );
        if let DpsError::RemoteStatus { code, message, .. } = err {
            assert_eq!(code, "PermissionDenied");
            assert_eq!(message, "cert mismatch");
        }
    }

    /// CS-3 3.2: `RemoteStatus` carries a `GrpcStatusDigest` — the byte-exact framed fingerprint of
    /// the ACTUAL gRPC status reply (canonical numeric code, §4.1), so the Bridge carries the
    /// transport-minted digest, never a fabricated one. Distinct status content → distinct digest;
    /// identical content → identical digest. Teeth: a constant/fabricated digest fails the `assert_ne!`.
    #[test]
    fn r3_remote_status_carries_reply_digest_not_fabricated() {
        let mk =
            |msg: &str| match map_tonic_status(Status::unauthenticated(msg), PeerAuth::TlsProven) {
                DpsError::RemoteStatus { digest, .. } => digest,
                other => panic!("expected RemoteStatus, got {other:?}"),
            };
        let da = mk("reply A");
        let db = mk("reply B");
        let da2 = mk("reply A");
        assert_ne!(da, db, "different replies must yield different digests");
        assert_eq!(
            da, da2,
            "identical replies must yield identical digest (deterministic)"
        );
    }

    /// R1 (TLS trust boundary). The LAW:
    ///   RemoteStatus ⇔ code ∈ {Unauthenticated, PermissionDenied} ∧ TLS peer-auth proven.
    /// Over an UNPROVEN (plaintext) channel a gRPC Unauthenticated / PermissionDenied
    /// cannot be trusted as an authenticated-peer reply — a plaintext MITM could forge
    /// it — so it MUST map to `Transport`, never `RemoteStatus` (which the domain reads
    /// as `AuthenticatedPeer` provenance). Forgery canary, run for BOTH codes.
    #[test]
    fn r1_unproven_channel_cannot_forge_authenticated_peer() {
        for s in [
            Status::unauthenticated("forged over plaintext"),
            Status::permission_denied("forged over plaintext"),
        ] {
            let code = s.code();
            let err = map_tonic_status(s, PeerAuth::Unproven);
            assert!(
                matches!(err, DpsError::Transport(_)),
                "plaintext (Unproven) channel must NOT yield RemoteStatus for {code:?} \
                 (AuthenticatedPeer provenance forgery); got {err:?}"
            );
        }
    }

    /// R1: over a TLS-proven channel the same two codes DO yield `RemoteStatus` — the
    /// authenticated-peer reply is genuine (the other half of the iff).
    #[test]
    fn r1_tls_proven_channel_yields_remote_status_for_both_codes() {
        for (s, want_code) in [
            (Status::unauthenticated("x"), "Unauthenticated"),
            (Status::permission_denied("y"), "PermissionDenied"),
        ] {
            match map_tonic_status(s, PeerAuth::TlsProven) {
                DpsError::RemoteStatus { code, .. } => assert_eq!(code, want_code),
                other => {
                    panic!("TLS-proven must yield RemoteStatus for {want_code}, got {other:?}")
                }
            }
        }
    }

    #[test]
    fn rp4b4_deadline_exceeded_yields_transport() {
        let s = Status::deadline_exceeded("timeout");
        let err = map_tonic_status(s, PeerAuth::TlsProven);
        assert!(
            matches!(err, DpsError::Transport(_)),
            "expected Transport, got {err:?}"
        );
    }

    #[test]
    fn rp4b4_unavailable_yields_transport() {
        let s = Status::unavailable("connection refused");
        let err = map_tonic_status(s, PeerAuth::TlsProven);
        assert!(
            matches!(err, DpsError::Transport(_)),
            "expected Transport, got {err:?}"
        );
    }

    /// CS-3 3.2 PR2 pin3 tooth #6 — the transport-error shadow (`observe_tonic_status`) mirrors
    /// `map_tonic_status`'s EXACT TLS gate (R1). A `TlsProven` Unauthenticated/PermissionDenied →
    /// `RemoteAuthStatus`; the SAME codes over an `Unproven` channel → `NoResponse{CallFailed…}`
    /// (a plaintext MITM cannot forge AuthenticatedPeer provenance). Flip the `peer_auth` gate →
    /// RED.
    #[test]
    fn pin3_observe_tonic_status_mirrors_r1_tls_gate() {
        use crate::transports::dps::raw_reply::RawSendReplyKind;
        use prro_domain::delivery::NoResponseCause;

        for s in [Status::unauthenticated("x"), Status::permission_denied("y")] {
            let code = s.code();
            let (raw, _diag) = observe_tonic_status(&s, PeerAuth::TlsProven);
            assert!(
                matches!(raw.kind(), RawSendReplyKind::RemoteAuthStatus { .. }),
                "TlsProven {code:?} must yield RemoteAuthStatus"
            );
        }
        for s in [
            Status::unauthenticated("forged"),
            Status::permission_denied("forged"),
        ] {
            let code = s.code();
            let (raw, _diag) = observe_tonic_status(&s, PeerAuth::Unproven);
            assert!(
                matches!(
                    raw.kind(),
                    RawSendReplyKind::NoResponse {
                        cause: NoResponseCause::CallFailedWithoutTrustedDpsEnvelope
                    }
                ),
                "Unproven {code:?} must NOT yield RemoteAuthStatus (provenance forgery) — \
                 it is a returned Status with no trusted DPS envelope"
            );
        }
    }

    /// CS-3 3.2 PR4 (consolidated-audit B3) — §4.3 ROW-9 vs ROW-10 partition tooth.
    /// `observe_tonic_status` ALWAYS receives a **returned** tonic `Status` (the `Err` arm of an
    /// awaited RPC), which is §4.3 ROW 9. A returned status can NEVER mint the ROW-10 genuine-absence
    /// causes `Timeout`/`Cancelled` — those require NO `Status` object at
    /// all. So every non-TLS-auth returned status (deadline/cancelled/unavailable/internal/…) MUST
    /// collapse to `CallFailedWithoutTrustedDpsEnvelope`, matching `map_tonic_status`'s live routing
    /// (all → `Transport`). This was a PR2 bug (deadline→Timeout etc.); the fix removed those arms.
    /// Re-introduce any row-10 arm keyed on the CODE → a code below flips → RED. (The one
    /// `LocalHandshakeFailure` this observer mints is keyed on tonic's own connect-failure SOURCE,
    /// never on a code — `a_connect_failure_is_local_handshake_failure_and_nothing_else_is`.)
    #[test]
    fn pin_b3_observe_tonic_status_returned_status_is_never_genuine_absence() {
        use crate::transports::dps::raw_reply::RawSendReplyKind;
        use prro_domain::delivery::NoResponseCause;

        // Every returned status that is NOT a TLS-proven auth denial is row-9 → CallFailed…,
        // regardless of the specific gRPC code (deadline/cancelled/unavailable are all *returned*
        // statuses here, not genuine absences).
        let returned = [
            Status::deadline_exceeded("t"),
            Status::cancelled("c"),
            Status::unavailable("u"),
            Status::internal("boom"),
            Status::unknown("?"),
            Status::resource_exhausted("full"),
            // auth codes without TLS proof also collapse here (provenance cannot be forged)
            Status::unauthenticated("forged"),
            Status::permission_denied("forged"),
        ];
        for s in returned {
            let code = s.code();
            let unproven = if matches!(
                code,
                tonic::Code::Unauthenticated | tonic::Code::PermissionDenied
            ) {
                PeerAuth::Unproven
            } else {
                PeerAuth::TlsProven
            };
            let (raw, _diag) = observe_tonic_status(&s, unproven);
            match raw.kind() {
                RawSendReplyKind::NoResponse {
                    cause: NoResponseCause::CallFailedWithoutTrustedDpsEnvelope,
                } => {}
                other => panic!(
                    "returned Status {code:?} is §4.3 row-9 → must be \
                     CallFailedWithoutTrustedDpsEnvelope, got {other:?}"
                ),
            }
        }
    }

    /// A status tonic built from a failure to OPEN the connection (its `ConnectError` in the source
    /// chain — the request never reached a connection) is the one returned status whose cause is
    /// `LocalHandshakeFailure`. The same code (`Unavailable`) without that source, or with any other
    /// source (an error on an established connection), stays `CallFailedWithoutTrustedDpsEnvelope`.
    #[test]
    fn a_connect_failure_is_local_handshake_failure_and_nothing_else_is() {
        use crate::transports::dps::raw_reply::RawSendReplyKind;
        use prro_domain::delivery::NoResponseCause;

        let cause = |s: &Status| match observe_tonic_status(s, PeerAuth::TlsProven).0.kind() {
            RawSendReplyKind::NoResponse { cause } => cause,
            other => panic!("expected NoResponse, got {other:?}"),
        };
        let refused = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");
        let connect = Status::from_error(Box::new(tonic::ConnectError(Box::new(refused))));
        assert_eq!(connect.code(), tonic::Code::Unavailable);
        assert_eq!(cause(&connect), NoResponseCause::LocalHandshakeFailure);

        // Deeper in the chain (as the channel delivers it: transport error → ConnectError).
        let eof = std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "tls handshake eof");
        let nested: Box<dyn std::error::Error + Send + Sync> =
            Box::new(Wrapper(Box::new(tonic::ConnectError(Box::new(eof)))));
        assert_eq!(
            cause(&Status::from_error(nested)),
            NoResponseCause::LocalHandshakeFailure
        );

        // An error on an established connection carries a source, but no ConnectError → ambiguous.
        let reset = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        let on_stream = Status::from_error(Box::new(Wrapper(Box::new(reset))));
        assert!(std::error::Error::source(&on_stream).is_some());
        assert_eq!(
            cause(&on_stream),
            NoResponseCause::CallFailedWithoutTrustedDpsEnvelope
        );
        // The same code as a connect failure, without its source → ambiguous.
        assert_eq!(
            cause(&Status::unavailable("u")),
            NoResponseCause::CallFailedWithoutTrustedDpsEnvelope
        );
    }

    /// One answer, two sends: what a document's send is classified as (its evidence through the
    /// delivery table) is what a code request's error is classified as, on every status code the
    /// protocol names and those it does not, and on every failure of the call.
    #[test]
    fn a_code_request_is_classified_as_a_documents_send() {
        use crate::db::models::enums::DocType;
        use crate::services::write_path::shadow_map::map_send_reply;
        use crate::transports::dps::error::CodeRequestFailure;
        use prro_domain::delivery::{SendOutcomeKind, SendResponseKind};

        // 'N' never left, 'R' refused, '?' may have been taken.
        let of_document = |raw: &RawSendReply| match map_send_reply(raw, DocType::Sell).kind() {
            SendResponseKind::NoResponse(NoResponseCause::LocalHandshakeFailure) => 'N',
            SendResponseKind::Parsed(outcome)
                if matches!(outcome.kind(), SendOutcomeKind::Rejected { .. }) =>
            {
                'R'
            }
            _ => '?',
        };
        let of_request = |e: &DpsError| match e.code_request_failure() {
            CodeRequestFailure::NeverLeft => 'N',
            CodeRequestFailure::Refused { .. } => 'R',
            CodeRequestFailure::MayHaveBeenTaken => '?',
        };

        let mut told = String::new();
        for status in (-18..=0).rev() {
            let reply = super::super::gen::CheckResponse {
                id: String::new(),
                status,
                id_sign: Vec::new(),
                data_sign: Vec::new(),
                error_message: "why".into(),
            };
            let (result, raw, _) = observe_check_reply(reply);
            let request = of_request(&result.expect_err("not OK"));
            assert_eq!(request, of_document(&raw), "status {status}");
            told.push(request);
        }
        assert_eq!(told, "?RR??RRRRRRRRRRRR??", "statuses 0, -1, … -18");

        let calls: [(fn() -> Status, PeerAuth, char); 6] = [
            (scripted_connect_failure, PeerAuth::TlsProven, 'N'),
            (scripted_connect_failure, PeerAuth::Unproven, 'N'),
            (|| Status::unavailable("u"), PeerAuth::TlsProven, '?'),
            (|| Status::deadline_exceeded("t"), PeerAuth::TlsProven, '?'),
            (|| Status::unauthenticated("a"), PeerAuth::TlsProven, '?'),
            (|| Status::unauthenticated("a"), PeerAuth::Unproven, '?'),
        ];
        for (status, peer, expected) in calls {
            let request = of_request(&map_code_request_status(status(), peer));
            let document = of_document(&observe_tonic_status(&status(), peer).0);
            assert_eq!((request, document), (expected, expected), "{:?}", status());
        }
    }

    /// An error wrapping another (as tonic's transport error wraps the connector's).
    #[derive(Debug)]
    struct Wrapper(Box<dyn std::error::Error + Send + Sync>);
    impl std::fmt::Display for Wrapper {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "wrapped: {}", self.0)
        }
    }
    impl std::error::Error for Wrapper {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(self.0.as_ref())
        }
    }

    #[test]
    fn rp4b4_remote_status_retry_class_equals_transport_retry_class() {
        // Behaviour-preservation: route_dps_error(RemoteStatus) must
        // yield the same retry_class as route_dps_error(Transport).
        use crate::db::models::enums::DocType;
        use crate::services::write_path::error_routing::route_dps_error;
        let transport_decision = route_dps_error(
            &DpsError::Transport("TLS reset".into()),
            DocType::Sell,
            true,
        );
        let remote_status_decision = route_dps_error(
            &DpsError::RemoteStatus {
                code: "Unauthenticated".into(),
                message: "invalid token".into(),
                digest: prro_domain::delivery::GrpcStatusDigest::from_transport_digest([0xAB; 32]),
            },
            DocType::Sell,
            true,
        );
        assert_eq!(
            transport_decision.retry_class, remote_status_decision.retry_class,
            "RemoteStatus must route identically to Transport (compatibility projection; emission is TLS-gated per R1)"
        );
        assert_eq!(
            transport_decision.target_state,
            remote_status_decision.target_state,
        );
        assert_eq!(
            transport_decision.audit_event,
            remote_status_decision.audit_event,
        );
    }

    /// CS-3 3.2 PR4 pin D — the §4.6 drift-pin (the keystone proof). For ONE wire input, co-derive
    /// BOTH the LIVE outcome (`route_send_result`, the incumbent) AND the SHADOW outcome
    /// (`map_send_reply` → `classify`, the new path) from the SAME single decode — the sound
    /// co-derivation point is `observe_check_reply` / (`observe_tonic_status` + `map_tonic_status`),
    /// NOT a StubDpsChannel (whose degraded default would give a false-green). Both are NORMALIZED to
    /// a common `Norm`; unchanged rows must be EQUAL (two independent computations agree), the three
    /// declared §4.6 deltas (empty-id, unknown-non-zero, TLS-RemoteStatus) an EXACT pair. Break the
    /// mapper or the domain routing → a row flips → RED. This lives here because only `grpc`'s test
    /// module can reach the private `map_tonic_status`/`observe_tonic_status`/`PeerAuth`.
    ///
    /// **Scope (honest, consolidated-audit minor):** equivalence is proven at the
    /// `{retry_class, node-Blocked}` granularity — the two comparable axes. The live `RoutingDecision`
    /// carries only `node_mode_flip: Option<NodeMode>` (Blocked or nothing), so the shadow's FINER
    /// `node_effect` axis (`MacReseedPending`/`OperatorEscalation`/…) has NO live counterpart to
    /// compare against; it is validated by the domain's own `routing_for_reject`/`node_effect_for_active`
    /// tests, and exercised for real when D/E consumes the shadow. This is NOT a full-outcome
    /// (target_state-level) equivalence claim.
    ///
    /// **Scope, part 2 (consolidated-audit M3):** this pin proves the mapper AGREES with the live
    /// path, but it constructs both sides itself — it does NOT prove the mapper is WIRED into the
    /// production send path. That wiring (the D/E tripwire) is pinned separately by
    /// `digest_mint_source_gate::m3_map_send_reply_stays_wired_into_stage_send`, which REDs if the
    /// live `map_send_reply(wire_observation.evidence(), ..)` call is removed from `stage_send.rs`.
    #[test]
    fn pin_d_section_4_6_drift_pin() {
        use crate::db::models::enums::NodeMode;
        use crate::services::write_path::error_routing::{
            route_send_result, RetryClass, WireDecision,
        };
        use crate::services::write_path::shadow_map::map_send_reply;
        use prro_domain::delivery::{
            classify, ActiveRetryClass, ClassifiedOutcome, DpsProtocolBinding, DpsProtocolId,
            EnvelopeHash, NodeEffect, ProtocolContractVersion, SendResponse, SubmissionEvidence,
        };
        use prro_domain::enums::DocType;

        // ── the common normalized outcome (§4.6) ──
        #[derive(Debug, PartialEq, Eq)]
        enum Nc {
            TerminalReject,
            TransientRetry,
            FnConfigError,
            WrapperBug,
            ProbeRequired,
            MacRecovery,
            OperatorEscalation,
        }
        #[derive(Debug, PartialEq, Eq)]
        enum Norm {
            Sent,
            GuardEmptyId,
            Retry { class: Nc, blocked: bool },
        }
        fn nc_live(c: RetryClass) -> Nc {
            match c {
                RetryClass::TerminalReject => Nc::TerminalReject,
                RetryClass::TransientRetry => Nc::TransientRetry,
                RetryClass::FnConfigError => Nc::FnConfigError,
                RetryClass::WrapperBug => Nc::WrapperBug,
                RetryClass::ProbeRequired => Nc::ProbeRequired,
                RetryClass::MacRecovery => Nc::MacRecovery,
                RetryClass::OperatorEscalation => Nc::OperatorEscalation,
                RetryClass::DrainChainSettleRetry => {
                    panic!("drain class is not an online-send outcome")
                }
            }
        }
        fn nc_shadow(c: ActiveRetryClass) -> Nc {
            match c {
                ActiveRetryClass::TerminalReject => Nc::TerminalReject,
                ActiveRetryClass::TransientRetry => Nc::TransientRetry,
                ActiveRetryClass::FnConfigError => Nc::FnConfigError,
                ActiveRetryClass::WrapperBug => Nc::WrapperBug,
                ActiveRetryClass::ProbeRequired => Nc::ProbeRequired,
                ActiveRetryClass::MacRecovery => Nc::MacRecovery,
                ActiveRetryClass::OperatorEscalation => Nc::OperatorEscalation,
            }
        }
        fn normalize_live(wd: WireDecision) -> Norm {
            match wd {
                WireDecision::Sent { server_fiscal_no } => {
                    // The stage_send EmptyServerFiscalNo guard turns an empty id into a refusal.
                    if server_fiscal_no.is_empty() {
                        Norm::GuardEmptyId
                    } else {
                        Norm::Sent
                    }
                }
                WireDecision::Routed(rd) => Norm::Retry {
                    class: nc_live(rd.retry_class),
                    blocked: rd.node_mode_flip == Some(NodeMode::Blocked),
                },
            }
        }
        fn normalize_shadow(co: ClassifiedOutcome) -> Norm {
            match co.routing() {
                None => Norm::Sent, // clean Accepted — the only routing-cleared outcome
                Some(c) => Norm::Retry {
                    class: nc_shadow(c),
                    blocked: co.node_effect() == NodeEffect::NodeBlocked,
                },
            }
        }
        fn started(response: SendResponse) -> SubmissionEvidence {
            SubmissionEvidence::Started {
                response,
                binding: DpsProtocolBinding {
                    protocol_id: DpsProtocolId::FscoZzd,
                    contract_version: ProtocolContractVersion(1),
                    capability_profile_version: None,
                    endpoint_config_revision: None,
                },
                envelope_hash: EnvelopeHash([0u8; 32]),
            }
        }
        fn chk(status: i32, id: &str) -> crate::transports::dps::gen::CheckResponse {
            crate::transports::dps::gen::CheckResponse {
                id: id.to_string(),
                status,
                id_sign: Vec::new(),
                data_sign: Vec::new(),
                error_message: String::new(),
            }
        }

        // Co-derive Live + Shadow from ONE CheckResponse (the OK / DPS-status rows).
        let drift_check = |status: i32, id: &str, dt: DocType| -> (Norm, Norm) {
            let (legacy, raw, _diag) = observe_check_reply(chk(status, id));
            let live = normalize_live(route_send_result(legacy, dt, true));
            let shadow = normalize_shadow(classify(&started(map_send_reply(&raw, dt))));
            (live, shadow)
        };
        // Co-derive Live + Shadow from ONE tonic Status (the transport-error rows).
        let drift_status = |s: Status, pa: PeerAuth, dt: DocType| -> (Norm, Norm) {
            let (raw, _diag) = observe_tonic_status(&s, pa); // borrow first…
            let legacy: Result<CheckAck, DpsError> = Err(map_tonic_status(s, pa)); // …then move
            let live = normalize_live(route_send_result(legacy, dt, true));
            let shadow = normalize_shadow(classify(&started(map_send_reply(&raw, dt))));
            (live, shadow)
        };

        let sell = DocType::Sell;
        let z = DocType::ZReport;

        // ── EQUAL rows: two INDEPENDENT computations must agree (no hardcoded expectation) ──
        let equal_rows: &[(i32, &str, DocType)] = &[
            (1, "DPS-1", sell), // OK + id → Sent
            (-1, "", sell),
            (-5, "", sell),
            (-6, "", sell),
            (-7, "", sell),
            (-8, "", sell),
            (-9, "", sell),
            (-10, "", sell),
            (-11, "", sell), // + NodeBlocked, both sides
            (-12, "", sell),
            (-13, "", sell),
            (-14, "", sell),
            (-16, "", sell),
            (-2, "", sell), // non-close → TerminalReject
            (-15, "", sell),
            (-2, "", z), // close/Z → ProbeRequired
            (-15, "", z),
            (-3, "", sell),
            // CS-3 Slice E Pin 3: `-17` (unknown non-zero) is now an EQUAL row — Live tonic-decode
            // fails → Decode → ProbeRequired, Shadow UnknownStatus → ProbeRequired (flipped). `-4`
            // moved OUT to Delta 2 below (Live Indeterminate → TransientRetry stays, Shadow flipped).
            (-17, "", sell),
            (0, "", sell), // status==0 → both ProbeRequired (Live Decode, Shadow MissingStatus)
        ];
        for &(status, id, dt) in equal_rows {
            let (live, shadow) = drift_check(status, id, dt);
            assert_eq!(
                live, shadow,
                "§4.6 EQUAL row status={status} id={id:?} dt={dt:?}: live {live:?} != shadow {shadow:?}"
            );
        }
        // Other tonic Status + genuine absence → both TransientRetry (equal).
        for s in [
            Status::internal("x"),
            Status::deadline_exceeded("t"),
            Status::unavailable("u"),
        ] {
            let code = s.code();
            let (live, shadow) = drift_status(s, PeerAuth::Unproven, sell);
            assert_eq!(live, shadow, "§4.6 EQUAL tonic row {code:?}");
        }

        // ── The THREE declared §4.6 deltas: EXACT pair (they legitimately differ) ──
        // Delta 1 — empty-id: Live guards (EmptyServerFiscalNo), Shadow probes (OkButNoFiscalNumber).
        let (live, shadow) = drift_check(1, "", sell);
        assert_eq!(live, Norm::GuardEmptyId, "delta empty-id live");
        assert_eq!(
            shadow,
            Norm::Retry {
                class: Nc::ProbeRequired,
                blocked: false
            },
            "delta empty-id shadow"
        );
        // Delta 2 — parsed `-4`: Live Indeterminate→TransientRetry, Shadow UnknownStatus→ProbeRequired.
        // CS-3 Slice E Pin 3 flipped the shadow (UnknownStatus TransientRetry → ProbeRequired), so the
        // §4.6 delta DIRECTION reversed vs the pre-flip `-17` delta: the persisted classifier now HOLDS
        // (`ProbeRequired`) while the legacy wire routing still re-drives (`TransientRetry`). `-17` is an
        // EQUAL row above (Live tonic-decode fails → ProbeRequired, matching the flipped shadow); `-4`
        // is the parsed-Indeterminate leaf whose legacy compat routing stayed TransientRetry.
        let (live, shadow) = drift_check(-4, "", sell);
        assert_eq!(
            live,
            Norm::Retry {
                class: Nc::TransientRetry,
                blocked: false
            },
            "delta parsed-minus-4 live"
        );
        assert_eq!(
            shadow,
            Norm::Retry {
                class: Nc::ProbeRequired,
                blocked: false
            },
            "delta parsed-minus-4 shadow"
        );
        // Delta 3 — TLS RemoteStatus: Live TransientRetry (compat projection), Shadow ProbeRequired.
        let (live, shadow) = drift_status(Status::unauthenticated("x"), PeerAuth::TlsProven, sell);
        assert_eq!(
            live,
            Norm::Retry {
                class: Nc::TransientRetry,
                blocked: false
            },
            "delta TLS-RemoteStatus live"
        );
        assert_eq!(
            shadow,
            Norm::Retry {
                class: Nc::ProbeRequired,
                blocked: false
            },
            "delta TLS-RemoteStatus shadow"
        );
    }
}
