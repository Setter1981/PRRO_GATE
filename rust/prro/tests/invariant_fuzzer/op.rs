//! Operation alphabet (spec §5) + the per-op DPS wire script.
//!
//! PURE, enumerable data — no execution.  The mapping
//! `WireResponse -> Result<CheckAck, DpsError>` and the feed into a
//! `ScriptedDps` queue belong to the Task 2 interpreter, NOT here.

/// Kill-point stages — the document / offline commit boundaries the kill-point
/// matrix (`kill_point_matrix.rs`, K1..K9) pins (spec §5: `crash@{...}`).  Pure
/// marker data; the Task 2 interpreter maps each to drop-injection (wire
/// stages) or stage-composition (non-wire boundaries).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    Acquire,
    Sign,
    Send,
    Kvt1,
    Kvt2,
    Finalize,
    OfflineAck,
    Drain,
}

/// The chain tip DPS claims to hold when it answers `-12 ERROR_BAD_HASH_PREV`.
///
/// The stub embeds this in the `"store "` field of the error message, so the
/// fuzzer's `-12` carries the SHAPE live DPS actually sends (captured
/// 2026-07-31, `bd PRRO_GATE-2ds`) rather than a bare code string.
///
/// Nothing consumes it yet — S7-1 retired the inline MAC-recovery orchestrator,
/// so `-12` simply HOLDS. It is here deliberately anyway: the fix for
/// `bd PRRO_GATE-3uo` makes guard-B accept an operator seed corroborated by this
/// very field, and that fix cannot be exercised generatively against a stub
/// whose `-12` carries no `store` at all.
///
/// Deliberately distinct from every `synth_unsigned_hash(lnd)` (those carry `lnd`
/// big-endian in the leading 8 bytes, so a leading `0xD9…` can never collide with
/// a document hash for any plausible `lnd`).
pub const DPS_RECOVERY_TIP: [u8; 32] = [
    0xd9, 0x51, 0x2c, 0x0d, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x11, 0x22, 0x33, 0x44,
    0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00, 0x0d, 0x15, 0x2c, 0x0d,
];

/// Peer-tip axis PHASE C-2 (spec §5) — the PEER's side of a HELD wire outcome, NAMED by the
/// generator because the wire itself cannot say it.
///
/// A held outcome is precisely one where no trusted envelope came back, so "did DPS take the
/// document" has no answer on the client side — production holds exactly because it cannot know.
/// The peer, however, DID one of the two things. Phase C-1 (the axis's own phase A/B) modelled that
/// as ignorance on both sides; C-2 splits it into the two worlds, so the model's mirror keeps
/// asserting through a hold instead of falling silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeerTruth {
    /// DPS accepted the document; its tip advanced onto it.  We hold ⇒ the chains DIVERGE, which is
    /// the real-world shape an operator's `Accepted` claim would (correctly) resolve.
    Took,
    /// DPS did not take it; its tip holds.  The chains still AGREE — which is what makes this branch
    /// the valuable one: nothing diverged, so every downstream assertion stays live.
    NotTook,
}

