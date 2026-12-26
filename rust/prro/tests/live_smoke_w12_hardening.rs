//! **Live DPS smoke tests for W12 hardening cycle (2026-05-25)**.
//!
//! All tests `#[ignore]`'d by default — opt-in execution requires
//! operator to provide live DPS endpoint:
//!
//! ```bash
//! # Default endpoint (cabinet.tax.gov.ua:9443 per operator):
//! cargo test --features test-support \
//!     --test live_smoke_w12_hardening -- --ignored --nocapture
//!
//! # Or override endpoint via env var:
//! PRRO_LIVE_DPS_ENDPOINT=https://dev-cabinet.tax.gov.ua:9443 \
//!     cargo test --features test-support \
//!     --test live_smoke_w12_hardening -- --ignored --nocapture
//! ```
//!
//! ## Smoke matrix
//!
//! - **A: DPS reachability ping** — `live_smoke_a_dps_reachability_
//!   ping`: GrpcDpsChannel::connect + last_chk з dummy CheckSignBlob.
//!   Confirms TLS handshake + HTTP/2 stream creation + wire round-trip
//!   parsing.  Only `DpsError::Transport` counts as smoke FAIL (any
//!   typed application-level response = healthy).
//!
//! - **B: Kvt1Reentry lastChk live response shape** —
//!   `live_smoke_b_kvt1_reentry_by_server_fiscal_no_typed_response`:
//!   the gateway's own question (`tax_answer::ask_whole`) and what it
//!   makes of a real answer; any answer but "no answer" passes.  (The
//!   name is from when the question went through a lookup by number.)
//!
//! ## Important caveats (per operator memory)
//!
//! 1. **DPS rate limit** (`project_dps_rate_limit`): test server
//!    returns status=-4 after too many errors з 5-minute cooldown.
//!    DO NOT run smoke tests in loop або frequently — sparse manual
//!    invocation only.
//! 2. **No CMS signing required**: smoke tests use dummy
//!    `CheckSignBlob(vec![0u8; 32])` — DPS will reject as
//!    Authorization / Server / Decode but that proves wire path
//!    works.  Real signing (jkurwa sidecar + JKS keys) is OUT OF
//!    SCOPE for these reachability smokes — covered by separate
//!    full receipt cycle tests (Sprint 7 style, NOT this file).
//! 3. **Hardening layer in-scope**: tests confirm that если DPS is
//!    reachable + returns typed responses, W12 hardening layer
//!    (Tier triggers / admin reset / orphan scanner) would react
//!    correctly.  Full hardening reaction proof requires manual
//!    integration test з real fiscal_documents seeding (out of
//!    smoke scope).

use prro::services::reconciliation::tax_answer::{ask_whole, Raw};
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::CheckSignBlob;
use prro::transports::dps::error::DpsError;
use prro::transports::dps::grpc::GrpcDpsChannel;
use std::time::Duration;

/// Default endpoint per operator's smoke confirmation 2026-05-25.
/// Override via `PRRO_LIVE_DPS_ENDPOINT` env var to point at a
/// different endpoint (e.g., `https://dev-cabinet.tax.gov.ua:9443`).
const DEFAULT_ENDPOINT: &str = "https://cabinet.tax.gov.ua:9443";

/// Env var name для endpoint override.  Allows operator to switch
/// between prod / dev / staging without source edits.
const ENV_VAR_ENDPOINT: &str = "PRRO_LIVE_DPS_ENDPOINT";

/// Per-call deadline for smoke tests.  15s is generous (typical DPS
/// response ~1-3s); covers slow TLS handshake + intermittent network
/// hiccups during manual smoke runs.  NOT for production tuning —
/// real W12 drain uses operator-configured per-FN timeout.
const SMOKE_TIMEOUT_SECS: u64 = 15;

fn resolve_endpoint() -> String {
    std::env::var(ENV_VAR_ENDPOINT).unwrap_or_else(|_| DEFAULT_ENDPOINT.to_string())
}

/// **Live Smoke A0 — DPS connect-only handshake (2026-05-25)**.
///
/// **Purpose**: cheapest possible reachability test — just `GrpcDpsChannel
/// ::connect`, no RPC call.  Separates "TCP + TLS handshake works" from
/// "actual gRPC RPC reaches DPS application layer".  Use коли Smoke A
/// fails з `gRPC Unknown: transport error` to differentiate:
///   - A0 PASS + A FAIL = handshake works, but mTLS / client cert /
///     gRPC negotiation issue post-handshake (likely operator-env mismatch).
///   - A0 FAIL = TCP/TLS broken (DNS / network / firewall / cert
///     trust store / endpoint URI).
///
/// **Method**: `GrpcDpsChannel::connect` only.  Connection is eagerly
/// established per `connect()` doc — connect-time TLS handshake + HTTP/2
/// SETTINGS exchange happen here.  Drop channel immediately after.
///
/// **Pass criterion**: connect succeeds.
/// **Fail criterion**: connect returns Err (Transport / invalid URI / etc.).
#[tokio::test]
#[ignore = "live DPS endpoint required; opt-in via cargo test -- --ignored"]
async fn live_smoke_a0_dps_connect_only_handshake() {
    let endpoint = resolve_endpoint();
    println!("\n=== Live Smoke A0: DPS connect-only handshake ===");
    println!("Endpoint: {endpoint}");
    println!("Timeout:  {SMOKE_TIMEOUT_SECS}s\n");

    let result = GrpcDpsChannel::connect(&endpoint, Duration::from_secs(SMOKE_TIMEOUT_SECS)).await;

    match result {
        Ok(_channel) => {
            println!(
                "Smoke A0 PASS: TCP + TLS handshake + HTTP/2 SETTINGS exchange \
                 OK (channel established eagerly per connect() contract)"
            );
        }
        Err(e) => {
            panic!(
                "Smoke A0 FAIL: GrpcDpsChannel::connect — TCP / TLS handshake \
                 / DNS / firewall / cert trust store broken.  Endpoint: \
                 {endpoint}.  Error: {e:?}"
            );
        }
    }
}

