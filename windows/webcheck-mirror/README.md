# WebCheck mirror

The gateway side of the parallel-run rig. The tee (`windows/webcheck-tee`) records every call
1C makes to WebCheck; this program reads that record and turns each fiscal call into the
command our gateway would receive for the same operation — on a **test** fiscal number.

```
1C ─► tee ─► WebCheck ─► DPS                     (production, untouched)
       │
       └─► spool\calls-YYYYMMDD.jsonl ─► mirror ─► local gateway (TEST fiscal number) ─► DPS
```

Two commands: `translate` shows what would be sent and why some calls would not be;
`run` sends it to the gateway and journals what the gateway answered.

## Use

```
prro-webcheck-mirror translate --fn-map 4000000001=4000162280 calls-20261207.jsonl
prro-webcheck-mirror translate --summary --fn-map 4000000001=4000162280 calls-*.jsonl
```

| Option | |
|---|---|
| `--fn-map PROD=TEST` | The fiscal number in the spool → the test fiscal number of the gateway. Repeatable. **A call for a number that is not listed is never mirrored**, so an empty mapping mirrors nothing. |
| `--gateway-map TEST=URL` | `run` only. The gateway serves each of its registers on a port of its own: this gives ONE register its address when it is not the `--gateway` one. Repeatable — one mirror can then feed several registers. |
| `--pay-map ID=TYPE` | WebCheck payment-form id → `CASH`, `CASHLESS_1`, `CASHLESS_2`, `CASHLESS_3`, or `FORM:n` (the gateway's payment form number n, 1..99). The four forms both sides ship by default map without it: 1 cash, 2 card → `CASHLESS_1`, 3 credit → `CASHLESS_2`, 4 certificate → `CASHLESS_3`. Use it when a register's forms differ. A form beyond the fourth is mapped by number — `--pay-map 5=FORM:5` — once the gateway has that form (`prro admin add-payment --fn … --pay-index 5 --name …`). |
| `--summary` | Print only the counts. No receipt content — this output can be shared. |

Without `--summary` the output is one JSON line per fiscal call and **contains the receipts**
(goods, sums, cashier tax numbers). Like the spool, it stays on the register PC.

A summary looks like this:

```json
{"summary":{"ignored":412,"mirror:FiscalReceipt":187,"mirror:OpenShift":1,"mirror:ReportZ":1,
 "not_mirrored:NON_NUMERIC_ITEM_CODE":23},"unreadable_lines":0}
```

## Sending: `run`

```
prro-webcheck-mirror run --gateway http://127.0.0.1:8080 ^
    --state mirror.state.json --journal mirror.journal.jsonl ^
    --fn-map 4001252340=4001601370 --cashier-map 3098304973=3685909053 ^
    --follow  "%ProgramData%\PrroWebCheckTee\spool"
```

Every recorded call that translates into gateway commands is POSTed to
`<gateway>/v1/ingress/webcheck`, in the order it was recorded. Without `--follow` it makes one
pass and exits; with it, it keeps watching the folder (once a second) until stopped.

| | |
|---|---|
| Order | A call the gateway cannot be reached for **stops the run** (exit 2). Nothing is sent ahead of it; the next start resumes at that call. |
| Nothing twice | Each call goes under the key `wcmirror:<ts>:<pid>:<n>` of its spool line. Sent again, the gateway replays its own answer — same document, same fiscal number. |
| Progress | `--state`: lines done per spool file and who has the shift open, rewritten after every call. If the file is lost, everything is sent again under the same keys — harmless, see below. |
| Unfinished line | A last line without its line end is the tee mid-write; it waits for the next pass. |
| HTTP 202 | "Accepted, still working": asked again with the same key (5 times, 2 s apart), then treated as unreachable. |
| Cash before Z | When 1C passes `shiftCashInOut="1"`: the gateway is asked what its drawer holds (`X_REPORT`) and exactly that is taken out (`SERVICE_OUT`) — the gateway's amount, not WebCheck's. |
| `--cashier-map A=B` | Send cashier `A` of the spool as cashier `B`. For a rehearsal where the gateway holds another cashier's key than the one 1C works under. |
| `--heartbeat-dir DIR` | Keep `DIR\webcheck-mirror.heartbeat.json` up to date for the gateway's telemetry — see **Heartbeat** below. No default: without it nothing is written. A folder that cannot be created refuses the run at start. |
| `--include-refused` | **Rehearsal.** Also send the calls WebCheck answered `false` to — for a stand where WebCheck itself cannot work (WebCheck 6.0.8 cannot reach the DPS *demo* server at all: the server takes TLS 1.3 only, WebCheck's gRPC library speaks 1.2 at most). Such calls are journalled as `rehearsal` with `webcheck_accepted: false` — they are 1C's real calls run through the gateway, not a comparison. A call that threw is still never sent. |

**The journal** (`--journal`, one JSON line per fiscal call) is the result of the parallel run:

```json
{"ts":"…","pid":777,"n":5,"verb":"FiscalReceipt","result":"match",
 "steps":[{"command_type":"SELL","idempotency_key":"wcmirror:…:5","http":200,"ok":true,
           "document_state":"ACK","fiscal_id":"Lgk5NYShL0I"}],"notes":[]}
```

`result` is `match` (WebCheck accepted the call and so did the gateway, every step),
`diverged` (the gateway refused at some step — `error_code` says why) or `not_mirrored` (see
the codes below). The journal carries the kinds of commands, their keys and the gateway's
verdicts — **no receipt content**.

A replay of a shift that is already closed (after a lost state file) issues nothing new, but
shows that shift's X reports as `diverged`: an X report is a read, not a document — the gateway
answers it for the state it is in now (`NO_OPEN_SHIFT`), it does not replay the old answer.

## Heartbeat

With `--heartbeat-dir "%ProgramData%\PrroWebCheckTee\companions"` (the folder the tee keeps its
own heartbeat in) the mirror keeps `webcheck-mirror.heartbeat.json` there: alive, counters,
the newest 20 errors, where it runs. The file contract — shape, atomic replacement, staleness —
is [`docs/operations/companion-heartbeat.md`](../../docs/operations/companion-heartbeat.md).

| | |
|---|---|
| When | At start; every 30 s from a thread of its own (a call to the gateway may block for minutes); at once after an error; a last time when the run ends by itself, with `stopped: 1`. A killed mirror goes stale. |
| How | Written whole to `webcheck-mirror.heartbeat.json.<pid>.tmp` in the same folder, flushed, renamed over the file. A reader never sees half a file. |
| Never in the way | A failed write is counted (`heartbeat_writes_failed`) and tried again; it never stops the mirror. |

Counters: `match`, `diverged`, `rehearsed`, `not_mirrored` and `not_mirrored.<CODE>`, `ignored`,
`unreadable_lines` (as in the journal); `commands_posted` (every POST, repeats included),
`retries`, `gateway_5xx`; `spool_lines_pending` (complete spool lines not dealt with yet — how far
behind the tee); `state_writes_failed`, `journal_writes_failed`, `heartbeat_writes_failed`;
`passes`; `stopped`.

Error kinds (a fixed set):

| Kind | When |
|---|---|
| `gateway_unreachable` | The gateway did not answer a command after every retry — the run stopped there. |
| `gateway_5xx` | The gateway answered HTTP 5xx; journalled as a divergence, the run goes on. |
| `spool_unreadable_line` | A complete spool line that is not a valid spool line — skipped. |
| `spool_newer_format` | A spool line of a newer format — the run stopped there. |
| `spool_read_failed` | The spool folder or a spool file could not be read. |
| `state_read_failed` | The state file could not be read, or is damaged. |
| `state_write_failed` | The state file could not be written. |
| `journal_write_failed` | The journal could not be appended to. |
| `translation_gap` | WebCheck accepted a call the translator cannot read: a code of the last row of the table below. |
| `panic` | The mirror panicked — where and why, recorded by a panic hook before it dies (best effort). |

An error's `text` can carry call identities and file paths; the gateway forwards it only under
the operator's extended-diagnostics consent. `rss_bytes` is `null` on Windows: reading it needs a
system call this crate cannot make without `unsafe`, which it forbids.

## What is translated

| WebCheck call | Gateway command | Notes |
|---|---|---|
| `OpenShift` | `SHIFT_OPEN` | The cashier is `OperatorID` — the cashier's tax number. It is remembered as the shift's cashier. |
| `FiscalReceipt`, `operationtype=0` | `SELL` | Lines, derived discount/markup, payments, total. |
| `FiscalReceipt`, `operationtype=1` | `RETURN` | The reference to the original receipt (`idcancel`) is WebCheck's fiscal number of the sale; the gateway is given ITS OWN number of the same sale (`return_check_number`). The two are paired when both sides issued the sale: the gateway's number comes from its answer; WebCheck's from the `CheckID` of the `StatusBarXML` 1C asks next (COM object) or from parameter 5 of the add-in's `ProcessCheck` call itself (add-in). A return of a sale that was not mirrored (sold before the mirror ran, or more than 5000 receipts ago) is sent without a reference, noted on the line. |
| `ReportX` | `X_REPORT` | |
| `ReportZ` | `Z_REPORT` | Sent under the `OperatorID` 1C named (WebCheck itself ignores it and signs as the shift's opener). If `shiftCashInOut="1"`: first "take all cash out", as WebCheck does. Closes the remembered shift. |
| `CashInOut` | `SERVICE_IN` / `SERVICE_OUT` | `SumIn` is tested first, as in WebCheck. |
| `EPZtoCash`; `FiscalReceipt`, `operationtype=-8` | `CASH_ADVANCE_EPZ` | A cash advance against a card: the card's payment form (`paymentid`, mapped like any payment — it must land on a non-cash form of the gateway), the sum handed out, and the terminal's requisites, which the gateway requires. The receipt form (what WebCheck builds from `EPZtoCash` itself) must have exactly one payment with a sum. |
| everything else | — | Status reads, settings, dialogs: ignored. |

**Both ways into WebCheck are understood.** When 1C uses the equipment driver
(`AddIn.vk_WebCheck`), the tee records `AddIn.Call` lines. The add-in itself converts 1C's
driver-format parameters into the XML above and writes it back into its parameters, so the
mirror takes that XML from the recorded after-call parameters and translates it exactly as
above — add-in methods 5 `OpenShift`, 6 `CloseShift` (→ `ReportZ`), 7 `CashInOutcome`
(→ `CashInOut`), 14 `ProcessCheck` (→ `FiscalReceipt`, or `EPZtoCash`), 18 `PrintXReport`
(→ `ReportX`); the numbers are those of WebCheck 6.0.8. In the summary such calls are counted
as `mirror:<call> (add-in)`.

Receipts carry no cashier in WebCheck: every command after `OpenShift` goes under the shift's
cashier until the Z report.

A call WebCheck itself refused (returned `false` or threw) is never mirrored: no document was
made on the production side.

## What is not translated — and is counted instead

The rule: where a call cannot be translated **faithfully**, nothing is guessed. The call is
reported as `not_mirrored` with a code. The counts per code over real days are a result of the
parallel run in their own right: they measure how much real traffic the gateway's ingress
cannot express today.

| Code | Meaning | Whose limit |
|---|---|---|
| `NON_NUMERIC_ITEM_CODE` | The line's `code` is not a number. The gateway's item code is numeric and mandatory. | gateway |
| `SERVICE_RECEIPT_NOT_MAPPED` | `operationtype` +8 — WebCheck accepts it, but what document it means is not established. | mirror |
| `EPZ_ON_CASH_FORM` | A cash advance whose payment form maps onto the gateway's cash form. | configuration |
| `EPZ_NO_TERMINAL_DATA` | A cash advance without the terminal's requisites (or with `--drop-acquirer-slip`): the gateway cannot make the document without them. | gateway |
| `EPZ_MALFORMED` | A receipt of `operationtype=-8` that has no payment with a sum, or more than one. | — |
| `ADVANCE_LINE_NOT_MAPPED` | A line with `avans`. | mirror |
| `PAYMENT_FORM_NOT_MAPPED` | A payment form id that is not in `--pay-map`. | configuration |
| `FN_NOT_MAPPED` | A fiscal number that is not in `--fn-map`. | configuration |
| `NO_SHIFT_SEEN` | The spool has no `OpenShift` for this register before the call (recording started mid-shift). | — |
| `TOO_PRECISE` | A price or sum with more than 2 significant decimals (quantity: 3). WebCheck would round; which way is not guessed. | mirror |
| `MODE_SWITCH_NOT_MIRRORED` | `OnlineToOffline` / `OfflineToOnline`: the gateway decides its mode itself. | by design |
| `WEBCHECK_REFUSED` | WebCheck did not accept the call. | by design |
| `BAD_NUMBER`, `BAD_LINE`, `BAD_PAYMENT`, `TAX_GROUP_UNKNOWN`, `OPERATION_TYPE_UNKNOWN`, `XML_NOT_WELL_FORMED`, `UNEXPECTED_ROOT`, `MISSING_FN`, `MISSING_OPERATOR`, `NO_ARGUMENT`, `NO_AMOUNT` | The call does not look like what WebCheck accepts. Should not happen for a call WebCheck accepted; if it does, the translator has a gap. | mirror |

Known simplifications of what IS sent:

- The tax group is WebCheck's own group number (А=1, Б=2, В=3, ГА=4, ГБ=5, ДА=6, Е=8, Ж=9, З=10,
  К=11, Л=12). The excise groups 4–6 go as plain numbers too: sales with each of them, an excise
  stamp and a UKTZED code were accepted by the DPS demo server on 2026-12-07.
  What rate that number means on the gateway side is the register's tax mapping there.
- **Weighed goods:** quantity × price is rounded half-up to the kopeck — the rule the gateway
  applies to the line it is sent — and whatever 1C charged below or above that is the line's
  discount or markup, so the gateway's "full price − discount" is exactly 1C's `sum`.
- Header and footer text lines, the amount tendered (`smb`) and cash rounding are not sent.
- **The bank terminal's requisites** (`<l pa pb pc pd pe psnm rrn pf>`: acquirer, terminal, kind
  of operation, masked card number, authorisation code, payment system, RRN, commission) ARE
  sent, on every non-cash payment of the receipt, as the gateway's `acquirer_slip` (named by
  the gateway's own payment form: CASHLESS_1..3 = forms 2..4). A gateway built before it learned
  to carry them on an ordinary sale refuses such a receipt whole (`ACQUIRER_SLIP_DEFERRED`); for
  such a gateway `--drop-acquirer-slip` sends card receipts without them, with a note.
- Idempotency key = `wcmirror:<ts>:<pid>:<n>` of the recorded call, so replaying a spool
  repeats the same keys.

## Build and test

A standalone package — not a member of the gateway workspace under `rust/`.

```
cd windows/webcheck-mirror
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release      # target\release\prro-webcheck-mirror.exe on Windows
```

## Verified / not verified

Verified (2026-12-06):

- 36 tests on Linux and on Windows (`x86_64-pc-windows-msvc`), locally and in CI: each
  translation pinned as exact JSON; every `not_mirrored` code; the add-in path; the program
  driven as a binary.
- The seven command kinds the mirror produces were fed once to the gateway's real request
  types (`CanonicalCommand`, `deny_unknown_fields`, then `to_canonical_fiscal_command`): all
  parsed and mapped, with the totals the mirror computed. This was a one-off check with a
  throwaway test — it is **not pinned in CI**.

- `run`, end to end, on 2026-12-06: an invented day (shift open, cash in, a sale, a weighed
  line, a receipt WebCheck refused, X, Z with "take all cash out") through the real gateway to
  the DPS demo server. Five documents, all `ACK`; the weighed line and the refused receipt not
  sent; a second run sent nothing; a run with the state file deleted re-sent the same keys and
  the gateway issued nothing new; `doctor --live` afterwards: `ledger: IN_SYNC`.

**Not verified:**

- Against a real spool. Every input here is invented from the decompiled WebCheck source; what
  1C actually sends may differ (attribute spelling, extra elements, number formats). The first
  real `--summary` will say.
- `--follow` over hours, and a tee writing while the mirror reads (only the "unfinished last
  line" rule is tested).
- `run` on Windows against a gateway on Windows.
- That `RETURN` totals belong in `return_kopecks` was read off the gateway's mapping, not off
  a return that reached DPS.

Returns and weighed goods (2026-12-07):

- Pairing of receipt numbers and the reference substitution are pinned by tests on invented
  recordings, for both ways 1C reaches WebCheck: through the COM object the number comes from
  the `CheckID` of the next `StatusBarXML`; through the add-in from parameter 5 of
  `ProcessCheck`, in the same call (`vk_WebCheck.cs:915`).
- Checked against the REAL recording on the register PC: after every fiscal call 1C's next
  call is `StatusBarXML` (5 of 5), and the recorded status answers carry exactly the fields
  of WebCheck's status string, in its order, double-quoted (`ClassFiscal.cs:219` through
  `GetParametrToXML`, `StringXML.cs:2038`) — the same converter that turns `_CheckID=…` into
  the `CheckID` attribute, with the number's underscores restored (`:2058`).
- End to end on the DPS demo server: an invented recording of two weighed sales and a return
  naming the first → three documents `ACK`, the return carrying the gateway's number of the
  sale.
- The DPS demo server does not check the reference: a return naming a receipt number that
  does not exist was accepted as well (2026-12-07). So a wrong pairing would not be caught by
  DPS — which is why the mirror pairs only what both sides issued and otherwise sends no
  reference at all.
- **Still not seen:** a status answer after a receipt WebCheck actually ISSUED — WebCheck
  cannot reach the demo server from this PC, so every recorded receipt was refused and none
  carries a `CheckID`. The first production parallel run will show one.

Heartbeat (2026-12-11, Linux):

- The file's shape; the newest 20 errors; RFC 3339 times; a reader looping while the file is
  rewritten 600 times never sees a torn file (with the rename replaced by a write in place it
  saw ~100 torn reads per run); counters and error kinds after runs against the stand-in gateway
  and the binary's final heartbeat after a pass and after an unreachable gateway; a panic
  recorded with its location.
- **Not verified:** on Windows (CI runs the tests there too, but a reader holding the file
  without delete sharing has not been tried); `--follow` writing it for hours.
