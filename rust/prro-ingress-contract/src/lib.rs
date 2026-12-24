//! `prro-ingress-contract` — the **ingress boundary** of the PRRO gateway.
//!
//! Future home of the **ingress port** (the trait each protocol adapter — REST
//! / XML-RPC / Maria — implements) and the `CanonicalIngressEnvelope` value the
//! adapters normalise raw protocol payloads into before the write-path sees
//! them. It draws the seam between *"how a request arrived on the wire"* and
//! *"the one canonical shape the core reasons about"*, so the engine never
//! learns a protocol's shape and a new protocol never reaches into the engine.
//!
//! CS-1d (`docs/superpowers/specs/2026-07-14-cs1-contract-behaviour-neutral-skeleton.md`
//! §8 item 5) creates this crate as an **empty dependency skeleton** — a crate
//! boundary only. **No ports, no traits, no types, no dependencies** (not even
//! `prro-domain`); those land in a later sprint (specs #3–5 / CS-6) when the
//! ports are defined. The RP-CS1-4 DAG gate
//! (`prro-domain/tests/rp_cs1_4_contract_dag.rs`) pins that this crate reaches
//! no adapter/IO crate and stays orthogonal to the dps/fleet contracts.
//!
//! # Refusals of the whole gateway (not of one request)
//!
//! Two machine codes a client may get on ANY route (`POST /v1/ingress/:source`,
//! `GET /v1/status/:fn`, `GET /v1/print/:fn`, `GET /v1/request/:fn`) while the gateway cannot
//! serve for a moment: HTTP `503`, the usual error envelope (`ok: false`, `error_code`, `error_message` — a short
//! text for the cashier), and a `Retry-After` header (seconds). The request was NOT taken:
//! nothing was recorded — no inbox row, no document — so **the client repeats the same request
//! with the same `idempotency_key`** after `Retry-After`; the repeat is answered as the first
//! request would have been (never a second document). Plain string constants only: this crate
//! still carries no types and no dependencies.

#![forbid(unsafe_code)]

/// The gateway is starting: its listeners are bound, but its core does not serve yet (the
/// databases are being opened and the start-up recovery runs). Short `Retry-After`.
pub const GATEWAY_STARTING: &str = "GATEWAY_STARTING";

/// The gateway is installing a new version of itself: it stopped taking requests before its
/// core stopped, and answers this until the new version serves (`GATEWAY_STARTING` may follow
/// while the new version starts).
pub const GATEWAY_UPDATING: &str = "GATEWAY_UPDATING";