/// **Live Smoke A — DPS reachability ping (2026-05-25)**.
///
/// **Purpose**: confirms Rust `GrpcDpsChannel` can establish TLS
/// handshake + HTTP/2 stream + complete a wire round-trip against
/// the configured live DPS endpoint.
///
/// **Method**: `GrpcDpsChannel::connect` + `last_chk` з dummy
/// `CheckSignBlob(vec![0u8; 32])`.  DPS will reject the dummy sign
/// (Authorization / Server error expected) but the rejection itself
/// proves: TLS works, HTTP/2 works, gRPC works, response parses.
///
/// **Pass/Fail criteria**:
/// - PASS: any `Ok(_)` OR `Err(DpsError::{NotFound, Server,
///   Authorization, Decode, ServerFiscalIdMismatch})` response.
/// - FAIL: `Err(DpsError::Transport)` — wire-level brokenness
///   (network / TLS / DNS / handshake timeout).
/// - FAIL: panic on `GrpcDpsChannel::connect` — endpoint URI
///   invalid OR cannot establish TCP/TLS.
#[tokio::test]
#[ignore = "live DPS endpoint required; opt-in via cargo test -- --ignored"]
async fn live_smoke_a_dps_reachability_ping() {
    let endpoint = resolve_endpoint();
    println!("\n=== Live Smoke A: DPS reachability ===");
    println!("Endpoint: {endpoint}");
    println!("Timeout:  {SMOKE_TIMEOUT_SECS}s\n");

    let channel = GrpcDpsChannel::connect(&endpoint, Duration::from_secs(SMOKE_TIMEOUT_SECS))
        .await
        .unwrap_or_else(|e| {
            panic!(
                "Smoke A FAIL: GrpcDpsChannel::connect — wire-level connectivity \
                 broken (TLS / DNS / network / handshake timeout).  Endpoint: \
                 {endpoint}.  Error: {e:?}"
            )
        });

    let dummy_sign = CheckSignBlob(vec![0u8; 32]);
    let result = channel.last_chk(&dummy_sign).await;

    println!("Response: {result:?}\n");
    match result {
        Err(DpsError::Transport(msg)) => {
            panic!(
                "Smoke A FAIL: wire-level Transport error на last_chk RPC — \
                 connection established but mid-call failure.  Likely: server \
                 reset / deadline / proxy issue.  Error: {msg}"
            );
        }
        Ok(_) | Err(_) => {
            // ANY typed application-level response = wire path healthy.
            println!("Smoke A PASS: wire path operational (TLS + HTTP/2 + gRPC + response parse)");
        }
    }
}

/// **Live Smoke B — the gateway's own question, live response (2026-05-25)**.
///
/// **Purpose**: the one question every place asks
/// (`tax_answer::ask_whole`) and the shape it gives a real answer.
///
/// **Method**: `ask_whole(dummy_sign)`.
///
/// **Pass/Fail criteria**:
/// - PASS: any answer (a refusal, an answer that says nothing, "no
///   document", a check).
/// - FAIL: `Raw::NoAnswer` — hardening layer would auto-offline на
///   wire issue.
///
/// **Significance**: combined з Smoke A passing, validates that
/// post-hardening Rust drain layer would react correctly given a
/// live DPS context.  Full reaction proof (Tier triggers firing,
/// admin reset working live) requires manual integration з seeded
/// fiscal_documents — out of smoke scope.
#[tokio::test]
#[ignore = "live DPS endpoint required; opt-in via cargo test -- --ignored"]
async fn live_smoke_b_kvt1_reentry_by_server_fiscal_no_typed_response() {
    let endpoint = resolve_endpoint();
    println!("\n=== Live Smoke B: the gateway's own question ===");
    println!("Endpoint: {endpoint}");
    println!("Timeout:  {SMOKE_TIMEOUT_SECS}s\n");

    let channel = GrpcDpsChannel::connect(&endpoint, Duration::from_secs(SMOKE_TIMEOUT_SECS))
        .await
        .unwrap_or_else(|e| panic!("Smoke B FAIL: GrpcDpsChannel::connect — {e:?}"));

    let dummy_sign = CheckSignBlob(vec![0u8; 32]);
    let asked = ask_whole(&channel, &dummy_sign).await;

    println!("Response: {asked:?}\n");
    assert_ne!(
        asked.raw,
        Raw::NoAnswer,
        "Smoke B FAIL: no answer — hardening layer would treat it as an \
         auto-offline trigger.  Error: {}",
        asked.reason()
    );
    println!("Smoke B PASS: {:?}", asked.raw);
}