/// One DPS wire-call response (spec §5).  Not mapped to `Result<CheckAck, _>`
/// here — that is the Task 2 interpreter's job.  Pure enumerable data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WireResponse {
    Ack,
    Reject,
    Timeout,
    Superseded,
    BadHashPrev,
    NotFound,
    /// CS-3 Slice E oracle: a parsed DPS envelope carrying an unnamed non-zero status code
    /// (`-4 ERROR_UNKNOWN`, `-17`, …) → the `UnknownStatus` evidence leaf → `ProbeRequired` HELD.
    /// **Appended LAST** so existing regression-corpus seed indices are preserved. Unlike the
    /// other arms, this MUST reach the wire through the REAL production decode
    /// (`observe_check_reply` / `scripted_raw_observation`), NOT a legacy `DpsError` — a legacy
    /// `Indeterminate` degrades to `NoResponse` in `observe_faithful_from_legacy`, losing the
    /// `ProbeRequired` classification (see `interp::load_script` + `ScriptedDps` obs-override).
    UnknownStatus(i32),
    /// Peer-tip axis PHASE C-2 (spec §5, §4 rows 3 + 9) — a HELD send whose PEER-side truth is
    /// ANNOTATED by the generator.  **Appended LAST** (corpus-seed indices preserved).
    ///
    /// OUR side is byte-identical to [`WireResponse::Superseded`]: the same
    /// `ServerFiscalIdMismatch` reaches the same production routing (`WrapperBug` → a recorded HOLD,
    /// doc `SENDING` under `PENDING_APPLY`, node `STOP_MODE`).  That identity is deliberate — the
    /// leaf must add a peer fact, never a new client-side contract to re-verify; the whole delta
    /// lives on the other side of the wire.
    ///
    /// Why `Superseded` and not `Timeout`: `Timeout` is generator-EXCLUDED (its scenario is realized
    /// via `Crash` drop-injection), so its client-side routing has no differential coverage to
    /// inherit.  And the choice is honest for this leaf — a mismatched server fiscal id means the
    /// reply came back UNUSABLE, which is exactly a state where DPS may or may not hold the
    /// document.
    HeldWithPeer(PeerTruth),
    /// Lost answer (audit 2026-12-13 row 10) — the everyday fault: the request went out with the
    /// service alive and NO answer came back (a transport error after the call started, what the
    /// rehearsal relay produces), annotated with what the tax server did with the document.
    /// **Appended LAST** (corpus-seed indices preserved).  Client-side it is `Timeout`'s reply
    /// byte for byte (`DpsError::Transport`); the annotation reaches only the simulated server —
    /// `Took`: the server keeps the document (its tip, its latest check, its fiscal id);
    /// `NotTook`: the request never arrived.
    LostWithPeer(PeerTruth),
    /// bd `PRRO_GATE-6ax5` — the register is not registered (`-13 ERROR_NOT_REGISTERED_RRO`):
    /// online a definite refusal, like [`WireResponse::Reject`]; a drained document rests under a
    /// hold that waits for the register to be registered, and its shift is not touched.
    /// **Appended LAST** (corpus-seed indices preserved).
    NotRegistered,
    /// bd `PRRO_GATE-ljsc` — a drain's documents are taken up to one, and that one is answered
    /// `how`. `from_end` counts back from the END of the offline session (0 — the END itself, 1 —
    /// the last document of the backlog); past the first document it is the first ([`aimed_at`]).
    /// Only a drain is laid out by it.  **Appended LAST** (corpus-seed indices preserved).
    Aimed {
        from_end: u8,
        how: Aim,
    },
}

/// The answer an [`WireResponse::Aimed`] document gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Aim {
    /// `-14 ERROR_NOT_REGISTERED_SIGNER`, before the document has a number.
    SignerNotRegistered,
    /// `-5`, before the document has a number.
    SessionRefused,
    /// An answer that cannot be used: [`WireResponse::Superseded`]'s, byte for byte.
    Unreadable,
    /// `-13 ERROR_NOT_REGISTERED_RRO`: [`WireResponse::NotRegistered`]'s. **Appended LAST**.
    NotRegistered,
}

/// How many documents of a drain over a `backlog` are taken before the aimed one; `backlog` — the
/// END is the aimed one.
pub fn aimed_at(from_end: u8, backlog: usize) -> usize {
    backlog.saturating_sub(from_end.into())
}

/// An ORDERED queue of per-call wire responses for a wire-hitting op.  A real
/// path makes MULTIPLE wire calls (send -> last_chk -> drain probes), so a
/// single response per op is too weak — that is exactly where the convergence /
/// drain defects live (plan Task 1 audit MED).  The interpreter plays these
/// into the `ScriptedDps` queue in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpsScript(pub Vec<WireResponse>);

impl DpsScript {
    /// send -> Ack, last_chk -> Ack (the happy online / drain path).
    pub fn ack_path() -> Self {
        Self(vec![WireResponse::Ack, WireResponse::Ack])
    }

