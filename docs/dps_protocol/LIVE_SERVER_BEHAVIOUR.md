# Observed behaviour of the tax service's fiscal server (test protocol)

This page records what the fiscal server **actually answered** in controlled experiments, as
opposed to what the protocol text (`251051_(1).md`, `262576_(1).md`) says it should do. Design
decisions in the write path, the drain and recovery must cite this page (or add an experiment to
it) instead of an untested assumption about the server.

**Scope and caveat.** Every result below was obtained on the tax service's **TEST** server
(`cabinet.tax.gov.ua:9443`), on test registers. Nothing here was run against the production
server. The column "production" in the table says whether a result has also been seen there.

**How to repeat.** The experiments are ordinary ignored tests in
`rust/prro/tests/live_dps_protocol_experiments.rs` (feature `live-dps`). Each one is guarded by
four switches, refuses any address but the test server, needs the register number given twice,
asks the server's state before sending anything, has a hard cap on messages, logs every step,
and always tries to leave the register with a closed shift. One refusal costs a cooldown on the
server's rate limit (`-4`), so runs that expect a refusal are spaced at least five minutes apart.

Rule for this page: one record per experiment — what was sent, what the server answered, what
follows for the gateway, the date. No personal data, key material or passwords; registers are
called "test register A / B / C".

## Summary

| # | Question | Server's answer (test) | Production | Consequence for the gateway |
|---|---|---|---|---|
| E5 | Does "last document" (`lastChk`) lag behind an accepted document? | No: 5 of 5 reads right after acceptance returned the document just accepted | not checked | "The tip is still the predecessor" may be read as "the server did not take our document" |
| E0 | Are the identical signed bytes accepted twice (online sale)? | No: `-12 ERROR_BAD_HASH_PREV`, and `store` names the hash of that very document | not checked | Re-sending the exact bytes cannot register a sale twice; `-12` naming our own hash is proof the server holds the document |
| E10 | The same for an already accepted **offline** document inside a session | No: `-12`, `store` names the document | not checked | A lost answer during the drain is resolved by one re-send |
| E2b | A sale chained from a hash the server never saw | `-12`, `store` names the server's real tip | not checked | The refusal itself tells the server's tip |
| E2 | An offline BEGIN chained from the document **before** the last accepted one | `-12`, `store` names the accepted document | not checked | A BEGIN is chain-checked like any document: the previous hash of offline documents must be set at send time |
| E9 | A sale signed by another registered cashier than the one who opened the shift (senior or ordinary, either way round) | `-2 there can be only one signatory within a shift` | not checked | Every document of a shift except its close is signed by the shift opener's key — also in the drain |
| E9b | A Z report signed by another registered cashier | Accepted — from another senior cashier, from a senior on an ordinary cashier's shift, **and from an ordinary cashier on a senior's shift** | not checked | The server does not enforce the role at shift close. The gateway's rule (only the opener or a senior cashier closes) is the tax service's published guidance and is enforced by the gateway itself |
| E4 | A drain interrupted for 7 minutes, then a document created after the pause, then END | All accepted in order | not checked | Sales may continue while a backlog is being sent; a link drop mid-drain can simply continue offline |
| E6 | A whole shift inside an offline session: BEGIN, offline shift open, offline sale, offline Z, END | All accepted | not checked | A shift can be opened with no connection |
| E3 | A whole offline session (BEGIN, two sales) carrying the previous evening's time, signed and sent 11.4 hours later; then END and Z | All accepted | not checked | Offline documents may be signed when they are sent, hours after the time they carry |
| E19 | A session left open after BEGIN and one sale; 9.8 hours later a sale with the old time signed late, a sale with the current time, END, Z | All accepted | not checked | An interrupted drain is simply continued, even hours later; the server neither closes the session nor asks to start over |
| E12 | Session left without END: (a) online sale, (b) second BEGIN, (c) online Z | (a) `-16`, (b) `-5 go offline in offline mode`, (c) `-16` | not checked | Until END is accepted the register is offline for the server; nothing online-shaped passes |

