# PILOT-GATE CHECKLIST — single source of truth

**Assembled 2026-07-14.** Consolidates the canonical gate docs
(`architecture/PILOT_TEST_MATRIX.md` §5, `architecture/PILOT_REVIEW_PLAYBOOK.md`
exit-criteria, `architecture/W4_Z4_PILOT_READINESS_STABILIZATION.md`,
`PILOT_HARDENING_TRIAGE.md`, `PILOT_ACCEPTANCE_TEST_PLAN.md`,
`operations/LIVE_DPS_SMOKE_RUNBOOK.md` §4.9) into one status list, reconciled
against verified reality on `main` HEAD (post `#284`).

> **⚠️ Doc-hygiene finding.** The **MATRIX and PLAYBOOK bodies are STALE** — they
> still describe DF-1 / DF-2 / DF-3 / WL-1 as OPEN Hard-Blockers, but those are
> CLOSED and **live-proven** against the real DPS test cabinet (2026-07-14). Only
> the runbook §4.9 was refreshed (`#284`). **The MATRIX/PLAYBOOK need the same
> refresh** — until then this checklist overrides their bodies.

> **Gate verdict.** The canonical GO/NO-GO verdict lives in the MATRIX/PLAYBOOK,
> not here — this checklist does not flip it. Factually: the **core fiscal cycle
> (online AND offline) is done and live-proven**; the residual is a **bounded list**
> below. The hard 80% (correctness-vs-reality) is behind us.

> **🔁 Re-verified 2026-12-04 against `main = c7acb402`.** §3, §4 and §5 below were re-read
> against the code; §4b is new. §1 and §2 were NOT re-audited (one scope note added to §1).
> Method: three read-only passes over `rust/` plus a direct re-check of every `file:line` cited
> here. Paths are relative to `rust/prro/` unless they start with `docs/` or `.github/`.
> This is source reading, **not** execution — nothing below was re-proven by running it, except
> the static gate.
>
> **What moved since 2026-07-14:** INV-04, ForceSeam-CLI, Static-gate, ACCEPT-Ph7 and ACCEPT-Ph8
> are closed; Byzantine-decode is partial. **Still open, confirmed in code:** auto GO-OFFLINE
> entry, INV-05/06, DF-5, the cert-expiry gate, DF-4, CodePool-STOP, the FN-deregistered
> classifier, and every §5 operational row. The MATRIX and PLAYBOOK bodies are still stale
> (last commit 2026-06-11).
>
> **Sequencing changed.** The consolidation pivot (same day as this checklist, 2026-07-14) put
> B11 at **CS-8**, after the coordinator (CS-4/CS-5). The critical path at the bottom now follows
> `docs/CONSOLIDATION_SPRINT_ROADMAP.md`, where the operational rows are decomposed into slices
> **OP-1…OP-13**.

### Legend
`✅L` closed + **live-proven** vs real DPS · `✅` closed/merged (code) · `🟡` in progress ·
`🔴` open · `🧪` verification-pending (code exists, not yet proven) · `⏸` post-pilot / risk-accept
Owner: **A**=architect (design/review/wiring-plan) · **I**=implementer (code) · **O**=operator (ops/legal/procedure)

---

## 1 · CLOSED + LIVE-PROVEN — the moat (gate-satisfied)