    /// send -> Ack, last_chk -> NotFound (SENT held pending probe; K4 shape).
    pub fn send_ack_then_last_not_found() -> Self {
        Self(vec![WireResponse::Ack, WireResponse::NotFound])
    }

    /// send -> Reject (a per-document DPS reject).
    pub fn send_then_reject() -> Self {
        Self(vec![WireResponse::Reject])
    }

    /// The n-th wire call (1-based) times out; the preceding calls Ack.
    pub fn timeout_at_call(n: usize) -> Self {
        let mut v = vec![WireResponse::Ack; n.saturating_sub(1)];
        v.push(WireResponse::Timeout);
        Self(v)
    }

    /// The server tip is superseded (a newer tip exists than the one sent).
    pub fn superseded_tip() -> Self {
        Self(vec![WireResponse::Superseded])
    }

    /// The send is rejected for a bad previous-hash chain link.
    ///
    /// ONE response, and that is the FULL contract: CS-3 S7-1 (R3) retired the
    /// inline MAC-recovery orchestrator, so a `-12` produces a
    /// `MacReseedPending` HELD (node `STOP_MODE`, doc rests `SENDING` under a
    /// `PENDING_APPLY` reservation) and there is **no second wire**. Pins:
    /// `write_path_stage4_send::minus_12_bad_hash_prev_records_held_stop_no_second_wire`,
    /// `record_outcome::rc05_bad_hash_prev_held_stop_mode`.
    ///
    /// A two-response "recovery cycle" script was written for this and then
    /// deleted: it modelled a retry that production no longer performs. The
    /// stale `error_routing.rs` comment describing "bounded ONE auto-recovery"
    /// is what made it look real — see `bd PRRO_GATE-3uo`.
    pub fn bad_hash_prev() -> Self {
        Self(vec![WireResponse::BadHashPrev])
    }

    /// Peer-tip axis PHASE C-2 — the HELD send of [`WireResponse::HeldWithPeer`]: one response, the
    /// leaf HOLDS (no `last_chk` follows a held send), and the peer's truth rides along.
    pub fn held_with_peer(truth: PeerTruth) -> Self {
        Self(vec![WireResponse::HeldWithPeer(truth)])
    }

    /// CS-3 Slice E: the DPS returns a parsed envelope with an unnamed non-zero status `code`
    /// (`-4`/`-17`) → `UnknownStatus → ProbeRequired` HELD (SENDING + STOP + PENDING_APPLY, one wire,
    /// no auto-resend). A single send response (the leaf HOLDS; no `last_chk` in the send path).
    pub fn unknown_status(code: i32) -> Self {
        Self(vec![WireResponse::UnknownStatus(code)])
    }

    /// Lost answer — the send's answer never came; the peer's truth rides along (one response:
    /// a held send makes no `lastChk`).
    pub fn lost_with_peer(truth: PeerTruth) -> Self {
        Self(vec![WireResponse::LostWithPeer(truth)])
    }

    /// The send is refused: the register is not registered.
    pub fn not_registered() -> Self {
        Self(vec![WireResponse::NotRegistered])
    }

    /// A drain whose document `from_end` back from the END is answered `how`.
    pub fn aimed(from_end: u8, how: Aim) -> Self {
        Self(vec![WireResponse::Aimed { from_end, how }])
    }
}

