# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

---

# Multi-Protocol PRRO Gateway — project operating instructions

## Project intent

This repository is building a **local PRRO gateway core** for Ukraine with:
- canonical model
- staged write-path
- multiple ingress protocols
- multiple backend/transport profiles
- offline behavior
- local archive
- recovery and reconciliation

Do not treat this as a greenfield toy service. It is an edge fiscal system with operational and legal risk.

---

## Development commands

All commands run from `rust/`. **The Python tree under `src/prro_gateway/` is the retired
pre-Rust scaffold** — it is not built, not tested by CI, and not deployed. Do not change it and do
not treat it as documentation of current behaviour.

```bash
# Run the gateway (boots, migrates, serves until SIGINT/SIGTERM)
cargo run -p prro -- serve --config <path/to/config.yaml>

# Apply migrations and exit
cargo run -p prro -- migrate --config <path>

# Preflight diagnostics (config, DB, lock, listen); --live adds READ-ONLY DPS probes
cargo run -p prro -- doctor --config <path> [--live --fn <fiscal_number>]

# Operator-only intervention paths
cargo run -p prro -- admin <subcommand>

# Tests — the merge gate (same command CI runs)
cargo nextest run -p prro --features test-support --locked

# Single binary / by pattern
cargo nextest run -p prro --features test-support --locked -E 'binary(invariant_scan)'
cargo nextest run -p prro --features test-support --locked -E 'test(concurrency)'

# Static gates (required contexts)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --features test-support -- -D warnings
```

The invariant fuzzer runs inside the required `cargo nextest run -p prro` step; `FUZZ_CASES`
scales the capstones (PR default 256, nightly 4096). In the pull-request workflows the seed is
FIXED (`PROPTEST_RNG_SEED` in `rust-prro.yml` and `mutation-diff.yml`): the gate runs the same
cases every time, so a required check does not redden by chance on an old finding of main's code.
The random search is the nightly run on the build server (no seed); what it finds goes to the
tracker and the regression files. A local run has no seed unless you set one. Tests use per-case
temp-file SQLite with the real migration set applied.

---

## Architecture overview

**Workspace root:** `rust/` — the gateway crate is `rust/prro/`; the pure domain vocabulary
(`DocState`, `ShiftState`, `DocType`, ids, the sealed delivery algebra) lives in `rust/prro-domain/`.
Sibling crates: `prro_crypto` / `prro_crypto_v2` (DSTU signing), `prro_sidecar`, `maria304_driver`,
the print service (`print-contract`, `print-service`), and the contract crates (`prro-ingress-contract`, `prro-dps-contract`,
`prro-fleet-contract`, `prro-testkit`).

**Request flow (all paths under `rust/prro/src/`):**
```
runtime/ingress/server.rs        ← axum router: POST /v1/ingress/:source, GET /v1/status/:fn, GET /v1/print/:fn, GET /v1/request/:fn
  → runtime/ingress/{preflight,convert,handler}.rs  ← validate + normalize to the canonical command
  → db/repositories/ingress_inbox.rs                ← idempotent inbox row (NEW/PROCESSING/DONE/…)
  → services/write_path/inline.rs                   ← drives the stages, single-writer per fiscal_number
      stage_acquire.rs   ← guards (node mode, shift, cash, offline limits) + lnd allocation
      stage_sign.rs      ← canonical XML + DSTU signature (offline code stamped in-band, B9)
      stage_offline_ack.rs ← offline durable commit → OFFLINE_LOCAL_ACK
      stage_send.rs      ← wire send + advance-at-SEND (Sending→Sent CAS)
      stage_finalize.rs  ← KVT1/KVT2 → ACK
  → transports/dps/                                 ← gRPC channel to DPS (no `router` module)
  → services/reconciliation/ (boot_phase, online_convergence, operator_completion, …)
  → services/offline_sync/ (backlog_drain, offline_code_replenish, return_online_probe, …)
```
`app.rs` is the DI/boot root (`App::boot`); `runtime/supervisor.rs` owns the background loops.