| E11 | Offline Z and END signed by another senior cashier; BEGIN signed by a non-opener | Z and END accepted; the BEGIN refused | not checked | Inside a shift everything up to its close, the session BEGIN included, is the opener's; the close may be another signer's |
| E13 | Offline codes: the same code twice; codes out of order; a code of an older batch after a new batch was requested | Second use refused; out of order accepted; the older batch stays valid | not checked | A code is single-use, nothing else is enforced; an unused code is not lost by requesting more |
| E14 | A sale dated 5 and 30 minutes in the past (the latter before the shift was opened) and 5 minutes in the future | All accepted | not checked | The server does not police the document's time within half an hour; the gateway's own clock check is the only guard |
| E15 | A Z report with wrong totals (2 sales / 2.00 for 1 / 1.00); a Z with a number 5 too high | Both **accepted** | not checked | The server checks neither Z totals nor the Z number. Their correctness is entirely the gateway's |
| E16 | Local numbers: a gap (1, 3); the same number twice with different content; continuous instead of per-shift; backwards (2, 1) | All accepted | not checked | Local numbering is not enforced by the server |
| E17 | Out of state: a sale with no shift; a second shift open; a Z with no shift | `-15`; `-2 shift is already open`; `-15` | not checked | `-2` is a generic code whose meaning is in the TEXT (compare E9); routing must read the text |
| E18 | A code request while an offline session is open | `-16`, no codes | not checked | Codes can be requested only outside an offline session: the pool must be topped up in advance |
| E26 | Exact copies of one online sale sent at the SAME time on separate connections (2 copies ×7 rounds, 4 copies ×1) | Exactly one copy gets the id in every round; the others: `-3` while the first is being saved, `-12` naming the document's own hash once it is | not checked | Concurrent exact copies cannot register a sale twice either; a `-3` on a copy does not mean "not taken" |
| E28 | A shift open with an EMPTY previous hash (`<MAC></MAC>`) on a register that already has a chain — what a gateway on a fresh database sends first | `-12`, `store` = the server's tip, `chk` empty; nothing changed at the server | not checked | A gateway on a new database for a register the server already knows cannot start by itself: the register must be adopted from the server first |
| E27 | Adoption: the server's last document read into an EMPTY gateway database as the chain tip, then a whole shift through the gateway | Shift open, sale and Z accepted; the gateway's local number 1 accepted as the continuation | not checked | Adoption works; the next Z number is taken from the server's last Z |
| E27b | The same adoption in one step on a database the service never ran on, with a dry run first | Dry run reported what would be adopted without writing; adoption and the shift accepted | not checked | No "start the service once first" step is needed |
| E29 | A sale paid exactly by two forms (cash + another form), through the gateway | Accepted; the Z carried both forms | not checked | Mixed payment works end to end |
| E30 | Sales paid MORE than their total (another form 1.20 on 1.00; cash 0.40 + other 0.70 on 1.00; cash 2.00 on 1.00), no change given | All accepted; the Z, whose payment forms (4.30) exceed the turnover (3.00), accepted | not checked | The server does not compare payments with the receipt total: overpayment and change are entirely the software's responsibility |
| E31–E38 | Cash rounding (the `SMB` / `SMM` / `SMP` / `RM` payment attributes and the Z's `SMIP` / `SMIM` / `SMOP` / `SMOM`) | to be filled after the runs | not checked | to be filled after the runs |
| E51 | An offline session between shifts: BEGIN with no shift open, then END with nothing between them; then an online shift open | All accepted; after the END the register is online, the shift closed, the END is the tip | not checked | A session left with its BEGIN alone is ended by an END like any other, with no shift open; the next shift opens online |
| E52 | A codes request built on the document **before** the last accepted one | `-12`, `store` names the server's tip, `chk` the hash sent; the tip did not move | not checked | A codes request is chain-checked like any document; the refusal names both hashes and moves nothing |
| E54 | An offline-session END with no BEGIN before it | `-5 to online in online mode`; the tip did not move | not checked | The server's idea of the register's mode differs from the gateway's: for the server the register is online already |
| E55 | A second BEGIN carrying the code of an accepted BEGIN | `-16`, empty text | not checked | A reused code is refused with the same `-16` an online receipt gets while an offline session is open (E12): the cause cannot be told from the code alone |
| E56 | A sale formed as an offline document (offline number and code) with no session open; then an online Z | The sale: `-5 offline id in online mode`; the Z, built on the shift open, accepted | not checked | An offline document passes only inside a session; the refused sale is not held by the server |

Planned (records are added as they complete): E20 (revoked key), E21 (cash rounding and change
fields — prepared as E31–E38), E22 (return of an offline receipt), E23 (the protocol's duplicate
cancellation), E24 (a shift older than 24 hours), E25 (an offline session older than 36 hours).

## What the server checks and what it does not (test server, 2026-12-12/13)

- **Checks:** the hash chain (every document, a BEGIN and an exact copy included); one signer per
  shift (BEGIN included); re-use of an offline code; the state of the shift and of the offline
  session.
- **Does not check:** Z totals and Z number; local numbers (gaps, repeats, order); the document's
  time within ±30 minutes; the role of whoever closes a shift; the order of offline codes; for
  offline documents, how long after the time they carry they were signed and sent (11.4 hours
  accepted, E3) and how long an offline session stood idle (9.8 hours, E19); payments against
  the receipt total (overpayment with no change, E30), nor a Z's payment forms against its
  turnover.
- **Checks the start of the chain too:** an empty previous hash is accepted only for a
  register's very first document; on a register with history it is refused like any wrong hash
  (E28).

Everything in the second list is the software's responsibility: the server will not catch a
wrong Z, a skipped number or a clock that drifted by minutes.

## Observations on the production side (read-only requests only)

- **The command API does not see documents registered through the document channel.** For two
  registers that have a last document on the production gRPC channel (the one the gateway uses:
  `sendChkV2` / `lastChk` / `ping` / `statusRro` / `infoRro`), the command API of the tax
  service's own client (`…/fs/cmd`: `Shifts`, `Documents`, `LastShiftTotals`,
  `TransactionsRegistrarState`) answered "no shifts, next local number 1, no totals"
  (2026-12-12/13). They are separate systems. Consequence: the history of a register that works
  through gRPC cannot be read back from the tax service — the gRPC channel offers only the last
  document, the state and the signer list — so a lost local ledger cannot be rebuilt from the
  server; only its tip can be re-anchored.