/// bd `PRRO_GATE-2ds` / `PRRO_GATE-hpc` — the outcomes of a T=112 `ask_offline_codes` replenish.
///
/// **Three leaves since phase D.** The comment that used to sit here said the ambiguous /
/// transport-timeout branch was "known-red until a live capture lands" per `RULING 2` §4
/// (`docs/RULINGS_2026-07-10_SHIFT_T112_AUTOZ.md`) — that was STALE. The capture landed in #351, and
/// the real blocker was something else entirely: the harness had no model of the PEER's tip, so an
/// ambiguous replenish (where DPS processed the request and we never saw the reply) had no way to
/// express "their chain moved and ours did not". The peer-tip axis is what unblocked it, which is
/// why this leaf lands in its phase D and not before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplenishLeaf {
    /// DPS grants a code window.  Prod persists the codes (`INSERT OR IGNORE`),
    /// advances the chain seed to `sha256(request_xml)` — a NON-DOCUMENT seed —
    /// and appends the durable witness row (migration 040), all in ONE
    /// `with_immediate` envelope.  Allocates NO `lnd`.
    Granted,
    /// DPS refuses server-side: NO codes persisted, NO seed advance, NO witness.
    ServerReject,
    /// Peer-tip axis PHASE D (bd `PRRO_GATE-2ds`) — the reply is LOST in transport **after** DPS
    /// processed the request.  **Appended LAST** (corpus-index preservation).
    ///
    /// Our side is byte-identical to a refusal: nothing is persisted, no code, no seed advance, no
    /// witness — the envelope commits only on a successful reply.  The PEER, however, re-based onto
    /// `sha256(request_xml)` exactly as it does for a granted one; it has no idea we never heard it.
    ///
    /// That asymmetry is the entire leaf, and it is why it could not be written before the axis
    /// existed: "granted" and "ambiguous" are indistinguishable on our side of the wire, and differ
    /// ONLY in where the peer's tip ends up. The consequence is a real-world trap — every later
    /// document chains onto a tip DPS has moved past, earning `-12` until an operator reseeds to the
    /// value DPS itself named.
    ///
    /// **Since 2026-12-21 the same call ASKS** (`offline_code_replenish::clear_ambiguity`): the
    /// simulated tax service answers that `lastChk` from its own ledger, its latest check is the
    /// request, and production advances the seed to the request's hash with its witness — a
    /// granted request without codes. The trap above is now [`ReplenishLeaf::AmbiguousUnasked`]'s.
    Ambiguous,
    /// The answer is lost after DPS processed the request AND the `lastChk` that follows it gets no
    /// answer either. **Appended LAST** (corpus-index preservation).
    ///
    /// The former `Ambiguous` prediction, unchanged: nothing on our side, the peer re-based. And
    /// the register now holds an OUTSTANDING ambiguity: a later `Replenish(_)` settles it first (the
    /// tax service is asked again, and this time answers) and only then plays its own leaf.
    AmbiguousUnasked,
}