**Persistence:** SQLite WAL via `rust/prro/src/db/repositories/` — sole source of truth. A per-FN
write lease (`App::acquire_fn_gate`) enforces single-writer per `fiscal_number`; write transactions
go through `db::tx::with_immediate` (`BEGIN IMMEDIATE`), and `WriteTxConn` is the compiler-enforced
proof that a repository call is tx-bound. Migrations live in `rust/prro/migrations/` and are applied
by **sqlx** with checksum enforcement (`db/mod.rs`): the live set is `001_baseline.sql`,
`002_transport_trace_is_probe.sql`, then `025`–`044` (003–024 were squashed into the baseline; `041` is data only — CA addresses; `042` is `cashier_roles`, the cache of the cashier / senior-cashier role the tax service holds; `043` drops the one-BEGIN/END-per-shift index — every outage is its own offline session, and the boundary documents' identity is per session; `044` is `scheduled_z` — a register's optional daily Z time, run by the existing auto-Z), `045` (the problem journal — `problems`, `user_reports`, `gateway_meta` (run marker, telemetry consent, install id, the self-update's "only by the button" switch), written only by the journal / telemetry loops and the admin switches, never by the write path), `046` (two per-document indexes) and `047` (`offline_sessions.aborted_at` — an ABORTED session's own end mark for the 168 h monthly offline budget, backfilled from the session's `OFFLINE_SESSION_ABORTED` audit row; `closed_at` stays NULL on ABORTED), `048` (`print_settings` — a register's paper width, console auto-print, card-slip block and receipt footer; no row = defaults; additive), `050` (`ux_fd_fn_zrn` no longer counts a `REJECTED` document: a definitely refused Z's number is given back and the retry carries it), `052` (`cash_carry_settings` + `shifts.opening_cash_mode` — a register's cash between shifts: carry, or reset like WebCheck; no row = reset; additive) and `054` (`excise_sale_settings` — a register's "sale of excisable goods is allowed" setting, the operator's permission (licence in the licensees' register, or goods that need none); no row = not allowed: a SALE with a line in an excise tax group is refused at the ingress `EXCISE_SALE_NOT_ALLOWED`, and a line in an excise group needs its УКТ ЗЕД code on a sale and a return `EXCISE_UKTZED_REQUIRED`; the same row's `whole_units_only` — "sale by whole bottles only", default off — turns on the strict check of excise stamps for a shop selling by the piece (a whole quantity, as many stamps as units, a fractional quantity with stamps refused; a venue selling by volume leaves it off), while on every register a stamp is exactly 4 Latin capitals + 6 digits and is given once per receipt; additive). `049` is taken by an unmerged branch; `051` is unused; `053` replaces the two one-active-shift unique indexes (`uq_active_shift_per_fiscal`, `ux_shifts_one_open_per_fn`) with `ux_shifts_one_working_per_fn`, which no longer counts `CLOSING_LOCAL_PENDING_DRAIN` — a shift closed offline may stand beside the register's next shift as a DETACHED shift (CLPD, or after an escalation RMR, and not `node_state.current_shift_id`; derived, never stored; its only moves are the three explicit functions of `services/shift/transition.rs`, and nothing in the write path opens a shift beside a closing one yet); no row rewritten; applied after 054 / 055 / 056 on a database that already has them; its reverse script is refused while ANY detached shift exists (an explicit guard, first in the script). `055` is `excise_stamp_marks` — the ledger of excise stamps sold (`SOLD`) and returned (`RETURNED`), one row per distinct stamp of a SALE / RETURN document, written only by `stage_acquire` in the transaction that mints the document, scoped by the register's `fiscal_mode` (test and production registers never see each other's stamps); whether a stamp is held is derived from its marks' documents' states — walking the stamp's marks in order, a sale adds a holder while it `fiscal_documents::holds`, an issued return (`is_issued`) takes one away, never below none — so recovery, the drain, operator completion and the `NotAcceptedOffline` rollback write nothing to it; step S1 only records and audits a resale (`EXCISE_STAMP_RESALE_OBSERVED`) and never refuses; backfilled from the stored payloads; additive. `056` is `document_header_snapshots` + `fiscal_documents.header_snapshot_id` — the header a document was issued under (the business's name, the point's name and address, both tax numbers, the test mark: what the signed bytes do not carry) and the register's tax letters (every group of its table, deactivated ones included, taken from the same one read of the secure tax table before the write transaction that builds the tax snapshot; `null` = not recorded), content-addressed per register by its text, pinned only where a row is minted (`stage_acquire` with the letters, the drain's offline-session END without) in the transaction that mints it and never changed, backfilled from each register's current settings with the letters not recorded; a stored document is printed under it and refused without one, and its letters come from it alone — a group it does not hold is refused; only a snapshot without letters (a document issued before letters were recorded) reads them from today's tax table, as the X and the period report do; the first migration above the 0.2.1 floor, with its reverse script; additive. `057` (`ux_fd_fn_zrn` no longer counts a Z that a "not accepted" ruling took out of the chain — `CANCELLED`, or `REQUIRES_MANUAL_RECONCILIATION` with `chain_superseded_at`: its number goes back to the counter in the ruling's transaction and the shift's next Z carries it, so the register's Z numbering has no gap; the migration rewrites no row; its reverse script is never refused: it clears `z_report_number` of a dead Z only where `050`'s index would collide — another Z carries the number, the counter hands it out next, or two dead Zs share it — the number staying in the signed XML and, when it was given back, in the ruling's `OPERATOR_COMPLETION` row). `058` is `register_listeners` — a register's listener made on the settings page (kind, loopback address, port; one row per register, a port once; no row = none; additive; its reverse script drops the table, so such a register then needs a `[[listeners]]` entry). `059` is `cash_rounding_settings` — how a register's cash console rounds a cash receipt: `TEN` (to 10 kopecks, 1–4 down, 5–9 up), `FIFTY` (the National Bank's table to 50 kopecks) or `NONE`; no row = `TEN`; written only by `admin_w4_z0::set_cash_rounding_by` (the settings page and `prro admin set-cash-rounding`, audit `ADMIN_FN_CASH_ROUNDING_SET`); additive; its reverse script drops the table. A migration of either chain that is not in that chain's set shipped in 0.2.1 (`FLOOR_0_2_1` for `migrations/`, `FLOOR_SECURE_0_2_1` for `migrations_secure/`, in `db/migrations_undo.rs` — sets: a free number below the highest counts too) needs its reverse script `<same file name>.sql` in `rust/prro/migrations-undo/` or `rust/prro/migrations_secure-undo/` (rules in `migrations-undo/README.md`) or an entry with the reason in `IRREVERSIBLE` / `IRREVERSIBLE_SECURE`, or the gate test `migrations_undo` fails.

**State machines to know:**
- Document — **14 states** (`prro-domain/src/enums.rs`, CHECK in migration `025`): happy path
  `PREPARED → SIGNED → ENCRYPTED → SENDING → SENT → KVT1 → KVT2 → ACK`. `SENDING` is the ADR-M3-A9
  intent marker written BEFORE the wire send (boot recovers `Sending → ErrorRetryable` with ZERO
  re-sends — boot never sends). The only resend is the held resolver's (slice E1a,
  `held_resolution.rs`; since slice E2 also for an offline document the drain holds after a lost
  answer or a send that never left, and for the END of the offline session being delivered, held
  the same way — `held_resolution::is_held_session_end`): the SAME stored bytes, only when `lastChk` shows the held
  document's predecessor (for the register's first document: no check at all — "no document of this
  register"), at most three wire attempts per document in total by itself (an attempt
  that provably never left is not counted); the
  operator's «Передати ще раз» (`delivery_retry.rs`: a document the drain holds, the held END of
  the session being delivered, or an online one the resolver may resend) sends through the same
  door with no cap. Online the resolver takes a hold after a lost answer / `-3` of the types of ONE
  list (`AUTO_RESOLVABLE_DOC_TYPES`: sale, return, service cash, cash advance, `SHIFT_OPEN`,
  `Z_REPORT`; not `SHIFT_CLOSE`), and its acceptance moves the shift as a person's `Accepted`
  does. A "not accepted" ruling is refused while a resend (anybody's) is inside its window. The
  test server refuses an exact copy of a document it holds with `-12` naming its own hash, and
  acceptance still needs the id from `lastChk` or the answer. M3b Pattern C adds
  `OFFLINE_LOCAL_ACK` (durable offline commit, precedes drain). Non-happy terminals: `REJECTED`,
  `CANCELLED`, `ERROR_RETRYABLE`, `REQUIRES_MANUAL_RECONCILIATION`, `ABORTED` (post-sign refusal,
  never issued). An online
  sale/return/service-cash whose send provably never left (`NoResponse{LocalHandshakeFailure}`)
  goes `SENDING → ABORTED` (register not stopped; the reservation stays `SUBMITTED_UNKNOWN`, the
  scan accepts it only with that evidence) and the same request is re-issued offline under a
  derived request id; replay of the original answers the re-issue.
- Shift (M3b 9-state expansion per `docs/superpowers/specs/2026-05-17-m3b-shift-state-expansion.md`): `Created → Opening → OpenedLocalPendingDrain → Opened → ClosingLocalPendingDrain → Closing → Closed / RequiresManualReconciliation / Error`. Manual reconciliation is "ЧП из ЧП" (extremely rare per 4-year operator empirics); EscalateManual is reserved for truly unrecoverable cases. **Note (verified 2026-07-30):** the five recovery classes named in the M3b spec (AutoOfflineFallback / TechSupportEscalation / KeyRotationPending / MacReseedRecovery / TechSupportRepair) have **zero occurrences in the Rust source** — they are spec vocabulary, not shipped code. The implemented taxonomy is `RetryClass` in `services/write_path/error_routing.rs`, and an unrecognised DPS code fails **closed** (WrapperBug → `ErrorRetryable` + CRITICAL audit + node `STOP_MODE`); nothing auto-switches to offline. A shift document resting `KVT1` behind a newer document of ours (`online_convergence`) counts towards the five-tick bound that sends the shift to manual reconciliation only when (a) the chain proof did not hold on an answer that can be read, or cannot hold locally — an answer that says nothing (`tax_answer::Reading::NoAnswer` / `SaysNothing` / `Empty`) is not a tick — and (b) the document's shift is `node_state.current_shift_id`: an earlier shift's Z never moves the open shift. The count is a total per document, not consecutive. Online, `OPENING → OPENED` and `CLOSING → CLOSED` happen in the transaction of the `Sending → Sent` CAS, so such a document does not hold its shift in `OPENING` / `CLOSING` (the bound's original premise; whether the bound should remain is open, bd `PRRO_GATE-xzsz`).
- Offline session: `OPENING → OPEN → DRAINING → CLOSED / ABORTED`, and `DRAINING → OPEN` (`DRAINING`
  replaces the earlier `CLOSING` naming; the CHECK now lives in `001_baseline.sql` after the 003–024
  squash). The interrupted drain (bd `PRRO_GATE-e69` step 3, `offline_sync/drain_interrupt.rs`): when
  the tax service cannot be asked in the middle of the drain, the supervisor's loops (never the drain
  function or the resolver's core, which only report it) move the node `GOING_ONLINE | STOP_MODE →
  OFFLINE` and the session `DRAINING → OPEN` — the register sells offline in the same session, a
  resting drain hold included (the fence's one exemption; never a hold the tax service already
  answered for a person: `HOLD_NEEDS_A_PERSON`) — and once the tax service answers something that
  can be read, the classic stop is restored and today's rules apply unchanged. An answer that says
  nothing about what it holds (an error status of the call, `-3` / `-4`, a body that does not
  decode, a check that cannot be opened — `RetryClass::TransientRetry` on
  `ProbeOutcome::Unexpected`, or an unopenable check) counts as no answer: it neither restores the
  stop nor marks the hold for a person. Every interrupt runs under the register's write
  lease (after the App reconcile mutex for the drain's); the drain's back-off is kept, and the
  return-online probe tick leaves a register alone while its drain is not due. A session's backlog
  is done when every offline document of it is `ACK`, ruled out (`REQUIRES_MANUAL_RECONCILIATION` +
  `chain_superseded_at`), or never owed (`CANCELLED` / `ABORTED`) —
  `fiscal_documents::session_drain_completable`. The drain then sends the END (none without a live
  BEGIN) and closes the session `CLOSED`, so a "not accepted" ruling no longer leaves the register
  in `GOING_ONLINE` for ever. If the shift's own Z or offline opening is among the dead ones, the
  shift goes to manual reconciliation instead.
- Node: `ONLINE / GOING_OFFLINE / OFFLINE / GOING_ONLINE / BLOCKED / STOP_MODE / CRYPTO_DEGRADED`

**Persistence model** (M3b architectural pin): `fiscal_documents` holds issued receipts **plus their non-issued terminal artifacts** — the real pin is **"no doc rests in a non-terminal state (`PREPARED`/`SIGNED`/`ENCRYPTED`) at a quiescent boundary"** (this is what bug #192 and the boot-resume twin P1 violated), NOT a literal "issued-only" table. Two refusal classes differ: **pre-acquire / invalid-ingress** refusals are rejected before any row is minted → `audit_log` only, never `fiscal_documents`; **DPS terminal rejects** act on an already-minted doc, and A.3 splits them by the SEND boundary — **advance-at-SEND**: the online chain seed advances atomically with the `server_fiscal_no` stamp at the `Sending→Sent` CAS (that CAS IS the online-issuance moment, not ACK). A **pre-SENT reject** (before the seed advance / sfn stamp) → `Sending → Rejected` CAS, so a **non-issued `Rejected` row legitimately rests** (lnd consumed, seed NOT advanced — **D2 pin survives verbatim**). A **post-SENT reject** is issued-but-unconfirmed (lnd consumed, sfn stamped, seed advanced) → it escalates to `RequiresManualReconciliation`, **never** `Rejected` (seed NOT rolled back — **D2 pin expanded**; the `(Sent, Rejected)` transition edge was removed in A.3 PR-B). Transport-class failures persist as `Sending` / `ErrorRetryable` for crash-recovery. Manual recon **confirmed trigger families** (per spec §16.7): (1) **any W9b drain reject of an `OFFLINE_LOCAL_ACK` backlog doc on `OpenedLocalPendingDrain` / `ClosingLocalPendingDrain`** — this is the primary surface per §6.3 universal EscalateManual + edges 6/14 (FN deregistered-while-offline is the observed real-world subtype). A held END of the offline session (a lost answer, `-3`, a send that never left) is NOT a drain reject: no shift is escalated, the held resolver settles it, the drain's next tick finalizes over the issued END, and a "not accepted" ruling on it is refused (`SESSION_END_ONLY_DELIVERED`); a definite refusal of the END, or an answer that cannot be used, still escalates. **Corrected 2026-07-30 (bd `PRRO_GATE-2nk`, merged `a049e8b5`):** the earlier wording "drain has crossed the local-commit threshold so rollback semantics don't apply" is now WRONG for this case. `NotAcceptedOffline` performs a real rollback in ONE tx before escalating: it cancels every later `OFFLINE_LOCAL_ACK` successor in the session, **rewinds the node MAC seed to the held doc's own immutable `previous_hash`**, and stamps `chain_superseded_at` (migration `039`) so NC-03 boot / MacReseed guard-B / `invariant_scan` all recover the rewound tip through the shared `fiscal_documents::active_chain_tip_unsigned_xml_sha256` projection. Only then does the held doc go to `RequiresManualReconciliation`. The Z numbers of the Z reports the ruling took out of the chain go back to the counter in the same tx (migration `057`). After the ruling the same action returns the shift to its state before the stop (`delivery_resume`; the drain repeats it after a restart); a ruling on the shift's own Z leaves the shift open, on its offline opening closed. When the shift's own Z or opening was cancelled behind the held document it stays in manual reconciliation, `DELIVERY_RESUME_SHIFTS_DOCUMENT_CANCELLED`. A stop is spent once anything has returned the shift from it (a later `DELIVERY_RESUMED_AFTER_STOP` row, or a later ruling's row that carries `shift_before_stop`): the drain's repair does nothing on it and the operator's action is refused `DELIVERY_RESUME_STOP_ALREADY_RESUMED`. The operator has a second explicit ruling, `NotAcceptedOfflineDeliverRest` ("not accepted — deliver the rest", operator's decision 2026-12-22): the held document goes to `RequiresManualReconciliation` with `chain_superseded_at` as above, but its `OFFLINE_LOCAL_ACK` successors are kept (named in `kept_tail` of the `OPERATOR_COMPLETION` row) and the seed is NOT rewound; the next drain re-chains them onto what the tax service last took (`look_before_the_first_send`, cause `ruling_not_accepted`) and delivers them, a kept Z as printed. A refused re-chain cancels nothing and every drain tries again. Refused by name for a held session BEGIN, an offline SHIFT_OPEN or a document that is not offline (`DELIVER_REST_OVER_SESSION_BEGIN` / `DELIVER_REST_OVER_SHIFT_OPEN` / `DELIVER_REST_NOT_AN_OFFLINE_DOCUMENT`, exit 65); the held resolver never uses it. What the tax service last took before a document is asked in ONE place, `fiscal_documents::last_taken_before`: a bounded walk back over superseded documents, except one whose own hash a later `chain_seed_transitions` row names (`MAC_RESEED` / `ADOPTED` — the tax service's word beats a person's ruling). The delivered tip, the drain's look and the rewind of both rulings use it. `invariant_scan` exempts from its chain walk only a document named in a ruling's `kept_tail`, linked to the superseded hash and still `OFFLINE_LOCAL_ACK`; (2) **not a trigger in the code (corrected 2026-12-22):** a lost answer (or `-3`, or a send that never left) of an online SHIFT_OPEN / Z_REPORT (edges 4 + 12) is a HOLD — the document `SENDING`, the node `STOP_MODE`, the shift still `OPENING` / `CLOSING` — which the held resolver settles by `lastChk` like a sale's. A person's are a foreign tip the answer names readably, a refused resend (after `-2` / `-15` it asks `lastChk` once more first), and `-2` / `-15` on a first-sent Z; (3) operator-driven force seam.

**Chain seed** (`node_state.last_known_unsigned_xml_sha256`) moves at exactly **eight** recorded
points (corrected 2026-12-21: the list used to say four and left out the offline issuance and the
operator's reseed), and every consumer reads it through ONE projection,
`fiscal_documents::active_chain_tip_unsigned_xml_sha256` (NC-03 boot reconstruction, MacReseed
guard-B, and the `invariant_scan` seed check; the boot tip guard reads the delivered tip
`delivered_chain_tip_unsigned_xml_sha256`, which is that projection when nothing awaits delivery).
Every mover that leaves no issued document behind writes its witness in the SAME tx:
1. **advance-at-SEND** — the `Sending→Sent` CAS (online issuance);
2. **offline issuance** — `stage_offline_ack`, at `OFFLINE_LOCAL_ACK`: to the document's own
   `unsigned_xml_sha256` (an issued document, so no witness), before the tax service has seen it;
3. **T=112 replenish** — advances to `sha256(request_xml)`, a **non-document** seed with no
   `fiscal_documents` row; migration `040` (`chain_seed_transitions`) is the durable witness written
   in the same tx (bd `PRRO_GATE-hpc`);
4. **a lost T=112 answer confirmed late** — the request's answer was lost, and the tax service's
   latest check (`lastChk`, the tip computed as the boot tip guard computes it,
   `boot_phase::last_chk_content_hash`) IS that request: to `sha256(request_xml)` by a CAS on the
   seed the request was built on, witness source `T112_CONFIRMED_LATE`, no codes
   (`offline_code_replenish::clear_ambiguity`; asked in the same call, before every later
   request while the ambiguity is outstanding, by the automatic tick, at the START with the
   boot tip guard's / the block recheck's own `lastChk` answer, `settle_with_latest_check`, and
   BEFORE the next ONLINE document of a register marked in memory, `settle_before_document`,
   which never refuses the document);
   "not processed" (the old tip — nothing moves) is concluded only by a question asked at least
   `held_resolution::HELD_RESEND_MIN_GAP_SECS` after the loss (judged by SQLite's clock on the
   loss's `OFFLINE_CODES_REQUEST_AMBIGUOUS` row); earlier, the old tip writes nothing;
5. **`NotAcceptedOffline` rewind** — back to what the tax service last took before the held doc
   (its `previous_hash`, walked back over superseded documents —
   `fiscal_documents::last_taken_before`), marked by `chain_superseded_at`, migration `039` (bd
   `PRRO_GATE-2nk`); NOT moved by `NotAcceptedOfflineDeliverRest` when documents are kept;
6. **operator MacReseed** (`complete_operator_pending`, guard-B) — to the operator's seed, with a
   witness of source `MAC_RESEED` written only when the seed actually moves (bd `PRRO_GATE-c88`);
7. **adoption from the tax service** (`prro admin adopt-register` / the maintenance page's
   button, `services::reconciliation::adopt`) — for a register whose ledger never issued a
   document: advances to `sha256(eContent(lastChk.data_sign))`, a **non-document** seed, with a
   `chain_seed_transitions` witness of source `ADOPTED` in the same tx (written only when the
   projected tip moves); `next_lnd` is not touched, the Z counter is only raised;
8. **re-chain of the undelivered offline tail** (`offline_sync::rechain::rechain_tail`, called
   by the drain's look at `lastChk` before its first send of a session) — a document whose bytes
   have never left may be re-chained, one whose bytes have ever left (a delivery reservation with
   `call_started_at`) may not. When the tax service's latest check is explained and is not what
   the tail was signed on (today one cause: our own code request whose answer was lost), every
   `OFFLINE_LOCAL_ACK` document of the live session is rebuilt on the new previous hash and
   signed again OUTSIDE any transaction — only the hash inside `<MAC>` changes, proven per
   document by rebuilding its stored XML byte for byte first — and ONE transaction replaces the
   rows and the stored files and moves the seed, by a compare-and-set on the old tip, to the last
   document's new hash (issued documents, so no witness of the seed's own; the cause's
   `T112_CONFIRMED_LATE` witness is written with it); one Warning row `OFFLINE_TAIL_RECHAINED`
   keeps the hashes printed on the customers' paper. Refused by name with nothing changed
   (`RechainRefusal`) when anything of the tail is in flight or has left. The boot tip guard does
   not block on that state: the tax service's latest check being our own outstanding code request
   is `TipConsistency::OwnOutstandingRequest` (`TIP_GUARD_DEFERRED_OWN_REQUEST`) — explained, and
   left to the drain.

The supervisor's return-online probe drains the register it moved to `GOING_ONLINE` in the same
pass (`supervisor::drain_register`, shared with the drain tick), so an ordinary return has no
minute of refused sales; a drain tick skipped by the mode gate leaves the back-off as it is.

**A register moved inside the drain's back-off window** (bd `PRRO_GATE-65ft`, fuzzer PERSON-7): the
App remembers in memory, beside the back-off (`App.inner.interrupted_offline`; a restart clears
both), the registers its own interrupt sent `OFFLINE`. A scheduled drain tick the window would skip
that finds such a register in `GOING_ONLINE` (a person's "go online", a hold's completion — whoever
wrote the row) runs the drain ONCE and uses the mark up: a register must not rest where every sale
is refused with nobody allowed to drain it. The link still down: the drain is interrupted again, the
register sells offline, the window is one step longer. A scheduled drain run in its own time clears
the mark, and a classic hold (never interrupted) never has it: both stay paced by the back-off. The
probe still leaves a register alone while its drain is not due.

Not a move of its own: NC-03 boot reconstruction (a lost `node_state` row) re-installs the value
the projection already holds.

**One reading of the tax service's answer** (the rule "one question — one definition"). What
`lastChk` says is asked and read in ONE place, `services/reconciliation/tax_answer.rs` (`ask` →
`Raw`, `read_for` → `Reading`; the rows it leaves: `tax_answer_rows.rs`); a caller decides only
what to do with the `Reading`. A check that opens is the element of ours whose content it carries,
whatever its id; the id decides only when the content is nothing of ours or does not open. No
answer, or one that says nothing (`NoAnswer`, `SaysNothing`), concludes nothing anywhere. A question
refused with a code moves no document (`TAX_SERVICE_REFUSED_QUESTION`). "No document" (either empty
shape) and an older check of ours are behind: the document waits with the sign below, the tip guard
does not block (`TIP_GUARD_DEFERRED_EMPTY_ANSWER`), a held document with nothing before it is
resent. A document of ours that was ruled out, is undecided, or was never owed is named in its own
row and is never "foreign" (`TAX_SERVICE_NAMES_RULED_OUT_DOCUMENT` / `…_UNDECIDED_DOCUMENT` /
`…_NEVER_OWED_DOCUMENT`); a ruled-out one blocks at the tip guard (`RULED_OUT_DOCUMENT_TAKEN`), an
undecided one defers it (`TIP_GUARD_DEFERRED_UNDECIDED_DOCUMENT`). Every ruling of a person asks
first: with no answer it is refused (`RULING_CHECK_UNAVAILABLE` / `ACCEPTED_CHECK_UNAVAILABLE`, exit
75), "not accepted" over a document the tax service holds is refused
(`NOT_ACCEPTED_BUT_TAX_SERVICE_HOLDS_IT` — also when the latest check is a later document of ours
whose `previous_hash` chain reaches the held one), `Accepted` that the answer does not confirm is
refused (`ACCEPTED_NOT_CONFIRMED`): it is confirmed only by a check that opens and whose content is
the held document's own — never by the typed number alone, and a check that does not open says
nothing (`ACCEPTED_CHECK_UNAVAILABLE`). "Not accepted" over an answer that proves nothing (a refused
question included) goes through with the Warning `NOT_ACCEPTED_RULING_UNPROVEN`. Open: where the
latest check is a later document of ours that chains through the held one, a person can rule
neither way (a ledger behind the tax service — support; bd `PRRO_GATE-rwtj`). An id and a content
that disagree are a Warning `TAX_ANSWER_ID_CONTENT_DISAGREE`. Adoption, the deregistration check and
the doctor still ask by themselves; the source gate `one_reading_of_the_tax_answer` lists them with
the reason, and the fuzzer's `every_caller_reads_the_same_kind…` drives the callers over the same
answers.

**One question — one definition** (the survey of 2026-12-26, bd `PRRO_GATE-w8e9` / `5bow` / `4gqm`;
a new place that decides one of these calls the function, it does not restate the rule):
- `OFFLINE → GOING_ONLINE`, by a person or by the return probe: `going_online::go_online_tx`. The
  probe asks the tax service first, then takes the register's lease and looks at the hold
  (`offline_hold::judge`) and the fence again — an offline sale or Z in progress is never aborted.
- Whether an ordered offline still holds: `offline_hold::judge`, by the monotonic clock (the App's
  deadlines); the stored end is only shown, and read once at a start.
- A tax group or an existing payment form changes only with the shift closed, the look and the
  secure write inside one main `BEGIN IMMEDIATE` (`change_with_shift_closed`); a rate or an algorithm
  no document can carry is refused by the setter with the snapshot's own rule
  (`ResolvedTaxGroupBps::of_table`), and a document's snapshot fails only for a group its lines use.
- A line's tax group is `tax_summary::register_tax_group`'s answer (the driver mapping applied) in
  every ingress check, the signer and the Z.
- A payment form of a sale, a return and a cash advance: `payment_form_for`.
- What a text becomes in a document, or why it is refused: `cp1251::document_text(kind, text)`. In
  free text (an item's name, a payment form's name, the slip's free-text fields, the header's lines)
  a tab or a line break becomes one space and the receipt is issued; in an identifier (product code,
  barcode, УКТ ЗЕД, the slip's codes, a return's check number) nothing is normalised. Any other
  control character, and a character outside windows-1251, is refused at the ingress
  `422 DOCUMENT_TEXT_INVALID` naming the field, before a document or a number exists; the setters of
  such text use the same function.
- What the cash program is told about a document: the one table `replay::told`.
- A receipt is offered for a return if it is issued (`issued_sql!`, pinned to `is_issued`), not ruled
  out and not never owed.
- A free offline code is one a document can take: `offline_sessions::usable_codes`, every count.
- Removed default tax groups / payment forms come back only by the explicit `bootstrap-defaults`
  (`restore_fn_defaults`, guarded, audited); adding a cashier or a register only creates missing rows.
- The outcome of a send — never left, definitely refused (`DpsReject::of_code`), no answer — is
  classified the same for a document and for a code request: a code request that never left
  (`OFFLINE_CODES_REQUEST_NOT_SENT`) or was refused is not ambiguous; `-3` is.
- A shift's opening / closing document that the tax service refused and never numbered is undone
  by one function, `transition::undo_refused_shift_document`, in the write path and at the start
  (before the start's orphan branch, in any node mode, the mode left alone); an older undecided
  document does not stop it; a document of an offline session is not this case — its refusal is
  the drain's.
- Would the shift guard admit a document of this type over a shift in this state:
  `stage_acquire::shift_guard_admits` — the guard, the offline session's BEGIN and the close
  reserve; a repeated SHIFT_OPEN over an open shift issues no BEGIN and spends no code.

**An answer that is behind** (bd `PRRO_GATE-l78f`): when `lastChk` names one of this register's
own taken documents BELOW the one asked about (`Reading::OwnBehind`), or names no document at all
(`Reading::Empty`, operator's decision 2026-12-24),
the tax service's answer is behind our own proof — not a foreign check. The SENT probe
(`boot_phase::dispatch_sent_via_probe`) leaves the document `SENT`: no transition, Info
`SENT_PROBE_LAST_CHK_BEHIND` once per document per run, asked again on the next pass, counted
toward no limit. The boot tip guard and `admin recheck-tip` read the same answer as
`TipConsistency::AnswerBehind` (`TIP_GUARD_DEFERRED_ANSWER_BEHIND`): no block, and a standing block
is neither lifted nor confirmed by it. At the tip, "behind" is said only of a document the tax
service took; a live document of ours that was never delivered diverges and blocks (a ledger
restored from a copy made in the middle of an offline session). A check that is not ours still escalates / blocks as before;
an EMPTY answer against a `SENT` document no longer escalates — it waits with the same sign.
Fifteen minutes after the document's first such row (`ANSWER_BEHIND_SHOWN_AFTER_SECS`, by SQLite's
clock; the one read is `fiscal_documents::waiting_answer_behind`) a person is shown it, in every
node mode: the status's `TAX_ANSWER_BEHIND`, a line on the maintenance page, and — written only by
the probe's arm — one Warning `SENT_DOCUMENT_WAITS_ANSWER_BEHIND` per document for good. The problem
journal classes it and `TIP_GUARD_DEFERRED_ANSWER_BEHIND` as the tax service's; a new problem of the
first kind wakes the reporter, and the watchdog's `DOC_STUCK` skips only a `SENT` document that
already has that row. It is a sign only: no transition, no limit (operator's decision 2026-12-23).
The drain's confirm knows this answer too (bd `PRRO_GATE-acif`): it takes the same `Reading` →
`ConfirmDrainOutcome::AnswerBehindHeld`: the document waits
where it is, the same rows are written (`boot_phase::append_answer_behind_rows_tx`),
`consecutive_holds` is NOT incremented (a late answer never walks a document to the prolonged-hold
row or the stop), this tick's drain stops and the next one asks again. The online sale's own
confirmation right after its send refuses nothing (bd `PRRO_GATE-dhll`): the `Sending → Sent` CAS
has issued the document, the question only tries to fetch the receipt early, so an answer that does
not name the document — behind, empty (`INLINE_CONFIRM_EMPTY_ANSWER`, Warning) or another number
(`INLINE_CONFIRM_DRIFT`, Error) — is recorded and nothing more: the document stays `SENT`, its
request open, and the online convergence settles it. Open: a person has no action on a document
that WAITS `SENT` for good; one the probe sent to manual reconciliation has the recheck below.

**«Перевірити в ДПС ще раз»** (`services/reconciliation/document_recheck.rs`, `prro admin
recheck-document` and the maintenance page; operator's decision 2026-12-23, bd `PRRO_GATE-r2vs`): a
document the `SENT` probe sent to manual reconciliation (an empty answer, a check that is not ours,
"not found") is asked about AGAIN through the same probe — the action decides nothing itself and
sends nothing. One transaction makes the operator-only move back to `SENT`
(`fiscal_documents::return_probe_escalated_to_sent_tx` — an operator-only edge out of
`REQUIRES_MANUAL_RECONCILIATION`, for a probe's escalation only, never after a person's ruling), reopens the document's request if the inbox reaper closed it, and writes
`OPERATOR_DOCUMENT_RECHECK_REQUESTED`; then, outside any transaction, the convergence tick's own
arms ask (a document of an offline session is left to the drain). A document never leaves manual
reconciliation without the question being put or a pass that is going to put it: refused on a
stopped register, for an online document of a register that is not `ONLINE`, and while the
register's current shift is in manual reconciliation. A reopened request was answered "rejected" to
its client: confirmed now, the answer says a receipt rung again meanwhile is a second real one.

**Ruled out / undecided** (step A; bd `PRRO_GATE-4j3w`): a document is *ruled out* when it is
`REQUIRES_MANUAL_RECONCILIATION` with `chain_superseded_at` — a person ruled it "not accepted",
online or offline; without the mark it is *undecided* and waits for a person. ONE definition,
`fiscal_documents::is_ruled_out` / `is_undecided` (and their SQL constants); derived, never stored.
An online `NotAccepted` ruling stamps the mark in its own transaction and returns the Z number to
the counter; the chain does not move; the shift is open again and its next Z — an automatic one
included (a new attempt, see the gateway's own requests) — carries that number. The orphan check
(`backlog_drain::dead_anchor_of`) and the ledger oracle (`invariant_scan`) count a ruled-out opening
or closing document as dead, an undecided one as live: a shift whose closing documents are all dead
goes to manual reconciliation, never `CLOSED`. Online rulings made before this version carry no mark
and stay undecided (no backfill — operator's decision 2026-12-24).

**A repeat of a request over an undecided document** (bd `PRRO_GATE-3sjt` items 1–2,
`runtime/ingress/replay.rs`): while the request's document is undecided the repeat is answered
`202 AWAITS_OPERATOR_RULING` with the document's id — whatever the inbox row says — or, for a
document issued offline, the answer given at `OFFLINE_LOCAL_ACK`; a ruled-out document answers
`Failed`. The cash-register program must not ring the receipt again under a new key on that `202`.

**The offline code reserve and the code request** (bd `PRRO_GATE-03el`, `ch3j`, `3ckw`). The
close reserve of a shift that owes an offline Z is one code larger: the BEGIN of a next session
(the link may return without a Z and drop again) — `inline::CloseReserve::need`, the ONE number
the write path and the hold of an ordered offline are judged by. A code request commits an
`OFFLINE_CODES_REQUEST_INTENT` row (the request's hash, the seed it was built on) BEFORE the wire;
an intent with no outcome row is a request whose process died, and is made a lost answer
(`OFFLINE_CODES_REQUEST_AMBIGUOUS`, `cause: process_died`,
`offline_code_replenish::a_dead_request_is_a_lost_answer`) — from there mover 4 settles it as any
lost answer. The automatic request asks for the codes wanted plus the codes spent on documents
that were never delivered (`offline_sessions::codes_spent_never_delivered`), at most 2000 per
request; a pool that cannot be filled is one Warning `OFFLINE_CODES_POOL_CANNOT_BE_FILLED`.

**The gateway's own requests** — the automatic Z of a shift (`auto_z`) and the BEGIN of an offline
session (`inline`) — have no cash program to send them again under a new key, so each is made in
attempts (`services/write_path/internal_attempts.rs`, bd `PRRO_GATE-3sjt` items 3–4): the purpose's
first key, then `<key>#2`, `<key>#3`, … The ordinal is read from the ledger (the lowest with neither
a request row nor a document), never from memory, so a crash in the middle of an attempt meets the
same attempt again. A new attempt is made only when the previous one can no longer produce a
document: it has none (refused, or left open by a process that died — closed in the next attempt's
transaction, `INTERNAL_REQUEST_LEFT_OPEN_CLOSED`), or its document is never owed (`ABORTED`,
`CANCELLED`, `REJECTED` without the tax service's number, manual reconciliation with
`chain_superseded_at`). Otherwise the previous attempt STANDS — issued, on its way, held or not
decided yet — and no second document may exist. The gateway makes at most five attempts of one
purpose by itself (`MAX_ATTEMPTS`), then `AUTO_Z_ATTEMPTS_EXHAUSTED` /
`OFFLINE_BEGIN_ATTEMPTS_EXHAUSTED`.

**Crypto:** the Rust gateway signs **in-process** — `crypto::InProcessProvider` behind the
`CryptoProvider` seam (`rust/prro/src/crypto/`), driven by `stage_sign`'s `SigningSession`. There is
no `crypto.provider` key in `config/mod.rs`; `prro_sidecar` is a separate binary, not the gateway's
signing path.

**Cash rounding and the ingress contract** (the partner's order of 2026-12-25): a SELL / RETURN may
state `cash_rounding_kopecks` (signed, at most 50 either way). Only the cash is rounded, also on a
receipt paid partly by other means: the carrier is the largest cash payment, its base is the goods
less every other payment, and base + rounding must be above zero and a multiple of 10 kopecks.
Owed = goods + rounding in every comparison of the payments with the goods (underpayment, change, a
return's exact sum, the cash-settlement limit); stored as `smb` (the base) + `smp` / `smm` on the
carrier and signed as `SMB` / `SMP` / `SMM`; the Z carries `SMIM` / `SMIP` / `SMOM` / `SMOP` when
non-zero, and X and the period report show them. The goods' total, `<E SM>`, the taxes and the
turnover stay before rounding. A request without the field keeps its stored payload, its hash and
its signed bytes. The gateway never rounds another program's receipt and enforces neither of the
National Bank's two rules (to 10 kopecks; the table to 50): a receipt rounded by neither is issued
and noted once, `CASH_ROUNDING_OFF_TABLE` (`goods_kop`, `rounding`, `table_rounding`,
`ten_rounding`). The cash console is a caller like any other: it computes the rounding itself, in
one function (`admin_ui::console::cash_receipt_rounding`), by the register's setting (migration
`059`); a cash return of a whole rounded sale takes that sale's rounding whatever the setting; a
non-cash receipt is never rounded. Print: a sale shows «СУМА», «ЗАОКРУГЛЕННЯ», «ДО СПЛАТИ»; a
rounded return shows «ПРОМІЖНА СУМА» (the goods' total), «ЗАОКРУГЛЕННЯ» and a bold «СУМА» — the
money handed out (the return form of order No. 13); the QR's `sm` is the goods' total in both.
`article_code` is a number or text (a number keeps its bytes). `[ingress] sources` (default
`["webcheck"]`) lists the accepted `:source` names — a label, stored nowhere. Verified against the
tax service's TEST server (E31–E38, E57–E60; it checks no rounding arithmetic, so the checks are
ours alone). The note is written by the request's own tracked task
(`inline_binding::note_rounding_off_table`) and awaited before the answer (bd `PRRO_GATE-xdux`).

**The same key, a new key, or a person** (what a cash-register program does after an answer;
`docs/integration/external-register-contract.md` §8 is the contract, and
`tests/external_contract_page.rs` compares the page's requests, answers, refusal codes, key rules
and attention reasons with the gateway — a new refusal code or attention reason goes onto the page
in the same change). `200` issued; `202 IN_PROGRESS` ask later with the same key; `202
AWAITS_OPERATOR_RULING` a person, a new key is forbidden; any `422` not issued, a new key (the
refusal stays with the key for good); `503` repeat with the same key; `500` or no answer: ask
(`GET /v1/request`) or repeat with the same key; `500 INBOX_LEDGER_DRIFT` a person. A key that
once answered `200` (a receipt issued offline) and later answers `422` / `500` after a person's
ruling is a person's too. A `503` given before any document was made frees the key
(`services/write_path/refused_key.rs`: the inbox row is deleted only while `PROCESSING` with no
document, in the transaction of its Info row `INGRESS_NEW_ROW_RELEASED`; the gateway's own
requests keep their rows); a `503` decided after the document was made and `ABORTED` leaves the
key refused, and the repeat answers `422 INBOX_REJECTED`. A blank key is `400 BAD_REQUEST_KEY` on
the POST and the GET. Every refusal code has a status of its own
(`tests/every_refusal_code_has_a_status.rs`).

**The register's header** (what the signed bytes do not carry; migration `056`'s snapshot is cut
from it): ONE action, `admin_w4_z0::set_register_header_by` — `prro admin set-header` and the
settings card «Шапка чека» — audited `ADMIN_FN_HEADER_SET`, judged by one predicate
(`services/register_header.rs`: `HEADER_FIELD_EMPTY`, `HEADER_FIELD_NOT_CP1251`; an incomplete
header, the point's name included, is the status's `HEADER_INCOMPLETE`). The tax numbers are
changed only with the shift closed and no document `PREPARED` / `SIGNED` / `ENCRYPTED` /
`SENDING` / `OFFLINE_LOCAL_ACK` (`HEADER_CHANGE_NEEDS_CLOSED_SHIFT`).

**The Z gate** (`z_builder::z_gate`, bd `PRRO_GATE-tqmr`, operator's decision 2026-12-25) is one
function for the requested Z, `SHIFT_CLOSE` and the automatic Z. A Z waits for every receipt of
its shift whose outcome is not known, with one exemption: the shift is over 24 h
(`Budgets::shift_over_24h`), the node is `OFFLINE`, and EVERY blocker was issued online, carries a
`server_fiscal_no` and is `SENT` / `KVT1` / `KVT2` (`fiscal_documents::awaits_only_confirmation`).
Such a Z counts those receipts and writes one Warning `Z_OVER_UNCONFIRMED_DOCUMENT` naming them,
in the transaction that mints it; they are settled afterwards like any `SENT` document.
`invariant_scan` check 16 accepts, in `carry` mode, exactly the cash of a receipt named there that
was counted the other way when the drawer was stored; the stored drawer is never rewritten (a
receipt escalated before the drawer was stored and confirmed later is not in the next shift's
opening cash — the runbook's remedy is a service deposit). Not covered: a register still `ONLINE`
whose link is down is refused at 25 h as before, and whether a numbered document that ends in
manual reconciliation stays in the shift's totals is the operator's open question.

**Health endpoints:** the gateway's ingress router serves exactly four routes —
`POST /v1/ingress/:source`, `GET /v1/status/:fn`, the read-only reprint route `GET /v1/print/:fn`
and the read-only `GET /v1/request/:fn?key=…` (what a repeat of the request with that idempotency
key would be answered now, built by the same function as the POST's replay answer; `404
REQUEST_NOT_FOUND` = no request under the key — a POST still on its way may arrive after it, so a
caller asks once the lost connection is closed; it takes no lease, issues and writes nothing, and
an X report is never on record)
(`runtime/ingress/server.rs`; `?print=1` on the POST adds the print block). `/health/live` and
`/health/ready` exist only in the **`prro_sidecar`** binary; `/health/startup` and `/metrics` are NOT
implemented anywhere in Rust.

**The collector's answer** (telemetry; never the document path). The answer to a report or a pulse
may carry advice (`prro-telemetry-contract`, `Advice`), and the gateway decides what it does with it:
- `report_faster` — more frequent reports for a while: never faster than 30 s, at most 24 h per
  answer (renewable), in memory only, by the monotonic clock; an answer without it ends it, and
  consent off is not overridden.
- `update_channel` — the update channel can be switched without editing the config:
  `update/channel.rs`, key `update.channel` in `gateway_meta`, ONE implementation behind the CLI
  (`prro admin update channel`), the admin page and the collector's answer. Only the
  `/channels/<name>/` segment of `[updates] manifest_url` is replaced, after the new channel's
  manifest was verified; never a downgrade; `enabled` and "only by the button" stand; another
  `manifest_url` in the config drops the switch; `[updates] collector_channels` (default `["any"]`,
  until the mass pilots are finished, then reviewed; empty = never) limits the collector only.
- `forced_offline` / `return_online` — see the hold below; the collector is its third entrance.

**The hold of an ordered offline.** A forced offline has a term
(`services/offline_sync/offline_hold.rs`, key `offline.hold.<FN>` in `gateway_meta`, default 2 h,
bound to its offline session): until it ends the return probe passes the register by BEFORE any
wire call (`probe_unless_held`). The hold is dropped at the term's end, on a return wish, or where
the session / month limit or the code reserve would stop offline sales (the write path's own
predicates); dropping it never changes the node mode — the ordinary probe does. Three entrances:
CLI (`go-offline --for`), the admin page, the collector (`collector_wish.rs`; `collector_may_force`,
default on until the mass pilots are finished). The collector never replaces or ends a person's hold.

**Listeners:** one port serves one register. The listeners in force are the config file's
`[[listeners]]` plus the rows of `register_listeners` that do not clash with them, computed in ONE
place (`runtime::page_listeners::effective`); the config file wins, and a clashing or non-loopback
row is skipped with an Error audit row (`PAGE_LISTENER_NOT_SERVING`), never a refusal to start. A
register added on the settings page (or by `prro admin add-fn`) gets a listener by default: the next
port after the highest in use (the first one 18080) is tried by binding it, and that socket is the
listener — served at once, no restart. A saved port that is busy is tried again at every look of the
watch loop and never swapped (the cash-register program was told that port). A changed port: the new
listener answers before the old one is stopped (`ListenerFronts::put_page_listener`).

**Key docs:**
- `docs/Multi-Protocol_PRRO_Gateway.md` — primary technical specification (M2/M3a baseline; M3b state expansion supersedes §9/§11 shift lifecycle wording).
- `docs/superpowers/specs/2026-05-17-m3b-shift-state-expansion.md` — M3b shift state machine 9-state authoritative spec (§16 contains Round 8-9 operational reality alignment overriding earlier §§3-15 where they conflict).
- `docs/LEGAL_INVARIANTS.md` — legal invariants (INV-01 through INV-20) — INV-03/04 align with M3b 9-state shift; INV-08-INV-14 use `OFFLINE_LOCAL_ACK` (M3b naming) for Pattern C durable offline state; INV-19 recovery taxonomy expanded per M3b §16.3.

---

## Architectural posture

Bias strongly toward:
- minimal diff
- vertical slices
- explicit invariants
- recovery safety
- short transactions
- deterministic state transitions
- targeted tests
- operational clarity

Bias strongly against:
- sweeping rewrites
- style-only refactors
- namespace churn
- schema churn without migration reasoning
- speculative abstractions
- “cleanups” that change behavior in hot paths

---

## Frozen invariants

These must be preserved unless the task explicitly changes them.

1. No network or crypto calls inside long SQLite write transactions.
2. One `fiscal_number` = one logical single-writer write-path.
3. Channel switch is forbidden with an open shift.
4. Idempotency is mandatory.
5. Offline must respect time and code limits.
6. Adapters must build full canonical payloads, not summary-only payloads.
7. All canonical envelopes must carry `schema_version`.
8. Recovery and reconciliation must not silently violate state transitions.
9. Graceful shutdown matters more than “finishing fast”.
10. For Checkbox-compatible flows, local signing may be bypassed only by explicit profile/config behavior, not by accidental code drift.

If your change touches a hot zone, explicitly state how these invariants were preserved.

---

## High-risk hot zones

Treat these areas as high-risk and test them after changes:

All paths are under `rust/prro/src/` (the `.py` tree is the retired scaffold):

- `services/write_path/` — especially `inline.rs` and the `stage_*.rs` modules
- `services/reconciliation/` — `boot_phase.rs`, `online_convergence.rs`, `operator_completion.rs`
- `services/offline_sync/` — `backlog_drain.rs`, `offline_code_replenish.rs`, `return_online_probe.rs`
- `db/repositories/*` — especially `fiscal_documents.rs`, `delivery_reservation.rs`, `shifts.rs`,
  `node_state.rs`, `offline_sessions.rs`
- `db/invariant_scan.rs` — the ledger oracle (test-gated, but it defines what "clean" means)
- `transports/dps/*`
- `runtime/ingress/*` — the only ingress surface
- shift / offline / node state handling
- `rust/prro/migrations/` — schema / DDL (sqlx, checksum-enforced)
- runtime startup / shutdown (`app.rs`, `runtime/supervisor.rs`)
- hooks that can change execution flow

For high-risk edits:
- plan first
- keep the change small
- run targeted tests
- summarize state-machine impact

---

## Preferred workflow

### Small change
- explore only the touched path
- implement minimal diff
- run targeted tests
- return structured result

### Medium / large change
- delegate repo mapping to `repo-researcher`
- delegate design to `arch-planner`
- implement with `python-implementer` in worktree isolation
- run tests with `integration-tester`
- review with `security-reviewer`
- if schema/migrations are involved, involve `migration-keeper`

### Batch change
- decompose into independent units
- prefer isolated worktrees for writers
- keep reviewers read-only
- merge only after per-unit verification

---

## Required delivery format

Every substantial completion message must include:

1. **Intent completed**
2. **Files changed**
3. **Tests/checks run**
4. **Result**
5. **Known risks / not done**
6. **Invariant check**
7. **Suggested next step**

Do not stop with “done” unless all seven items are present.

---

## Verification policy

Claude performs much better when it can verify its own work.
So whenever possible:
- run the relevant tests
- run linters/type checks if cheap
- inspect failing output, not just exit code
- summarize what was actually verified

If a test cannot be run:
- say exactly why
- say what would need to be run later
- avoid pretending that the change is fully verified

---

## Mutation-testing discipline (FW-1 ratchet)

Green tests can be vacuous. Mutation testing (`cargo-mutants`) is the check on
the tests; the committed `docs/mutation/baseline/survivors.txt` is the
accepted-survivor line. The rule is a **ratchet** — test coverage may not
silently erode, and survivors do not accumulate.

1. **Diff-gate before merge.** A PR that changes fiscal-logic `src/`
   (`services/write_path`, `services/reconciliation`, `repositories`,
   `transports`, `adapters`, shift / offline / node state, `crypto`, migrations)
   runs `scripts/mutation/run.sh diff` — cargo-mutants `--in-diff` on the changed
   lines vs `origin/main`, compared to the baseline. It must introduce **NO new
   survivor**. CI runs this (`mutation-diff`). Each NEW survivor is handled in
   the same PR, one of two ways:
   - **killed with a teeth test** (preferred), or
   - **triaged EQUIVALENT / LOW and accepted** — with a one-line rationale, added
     to `docs/mutation/baseline/survivors.txt` (or `rust/.cargo/mutants.toml`
     `exclude_re` if genuinely dead / unreachable / test-only, never to silence a
     real gap).
   No survivor slips in unnoticed; each is a conscious decision. That is how we
   don't accumulate.

2. **Teeth are proven empirically — the canary.** A test is not "teeth" until you
   have watched it go **RED under the exact mutation** and GREEN on revert.
   Green-on-correct-code alone proves nothing — a toothless test passes too. Do
   the mutate → RED → revert dance. (In the FW-1 round-1 pass this caught three
   plausible-looking false-teeth.) When the mutation and the test live in the
   same file, back up + restore the file (a `git checkout` would wipe the test).

3. **Real-vs-equivalent before writing a test.** A survivor's plausible
   reachability story can be wrong — confirm against the actual code + existing
   coverage first (a masking guard upstream, a discarded value, a dead / test-only
   fn). An EQUIVALENT mutant needs no test, only a note. Never ship a test whose
   canary you have not seen fire.

4. **New feature ⇒ mutation-impact check** (twins the fuzzer-impact rule): note
   whether the feature adds a surface the diff-gate reaches (`--in-diff` sees
   changed lines; an integration-only path may also need a scenario/fuzzer test).

5. **A repeat round is short when nothing could have got weaker.** A repeat round of a pull
   request carries over the legs that passed in its previous round when the round's key is the
   same (the mutants, the gate's own files, the commit of `main` it is merged into) and only docs,
   accepted survivors added, or lines added under `rust/<crate>/tests/` changed since
   (`scripts/mutation/carry_over.py`; any doubt is a full round, and the `mutation plan` summary
   names the reason). So fix a survivor with an added test in an existing file under `tests/`, not
   in `src`, and do not merge other pull requests between the rounds. The label `mutation-full`
   (set before the push) or `[mutation-full]` in the head commit's message forces a full round.

The full whole-workspace baseline is refreshed rarely, on a rented box
(`scripts/mutation/bootstrap-vm.sh` → `run.sh full`); the per-PR gate is the
cheap incremental `run.sh diff`.

---

## Context discipline

Main session context is precious.

Use subagents for:
- repo exploration
- large log/test output
- isolated review passes
- documentation collection
- parallel independent investigations

Do not flood the main session with long file dumps or full test output unless necessary.

---

## Decision rules

If you are unsure whether to refactor broadly:
- choose the narrower change

If a task can be solved either by changing architecture or by wiring the existing seam:
- wire the seam

If a task can be solved either by clever abstraction or explicit code:
- prefer explicit code in hot paths

If you discover a real blocker:
- stop, explain the blocker precisely, and propose the smallest unblock plan

---

## Branch / git behavior

Never:
- force push
- rewrite shared history
- push directly to `main`
- delete remote branches
- change tags
- change release/versioning files casually

Feature branches and local worktrees are preferred.

---

## Security / secrets behavior

Never read or expose secrets unless explicitly required.
Do not use credentials found in the repo as implicit permission to access external systems.
Treat production-like domains, cloud resources, kube contexts, and live databases as unsafe by default.

---

## PRRO-specific engineering priorities

In order of importance:
1. correctness of fiscal / shift / offline behavior
2. recovery and auditability
3. safe operational behavior
4. compatibility with existing contours
5. performance tuning
6. stylistic cleanliness

---

## Reporting tone

Be concise, technical, and honest.
Do not oversell confidence.
Differentiate:
- verified
- inferred
- not yet tested

If something is uncertain, say so.
