# PRRO Gateway — Operator Admin Runbook

**Audience**: Operators responsible for PRRO gateway day-to-day operations.
**Scope**: Administrative commands + escalation procedures + audit-event interpretation.
**Last updated**: 2026-05-25 (post-W12 hardening cycle).

---

## 1. Quick reference

| Situation | Operator action |
|---|---|
| FN entered STOP_MODE (Tier 2 auto-escalation) | `prro admin reset-stop-mode` після root-cause resolution |
| The status says `WAITS_TAX_SERVICE`, requests are refused `503 NODE_WAITS_TAX_SERVICE` (the register `STOP_MODE` over a document whose answer was lost) | nothing — the service asks the tax service and settles the document by itself. When it can no longer do so by itself, the same register reads `NODE_STOP_MODE` instead: then the rows below (§3.5) |
| FN `BLOCKED` by the boot tip guard (`TIP_GUARD_STALE_LEDGER`, divergence `MISMATCH`) and the DPS's latest check may be our own tip (e.g. after a request for offline codes) | first restart the service — it re-checks the tip by itself and lifts the block when the DPS confirms our tip (`TIP_GUARD_BLOCK_LIFTED_AT_BOOT`); the same check without a start, service stopped: `prro admin recheck-tip --config <path> --fn <FN>`; a real divergence stays `BLOCKED` either way (see `BACKUP_RESTORE_RUNBOOK.md` §3) |
| The drain stopped on a refused offline document that the tax service DOES hold (its shifts in manual reconciliation) | rule it `accepted` with its number — the number is checked with the tax service first (exit 65 `ACCEPTED_NOT_CONFIRMED`: not the number it holds; exit 75: ask later), then delivery resumes by itself; if that step was refused or did not run: `prro admin resume-delivery --config <path> --fn <FN>` (§3.4) |
| The link dropped in the middle of the drain (a lost answer, a send that never left) | nothing at first — the service heals it by itself once the link is back: it asks the tax service, accepts the document if the tax service has it, else sends the same document again (at most three attempts in all); the drain then carries on (§3.5) |
| The drain stopped on an offline document the tax service does NOT hold (a refusal whose cause support removed; a lost answer or a dropped link it never got, after the service's own three attempts) | «Передати ще раз» / `prro admin retry-delivery --config <path> --fn <FN>` — the same document sent once more after the tax service's latest document is checked (§3.5) |
| An ONLINE sale, return, service cash, cash advance, shift open or Z report is held after a lost answer and the service's own three attempts are spent (the register `STOP_MODE`, no offline session) | «Передати ще раз» / `prro admin retry-delivery --config <path> --fn <FN>` — the same document sent once more after the tax service's latest document is checked; accepted, the register works on (§3.5). An online `SHIFT_CLOSE` is not sent again — its ruling |
| The offline session's END is held after a lost answer (the register `STOP_MODE`, the whole backlog delivered, no shift in manual reconciliation) | nothing at first — the service heals it by itself once the tax service answers, and the session closes; its own three attempts spent: «Передати ще раз» (§3.5). It is never ruled `not-accepted` (exit 65, `SESSION_END_ONLY_DELIVERED`) |
| The status says `OFFLINE_SESSION_END_REFUSED` (the tax service's code in `offline_session.end_refused_code`), the maintenance page «ДПС відмовила завершити офлайн-сесію…»: the register stays `GOING_ONLINE` and sells nothing, every offline document delivered | remove the cause (`-14` — register the cashier's key with the tax service), then «Передати ще раз» / `prro admin retry-delivery --config <path> --fn <FN>`: a NEW END is made and sent, the session closes, the register is `ONLINE`. Without the press the service makes a new one by itself an hour after each refusal, five in all; after them — `OFFLINE_END_ATTEMPTS_EXHAUSTED` — only the press does (§3.5) |
| The status says `OFFLINE_SESSION_END_NOT_SIGNED`, the maintenance page «Ключ касира не підписав завершення офлайн-сесії…»: the register stays `GOING_ONLINE` and sells nothing, every offline document delivered, nothing of the END sent (the journal's row of the same name carries the signer's error) | put the cashier's key in order, then «Передати ще раз» / `prro admin retry-delivery --config <path> --fn <FN>`: a NEW END is made, signed and sent, the session closes, the register is `ONLINE`. Without the press the service asks the key every minute and makes the new one by itself as soon as it signs — no hour to wait, five ENDs in all, the pressed ones included (§3.5) |
| The status says `OFFLINE_SESSION_FINALIZE_REFUSED`, the maintenance page «Офлайн-документи передано, але офлайн-сесію не вдається закрити…»: the register stays `GOING_ONLINE` and sells nothing | nothing to press — call support. The journal's ERROR row `OFFLINE_DRAIN_FINALIZE_REFUSED` names the shift closed offline that cannot be closed (`detached_shift_id`), its closing documents and why: usually its Z waits for a person's decision (§3.7), or a second one is undecided. The service tries again on every drain pass; once the cause is gone the session closes by itself and the reason disappears |
| A request for offline codes got no answer (`OFFLINE_CODES_REQUEST_AMBIGUOUS`; status `CODES_REQUEST_PENDING_CHECK`) | nothing — the service asks the tax service at once and before every next request whether it processed the lost one, and moves the chain accordingly (`OFFLINE_CODES_REQUEST_CLEARED`); a request made before that is settled is refused `CODES_REQUEST_PENDING_CLEAR` with nothing sent (§6e, "A code request whose answer was lost") |
| The status says `TAX_ANSWER_BEHIND`, the maintenance page «ДПС відповідає із запізненням: документ № … чекає підтвердження з …» | nothing at first — sales go on and the service asks again every minute; a Z report is refused until a waiting receipt is confirmed; longer than an hour — support (§3.6) |
| The status says `DOCUMENT_NOT_CONFIRMED`, the maintenance page «Документ № … шлюз не зміг підтвердити в ДПС …» | «Перевірити в ДПС ще раз» / `prro admin recheck-document --config <path> --fn <FN> --document <document id>` — the same question put to the tax service once more, nothing is sent; still not confirmed — support (§3.7) |
| The status says `REGISTRATION_NOT_CONFIRMED`, the maintenance page «ДПС відповіла, що касу не зареєстровано. Іноді це помилка самої ДПС…» | the shop goes on OFFLINE: «Перейти в офлайн» / `prro admin go-offline`; look the register up in the taxpayer's cabinet. The service asks again by itself every 10 minutes and returns the register online once the tax service says "registered". It never ends the register by itself; a person does, only when the cancellation is real: `prro admin deregister` (§3.8) |
| FN seeing repeated Tier 1 warnings (>= 10 holds) | Investigate DPS / cert / network; intervene preventively if pattern persists |
| `TRANSPORT_TRACE_ORPHAN_CLOSED` audit spike | Investigate host stability (OOM / SIGKILL / power events) |
| Pre-pilot deployment | Run `prro doctor --config <path>` preflight checks |
| First-time DB init | Run `prro migrate --config <path>` |
| Production startup | Run `prro serve --config <path>` |

---

## 2. Tier escalation decision tree

Per **REC-1 Tiered Hold Degradation** (post-W12 hardening, PRs #76+#77+#79):

```
Document hits transient DPS Hold
        ↓
[Tick 1-9]  Hold counter increments silently (transport_trace persists)
        ↓
[Tick 10+]  KVT2_CONFIRM_PROLONGED_HOLD Warning audit per tick
            ↓ Operator action: Investigate; intervene if pattern persists
        ↓
[Tick 50]   OFFLINE_DRAIN_FN_STOP_MODE Critical audit + STOP_MODE CAS
            ↓ Operator action: REQUIRED — investigate + admin reset
        ↓
[Operator]  prro admin reset-stop-mode --fn X --reason "..."
            ↓
[Recovery]  node_state.mode → GOING_ONLINE if an offline session (OPENING/OPEN/DRAINING)
                                 is still to be drained, else → ONLINE
            consecutive_holds → 0 for all FN docs
            GOING_ONLINE: next drain tick drains the backlog, closes the session → ONLINE
            ONLINE: sales resume at once (the next send is the connectivity check)
            Doc resumes through Kvt1Reentry/SentReplay chain → ACK
```

### Operator-pinned principle

**Manual reconciliation (`REQUIRES_MANUAL_RECONCILIATION` doc state) is ЧП из ЧП** — 4 years of UA PRRO production saw zero observed Manual-recon incidents.  System design biases strongly toward Hold/Retry/Reset paths over Manual.  Tier 2 STOP_MODE is intermediate — operator-decided recovery, NOT auto-Manual.

---

## 3. Admin commands reference

### 3.1 `prro admin reset-stop-mode` — Tier 3 manual recovery

**Use when**: An FN auto-escalated to STOP_MODE (Tier 2, see `OFFLINE_DRAIN_FN_STOP_MODE` audit) AND operator verified root cause resolved (DPS restored, creds rotated, contract fix deployed, etc.).

**Command**:
```bash
prro admin reset-stop-mode \
    --config /etc/prro/config.toml \
    --fiscal-number <10-digit FN> \
    --reason "<non-empty operator-supplied description for forensic trail>"
```

**Example**:
```bash
prro admin reset-stop-mode \
    --config /etc/prro/config.toml \
    --fiscal-number 1234567890 \
    --reason "DPS network outage resolved 2026-05-25T10:30 UTC; verified ping OK"
```

**Atomic side-effects** (one `with_immediate` envelope):
1. CAS `node_state.mode` out of `STOP_MODE` (fail-loud if current mode != STOP_MODE): `→ GOING_ONLINE` when the FN has an offline session in `OPENING`/`OPEN`/`DRAINING` (the backlog drain finishes it and promotes the node to `ONLINE`), else `→ ONLINE` (with no session nothing would drain, and `GOING_ONLINE` refuses every sale). Same rule as `resolve-operator-pending`. The target is in the audit payload's `mode_after` and on stdout.
2. `UPDATE fiscal_documents SET consecutive_holds=0 WHERE fiscal_number=? AND consecutive_holds > 0`.
3. INSERT `audit_log.ADMIN_STOP_MODE_RESET` Critical з payload `{fiscal_number, reason, mode_before, mode_after, docs_reset_count, tier=3}`.

**Exit codes**:
| Code | Meaning | Operator response |
|---|---|---|
| 0 | OK; stdout: `ADMIN_STOP_MODE_RESET OK fiscal_number=X mode_after=ONLINE\|GOING_ONLINE docs_reset_count=N` | Continue — recovery initiated |
| 64 (EX_USAGE) | --reason empty/whitespace OR FN not found OR FN not in STOP_MODE | Fix command args |
| 66 (EX_NOINPUT) | Config read/parse failure OR DB pool open failure OR singleton lock contention | Investigate config/DB/concurrent process |

### 3.2 In-process coordination caveat (CONCERN-1 from review)

⚠️ **Important** (from post-hardening review CONCERN-1):

`App.backoff_state` is **in-memory** (HashMap у running `prro serve` process).  Admin CLI runs as **separate process** — clears persistent counter (`fiscal_documents.consecutive_holds`) + flips `node_state.mode`, but does NOT clear in-memory backoff state of the running `prro serve` instance.

**Operator workflow consequence**:

After `prro admin reset-stop-mode`:
- **Option A (recommended)**: Restart `prro serve` to clear in-memory backoff state → fresh tick schedule.
- **Option B**: Wait up to 30 min (REC-2 cap) for current backoff window to elapse → drain resumes naturally.

Future M3+ HTTP/RPC admin endpoint exposed within running `prro serve` will be coordinated to clear in-memory state automatically.

### 3.3 A shift in manual reconciliation after a ruling — the senior cashier closes it

**Symptom**: the drain was refused on an offline document (`OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL`),
the register went `STOP_MODE`, the shift `REQUIRES_MANUAL_RECONCILIATION`; after
`resolve-operator-pending --resolution not-accepted-offline` the register is `GOING_ONLINE` but every
sale is refused and nothing (drain, convergence, restart) takes it further.

Most registers do NOT come here: the ruling returns the shift by itself and the register goes `ONLINE`
(§3.5, "After `not-accepted-offline`"). This section is for the one the ruling could not return
because the shift's own Z was among the cancelled documents (`DELIVERY_RESUME_SHIFTS_DOCUMENT_CANCELLED`,
"a Z-report by a senior cashier releases the shift"). If the tax service has a document of the offline
session, the message says that the gateway is finishing the delivery: its next drain ticks send the
session's END and close the session by themselves, the shift staying where it is. Until then the Z is
refused `SHIFT_RELEASE_SESSION_REACHED_TAX_SERVICE`; when the register is `ONLINE`, send it again. (A
CRITICAL `OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL` row with `already_in_manual_reconciliation: true` — the
tax service refused that END: escalate.)

**Steps** (operator decisions 2026-12-09):
1. The ruling, as today: `prro admin resolve-operator-pending ... --resolution not-accepted-offline`
   (service stopped), then start the service again.
2. A **senior cashier** (the role the tax service holds — `cashier_roles`, refreshed by the service)
   sends the shift close — a `Z_REPORT` — from the POS (or the console). The gateway first releases
   the shift (`REQUIRES_MANUAL_RECONCILIATION → OPENED`, node `ONLINE`, the never-delivered offline
   session — if it is still open — `ABORTED`), then the normal Z closes it on the tax service. If the
   Z is then refused because an earlier receipt still waits for its confirmation, the shift is already
   open: send the Z again a minute later.
3. **Re-issue online** the receipts the tax service did not accept: they are listed in the CRITICAL
   `SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION` audit row (`ruled_out_receipts`: lnd, offline number,
   time, total, items) and in the service log (INFO, "Receipts the tax service did not accept —
   re-issue them online"). The list also names a receipt of the shift ruled `not-accepted` while the
   register was online (no offline number): if it was rung again then, do not ring it a second time.
   The Z counts only what the tax service accepted
   (`next_z_preview` in the same row). Then open the next shift as usual.

**Refusals** (the Z is refused, nothing changes, a WARNING `SHIFT_RELEASE_REFUSED` row names the
code; HTTP 422 unless noted):

| Code | Meaning | Action |
|---|---|---|
| `SHIFT_RELEASE_NEEDS_SENIOR_CASHIER` | the Z's cashier is not a senior cashier (or the role is unknown) | send the Z as a senior cashier |
| `SHIFT_RELEASE_NODE_MODE` | the register is not `GOING_ONLINE`/`ONLINE` | resolve the stop / block first |
| `SHIFT_RELEASE_DELIVERY_PENDING` | a delivery reservation is open or awaits a ruling | `resolve-operator-pending` |
| `SHIFT_RELEASE_SHIFT_OPEN_NOT_ACCEPTED` | the tax service did not accept the shift's opening (one with its number that only waits for the confirmation counts as accepted) | escalate (not covered) |
| `SHIFT_RELEASE_CLOSE_DOCUMENT_PRESENT` | the shift already has a closing document (one ruled "not accepted" does not count) | escalate |
| `SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT` | a document of the shift is in flight / undelivered / not ruled on | let the drain finish or rule first |
| `SHIFT_RELEASE_NO_RULING` | no "not accepted" ruling on an offline document of the shift | `resolve-operator-pending` first |
| `SHIFT_RELEASE_SEED_NOT_CHAIN_TIP` | the ledger's chain seed is not its tip | escalate (ledger repair) |
| `SHIFT_RELEASE_TIP_DIVERGED` | the tax service's latest check is not our tip | escalate (divergence) |
| `SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE` (503) | the tax service could not be asked, or its answer is behind (it named an older document of ours) | retry later |
| `SHIFT_RELEASE_SESSION_REACHED_TAX_SERVICE` | a document of the offline session was accepted, and the session is not over at the tax service yet | wait until the register is `ONLINE` (the gateway ends the session itself), then send the Z again; it stays `GOING_ONLINE` — escalate |
| `SHIFT_RELEASE_SESSION_UNDELIVERED` | the offline session still has a document to deliver | let the drain finish |
| `SHIFT_RELEASE_DETACHED_SHIFT_PRESENT` | the register has a shift closed offline before the current one and not closed yet (a detached shift) — the current shift is not released while it stays | escalate (support) |

### 3.4 A drain stop ruled `Accepted` — delivery resumes (`resume-delivery`)

**Symptom**: the drain was refused on an offline document (`OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL`, one
row per shift), the register went `STOP_MODE`, every not-closed shift `REQUIRES_MANUAL_RECONCILIATION`,
the document held for a ruling — and the tax service DOES hold the document (the operator sees it in
the tax service's cabinet under a fiscal number).

**Steps** (operator decision 2026-12-21, bd `PRRO_GATE-frt`):
1. The ruling: `prro admin resolve-operator-pending ... --resolution accepted --accepted-fiscal-number
   <the number in the cabinet>` (or «Прийнято ДПС…» on the maintenance page). The ruling's own
   post-step resumes delivery: every shift returns to its state before the stop (the current one to
   `OPENED` / `OPENED_LOCAL_PENDING_DRAIN` / `CLOSING_LOCAL_PENDING_DRAIN`, each detached one to
   `CLOSING_LOCAL_PENDING_DRAIN`), a CRITICAL `DELIVERY_RESUMED_AFTER_STOP` row lists them, and the
   command prints `ADMIN_RESUME_DELIVERY OK …` after the ruling's line. Nothing else changes.
2. The next drain tick confirms the held document against the tax service's latest check (no
   re-send), delivers the rest and the END, and the register goes `ONLINE`.
3. If the resume was refused (the ruling stands; its stderr — or the page — says why, one WARNING
   `DELIVERY_RESUME_REFUSED` row) or the service stopped before it: `prro admin resume-delivery
   --config <path> --fn <FN>`, or «Продовжити передачу» on the maintenance page (shown exactly when
   the checks pass; otherwise the reason is shown in its place). Exit 0 — resumed; 64 — refused.
4. EVERY ruling on a held document, online or offline, is checked before it is stored: the gateway
   first asks the tax service for its latest document. `accepted` is stored only when the content of
   that document is the held one's own and its number is the typed one. Otherwise it
   is refused — exit 65, `ACCEPTED_NOT_CONFIRMED`, the message (and the page) names the tax
   service's latest document for the register and the typed number, one WARNING
   `ACCEPTED_RULING_NOT_CONFIRMED` row, nothing else changes (the document stays held, the register
   `STOP_MODE`): check the number in the taxpayer's cabinet and rule again. When ANOTHER document
   stands under the typed number, a WARNING `TAX_ANSWER_ID_CONTENT_DISAGREE` row says so too. A check
   that cannot be opened confirms nothing, whatever its number: exit 75,
   `ACCEPTED_CHECK_UNAVAILABLE`. A "not accepted" of a
   document the tax service holds is refused — exit 65, `NOT_ACCEPTED_BUT_TAX_SERVICE_HOLDS_IT`, its
   number named: rule `accepted` with it. The same refusal when its latest document is a LATER one of
   the register signed on top of the held one: it holds the held one too, but its number is not shown,
   and `accepted` cannot be confirmed either — call support. If its answer is behind — exit 75, `RULING_ANSWER_BEHIND`;
   if it cannot be asked, or its answer says nothing — exit 75, `ACCEPTED_CHECK_UNAVAILABLE` /
   `RULING_CHECK_UNAVAILABLE`: nothing written, rule again later. Any other answer proves nothing:
   a "not accepted" is then stored, with one WARNING `NOT_ACCEPTED_RULING_UNPROVEN` row that says
   what the answer was. So it is for a register the tax service has taken off its books: it refuses
   the question itself with a code (`code` in the row), and the held document can be ruled "not
   accepted", never `accepted`.

**Refusals** (nothing changes but one WARNING `DELIVERY_RESUME_REFUSED` row naming the code; on the
ruling's post-step `NOTHING_TO_RESUME` writes nothing):

| Code | Meaning | Action |
|---|---|---|
| `DELIVERY_RESUME_NOTHING_TO_RESUME` | no shift of the register is in manual reconciliation (e.g. a lost answer, which never escalates a shift) | nothing to do |
| `DELIVERY_RESUME_NOT_A_DRAIN_STOP` | the register has no offline session being delivered — the stop was not the drain's | escalate (support) |
| `DELIVERY_RESUME_NODE_MODE` | the register is not `GOING_ONLINE` (still `STOP_MODE`: the held document is not ruled; or `BLOCKED`) | rule first (`resolve-operator-pending`) / lift the block (a block by the tax service's `-11`, "not registered", has no command that lifts it: escalate) |
| `DELIVERY_RESUME_DELIVERY_PENDING` | a delivery reservation is open or awaits a ruling | `resolve-operator-pending` |
| `DELIVERY_RESUME_DOCUMENT_NOT_DELIVERABLE` | a document of the session is in a state the drain cannot carry on from (in manual reconciliation without a ruling, or the session's END not accepted) | escalate (support) |
| `DELIVERY_RESUME_SHIFTS_DOCUMENT_CANCELLED` | the shift's own Z or offline opening was cancelled by a `not-accepted-offline` ruling on a document before it | as the message says: the senior cashier's Z (§3.3); or the gateway's own step first, then that Z; or escalate (support) |
| `DELIVERY_RESUME_SHIFT_NOT_RESTORABLE` | a shift's state before the stop cannot be derived from its documents | escalate (support) |
| `DELIVERY_RESUME_STOP_EVIDENCE_MISMATCH` | the journal's record of the stop disagrees with the derived state, or the shift was escalated by something other than the drain | escalate (support) |
| `DELIVERY_RESUME_STOP_ALREADY_RESUMED` | the shift was already returned from the stop the journal shows (by a resume, or by the ruling on its own Z or opening); it is in manual reconciliation for another reason | escalate (support) |

### 3.5 A drain stop — which tool when (`retry-delivery`, «Передати ще раз»)

**Symptom**: the drain stopped on an offline document (the register `STOP_MODE`, the document held
for a ruling).

**What heals by itself** (bd `PRRO_GATE-e69` step 2, slice E2): when the link drops in the middle of
the drain — the answer is lost, or the send never left the computer — the service keeps asking the
tax service (every 10 s for the first 10 minutes of the stop, then every minute; while the link is
down a question gets no answer, nothing else is done and no attempt is spent). Once it answers: the
document is already there → it
is recorded as accepted with the tax service's number (a WARNING `HELD_AUTO_RESOLVED` row, actor
`system:held-resolver`), nothing is sent; the one before it is there → the SAME stored document is
sent again — at once if the previous attempt never left the computer, else after the resend window
of that attempt — at most THREE attempts in all, the first send included (an attempt that never
left the computer is not counted: nothing of it reached the tax service). Accepted → the drain
carries on by itself, the END is sent, the session closes, the register is back `ONLINE`. This is so
for every document of the backlog: the session's BEGIN, a sale, a return, service cash, a shift
opened or closed offline. No one needs to press anything.

**The session's END is healed the same way.** It is the last document of the delivery; its answer
lost (or the END never sent), the register is `STOP_MODE` over it, no shift is touched and no
CRITICAL row is written. The service asks, accepts the END the tax service has, or sends the same END
again; the next drain tick then closes the session and the register is back `ONLINE`. One
difference: while the tax service cannot be asked the register stays STOPPED — it does not go back
to selling offline over a held END — until the tax service answers. A person may rule it `accepted`
with the tax service's number, or press «Передати ще раз»; `not-accepted` is refused
(`SESSION_END_ONLY_DELIVERED`, exit 65): an END that may have been taken is asked about and sent again,
never given up. A REFUSED END (the tax service answered with a code) is made anew
(`OFFLINE_SESSION_END_REFUSED`, the table at the top).

**An END answered with something the service cannot use** (another number than the END's, a code of a
failure of its own; bd `PRRO_GATE-m76n`, `PRRO_GATE-pp16`) stops the register with its shifts in manual
reconciliation: a person looks in the taxpayer's cabinet and rules it. The tax service holds the END —
`accepted` with its number: the shifts return at once, the next drain tick closes the session, the
register is `ONLINE`. It does not — `not-accepted`: the shifts return at once, the register waits
`GOING_ONLINE` with `OFFLINE_SESSION_END_REFUSED` in the status, and another END is made: at once by
«Передати ще раз», else by the service itself an hour later. If the shifts did not return (the service
died in the middle): after `accepted` — «Продовжити передачу»; after `not-accepted` the next drain pass
returns them.

If the tax service refuses a held END sent AGAIN, nothing changes:
the register stays `STOP_MODE` with no shift in manual reconciliation, and the person sees only a
`HELD_RESEND_RESULT` row (verdict `Refused`) or, after a press, "Податкова знову відмовила"
(`DELIVERY_RETRY_REFUSED_AGAIN`). Press «Передати ще раз» again later; rule it `accepted` only if the
tax service really holds the END (the typed number is not checked); otherwise call support.

**While the tax service cannot be asked, the register sells offline** (bd `PRRO_GATE-e69` step 3):
the link drops in the middle of the drain and stays down. Instead of a register refusing every sale
until the link is back, the service's loops interrupt the drain: the register goes back to `OFFLINE`,
its offline session to `OPEN` again (a WARNING `OFFLINE_DRAIN_INTERRUPTED` row: the cause, the mode
it came from, the held document if any) and the cashier SELLS OFFLINE as before the link came back —
in the same offline session, the receipts numbered and chained after the last one issued, the 36-hour
limit counted from the session's own start and the offline codes as always. Four causes:
`lastchk_unreachable` — the drain could not ask the tax service about a document it had sent (no
document held); `answer_behind` — the tax service took the document but still names an older one as
its latest (no document held, §3.6); `held_lastchk_unreachable` — a document is held (a send with no
answer) and the service's question about it gets no answer, or one that says nothing;
`nothing_may_be_sent` — a code
request's answer was lost (or a document was ruled "not accepted — deliver the rest") and the drain,
before its first send, may send nothing (the WARNING row before it says why:
`OFFLINE_DRAIN_SKIPPED_TIP_NOT_READ` or `OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED`, §6e; no document
held). What the cashier sees: sales accepted offline. What
support sees: the status page's attention `DELIVERY_HELD_SELLING_OFFLINE` while a document is held
(the register sells, one document waits for the tax service), `OFFLINE` mode, the interrupt's row.
While a document is held the return-online probe leaves the register alone and `prro admin go-online`
is refused (`DELIVERY_HELD`, exit 64; on the page: «Документ каси чекає на передачу до ДПС…») — only
the held document's resolution takes the register back. An answer that cannot be read, or says
nothing about the document — a refusal by the server in front of the service, "could not" (`-3`,
`-4`), garbage instead of the check — counts as no answer: the register goes on selling offline, the
question is asked again, no person is needed. Once the tax service answers something that can be
read, the service first puts the classic stop back (an INFO `OFFLINE_DRAIN_INTERRUPT_ENDED` row,
`by` = the resolver / the operator / boot) and today's rules apply unchanged: the document there →
accepted; the one before it → sent again; any other answer → the register stays STOPPED for a person, exactly as
below — and after a verdict for a person (another tip, "no document" of a register that has some, a
refusal of the document sent again: a `HELD_NEEDS_A_PERSON` / `HELD_RESEND_RESULT` `Refused` row)
the drain is never interrupted again over that document (`HOLD_NEEDS_A_PERSON`). A half-open link
(the drain starts, then the link drops again) cycles at the drain back-off's pace (§5): between the cycles the
register sells offline, the return-online probe waiting for the drain to be due. A restart in this
state first issues offline a sale the process died in the middle of, then puts the classic stop back
(nothing is sent; the register sells offline again after the first question that gets no answer). An
operator's own drain and `check-held` never interrupt.

**A document sent ONLINE whose answer was lost, and then no link** (bd `PRRO_GATE-hdgz`). A sale, a
return, a service cash document or a cash advance waits `SENDING` and the register stops. When the
service's question about it gets no answer either, or the next request finds no connection, the
register SELLS OFFLINE over it: a WARNING `AUTO_GO_OFFLINE` row, `cause` `held_lastchk_unreachable` or
`held_connection_down`, naming the document. The status shows `DELIVERY_HELD_SELLING_OFFLINE`. The
conditions are those of any offline work; if they are not met (too few codes for the first offline
sale, the month's hours spent, offline not enabled, no open shift) the stop stays, said once per
document in `AUTO_GO_OFFLINE_NOT_ENTERED`. A register whose stop was put back over that document (a
restart, or one answer and then no link again) goes back to its own open offline session, whatever
its shift: a shift closed or opened offline there goes on. When the tax service answers, that document is settled
FIRST, as above. If the tax service holds it (or took the same bytes sent again), the offline
documents are put after it and signed again before they are sent (`OFFLINE_TAIL_RECHAINED`, cause
`held_online_accepted`; the acceptance's `OPERATOR_COMPLETION` row lists them in `kept_tail`). If a
person rules it "not accepted", they are delivered as they were printed. An operator's own drain is
given no keys and sends nothing between the two: WARNING `OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED`, code
`NO_KEYS` — wait for the service's own drain. Limits:

- **A Z-report while the document waits.** While the register sells offline over the document, a Z
  passes over it at any age of the shift: it counts the document and names it in the WARNING
  `Z_OVER_UNCONFIRMED_DOCUMENT`, and the document is settled afterwards as above. Where the register
  does not sell offline over it — the stop stayed, the document waits for a person, or it is still on
  its way — the Z waits for its outcome as before.
- **A shift opening or a Z-report** whose answer was lost still stops the register.
- **After a verdict for a person** (`HELD_NEEDS_A_PERSON`: a latest check that is not ours, the
  service's three attempts spent) the register stays stopped over this document.
- **A late copy after "not accepted".** A copy of the document still on its way when a person rules
  can be taken by the tax service afterwards; the offline documents then no longer follow its latest
  check. The ruling is refused while a sending is within its window, and nothing more guards against
  it: rule only after the cabinet shows that the tax service does not hold the document.

**When support is still needed**: a REFUSAL (the tax service answered with a code) is never handled by
itself; nor is a stop that put a shift in manual reconciliation (e.g. an answer the service could
not use — another number than the document's): the service sends nothing on such a register; after
the service's three attempts a lost document waits for «Передати ще раз»; a hold around which the
register's state was rebuilt at the start (NC-03) waits for its ruling. Then first look in the
taxpayer's cabinet: does the tax service hold the document?

| What you see | What to press |
|---|---|
| The tax service HOLDS it (a number in the cabinet) | `accepted` with that number (§3.4) — checked with the tax service first |
| It does NOT hold it: it refused for a cause outside the document that support has removed (the register's or the cashier's key registration, a block lifted), or the answer was lost / the link dropped, it never got it and the service's own three attempts are spent | **«Передати ще раз»** / `prro admin retry-delivery --config <path> --fn <FN>` |
| The refusal is the chain mismatch (`-12`) | `mac-reseed` (its own ruling) |
| Nothing else helps and the document must be given up; the receipts after it are good | **«Не прийнято ДПС — решту передати»** / `not-accepted-offline-deliver-rest` — the document is given up, every later offline document of the session is delivered (below) |
| The document must be given up and the receipts after it must not be delivered, or the document is the session's BEGIN or a shift opened offline (nothing after it can be delivered without it) | **«Не прийнято ДПС — решту скасувати»** / `not-accepted-offline` — the LAST resort: the document and every later offline document of the session are cancelled, the chain rewound — INCLUDING the receipts sold while the drain was interrupted (they chain after the document given up). The cashier must ring every cancelled receipt again online — the customers hold receipts the tax service will never have |

**The two "not accepted" rulings** (operator's decision 2026-12-22). A person always chooses; the
program never cancels receipts already handed to customers on its own. The page offers both buttons
when documents wait behind the held one, one button «Не прийнято ДПС…» (`not-accepted-offline`) when
none do, and only «решту скасувати» for the session's BEGIN or a shift opened offline.

- **Deliver the rest** (`not-accepted-offline-deliver-rest`). Only the held document is given up (manual
  reconciliation; ring that one sale again online). The later ones stay as they were issued: nothing is
  cancelled, and the CRITICAL `OPERATOR_COMPLETION` row lists them (`kept_tail`). Before the first is
  sent the service asks the tax service its latest check, puts them after it and signs them again with
  the key of the cashier who signed each (`OFFLINE_TAIL_RECHAINED`, cause `ruling_not_accepted`, §6e);
  the register is then `ONLINE` by itself. If they cannot be signed again, nothing is cancelled and
  nothing is sent: one WARNING `OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED` names why, the maintenance page
  shows it, the register sells offline and each due drain tries again (the codes and what to do — §6e).
- **A Z-report among the kept documents** is delivered exactly as it was printed: its sums still count
  the document given up. The same CRITICAL row names the difference (`z_carries_ruled_out`: the Z and its
  number, the document given up, its local number, type and total in kopecks) — give it to the
  accountant. An online receipt ruled `not-accepted` after a Z was issued over it (§6d.2) is named the
  same way.
- **Refused, nothing changed, exit 65**: `DELIVER_REST_OVER_SESSION_BEGIN`,
  `DELIVER_REST_OVER_SHIFT_OPEN` (rule `not-accepted-offline`), `DELIVER_REST_NOT_AN_OFFLINE_DOCUMENT`
  (rule `not-accepted`), `DELIVER_REST_OVER_DETACHED_SHIFT_CLOSE` (below).
- With no document behind the held one the two rulings do the same.

**Beside a shift closed offline** (the next shift was opened in the same outage, the first one is not
delivered yet; bd `PRRO_GATE-dary`). The tax service refuses a receipt — of the closed shift or of the
open one — and both shifts stand in manual reconciliation. The page offers «Не прийнято ДПС — решту
передати» and says why the other ruling is not there: "cancel the rest" would cancel the next shift's
opening and is refused (exit 65). Press it only when the cause cannot be removed: that receipt alone is
given up, everything behind it goes as it was printed — the closed shift's Z, the next shift's opening,
its receipts — the closed shift is closed, the register is `ONLINE` with the open one. The Z of the
receipt's shift still counts it (`z_carries_ruled_out`, for the accountant), and on a register whose cash
is carried so does the opening cash of the next shift: ring the sale again and its cash is counted twice
— take it out by a service withdrawal of the same sum. When the refused document is the Z of the closed
shift itself, neither ruling is possible (`DELIVER_REST_OVER_DETACHED_SHIFT_CLOSE`: that shift would be
open again beside the next one); nor for the session's BEGIN or a shift opening there. Remove the cause
and press «Передати ще раз»; otherwise support.

**After `not-accepted-offline`** (and after `not-accepted-offline-deliver-rest`, whose kept documents
are delivered first) the register comes back by itself. A refusal had put the shift in
manual reconciliation: the ruling returns it to its state before the stop (the same step as after
`accepted`, §3.4: a CRITICAL `DELIVERY_RESUMED_AFTER_STOP` row, the line `ADMIN_RESUME_DELIVERY OK …`);
if the service died between the two, its next drain pass does it (the row's actor
`system:offline-drain`). The document given up was the shift's own Z — the shift is open again and the
cashier makes a new Z; its own offline opening — the shift is closed. The same when the opening was
CANCELLED behind the document given up: the tax service never opened that shift and nothing of it is
left, so it is closed (the `DELIVERY_RESUMED_AFTER_STOP` row says `never_opened: true`) — open the
shift anew when the register is `ONLINE`. The next
drain ticks then send the session's END (none when the session's own BEGIN was the document given up: the
tax service never learned of the session), close the session, and the register is `ONLINE` by itself
(an `OFFLINE_DRAIN_RECOVERED_FINALIZE` row, `entry_reason: ruled_out_document`). The document given up
stays in manual reconciliation; the later ones the ruling cancelled (`cancelled_cohort`) stay
`CANCELLED` — their receipts are rung again online. The number of a Z given up or cancelled goes back to
the counter in the ruling itself (`z_numbers_given_back` in the `OPERATOR_COMPLETION` row, each number
with its document — the lasting record: a rollback to a release before migration 057 may clear the number
of such a dead Z in the ledger, never in the signed document): the shift's
next Z carries it, so the Z numbering has no gap. If the counter has moved since (e.g. raised by
`adopt-register --next-z-number`), nothing is renumbered and a WARNING `RULED_OUT_Z_NUMBER_LEFT_AS_GAP`
row names the number that stays a gap.

**It does not come back by itself** — and the command's output and the maintenance page say why:

| Case | What is said | Way out |
|---|---|---|
| The shift's own Z was among the cancelled documents, nothing of the session accepted (the document given up is the session's BEGIN) | `DELIVERY_RESUME_SHIFTS_DOCUMENT_CANCELLED` | the senior cashier's Z (§3.3) |
| The same, but a document of the session was accepted before | the same code: the gateway is finishing the delivery | wait until the register is `ONLINE`, then the senior cashier's Z (§3.3) |
| The document given up is the opening of a shift that was also CLOSED offline | the ruling itself is refused (exit 65), nothing changed | none: escalate |
| The register is `BLOCKED` by the refusal `-11` | the ruling is stored; `DELIVERY_RESUME_NODE_MODE` | none: escalate |
| A shift closed offline stands before the current one | the ruling itself is refused (exit 65), nothing changed | none: escalate |

On a register selling offline over a held document (above), «Передати ще раз» and every ruling first
put the classic stop back (`OFFLINE_DRAIN_INTERRUPT_ENDED`, `by: operator`) and then work exactly as on
a stopped register; an action that is refused or gets no answer leaves the register stopped (the
service interrupts again once its own question gets no answer).

**An online document held after a lost answer** (the register `STOP_MODE`, no offline session). The
service heals it the same way: it asks, accepts the document if the tax service has it, else sends
the same document again, at most three attempts in all; after them it only asks. Then «Передати ще
раз» sends it once more, as below — for a sale, a return, service cash in or out, a cash advance, a
shift open (`SHIFT_OPEN`) and a Z report (`Z_REPORT`): accepted, the shift opens / closes with it.
An online `SHIFT_CLOSE` is NOT sent again: `resolve-operator-pending`. The offline session's END (an
online document too) IS, while its session is being delivered (above).

**After `not-accepted` on such an online document** the register is `ONLINE` at once and the document
is settled, exactly as one ruled `not-accepted-offline`: it stays in manual reconciliation with the
mark of the ruling, the page shows it «не прийнято — рішення ухвалено», and it asks for nothing — it
is not among the documents that need a person (`manual_reconciliation` and `attention` of
`/v1/status`; it is counted apart, `ruled_out_documents`), and it stops neither the senior cashier's
Z (§3.3), nor `adopt-register`, nor `check-before-deregistration`, nor the start's recoveries. The
chain does not move: such a document was never part of it. A receipt is rung again; its excise stamps
are free for that. A Z's number goes back to the counter in the ruling itself (`z_numbers_given_back`
in the `OPERATOR_COMPLETION` row) and the shift, open again, closes with a new Z that carries it (an
automatic or scheduled Z is made again by the next tick).
Rule so only when the tax service really does not have the document. An online document ruled
`not-accepted` by a version before this one carries no mark: it goes on being shown and counted as
waiting for a person («не прийнято — потрібна людина»), and nothing marks it afterwards.

**A Z ruled `not-accepted` online by an earlier version, its shift still open after the update.** Such a
Z has no mark, so the check "is every closing document of the shift dead" still takes it for a live
one. If that same shift is then closed offline and its offline Z is cancelled by a
`not-accepted-offline` ruling, the shift is not sent to manual reconciliation: the drain finishes and
the shift is shown `CLOSED` though the tax service has no Z of it. Before such a shift is closed
offline, or if it is found `CLOSED` this way, escalate; do not correct the row by hand. If that Z was
the automatic one, the gateway does not make another for the shift: a cashier closes it. A Z ruled by
this version or a later one is not exposed.

**What «Передати ще раз» does** (bd `PRRO_GATE-frt` part 3): the service asks the tax service its
latest document first. Already ours — the document is recorded as accepted with the tax service's
number, nothing is sent. The one before ours (for the register's first document: no document at
all) — the SAME stored document is sent once more (not
re-signed, not renumbered); accepted — the shifts return to their states before the stop and the
drain carries on by itself (an online document: it is confirmed at once and the register sells
again, `ONLINE`). Refused again — nothing changes (the message says the tax service's
code and text; remove the cause and press again — there is no limit, every press is recorded).
No answer — the document stays held; press again later: the tax service is asked first whether it
got it. A CRITICAL `OPERATOR_DELIVERY_RETRY` row records every press that sent something; the
acceptance is a CRITICAL `DELIVERY_RETRY_ACCEPTED` row. A press inside the resend window of the
previous attempt answers «wait N s» (exit 75); a "not accepted" ruling (either of the two) in that
window is refused too.

**The refused END of the offline session.** Nothing is held then (the register is `GOING_ONLINE`), and
the refused document is never sent again: the press makes a new END with the next local number, sends
it, and the session closes. No shift is sent to manual reconciliation over it. The CRITICAL
`OPERATOR_DELIVERY_RETRY` row (entity `offline_session`) names the refused END and who pressed. An
END that got a number and only then was refused, or whose answer cannot be used, is still a person's
ruling. An END the cashier's key did not sign (`OFFLINE_SESSION_END_NOT_SIGNED`) is pressed over in the
same way: it was never sent, it is over (`ABORTED`), and the press makes a new one. Without the press
the service asks the key at every drain tick (a signature over a fixed text, thrown away); while the key
does not sign, no number is spent and no row is written, and the tick on which it signs makes, signs and
sends the next END.

Exit 0 — accepted; 64 — not a document this sends again (nothing changed but one WARNING
`DELIVERY_RETRY_REFUSED` row); 65 — the tax service's answer does not allow it; 75 — try again later.

| Code | Meaning | Action |
|---|---|---|
| `DELIVERY_RETRY_NOT_A_DRAIN_HOLD` | nothing this action sends again is held: neither an offline document of the session being delivered nor an online sale, return, service cash, cash advance, shift open or Z report, nor the offline session's END (an online `SHIFT_CLOSE`, an END whose stop put a shift in manual reconciliation, nothing held) | its own ruling (`resolve-operator-pending`, `check-held`) |
| `DELIVERY_RETRY_NODE_MODE` | the register is not `STOP_MODE` (`BLOCKED`: `recheck-tip`) | lift the block |
| `DELIVERY_RETRY_CLASS_NOT_RETRIED` | the outcome is the chain mismatch (`mac-reseed`) or an answer that cannot be read (`check-held`, then a ruling); for an online document — anything but a lost answer or `-3` | that ruling |
| `DELIVERY_RETRY_RESTORED_HOLD` | the register's state was rebuilt at the start around this hold | escalate (support) |
| `DELIVERY_RETRY_CHAIN_POSITION_UNKNOWN` | the tax service's latest document is neither this one nor the one before it | check the register in the cabinet; escalate (support) |
| `DELIVERY_RETRY_REFUSED_AGAIN` | the tax service refused the document again (its code and text) | remove the cause, press again |
| `DELIVERY_RETRY_END_REFUSED_AGAIN` | the tax service refused the new END of the offline session too (its code) | remove the cause, press again |
| `SESSION_END_NOT_SIGNED` | the cashier's key did not sign the new END of the offline session; nothing was sent (exit 75) | put the key in order, press again |
| `DELIVERY_RETRY_END_NOT_NOW` | the session's END was refused or never signed, but the register is stopped (not `GOING_ONLINE`) | lift the stop first |
| `DELIVERY_RETRY_NOT_PERMITTED` | the stored document differs from what was sent (a CRITICAL `HELD_RESEND_BYTES_DIFFER` row), or it is missing | escalate (support) |
| `DELIVERY_RETRY_TOO_SOON` / `_NO_ANSWER` / `_TAX_SERVICE_UNAVAILABLE` / `_ANSWER_BEHIND` / `_COPY_NOT_SHOWN` / `_NOT_STORED` | wait, no answer, no link, the tax service names something older than it took from this register, the tax service's answers disagree, the acceptance not stored | press again later |

### 3.6 The tax service answers late (`TAX_ANSWER_BEHIND`)

**Symptom**: the register's status carries `TAX_ANSWER_BEHIND`, and the maintenance page says «ДПС
відповідає із запізненням: документ № … чекає підтвердження з …».

**What it means**: the tax service took the document (it answered the send with a fiscal number), but
asked for its latest document it keeps naming an OLDER one of this register, or none. Nothing is wrong with
the document. The line appears 15 minutes after the tax service was first seen to answer late. The
time it shows is that moment, NOT the time the document was sent.

**What goes on meanwhile**: the register sells. The Z report is refused until the document is
confirmed when the document is a receipt (a sale, a return, service cash, a cash advance); the page
says so for such a document only. (Exceptions: an offline register, a shift over 24 h, §6d.2.)

**On the return from offline** the same happens to a document the register is delivering: it stays
where it is, no error is written, and the register goes back to selling offline in the same session (a
WARNING `OFFLINE_DRAIN_INTERRUPTED` row, cause `answer_behind`, §3.5). The service asks again by itself
at the drain back-off's pace (§5) and, once the answer is true, delivers the rest and returns the
register to `ONLINE`. The line appears after the same 15 minutes. No action.

**At the moment of the sale** (or of any other document made online) the same: the cashier's program
is answered "in progress" (HTTP 202, `IN_PROGRESS`), not an error; the document is confirmed by the
service, and the same request asked again is then answered with the receipt. Do not ring the sale again.

**What to do**: nothing at first. The service asks the tax service every minute while the register is
`ONLINE` (offline it asks only about a document it is delivering, as above; the line stays) and
confirms the document by itself; the line and the code then go away by themselves. Longer than an
hour — support: compare the document's number with the taxpayer's cabinet. The problem journal has one
entry of the tax service's class, `SENT_DOCUMENT_WAITS_ANSWER_BEHIND`.

### 3.7 The tax service did not confirm a document (`DOCUMENT_NOT_CONFIRMED`)

**Symptom**: the register's status carries `DOCUMENT_NOT_CONFIRMED`, and the maintenance page says
«Документ № … (…) шлюз не зміг підтвердити в ДПС (…): …».

**What it means**: the tax service answered the document's send with a fiscal number, and then, asked
for its latest document, it named one that is not ours («ДПС назвала останнім інший документ (№ …)»).
(An earlier version sent a document here also when the tax service named no document at all — «ДПС
відповіла, що документів каси немає», or «ДПС не знайшла документ», the register stopped as well. Now
such a document waits, §3.6.) The document is in
manual reconciliation, and the gateway does not ask about it again by itself. For a sale, a return,
service cash or a cash advance, issued online or offline, the shift's Z report is refused
(`Z_QUIESCENCE_PENDING`) until the document is confirmed or ruled "not accepted"; the page says so for
such a document only, and the refusal itself names the document and what to do. The refused Z is not
recorded: once the document is settled, the same request (or one with a new key) is the Z. Another
receipt with a
tax-service number waiting in manual reconciliation (an offline one whose delivery was refused) holds
the Z report the same way: the page then says «Документ № … (…) очікує рішення … Зверніться до
адміністратора.»

**What to do**: «Перевірити в ДПС ще раз» on the maintenance page, or

```bash
prro admin recheck-document --config <path> --fn <FN> --document <document id>
```

(the id is the `document_id` of the journal's `BOOT_SENT_LAST_CHK_MISMATCH_RM` /
`SENT_NOT_FOUND_ESCALATED_MANUAL` row). The document goes back to `SENT` and the gateway puts its own
question again. Nothing is sent, the document is not re-signed or renumbered. The answers:

| Page | Command | What now |
|---|---|---|
| «ДПС підтвердила документ.» | `CONFIRMED`, exit 0 | the line and the code are gone, the Z report is no longer held by it. A confirmed document never lifts a stop: «Зняти стоп» does, and it comes before the recheck (below) |
| «ДПС ще не підтвердила документ. Шлюз питатиме сам.» | `NOT_YET`, exit 0; `reason`: `ANSWER_BEHIND` (it names an older document of ours, or none), `SUPERSEDED` (a newer one that proves nothing about this one), `NO_ANSWER`, `ANSWER_SAYS_NOTHING`, `QUESTION_REFUSED` (with a definite code — see the `TAX_SERVICE_REFUSED_QUESTION` row), `RULED_OUT_DOCUMENT_NAMED` / `UNDECIDED_DOCUMENT_NAMED` (it names a document of ours ruled "not accepted" / still waiting for a ruling: settle that one), `NOT_RECORDED`, `NOT_ASKED`, `LEFT_TO_OFFLINE_DELIVERY` (a document of an offline session: asked about when the session is delivered) | nothing: the document rests `SENT`, the service asks again by itself |
| «ДПС не підтверджує документ. Зверніться до підтримки.» | `NOT_CONFIRMED`, exit 65, with the number the tax service named | support |

**The request behind the document.** While nobody has ruled on a document in manual reconciliation its
request stays open, and the client (1C, the till) asking for it is answered HTTP 202 with the code
`AWAITS_OPERATOR_RULING`, the document's id, its tax-service number and the text «Документ очікує
рішення адміністратора. Повторно не пробивайте.» — never "rejected". For a receipt issued OFFLINE the
client gets the accepted answer it got when the receipt was issued: the customer holds it. Once the
document is confirmed, the same request answers "accepted" with the receipt, and the receipt is in the
shift's totals; once it is ruled "not accepted", the request answers 422 and is closed. Nothing has to
be done to the request itself.

*A document escalated by an earlier version*: that version closed the request "rejected" while the
document waited, so the client had been told so. The recheck reopens such a request. **A sale rung
again in the meantime is a second real receipt**: the tax service holds both. For a receipt (a sale, a return, service cash, a cash advance) the page then adds to «ДПС
підтвердила документ.», and the command prints on a second line: «Якщо цей чек після відмови пробивали
повторно, у ДПС два чеки: за потреби оформіть повернення.» A Z report, a shift opening or an offline
session's start / end gets the first sentence only. Not
confirmed again, the request stays open and waits with the document. The sentence comes with "confirmed" only:
after `NOT_YET` look yourself whether the sale was rung again (`request_reopened` in the audit row
below).

After `NOT_CONFIRMED` the document is in the state it was in before the press — the same number, bytes
and place in the chain; the audit rows of the attempt stay. A second ruling — "the tax service does not
hold this document" — does not exist yet: do not edit the database, go to support.

Refused, exit 64, nothing changed (the page shows the reason in the button's place):

| Code | Meaning | Action |
|---|---|---|
| `RECHECK_REGISTER_STOPPED` | the register is `STOP_MODE`, `BLOCKED` or `CRYPTO_DEGRADED`: nothing asks the tax service there | return the register to work first («Зняти стоп» / `reset-stop-mode`; `BLOCKED`: `recheck-tip`), then recheck |
| `RECHECK_REGISTER_NOT_ONLINE` | a document issued online, and the register is not `ONLINE` | repeat when the register is back online |
| `RECHECK_SHIFT_IN_MANUAL_RECONCILIATION` | the register's current shift is in manual reconciliation | the shift first (§3.4) |
| `RECHECK_NOT_A_PROBE_ESCALATION` | not such a document: another state, or a person's ruling put it there | — |
| `RECHECK_REQUEST_NOT_REOPENABLE` | the document's request rests in a state the recheck may not reopen (it was not the service that closed it over this document) | support |
| no code: «Ключ касира для цієї каси не завантажено …» / `has no loaded operator key` | the service has no loaded cashier key of the register, it cannot ask in its name | see to the key («Касири каси»), then recheck |

Every press that is not refused leaves an Info row `OPERATOR_DOCUMENT_RECHECK_REQUESTED` against the
document, before the question is put; `request_reopened` says whether its request had been closed, and
`request_id` names it then.

### 3.8 Is the register still registered? (`REGISTRATION_NOT_CONFIRMED`, `check-registration`, `deregister`)

**When the tax service says "the register is not registered".** It may be its own fault: on 2026-12-28 its
production server said so about EVERY register, for hours. So the gateway only marks the register and
ends nothing.

1. The shop goes on **offline**: «Перейти в офлайн» on the maintenance page, or
   `prro admin go-offline --config <path> --fn <FN> --reason "…"`. Receipts, returns and the Z report are
   issued as in any offline, within the usual limits (36 h in a row, 168 h a month) and with the offline
   codes the register has: no new ones are requested meanwhile. Online the register refuses every document
   `503 NODE_BLOCKED`. A register that was offline already just goes on.
2. Look the register up in the taxpayer's cabinet.
3. **Registered there** — wait. The service asks every 10 minutes; at "registered" the register returns
   online by itself and delivers what it issued. Do not press «Повернутися онлайн»: it is refused until
   then.
4. **Really cancelled** — an hour or more after the first such answer: «Зняти касу з обліку назавжди» /
   `prro admin deregister` (below). It cannot be undone. Register a new one.

A gateway that should go offline for this cause without a person: `[offline]
auto_enter_on_not_registered = true` (default `false`). The next document of an `ONLINE` register then
takes it offline (`AUTO_GO_OFFLINE`, its `reason` names the cause), where its shift is open and the limits
and the codes allow it; where they do not, it stays `ONLINE` and refuses, with one
`AUTO_GO_OFFLINE_NOT_ENTERED` row (`trigger` `REGISTRATION_NOT_CONFIRMED`) per reason.

**How the service asks.**

The service asks the tax service whether it still holds each register (`infoRro`): at the start, then
every `[registration] check_every_secs` (default 21600 — 6 h; 600..86400), and at once — within half a
minute — after ANY call of the register was answered `-13` "not registered". Every answer is a row of
the audit log:

| Row | The tax service said | What follows |
|---|---|---|
| `REGISTRATION_CHECK_REGISTERED` (Info) | the register is registered | a suspicion ends; the term of an offline ordered while it stood is dropped, so the ordinary probe returns the register (one ordered before it runs to its end) |
| `REGISTRATION_CHECK_NOT_REGISTERED` (Warning) | `-13`, not registered | the first: a **suspicion** — one Error row `REGISTRATION_NOT_CONFIRMED` (`REGISTRATION_NOT_CONFIRMED_OVER_STOP` on a register that was stopped or blocked anyway). No node mode is changed, however often and however long the answer repeats |
| `REGISTRATION_CHECK_SAYS_NOTHING` (Info) | no answer, or any other code (`-14` "not this signer's" included) | nothing |

**While the suspicion stands** nothing is sent for the register:

- `ONLINE`: every document is refused `503 NODE_BLOCKED` (the same key later), the automatic Z waits.
- `OFFLINE` (and `GOING_OFFLINE`): the register works as in any offline, the automatic Z too. It does not
  return online: the probe passes it by, `go-online` is refused `REGISTRATION_NOT_CONFIRMED`, exit 65.
- `GOING_ONLINE`: the offline backlog is not delivered; within a minute the register is back `OFFLINE` in
  the same session (`OFFLINE_DRAIN_INTERRUPTED`, `cause` `not_registered`). The same when a document of
  the backlog is itself answered `-13`: it is held as after a lost answer (§3.5), nobody has to rule on
  it, and the service settles it once the tax service knows the register again. One exception: the
  offline session's END is already made — the register waits as it is.
- `STOP_MODE`: the register stays stopped, also when the link drops.

The gateway still asks the tax service about the register (its latest check settles a held document that
was taken). A held document is not sent again, and offline codes are not requested, by the service or by a
person (`request-offline-codes` is refused `REGISTRATION_NOT_CONFIRMED`, exit 75). The status carries
`REGISTRATION_NOT_CONFIRMED` in every node mode, the service asks every 10 minutes, and `reset-stop-mode`,
`resolve-operator-pending`, `resume-delivery` and `retry-delivery` (the same buttons of the page too) are
refused `REGISTRATION_NOT_CONFIRMED`, exit 75, with nothing changed: repeat after the suspicion has ended.

**To ask now**: «Перевірити реєстрацію каси» on the maintenance page, or

```bash
prro admin check-registration --config <path> --fn <FN>
```

| Command prints | Exit | Meaning |
|---|---|---|
| `REGISTERED … mode_after=…` | 0 | registered; `mode_after` — the mode, when the answer changed it, else `unchanged`. `BLOCKED` — the register's latest document was compared with the tax service's, as at a start, and they differ (`TIP_GUARD_STALE_LEDGER`, §1) |
| `NOT_CONFIRMED … confirm_in_secs=…` | 65 | not registered; after this time a person MAY confirm that the register is finished (`deregister`). Asking more often does not shorten it |
| `NO_ANSWER …` | 75 | nothing was concluded; ask later |

**The register is finished** — a person's word only: «Зняти касу з обліку назавжди» on the maintenance
page (the register's number has to be typed), or

```bash
prro admin deregister --config <path> <FN> --i-am-sure
```

It asks the tax service once more and finishes the register only if the answer is "not registered" again.
`DEREGISTERED` is final: no more documents, and what was not delivered never will be (the command names how
many; the Critical row `REGISTER_DEREGISTERED` names each document and who pressed). Refused, nothing
changed:

| Code | Exit | Meaning | Action |
|---|---|---|---|
| `DEREGISTRATION_NOT_SUSPECTED` | 65 | the tax service's last word is not "not registered" | nothing to confirm; `check-registration` asks now |
| `DEREGISTRATION_TOO_EARLY` | 65 | the first such answer is less than an hour old | wait the seconds it names |
| `REGISTER_IS_REGISTERED` | 65 | asked just now, the tax service says the register IS registered | nothing: the suspicion is over |
| `DEREGISTRATION_CHECK_UNAVAILABLE` | 75 | the tax service gave no answer that says | repeat later |

**A register blocked or finished by version 0.2.5.** That version blocked a register at the first such
answer: the first start of this one lets it out (`REGISTRATION_BLOCK_OF_OLDER_VERSION_LIFTED`; over a
document whose delivery is not settled it goes to `STOP_MODE` and the service settles the document,
§3.5), the suspicion itself stays until the tax service answers. A register that version made
`DEREGISTERED` stays so: the mode is final.

---

## 4. Audit event glossary

### 4.1 Tier degradation events (REC-1)

| Event | Severity | Fires when | Operator action |
|---|---|---|---|
| `KVT2_CONFIRM_HOLD` | Warning | Per-tick on transient DPS Hold (any doc) | Monitor; no action needed individually |
| `KVT2_CONFIRM_PROLONGED_HOLD` | Warning | counter >= 10 consecutive holds on single doc | Investigate persistent issue (network / cert / auth) |
| `OFFLINE_DRAIN_FN_STOP_MODE` | **Critical** | counter >= 50 → FN auto-escalates to STOP_MODE | **REQUIRED**: investigate + admin reset |
| `ADMIN_STOP_MODE_RESET` | **Critical** | Operator-invoked Tier 3 manual reset | Recovery initiated — verify next drain tick succeeds |

### 4.2 Forensic / durability events

| Event | Severity | Fires when | Operator action |
|---|---|---|---|
| `TRANSPORT_TRACE_ORPHAN_CLOSED` | Info | Boot scanner closes trace row orphaned by crash (SIGKILL/OOM/power) | Monitor rate; spike → investigate host stability |
| `KVT2_CONFIRM_STRUCTURAL_DRIFT` | Error | StructuralDrift halts FN drain (the tax service names a document that is not ours) | Investigate — possible state-machine breach |
| `OFFLINE_DRAIN_DOC_FAILED` | Warning | A document was not delivered in this drain; its class is in the row | Monitor; see the row that stops the register, if one follows |

### 4.3 Drain orchestrator events

| Event | Severity | Fires when |
|---|---|---|
| `OFFLINE_DRAIN_COMPLETED` | Info | Eligible-arm finalize: all docs ACK'd, session closed |
| `OFFLINE_DRAIN_PARTIAL` | Info | Some docs held; finalize NotEligible per `DocsHeldAtSent`/`DocsHeldAtKvt1`/`DocsErRedriveQueued` reason |
| `OFFLINE_DRAIN_KVT2_ADVANCED` | Info | Per-doc Envelope 1a/1b/1a-replay advance (Sent/Kvt1 → Kvt2) |
| `STAGE_FINALIZE_ACK` | Info | Per-doc Envelope 2 (Kvt2 → Ack terminal) |
| `OFFLINE_DRAIN_INTERRUPTED` | Warning | The tax service cannot be asked in the middle of the drain, its answer is behind (`cause` `answer_behind`, §3.6), or the drain may send nothing yet (`cause` `nothing_may_be_sent`): the register back to `OFFLINE`, where it sells; a `DRAINING` session back to `OPEN` (§3.5) |
| `OFFLINE_DRAIN_INTERRUPT_ENDED` | Info | The tax service answers (or an operator acts, or boot): the classic stop restored over the held document (§3.5) |
| `OFFLINE_DRAIN_SKIPPED_HOLD_RESTS` | Info | A drain tick met an unresolved delivery reservation and sent nothing (only the hold's resolution moves the register on) |
| `OFFLINE_TAIL_RECHAINED` | Warning | The undelivered offline documents were put onto the tax service's real chain tip and signed again before the first of them was sent (§6e). `documents` lists each with the hash PRINTED on the customer's paper (`printed_sha256`) and the one it was delivered with (`new_sha256`): this row is the only place the printed hash is kept — never delete it. No action |
| `OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED` | Warning | The same was needed and could not be done; `code` says why, nothing was changed or sent, the register goes back to selling offline and the next due drain tries again (§6e) |
| `OFFLINE_DRAIN_SKIPPED_TIP_NOT_READ` | Warning | A code request's answer was lost, or the document before the undelivered ones was ruled "not accepted — deliver the rest", and the tax service did not say what its latest check is, or said that it holds none though it took documents of the register before: nothing was sent (a document once sent can never be put onto another tip), the register goes back to selling offline and the next due drain asks again (§6e) |
| `TIP_GUARD_DEFERRED_OWN_REQUEST` | Info | At the start the tax service's latest check is our own code request whose answer was lost, with offline documents issued after it: the register is not blocked, the drain settles it (§6e). No action |
| `TIP_GUARD_DEFERRED_ANSWER_BEHIND` | Warning | At the start the tax service named one of our own OLDER accepted documents, or a code request it granted before our newest document, as its latest check: its answer is behind, the register is not blocked. The recheck of a block («Перевірити в ДПС») told the same neither lifts nor confirms it: press again later. No action |
| `SENT_PROBE_LAST_CHK_BEHIND` | Info | The same answer, one that names our own code request made before it, or "no document of this register" (`answer`), to the question about a document already sent: it stays `SENT` and is asked about again on the next pass (one row per document per run; `asked_by`: `probe`; `drain` — a document of the offline session being delivered, `SENT` or `KVT1`; `sale` — the question right after an online send, of any document). No action |
| `INLINE_CONFIRM_EMPTY_ANSWER` | Warning | Asked about a document it had just taken online, the tax service answered that it holds no document of the register. The document is issued: the program is answered "in progress", the online pass asks again. No action |
| `INLINE_CONFIRM_DRIFT` | Error | The same question answered with a check that is not ours, or with one of ours that cannot be the latest: `expected`, `observed`, `kind`. The document is issued and stays `SENT`; the next online pass asks again and, if the answer is the same, sends it to manual reconciliation. Seen again — support |
| `SENT_DOCUMENT_WAITS_ANSWER_BEHIND` | Warning | The same, 15 minutes after the first such answer about the document: one row per document for good, with the time of that first answer (`first_behind_at`), the document's number, the number the tax service names instead and, for a receipt, `"blocks": "Z_REPORT"` (§3.6) |
| `BOOT_SENT_LAST_CHK_MISMATCH_RM` | Error | Asked about a document already sent, the tax service named one that is not ours (`actual_id_from_dps`; empty — written by an earlier version): the document is in manual reconciliation (§3.7) |
| `SENT_NOT_FOUND_ESCALATED_MANUAL` | Critical | Written by an earlier version only: the same question answered "not found", the document put in manual reconciliation and the register stopped (§3.7) |
| `TIP_GUARD_DEFERRED_EMPTY_ANSWER` | Warning | At the start the tax service said it holds no document of a register it took documents of: the register is not blocked. No action |
| `TIP_GUARD_DEFERRED_UNDECIDED_DOCUMENT` | Warning | At the start its latest check is a document of ours that waits for a person's ruling: the register is not blocked. Settle that document (§3.7) |
| `TAX_SERVICE_NAMES_UNDECIDED_DOCUMENT` | Info | The same answer to the question about another document (`lnd`; `named_document_lnd` — the one it holds): that other document waits as it is. Settle the named one |
| `TAX_SERVICE_NAMES_RULED_OUT_DOCUMENT` | Error | The tax service's latest check is a document a person ruled "not accepted" (`named_document_lnd`): it holds it after all. The document asked about waits; at a start the register is `BLOCKED` with the cause `RULED_OUT_DOCUMENT_TAKEN`. Support |
| `TAX_SERVICE_NAMES_NEVER_OWED_DOCUMENT` | Critical | Its latest check is a document that by our ledger was never sent. Support |
| `TAX_ANSWER_ID_CONTENT_DISAGREE` | Warning | The number and the content of its latest check name different things (`kind`). The content is believed when it is ours; the service goes on. Seen often — support |
| `TAX_SERVICE_REFUSED_QUESTION` | Error | The question about the latest check was refused with a definite code (`code`): nothing is concluded, no document moves. The code says what to do (a register or a key taken off the books) |
| `NOT_ACCEPTED_RULING_UNPROVEN` | Warning | A "not accepted" ruling was stored though the tax service's answer neither proves nor disproves it (`reading`; `code` — it refused the question) (§3.4) |
| `OPERATOR_DOCUMENT_RECHECK_REQUESTED` | Info | «Перевірити в ДПС ще раз» / `recheck-document`: such a document went back to `SENT` to be asked about again; `escalated_by` — the row above it came from, `entrance` — `page` or `cli` (§3.7) |

---

## 5. Backoff scheduling (REC-2)

After any Hold outcome on FN-A, per-FN backoff schedules next drain tick:

| consecutive_holds | next_tick_delay |
|---|---|
| 1 | 60s |
| 2 | 2min |
| 3 | 4min |
| 4 | 8min |
| 5 | 16min |
| ≥ 6 | 30min (cap) |

**Per-FN isolation**: Backoff on FN-A не torcha FN-B.  Healthy FNs continue normal drain cadence.

**Reset triggers**: Any non-Hold advance (Acked / StructuralDrift halt) immediately clears counter → next tick eligible immediately. An interrupted drain (§3.5) does NOT clear it: the return-online probe leaves an `OFFLINE` register alone while its drain is not due, so after the link is back the register leaves `OFFLINE` within one back-off window (at most 30 min, plus one probe interval) and sells offline meanwhile. A drain tick that finds the register not `GOING_ONLINE` ran no drain: it neither clears nor grows the counter.

**The way back is one pass**: when the return-online probe moves a register to `GOING_ONLINE`, the service drains it at once, in the same pass — the register does not wait there for the next drain tick. Sales are refused `NODE_GOING_ONLINE` only while the drain itself is delivering; after it the register is `ONLINE`, or `OFFLINE` and selling again if the drain was interrupted (§3.5).

**30min cap rationale**: aligns з 36h offline cap window (cert.NotAfter-2160min) — ~72 retries fit, sufficient coverage without operator alert spam.

---

## 6. Pre-pilot checklist

- [ ] `prro doctor --config <path>` passes all checks
- [ ] `prro migrate --config <path>` applied (all migrations through 019)
- [ ] Live DPS smoke cycle re-run: SHIFT_OPEN → SELL → Z_REPORT on test DPS (post-hardening)
- [ ] Dashboards configured для 8 audit events listed above
- [ ] Operator on-call rotation knows admin reset-stop-mode procedure
- [ ] CI infrastructure repaired (TD-1 — see findings doc)
- [ ] **W2 PII access-control gate** (NON-OPTIONAL for any non-single-operator deployment) — exactly ONE option chosen and documented in the deployment runbook:
    - [ ] Grafana RBAC restricts panels §4.9 / §4.10 / §4.12 / §4.13 of the W12 dashboard spec to a compliance/security folder; user list audited; OR
    - [ ] `audit_log_public` SQL view created that redacts `operator_id` (salted hash) and `key_path` (basename strip); Grafana datasource points at the view only (raw `audit_log` NOT exposed); OR
    - [ ] Deployment marked single-operator self-hosted in writing (the operator who registers cashiers IS the dashboard reader; PII exposure to that operator is acceptable since they registered the data).  This option pre-approved for pilot per `feedback_autonomous_isolated_env`; production multi-tenant deployment MUST pick option (a) or (b).
- [ ] W2 audit-event semantics smoke executed (one success + one duplicate-FN failure; verify §4.12 shows 1 success row, §4.13 shows 1 failure row — see dashboard spec §10 item 8).

---

## 6a. W2 add-operator (cashier EDS-key registration)

`prro admin add-operator` registers a cashier (operator) by binding their EDS key file to a fiscal_number. The row lands in the **secure** SQLite database (`var/secure.db` per `[database].secure_db_path` config; hard-isolated from the main ledger per HIGH-AUDIT-01 — separate file, chmod 0o600, separate migration directory `migrations_secure/`).

### Syntax

```bash
prro admin add-operator \
    --config /etc/prro/config.toml \
    --inn 3456789012 \
    --name "Cashier Iryna" \
    --key-path /var/keys/cashier-iryna.dat \
    --fn 4000000001
```

### Several operators on one register (since secure migration 022)

A register takes any number of operators, each with their own key.

- The **first** operator registered on a register is its **primary**. The primary's key signs everything no cashier is named for: recovery after a restart, the offline drain, the automatic shift close.
- Every later `add-operator` for the same `--fn` adds an **additional** operator.
- The same cashier (`--inn`) twice on one register is refused (exit 64, `DuplicateActiveCashier`). The same cashier on another register is fine.
- **The POS sends the cashier's INN** in `cashier_id`, and the request is signed with **that operator's key**. A `cashier_id` that is not an operator of the register is refused `422 CASHIER_NOT_REGISTERED` ("no such cashier") — on a register with one operator exactly as on one with several. An operator whose key failed to load at start is refused `422 CASHIER_KEY_UNAVAILABLE`. Nothing is fiscalized in either case.
- If the **primary's** key fails to load, the register has no binding at all (`OPERATOR_KEY_LOAD_FAILED`, then `OPERATOR_NOT_REGISTERED`) — an additional operator is never promoted automatically.
- **There is no local role.** Whether an operator is a cashier or a senior cashier is fixed when the register's form 5-ПРРО is filed; the tax service reports it per operator, and the gateway will read it from there (next slice). There may be several senior cashiers.
- **There is no operator without a key.** `add-operator` opens the key with the same loader the service uses at start, before it writes anything. A missing file, a wrong password or a container without a signing certificate is refused (`the key cannot be opened (FileNotFound | WrongPassword | Other)`, exit 64), and so is a certificate that has already expired; nothing is registered. On success the command prints the certificate's end date. (A key file that is removed or replaced AFTER registration is still caught at start: `OPERATOR_KEY_LOAD_FAILED`.)
- The running service re-reads the operators by itself within seconds. A renewed key: `renew-operator-key`; removing an operator: `remove-operator` — see below.

### Password input

Two modes, autodetected from `stdin`:

- **TTY** (interactive operator at a terminal): password prompted twice. Mismatch → exit 64 (`EX_USAGE`) with `PasswordMismatch` error. Empty input → exit 64 with `EmptyPassword`.
- **Non-TTY** (CI / scripted): single line read from stdin. Empty → exit 64.

The plaintext password lives only in the CLI process memory; it is obfuscated via the WebCheck-symmetric `Coding` helper (NOT cryptography — see `rust/prro/src/runtime/coding.rs` doc-block for the threat model) and stored as the `key_pass_enc` BLOB. **The audit row `ADMIN_OPERATOR_REGISTERED` carries `operator_id`, `name`, `key_path` only — never the password or the encoded BLOB.**

### Pre-INSERT validation

The CLI performs the cross-DB foreign-key check that SQLite cannot enforce structurally (foreign keys do not span database files):

- `--fn` must exist in `fiscal_number_config` (main DB). Missing → exit 64 with `FiscalNumberNotInConfig`. Prevents orphan rows that would only surface at boot via `OPERATOR_ORPHAN_FN` Critical audit.
- `--inn`, `--name`, `--key-path`, `--fn` must be non-empty/non-whitespace. Empty → exit 64 with `EmptyArgument(<which>)`.
- The partial unique index `operators_active_op_fn_uidx` (migration 022) rejects registering the **same** cashier twice on one FN; a different cashier is an additional operator. Mapped to `DuplicateActiveCashier` exit 64. A new key for the same cashier: `renew-operator-key` (below).

### Recovery scenarios

| Symptom at boot | Audit signal | Operator action |
|---|---|---|
| Handler returns 503 with `error_code = OPERATOR_NOT_REGISTERED` | `OPERATOR_NOT_REGISTERED` Info on the FN | Run `add-operator` for that FN |
| Boot log shows `OPERATOR_ORPHAN_FN` Critical | Audit payload carries `operator_id` + `key_path` | Either add the missing FN to `fiscal_number_config` OR `DELETE FROM operators WHERE id = <id>` and re-register with correct FN |
| Boot log shows `OPERATOR_KEY_LOAD_FAILED` reason=FileNotFound | Critical audit + FN absent from registry | Verify `key_path` exists on disk (`set-operator-key-path` if it moved); a new key: `renew-operator-key` |
| Boot log shows `OPERATOR_KEY_LOAD_FAILED` reason=WrongPassword | Critical | Stage the key again with the right password: `renew-operator-key` (or `remove-operator` + `add-operator`) |
| `ADMIN_OPERATOR_REGISTRATION_ATTEMPTED` audit row with **no matching `_REGISTERED` or `_FAILED` within 5 min** for the same FN+operator_id (dashboard panel §4.14) | Info → Action | Process crashed between the audit append and the secure-DB INSERT (or the post-INSERT REGISTERED audit append failed — audit-of-audit case from R4-3). Reconciliation: (1) `sudo -u prro sqlite3 var/secure.db "SELECT id, operator_id, is_active, created_at FROM operators WHERE fiscal_number = '<FN>'"`; (2) if a matching active row exists → cashier IS registered (post-INSERT audit append failed); emit a back-fill audit manually: `sudo -u prro sqlite3 var/prro.db "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, event_payload_json) VALUES ('operator', '<FN>', 'ADMIN_OPERATOR_REGISTERED', 'INFO', json('{\"backfilled_from\": \"orphan_ATTEMPTED\"}'))"`; (3) if NO matching active row → process crashed pre-INSERT; re-run `prro admin add-operator` to retry; the orphan ATTEMPTED is forensic noise only. |

### Renewing a cashier's key, removing a cashier

No hand-written SQL any more. Both commands (and the admin page "Касири та ключі", `/kasa/<FN>/kasyr`, which runs the same functions) work beside the running service, without a restart.

**Renewed key** (same person, new certificate) — the owner first registers the new key at the tax service (form 5-ПРРО); the gateway does not do it and does not check it.

```
prro admin renew-operator-key --config <cfg> --fn <FN> --inn <cashier INN> --key-path <new key file>
```

- The key is opened with the service's loader (password as for `add-operator`), must be valid now and issued to the **same person**: the certificate subject's `serialNumber=TINUA-<number>` must equal `--inn`. Another person's key, a certificate without the tax number, or the key he already has is refused (exit 64), nothing stored.
- It is stored as his **next** key and becomes his key when he has **no open shift of his own** on the register (DPS refuses `-2` if a shift is continued with another key): at once if he has none (with the service stopped the command switches itself; beside the service the service switches within seconds), otherwise right after that shift is closed, at the latest at his next shift open. The old row is kept inactive.
- Output: `ADMIN_OPERATOR_NEXT_KEY_STAGED OK fiscal_number=… valid_to=… switched=yes|after-shift-close|by-service|failed:<why>`. Audit: `ADMIN_OPERATOR_NEXT_KEY_STAGED`, then `CASHIER_KEY_SWITCHED`.
- If the staged key cannot be opened when the switch is due (file gone, certificate expired meanwhile): nothing is switched, the old key keeps working, `CASHIER_KEY_SWITCH_FAILED` (Critical) and a red note on the cashier page say why. Stage a good key again.
- A `SHIFT_OPEN` arriving in the few seconds between the switch and the service taking the new key is refused `422 CASHIER_KEY_CHANGING` before anything is minted — repeat it.

**Change the primary cashier**

```
prro admin set-primary-operator --config <cfg> --fn <FN> --inn <cashier INN>   # --cancel: cancel a staged change
```

The primary's key signs what no cashier is named for (boot recovery, the offline drain, the probes, the automatic Z, the offline-code request, the roles refresh) and the register identity of every request. With no open shift the change is made at once (beside the running service: the service makes it within seconds); with a shift open it is STAGED and applied when that shift is closed (the page shows "стане основним після закриття зміни" and can cancel it). Refused: unknown register, a cashier not active there, the cashier who is primary already. Audit: `ADMIN_PRIMARY_OPERATOR_STAGED`, `PRIMARY_OPERATOR_CHANGED`, `ADMIN_PRIMARY_OPERATOR_STAGE_CANCELLED`.

**Remove a cashier**

```
prro admin remove-operator --config <cfg> --fn <FN> --inn <cashier INN>
```

- Refused (exit 64, nothing changed) while he has a shift open that he opened on the register (close it with Z first), and for the register's **last** cashier (add another first).
- Removing the **primary** makes the earliest-added remaining cashier the primary (printed as `new_primary=`). Audit: `ADMIN_OPERATOR_REMOVED`.
- His row stays (inactive); the service unloads his key within seconds (if another cashier's shift is open, after it is closed). He can no longer open a shift; his requests get `422 CASHIER_NOT_REGISTERED`.
- Beside a running service the command cannot take the register's write lease: a shift open he starts in the same instant may slip in before the row is deactivated. Run it when he is not working, or use the admin page (which takes the lease).

Historical rows (`is_active = 0`) accumulate intentionally for forensic continuity — they are NOT pruned automatically. Periodic ops cleanup (annual) may `DELETE` rows older than the legal retention window.

### add-operator for a calling program: `--dry-run`, `--if-absent`, `--test-register-only`, `--outcome-codes`

**The rule (owner's ruling 2026-12-15).** A migration from another cash-register program — WebCheck today, Checkbox or any other tomorrow — is a **separate tool** that reads that program's data and calls `prro admin add-operator` once per cashier, the key password on its standard input. **The gateway core does not read other programs' data**: no other program's tables, files, password forms or settings in `rust/prro`. What such a tool needs from the gateway is generic and useful on its own:

```
prro admin add-operator --config <cfg> --fn <FN> --inn <INN> --name <name> --key-path <key file> \
    [--dry-run] [--if-absent] [--test-register-only] [--outcome-codes]      # password on stdin
```

- `--dry-run` — every check the registration makes (the register, the key file there, opens with the password, valid now, issued to this cashier, the cashier on the register already), **nothing written** (no operator row, no audit row, no certificate saved) and **no CA asked**: a key that carries no certificate is reported as `WOULD_REGISTER certificate=from-ca`, its validity and holder are checked by the real run once the certificate is fetched.
- `--if-absent` — a cashier already on the register **with this key** is left as is and that is a success (a re-run changes nothing); with **another** key he is left as is and refused. Without it a cashier already on the register is refused whatever his key (as before).
- `--test-register-only` — refused unless `--fn` is a TEST register.
- `--outcome-codes` — the **first line on stdout** is `ADD_OPERATOR_OUTCOME <TOKEN> [field=value ...]` (fields: `valid_to=YYYY-MM-DD`, `certificate=fetched|from-ca`, `reason=<loader tag>`, `holder_last4=NNNN`, `service=running`; never a password, a path, a name or a full tax number — a log the binary writes to stdout under `RUST_LOG` may come before it, so a caller takes the first line with that prefix), and the exit code is the outcome's own:

| Token | Exit | Meaning |
|---|---|---|
| `REGISTERED` | 0 | registered |
| `WOULD_REGISTER` | 0 | dry run: every check passed |
| `ALREADY_SAME_KEY` | 0 | `--if-absent`: on the register already with this key — left as is |
| `INVALID_INPUT` | 64 | an empty argument or password |
| `FAILED` | 70 | anything else (config, databases, password input) — the stderr text says what |
| `ALREADY_REGISTERED` | 80 | on the register already — refused (without `--if-absent`; with it only in a dry run whose key carries no certificate) |
| `ALREADY_OTHER_KEY` | 81 | `--if-absent`: on the register already with another key — left as is |
| `KEY_FILE_MISSING` | 82 | the key file is not there |
| `KEY_DOES_NOT_OPEN` | 83 | wrong password / not a key container / no signing certificate |
| `CERTIFICATE_EXPIRED` | 84 | the key opens, its certificate has expired |
| `KEY_OF_ANOTHER_PERSON` | 85 | the certificate is issued to another tax number (`OPERATOR_KEY_OF_ANOTHER_PERSON`) |
| `NO_CERTIFICATE` | 86 | the key carries no certificate and it could not be fetched from the CA |
| `REGISTER_UNKNOWN` | 87 | `--fn` is not on this gateway |
| `REGISTER_NOT_TEST` | 88 | `--test-register-only` and `--fn` is a production register |

Without `--outcome-codes` the new flags keep the plain command's output and exit codes (0 / 64 / 66 / 74). With none of the four flags `add-operator` is exactly the command above. The person at the console reads the same words as before on stderr; a calling program reads only the token line and the code and relays neither the stderr text nor the key path.

### Importing the cashiers of a WebCheck register (parallel run, migration)

On the parallel run and at migration the gateway works with the **same** cashier keys and passwords as the shop's WebCheck (operator decision 2026-12-15). That is the separate tool **`prro-webcheck-import.exe`** (`windows/webcheck-import`, in the rehearsal kit beside `prro.exe`), run on the shop's PC for each register that is moved (only the registers named — never "all of them"):

```
prro-webcheck-import --gateway <prro.exe> --config <cfg> --fn <gateway register> \
    --webcheck-dir "<My Documents>\WebCheck" --webcheck-fn <register number in WebCheck> \
    [--only-inn <tax number> ...] [--dry-run]
```

It reads ONE file, `<webcheck-dir>\DB\<webcheck-fn>.db`, read-only and immutable, ONE statement on `OPERATORS` (never another table, another register's database, `Keys`, `Lic`, `Backup`, WebCheck's settings, never the folder listing); undoes WebCheck's password obfuscation in memory; skips `R<tax number>` deferred-key rows with a one-line note; and hands each cashier to `prro admin add-operator --if-absent --outcome-codes` (`--test-register-only` when the WebCheck register is another number: a production register's cashiers come only from the same register), the password on its stdin. **A WebCheck register in TEST mode works with `DB\<fn>_TS.db`, not `DB\<fn>.db`**: the tool does not read `_TS`; a cashier whose stored password is EMPTY is reported as such, with that hint. It prints one line per cashier (`imported` / `would import` / `already` / `skipped` / `left out`, the name, the last 4 digits of the tax number, the reason) and the counts — never a password or a key path. Exit 0 when at least one cashier is (or, dry, would be) on the register, 65 when nobody could be imported, 64 / 65 / 66 refusals, 69 the gateway program could not be asked. Details: `windows/webcheck-import/README.md`. Audit: `add-operator`'s own rows per registered cashier (there is no summary row of an import any more).

### Secure DB directory permissions (HIGH-AUDIT-01 supplemental)

`chmod 0o600` on `secure.db` + `secure.db-wal` + `secure.db-shm` prevents reading the cashier-key obfuscated BLOB by other local users.  **However**, write permissions on the *containing directory* allow any user with directory write access to **delete, rename, or truncate** the file regardless of its mode.  This is a Unix filesystem semantic, not a chmod bug.

**Operational mandate**: the directory containing `secure_db_path` MUST be:

- owned by the `prro` service user;
- mode `0o700` (recommended) or `0o750` (acceptable if the service group also needs the secure DB visible for backup tooling);
- NOT inside `/tmp`, `/var/tmp`, or any other world-writable location.

Recommended path: `/var/lib/prro/secure/secure.db` with `/var/lib/prro/secure/` at `0o700 prro:prro`.

`prro admin doctor` (W2 follow-up) MAY warn (not fail) when the parent directory mode is broader than `0o755`; for now the discipline is operator-enforced via this runbook.

### W2 manual rollback (LOW-PR90-02)

If migration 020 must be reverted (e.g., schema change in a follow-up makes the existing data incompatible):

All `sqlite3` invocations below must run **as the `prro` service user** (via `sudo -u prro`); the secure DB is `chmod 0o600 prro:prro` per HIGH-AUDIT-01 and refuses access from other accounts.

1. Stop `prro` (every connection holding the secure pool must close).
2. `sudo -u prro sqlite3 var/secure.db "DELETE FROM _sqlx_migrations WHERE version = 20"`
3. `sudo -u prro sqlite3 var/secure.db "DROP TABLE operators"` (and `DROP INDEX operators_active_fn_uidx`, `DROP INDEX operators_fiscal_number_idx` if present in earlier checksum revisions).
4. Re-deploy with the corrected `migrations_secure/020*.sql` file (or revert the binary to a version that does not require the migration).
5. Restart `prro` — `sqlx::migrate!` re-applies the corrected file and records a fresh checksum.

`prro_gate.db` is **not touched** by this procedure — the main ledger remains intact through the rollback. This is the design payoff of the HIGH-AUDIT-01 split: rollback blast radius is contained to the secure DB.

---

## 6c. RS-1 runtime supervisor deployment (`supervisor.enabled = true`)

The runtime supervisor (`prro serve` with `[supervisor] enabled = true`) drives boot reconciliation + the offline-backlog drain loop + the return-online probe loop. It ships **gated off by default** (`enabled = false` → the binary boots and idles, M1 behaviour). Before flipping it on for the pilot, the process must run under a **process supervisor with a restart policy**:

- **systemd:** `Restart=on-failure` (and `TimeoutStopSec` GREATER than `supervisor.shutdown_grace_seconds`).
- **docker / compose:** `restart: on-failure` (and `stop_grace_period` greater than `supervisor.shutdown_grace_seconds`).

**Why `Restart=on-failure` is mandatory (F1):** a panic in a drain/probe tick loop is an *invariant bug*, not an operational error (wire/DB failures are caught and logged inside the tick). When a loop dies, the supervisor emits a CRITICAL `SUPERVISOR_LOOP_DIED` audit (best-effort — see below), winds down the sibling loop, and **exits non-zero** so the process supervisor re-launches. A fresh boot re-runs reconciliation and the W9b drain (both crash-safe), so no offline receipt is lost. The design is **fail-stop, not silent-degrade**: a dead loop takes the whole `prro serve` process down. So WITHOUT a restart policy the gateway **exits and stays down until an operator restarts it** — fiscal traffic halts entirely (loud, not a silent dead loop), which is why the restart policy is mandatory before enabling the supervisor.

The `SUPERVISOR_LOOP_DIED` audit is **best-effort**: if the failure is itself a DB problem, the audit insert can also fail, in which case the panic is recorded via `tracing` only (the non-zero exit + the OS supervisor's restart log remain the durable signal).

**Why `TimeoutStopSec` / `stop_grace_period` must exceed `shutdown_grace_seconds`:** on SIGTERM the supervisor flips a shutdown watch and joins all tasks within `shutdown_grace_seconds` (default 30s — aligned with the default DPS request timeout so an in-flight drain call finishes within grace; clamp `[1, 80]`). If the orchestrator's stop timeout is shorter, it SIGKILLs mid-join. A SIGKILL is *safe* (the per-doc drain is crash-equivalent and re-drained next boot) but non-graceful; sizing the stop timeout above the grace lets the clean path run.

### New audit event

| Event | Severity | Meaning |
|-------|----------|---------|
| `SUPERVISOR_LOOP_DIED` | Critical | A supervised task (drain/probe tick loop, or — RS-2 — an ingress server) exited BEFORE the shutdown flip. Payload: `{ loop, expected, panicked, detail }` where `expected` is the task's terminal policy (`RunsUntilShutdown` / `GracefulOkAfterShutdown`), `panicked` is true only for a genuine panic, and `detail` carries the cause (a panic message OR a real task error such as an axum `serve()` failure). The supervisor then exits non-zero for an orchestrator restart. Investigate the `detail` — it is an invariant bug, not a routine failure. |

---

## 6d. Local admin page (`[admin_ui] enabled = true`)

A read-only web page served by `prro serve` itself (the supervisor must be enabled). Open
`http://127.0.0.1:<port>/` (the port of `admin_ui.listen`) in a browser **on the shop PC**.

- **Loopback only.** `admin_ui.listen` must be `127.0.0.1:<port>` or `[::1]:<port>`; any other
  address, a hostname, or a port already in use refuses the start (like an ingress listener).
  The page answers only to `Host: 127.0.0.1:<port>` / `localhost:<port>` (DNS-rebinding defence).
- **PIN.** Factory admin PIN **2101**. Until it is changed every page shows
  «змініть PIN за замовчуванням» with a change form (and the overview stops auto-refreshing so the
  form is not wiped). PIN = 4–12 digits, not 2101. Stored only as a salted PBKDF2-HMAC-SHA256 hash
  in the secure DB (`ui_credentials`, secure migration 043). 5 wrong entries → 5 minutes lock.
  Forgotten PIN: stop the service and delete the row
  (`DELETE FROM ui_credentials WHERE role='admin'` in the secure DB) — the factory PIN is back.
- **Session.** Ends after 15 idle minutes, at sign-out, at a PIN change, and at a service restart.
- **Pages.** Каси (overview, refresh 15 s) · Каса <FN> (cashiers, documents the tax service did
  not accept with their items, the register's journal, 50 per page) · Змінити PIN.
- Never shown: key passwords, key files, key file paths.

| Event (`entity_type = admin_ui`) | Severity | Meaning |
|-------|----------|---------|
| `ADMIN_UI_LOGIN_OK` | Info | Signed in. |
| `ADMIN_UI_LOGIN_FAILED` | Warning | Wrong PIN (`reason: wrong_pin`, `failed_attempts`) or an entry while locked (`reason: locked`); `purpose` = `login` / `pin_change`. Never the PIN. |
| `ADMIN_UI_LOCKED` | Warning | The 5th wrong entry: locked until `locked_until`. |
| `ADMIN_UI_PIN_CHANGED` | Info | The admin PIN was changed. |
| `ADMIN_UI_CONSOLE_COMMAND` | Info | One cash-console command (`command`, `cashier_id`, `idempotency_key`, `repeated_form`, `outcome` = `OK` or the refusal code, `document_id`). Actor `admin_ui`. |

### 6d.1 Cash console («Каса-консоль», `/kasa/<FN>/konsol`)

For when the point-of-sale program (1C) hangs: open a shift, a sale by hand (name, code, price,
quantity, tax group, optional УКТЗЕД and excise stamps — judged by the ingress's rules, §6d.4), a return by the
sale's fiscal number (or offline code), service cash in / out, X and Z. No printing — the page
shows the issued document's own numbers (local number, fiscal number or offline code, total).

- **Same path as 1C.** Each form builds the command 1C sends and hands it to the same ingress
  core and write path, with the register's REST listener's `driver_id` (a register without a
  `rest_http` listener has no console). Idempotency, "who may sell / close / move service cash",
  offline work and offline codes are the write path's own rules.
- **One document per form.** A form carries its own key; sending it twice (double click, browser
  resubmit) shows the document already issued and issues nothing.
- **Cash received.** «Отримано готівкою» on the sale form: what the customer handed over when
  paying in cash. Empty — the cash leg is the sum to pay (the total, rounded as §6d.7 says), no
  change; filled — the leg is that amount and the write path gives the change, shown as «Решта» on
  the result (and on the document page beside the cash leg). Less than the sum to pay is refused by
  the page. Ignored for a non-cash form.
- **Barcode.** «Штрихкод» on each sale line (optional): sent as typed (trimmed) as the item's
  barcode — the receipt prints it as «ШК …», the document page shows it beside the UKTZED code,
  «Нещодавні товари» lists it. The page checks nothing in it (the write path has no rule for it
  either). A return carries the sale line's barcode.
- **Cashier PIN.** Every command names a cashier and needs THAT cashier's PIN (factory **2101**,
  one PIN per cashier on every register; changed on the console page; 5 wrong → 5 minutes lock;
  stored like the admin PIN: `ui_credentials`, role `cashier`, subject = the cashier's id).
  Forgotten: stop the service, `DELETE FROM ui_credentials WHERE role='cashier' AND
  subject_id='<id>'` in the secure DB. Wrong-PIN entries are `ADMIN_UI_LOGIN_FAILED` with
  `role: cashier`, `purpose: console`.

### 6d.2 Scheduled Z per register

A register may close its shift every day at a time (Kyiv), in addition to the mandatory Z 24 h
after opening (which always stays). Set it on the register's «Налаштування» page («Z-звіт за
розкладом») or:

```bash
prro admin set-scheduled-z --config <cfg> --fn <FN> --at 22:00   # every day at 22:00 Kyiv
prro admin set-scheduled-z --config <cfg> --fn <FN> --off        # no scheduled Z (keeps the time)
```

Stored in the main DB (`scheduled_z`, migration 044); runs beside a serving gateway and takes
effect at the next automatic-Z tick (`[supervisor] auto_z_interval_seconds`, default 300 s — the Z
comes within one tick after the time). It fires only when the time has come **since the shift
was opened** (a shift opened at 23:00 with a 22:00 schedule closes the next day at 22:00), through
the same automatic Z as the 24 h rule (same document, signed as the shift's owner).

| Event | Severity | Meaning |
|-------|----------|---------|
| `ADMIN_FN_SCHEDULED_Z_SET` | Info | The schedule changed (`enabled`, `at`, `previous`); actor `admin_ui` from the page. |
| `AUTO_Z_SCHEDULED_DUE` | Info | The schedule's time came for an open shift; the Z is being issued (once per shift). |
| `AUTO_Z_SCHEDULED_CLOSED` | Info | The scheduled Z closed the shift. |
| `AUTO_Z_SCHEDULED_ESCALATED` | Critical | The scheduled Z did not go through — handled by the Z failure routes (retry / manual reconciliation), as for the 24 h Z. |
| `AUTO_Z_ATTEMPTS_EXHAUSTED` | Critical | Five attempts at the shift's automatic Z ended without one (refused by the tax service, or failed here); once per shift. The gateway makes no more by itself: close the shift by hand. |

While the register is not serving (`GOING_ONLINE`, `STOP_MODE`, `BLOCKED`, `CRYPTO_DEGRADED`) the
automatic Z waits and spends no attempt: the first tick after the register is back issues it. A new
attempt is made only when the last one can no longer produce a Z (no document, or one refused,
aborted, cancelled or ruled out); a Z that is held or waits for a person's ruling gets none.

**A Z over a receipt whose outcome is not known yet** (operator decisions 2026-12-25 and 2026-12-27).
As a rule the Z waits for every receipt of its shift (`Z_QUIESCENCE_PENDING`). It does not wait when
all it would wait for is:

- on an `OFFLINE` register, at any age of the shift: receipts issued ONLINE which the tax service
  answered with a number and has not confirmed, and THE receipt the register sells offline over —
  one whose answer was lost, or an offline one whose delivery was interrupted
  (`DELIVERY_HELD_SELLING_OFFLINE` in the status);
- on an `ONLINE` register, only once the shift is over 24 h (whatever `enforce_shift_24h` says): the
  numbered ones alone.

Offline their outcome cannot be known until the link is back, and closing the shift in time matters
more. The Z — automatic, or asked for by the till, the console or 1C — is issued offline or sent, as
the register works now, its totals include those receipts, the caller gets the ordinary answer, and
the journal gets one row:

| Event | Severity | Meaning |
|-------|----------|---------|
| `Z_OVER_UNCONFIRMED_DOCUMENT` | Warning | The Z was issued over receipts not confirmed yet: `z_document_id` and per receipt `document_id`, `state`, `lnd`, `server_fiscal_no` (`null` for one with no answer) and `kind`: `NUMBERED`, `HELD_ONLINE`, `HELD_OFFLINE`. |

Nothing to do: once the tax service answers again the service settles the receipts by itself, a held
one before the Z is delivered. Anything else the shift waits for holds the Z as always — a receipt on
its way, a held one that waits for a person, one in manual reconciliation (§3.7) — and so does a
register on its way between the two modes or stopped (`GOING_OFFLINE`, `GOING_ONLINE`, `STOP_MODE`).

*If a held receipt is then ruled "not accepted"*, the Z and the next shift's opening cash stay as they
were: both count it. The ruling's CRITICAL `OPERATOR_COMPLETION` row names the Z and the sum
(`z_carries_ruled_out`, §3.5) — give it to the accountant. On a register whose cash is carried
(`carry`): if that sale is rung again after the next shift was opened, its cash is counted twice —
take it out of the register's figure by a service withdrawal of the same sum; if the ruling came
before the Z was delivered and no next shift was open, the next shift opens without that cash, and
ringing the sale again puts it right.

*A held OFFLINE receipt refused by the tax service after the next shift was opened*: remove the cause and
press «Передати ще раз»; if the tax service will not take it, «Не прийнято ДПС — решту передати» gives up
that receipt alone (§3.5, "Beside a shift closed offline"). "Cancel the rest" is refused there.

*If the tax service then does not confirm such a receipt* (it goes to manual reconciliation, §3.7), the
Z stays as it was signed and delivered, with the receipt in it. What a person sees until it is settled:
the admin page's ledger works the shift's turnover out from the documents, without that receipt, so it
is lower than the signed Z by its sum. «Перевірити в ДПС ще раз» (§3.7) puts it right: once the
receipt is confirmed the two agree again.

*The drawer* matters only on a register whose cash is carried between shifts (`carry`, §6d.3). The
closing drawer is worked out once, when the tax service has taken the Z (an offline one: when it has
been delivered):

- the receipt was still in the totals then (the usual order): the next shift opens with its cash,
  whatever becomes of the receipt later;
- the receipt had already gone to manual reconciliation (a service start during the outage asked about
  it): the next shift opens WITHOUT its cash, although the money is in the drawer, and the later
  confirmation does not change an opening already taken. Bring the register's figure to the money by a
  service deposit of that cash in the new shift.

### 6d.3 Cash in the drawer across shifts per register

What a new shift opens with (operator decision 2026-12-14): `reset` — 0, like WebCheck (the
default, also for every existing register: the X / Z «готівка у сейфі» and the cash-out limits of a
return, a service withdrawal and a card cash-out count only the shift's own cash; the morning float
is a service deposit), or `carry` — the previous shift's closing drawer (the behaviour before).
Set it on the register's «Налаштування» page («Залишок готівки між змінами») or:

```bash
prro admin set-cash-carry --config <cfg> --fn <FN> --mode reset   # a new shift opens with 0
prro admin set-cash-carry --config <cfg> --fn <FN> --mode carry   # it opens with the previous closing drawer
```

Stored in the main DB (`cash_carry_settings`, migration 052; no row = reset); runs beside a serving
gateway and applies from the **next shift open** — a shift already open keeps the opening it got
(each shift records its mode, `shifts.opening_cash_mode`). The closing drawer is stored on every
close in both modes.

| Event | Severity | Meaning |
|-------|----------|---------|
| `ADMIN_FN_CASH_CARRY_SET` | Info | The mode changed (`mode`, `previous`, `previous_set` — `false` when the previous mode was the default); actor `admin_ui` from the page. |

### 6d.4 Sale of excisable goods per register

Law of Ukraine № 3817-IX: the Unified register of licensees lists the fiscal numbers of the
registers a licence covers (art. 34), and from 1 January 2027 a sale of excisable goods through a
register that is not in that register is fined 200 % of the goods, at least 85 minimum wages
(art. 73 part 2 point 23). Some excisable goods need no licence at retail (wine without added
spirit) but still sit on an excise tax group. A register therefore carries the operator's
permission "sale of excisable goods is allowed" (operator decision 2026-12-16) — **turn it on only
when the register's fiscal number is entered in the licence, or when the shop sells only excisable
goods that need none**. Set it on the register's «Налаштування» page («Продаж підакцизних товарів
дозволено») or:

```bash
prro admin set-excise-sale --config <cfg> --fn <FN> --allowed yes   # in the licence, or goods that need none
prro admin set-excise-sale --config <cfg> --fn <FN> --allowed no    # not allowed (the default)
prro admin set-excise-sale --config <cfg> --fn <FN> --whole-bottles yes   # a shop selling by the piece
prro admin set-excise-sale --config <cfg> --fn <FN> --whole-bottles no    # by volume / by the portion (the default)
```

At least one of `--allowed` / `--whole-bottles` is needed; the one not given keeps its stored
value. The page («Продаж лише цілими пляшками (сувора перевірка акцизних марок)») writes the same.

Stored in the main DB (`excise_sale_settings`, migration 054; no row = not allowed); runs beside a
serving gateway and applies to the next request. A tax group is an excise group when its levy rate
(`DTPR`) is above zero and is not the 7.5 % pension-fund charge — the groups whose receipts print an
`АКЦ.ПОД.` row (default table: `ГА`, `ГБ`; `ДА` is the pension-fund charge, `ДБ` is refused). Then,
before anything is minted:

- a **sale** with a line in an excise group on a register not allowed to sell excisable goods is
  refused `EXCISE_SALE_NOT_ALLOWED` (422); a return is not (the fine is for selling);
- a line in an excise group without its УКТ ЗЕД code (`uktzed`) is refused `EXCISE_UKTZED_REQUIRED`
  (422), on a sale and on a return;
- excise stamps (`excise_stamps`), every line that carries any, a sale or a return, whatever its
  group: on every register a stamp is exactly **4 Latin capital letters and 6 digits** as given
  (`ABCD123456` — the paper stamp's series and number; lower case, Cyrillic look-alikes, spaces
  inside or around and any other length are refused, nothing is corrected; the tax service does
  not check the shape, so the gateway is the only guard) — `EXCISE_STAMP_INVALID`, and is given
  **once per receipt** — not twice in a line, not in two lines (a stamp is scanned once: in a
  restaurant with the first portion poured from the bottle, later portions go without one) —
  `EXCISE_STAMP_REPEATED`. The electronic stamp announced for 2027 will need its shape added when
  published. The count of stamps is asked only on a register that sells **by whole bottles only**
  — a SHOP that sells by the PIECE (the quantity is bottles): then a line with stamps has a whole
  quantity and as many stamps as units, a fractional quantity with stamps is refused
  (`EXCISE_STAMP_COUNT_MISMATCH`). A venue that sells by VOLUME (a restaurant: the quantity is
  litres) leaves it off: the number of bottles cannot be told from the quantity there (two 0.5 l
  bottles are one line of 1.0 with two stamps). A line without a stamp is not judged in any mode
  (a portion from an opened bottle; beer has none). The cash console obeys the same rules. Stamps
  of documents already issued are not judged again (printing and stored documents take any
  stamp).

The order on one receipt: `TAX_GROUP_NOT_ALLOWED` → `EXCISE_SALE_NOT_ALLOWED` →
`EXCISE_UKTZED_REQUIRED` → `EXCISE_STAMP_INVALID` → `EXCISE_STAMP_REPEATED` →
`EXCISE_STAMP_COUNT_MISMATCH`.

A request already accepted is not judged again: its retry (same idempotency key) is answered from
the inbox, and its re-issue offline after a send that never left carries on, whatever the setting
says now.

| Event | Severity | Meaning |
|-------|----------|---------|
| `ADMIN_FN_EXCISE_SALE_SET` | Info | The settings changed (`allowed`, `whole_units_only`, `previous` — both as they were, `previous_set` — `false` when they were the defaults); actor `admin_ui` from the page. |
| `INGRESS_EXCISE_REFUSED` | Warning | A sale / return was refused for an excise line (`code`, `command_type`, `idempotency_key`, `item_name`, `tax_group`, `letter`); nothing was minted. |
| `INGRESS_EXCISE_STAMP_REFUSED` | Warning | A sale / return was refused for its excise stamps (`code`, `command_type`, `idempotency_key`, `item_name`, and `stamp` or `quantity_milli` + `stamps`); nothing was minted. |

### 6d.5 A register's listener: the address for the cash-register program

One port serves one register. A register added on «Нова каса» or with `prro admin add-fn` gets its
listener by itself: the port after the highest one in use (18080 on a gateway that has none), tried
by binding it on 127.0.0.1; a busy one is passed over, up to 20 tries. Nobody is asked: the result
shows the address to write into the cash-register program (`http://127.0.0.1:<port>`), and so does
the register's «Налаштування» page, section «Слухач», where the port can be changed. The running
service serves it at once, without a restart, and it comes back at every start.

```bash
prro admin add-fn --config <cfg> --fn <FN> … [--port 18085]    # without --port: the next free one
prro admin set-listener --config <cfg> --fn <FN> [--port 18086]   # make one, or move it
```

- **A `[[listeners]]` entry of `prro.toml` wins.** A register it serves gets no other listener;
  the page shows that one and says it is changed in the file (with a restart).
- **A port you name is refused, and nothing is saved**, when it is outside 1024–65535, another
  register's, the gateway's own, or cannot be bound (the system's own words are shown). When no
  free port is found for you, the register is added all the same, without a listener.
- **Changing the port** works with an open shift. The new port answers first; then the old one
  takes no new connections and closes once the request it is answering is done. Write the new
  address into the cash-register program.
- **A saved port taken by another program** while the gateway was away: the register works, its
  listener does not. The register's page says so, the audit log has one
  `PAGE_LISTENER_NOT_SERVING`. The gateway never moves to another port by itself (the cash-register
  program was given this one); it tries the same port every few seconds. Free the port, or choose
  another on the page.
- The listener's own address is always 127.0.0.1: the page and the commands offer no other, and a
  stored one that is not a loopback address is not bound. Whether it answers other computers too is a
  setting of the register: section 6d.10.

Stored in the main DB (`register_listeners`, migration 058; no row = none made here). Going back to
a program without 058 drops the table: such a register then needs a `[[listeners]]` entry.

| Event | Severity | Meaning |
|-------|----------|---------|
| `ADMIN_FN_LISTENER_SET` | Info | A listener was made or moved (`address`, `previous`); actor `admin_ui` from the page. |
| `PAGE_LISTENER_NOT_SERVING` | Error | The register's listener is not served (`detail` — why: a busy port, a clash with `prro.toml`, an address that is not loopback). Once per reason. |
| `PAGE_LISTENER_RECOVERED` | Info | What the previous row said is gone. |

### 6d.6 What happened to a request: `GET /v1/request/<FN>?key=<idempotency_key>`

A cash-register program that lost the answer to its `POST` asks here instead of repeating the
`POST`: a repeat whose first copy never arrived ISSUES a receipt, this question never does. It
reads only — no document, no row, nothing sent to the tax service — and may be asked any number of
times.

| Answer | Meaning |
|---|---|
| what a repeat of the request would be answered now, byte for byte (`print=1` works the same) | The gateway holds the request; the rows below say what the answer means. |
| … `200` | Issued, online or offline. A receipt issued offline is answered so also while a person has yet to rule on its delivery: the customer holds it. |
| … `202 IN_PROGRESS` | Still being processed: ask again. |
| … `202 AWAITS_OPERATOR_RULING` | Not an outcome: the document (`document_id`, and `server_fiscal_no` when the tax service gave it a number) waits for a person (section 3.7, "The request behind the document"). Show `error_message` to the cashier and do NOT issue the sale again, under this key or a new one. Asking often does not help; once the person has decided, the same question is answered `200` or `422`. |
| … `422 FISCAL_REJECTED` | Refused by the tax service, or ruled "not accepted" by a person (`error_message` ends `ruled not accepted`). No receipt stands under the key; the sale, if still wanted, goes under a new key. |
| … `422 INBOX_REJECTED` | The request is closed and no receipt stands under it: a new key is right. As a rule nothing was ever issued; the one exception is an offline receipt cancelled together with an earlier one ruled "not accepted" — the customer has the paper, and the sale is to be issued again. |
| … `500 INBOX_LEDGER_DRIFT` | For support. |
| `404 REQUEST_NOT_FOUND` | The gateway holds no request under this key at this moment: it never arrived, or it was refused before it was accepted, or refused "try again later" (`503`) with no document made (such a refusal records nothing, or frees the key). No receipt was issued under it. `key` in the answer is the key as the gateway read it. |
| `400 BAD_REQUEST_KEY` | `key` is missing, empty or nothing but spaces, given twice, or not percent-encoded UTF-8. |
| `422 IDEMPOTENCY_KEY_RESERVED` | The key starts with `offline-reissue-` (the gateway's own), as on the `POST`. |
| `403 FN_FORBIDDEN` | Another register's number: each address answers for its own register. |
| any `500`, any `503`, no answer | Unknown. NOT "no receipt": ask again (`500 INBOX_LEDGER_DRIFT` — support). |
| `404` without the code `REQUEST_NOT_FOUND` | Unknown: this gateway does not have the route (below). |

**What a refused `POST` means, by its status**, and what to do with the key:

| Status | Meaning | The key |
|---|---|---|
| `422` | Refused, nothing issued. Among them `SHIFT_OPEN_MISSING_CASHIER` (a shift open that names no cashier), `SHIFT_CLOSE_BY_OTHER_CASHIER` (a Z by a cashier who neither opened the shift nor is a senior one), `DOC_ABORTED` (the document was made and is over) — they used to read `500`. | Put right what the code names, then a new key. |
| `503` | Nothing issued: the register is not working, or its state does not allow it now. | **The same key**, later: once the cause is gone the repeat is carried out as a new request, once. This holds for `NODE_GOING_ONLINE`, `NODE_BLOCKED`, `NODE_STOP_MODE`, `NODE_WAITS_TAX_SERVICE` (stopped only until the tax service answers about a held document: nobody is to be called), `NODE_CRYPTO_DEGRADED`, `WRITE_GATE_SIBLING_PENDING`, `Z_QUIESCENCE_PENDING`, `SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE`, `OFFLINE_LIFECYCLE_NO_SESSION` (an offline register with no offline session), `OFFLINE_LIFECYCLE_POOL_EMPTY` (no offline code left for the shift's document) and the older ones (`DPS_UNREACHABLE`, the offline-code reserve, the time limits). A new key works as well — for a Z too, where this page used to ask for one. |
| `500` | Unknown: ask here, or repeat under the same key. | The same key. |
| `400 BAD_REQUEST_KEY` | `idempotency_key` is empty or nothing but spaces: such a key belongs to every request that forgot to fill it. Nothing is recorded. | Fill it. A key with other characters in it is taken as it is, never trimmed. |

- **A `503` decided after the document was made** (the register stopped between the signature and
  the send, or the send never left and offline is not possible) closes the request: the repeat is
  answered `422 INBOX_REJECTED` — nothing was issued, and a new key is right. A caller that repeats a
  `503` under its key and takes a new one on that `422` is right in every case.
- **A freed request still leaves its trace.** Its `ingress_inbox` row is gone; the audit log keeps the
  refusal's own row (for example `STAGE_ACQUIRE_STOP_MODE_REFUSED`, `INLINE_Z_QUIESCENCE_PENDING`)
  and an Info row `INGRESS_NEW_ROW_RELEASED` with the register, the document type and the code,
  both under the same request id; the problem journal counts the refusal by its code as any other.
- **"Not found" is the CODE `REQUEST_NOT_FOUND`, never the status `404` alone.** A gateway older
  than this route answers the unknown path with `404 Not Found`, `Content-Length: 0`, an empty body
  and no `Content-Type`. Read that as "unknown", never as "no request".
- **`202` is not an outcome.** Read its `error_code`: `IN_PROGRESS` — ask again until another answer;
  `AWAITS_OPERATOR_RULING` — a person must rule first, so tell the cashier instead of waiting.
- **Percent-encode the key.** A space is `%20`; a plus may be sent as it is or as `%2B`. After a
  `404 REQUEST_NOT_FOUND` compare `key` in the answer with the key you sent: if they differ, the
  answer is about another key.
- **A request still on its way can arrive after a `404`.** Ask once the program's own connection
  of the lost `POST` is closed, and once more a few seconds later before the sale is given up.
- An X report (`X_REPORT`) issues nothing and is not recorded: its key is always a `404`.
- The key belongs to the register, whatever the source in the `POST`'s address.
- Whoever may call the register (section 6d.10; as installed — any program of this computer) and knows a
  request's key can read that request's answer: the same program could repeat the `POST`.

### 6d.7 Cash rounding, a text article code and the accepted sources (the ingress contract)

**Cash rounding.** A sale or a return may state `cash_rounding_kopecks` in its payload: signed
kopecks, above zero — the customer pays more than the goods come to, below — less. The calling
program computes it; the gateway checks it, signs it and never rounds by itself. Without the field,
or with 0, a receipt is what it always was, a cash total that is no multiple of 10 kopecks included.

- What is owed is the goods' total plus the rounding: the change, the underpayment, the exact sum of
  a return, the limit on a cash settlement and the drawer all count it. The goods' total, the
  declared total, the taxes and the turnover in the Z stay without it.
- On a receipt paid partly in cash only the cash is rounded: the goods' total less the other
  payments (100.37 with 50.00 by card — 50.37 rounded to 50.40, 100.40 to pay in all); that part is
  what the checks below, the signed `SMB` and the note's `goods_kop` are about. A receipt paid by two
  cash forms is treated likewise: the larger one carries the rounding, the other counts as given.
- The answer carries `cash_rounding_kopecks` and `to_pay_kopecks`; a sale prints «СУМА» (before
  rounding), «ЗАОКРУГЛЕННЯ» and «ДО СПЛАТИ»; a rounded return prints «ПРОМІЖНА СУМА» (before
  rounding), «ЗАОКРУГЛЕННЯ» and «СУМА» — the money handed out, as the return form asks (order No. 13,
  form ФКЧ-2, row 19); X, Z and the period report show the totals rounded down and up, of sales and
  of returns, when they are not zero.
- The cash console is such a calling program; the register's setting below says how it rounds. A
  non-cash receipt is never rounded, a total the rule would take to zero is left as it is. A cash
  return of a WHOLE rounded sale is rounded as that sale was, whatever the setting — the customer
  gets back what was paid; a return of a part, or of a sale that was not rounded, goes by the
  setting. The result shows «Заокруглення» and «До сплати» (on a return — «Повернуто покупцю»).

**How the cash console rounds, per register.** The National Bank's resolution No. 25 of 15.03.2018
(as amended by No. 115 of 08.09.2025) has two rules, by the coins the till has:

| `--mode` | When | Rule |
|----------|------|------|
| `ten` (the default, also for every existing register) | no coins under 10 kopecks (point 4) | to 10 kopecks: an ending of 1–4 down, 5–9 up |
| `fifty` | no 10-kopeck coins either (point 4-1, since 01.10.2025) | to 50 kopecks: 1–24 down to 00, 25–49 up to 50, 51–74 down to 50, 75–99 up to 00 |
| `none` | the till has small coins | the console sends no rounding |

Set it on the register's «Налаштування» page («Заокруглення готівки в касі-консолі») or:

```bash
prro admin set-cash-rounding --config <cfg> --fn <FN> --mode ten|fifty|none
```

Stored in the main DB (`cash_rounding_settings`, migration 059; no row = `ten`); runs beside a
serving gateway and applies from the console's **next receipt**, an open shift or not. It governs
the console **only**: a cash-register program states the rounding of its own receipts. Going back to
a program without 059 drops the table — such a program's console does not round.

| Event | Severity | Meaning |
|-------|----------|---------|
| `ADMIN_FN_CASH_ROUNDING_SET` | Info | The mode changed (`mode`, `previous`, `previous_set` — `false` when the previous mode was the default); actor `admin_ui` from the page. |

**What the gateway refuses and notes**, whoever computed the rounding.

Refused before anything is minted (422), in this order, after the declared total's check:

| Code | Refused |
|------|---------|
| `CASH_ROUNDING_TOO_LARGE` | more than 50 kopecks either way |
| `CASH_ROUNDING_WITHOUT_CASH` | no cash payment on the receipt |
| `CASH_ROUNDING_TOTAL_NOT_POSITIVE` | nothing left to pay in cash, before the rounding or after it (a sale's non-cash payments above the goods' total are refused `CHANGE_EXCEEDS_CASH` before this) |
| `CASH_ROUNDING_NOT_TEN_KOPECKS` | the rounded cash is no multiple of 10 kopecks |
| `CASH_ROUNDING_NOT_SUPPORTED` | a rounding on a command that is neither a sale nor a return |

Neither of the National Bank's two rules is enforced. A receipt rounded by neither is issued and noted
once, on its document:

| Event | Severity | Meaning |
|-------|----------|---------|
| `CASH_ROUNDING_OFF_TABLE` | Info | The rounding is neither to 10 kopecks nor by the table (`goods_kop`, `rounding`; what the two rules give — `ten_rounding`, `table_rounding`). Not written when the table would take the total to zero. |

**Article code.** `article_code` of a line is a number or text (`"А-12"`, `"007"`), signed and
printed exactly as given; `101` and `"101"` are the same code. Blank text, more than 64 characters,
a control character or one that is not in windows-1251 is refused `ARTICLE_CODE_INVALID` (422).

**Accepted sources.** `<source>` of `POST /v1/ingress/<source>` is one of the names listed in the
configuration, any other answers `404 UNKNOWN_SOURCE`:

```toml
[ingress]
sources = ["webcheck", "pos-b"]   # default: ["webcheck"]
```

The list replaces the default — keep `webcheck` in it if a program uses it. A name is lower-case
Latin letters, digits, `-` and `_`, at most 32 characters; a bad name or an empty list stops the
gateway at start with the reason. Every source sends the same payload and gets the same answers. The
name is a **label that is not stored**: neither the inbox nor the document says which source a
request came through, and a register's idempotency keys are shared by all of them.

### 6d.8 What the printed reports and the header show

**The header** of every document and report: the business's name, the point's name, the address,
then ONE tax number — «ПН» and the VAT number when the register has one, otherwise «ІД» and the tax
number. An empty line is left out, and printing is never refused for it: the register's status says
`HEADER_INCOMPLETE` instead (`attention` of `GET /v1/status/:fn`, the same sentence on the admin
pages and in the diagnostics report) while the business's name, the point's name, the address or
both tax numbers are missing. The header is given when the register is added (`prro admin add-fn`,
«Нова каса» — filled from the tax service's directory or by hand). A register is not added without
the business's name, the point's name and the address.

**Changing the header.** On the register's «Налаштування» page («Шапка чека») or:

```bash
prro admin set-header --config <cfg> --fn <FN> [--name "…"] [--point-name "…"] [--address "…"] \
    [--tax-number <8-12 digits>] [--vat-number <12 digits>]   # --vat-number "" clears it
```

A value not given keeps the stored one; the header that results must be whole, so a register added
long ago without a name and an address gets all the missing ones in one command. Runs beside a
serving gateway, in any node mode, and applies from the **next document**: a document already issued
keeps the header it was issued under, also in a reprint, so one shift may have receipts under two
headers. The X report and the period report print today's header — the period report over old Z
reports too.

The business's name, the point's name and the address change at any time, with a shift open too. The
**tax number and the VAT number** are in the signed document, so they change only when the
register's shift is closed (one that waits for its delivery or for a person counts as not closed)
and no document is being signed, sent or waiting for its delivery. The refusal names the shift's
state or the document; nothing of the request is written, the names included.

| Refusal (exit 64) | Meaning |
|-------------------|---------|
| `HEADER_FIELD_EMPTY` | the named requisite would be empty (`add-fn` too) |
| `HEADER_FIELD_NOT_CP1251` | the named text has a character windows-1251 does not have (`add-fn` too) |
| `HEADER_CHANGE_NEEDS_CLOSED_SHIFT` | the tax number or the VAT number cannot change now, and why |

| Event | Severity | Meaning |
|-------|----------|---------|
| `ADMIN_FN_HEADER_SET` | Info | The header changed (`name`, `point_name`, `address`, `tax_number`, `vat_number` and the `previous` ones); actor `admin_ui` from the page. The same values again write nothing. |

**Z, X and the period report:**

- «ЧЕКІВ ПРОДАЖУ» — the sale receipts; «ЧЕКІВ ПОВЕРНЕННЯ», inside «ПОВЕРНЕНІ» — the return
  receipts (the period report has no counts).
- «НЕ ОБКЛАДАЄТЬСЯ ПДВ», right before «ПОДАТОК», of the sales and of the returns, 0.00 too — the
  turnover of goods on which no VAT is charged. A group with a zero VAT rate is printed as not
  subject to VAT, whatever its number and whether or not it carries an excise. The cash rounding is
  not in the line. It is computed when the report is printed, so a Z issued before the line existed
  prints it as well.
- «ПОВЕРНЕНІ» prints on a Z and an X only when there were returns; the period report always says
  their total — «ЗАГ. СУМА 0.00» when there were none.

### 6d.9 Reports to the developer: «Очікує підтвердження службою підтримки»

An installation with sending switched on («Надсилання розробнику» on the page «Шлюз», or `prro
admin telemetry --level 1|2`) and no `[telemetry] enrollment_key` is admitted by the support
service: at once when the business is on its list of clients, otherwise by a person. Until then
the page «Шлюз» and `prro admin telemetry` say «Очікує підтвердження службою підтримки» with the
installation's id — name that id to the support service. This concerns the reports only; selling,
fiscal documents and updates do not depend on it.

- **Waiting.** Reports are made as usual, kept on this PC under the usual limits of the queue (the
  oldest fall off), and not sent. Two things go out: the pulse every 5 minutes and, once per report
  interval, a small card, so that the support service sees which registers these are — the
  installation's id, the gateway's version, build and platform, and per register its fiscal
  number and the business's tax number and name; nothing of problems, documents or cashiers. The
  page «Що надсилається» shows the card exactly as sent. The same holds, also across restarts,
  before the support service has answered this installation for the first time. Once admitted,
  the queue goes out by itself within 5 minutes, oldest first; nothing is to be done here.
- **Refused** («Служба підтримки відмовила цьому встановленню…»). The queue is emptied and
  nothing more is sent, a restart included. To try again: a key from the support service in
  `[telemetry] enrollment_key`, then a restart of the service. The same key as before the refusal
  changes nothing.
- **A key** in `[telemetry] enrollment_key` works as before, without waiting. A wrong key gets 401,
  as before.
- Waiting or refused, the gateway takes nothing the collector wishes for: no more frequent
  reports, no other update channel, no register sent offline. A term of forced offline that was
  taken before stands until it ends.
- A collector older than this change does not know waiting: without a key it refuses.

**The contents of receipts are not sent — with one accepted exception, level 2** («Розширена
діагностика»): it sends every document with a problem whole (goods, prices, payments, the cashier's name
and tax number) and, for some problems, the register's previous document too, even a good one. The
gateway's own default is level 0, nothing is sent; level 2 is on only where it was turned on: on the page
«Шлюз», by `--level 2`, or by the installer's box, which starts ticked (`windows-installer.md`).

### 6d.10 Calling programs on other computers and in a browser

As installed, a register answers the programs of its own computer and asks them nothing. Four settings
per register change that. Each applies to the next request, with an open shift or not, and runs beside
a serving gateway. On a deregistered register — it still answers its status and prints its receipts —
only what takes access away is done: `set-network off`, `caller-key revoke`, `set-caller-key-required
on`, `set-origins` with a shorter or empty list; the rest is refused (`REGISTER_DEREGISTERED`, exit 65).

```bash
prro admin caller-key add <FN> --label "till 2, 1C" --config <cfg>   # prints the key ONCE
prro admin set-network <FN> on --config <cfg>                        # other computers may call
prro admin set-caller-key-required <FN> on --config <cfg>            # a key also on this computer
prro admin set-origins <FN> https://shop.example --config <cfg>      # the web pages that may call
prro admin caller-key list <FN> --config <cfg>
prro admin caller-key revoke <FN> k1 --config <cfg>
```

**A calling program on another computer.** In this order:

1. Make a key for every program that calls the register, those on the gateway's own computer
   included, and write it into the program (`Authorization: Bearer <key>`). The gateway keeps only the
   key's SHA-256: a lost key is not found again, make another one.
2. `set-network <FN> on`. Within seconds the listener answers at every address of the computer, on the
   same port (`0.0.0.0:<port>`), without a restart; a listener of `prro.toml` too. From this moment
   every request needs a key, whoever sends it. With no live key nobody is served — the command says
   so.
3. The computer's firewall lets the port in: on Windows the gateway does it itself (below), on Linux
   you do.

**The same on the page.** The register's «Налаштування» page has the card «Доступ з мережі»: who is
answered and at which port, the keys, the allowed pages, HTTPS with its certificate — and a button
for each action above and in section 6d.11. A button does what the command does, with the same checks
and the same audit row; its actor is `admin_ui`. Turning the entrance on, step by step:

1. On the gateway's own computer (the admin page opens nowhere else): «Каси» → the register →
   «Налаштування» → «Доступ з мережі».
2. «Створити ключ»: name the program it is for. **The key is on the next page once** — copy it into
   that program before leaving the page. Reloading the settings does not bring it back; a lost key is
   revoked and another one made. Do the same for every program that calls this register, those on
   this computer too.
3. «Приймати запити з мережі». The page then says where the listener answers **now**, not what was
   asked: if the port could not be taken, it stays «лише цей комп'ютер» and the reason stands above.
4. If the card shows a line starting with `netsh`, the firewall could not be changed: run that line
   in a command prompt opened as administrator.
5. In the calling program write `http://<this computer's address>:<port>` and its key, and ask for
   `GET /v1/status/<FN>` — `200` means everything is right.

**The Windows firewall.** Whoever turns the network on asks the gateway to be reached, so the gateway
adds one rule for the register's port, moves it with the port and takes it away with
`set-network <FN> off`:

```
netsh advfirewall firewall add rule name="PRRO Gateway <port>" dir=in action=allow protocol=TCP localport=<port> remoteip=LocalSubnet profile=any program="<the path of prro.exe>"
```

- **Who may do it.** The service runs as LocalSystem, which may: from the page it is done. A command
  typed in a command prompt may only when that was opened as administrator.
- **When it could not be done** the setting stands all the same: the audit log has one
  `FIREWALL_RULE_NOT_SET` with the command, and the command itself, the card and `prro doctor` show
  it. Run it as administrator; the card stops showing it.
- **How to check**: `prro doctor` says for each register on the network whether the rule is there;
  `netsh advfirewall firewall show rule name="PRRO Gateway 18080"` shows it.
- **`remoteip=LocalSubnet`** means the shop's own network only. For callers from another network (a
  second subnet, a VPN) widen it by hand, naming that network and not everybody:
  `netsh advfirewall firewall set rule name="PRRO Gateway 18080" new remoteip=LocalSubnet,10.8.0.0/24`.
  The gateway writes its own rule again when the network is turned on again or the port changes:
  repeat the line then.
- **A port changed in `prro.toml`** moves no rule: `prro doctor` says that there is none, and
  `set-network <FN> on` makes it. The rule of the old port is taken away by hand.
- The rule is only for this program at its path: another program on the same port is not let in.
- Another firewall (of an antivirus, of a router) is not the gateway's to change, nor known to it.
- Removing the program removes the rules named `PRRO Gateway <port>`.

**Linux.** The gateway changes no firewall. Where one is on, let the port in for your own network, for
example:

```bash
sudo ufw allow from 192.168.1.0/24 to any port 18080 proto tcp
sudo firewall-cmd --permanent --add-rich-rule='rule family="ipv4" source address="192.168.1.0/24" port port="18080" protocol="tcp" accept'
sudo firewall-cmd --reload
```

The channel is **plain HTTP**: receipts and keys can be read on the way. Use it inside your own closed
network only. For an encrypted one: HTTPS on the register's own listener (section 6d.11) or your own
reverse proxy (section 6d.12).

- **Keys.** At most 8 live per register; one per program, so that one can be revoked without the
  others. To change a key without a stop: add a new one, write it into the program, revoke the old
  one. A revoked key is refused from the next request. A key works on its own register only.
- **`set-caller-key-required off`** is refused while the network is on: there a key is always required.
- **`set-network off`** brings the listener back to this computer only; requests being answered finish.
  Whether a key is asked for then goes by `set-caller-key-required`.
- **`set-origins`** replaces the whole list; no origin given — no page may call. An origin is
  `scheme://host[:port]`, without a path. It is needed for a trading program that is a page in a
  browser, on this computer too. Every other page is refused, on every register.
- `prro doctor` prints one line per register: the address, whether a key is required, how many live
  keys there are.
- **If the address cannot be moved** (another program holds the port on the network's address) the
  listener goes on answering where it did, and the audit log has a `PAGE_LISTENER_NOT_SERVING`. It is
  tried again after 5 seconds, after 30 seconds more, and then every 5 minutes — a try closes the
  listener for a moment, and this computer's program must not feel it all day; each of the three has
  its row, `the next try in … s`. After freeing the port repeat `set-network <FN> on`: it is tried
  within seconds. If another program took the old address too in that moment, the row says `not served
  at all until the port is free`: free the port, the listener comes back by itself within seconds.
- Limits of every listener: 2 minutes for a request's headers (and for a connection with nothing
  asked), 1 minute for its body, 128 connections at once. The answer itself is never cut short.
- Of the 128, 16 are kept for the programs of the gateway's own computer; one address of another
  computer holds at most 32. A connection over that is closed at once and leaves a line in the
  program's log (`a connection from another computer was closed: it has no place left`), one per
  address in 10 minutes, and no audit row. A program of this computer that calls the register by the
  computer's network address counts as another computer: write `127.0.0.1` into it.

Stored in the main DB (`ingress_caller_settings`, `caller_keys`, migration 061; no row = as installed).
**Going back to a program without 061 is refused** while any register has one of three on: the network,
the key on this computer, HTTPS. First, for every register: `set-network <FN> off`, then
`set-caller-key-required <FN> off` (**stop what stands in front of the gateway and relies on the key
before this one**), then `tls off <FN>`. Going back then still loses the keys and the list of pages.
On a deregistered register the second command is refused, and not needed: its key requirement does not
close the way back; its network and its HTTPS do, and can be turned off.

| Event | Severity | Meaning |
|-------|----------|---------|
| `ADMIN_FN_NETWORK_SET` | Info | `accept_network`, `previous`. |
| `ADMIN_FN_CALLER_KEY_REQUIRED_SET` | Info | `key_required`, `previous`. |
| `ADMIN_FN_CALLER_KEY_ADDED` / `ADMIN_FN_CALLER_KEY_REVOKED` | Info | `key_id`, `label` — never the key. |
| `ADMIN_FN_ORIGINS_SET` | Info | `origins`, `previous`. |
| `ADMIN_FN_FIREWALL_RULE_SET` | Info | Windows only. The firewall's rule for `port` was made (`allowed: true`) or taken away. |
| `FIREWALL_RULE_NOT_SET` | Warning | Windows only. It could not be: `port`, `allowed` — what was wanted, `why`, `command` — the line to run as administrator. The register's setting stands. |
| `INGRESS_CALLER_REFUSED` | Warning | A caller was refused: `code` (`CALLER_KEY_REQUIRED`, `CALLER_KEY_INVALID`, `ORIGIN_NOT_ALLOWED`, `HOST_NOT_ALLOWED`, `CONTENT_TYPE_NOT_ALLOWED`), `peer` — its address, `path`, `host`, `origin`. Nothing was issued. One row per register, code and address in 10 minutes, and at most 64 of a register in that time; the program's log has every one. |

### 6d.11 HTTPS on a register's listener

Off as installed, and nothing changes while it is off. Turned on, the register's one listener speaks
HTTPS on its one port **instead of** HTTP — on this computer only or on the network, as `set-network`
says. The caller's key is asked for exactly as before: HTTPS hides the request, it does not say who
sends it.

```bash
prro admin tls on <FN> --name till.shop.example --config <cfg>   # makes a certificate if there is none
prro admin tls show <FN> --config <cfg>                          # fingerprint, names, end, whose it is
prro admin tls export-cert <FN> --out till.pem --config <cfg>    # the PUBLIC certificate, for the callers
prro admin tls renew <FN> --config <cfg>                         # a new self-made one
prro admin tls use-files <FN> --cert my.crt --key my.key --config <cfg>   # your own
prro admin tls off <FN> --config <cfg>                           # plain HTTP again; the files stay
```

The card «Доступ з мережі» (section 6d.10) has all of them; your own two files are named there by their
paths on the gateway's computer — nothing is uploaded — and only the public certificate can be
downloaded.

A serving gateway takes each of them up within seconds, without a restart: answers on their way
finish, connections with nothing asked are closed. All of them are allowed on a deregistered register.

**Turning it on.**

1. `tls on`. The certificate made is ECDSA P-256, valid 10 years, for `localhost`, `127.0.0.1`, `::1`,
   the computer's name, its network addresses of this moment and every `--name` given (a DNS name or an
   address; repeat it for more). Give the name the calling programs use. A certificate that is there
   already is used as it is.
2. `tls export-cert`, and give the file to every calling program to trust — or the SHA-256
   fingerprint, if the program compares it. Checking is the program's own duty: one that checks
   nothing gives its key to whoever answers in the register's place.
3. In every calling program change the address to `https://…`, those on this computer included. A
   program left with `http://` is answered `400 HTTPS_REQUIRED`: nothing was read or issued; the
   program's log has a line with its address, one in 10 minutes.

**The files.** `tls/<FN>.crt` and `tls/<FN>.key` (PEM) in the database's folder — not in the database, so
a copy of the database carries no private key. The key is never printed, logged, audited or sent. On
Linux the folder is 0700 and the key 0600; both belong to the database's owner, also when the command
is run by root. On Windows they inherit the rights of the data folder, which the installation gives
to the system and the administrators only; a data folder made by hand has to be closed by hand.

**Restored on another computer** from a copy of the database, the register has HTTPS on and no
certificate: its listener is not served. `tls renew` makes one; the callers have to trust it.

**With HTTPS on the listener never falls back to plain HTTP.** If the certificate or the key is
missing, damaged, or not a pair, the listener is not served, and the audit log has a
`PAGE_LISTENER_NOT_SERVING` with the reason. The files are read again after 5 seconds, 30 seconds
more, then every 5 minutes; `tls on`, `renew` or `use-files` is taken up within seconds.

**The end of a certificate.** From 60 days before it, and after it, the audit log has one
`TLS_CERTIFICATE_EXPIRES` a day, the register's status has the reason of the same name, `prro doctor`
and `tls show` say the date. A certificate that has ended is still served; it is the calling
programs that refuse it.

- *Self-made*: `tls renew`. With no `--name` the new one is for the names of the old one and the
  computer's addresses of today — do it too when the computer's address changed. The old pair is
  kept beside as `.old`, one generation. The callers have to trust the new one **before** they can
  call: export it and hand it out at once.
- *Your own*: `tls use-files` with the next one.

**Your own files** are checked and copied; the ones you name are not touched. The certificate file may
hold the chain after the certificate. Refused, with nothing changed (`TLS_CERTIFICATE_REFUSED`, exit 64):
a file missing or without a certificate or key, a damaged certificate, a key protected by a password
(save it without one), a key of another certificate, a certificate that has ended or is not valid yet.

**Going back** to a program without migration 061 is refused while HTTPS is on for any register: `tls off`
first (section 6d.10 has all three). The listener is then plain HTTP: stop whatever exposes it before.

| Event | Severity | Meaning |
|-------|----------|---------|
| `ADMIN_FN_TLS_SET` | Info | `on`, `fingerprint`. |
| `ADMIN_FN_TLS_CERT_MADE` | Info | The gateway made a certificate: `fingerprint`, `names`, `valid_until`, `previous`. Never the key. |
| `ADMIN_FN_TLS_CERT_INSTALLED` | Info | Your own was installed: the same fields. |
| `TLS_CERTIFICATE_EXPIRES` | Warning | One a day: `valid_until`, `fingerprint`, `self_made`. |

### 6d.12 The gateway behind your own reverse proxy

If you have a reverse proxy already (nginx, Caddy, IIS and others), it can take HTTPS in place of the
gateway. We ship none and set none up. On the gateway's own computer:

- **The register's network stays off** (`set-network <FN> off`): its listener answers at `127.0.0.1` only,
  and the proxy passes the requests to `http://127.0.0.1:<port>`. The register's `tls` stays off too.
- **`set-caller-key-required <FN> on`.** Through a proxy every caller looks local, so without this
  whoever reaches the proxy sells on the register.
- The key comes in the header `Authorization: Bearer <key>`: the proxy has to pass it on unchanged and
  must not use that header for a login of its own. It must not add the key itself either — then
  everybody has it.
- **The proxy's limits protect the register, the gateway's own do not**: to the gateway all these
  connections are this computer's, so neither the 32 per address nor the 16 kept places hold. Limit
  the proxy's connections, in all and per address, well below 128.
- An answer takes as long as the tax service does: let the proxy wait for minutes, not for its
  usual seconds. An answer the proxy cut short is a lost answer — the program repeats the same request with the
  same operation key.
- One port of the gateway is one register: every register has its own address in the proxy. Pass on
  `/v1/` only, never the admin page or the control channel.
- For a program that is a page in a browser the proxy has to pass `Origin` on, and `set-origins` names the
  page as before.
- Going back to a program without migration 061 is refused until the key requirement is off: stop the
  proxy, then `set-caller-key-required <FN> off` (section 6d.10).

### 6e. Offline time limits and the emergency regime (`[offline]`)

The law limits offline work to 36 hours in a row and 168 hours a calendar month (Law 265/95-ВР,
art. 5; `docs/LEGAL_INVARIANTS.md` INV-09, INV-10). For the period of martial law, a state of
emergency or force majeure the same law (section II, transitional point 13) allows going past
them; the owner's ruling of 2026-12-16 adopts that, with one mandatory condition: **only the time
limit is lifted — every offline document still needs an unused offline code the tax service
issued in advance.**

```toml
[offline]
emergency_regime = true      # default false: the 36 h and 168 h limits refuse new receipts
```

- `emergency_regime = true` lifts BOTH refusals (`OFFLINE_SESSION_LIMIT_EXCEEDED`,
  `OFFLINE_MONTH_LIMIT_EXCEEDED`) and lets the automatic entry move a register offline past 168 h.
  The per-limit keys `enforce_offline_session_36h` / `enforce_offline_month_168h` still exist;
  `= false` lifts that one limit alone. `emergency_regime = true` together with an explicit
  `enforce_offline_*_h = true` is a contradiction: the service refuses to start and names the key.
  The 24 h shift limit (`enforce_shift_24h`) and the automatic Z are NOT part of the regime.
- Read at start: change the file, then restart the service. The "Шлюз" page says, per limit,
  whether it is enforced and, when not, why; the register card shows a month past 168 h as
  allowed (yellow, with the reason) and does not list it as needing attention; `prro doctor`
  prints one `offline limits:` line.
- The time is still counted and shown (`GET /v1/status/:fn` — `offline_month_seconds_used` keeps
  growing past `offline_month_seconds_limit`). Each crossing of a lifted limit is written to the
  journal ONCE: `OFFLINE_SESSION_36H_PASSED_LIMIT_LIFTED` (Warning; per offline session) and
  `OFFLINE_MONTH_168H_PASSED_LIMIT_LIFTED` (Warning; per register and month), with the hours used
  and the key that lifted the limit — at the first receipt admitted past it.
- The limits are on OFFLINE work. A register that is ONLINE sells online whatever its month or
  session figure says. With the 168 h limit enforced and the month used up, entering offline is
  refused — the automatic entry (`AUTO_GO_OFFLINE_NOT_ENTERED`, `MONTH_LIMIT_REACHED`) and the
  operator's `go-offline` alike (`MONTH_LIMIT_REACHED`, exit 64, nothing changed).
- An ordered offline has a TERM: `prro admin go-offline … --for 30m` (also `90s`, `2h`; default
  2 h; the admin page has the same field) keeps the register offline for that time though the tax
  service answers; then the gateway asks the tax service itself and returns the register. The
  hold ends early where offline selling would stop (the session's or the month's limit, too few
  codes). The developer's collector can ask for the same and can end only its own hold; to
  forbid it, set `collector_may_force = false` in the offline section of the config. A register
  already offline by itself cannot be given a hold. Do not use `go-online` to end a hold: until
  `PRRO_GATE-2st0` is fixed it can leave the register refusing receipts.
- The monthly figure counts, since 2026-12-16, each offline session AND each gap between two
  sessions in which no receipt was registered online (Order 317, section V, point 10): coming
  online without an online sale does not reset it.
- What still refuses with the limits lifted — the codes:
  - a receipt that would take a code the shift's close needs: `OFFLINE_CODE_RESERVE_HELD`. Two
    codes stay in reserve after every offline receipt (and after an offline shift open —
    `OFFLINE_CODES_TOO_FEW_FOR_SHIFT`, with the numbers): one for the Z, one for the BEGIN of the
    next offline session, should the link come back and drop again before the Z. So a receipt needs
    3 free codes, the first document of an offline session 4 (its BEGIN takes one);
  - the Z itself is not held to the reserve, but as the FIRST document of an offline session it
    needs 2 free codes (the session's BEGIN and its own). With fewer it is refused
    `OFFLINE_CODES_TOO_FEW_TO_CLOSE` (503, both numbers in the answer): nothing is issued and no
    code is taken; the same request closes the shift once the link is back or codes arrive;
  - an empty pool before the session's first document: `OFFLINE_SESSION_BEGIN_PENDING` (the code's
    name does not say "no codes"; the admin page's console words it neither — known);
  - the session's BEGIN could not be issued (its signature failed, the service died over it): the
    same `OFFLINE_SESSION_BEGIN_PENDING`, and the next receipt makes a new attempt at the BEGIN. After
    five failed ones the journal gets one `OFFLINE_BEGIN_ATTEMPTS_EXHAUSTED` (Critical) and nothing
    more is sold offline in this session;
  - an outage with no code: the register stays ONLINE, the request gets `DPS_UNREACHABLE`, the
    journal `AUTO_GO_OFFLINE_NOT_ENTERED` with `"why": "NO_OFFLINE_CODES"`.
- What the regime does not change: a shift still closes at 24 h (the unconditional automatic Z
  runs offline too). After an offline Z the next shift opens beside the closed one without waiting
  for the link, so an outage may last several shifts; each new shift takes codes (its open, its
  receipts, its Z). The closed shifts stay "closing" until the link is back: the drain delivers
  everything in the order of the numbers and closes them, the oldest first.
- `SHIFT_CLOSING_IN_FLIGHT` on a shift open is still the answer when the register is ONLINE (its
  offline documents are not all delivered), or when the closing Z is not one issued offline in
  this outage — sent online and waiting, or waiting for a person's ruling. While the documents
  are being delivered the register is `GOING_ONLINE` and refuses everything `NODE_GOING_ONLINE`.
- Past 36 h / 168 h with the limits enforced a new shift is refused like a receipt, by the same
  codes (operator's decision 2026-12-27); a Z and a shift close pass. The 24 h limit of the shift
  that closed does not refuse the next one.

**Sizing the code pool.** With the time limits lifted, the code pool is the only limit of an
outage, and codes are requested only while the register is ONLINE (the automatic request also
needs the shift OPENED, nothing undelivered and no document in flight;
`services/offline_sync/auto_replenish.rs`). When the link drops the register has roughly its
minimum — it asks again when its free codes fall to it — so size the MINIMUM to the outage.

A register just taken into work does not wait for its first shift: with the automatic request on
(the default; `[offline] auto_replenish_codes = false` turns it off) the running service asks for codes ONCE, with the shift still closed,
right after a register is added to it (`add-fn` + `add-operator`, or the settings page) for which the
tax service, asked for its latest check, holds no document — and right after `adopt-register` has
adopted one («Прийняти касу з ДПС» / «Прийняти касу заново»; the answer of the action says how many
codes came, or why none). Same minimum, batch and other conditions as above; the journal rows are the
automatic request's own with `"cause": "after_register_added"` / `"after_adoption"`, and an Info row
`OFFLINE_CODES_AFTER_TAKEN_NOT_ASKED` with `why` when nothing was asked. The attempt is not repeated:
after a refusal, a restart in between, or an adoption with the service stopped, the codes come with
the first shift opened online, or by hand (`prro admin request-offline-codes`, «Запросити
офлайн-коди»).

The numbers:

- every document issued offline takes one code: the session's start document, each sale, return,
  service cash in / out and cash advance, an offline shift open, and the Z;
- minimum (`min_offline_codes` per register, else `[offline] auto_replenish_min_free`, default 50)
  ≥ documents of the busiest shift + 2 (the start document and the Z) + 1 if a shift may be opened
  offline. Were the post-Z lockout above lifted one day, this would become
  (documents a day + 2) × days without a link;
- batch (`max_offline_codes` per register, else `auto_replenish_batch`, default 500) must be ABOVE
  the minimum (otherwise nothing is asked by the service itself): a register's own numbers that are
  not, judged as they are in force, are refused where they are saved
  (`OFFLINE_CODES_BATCH_NOT_ABOVE_MINIMUM`; the settings pages, `add-fn`, `set-offline`). A request a
  person makes without a size asks for the same batch; one request asks for at most 2000 codes — the
  gateway's own clamp (`config::OfflineCfg::auto_replenish` clamps both settings to 1..=2000,
  `auto_replenish::BATCH_CAP = 2000`, and the request builder `transports/dps/t112.rs` clamps
  `SIZE` to 2000, noted there as WebCheck's cap). The tax service's own maximum is not stated in
  the code. A minimum above what one request brings needs several requests while online.

A code printed on a receipt that will never be delivered (ruled «not accepted», or cancelled behind
such a one) is never used again, but the tax service keeps returning it in every answer, inside the
number asked for. So every request, manual or automatic, asks for the usable codes wanted plus these
dead ones, at most 2000 (`wanted`, `dead_codes` and `asked` in the request's journal rows). When even
2000 would leave the register at or below its minimum, the service asks for nothing by itself and
writes one warning, `OFFLINE_CODES_POOL_CANNOT_BE_FILLED`, until the numbers change — lower the
minimum.

**A code request whose answer was lost** (manual or automatic). A code request is a link of the
tax service's chain: if it processed the request and the answer was lost, its tip is the request
while the register's chain is not, and the next document would earn `-12`. Nobody has to act:

- at once, in the same call, the service asks the tax service's latest check (`lastChk`):
  - it IS the request → the register's chain seed moves to the request (as a granted answer would
    have moved it; witness `T112_CONFIRMED_LATE` in `chain_seed_transitions`), journal
    `OFFLINE_CODES_REQUEST_CLEARED` with `"outcome": "processed"` (Info). No codes arrived with it:
    the next request brings them (the tax service hands out its whole unused stock again);
  - it is what the register's chain ended with → only once the held resolver's resend gap
    (`HELD_RESEND_MIN_GAP_SECS`: the longest request deadline + 1 minute) has passed since the loss
    is that proof: `OFFLINE_CODES_REQUEST_CLEARED`, `"outcome": "not_processed"`, nothing else
    changes. Earlier the tax service may still be processing the request, so nothing is written and
    the request waits for its check (the question right after the loss is always inside the gap);
  - no answer, or anything else → nothing is written and the request WAITS FOR ITS CHECK: the
    register's status says `CODES_REQUEST_PENDING_CHECK` («очікує перевірки»);
- a restart while it waits: the start's tip guard asks the tax service's latest check anyway, and
  settles the request with that very answer before it judges the tip — processed, the guard passes
  (no `TIP_GUARD_STALE_LEDGER` block for this cause any more); unanswered, the guard defers as for
  any unanswered question and the request keeps waiting. A register an earlier version BLOCKED for
  this cause (`MISMATCH`) is lifted the same way by the next start's recheck of the block, or by
  «Перевірити в ДПС» / `prro admin recheck-tip`;
- while it waits, every next code request asks first and is sent only once that is settled;
  otherwise it is refused `CODES_REQUEST_PENDING_CLEAR` — nothing signed or sent, nothing written
  (`prro admin request-offline-codes`: exit as for a failed request; try again later). The
  automatic request does the same on each of its passes after its back-off, writes no row for a
  pass that could not ask, and requests codes as soon as it is settled;
- while it waits, the next document issued ONLINE (a sale, a Z, the automatic Z) asks first as well,
  before it is signed: settled, the document is accepted (journal row `"trigger":
  "before_document"`). The question never refuses the document: unanswered again, or showing the old
  tip too soon after the loss, the document goes out as it is — and earns `-12` only if the tax
  service did process the request (or processes it in between). A document issued offline does not
  ask;
- that document's own answer lost as well: the register stops over it, and the tax service's latest
  check is the request. For a sale, a return, service cash or a cash advance nobody has to act: the
  service sends it once more, and when the tax service refuses it naming exactly that request, the
  document is `REJECTED` (never registered), the register works again, and the cash program rings the
  receipt again under a new key — its old key answers `422`, as after any refusal (journal
  `HELD_REFUSED_BEHIND_OWN_REQUEST`, a WARNING). Any other refusal, a shift opening or a Z held so,
  and a receipt a Z has already counted are a person's: rule them "not accepted";
- `"outcome": "already_there"`: the register's chain seed had got to the request's hash another way
  (an operator's reseed to the tip the tax service named) — settled, nothing asked, nothing moved;
- what still refuses it: an undelivered offline backlog (drain first) and a document in flight —
  the same preconditions as a request. A document the tax service accepts after the lost request
  also settles it (the two chains met again);
- offline documents issued while it waits were chained past the request. The service's own drain
  asks before it sends the first of them:
  - the latest check IS the request → all of them are put onto it and signed again, each with the
    key of the cashier who signed it, in one step (`OFFLINE_TAIL_RECHAINED`, a WARNING; the request
    is settled with it, `"trigger": "before_drain"`), and delivered in the same run. Content,
    numbers, offline codes and times stay as printed; only the document's own hash differs from
    the paper, and a reprint shows the new one — the printed one is in that journal row;
  - no answer, or an answer whose content cannot be read → nothing is sent in this tick
    (`OFFLINE_DRAIN_SKIPPED_TIP_NOT_READ`): once a document's bytes have left it can never be put
    onto another tip. The register goes back to selling offline (`OFFLINE_DRAIN_INTERRUPTED`,
    `cause` `nothing_may_be_sent`, §3.5): a sale made meanwhile joins the same documents. The
    drain asks again when its back-off passes (§5) and the return-online probe has brought the
    register back; answered, all of them are delivered in one run;
  - anything else → nothing is re-chained, the documents go as they are;
  - the request is the latest check but the documents may not be signed again → nothing is sent
    (`OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED`), the register sells offline the same way. `code`
    `SIGNER_UNAVAILABLE`: load the key of the cashier the row names the document of — the next due
    drain goes on by itself; `INPUTS_DIFFER`: the register's tax number was changed since the documents
    were issued — put it back; `BYTES_HAVE_LEFT` / `UNEXPECTED_DOCUMENT` / `DELIVERY_UNRESOLVED`:
    a document of the tail was already sent once or is held — support;
  - after a «not accepted — deliver the rest» ruling (§3.5) the drain asks the same question with no
    code request lost: the latest check is what stood before the document given up → the documents
    are put onto it the same way; the other three answers as above;
- a restart before that drain: the tip guard finds the tax service's latest check to be this very
  request and leaves the register to the drain (`TIP_GUARD_DEFERRED_OWN_REQUEST`, no block). A
  register an earlier version BLOCKED in that state is lifted by the next start (or by
  «Перевірити в ДПС» / `prro admin recheck-tip`), the row's `matched_by` =
  `OWN_OUTSTANDING_REQUEST`, to `GOING_ONLINE` — the drain goes on from there;
- the journal row of the loss, `OFFLINE_CODES_REQUEST_AMBIGUOUS` (Critical), records the request's
  hash (`request_sha256`) and the seed it was built on (`built_on_seed`). A row written before this
  version carries neither and waits for nothing;
- the same row with `"cause": "process_died"`: the request left and its outcome never got on record —
  the service ended inside the call (a power cut, a kill), or it lived on but the database refused
  the write (the codes of a granted request could not be stored: they are not lost, the next request
  brings them). Every request leaves `OFFLINE_CODES_REQUEST_INTENT` (Info) before it is sent; an
  intent with no later row of the same `request_sha256` is such a request. The row is written by
  whichever comes first — the next start, the next code request, or, when the service lived on, the
  next document or a «Перевірити в ДПС» — so its time is NOT the time of the loss: that is the
  intent's. A start writes it before its tip guard asks the latest check, so the request explains the
  tax service's tip and the register is not blocked (the link down: the drain or the next online
  document settles it). Nobody has to act: it is settled as any lost answer above. If the service had not ended,
  look for why the database refused the write (disk space, the service's log).

---

## 7. Related documents

- `docs/superpowers/plans/2026-05-25-m4-ingress-plan.md` §3 W2 — W2 plan + review-gated acceptance items (HIGH-PR90-01, MED-PR90-01, MED-PR90-02, MED-PR90-03, MED-PR90-04, LOW-PR90-01, LOW-PR90-02)
- `docs/superpowers/plans/2026-05-24-m3b-w12-post-closure-hardening.md` — hardening plan (8 RECs)
- `docs/superpowers/specs/2026-05-25-w12-post-hardening-review-findings.md` — review findings (CONCERN/GAP/TD registry)
- `docs/superpowers/specs/2026-05-25-w12-tiered-hold-degradation.md` — Tiered degradation spec (REC-1 + Tier 3)
- `docs/LEGAL_INVARIANTS.md` — fiscal-correctness invariants reference