/// Operation alphabet (spec §5).  Wire-hitting ops carry a [`DpsScript`]; there
/// is intentionally NO `go_offline` op — the offline lane is fixture-seeded
/// (spec §5).  Invalid / re-entry / replay ops are first-class so the generator
/// (Task 3) can deliberately emit them to exercise the guard / idempotency /
/// shared-predicate paths the M2-N1 / AUD-K8-1 / SW-1..3 bugs lived in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    // ── valid ──
    OnlineSell(DpsScript),
    GoOnline(DpsScript),
    /// Offline issuance is LOCAL — no wire call at issuance (spec §5:
    /// offline_sell consumes a code locally).  The offline doc's later wire
    /// interaction is driven by the `Drain` op's own `DpsScript`, so this
    /// variant carries no script.
    OfflineSell,
    /// PR-R-fuzz — a RETURN is chain-wise IDENTICAL to a SELL (consumes an
    /// `lnd`, advances the FN seed at the same boundary, participates in the
    /// D5 gate + offline-code pool identically — all three verified
    /// doc-type-agnostic in prod).  The SELL vs RETURN delta is purely
    /// differential-level (sum_out / wire `T=1`), never model state.  Mirrors
    /// the Sell pair: `OnlineReturn` carries a wire script; offline issuance is
    /// LOCAL so `OfflineReturn` carries none.
    OnlineReturn(DpsScript),
    OfflineReturn,
    /// Online service cash-in (службове внесення).  Wire-hitting; carries a script.
    OnlineServiceIn(DpsScript),
    /// Online service cash-out (службова видача).  Wire-hitting; carries a script.
    OnlineServiceOut(DpsScript),
    /// Offline service cash-in.  Issuance is local (OFFLINE_LOCAL_ACK + code
    /// consumed); drain/GoOnline submits it.  Mirrors `OfflineSell`/`OfflineReturn`.
    OfflineServiceIn,
    /// Offline service cash-out.  Issuance is local; drain/GoOnline submits it.
    /// Guard-3b (cash-floor) is NOT checked in-lease for offline — only
    /// pre-inbox L1 guard fires.  The fuzzer fixture always has sufficient
    /// cash after a prior `OfflineServiceIn`.
    OfflineServiceOut,
    /// Online shift-open path.  The script drives send/last.
    OnlineShiftOpen(DpsScript),
    /// Offline shift-open path.  Issuance is local; Drain/GoOnline submits it.
    OfflineShiftOpen,
    /// Online close-shift / Z-report path.  The production write path treats
    /// `Z_REPORT` as the close-shift wire artifact; the script drives send/last.
    OnlineZReport(DpsScript),
    /// Offline close-shift / Z-report path.  Issuance is local; later wire
    /// interaction is driven by the existing Drain/GoOnline ops.
    OfflineZReport,
    /// Online EPZ — видача готівки за ЕПЗ (cash advance against a card).
    /// Wire-hitting (`<C T='8'>`); carries a script.  Cash-OUT (`− epz_out`);
    /// guard-3c refuses (NoMutation) when the card sum exceeds cash-on-hand.
    OnlineEpz(DpsScript),
    /// Offline EPZ.  Issuance is local (OFFLINE_LOCAL_ACK + code consumed);
    /// drain/GoOnline submits it.  Mirrors `OfflineServiceOut`.
    OfflineEpz,
    /// L6 — X-report (поточний звіт): a LOCAL-ONLY, SIDE-EFFECT-FREE read of the
    /// current open shift's turnover.  Carries NO `DpsScript` (never hits the
    /// wire) and can be inserted at ANY point in a sequence.  The whole point is
    /// that it mutates NOTHING: no lnd, no seed, no code, no doc row, no inbox
    /// row, no shift transition — the model predicts `NoMutation` and the oracle
    /// asserts the six-point no-mutation set PLUS that the returned turnover
    /// snapshot (cash-on-hand) matches the model's tracked total.
    XReport,
    /// L5 — a SELL whose AMOUNT-SHAPE deliberately spans the four fail-closed
    /// pre-inbox input guards (`convert.rs`).  Unlike every other SELL op — which
    /// seeds an already-CONVERTED signer payload directly and enters at
    /// `inline::run` — this op drives the SELL THROUGH `convert_to_signer_payload`
    /// (the layer the L5 guards live in), so an over-cap / zero-price /
    /// zero-payment / underpaid shape is actually REFUSED pre-inbox (no row) and a
    /// `Valid` shape converts + issues.  Carries the violation `kind`; the wire
    /// script (for `Valid`) is fixed to `ack_path` (issuance-shape is orthogonal
    /// to the amount guard).  This is the "equivalent bounded strategy spanning
    /// the guard boundaries" the L5 fuzzer mandate asks for.
    L5Probe(L5Kind),
    Drain(DpsScript),
    Crash(Stage),
    Reboot,
    // ── invalid / re-entry / replay ──
    RepeatDrain,
    RepeatReboot,
    DuplicateIdemKey,
    GoOnlineWithoutBacklog,
    OfflineSellDuringGoingOnline,
    SellWithClosedShift,
    /// T=112 offline-code replenish — the ONLY op that moves the MAC chain seed
    /// WITHOUT minting a document.  Drives the REAL
    /// `OfflineCodeReplenishService`, so the durable witness (migration 040) and
    /// the `active_chain_tip` fold that bd `PRRO_GATE-hpc` added are exercised
    /// generatively rather than by directed tests alone.  Allocates no `lnd`,
    /// which is exactly what makes the witness's `lnd_at_write` ordering frame
    /// meaningful.
    Replenish(ReplenishLeaf),
    /// CS-3 operator-completion — the SOLE legal exit from a `PENDING_APPLY` + `STOP_MODE` HELD
    /// reservation (the eternal-BRICK guard).  Drives the real `admin::resolve_operator_pending`
    /// seam against the doc held by the most-recent wire op; a no-op when no held reservation rests.
    /// **Appended LAST** (preserves the `Op` discriminant order the regression corpus depends on).
    OperatorComplete(OperatorResolutionKind),
    /// Peer-tip axis PHASE C-2 (spec §4 row 12, §5) — `Crash(Stage::Send)` with the PEER's truth
    /// named.  **Appended LAST** (same corpus rule).
    ///
    /// A separate op rather than an annotated leaf because the leaf is provably never consumed: the
    /// crash parks INSIDE the `send_chk` await, after the envelope was handed over and the spy
    /// recorded it, but BEFORE the response queue is popped (`scripted_dps.rs`, the hang hook
    /// precedes the pop).  So the script has no say here — the choice has to be its own generator
    /// dimension, which is exactly what the spec's §5 says and what row 12 records.
    ///
    /// `NotTook` is the branch that buys coverage back: a bare `Crash(Send)` marks the run diverged
    /// forever, so phase A's mismatch assertion is dead for the whole REST of the sequence.  With
    /// the peer's refusal named, the two sides still agree and the assertion keeps its teeth.
    CrashSend(PeerTruth),
    /// Paid receipts (audit 2026-12-13 row 20, F12) — a SELL whose payment legs have the `shape`,
    /// driven THROUGH the ingress conversion (`convert_to_signer_payload`: change from one cash
    /// leg, `CHANGE_EXCEEDS_CASH`, `DECLARED_TOTAL_MISMATCH`) and then `inline::run`, online or
    /// offline by the node's mode.  The model predicts the drawer net of change and every Z's
    /// payment forms.  **Appended LAST** (same corpus rule).
    PaidSell(PaidShape),
    /// Paid receipts — a RETURN of the paid sale's goods, paid back in the `shape`, through the
    /// same conversion (the drawer floor on its cash leg included) and `inline::run`.
    PaidReturn(ReturnShape),
    /// Lost answer (audit row 10, F10) — one pass of the held resolver (`App::resolve_held_for_fn`,
    /// slice E1a, #502): `lastChk` answered by the simulated tax server, and — only when it shows
    /// the held document's predecessor — a resend of the SAME stored bytes, answered by the
    /// script's first leaf (`Ack`, or a lost answer annotated with the peer's truth).  The
    /// interpreter lets the resend window pass before and after the pass (the fuzzer has no
    /// clock; the window rule itself is the directed tests').  A no-op when no hold rests.
    /// **Appended LAST** (same corpus rule).
    HeldResolve(DpsScript),
    /// Print oracle (2026-12-15) — the cashier changes what is in the basket: every LATER sale /
    /// return of this register (online, offline, crashed or replayed alike) carries the basket's
    /// goods.  **Appended LAST**, after the paid-receipt and held-resolver ops, which landed
    /// first. Not an arm of `strategy::op()`: the generators put it between the drawn steps by a
    /// pure function of them (`strategy::with_baskets`), so it takes no draw and every seed and
    /// deterministic pin decodes to the steps it decoded to before.
    ///
    /// Why it exists: every receipt the alphabet minted was one untaxed line, so no Z ever carried
    /// a `<TXS>` row, and a printed report that dropped the excise (`ПОДАТОК 0.00` for a shift with
    /// excise, the 2026-12-15 rehearsal) passed every oracle. A basket changes NOTHING in the ledger
    /// (no row, no lnd, no seed, no code; the model predicts `NoMutation`): every basket totals
    /// `CASH_AMOUNT_KOP` paid by the one cash form, so the model's drawer and the Z's payment
    /// forms are what they were — only the tax groups of the lines differ. It governs the
    /// alphabet's seeded-payload receipts (`OnlineSell` / `OfflineSell` / `OnlineReturn` /
    /// `OfflineReturn` and the crashes that mint one), not [`Op::PaidSell`] / [`Op::PaidReturn`],
    /// which bring their own goods (group 1) and legs through the ingress conversion.
    Basket(Basket),
    /// The fuzzer's time axis (PRRO_GATE-91b) — the clock moves on by this many seconds: the
    /// ONE fixed clock the case's write path, drains, go-offline and automatic Z are judged and
    /// stamped by (`FuzzCtx::clock`, shared by every register of the case). Nothing reaches the
    /// gateway; time passes even while the process is down. **Appended LAST**; like the baskets
    /// it is not an arm of `strategy::op()` — the generators put it between the drawn steps by a
    /// pure function of them (`strategy::with_time`), so every seed and every deterministic pin
    /// decodes to the steps it decoded to before, plus the time steps.
    AdvanceClock(i64),
    /// The automatic Z's tick for the register (`App::auto_z_close_over_limit_for_fn` with the
    /// case's clock): a shift at or past 24 h is closed by its Z, online or offline by the node's
    /// mode; otherwise nothing. **Appended LAST**, generated like [`Op::AdvanceClock`].
    AutoZTick,
    /// Cash rounding — a sale or a return of a kopeck total settled in cash, with the rounding the
    /// client asks for (`cash_rounding_kopecks`), through the ingress handler itself
    /// (`handle_command`) and the write path behind it; or a wrong request, refused there. The
    /// script answers an online one. **Appended LAST**, generated like [`Op::Basket`]: put between
    /// the drawn steps by a pure function of them (`strategy::with_rounding`).
    Rounded(RoundedReceipt, DpsScript),
    /// Cash rounding — the cashier sends the register's last [`Op::Rounded`] request again under
    /// the same key: as it was, or (`other`) with another rounding. **Appended LAST**.
    RoundedRepeat {
        other: bool,
    },
    /// bd `PRRO_GATE-6ax5` — the verdict: the tax service does not know the register any more
    /// (every later call of its is answered `-13`), and the one mover puts the register into
    /// `DEREGISTERED`. From there on every op is refused or does nothing. No arm of
    /// `strategy::op()`. **Appended LAST**.
    Deregister,
    /// Bd `PRRO_GATE-yeue` — the cashier's key signs nothing for ONE document of this register's
    /// next step, then works again: the step's first `signs` signatures succeed (an offline
    /// session's BEGIN is one of its own), the next one fails. Nothing reaches the gateway by
    /// this step itself. Like the baskets no arm of `strategy::op()`: put before a drawn step by a
    /// pure function of the case (`signing::with_a_failing_key`). **Appended LAST**.
    KeyFails {
        signs: u8,
    },
}