- The command API limits a `Shifts` request to one calendar month in local time (use the summer
  offset for summer months, or it answers "Запит дозволяється в межах одного місяця").
- A signer's role can differ between the test and the production side for the same register.

## What this changes

1. **"The tax service does not deduplicate, therefore zero re-sends" is not true for an exact
   copy.** The chain check refuses the second copy and names the document's own hash. The
   earlier rule was adopted without a live check; where it still stands in comments and ADRs it
   must be reworded to "a document is never re-BUILT and re-sent; the identical bytes may be".
2. **Offline documents get their previous hash and signature at send time** (owner's ruling on
   `LEGAL_INVARIANTS.md` INV-13, confirmed by E2): a BEGIN signed while the link was down would
   be refused whenever the server had taken the document whose answer was lost.
3. **The signer of drained documents is the shift opener.** A senior cashier's key cannot sign
   another cashier's sales (E9). The opener's key must therefore stay valid until the drain ends.
4. **Server refusals carry information.** `-12` names the tip the server expects; the gateway
   can use it as evidence instead of stopping the register.
5. **A resend of the identical bytes needs no waiting period for safety** (E26): the server
   serialises exact copies even when they arrive together — one is saved, the rest are refused.
   A refusal of a copy (`-3`, or `-12` naming our own hash) is therefore never "the document was
   not taken"; only `lastChk` (or the id in an answer) says what the server holds.

## Records

### E5 — does `lastChk` lag? (2026-12-12)
Shift opened; five sales of 1.00 UAH; after each accepted answer `lastChk` was asked at once
(70–90 ms later). All five returned the sale just accepted, with the same identifier. Shift
closed with a Z. 18 messages. Limits of the evidence: five reads, no load.

### E0 — identical bytes twice, online (2026-12-12)
Shift opened; sale D accepted; the same envelope sent again byte for byte. Second answer:
`-12`, `store` = hash of D. `lastChk` still returned D with its first identifier; no second
fiscal number appeared. Shift closed with a Z. 11 messages.

### E2b — a previous hash the server never saw (2026-12-12)
Shift opened; a sale whose previous-hash field was 32 random bytes. Answer: `-12`, `store` = the
server's real tip (the shift open). Shift closed with a Z. 10 messages.

