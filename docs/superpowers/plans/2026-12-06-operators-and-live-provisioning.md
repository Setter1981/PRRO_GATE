# Operators and Live Provisioning — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers-extended-cc:subagent-driven-development (recommended) or superpowers-extended-cc:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A register (FN) has several operators, each signing with their own key under the legal cashier / senior-cashier rules, and registers and operators can be added and edited while `prro serve` runs.

**Architecture:** Five independent slices, each its own PR, in this order: (P0) the key-validity check at shift open; (P1) several operators per FN with the signer chosen per request; (P2) roles and who-may-do-what, including the automatic shift close; (P3) the running service applies provisioning changes itself, under the per-FN write gate, from a request queue in the database; (P4) one shared ingress port, FN taken from the request. P0 and P1 are broken into tasks here — P2..P4 get their own task breakdown when their turn comes, against the code as it then stands.

**Tech Stack:** Rust, axum, sqlx/SQLite (main DB + secure DB, checksum-enforced migrations), `cargo nextest`, `cargo-mutants`, the CS-1R inventory gate.

**Deviation from the plan-writing skill, on purpose:** the operator asked for a short plan to approve before code. Tasks carry goal, files, acceptance criteria, the load-bearing SQL / signatures and the verify command — not every line of code.

---

## 1. Requirements (operator rulings, 2026-12-05 / 12-06)