/// The request of an [`Op::Rounded`] (shared with the link lanes). The model makes its legs
/// itself.
pub use crate::rounded_request::{RoundedReceipt, WrongRounding};

/// Paid receipts — the goods of every paid receipt: one line of 12 000 kop (tax group 1).
/// Documentation only: the interpreter and the model each keep their own copy of the amounts
/// (anti-shared-const).
///
/// The payment shape of an [`Op::PaidSell`] (goods 12 000 kop each):
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaidShape {
    /// One cash leg of exactly 12 000.
    ExactCash,
    /// One cash leg of 20 000: change 8 000 from it.
    OverpaidCash,
    /// One card leg of 12 000.
    CardOnly,
    /// Card 5 000 + cash 10 000: change 3 000 from the cash leg (never the card).
    CardAndCashWithChange,
    /// Cash 5 000 + cash 9 000: change 2 000 from the LARGER leg, the second.
    TwoCashLegs,
    /// Card 15 000 + cash 2 000: the change 5 000 exceeds the cash leg → `CHANGE_EXCEEDS_CASH`,
    /// nothing minted.
    ChangeExceedsCash,
    /// Cash 12 000 with a declared total of 12 500 → `DECLARED_TOTAL_MISMATCH`, nothing minted.
    DeclaredTotalMismatch,
}