| ID | Item | Cat | St | Evidence |
|---|---|---|---|---|
| DF-1-online / WL-1 | Online shift lifecycle SHIFT_OPEN→SELL→Z transacts | fiscal | ✅L | live 2026-07-14 sfn `5csPvKsz96s`/`UywxzaNUo_0`/`uIoFs7NDBPQ`; A′.1 #221-225 |
| DF-2 / DF-3 | Native ATTACHED CAdES-BES signer, live-accepted (no -1/-14) | crypto | ✅L | #112; `-8` date fix #262 (+teeth #280) |
| DF-1-offline | Offline cycle: T=112 codes / `<MAC ID>` drain / DocType 9-10 | offline | ✅L | live smoke 8+9 `DyJVrXyeaSg` / `<MAC ID='omyOfQ-gRs0'>`; B8 #248, B9 #249, B10 #252 |
| ACCEPT-Ph6 | Offline lifecycle drains to real-DPS ACK | offline | ✅L | live smoke 9: 3 backlog docs→ACK, failures=0 |
| WebCheck-replay | replay+diff 13/13 PASS (fiscal semantic equivalence) | test | ✅ | U3 corpus; teeth-proven |
| Fuzzer-CI | invariant-fuzzer REQUIRED gate in CI at meaningful N | test | ✅ | TRIAGE-P1 DONE 2026-07-12; #253 single-workflow |
| Fiscal surface | RETURN+ / Z / X-report / service-io / EPZ / cash-ledger / L5 guards | fiscal | ✅ | #233-234, L6 #264, L3 #258, EPZ, L0/L1, L5 (50k/zero/underpay) |
| Crypto-immut / DER-SET / eContent | no-reformat-after-sign, DER SET sort, byte-identical eContent | crypto | ✅ | wired + regression-pinned (MATRIX §3.8) |
| WIRED-suites | concurrency/lease, stress, migration, crash-injection, date/crypto | test | ✅ | MATRIX §3.3-3.8 green |
| Host-allowlist | prod DPS endpoint default-deny allowlist | sec | ✅ | regression-pinned (RUNBOOK §4.2). **Scope (2026-12-04): the LIVE TEST HARNESS only** (`tests/live_dps_extended_smoke.rs`, `tests/live_capture_ambiguous_t112.rs:112`). The production binary has no endpoint allowlist — `[supervisor.dps] endpoint` is a free config key → §5 Env-segregation / OP-11 |
| Secrets-hygiene | JKS pass / key / decrypted bytes never logged | sec | ✅ | harness `--never logged` (RUNBOOK §4.4) |
| Emergency-stop | off-switch documented | ops | ✅ | RUNBOOK §4.8b |

---

## 2 · CLOSED (code merged) — but MATRIX/PLAYBOOK doc-STALE (refresh needed)

| ID | Item | Cat | St | Evidence / note |
|---|---|---|---|---|
| Offline-reachability | mode-setter + session-open + drain loop reachable in prod | offline | ✅ | A′.3 #245; W10a/b T2 #255. **MATRIX/PLAYBOOK still say UNREACHABLE — stale** |
| Edge-2 | Offline SHIFT_OPEN → `OpenedLocalPendingDrain` | offline | ✅ | A′.3 #245 (PR-O3 edge-2) |
| Drain-escalate | drain-reject `OFFLINE_LOCAL_ACK` → RMR reachable | recovery | ✅ | reachable once offline path wired (A′.3); live smoke-9 exercised drain |
| INV-09 / INV-10 / 24h | 36h session + 168h month + 24h shift budgets ENFORCED + auto-Z | legal | ✅ | T3 #256 `time_budget::compute_budgets_for_fn` → enforce `inline.rs:776`, config-toggle. **Doc "UNWIRED" is stale.** Live 24h-auto-Z verify → §5 |
| Edges 4/12 → RMR | ambiguous online SHIFT_OPEN / Z timeout → Manual | recovery | ✅ | A′.2 #232/#235 (`run_staged` 4/12→RMR). **Covers WL-1b/ReconFamily2 — verify depth** |
| Seed-fork | advance-at-SEND (chain seed advances at Sending→Sent CAS) | fiscal | ✅ | A.3 #227-231 `80f8ced` |
| T2-reserve | offline code reserve floor (last code for Z close) | legal | ✅ | #255; live-verify with drain |
| Mutation-ratchet | per-PR mutation diff-gate + teeth discipline in CI/CLAUDE.md | test | ✅ | FW-1 #282 |

---

## 3 · REMAINING GATE-BLOCKERS — correctness / legal / recovery (the real work)