| # | Ruling | Source |
|---|---|---|
| R1 | Registers and operators are added **and edited** without stopping the service | "нужно на горячую добавлять"; "изменение данных кассы и оператора тоже должны быть доступны" |
| R2 | A register has a primary operator and several additional ones | "основной и несколько дополнительных операторов на 1 кассу" |
| R3 | Every cashier has their own signing key | "у каждого кассира свой ключ подписи" |
| R4 | Two legal roles: cashier and senior cashier. **Sales:** only whoever opened the shift. **Shift close:** the opener, or a senior cashier. **Cash in / cash out:** the opener, or a senior cashier *(superseded 2026-12-13: the opener only — the test server refused a senior's cash in in another's shift, E39)*. An ordinary cashier cannot close another's shift; nobody sells in another's shift | operator, verbatim in memory `project_operator_roles_law` |
| R5 | The primary operator is normally the senior cashier | "как правило основной кассир и есть старшим" |
| R6 | Automatic shift close is signed by whoever opened the shift (today's behaviour); a senior cashier signs it only if the opener's key has expired or been revoked | operator, 2026-12-06 |
| R8 | The key's validity period is checked when a shift is opened, the way WebCheck does it | "там еще момент по открытию есть. надо проверять срок действия ключа. глянь как у вебчека" |
| R7 | One shared ingress port, FN from the request; FN edits split into "any time" (requisites, offline-code limits), "closed shift only" (tax number; `test`/`prod` never once documents exist), and "never" (the FN itself) | proposed by me, agreed ("все остальное согласен") |

## 2. What the code does today (verified 2026-12-06, file:line)

- One signing key per FN. `BindingsRegistry` is a boot-built read-only `HashMap<FN, OperatorBindings{dps, sign_ctx}>` (`runtime/bindings.rs:48-72`); `inline_binding.rs:82-86` passes that one `sign_ctx` to the write path. Nothing selects an operator.
- `operators` (secure DB, `migrations_secure/020_operators.sql`): `operator_id` (the cashier's INN), `fiscal_number`, `name`, `key_path`, `key_pass_enc`, `is_active`; partial unique index `operators_active_fn_uidx` = **one active operator per FN**. The repository has `insert`, `find_by_fiscal_number`, `list_all` — no update, no deactivate (`db/repositories/operators.rs`).
- The request already names the cashier: `cashier_id: Option<String>` (`runtime/ingress/dto.rs:63`), persisted as `signed_by_cashier_id`. It is a free string: never matched against `operators`, never selects a key.
- "Nobody sells in another's shift" **is** enforced: `signer_guard.rs:262-272` requires `signed_by_cashier_id == shifts.opened_by_cashier_id`, else `SIGNER_CASHIER_MISMATCH`.
- The same guard **skips** `ShiftClose | ZReport | ShiftOpen | OfflineSessionBegin | OfflineSessionEnd` (`signer_guard.rs:200-209`), and `stage_acquire.rs` has no opener check for a Z-report → **the gateway itself does not refuse an ordinary cashier closing another's shift.** The operator expects DPS to reject such a close online (not verified against DPS). Offline nobody would reject it at issue time: the Z-report would be committed locally and bounce only at drain, i.e. land in manual reconciliation. The local check is therefore required; pinned RED in P2.
- A senior-close seam exists only in the repository (`shifts.rs` `SeniorCloseOutcome`, audit `SHIFT_CLOSED_BY_SENIOR_CASHIER`); nothing calls it. Cash in/out by a senior in another's shift is refused today.
- Automatic Z attributes the close to the shift opener (`auto_z.rs:180-234`).
- No certificate-expiry check on the signing path (open row in `docs/PILOT_GATE_CHECKLIST.md`). `prro_crypto` can read `valid_to` from a certificate (`prro_crypto/src/cms/envelope.rs:637-690`). `services/cert_refresher.rs` and the `operator_certs` / `cashier_certs` tables exist but nothing calls them — **not used by this plan**.
- DPS reports the operators of a register with a senior flag: `DpsOperator{serial, status, senior, isname}` from `RroInfoResponse` (`transports/dps/dto.rs:95-101`); `DpsChannel::info_rro` has no production caller.
- The fiscal XML carries no cashier element (`src/xml/mod.rs` — no occurrence), so a different signer changes the signature and the attribution, not the document body.
- Admin commands take the same single-instance lock as `serve` (`runtime/singleton.rs:25-62`; callers `admin.rs:1462,1571,1605`, `admin_w4_z0.rs:887`), so none runs while the service does. The doc comment in `singleton.rs:1-9` claims otherwise and is stale.
- The supervisor copies the FN list once (`supervisor.rs:311`) for five loops (drain, probe, convergence, auto-Z, held-evidence probe); a new FN's `node_state` row is created only by boot reconciliation (`boot_phase.rs:1882`); the write path fails closed without it (`stage_sign.rs:133,466` `NodeStateMissing`). The per-FN write gate is lazy and safe for new FNs (`runtime/fn_gate.rs:73-101`).
- The listener is the FN trust boundary: the wire `fiscal_number` is only compared with `IngressState.listener_fn` (`dto.rs:546-556`, `FN_MISMATCH`).

## 2a. How WebCheck checks the key at shift open (read 2026-12-06, `docs/webcheck_reverse_v2/WebCheck/`)

- `ClassFiscal.cs:341-352` — `OpenShift` takes `OperatorID` (the cashier's INN) **from the POS request** and resolves the operator by it. So in WebCheck too the POS names who opens the shift.
- `ClassFiscal.cs:380` → `Signature.cs:665-687` `KeyShiftTimeINN(inn)`: the key's end date (cached per INN when the certificate was read, `Signature.cs:532-546`) must be **more than `LimitCertificate` minutes ahead of now**. Default `LimitCertificate = 2160` minutes = **36 hours** (`ClassFiscal.cs:56`), configurable per register. The key must outlive the longest shift.
- Not enough validity left → `All.cs:1953-1974` `KeyReplacement`: if online and a deferred ("відкладений") key was prepared for this INN, swap to it and answer error 66 "key replaced with the deferred one, you can continue" (the open is repeated); otherwise error 66 "this operator's certificate is expiring or there is no information about it" and **the shift does not open** (`ClassFiscal.cs:380-394`).
- No cached end date at shift open → WebCheck **allows** the open (`Signature.cs:680-686`, the `catch` returns `true`). One test FN is exempt (`Signature.cs:668`).
- Less than 15 days left on the key of the operator in the current shift → a warning block is printed on receipts: "ТЕРМІН ДІЇ ВАШОГО КЛЮЧА ЕЦП ЗАКІНЧУЄТЬСЯ" (`FormPrint.cs:1283-1312`, `:1455-1471`).

## 3. Decisions this plan makes (recommendations — veto any)

- **D1 — a named cashier must be a registered operator.** `cashier_id` present and equal to an active operator's `operator_id` on that FN → that operator's key. Absent → the primary's key. Present but unknown → refuse `CASHIER_NOT_REGISTERED` (422) before anything is minted (audit row only). Signing a document attributed to X with somebody else's key is the thing R3 forbids.
- **D2 — REVERSED by the operator on 2026-12-06 (see the P1 status note): the role is the tax service's fact, read from DPS and cached; the original text follows.** ~~The role is a local fact, DPS is the cross-check.~~ `operators.role` is set by the admin command and works offline. `doctor --live` and each reload compare it with the DPS list and raise a WARNING audit on disagreement; DPS does not silently overwrite it. (The gateway must enforce R4 with DPS unreachable.)
- **D3 — the running service is the only writer of provisioning changes.** The CLI inserts a request row into a queue table; the service applies it under the per-FN write gate (so "closed shift only" rules cannot race a sale), swaps its in-memory registry, and writes the outcome back; the CLI waits for the outcome and prints it. With the service stopped the CLI applies the same function directly, as today. No new network surface.
- **D6 — key validity at shift open follows WebCheck's rule, but fails closed.** `SHIFT_OPEN` is refused unless the opener's certificate is valid for more than `min_key_validity_at_shift_open_minutes` (default 2160 = 36 h, per-FN configurable later) beyond now. Unlike WebCheck, an unknown end date refuses the open: the gateway reads the certificate when it loads the key, so "unknown" means the key is not usable anyway. The 15-day warning is surfaced in `GET /v1/status` and in the response to a successful `SHIFT_OPEN` (the gateway does not print receipts yet). The deferred-key swap is **not** in this plan.
- **D4 — in-flight requests finish with the key they started with.** A registry swap replaces an `Arc`; nothing is re-signed.
- **D5 — a listener without `fn` is the shared port; a listener with `fn` keeps today's pinned behaviour.** Backward compatible; existing tests keep their meaning.

## 4. Slices

### P0 — key validity at shift open  *(tasked below; ships first — "certificate expiry gate" is an open pilot blocker and needs no schema change)*

Outcome: a shift cannot be opened with a key that expires within 36 hours; an expiring key is visible to the operator 15 days ahead.

### P1 — several operators per register, signer chosen per request  *(tasked below)*

Outcome: an FN can have N active operators, exactly one primary; a request naming a registered cashier is signed with that cashier's key; unnamed → primary; unknown → refused. Roles are stored but not yet enforced. Still boot-time loading.

### P2 — roles and who-may-do-what

- Guard, by document type: sale / return → opener only (exists). `ZReport` / `ShiftClose` → opener **or** an operator with `role = SENIOR` (new; closes today's hole — first test is the RED pin "an ordinary cashier closes another's shift → refused"). `ServiceIn` / `ServiceOut` → opener **or** senior (relaxes today's refusal).
- Key usability beyond shift open (P0 covers the open): a document other than `SHIFT_OPEN` whose signer's certificate has already expired is refused `OPERATOR_KEY_EXPIRED` with a CRITICAL audit — except the shift close, which falls to a senior per R6. Revocation: taken from the DPS operator `status` when known. **Not verified:** what DPS answers for a revoked key — to be read from the official client source before coding.
- Automatic Z (R6): opener's key if usable; else a senior with a usable key, audit `AUTO_Z_SIGNED_BY_SENIOR` naming both; else no close, CRITICAL audit, visible in `GET /v1/status`.
- Wire or delete the dormant `SeniorCloseOutcome` seam — decided when P2 is tasked, after reading it in full.
- Fuzzer impact: a second operator and the role rules are a new axis for the invariant fuzzer; at least directed scenario tests in P2, an alphabet extension as a follow-up.

### P3 — live provisioning (add and edit without a restart)

- Queue table (secure DB) + `provisioning::apply(change)` — one function, two drivers (service loop; CLI when the service is stopped).
- Changes: `add-fn`, `update-fn`, `add-operator`, `update-operator` (name, key, role), `set-primary`, `deactivate-operator`. Rules from R7; replacing or deactivating the key of the operator who holds an open shift is **refused** in v1 (close the shift first; a senior can).
- The service: registry behind a swappable handle; the five loops read the current FN set each tick; a new FN gets its `node_state` row through the same bootstrap code the boot uses (including its "documents exist without node_state" refusal).
- Key loading and any DPS call stay outside SQLite write transactions (invariant 1).

### P4 — one shared ingress port

- `[[listeners]]` entry without `fn`: FN from the request body / status path, must be a registered FN, else `503 FN_NOT_PROVISIONED`; the not-provisioned decision moves from bind time to request time, so a newly added FN is served at once.
- A listener with `fn` is unchanged.

## 5. P0 tasks

> **Status 2026-12-06: implemented** on branch `pilot/p0-key-validity-at-shift-open`
> (`services/write_path/key_validity.rs`, `crypto/session.rs`, `tests/pilot_key_validity.rs`).
> Three deliberate departures from the tasks below, each the smaller option:
> the margin is a constant (`MIN_KEY_VALIDITY_AT_SHIFT_OPEN_MINUTES = 2160`), not a config
> key — nobody asked to tune it; the end date lives on `SigningSession` (the production
> constructors refuse an unreadable validity), not on `OperatorBindings`; and the 15-day
> warning is on `GET /v1/status` only — the `SHIFT_OPEN` response is unchanged. The guard
> sits in `inline::run` as a pre-acquire refusal (`ShiftGuardRefused` →
> `422 OPERATOR_KEY_EXPIRING`), next to the existing ones, rather than inside `stage_acquire`.

### Task P0-1: carry the certificate's end date with the loaded key

**Goal:** every loaded signing context knows when its certificate expires.

**Files:**
- Modify: `rust/prro/src/runtime/key_loader.rs` (read `valid_to` from the extracted certificate with the existing `prro_crypto` certificate-info reader, `prro_crypto/src/cms/envelope.rs:637-690`), `rust/prro/src/runtime/bindings.rs` (`OperatorBindings` gains `cert_valid_to: DateTime<Utc>`)
- Test (new): `rust/prro/tests/pilot_key_validity.rs`

**Acceptance Criteria:**
- [ ] A test key's `cert_valid_to` equals the certificate's `notAfter`.
- [ ] A certificate whose end date cannot be read fails the key load through the existing `OPERATOR_KEY_LOAD_FAILED` path (no binding, CRITICAL audit) — never a binding with an unknown date.

**Verify:** `cargo nextest run -p prro --features test-support --locked -E 'binary(pilot_key_validity)'`

### Task P0-2: refuse `SHIFT_OPEN` on an expiring key

**Goal:** the shift-open guard.

**Files:**
- Modify: `rust/prro/src/services/write_path/stage_acquire.rs` (next to the existing `ShiftOpenMissingCashier` refusal at `:612-618` — a pre-acquire refusal: audit row only, no `fiscal_documents` row), `rust/prro/src/services/write_path/inline_map.rs` (code `OPERATOR_KEY_EXPIRING`), `rust/prro/src/runtime/ingress/handler.rs` (HTTP 422), `rust/prro/src/config/mod.rs` (`min_key_validity_at_shift_open_minutes`, default `2160`)
- Test: `rust/prro/tests/pilot_key_validity.rs`

The clock comes from the write path's existing clock seam, so the tests move time instead of minting certificates per case.

**Acceptance Criteria:**
- [ ] End date 36 h + 1 min ahead → the shift opens. Exactly 36 h ahead → refused (WebCheck's comparison is strict `>`). Already expired → refused.
- [ ] A refusal writes one audit row `SHIFT_OPEN_REFUSED_KEY_EXPIRING` (WARNING; payload: FN, end date, margin — no INN), mints nothing, and replays identically.
- [ ] Other document types are unaffected in P0.

**Verify:** `cargo nextest run -p prro --features test-support --locked -E 'binary(pilot_key_validity)'`, then the full suite.

### Task P0-3: the 15-day warning

**Files:**
- Modify: `rust/prro/src/runtime/ingress/server.rs` (`GET /v1/status/:fn` gains `key_valid_to` and `key_expiry_warning: bool`), the `SHIFT_OPEN` success response DTO in `rust/prro/src/runtime/ingress/dto.rs`, `docs/operations/FIRST_RUN_RUNBOOK.md`
- Test: `rust/prro/tests/pilot_key_validity.rs`

**Acceptance Criteria:**
- [ ] 14 days left → `key_expiry_warning = true`; 15 days left → `false` (WebCheck: `< 15`).
- [ ] Both fields are additive; `schema_version` is unchanged and existing status consumers keep parsing.

### Task P0-4: gates and PR — the same list as P1 Task 6.

## 5a. P1 tasks

> **Status 2026-12-06: implemented** on branch `pilot/p1-several-operators` (PR #402), with
> three operator rulings given while it was being built — they override the tasks below:
> - **"No such cashier" is strict everywhere.** The POS sends the cashier's INN; a
>   `cashier_id` that is not an operator of the register is refused `CASHIER_NOT_REGISTERED`,
>   on a register with one operator as on one with several. (My first cut kept the old
>   leniency for single-operator registers; the operator overruled it.) Ten existing fixture
>   files named a cashier they had not registered and were corrected.
> - **No local role.** "Роли кассиров у нас наверно не нужны … роль при подаче 5-ПРРО
>   задаётся." Migration 022 adds `is_primary` only; there is no `role` column, no
>   `--senior` flag, no `OperatorRole`. DPS reports the role per operator
>   (`RroInfoResponse.Operator.senior`); reading and caching it is P2. There may be several
>   senior cashiers. Decision D2 below is therefore reversed: DPS is the source, the local
>   copy is a cache.
> - **"There is no operator without a key."** `add-operator` opens the key before
>   registering (`admin::verify_operator_key`, the service's own loader) and refuses one it
>   cannot open or whose certificate has expired.
>
> Also: a registered operator whose key failed to load AFTER registration is a separate
> refusal, `CASHIER_KEY_UNAVAILABLE` — it must not fall through to the primary's key.
> `NewOperator` and `AddOperatorInput` keep their fields; the repository derives the primary
> flag inside the INSERT. Background paths (recovery, drain, automatic close) keep the
> PRIMARY's key until P2.

### Task 1: Secure migration `022` — several active operators, one primary, a role

**Goal:** the schema allows N active operators per FN with exactly one primary and a stored role.

**Files:**
- Create: `rust/prro/migrations_secure/022_operators_primary_role.sql`
- Test (new file, not CS-1 frozen): `rust/prro/tests/migration_022_operators_primary_role.rs`
- Retire via `docs/cs1r/inventory/superseded_removals.tsv`: the tests that pin "second active operator on an FN is rejected" in `tests/migration_020_operators.rs`, `tests/repo_operators.rs`, `tests/admin_add_operator.rs`, `tests/operators_multi_cashier_history.rs` (exact names listed when the task starts; each gets a named replacement).

```sql
ALTER TABLE operators ADD COLUMN is_primary INTEGER NOT NULL DEFAULT 0 CHECK (is_primary IN (0, 1));
ALTER TABLE operators ADD COLUMN role TEXT NOT NULL DEFAULT 'CASHIER' CHECK (role IN ('CASHIER', 'SENIOR'));
-- every existing active operator was the only one on its FN: it becomes primary and senior (R5).
UPDATE operators SET is_primary = 1, role = 'SENIOR' WHERE is_active = 1;
DROP INDEX operators_active_fn_uidx;
CREATE UNIQUE INDEX operators_primary_fn_uidx  ON operators (fiscal_number) WHERE is_active = 1 AND is_primary = 1;
CREATE UNIQUE INDEX operators_active_op_fn_uidx ON operators (fiscal_number, operator_id) WHERE is_active = 1;
```

**Acceptance Criteria:**
- [ ] An existing single-operator database migrates; that operator is `is_primary = 1`, `role = 'SENIOR'`.
- [ ] Two active operators on one FN are accepted; two active primaries are rejected; the same `operator_id` active twice on one FN is rejected; inactive history rows are unconstrained.
- [ ] `020` and `021` are byte-identical (sqlx checksum).

**Verify:** `cargo nextest run -p prro --features test-support --locked -E 'binary(migration_022_operators_primary_role)'` → all pass.

### Task 2: Repository — primary and role on insert and read

**Goal:** `operators.rs` reads and writes the new columns.

**Files:**
- Modify: `rust/prro/src/db/repositories/operators.rs`
- Test (new): `rust/prro/tests/repo_operators_primary_role.rs`

```rust
pub enum OperatorRole { Cashier, Senior }          // str_enum: "CASHIER" / "SENIOR"
pub struct NewOperator { /* existing fields */ pub is_primary: bool, pub role: OperatorRole }
pub struct OperatorRow { /* existing fields */ pub is_primary: bool, pub role: OperatorRole }
pub enum OperatorsRepoError { DuplicatePrimary(String), DuplicateActiveOperator { fiscal_number: String }, Db(sqlx::Error) }
pub async fn list_active_for_fn(pool: &SqlitePool, fn_id: &str) -> Result<Vec<OperatorRow>, OperatorsRepoError>;
```

`OperatorsRepoError::DuplicateActive` is replaced by the two precise variants; every consumer is updated in this task (memory rule: a shared type change fixes all consumers).

**Acceptance Criteria:**
- [ ] Each unique index maps to its own typed error.
- [ ] `Debug` of `OperatorRow` still redacts INN, name and password.

**Verify:** `cargo nextest run -p prro --features test-support --locked -E 'binary(repo_operators_primary_role) | binary(repo_operators)'`

### Task 3: Registry — several keys per FN

**Goal:** the registry holds every active operator's signing context and knows the primary.

**Files:**
- Modify: `rust/prro/src/runtime/bindings.rs`
- Test (new): `rust/prro/tests/bindings_registry_multi_operator.rs`

```rust
pub struct OperatorBindings {
    pub dps: Arc<dyn DpsChannel>,
    pub sign_ctx: SigningContext,                      // the PRIMARY's — every existing consumer keeps compiling
    operators: HashMap<String, SigningContext>,        // by operator_id, the primary included
    primary_operator_id: String,
}
pub enum SignerSelectError { CashierNotRegistered }
impl OperatorBindings {
    pub fn signer_for(&self, cashier: Option<&CashierId>) -> Result<&SigningContext, SignerSelectError>;
    pub fn primary_operator_id(&self) -> &str;
}
```

Boot rules (extending `build_from_db`, same audit style as today): an operator whose key fails to load is skipped with the existing CRITICAL `OPERATOR_KEY_LOAD_FAILED`; if the **primary's** key fails, the FN has no binding (as today for its only operator) — an additional operator is never promoted silently.

**Acceptance Criteria:**
- [ ] `signer_for(None)` is the primary; `signer_for(Some(registered))` is that operator's context; `signer_for(Some(unknown))` is `CashierNotRegistered`.
- [ ] The five background loops and boot reconciliation are untouched (they read `sign_ctx`).
- [ ] No operator INN reaches a log line.

**Verify:** `cargo nextest run -p prro --features test-support --locked -E 'binary(bindings_registry_multi_operator) | binary(bindings_registry_build) | binary(operator_key_load_failure_audits)'`

### Task 4: Write path — sign with the named cashier's key

**Goal:** a request naming a registered cashier is signed with that cashier's key; an unknown cashier is refused before anything is minted.

**Files:**
- Modify: `rust/prro/src/runtime/ingress/inline_binding.rs` (the one place that hands `sign_ctx` to `inline::run`), `rust/prro/src/services/write_path/inline_map.rs` (code `CASHIER_NOT_REGISTERED`), `rust/prro/src/runtime/ingress/handler.rs` (HTTP 422 mapping)
- Test (new): `rust/prro/tests/multi_operator_signing.rs`

**Before writing code — measure the test churn of D1:** count the fixtures that send a `cashier_id` through a registry-backed path with an id that is not the registered operator. If strict D1 turns more than a handful of existing test files red, the test-support registry constructor takes the fixture's cashier id as its operator id; production stays strict. Record the count in the PR.

**Acceptance Criteria:**
- [ ] Two operators A (primary) and B on one FN, each with a distinct test key: B opens a shift and sells → the stored signature verifies against B's certificate, not A's.
- [ ] No `cashier_id` → signed with A's key.
- [ ] Unknown `cashier_id` → 422 `CASHIER_NOT_REGISTERED`, zero `fiscal_documents` rows, one audit row, the inbox row terminal (idempotent replay returns the same refusal).
- [ ] Existing rule intact: B selling in A's shift → `SIGNER_CASHIER_MISMATCH`.

**Verify:** `cargo nextest run -p prro --features test-support --locked -E 'binary(multi_operator_signing)'`, then the full `cargo nextest run -p prro --features test-support --locked`.

### Task 5: `admin add-operator` — additional operators

**Goal:** the command can add a second and further operator.

**Files:**
- Modify: `rust/prro/src/admin.rs` (`run_add_operator` and its duplicate check at `:1180`, `:1252`), `rust/prro/src/main.rs` (`--primary`, `--senior` flags), `docs/operations/admin-runbook.md` §6a, `docs/operations/FIRST_RUN_RUNBOOK.md`
- Test (new): `rust/prro/tests/admin_add_operator_additional.rs`

Rules: the first active operator of an FN is primary and senior regardless of flags; later ones are additional `CASHIER` unless `--senior`; `--primary` on a later one is refused in P1 (changing the primary is a P3 command, `set-primary`). The raw `sqlite3 UPDATE` rotation recipe in the runbook is marked "until P3".

**Acceptance Criteria:**
- [ ] First operator → primary + senior; second → accepted as additional cashier; `--senior` stored; same INN twice → exit 64, nothing written.
- [ ] The flag-to-row mapping lives in a library function with a unit test (the mutation gate cannot reach `main.rs` dispatch — bd `PRRO_GATE-a0d`, and the `--no-offline` mutant of the stand slice).

**Verify:** `cargo nextest run -p prro --features test-support --locked -E 'binary(admin_add_operator_additional) | binary(admin_add_operator)'`

### Task 6: Gates and PR

- [ ] `cargo fmt --all -- --check`; `cargo clippy -p prro --all-targets --no-deps --features test-support --locked -- -D warnings`
- [ ] `cargo nextest run -p prro --features test-support --locked`
- [ ] `scripts/mutation/run.sh diff` — no new survivor (each one killed with a tooth seen RED, or accepted with a one-line rationale)
- [ ] `scripts/cs1r/mint_manifests.sh` once, at the true tip; `scripts/cs1r/inventory_gate.sh --pr origin/main`
- [ ] PR body in the seven-item delivery format, with the state-machine impact ("none: no document or shift transition added or removed") and the invariant check.

## 6. Invariants (all slices)

1. No network or crypto inside a SQLite write transaction — key loads and DPS reads happen before the transaction that records their result.
2. One writer per FN — P3 applies every provisioning change under the per-FN write gate; P1/P2 change which key signs, not who writes.
4. Idempotency — a refused request (`CASHIER_NOT_REGISTERED`, role refusals) is terminal in the inbox and replays identically.
8. No silent state-transition change — P2's guard changes are refusals before minting, each with an audit row; the dormant senior-close seam is either wired with tests or removed, not left half-used.
9. Graceful shutdown — the P3 apply loop is a supervised task that stops on the shutdown watch between requests, never mid-apply.

## 7. Not in this plan

Remote (fleet) provisioning; a UI; key rotation with a deferred certificate (`cashier_certs` / `cert_refresher` stay dormant); automatic entry into offline (B11-min) — separate track.