/// The payment shape of an [`Op::PaidReturn`] (goods 12 000 kop, paid back exactly — a refund
/// gives no change).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnShape {
    /// Cash 12 000 out of the drawer (refused when the drawer holds less).
    Cash,
    /// Card 12 000 — the drawer is not touched.
    Card,
    /// Card 5 000 + cash 7 000 out of the drawer.
    CardAndCash,
}

/// What the receipts after an [`Op::Basket`] carry. Every basket's lines total 150.00, paid by
/// one cash leg of 150.00 (`CASH_AMOUNT_KOP`); the groups are the gateway's default tax table
/// (`runtime/bootstrap.rs` `DEFAULT_TAX_GROUPS`), seeded on the register when first used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basket {
    /// One line in no tax group — the alphabet's receipt before the basket existed.
    Plain,
    /// One line in «ГБ» (group 5: VAT 0 %, excise 5 % inside the price) — the rehearsal's group.
    Excise,
    /// One line in «Ж» (group 9: no VAT; printed `БЕЗ ПДВ`).
    NoVat,
    /// Three lines: «ГА» (group 4: VAT 20 % + excise 5 %), «ДБ» (group 7: excise 7.5 %, printed
    /// `ПФ`) and «Ж» — a receipt with three `<TX>` rows, one of them carrying both taxes.
    Mixed,
}