### E2 — an offline BEGIN chained from a stale hash (2026-12-12)
One offline code requested (after the request the server's tip is the request itself); shift
opened; sale D accepted; BEGIN with the code, chained from the document before D. Answer: `-12`,
`store` = hash of D. Shift closed with a Z. 14 messages.

### E9 — a sale signed by a non-opener (2026-12-12, three runs)
(1) Senior A opens, senior B signs a sale: `-2 there can be only one signatory within a shift`.
(2) Ordinary cashier C opens (accepted), senior A signs a sale: the same `-2`. In both runs the
opener's own Z was accepted.

### E9b — a Z report signed by a non-opener (2026-12-12, three runs)
(1) Senior A opens and sells, senior B signs the Z: accepted. (2) Ordinary cashier C opens and
sells, senior A signs the Z: accepted. (3) Senior A opens and sells, ordinary cashier C signs
the Z: accepted. After each run the server reports the Z's signer as the last signer.
The tax service's published guidance says a cashier other than the opener cannot enter an open
shift and that entering and closing another cashier's shift is the senior cashier's function;
the server does not enforce that distinction at close, the software must.

### E4 — an interrupted drain (2026-12-12)
Three codes requested; shift opened; online sale; BEGIN and offline sale 1 sent at once; 420
seconds with no message; `lastChk`; offline sale 2 created after the pause (its time is later
than the first send); END; Z. Everything accepted in order. 16 messages. A pause of hours is
covered by E19.

### E6 — a shift opened and closed offline (2026-12-12)
Four codes requested; register online, shift closed. BEGIN (local number = server's last + 1),
offline shift open (0), offline sale (1), offline Z (2), END (3) — the numbering of the protocol
text. All accepted; afterwards the register is online and the shift closed. 11 messages.

### E3 — a whole offline session signed hours after its documents' time (2026-12-12/13)
Evening: shift opened, one online sale, the register left with the shift open. Next morning,
11.4 hours later (41 180 s), signed and sent at once: BEGIN carrying the evening's time, two
offline sales 30 and 60 seconds after it, END with the current time, then a Z. Everything
accepted; afterwards the shift is closed and the Z is the last document. 11 messages in the
second half. The server does not compare the signing time with the time in the document. Limits
of the evidence: one run, one gap; a gap beyond the offline limit was not tried (E25).

### E19 — a session interrupted for hours (2026-12-12/13)
Evening: shift opened, BEGIN and one offline sale sent, then nothing — the server reported the
register as not online all night. 9.8 hours later: an offline sale carrying the evening's time
(signed 35 195 s after it), an offline sale with the current time, END, Z. Everything accepted;
afterwards the register is online and the shift closed. 10 messages in the second half.
Together with E4: a drain that stops is not an emergency state — it is continued from where it
stopped.

### E10 — identical bytes twice, offline document (2026-12-12)
Shift opened; online sale; BEGIN; offline sale O1 accepted; the same O1 envelope again: `-12`,
`store` = hash of O1, no new identifier. END and Z accepted. 16 messages.

### E12 — a session without END (2026-12-12, three runs)
After BEGIN and one offline sale were accepted: (a) an online-shaped sale → `-16` (no message);
(b) a second BEGIN with a fresh code → `-5 go offline in offline mode`; (c) an online Z → `-16`.
In each run the END was then accepted and the shift closed with a Z.

### E11 — signers inside an offline session (2026-12-12, two runs)
(1) Shift opened, BEGIN and offline sale by cashier A; offline Z signed by senior B: accepted;
END signed by B: accepted. (2) Shift opened by A; BEGIN signed by B: refused; the shift was
closed with an online Z by A.

### E13 — offline code rules (2026-12-12, three runs)
(1) BEGIN with code 1, sale with code 2, a second sale with code 2 again: the second refused.
(2) Codes c1, c2, c3 in the order received: BEGIN with c3, sale with c1: both accepted.
(3) Batch A of two requested, then batch B of two; BEGIN and sale with batch-A codes: accepted.

### E14 — document time tolerance (2026-12-12, three runs)
A sale whose `<TS>` and envelope time were now −300 s, now −1800 s (earlier than the shift open)
and now +300 s: each accepted; a normal sale and the Z followed.

### E15 — does the server check the Z? (2026-12-12, two runs)
One sale of 1.00. (1) Z claiming 2 sales / 2.00: accepted, the shift closed. (2) Z numbered 5
above the expected number: accepted. After (2) the register's Z numbering has a jump.

### E16 — local numbers (2026-12-12, four runs)
After the shift open (0): sales numbered 1 and 3; 1 and 1 again (different item, correct chain);
k+2 and k+3 (k = the server's last number before the shift); 2 and then 1. Every sale accepted.

### E17 — out of state (2026-12-12, three runs)
A sale with no open shift: `-15`. A second shift open: `-2 shift is already open`. A Z with no
open shift: `-15`.

### E18 — a code request inside an offline session (2026-12-12)
Shift opened, online sale, BEGIN, offline sale; a request for two codes: `-16`, no codes. END and
Z accepted.

### E26 — exact copies at the same time (2026-12-13)

Test register A, one signer. 52 messages, 21 seconds. A shift was opened; in each of 8 rounds ONE
1.00 UAH cash sale was built and signed once, and its copies (envelope hashes compared before
sending) were sent each on its own connection — opened and warmed with one `statusRro`
beforehand — released together by a barrier; then `lastChk`; at the end a Z counting each sale
once.

| Round | Copies | Offset | Answers (ms from release → ms of answer) |
|---|---|---|---|
| 1 | 2 | 0 | id (140) · `-3`, empty text (441) |
| 2 | 2 | 0 | `-3` (80) · id (79) |
| 3 | 2 | 0 | id (78) · `-3` (351) |
| 4 | 2 | 0 | `-3` (80) · id (79) |
| 5 | 2 | 0 | id (80) · `-3` (92) |
| 6 | 2 | 20 ms | id (81) · `-3 incorrect hash` (22 → 102) |
| 7 | 2 | 100 ms | id (81) · `-12 ERROR_BAD_HASH_PREV store <the document's own hash> chk <its predecessor's hash>` (102 → 142) |
| 8 | 4 | 0 | `-3` (86) · `-3` (88) · id (86) · `-3` (86) |

After every round `lastChk` showed the document with the id the winning copy was given. The Z was
accepted; the register was left closed.

Reading: the server never issued two ids (8 rounds, 18 copies). A sale takes about 80 ms to
process; a copy that arrives inside that time loses with `-3` (the save did not go through —
without text, or `incorrect hash` when the first copy had already moved the tip), and a copy that
arrives after it is refused by the chain check exactly as in E0. In `-12`, `store` is the server's
tip and `chk` is the previous hash the refused document presented. Limits of the observation: the
test server, one register, online sales only, copies released from one process.

### E28 — an empty previous hash on a register with history (2026-12-13)
Test register A, shift closed, online, last document a Z. One shift open sent exactly as the
gateway's first document on an empty database: `<MAC></MAC>` empty, local number 0, ServiceChk.
Answer: `-12 ERROR_BAD_HASH_PREV`, `store` = the server's tip (the same hash `lastChk` gives),
`chk` empty (the presented hash). Afterwards the shift was still closed and `lastChk` returned
the same Z with the same id. 7 messages, 1 document.

### E27 — adoption into an empty database, then a shift (2026-12-13)
A new gateway database for test register A (register and cashier added locally). The register
was adopted from the server: the gateway read the last document (`lastChk`), took its hash as
the chain tip, recorded the adoption and set the next Z number to the server's last Z + 1. Then,
through the gateway's ingress: shift open, a 1.00 UAH cash sale, Z — all accepted. Afterwards
the shift was closed, the register online; a restart of the service passed the tip check. The
adopted tip equalled the `store` the server had named in E28. Found on the way: on a database the
service had never run on, the adoption refused until the service had started once (fixed, E27b).

### E27b — adoption in one step, with a dry run (2026-12-13)
A new database the service had never run on. The dry run listed every check as passed, read the
server's last document (envelope and content readable), and said what the tip and the next Z
number would become, writing nothing. The adoption itself then succeeded, and a shift (open, a
1.00 UAH cash sale, Z) was accepted with no warning in the service log.

### E29 — two forms of payment on one sale (2026-12-13)
Through the gateway: shift open; a 1.00 UAH sale paid 0.40 cash + 0.60 by another form (type 1);
Z. All accepted; the sale carried two payment rows and the Z both forms.

### E30 — payments above the receipt total (2026-12-13)
Through the gateway, one shift, three 1.00 UAH sales paid: (A) another form 1.20; (B) cash 0.40 +
another form 0.70; (C) cash 2.00. No change was computed (no `RM`). All three accepted; the Z —
cash 2.40, other 1.90, i.e. 4.30 of payment forms against 3.00 of turnover — accepted. The server
checks neither a receipt's payments against its total nor a Z's forms against its turnover. The
gateway at the time also accepted the overpayment unchanged; that is being corrected on the
gateway's side.

### E31–E38 — cash rounding (to be filled after the runs)
Prepared, not run. Each experiment is one shift (open → the documents → Z) on a test register;
the documents are built by hand in the production builder's shape (the builder cannot write
`SMB` / `SMM`), the goods carry no tax group (as every experiment sale), and a refused document
does not stop the shift: the Z is still sent, and a refused Z is followed by a plain correct one.
- E31: 50.51 paid cash `SM=5050 SMB=5051 SMM=1`; 50.57 paid cash `SM=5060 SMB=5057 SMP=3`; Z
  with `SMIP=3 SMIM=1`, cash 101.10.
- E32: the same rows with wrong arithmetic (`SMM=5`; `SM=5040` with `SMB=5051 SMM=1`).
- E33: 50.51 = another form 30.00 + cash `SM=2050 SMB=2051 SMM=1` (`SMB` = the cash part before
  rounding; a switch sends 5051 instead).
- E34: the format's change example: 565.55, 600.00 handed over, `SMB=56555 SMP=5 RM=3440`.
- E35: a Z with no `SMIM` after a rounded-down sale. E36: a Z with `SMIM=-1`.
- E37: a rounded-down sale and its rounded return (`SMB=5051 SMM=1`, no `RM`); Z with `SMIM=1
  SMOM=1`.
- E38: a receipt whose `<E SM>` differs from its line (150.00 and 50.00 on a 100.00 line).
- No read of the server's own shift totals exists on the test server (the gRPC service has none;
  the command API with `RNDSUM` / `NORNDSUM` is production-only).

Results: to be filled after the runs.

### E51 — an offline session of a BEGIN and an END, between shifts (2026-12-22)
Shift closed; offline codes requested: served. BEGIN sent with no shift open: accepted. END sent
right after it, with nothing between them: accepted; the server then reports the register online
and the shift closed, and the END is the last document. An online shift open after that END:
accepted, and its Z without sales: accepted. Not verified: the same with a session opened long ago
(the BEGIN here was 3 minutes back); an offline shift open, an offline Z and END with no sale,
inside one session; the production server.

### E52 — a codes request on a stale tip (2026-12-24)
Test register B, key 1. Online shift open D1 and online Z D2: accepted. A codes request built on
D1's hash (stale: the tip is D2): refused, `-12`, text
`ERROR_BAD_HASH_PREV  store <the tip, D2's hash> chk <the hash sent, D1's>`. `lastChk` after it
still shows D2. The server checks a codes request against the chain like any document and names
both hashes; the refusal does not move the tip. Not verified: the production server.

### E54 — an END without a BEGIN (2026-12-24)
Test register B, key 1. One offline-session END built on the tip, with no BEGIN before it:
refused, `-5`, text `to online in online mode`; the tip did not move. See "The `-5` family" below.
Not verified: the production server.

### E55 — how a reused offline code is refused (2026-12-24)
Test register B, key 1. A codes request (size 3) at a closed shift: accepted, 85 codes returned —
the register's whole unused stock. Offline session BEGIN with code c1: accepted; its END at once:
accepted. A second BEGIN carrying the same code c1: refused, `-16`, EMPTY text. A reused offline
code is refused with `-16` and no text — the same code the server gives an online receipt while
an offline session is open (E12) — so the cause cannot be told from the code alone. Not verified:
the production server.

### E56 — an offline document outside a session (2026-12-24)
Test register B, key 1. A codes request: accepted, 84 codes returned, the list starting with the
SECOND code of E55's list — the first was spent by E55's accepted BEGIN: a code leaves the
server's stock only with an accepted document. Online shift open: accepted. A sale formed as an
offline document (offline number and code) with no session open: refused, `-5`, text
`offline id in online mode`. 310 seconds later an online Z without sales, built on the shift
open: accepted — the sale was not held. See "The `-5` family" below. Not verified: the production
server.

### The `-5` family (E12, E54, E56)
`-5` means "the server's idea of the register's mode differs"; the text says how:
`go offline in offline mode` — a second BEGIN (E12); `to online in online mode` — an END with no
session (E54); `offline id in online mode` — an offline document with no session (E56).

### Side observations
- A code request for N codes may return many more than N (89 were returned for 6): apparently
  the register's whole unused pool. To be pinned down in E13 / E18.
- After a code request the server's tip is the request itself (already known; seen again).
- A register with no documents at all returns no readable last document.