| ID | Item | Cat | St | Owner | Re-verified 2026-12-04 — evidence · to-close |
|---|---|---|---|---|---|
| **B11 / AutoOffline** | automatic GO-OFFLINE trigger | offline | 🟡 | A→I | **Entry on a clean outage: DONE 2026-12-07** (`services/offline_sync/auto_entry.rs`, `[offline] auto_enter_on_unreachable`, default on since 2026-12-27, `false` turns it off). Before a request of an ONLINE register is served, a TCP connection to the DPS endpoint is tried; when every attempt fails and the register may work offline (shift open, `offline_enabled`, an unused offline code, monthly limit not used up) it is moved OFFLINE by the operator command's own machinery (`AUTO_GO_OFFLINE`) and the request is served offline — nothing was signed or sent for it. Otherwise `503 DPS_UNREACHABLE`, nothing minted, retryable. `tests/auto_offline_entry.rs`. The **return** was already automatic (`return_online_probe.rs`). **Still open:** a connection that dies between the check and the send still HOLDS that one document (`STOP_MODE`), as before; a server that answers but does not process documents never triggers the entry (operator ruling: stay online + alert — the alert does not exist yet); not exercised against a real outage of the real DPS; the invariant fuzzer has no op for it; MANUAL fleet hold / ADVISORY modes of the design frame are not built → CS-8 |
| **INV-05 / INV-06** | channel-switch-with-open-shift + failover-outside-shift guards | fiscal | 🔴 | A→I | No guard anywhere in `src/`. `src/db/repositories/node_state.rs:273` records the current reading: "GO_OFFLINE is a node-mode flip, not a channel switch; it is legal across an open shift". To-close: rule what a *channel switch* is on the Rust gateway, then wire the guard or `bd` risk-accept + ops freeze → OP-1 |
| **DF-5** | test-or-production tie between a register's mode and the DPS endpoint | ops/legal | ✅ | I | CLOSED 2026-12-07 (#429). `runtime/environment_guard.rs`, called in `supervisor::run` before the channel is opened: a `test` register works only with the demo server `cabinet.tax.gov.ua:9443` or a loopback address; a `prod` register never with those; a mismatch refuses the start (`SUPERVISOR_ENVIRONMENT_MISMATCH`, Critical). `tests/environment_guard.rs`. Seen live in the rehearsal gateway's log. The production address itself is not pinned. |
| **Cert-expiry gate** | 36h cert-window SHIFT_OPEN block (spec §16.10) | legal | 🔴 | I | `classify_cert_window` is defined and called only in `src/doctor/live.rs:49` / `:158` — a diagnostic. Nothing on the write path refuses SHIFT_OPEN → OP-1 |
| **DF-4** | forensic-snapshot + operator pager on RMR landing | recovery | 🔴 | A→I | Only Critical audit rows are written; no snapshot capture and no alert sink exist → OP-2 |
| **Byzantine-decode** | fail-closed hardening on garbage/partial DPS response | recovery | 🟡 | A→I | Partial: an undecodable response is typed `DpsError::Indeterminate` → `ErrorRetryable` (`src/services/write_path/error_routing.rs:377`), with decode tests in `src/transports/dps/dto.rs` and a holding/escalating convergence tick (`tests/online_convergence_tick.rs`). NOT verified end-to-end for arbitrary garbage bodies. To-close: a targeted garbage-body test pass |
| **CodePool-STOP** | `CodePoolExhausted → STOP_MODE` prod caller-routing | offline | 🔴 | I | Exhaustion is a per-request refusal (`src/services/write_path/inline_map.rs:386`) plus a doc abort; no `set_mode_stop_mode_tx` call sits on that path. To-close: confirm STOP_MODE is still the wanted behaviour (vs. refusal as the ruling), then wire or re-word → OP-1 |
| INV-04 | active-shift partial-UNIQUE index (only non-unique exists) | fiscal | ✅ | I | CLOSED. `migrations/026_shifts_one_open_per_fn.sql:14` and `migrations/001_baseline.sql:703` — both partial UNIQUE on `shifts(fiscal_number)` over the 6 non-terminal states; pinned by `tests/shift_create_primitive.rs::partial_unique_index_rejects_second_open_state_row` |
| Cashier roles | cashier / senior cashier: who may close a shift and do service cash | legal | ✅ | I | CLOSED 2026-12-08 (#432). The role is the tax service's (`infoRro`, `senior` per key), cached in `cashier_roles` (migration `042`), refreshed by the supervisor's probe loop. A Z report / shift close by a cashier who neither opened the shift nor is senior → `422 SHIFT_CLOSE_BY_OTHER_CASHIER` (pre-mint); a sale, a return and service cash in / out are the opener's alone — `422 SIGNER_CASHIER_MISMATCH` pre-acquire, online and offline (2026-12-13: the test server refuses another signer inside a shift, E9 / E39). `tests/cashier_roles.rs`, `tests/signer_guard_roles.rs`. Read live from the demo DPS by the running gateway. Open: a close that names no cashier is not judged; the auto-Z fallback to a senior when the opener's key expired is not built. |
| FN-deregistered | FN-deregistered-while-offline drain-halt classifier | recovery | 🟡 | A→I | Partial (2026-12-27, bd `PRRO_GATE-6ax5`): a register the tax service no longer holds has a final node mode of its own, `DEREGISTERED` (`src/services/deregistered.rs`, migration `060`). An online document refused `-13` / `-14` before it was numbered is `REJECTED` + audit (`src/services/write_path/stage_send.rs`, `wire_decision_from`); until the verdict a drain reject takes the generic `NotAcceptedOffline → RequiresManualReconciliation` path (which since bd `PRRO_GATE-2nk` rewinds the seed first) → OP-2 |
| ForceSeam-CLI | force/senior reconciliation operator-reachable (admin CLI) | recovery | ✅ | I | CLOSED. `prro admin resolve-operator-pending` (`src/main.rs:82`, `:587`) drives `services/reconciliation/operator_completion` (`src/admin.rs:43`); the orchestrator bypass was fixed under bd `PRRO_GATE-k3y` |

---

## 4 · VERIFICATION-PENDING — code exists, not yet proven

| ID | Item | Cat | St | Re-verified 2026-12-04 — evidence · to-close |
|---|---|---|---|---|
| **24h-auto-Z live** | T3 auto-Z closes an over-limit shift on real DPS | legal | ✅ | **PROVEN LIVE 2026-12-08** on the demo DPS, real binary, register 4001601370: shift opened `2026-12-07T00:20:42Z`; the auto-Z ticker issued the Z report at `2026-12-08T00:24:18Z`, DPS acknowledged it (`jNQRFobcVu8`), the shift went `CLOSED`, audit `AUTO_Z_SHIFT_LIMIT_CLOSED`. Not staged — it happened to the rehearsal gateway left running. Hermetic coverage: `tests/t3_auto_z_ticker.rs`, `tests/t3_time_budgets.rs`. Still not seen: the auto-Z of a shift that is OFFLINE at the boundary. |
| Static-gate | `cargo fmt --check` + scoped `clippy -D warnings` fresh pass | test | ✅ | Run 2026-12-04 on 1.95.0: `cargo fmt --all -- --check` and the CI clippy form green; `--all-features` clippy green after #396 |
| ACCEPT-Ph7 | restart/recovery after PREPARED/SIGNED/SENT + DPS-timeout | recovery | ✅ | Covered by tests: `tests/kill_point_matrix.rs` (k1 PREPARED, k2 SIGNED, k3 SENDING, k4/k7 SENT, k5 KVT2, k6 OFFLINE_LOCAL_ACK, k8, k9) plus the fuzzer crash ops. Residual: never exercised as a `kill -9` of the real binary → OP-7 |
| ACCEPT-Ph8 | two fiscal-number isolation | fiscal | ✅ | Fuzzer W6 multi-FN, PRs #386–#391 (`tests/invariant_fuzzer.rs` `w6_*`, `tests/w6_shutdown_leases.rs`), in the required job (`.github/workflows/rust-prro.yml:282`) |
| TRIAGE-P3 | mutation-density snapshot on shipped surface (EPZ/L5/shift/offline) | test | 🟡 | The 2026-07-14 full baseline is committed (`docs/mutation/baseline/`). The August retro sweep (bd `PRRO_GATE-1rw`) is recorded in the tracker, not under `docs/mutation/`. To-close: commit that record; re-run before the pilot → OP-13 |
| TRIAGE-P0 | QUALITY_CHARTER §8 → CLAUDE.md + CI rules (beyond mutation ratchet) | ops | 🟡 | `CLAUDE.md` carries rules 3 (fuzzer in the required gate) and 4 (teeth by canary + mutation ratchet). Rules 1, 2, 5, 6, 7 and 8 of `docs/QUALITY_CHARTER.md` §8 are not in the repo instructions |

---

## 4b · PRE-PILOT TEST OBLIGATIONS — `TESTING_FRAMEWORK_ROADMAP.md` Tier 1b (added 2026-12-04)

These gate the PILOT per that roadmap §3/§4 but were missing from this checklist.

| ID | Item | St | Evidence 2026-12-04 · to-close |
|---|---|---|---|
| FW-12 | migration / upgrade harness | 🟡 | Per-migration tests on fresh DBs exist (`tests/migrations_apply.rs`, 15 `tests/migration_0NN_*.rs`). Missing: upgrade from an older snapshot WITH data, a checksum-tamper test, an older-binary-vs-newer-DB refusal test → OP-10 |
| FW-13 | security & privacy test axis | 🟡 | `tests/secret_flow_tracing.rs` asserts key canaries never reach tracing or crypto error paths. Coverage of `audit_log` rows and HTTP error bodies not confirmed → OP-11 |
| FW-14 | prod-OS (Windows) test matrix | 🟡 | The nightly `x86_64-pc-windows-msvc` leg **runs** `cargo nextest run -p prro` (`.github/workflows/rust-prro-cross-nightly.yml:103`) — the roadmap's "compiles, does not run" is stale. It is currently **RED** on `tests/cs1r4_integrity_job_coverage.rs:372` (`scope_classifier_decides_correctly_on_a_table_of_paths`) and is not a required check → OP-9 |

---

## 5 · OPERATIONAL MUST-HAVES (pilot-adjacent, not core-correctness)

Each row maps to a slice in `docs/CONSOLIDATION_SPRINT_ROADMAP.md` § CS-9+.

| ID | Item | Cat | St | Owner | Evidence 2026-12-04 · slice |
|---|---|---|---|---|---|
| Monitoring | remote monitoring, off-by-default | ops | 🟡 | I | **The signal exists since 2026-12-08 (#434):** `GET /v1/status/:fn` carries `offline_backlog`, `manual_reconciliation`, `offline_codes_free`, the monthly offline seconds used / limit, and `attention` — stable reason codes, empty when the register needs nobody (`services/register_health.rs`, `tests/status_attention.rs`); the kit's status command prints them in plain words. **Still missing:** anything that PUSHES it (mail / messenger / pager), a health / metrics endpoint → OP-3 |
| Windows-install | installer acceptance: service/autostart/upgrade/uninstall (ACCEPT-Ph10) | ops | 🟡 | I | **The service exists (2026-12-08):** `prro service install | uninstall | run` (`rust/prro/src/runtime/service/`, `docs/operations/WINDOWS_SERVICE.md`) — automatic start, graceful stop through the service manager (also when Windows goes down), started again after a crash but not after a refused boot, a day-per-file log beside the config. Run on a real service manager by the Windows smoke in CI (install, start, HTTP, graceful stop, a config that cannot boot, uninstall); the neutral half and the serving entry point are tested on Linux (`tests/windows_service.rs`, `tests/serve_binary_lifecycle.rs`). The parallel-run kit still starts the gateway in a window (its scripts are not switched to the service yet). **Still missing:** an installer, upgrade in place, a non-system account. Deployment artefacts beyond the kit are Linux-only (`ops/systemd/`, `deployment/maria304/`) → OP-9 |
| Printing | receipt printing (Windows) | ops | 🔴 | I | **2026-12-20:** the old `prro_escpos` (a declared dependency of the gateway with **zero** uses in `src/`) and `prro_escpos_daemon` were removed — the dependency and both crates. Output to a device is the separate print service (`rust/print-service`, contract `rust/print-contract`, `docs/operations/print-service.md`): ESC/POS over TCP in this version, printing through Windows in the next; its queues are in memory only. The gateway's side is the read-only reprint `GET /v1/print/:fn` (receipt printing, slice A) → OP-8 |
| Env-segregation | demo/prod separate DBs + test-marker on demo checks | ops | 🟡 | I/O | The mode ↔ endpoint tie is enforced at start (DF-5 above, #429): one database is either test or production. Still missing: a "test" marker on a demo receipt (belongs to printing) → OP-11 |
| Operator-recovery | `prro doctor --repair` runtime invariant net (TRIAGE-P5) | ops | 🟡 | A→I | Detect half exists: `prro doctor` (config, DB, lock, migrations, listen; `--live` adds read-only DPS probes + `quick_check`). No repair mode → OP-2 |
| Rollback-rehearsal | rollback-to-WebCheck documented + rehearsed (ACCEPT-Ph9) | ops | 🔴 | O | Appears only as a plan item (`docs/PILOT_ACCEPTANCE_TEST_PLAN.md`, plan §7.12); no rehearsal record found under `docs/` → OP-6 |
| ACCEPT-Ph9 | health/readiness/metrics/backup/key-replacement ops docs | ops | 🟡 | I/O | Backup is implemented (`src/db/backup.rs`, supervisor loop `src/runtime/supervisor.rs:313`, boot tip-guard `src/app.rs:565`) with `docs/operations/BACKUP_RESTORE_RUNBOOK.md`. Restore command: `prro admin restore-backup` (2026-12-08, `src/db/restore.rs`, `tests/admin_restore_backup.rs`). `docs/INSTALL.md` and `docs/OPERATIONS.md` are LEGACY (Python) → OP-6, OP-9 |
| Maria-STOP-R1 | `return_check_number` on a return | compat | ✅ | I | CLOSED 2026-12-07. A RETURN's reference to its original receipt is carried to DPS as `Check.id_cancel` (WebCheck: `/check/@idcancel` → `client.Check(…, idCancel, …)`, `SubmitPtr.cs:55`); accepted by the demo DPS (`zKaXc1Tq6d4`). `tests/return_with_reference.rs`. Any other command type carrying the field is still refused. Tried 2026-12-07: a return naming a receipt number that does not exist (`AAAAAAAAAAA`) is ALSO accepted by the demo DPS (`0Or1Jl9EGR8`) — the test server does not validate the reference, so a wrong one is not caught there; the production server's behaviour is not known |

---

## 6 · POST-PILOT / explicit risk-accept

| ID | Item | Note |
|---|---|---|
| JKS-rotate | rotate COMPROMISED live JKS key + JKS-pass plaintext→KMS | ⏸ security finding; key exposed in chat |
| Reference-gaps | STORNO (ORDERSTORNUM) / CAdES-T-on-offline / part-pay (PaymentOrder 5/6/7) | ⏸ verify-vs-our-code first ([[reference_official_dps_prro_source]]) |
| UI / Licensing / TSP | visual config, licensing (ed25519), RFC-3161 timestamp | ⏸ backlog |

---

## Critical path to GO (re-sequenced 2026-12-04 to follow the consolidation roadmap)

1. **CS-4** — LOCK spec #6 (audit round 12), then CS-4a…CS-4d: the per-FN coordinator carrying `fiscalize`.
2. **CS-5** — move drain / probe / boot / admin onto the coordinator; split `NodeMode` into axes.
3. **CS-8 (B11)** — auto GO-OFFLINE + forward-progress-verified return, thin on the new foundation. *(pulls in Byzantine-decode and CodePool-STOP naturally)*
4. **OP-1 gate wirings** — DF-5 fiscal-mode · cert-expiry gate · CodePool-STOP · INV-05/06 ruling. Small; can run alongside 1–3.
5. **OP-2 recovery finish** — DF-4 snapshot + alert · bounded `doctor` repair · FN-deregistered classifier.
6. **OP-3…OP-12 operational slices** — monitoring · Windows packaging · printing · keys/env-segregation · backup/restore · upgrade harness · physical-failure matrix. Independent of the architecture stream; can run in parallel with 1–3.
7. **OP-13 acceptance** — real rig (Windows host, printer, power-cut), final fuzzer / mutation / live-DPS pass including the 24h-auto-Z smoke.
8. **Doc refresh + verdict** — bring the MATRIX/PLAYBOOK bodies in line with reality, then flip the verdict there.

CS-6 (M+N adapters) and CS-7 (store extraction, giant-module decomposition) precede CS-8 in the
roadmap's numbering. Whether they must also precede the pilot is an **open operator decision** —
see the roadmap.

## Evidence backbone (what proves the moat)
live-DPS full-cycle proof (online+offline, 2026-07-14) · WebCheck replay+diff 13/13 · invariant-fuzzer (required CI) · scenario-harness S1-S13 · mutation-testing FW-1 (ratchet) · teeth-canary discipline.