/// The operator's verified resolution of a HELD reservation.  A test-local mirror of the prod
/// `OperatorResolution` (op.rs must not import prod types into the generator); the interpreter maps
/// each kind to the real `OperatorResolution` when it drives `resolve_operator_pending`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorResolutionKind {
    /// DPS accepted (operator supplies the observed FN) → doc `SENT`, seed advances, node released.
    Accepted,
    /// DPS did not accept (ONLINE origin) → doc `REQUIRES_MANUAL_RECONCILIATION`, node released.
    NotAccepted,
    /// OFFLINE-origin not accepted → doc RMR + OLA-cohort cancel + chain rewind.
    NotAcceptedOffline,
    /// `-12` MacReseed (operator supplies the corrected seed) → doc RMR, seed re-based, node released.
    MacReseed,
}

/// L5 amount-shape for an [`Op::L5Probe`].  Each violation kind targets exactly
/// one of the four fail-closed pre-inbox guards in `convert.rs`; `Valid` is the
/// admit-and-issue control.  The interpreter builds a `CanonicalCommand` with the
/// matching amount shape and drives it through `convert_to_signer_payload`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L5Kind {
    /// G1 — a single cash payment of 5_000_000 kop (Σ cash > 4_999_999 cap).
    OverCap,
    /// G2 — a good priced 0 (item_sum_kop == 0).
    ZeroPrice,
    /// G3 — a card leg that covers the good + a zero-amount cash leg.
    ZeroPayment,
    /// G4 — a good of 1000 kop paid by a 900-kop cash leg (underpaid).
    Underpaid,
    /// Control — a good of 15_000 kop paid in full by cash (converts + issues).
    Valid,
}

impl Op {
    /// CS-3 Slice E — the wire `DpsScript` carried by an online wire op that mints a HELD-able Doc
    /// (rests SENDING under a reservation), for the held-witness delivery-axis oracle.  `None` for
    /// non-wire / offline / recovery ops (`GoOnline` / `Drain` produce a `Recovered` ledger-delta,
    /// not a single held Doc, so they are intentionally excluded).
    pub fn wire_script(&self) -> Option<&DpsScript> {
        match self {
            Op::OnlineSell(s)
            | Op::OnlineReturn(s)
            | Op::OnlineServiceIn(s)
            | Op::OnlineServiceOut(s)
            | Op::OnlineEpz(s)
            | Op::OnlineShiftOpen(s)
            | Op::OnlineZReport(s)
            | Op::Rounded(_, s) => Some(s),
            _ => None,
        }
    }
}
