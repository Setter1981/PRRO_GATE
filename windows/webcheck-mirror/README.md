# WebCheck mirror

The gateway side of the parallel-run rig. The tee (`windows/webcheck-tee`) records every call
1C makes to WebCheck; this program reads that record and turns each fiscal call into the
command our gateway would receive for the same operation — on a **test** fiscal number.

```
1C ─► tee ─► WebCheck ─► DPS                     (production, untouched)
       │
       └─► spool\calls-YYYYMMDD.jsonl ─► mirror ─► local gateway (TEST fiscal number) ─► DPS
```

Four commands: `translate` shows what would be sent and why some calls would not be;
`run` sends it to the gateway and journals what the gateway answered; `reconcile` puts each
shift's Z report of the gateway beside WebCheck's, line by line. The fourth, `answer`, is not part
of the parallel run: it answers 1C in WebCheck's place (**Answering in WebCheck's place** below).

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
| `--advance-form PROD=ID` | The id of the WebCheck payment form an advance payment of a check package is made with on this register, when it is not 4 — the owner added pay forms before the advance form appeared (see **The second entrance**). Repeatable. |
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
    --fn-map 4000000011=4000000012 --cashier-map 3123456789=3987654321 ^
    --follow  "%ProgramData%\PrroWebCheckTee\spool"
```

Every recorded call that translates into gateway commands is POSTed to
`<gateway>/v1/ingress/webcheck`, in the order it was recorded. Without `--follow` it makes one
pass and exits; with it, it keeps watching the folder (once a second) until stopped.

| | |
|---|---|
| Order | A call the gateway cannot be reached for **stops the run** (exit 2). Nothing is sent ahead of it; the next start resumes at that call. (As a service, it waits 20 s and starts again from that call — see **As a Windows service**.) |
| Nothing twice | Each call goes under the key `wcmirror:<ts>:<pid>:<n>` of its spool line. Sent again, the gateway replays its own answer — same document, same fiscal number. |
| Progress | `--state`: lines done per spool file and who has the shift open, rewritten after every call. If the file is lost, everything is sent again under the same keys — harmless, see below. |
| Unfinished line | A last line without its line end is the tee mid-write; it waits for the next pass. |
| HTTP 202 | "Accepted, still working": asked again with the same key (5 times, 2 s apart), then treated as unreachable. With `AWAITS_OPERATOR_RULING` it is an answer: the document waits for a person, asking again does not settle it. |
| HTTP 503 `GATEWAY_UPDATING` / `GATEWAY_STARTING` | "Come back": the gateway is installing a new version of itself, or starting, and recorded nothing. **Not an answer**: the mirror waits as the `Retry-After` header says (taken within 1..60 s; 5 s without a readable one) and sends the same call again under the same key — not a divergence, not `gateway_5xx`, the line not done until the real answer comes; each wait is counted `gateway_busy_waits`. One call waits 10 minutes in all at most (an install takes 10–40 s, a failed one with its rollback a few minutes); past that it is treated as unreachable: the run stops there and the next start sends it again. A service stop during the wait ends it at once; the call is sent at the next start. Any other 503 (`NODE_BLOCKED`, `DPS_UNREACHABLE`, `FN_NOT_PROVISIONED`, …) and any other 5xx is the gateway's answer, as before: journalled, a `diverged` call, counted `gateway_5xx`. |
| Cash before Z | When 1C passes `shiftCashInOut="1"`: the gateway is asked what its drawer holds (`X_REPORT`) and exactly that is taken out (`SERVICE_OUT`) — the gateway's amount, not WebCheck's. |
| `--cashier-map A=B` | Send cashier `A` of the spool as cashier `B`. For a rehearsal where the gateway holds another cashier's key than the one 1C works under. |
| `--heartbeat-dir DIR` | Keep `DIR\webcheck-mirror.heartbeat.json` up to date for the gateway's telemetry — see **Heartbeat** below. No default: without it nothing is written. A folder that cannot be created refuses the run at start. |
| `--server-entrance send\|show` | What to do with the calls 1C makes through WebCheck's server variant (see **The second entrance**): `send` them, the default, or `show` — translate each, write into the journal what would go (`SERVER_SHOW_ONLY`, `would_send`: kind, key, register of each command) and send nothing. The calls of the first entrance are sent either way. What was shown is done with and is not sent later: switch between the two with the shift closed. |
| `--no-reconcile` | With `--follow` (and as a service) the mirror compares each shift it closes by itself — see **Each shift compared by the mirror itself**. This turns that off. A single `run` never compares. |
| `--heartbeat-detail full\|names\|off` | How much of a discrepancy the heartbeat carries off the PC; `full` by default, **for the test period** — see the same section. |
| `--include-refused` | **Rehearsal.** Also send the calls WebCheck answered `false` to — for a stand where WebCheck itself cannot work (WebCheck 6.0.8 cannot reach the DPS *demo* server at all: the server takes TLS 1.3 only, WebCheck's gRPC library speaks 1.2 at most). Such calls are journalled as `rehearsal` with `webcheck_accepted: false` — they are 1C's real calls run through the gateway, not a comparison. A call that threw is still never sent. |

**The journal** (`--journal`, one JSON line per fiscal call) is the result of the parallel run:

```json
{"ts":"…","pid":777,"n":5,"verb":"FiscalReceipt","result":"match",
 "steps":[{"command_type":"SELL","idempotency_key":"wcmirror:…:5","http":200,"ok":true,
           "document_state":"ACK","fiscal_id":"Lgk5NYShL0I"}],"notes":[]}
```

`result` is `match` (WebCheck accepted the call and so did the gateway, every step),
`diverged` (the gateway refused at some step — `error_code` says why) or `not_mirrored` (see
the codes below). A call through WebCheck's server variant also has `"entrance":"server"`. The
journal carries the kinds of commands, their keys and the gateway's verdicts — **no receipt
content**.

A replay of a shift that is already closed (after a lost state file) issues nothing new, but
shows that shift's X reports as `diverged`: an X report is a read, not a document — the gateway
answers it for the state it is in now (`NO_OPEN_SHIFT`), it does not replay the old answer.

## The shifts' totals: `reconcile`

```
prro-webcheck-mirror reconcile --gateway http://127.0.0.1:18080 --journal mirror.journal.jsonl ^
    [--date 2026-12-17 | --last] 4000000011=4000000012 "%ProgramData%\PrroWebCheckTee\spool"
```

`run` answers "did the gateway accept each call"; `reconcile` answers what the decision rests
on — **do the totals agree**. For each shift the WebCheck register closed that day (`--last`,
the default: its last day in the recording) one table, WebCheck / gateway / difference
(gateway − WebCheck): the Z number of each side (shown, not compared — two registers, two
counts); receipts (sales, returns); turnover, VAT and excise per tax group, sales and returns;
sums per payment form, in and out; service deposit and withdrawal; cash handed out against a
card (when there was any); cash in the drawer. Then `Підсумок: EQUAL` or
`Підсумок: DIFFERS (n lines)`; a shift that cannot be compared says why
(`Не звірено: …`, `Підсумок: NOT COMPARED`); a shift still open is one line, "ще не закрита".
A line that is zero on both sides is left out; `—` = that side has no such row. The text is
Ukrainian, the language of the Z report itself. `--gateway-map TEST=URL` gives a register its
own address, as for `run`. `windows/setup/reconcile.cmd` runs it with the rig's ports, journal
and spool.

| Side | Where it comes from |
|---|---|
| WebCheck | **Its own Z, from the recording.** WebCheck builds the Z (`StringXML.cs`, `ReportXZ`: `<DAT><Z NO><TXS/>…<M/>…<NC/><IO/><EPZ/></Z></DAT>`, sums in hryvnias), keeps it after an accepted `ReportZ` (`ClassFiscal.cs:680`, `All.A.Report`) and hands it out once — as the answer of the next `StatusBarXML()` (`ClassFiscal.cs:1407-1416`), which the tee records. So the Z is the `ret` of the first `StatusBarXML` the same 1C process makes after the accepted `ReportZ`. Header line: «WebCheck: за Z-звітом із запису». |
| WebCheck, no Z in the recording | **The sum of the shift's recorded calls.** Through the add-in 1C gets only the receipt count and the Z's number (`vk_WebCheck.cs:738`); an X report between the Z and the status read replaces the Z inside WebCheck; 1C may ask no status at all. Then: the register's calls WebCheck **accepted**, from the process that opened or closed the shift (a call from another process is left out and counted in a line of its own), between its open and its Z, summed as their XML writes them — through the add-in the `<Check>` of `Vk.XMLvkToCom` (`Vk.cs:339-394`) written back into `ProcessCheck` parameter 2 (`vk_WebCheck.cs:885, 919`). Receipts of `operationtype` 0 / 1 (the kinds WebCheck's Z counts, `Reports.cs` `Reprt1..3`; 8 is not counted, −8 is a cash advance): line `Sum` per `TaxRate`, `Payment` `Sum` per form id, named by WebCheck's default forms (`CreateDB.cs:459-474`, which the gateway ships too) — **less the change**: a sale whose payments exceed its lines' total gave the excess back in cash, so the largest cash payment (form 1) counts that much less, in the cash form's sales and in the drawer, as the gateway counts the same receipt (it is sent the payments as recorded and gives the change from that leg; a cash payment smaller than the change, or none, makes the shift not compared, `CHANGE_WITHOUT_CASH`); a return is taken as recorded; service `SumIn` / `SumOut` (`vk_WebCheck.cs:765-771`); cash advances; WebCheck's own "take all cash out" before a `shiftCashInOut="1"` Z (`ClassFiscal.cs:601-606`); the Z's number from `CloseShift` parameter 3 (`vk_WebCheck.cs:729`). VAT and excise are in no recorded call: their lines read "немає в записі" — neither equal nor different; the mirror computes no tax in WebCheck's place. A form id beyond the four has no recorded name: shown, not compared. Header line: «WebCheck: за сумою чеків запису (Z у записі немає)» and why. |
| WebCheck, through its server variant | **Its Z** is the reply it keeps for the register: what the process that made the `ReportZ` reads for that register next (`Server.StatusBarXML`, or `GetDataKKT` of the add-in). Any operation of the register in between, refused or not and from any process, takes the Z's place (`REPLY_REPLACED`); no read at all is `NO_STATUS_READ` (add-in: `NO_REPLY_READ`). **Without a Z**, the sum of the shift's calls is taken over **every 1C process** that worked the register — a call through the first entrance keeps the rule above. A header line says how many processes there were. |
| gateway | The journal names the gateway's Z of that recorded `ReportZ` (the `fiscal_id` of its `Z_REPORT` step); `GET /v1/print/<register>?number=<it>` — read-only — answers with `z_report`: the Z's stored XML (what was signed: the same rows, sums in kopecks), the closing drawer of its shift (`null` until the shift is closed) and the mode the shift was opened in (`CARRY` / `RESET`). A gateway built before 2026-12-15 has no `z_report`: the shift is not compared. |

WebCheck's drawer is counted as WebCheck counts it (`All.Nal()`, `All.cs:431`): the cash form's
sales − returns + service deposits − withdrawals − cash handed out against a card. The
gateway's is its own closing drawer.

**Allowed differences** (decided 2026-12-14 from the protocol and WebCheck's own code) are
listed under `Допустимі відмінності` and not counted:

| | |
|---|---|
| (а) | A row of zeros WebCheck writes for the VAT letter of a composite excise group of the same Z (a row «Б» when only «ГБ» goods were sold); the gateway writes no such row. A zero row on one side only that no composite group explains IS a difference. |
| (б) | Payment forms are matched by **name**, in any case. A form's code 2 in WebCheck (the card, in versions before ~April 2025) against 1 in the gateway is listed here; any other code mismatch is a difference. A form with zero sums on one side only prints nothing: zero is zero. |
| (в) | The gateway's register carries the drawer between shifts (`CARRY`, migration 052): its drawer line is "не порівнюється (шлюз переносить залишок)". In `RESET` (the default, like WebCheck) it is compared. A drawer the gateway does not know yet (its shift not closed) is shown as "невідомо" and not compared either. |

**Not compared** (said, never guessed): WebCheck's recorded Z cannot be read; summing, a call
WebCheck accepted cannot be read (its code); the mirror has not sent the Z yet, or the gateway
did not issue it (its code from the journal); the gateway does not answer.

**Privacy.** The report holds numbers, times, tax-group letters and payment-form names only:
no goods, no cashiers, no tax numbers; the registers as given on the command line. It can be
forwarded.

## Each shift compared by the mirror itself

`run --follow` and the service compare every shift they close, as `reconcile` would — the
same code — and nobody has to run `reconcile` by hand. `--no-reconcile` turns it off; a single
`run` (without `--follow`) never compares.

| | |
|---|---|
| Which shifts | A recorded `ReportZ` (COM or add-in, of either entrance) that WebCheck accepted and whose `Z_REPORT` step the gateway issued — the shift closed on both sides. Its register is the `--fn-map` pair whose recorded shift that `ReportZ` closed. A Z the gateway refused, a rehearsal Z (`--include-refused`) and one not sent are not compared (they are already `diverged` / `rehearsal` / `not_mirrored`). |
| When | Right after the pass that journalled the Z. If WebCheck's Z may still come — 1C has not asked its status read after the `ReportZ` yet — the shift waits 60 s, then is compared with what the recording holds (the sum of its receipts, if still no Z). |
| Once | Each compared shift is one line of `reconcile.jsonl`, beside the journal. A shift with a line there is never compared again — after a restart either: the file of verdicts is the memory of what was compared. Deleting it has every shift of the journal compared afresh; the first start of this version compares the shifts already in the journal. |
| Never in the way | Between two passes, never during one; the gateway's Z is asked with a 10 s timeout. A failure — the gateway does not answer the Z query, the recording, the journal or `reconcile.jsonl` cannot be read or written — is counted (`reconcile_failed`), said (console / service log, heartbeat), and tried again 5 minutes later. The mirroring goes on: nothing is sent, the state file and the journal are not touched. |
| Said | A JSON line in the console, the same line in the service's log: `{"reconcile":{"webcheck":"…","gateway":"…","z_at":"…","verdict":"EQUAL"}}` — `DIFFERS` with `"differing":[the lines' names]`, `NOT COMPARED` with `"reason"`. No sums. |

`reconcile.jsonl` **stays on the PC and holds sums**: per shift `z_call` (the recorded
`ReportZ`: `ts`, `pid`, `n`), `webcheck`, `gateway`, `opened_at`, `z_at`, `verdict`,
`webcheck_side` (`z_report`, or `receipts` with `receipts_because`), `differing` (each line:
`line`, `webcheck`, `gateway`, `difference`), `allowed`, `reason` (not compared), `compared_at`;
for a shift with calls through WebCheck's server variant also `"entrance":"server"` and
`processes` — how many 1C processes worked the register in that shift.

**What leaves the PC** — the heartbeat (below), which the gateway forwards to our collector.
Counters always: `shifts_equal`, `shifts_differ`, `shifts_not_compared`, `reconcile_failed` —
for the process (see **Heartbeat**), each shift counted once, in the process that compared it.
The rest by `--heartbeat-detail`:

| `--heartbeat-detail` | A shift that differs (`z_differs`) | A shift not compared (`z_not_compared`) |
|---|---|---|
| `full` — **the default, for the test period** | Its open and Z times, where WebCheck's figures came from (`WebCheck by its Z`, or `summed from receipts` and why: `NO_STATUS_READ`, `VIA_ADD_IN`, `NOT_A_REPORT`, `REPORT_BETWEEN`, `NO_REPLY_READ`, `REPLY_REPLACED`), and each differing line: `<name> <WebCheck> → <gateway> (<difference>)`. **This sends sums of a shift's totals off the PC.** | The same head, and the reason. |
| `names` | The Z time and the differing lines by name only. No sums. | The Z time and the reason. |
| `off` | Nothing (the counters only). | Nothing. |

Never, in any mode: tax numbers, cashier ids or names, goods, receipts, register numbers (a
line's name is a fixed phrase, a tax-group letter and a payment form's name; a run of four or
more digits in a form's name is left out). A text is at most 500 characters (the heartbeat's and
the gateway's cut): lines that do not fit are counted at its end, `+N more lines` — all of them
are in `reconcile.jsonl`. The gateway forwards error texts only under "Розширена діагностика"
(consent level 2); at level 1 only the kinds and the counters reach the collector. The default is
`DEFAULT_DETAIL` in `src/heartbeat.rs`, the one place to change it for the release.

## Heartbeat

With `--heartbeat-dir "%ProgramData%\PrroWebCheckTee\companions"` (the folder the tee keeps its
own heartbeat in) the mirror keeps `webcheck-mirror.heartbeat.json` there: alive, counters,
the newest 20 errors, where it runs. The file contract — shape, atomic replacement, staleness —
is [`docs/operations/companion-heartbeat.md`](../../docs/operations/companion-heartbeat.md).

| | |
|---|---|
| When | At start; every 30 s from a thread of its own (a call to the gateway may block for minutes); at once after an error; a last time when the run ends by itself or the service is stopped, with `stopped: 1`. A killed mirror goes stale. |
| How | Written whole to `webcheck-mirror.heartbeat.json.<pid>.tmp` in the same folder, flushed, renamed over the file. A reader never sees half a file. |
| Never in the way | A failed write is counted (`heartbeat_writes_failed`) and tried again; it never stops the mirror. |

Counters: `match`, `diverged`, `rehearsed`, `not_mirrored` and `not_mirrored.<CODE>`, `ignored`,
`unreadable_lines` (as in the journal); once 1C uses WebCheck's server variant, `server_calls`
(its recorded calls, whatever became of them) and `server_not_mirrored` (those not sent);
`commands_posted` (every POST, repeats included),
`retries`, `gateway_5xx`, `gateway_busy_waits` (the gateway's "come back" waited for — see
`run`'s rules); `spool_lines_pending` (complete spool lines not dealt with yet — how far
behind the tee); `state_writes_failed`, `journal_writes_failed`, `heartbeat_writes_failed`;
`passes`; `stopped`; while shifts are compared (`--follow`, the service), from the start:
`shifts_equal`, `shifts_differ`, `shifts_not_compared`, `reconcile_failed`;
`counters_writes_failed`. The counters count since the installation: they are kept in the state
folder, `webcheck-mirror.counters.json` beside `--state` — loaded at start, rewritten whole (a
temporary file, then a rename) with every heartbeat and before it — and the heartbeat says
`"counters_since": "install"`. So a restart starts nothing over, and what the mirror did after
its last heartbeat before it stopped (the shift's comparison at the Z, minutes before the PC is
switched off) is in its first heartbeat of the next start. A missing counters file (the first
start) or one that cannot be read is a start from zero, said in the service's log («counters
since installation: …»; on a console `run`, an unreadable one is said on stderr). The current
values `spool_lines_pending` and `stopped` are not carried over. A shift compared before a
restart is not compared, nor counted, again.

Why a call diverged or was not mirrored, by counter: `not_mirrored.<CODE>` (the translator's
code), `diverged.<CODE>` (the gateway's error code of the refused step, e.g.
`diverged.DPS_UNREACHABLE`; `diverged.no_code` when it gave none) and `diverged_verb.<Verb>`
(the WebCheck call, `FiscalReceipt`, `ReportZ`, … — through the add-in too). A code that is not a
safe name (`A-Z 0-9 _`, at most 48) is counted as `<family>.other`, never dropped; so is every
new code once a family holds 10 names (8 for the verbs). A heartbeat so has at most 56
counters (23 fixed, 12 for each family by code, 9 by call) — the gateway forwards the first 64
by name.

Error kinds (a fixed set):

| Kind | When |
|---|---|
| `gateway_unreachable` | The gateway did not answer a command after every retry, or still said "come back" after 10 minutes of waiting — the run stopped there. |
| `gateway_5xx` | The gateway answered HTTP 5xx (not its "come back"); journalled as a divergence, the run goes on. The text: status, command, key, code, and the gateway's message with `--heartbeat-detail full` only. |
| `diverged` | A call WebCheck accepted that the gateway refused, one entry per call: `<Verb> wcmirror:<ts>:<pid>:<n>: WebCheck accepted; the gateway refused <COMMAND> (step i of n): HTTP <status> <CODE>, document <STATE>` and, with `--heartbeat-detail full` only, `: <the gateway's message>` (it may hold sums). A refusal with HTTP 5xx is also a `gateway_5xx`. |
| `spool_unreadable_line` | A complete spool line that is not a valid spool line — skipped. |
| `spool_newer_format` | A spool line of a newer format — the run stopped there. |
| `spool_read_failed` | The spool folder or a spool file could not be read. |
| `state_read_failed` | The state file could not be read, or is damaged. |
| `state_write_failed` | The state file could not be written. |
| `journal_write_failed` | The journal could not be appended to. |
| `translation_gap` | WebCheck accepted a call the translator cannot read: a code of the last row of the table below. |
| `panic` | The mirror panicked — where and why, recorded by a panic hook before it dies (best effort). |
| `z_differs` | A shift the mirror compared by itself differs from WebCheck's Z — as `--heartbeat-detail` allows (not with `off`). |
| `z_not_compared` | A closed shift that cannot be compared, and why (not with `off`). |
| `reconcile_failed` | A shift could not be compared now (the gateway did not answer the Z query, a file could not be read or written); tried again in 5 minutes. Names what failed, no value. |

An error's `text` can carry call identities and file paths; the gateway forwards it only under
the operator's extended-diagnostics consent. The gateway's messages (`full` only) are taken in
without what could name a person, a register or goods: every name, cashier, register and good
the mirror has read in this process (from the calls' XML and the commands it sent) and every run
of eight or more digits is replaced by `…`; sums stay. A person named in another form than the
recording's (another case, initials) would not be recognised. `rss_bytes` is `null` on Windows: reading it needs a
system call this crate cannot make without `unsafe`, which it forbids (the one exception is the
block the service manager's library generates, in `src/service_windows.rs`).

## As a Windows service

In a console window `run --follow` stops when somebody closes the window. On a register PC it
runs as a Windows service instead: no window, started with Windows (nobody needs to log on),
started again after a crash, stopped gracefully by the service manager. From an
administrator's command prompt:

```
prro-webcheck-mirror service install --name PrroWebCheckMirror ^
    -- --gateway http://127.0.0.1:18080 ^
    --state "C:\PRRO Rig\mirror.state.json" --journal "C:\PRRO Rig\mirror.journal.jsonl" ^
    --fn-map 4000000011=4000000012 --heartbeat-dir "%ProgramData%\PrroWebCheckTee\companions" ^
    "%ProgramData%\PrroWebCheckTee\spool"
sc start PrroWebCheckMirror
```

| | |
|---|---|
| Install | Everything after `--` is `run`'s arguments, checked exactly as `run` checks them: a set `run` refuses is refused with `run`'s own message and nothing is registered. `--follow` is implied (given or not). Relative paths (`--state`, `--journal`, `--heartbeat-dir`, the spool folder, `--log-dir`) are made full first: a service starts in the Windows system folder. The service runs as LocalSystem, starts with Windows, and after a crash is started again in 60 s, 60 s, then 300 s (the count starts over after a day without one) — the gateway's own settings. It is registered, not started: `sc start NAME`. A name already installed is refused (`service "NAME" is already installed`). The command line it is started with is `prro-webcheck-mirror.exe service run --name NAME --log-dir DIR -- <run's arguments>` (`sc qc NAME` shows it). |
| Log | No console: what `run` prints — a line per pass that did something, the reason a pass failed — goes to `DIR\webcheck-mirror-service-YYYY-MM-DD.log`, each line after its time (UTC; the file's day is the UTC day). `DIR` is `--log-dir`, by default the folder `logs` beside the journal. The newest 30 of these files are kept; other files in the folder are never touched. As in the console: counts, call identities, file paths and the gateway's error texts — no receipt content. A line that cannot be written is lost; it never stops the mirror. |
| Gateway down | A pass that fails — the gateway not reached (it may be restarting or being updated), the spool folder not there yet, a file that cannot be read or written — does **not** end the service: the reason goes to the log and to the heartbeat, and 20 s later the pass starts again, from the call it stopped at, under the same key. Order and "nothing twice" hold as in `run`. (In a console, `run` still stops with exit 2.) |
| Stop | `sc stop NAME` (or the Services list, or the machine shutting down) is seen between two calls: the call in progress is finished and saved first (the state file is rewritten after every call), then the service stops; the heartbeat's last write says `stopped: 1`. Waiting 20 s after a failure, it stops at once. A call to a gateway that does not answer finishes with its retries first (about 10 s); a gateway that takes a connection and never answers holds a call up to 2 minutes per attempt. |
| Refused at start | If the arguments it was installed with are refused when it starts (another version of the program, a hand-edited command line) or the heartbeat folder cannot be made, the reason goes to the log and the service stops with exit code 2. It is not started again by itself: somebody has to look. |
| Uninstall | `prro-webcheck-mirror service uninstall --name NAME [--wait-seconds N]`: a graceful stop (waiting up to N s, default 90), then the service is removed. A service that does not stop in time is left installed and running — never killed. Not installed: `service "NAME" is not installed`. The state file, the journal, the heartbeat and the logs stay. |
| By hand | `service run` is for the service manager only: typed in a console it is refused with an explanation. Use `run --follow` in a console. On a system other than Windows a complete `service` command (its arguments accepted) answers one line and exits 2. |

## Answering in WebCheck's place: `answer`

```
1C ─► the add-in class (windows/webcheck-tee, AddInMode = answer) ─► prro-webcheck-mirror answer ─► gateway ─► DPS
```

For a register that no longer uses WebCheck: 1C keeps calling the equipment add-in
`AddIn.vk_WebCheck`, each call comes here over HTTP, and is answered from the gateway. WebCheck
is not created and need not be installed. **Every receipt sent this way is a real one** of the
register the gateway serves.

```
prro-webcheck-mirror answer --gateway http://127.0.0.1:8080 ^
    --state "%ProgramData%\PRRO\answer\state.json" --journal-dir "%ProgramData%\PRRO\answer\journal" ^
    --fn-map 4000000001=4000000001
```

| | |
|---|---|
| `--gateway`, `--gateway-map`, `--fn-map`, `--cashier-map`, `--pay-map`, `--advance-form`, `--drop-acquirer-slip` | As for `run`. `--fn-map` maps the number 1C names onto the gateway's register — the same number on both sides when 1C already works under it; a register not listed is refused. |
| `--listen ADDR` | `127.0.0.1:18090` by default. Only a loopback address, written as numbers; anything else is refused at the start. |
| `--state FILE` | What must outlive a restart; **it holds whole receipts** — see **The state file** below. Written before a document is sent. A damaged file refuses the start: look at it before removing it. |
| `--journal-dir DIR` | `calls-YYYYMMDD.jsonl`, one line per answered call. |
| `--answer-budget-seconds N` | How long one call may keep 1C waiting, everything in it together: 120 by default, 10..300. |
| `--repeat-window-seconds N` | How long after an outcome became unknown the same document asked again is the cashier repeating it: 600 by default, 1..3600. |
| `--print-url URL`, `--printer-map FN=NAME`, `--print-timeout-ms N`, `--print-url-by-session PORT` | The paper: see **What is printed** below. Without them nothing is printed. |

It runs in a console until stopped, or as a Windows service — next.

**As a Windows service** — the same machinery as `run`'s (**As a Windows service** above), a name
of its own:

```
prro-webcheck-mirror service install --answer --name PrroWebCheckAnswer ^
    -- --gateway http://127.0.0.1:8080 --fn-map 4000000001=4000000001 ^
    --print-url http://127.0.0.1:9120 --printer-map 4000000001=front ^
    --heartbeat-dir "%ProgramData%\PrroWebCheckTee\companions"
sc start PrroWebCheckAnswer
```

On a site PC the kit does this (`webcheck-answer-service-on.cmd`). What differs from `run`'s:

| | |
|---|---|
| Install | After `--` stand `answer`'s arguments, checked as `answer` checks them. `--state` and `--journal-dir` may be left out: `%ProgramData%\PRRO\answer\state.json` and `…\journal`; the folder is made at the install, **with the rights `%ProgramData%` gives it** — see **The state file** below. The log is `…\logs\webcheck-answer-service-YYYY-MM-DD.log` unless `--log-dir` says otherwise. |
| Started again | Also after it ended with an error (exit 1: the address is taken, the state file cannot be read), not only after a crash: a till must not stand still because something held the port for a minute. Arguments it was installed with that are now refused (exit 2) are tried again too, to no avail: the log says why. |
| Stop | Nobody new is let in: 1C gets error 4, and nothing was sent. The calls in hand get their answers, however long the gateway takes, up to `--answer-budget-seconds` and 30 s; then the state file is written once more and the service stops. So `service uninstall` wants `--wait-seconds 180` with the default budget. Windows is told that a shutdown needs that long. A call still not answered by then is left as a power cut would leave it: its document is in the state file as pending, since that is written before a document is sent. |
| Account | LocalSystem. |

**The call** — one call of 1C, one request; the parameters are strings, numbers, booleans or null:

```
POST /v1/addin/call
{"v":1,"session":"<guid of the add-in object>","pid":1234,"ts_session":2,"n":17,
 "method":14,"name":"ProcessCheck","params":["4000000001",false,"<CheckPackage>…",0,0,"",""]}
200 {"v":1,"ret":true,"params":[… as many …],"error":null}      or  "error":{"code":8,"text":"…"}

GET /v1/addin/state     the registers it was started with (their gateway registers, addresses and
                        printers), sessions, documents without a known outcome, orphans, documents
                        that were not printed — no receipt, no cashier
POST /v1/addin/pending  {"v":1,"action":"list" | "forget" | "resend","key":"wcanswer:…"}
```

`ts_session`, the Windows session of the 1C process, may be absent. `/v1/addin/state` shows it.

**What each method answers** is a pure function (`src/answer.rs`, `reply`) of the call, the
session, the gateway's answer and its status; the methods, their numbers and names are in
`tests/fixtures/addin_methods.tsv`, which the C# class is tested against too. On `false` the
parameters are left as 1C passed them and `GetLastError` has the number and the text: the
gateway's message with its code in brackets, the number 8 (no open shift), 1006 (already open),
2 (another register), 4 (no connection), else 1.

**A document ends in one of three ways**

| | 1C gets | Remembered |
|---|---|---|
| issued | true and the figures | nothing |
| not issued for certain: refused, the gateway not reached, or still being updated / started when the budget ends | false and the reason | nothing |
| **not known**: still in progress when the budget ends, or no answer after sending | false, «Результат невідомий. Повторіть цей самий чек без змін.» — the same text for both kinds below; the journal and the state say which | the command with its key, as PENDING |

**The service never makes a document the cashier did not ask for at that moment.** The gateway has
no question "what became of this key": asking is sending the same command again under the same key.
A command the gateway knows is replayed; one that had never reached it is **issued then**. So a
pending document is one of two kinds, and the state file says which:

| | Held by the gateway (`"held":true`) | It may never have arrived (`"held":false`) |
|---|---|---|
| When | The gateway answered 202 `IN_PROGRESS`, no answer under this key having been lost before. | No answer came at all, or 202 came only after a lost answer. |
| Status, width, X | Ask about it first. | Leave it as it is: not sent, the repeat window goes on. |
| The same document asked again within the window | Asked about. Issued → answered with that document: **one sale, one receipt**. Refused → forgotten, the call goes on. Still in progress → «Попередній документ ще обробляється», nothing is made. | **Sent again**, and the call waits for it as for its own: one receipt, whether it had arrived the first time or arrives now. No answer again: pending as before, the window begins again. |
| Another document, or the same one after the window | Asked about. Issued → an **orphan**, and the new document goes on. Refused → forgotten, it goes on. Still in progress → «Попередній документ ще обробляється», nothing is made. | **Not sent.** An orphan with the outcome `unknown` at once; the new document goes on under its own key. |

*Why a 202 after a lost answer proves nothing:* the gateway says `IN_PROGRESS` also of a request it
has only noted (its inbox row still `NEW`, no document yet); if it then refuses that request, it
deletes the row and the key is free, so the next question would be a first request, and issue it.
The answer names neither a document nor a state, so the two cannot be told apart by it.

Within the window two customers buying exactly the same one after another cannot be told from a
repeat, while the first one's outcome is unknown.

An **orphan** is a document 1C does not know of, or cannot say about. It is kept in the state file
and `/v1/addin/state` and written to the journal (`Answer.Orphan`). `issued`: somebody has to
enter or return it in 1C. `unknown`: it was left behind as above, or the gateway itself cannot say
(an HTTP 500 three times over, its own records in disagreement, a document it holds for a person):
look at the gateway's documents, then use `answer-pending`. An answer that could not be handed to
1C (it had gone) leaves its document pending too. A shift opening left behind keeps its cashier: the
next receipt goes under him, and the gateway says whether the shift is open.

**A person's way out** — in a console on the same PC, while the service runs:

```
prro-webcheck-mirror answer-pending list
prro-webcheck-mirror answer-pending forget wcanswer:<…>
prro-webcheck-mirror answer-pending resend wcanswer:<…>
```

| | |
|---|---|
| `list` | Register, kind, age, command type, outcome. No receipt contents and no total. |
| `forget KEY` | Drops a pending document or an orphan. Sends nothing. A register blocked by one still in progress goes on. |
| `resend KEY` | Asks the gateway under that key now: **if it had never arrived, it is issued now**. The only way it is sent outside the repeat above. Issued: 1C still does not know of it; the same receipt repeated in 1C is answered with it only while it was pending and within the window. Not issued: dropped. |

It works only **through the running service** (`--listen`, the same default; `POST
/v1/addin/pending`): the state file has one writer, and `resend` needs the service's gateway
addresses. When the service is stopped, start it first: a start sends nothing. Each action is a
line of the journal, `Answer.Pending`: `operator`, action, register, command type, key, outcome.
Who it was is not known; whoever can run a program on this PC can do it, as he can send a receipt.

**The budget.** Every wait and every question of a call ends by its `--answer-budget-seconds`:
another call's document on the same register (at most 10 s), the question about a held document (at
most 30 s and half of what is left), the document itself with all its 202 and 503 in between, and
from the last 15 s of the budget (a quarter of a short one) the status and the paper. The add-in
class gives a call up after 330 s — the longest budget and 30 s — so it never leaves before the
service has answered.

**The state file.** Sessions and their registers, the cashier (his tax number) of each register's
open shift, what was not printed — and **the whole command of every document without a known
outcome**: goods, sums, payments, card requisites, the cashier. They are needed to ask again. A
command leaves the file with its outcome, or with `forget`.

- On Linux the file is made readable by its owner only.
- On Windows the program changes no rights: the file has those of its folder. A folder made under
  `%ProgramData%` gives by default everything to SYSTEM, the administrators and whoever made it,
  and **reading to every user of the PC** (`BUILTIN\Users`: read, and create files). On a till with
  one user that is as it was; on a terminal server every cashier can read them, and the journal.
  An administrator makes the folder and closes it once, before the first start, with the service's
  account beside SYSTEM (`S-1-5-18`) and the administrators (`S-1-5-32-544`); the files made in it later
  inherit it:

  ```
  icacls "%ProgramData%\PRRO\answer" /inheritance:r /grant:r "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" "PC\account:(OI)(CI)F"
  ```

  As a Windows service it runs as SYSTEM: the last grant is then not needed. For a folder that
  already holds files, add `/T`.

**Refused instead of sold.** What the table below (**What is not translated**) names as a code
is here a refusal the cashier sees, with the code — the reuse is literal, so what this entrance
cannot sell is that list. Of its own: `CASHIER_UNKNOWN` (neither the call nor an `OpenShift` seen by
this service names a cashier — open the shift through it), `STATE_NOT_SAVED`.

**What is printed.** With an address and a printer, an issued document is handed to the
[print service](../../docs/operations/print-service.md), a program of its own on this PC:

```
    --print-url http://127.0.0.1:9120 --printer-map 4000000001=front
```

| | |
|---|---|
| `--print-url URL` | The print service: `http://127.0.0.1:PORT`, a loopback address as numbers; anything else is refused at the start. Not given: nothing is printed. |
| `--printer-map FN=NAME` | **1C's** register number (the left one of `--fn-map`) and the printer's name in the print service's settings. Repeatable. A register without one is not printed. |
| `--print-timeout-ms N` | How long the print service may take to answer: 3000 by default, at most 10000. |
| `--print-url-by-session PORT` | For a terminal server: the call of Windows session N goes to `http://127.0.0.1:PORT+N`. A call whose session is not known goes to `--print-url`. |

- Printed: the receipt of `ProcessCheck` (sale, return, cash advance), unless its parameter 1
  says it is electronic; the Z of `CloseShift`; the X of `PrintXReport`; the service receipt of
  `CashInOutcome`. Not the shift's opening. The text is the gateway's own print block.
- A document whose outcome was not known is printed when it is found issued: by the same receipt
  repeated, before another document (the orphan's receipt comes out first), by a status read, or
  by `answer-pending resend`.
- The job's id is the gateway's document id, and the print service does not print the same id
  twice. It remembers ids until it is restarted, the last 200 of a printer: a document handed
  over again after that comes out a second time.
- **What becomes of the paper never changes the answer to 1C**: an issued document stays issued.
  What was not printed is a line of the journal (`Answer.NotPrinted`: register, document, code)
  and stands in `/v1/addin/state` under `not_printed` until something of that register is printed
  (at most the last 100 of a register). The service takes a job into its queue; what the printer
  does later (no paper, switched off) is seen in the print service, not here.
- `PrintByCheckFn` prints one more copy: its parameter is the receipt's fiscal number, or an XML
  with exactly one attribute or text that could be one. Anything else, a receipt the gateway does
  not have, or a copy that was not printed is `false` with the reason. **What a real 1C sends in
  this parameter is not known.**

| code | why it was not printed |
|---|---|
| `PRINT_SERVICE_UNREACHABLE` | Nobody listens at the address. |
| `PRINT_SERVICE_NO_ANSWER` | It took the job and did not answer in time; it may still print it. |
| `PRINT_SERVICE_BAD_ANSWER` | What answered is not the print service. |
| `NO_PRINT_ADDRESS` | The call's session is not known (or gives no port) and there is no address for it. |
| `NO_TIME_LEFT` | The call's budget had gone; nothing was handed over. |
| `NO_PRINT_BLOCK`, `UNKNOWN_PRINT_BLOCK` | The gateway gave nothing to print, or an element this version does not know. |
| any other | The gateway's `print_error`, or the print service's `reason_code` (`unknown_printer`, `queue_full`, `char_not_in_code_page`, …). |

The paper's width, the code page, the cut and the driver are the **print service's settings**, not
this program's. Its default code page `cp866` has no Ukrainian `і` and `ґ`: every receipt is then
refused with `char_not_in_code_page`. Set `cp1251` or `cp1125` for the printer, or the
`windows_driver` method, which has no code page. The width of the text is the register's setting at the
gateway; the lines are laid out again for the printer.

**Different from WebCheck, on purpose**

- The *check number* (`ProcessCheck`, `GetCurrentStatus`) is the register's **local document
  number**, not the number of the receipt in the shift: every fiscal document counts, and it does
  not start over with a shift. `NumberOfDocuments` in the Z is always 0.
- The name, description and version are ours; the site address is empty.
- `shiftCashInOut` of `CloseShift` is ignored: what the drawer keeps over the night is the
  gateway's setting. A return names no original receipt (the package carries no number of it).
- `DoAdditionalAction` answers false, and so does `PrintByCheckFn` without a printer. The key's
  file and password are accepted by the class and go nowhere: the gateway holds the keys.
- `GetLineLength` is the paper width of the register's last printable document at the gateway, 32
  when it has none.

**The journal** has the shape of a spool line, so `translate` reads it; `ts` and the file's day
are UTC. **Do not give it to `run`**: these calls already are documents of the gateway. It
holds receipts, like the spool, and is masked by the same rule, except that of a `SetParameter` only
the register's value is kept. Beyond the spool's fields: `answer_error`, `session`, `ts_session`.
Nothing of a receipt, no cashier and no key is printed to the console.

**The heartbeat.** With `--heartbeat-dir` it keeps `webcheck-answer.heartbeat.json` there, as the
mirror keeps its own (**Heartbeat** above: shape, timing, `stopped`), for the gateway's telemetry.
Counters: `calls_answered`, `calls_refused`, `documents_issued`, `outcomes_unknown`, `orphaned`,
`prints_failed`, `state_writes_failed`, `journal_writes_failed`; current values:
`documents_pending`, `orphans_kept`, `not_printed_kept`. Meanings:
[`docs/operations/companion-heartbeat.md`](../../docs/operations/companion-heartbeat.md).

**Several Windows sessions (a terminal server).** One service serves the whole PC, whichever
session it runs in: the loopback address, the state file, the journal and the list of what was not
printed are the PC's. Per session are 1C and its add-in object (`session`, `ts_session`) and, with
`--print-url-by-session`, the print service: a printer redirected into a session is seen only
there, so each session runs its own on the port `PORT` + the session's number. That number is
Windows' (`query session`) and may be another one at the next logon, and the port with it:
whatever starts a session's print service must give it the port. A document is printed in the
session that made it, whichever one's call finds it issued.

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

### The second entrance

WebCheck's **server variant** has the same two ways in: the COM class
`WebCheckServer.ClassFiscal` (recorded as `Server.<method>`) and the add-in
`AddIn.vk_WebCheckServer` (`AddIn.Server.Call`). Every fiscal call of it is restated as the first
entrance's and then translated by the table above; in the summary and the journal it is
`<call> (server)` / `<call> (server add-in)`. As everywhere, only a call WebCheck answered `true`
is sent. What follows is the interface of WebCheck's server entrance (`src/server.rs`):

| Recorded | Taken as |
|---|---|
| `Server.X`, `X` a fiscal method | `X` with the same argument: the server class hands it on unchanged. |
| `Server.FiscalReceipt` with 1C's own check package (`<CheckPackage>`) | `FiscalReceipt` with the package converted — below. |
| Add-in method 5 `OpenShift`, 6 `CloseShift`, 7 `CashInOutcome` | `OpenShift`, `ReportZ`, `CashInOut` with the document the add-in left in parameter 1. An amount of 0 (method 7) is not sent. |
| 14 `ProcessCheck` | `FiscalReceipt` with the check package of parameter 2 converted, for the register of parameter 0. |
| 18 `PrintXReport` | `ReportX` for the register of parameter 0. |
| The other methods (0–4, 8–13, 15–17; the class's 23) | Nothing to mirror. |
| A method outside 0–18, or a number whose recorded name is another method's | `SERVER_ADDIN_METHOD_UNKNOWN` — the number and the name only, never a parameter (method 0 sets the key's password). |

**The check package → a receipt.** `PaymentType` 1 is a sale, 2 a return; each `FiscalString` is
a line (`Quantity` 1 when absent; a price that is absent or not above zero is (sum + discount) /
quantity, and only when that is whole kopecks — `TOO_PRECISE` otherwise; the item code is 0, the
package has none); the first `<l>` is the terminal's slip.

| In the package | In the receipt |
|---|---|
| `Tax` = `20`, `0`, `7`, `14` | А, Б, В, К — the VAT rate in WebCheck's tax table, which is the same on every register. Compared as text: any other number (`5`, `20.00`) has no letter in WebCheck either and is not sent, `SERVER_TAX_RATE_UNMAPPED`. |
| `Tax` = `none`, `20/5`, `0/5`, `20/75`, `0/75` | Ж, ГА, ГБ, ДА, ДБ (ДБ is then refused as anywhere: WebCheck itself does). Other text is taken as the letter. |
| `pay0` … `pay19`, when any of them is above zero | Those alone: `payN` is payment form N, and `pay0` is form 1 (cash) too — with `pay1` beside it, one payment of their sum. |
| otherwise `Cash`, `ElectronicPayment`, `Credit`, `AdvancePayment` | Forms 1, 2, 3 and 4 «Сертифікат»; zeros are left out. |

**`--advance-form PROD=ID`** (repeatable, a register each) names another form for
`AdvancePayment`. It is needed when the owner added pay forms before the advance form appeared:
a register of an older WebCheck got «Сертифікат» later, under the next free number. Such a form
needs its `--pay-map` too (`--advance-form 4000000001=5 --pay-map 5=FORM:5`).

**Receipt numbers** are paired per register: one 1C process works several there, and the reply
that names the receipt is kept for the register and handed out once. The number awaited is in
the state file (`awaiting_by_register`); any later operation of the register ends the wait, and
a return of that receipt then goes without its reference.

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

Of the second entrance only:

| Code | Meaning | Whose limit |
|---|---|---|
| `SERVER_FORMAT_UNKNOWN` | The call does not read as the first entrance's: the detail begins with the code of the last row above it stumbled on. For a call WebCheck accepted, also a `translation_gap`. | mirror |
| `SERVER_METHOD_UNKNOWN`, `SERVER_ADDIN_METHOD_UNKNOWN` | A method this program does not know (a newer WebCheck?). | mirror |
| `SERVER_TAX_RATE_UNMAPPED` | A line of a check package names its tax by a number that is no VAT rate of WebCheck's table. | — |
| `SERVER_SHOW_ONLY` | `--server-entrance show`: read, and not sent. | configuration |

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

A standalone package — not a member of the gateway workspace under `rust/`. It takes one crate
from there by its path, `rust/print-contract` (the print service's JSON, serde types only), so it
is built from a whole checkout.

```
cd windows/webcheck-mirror
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release      # target\release\prro-webcheck-mirror.exe on Windows
```

**Which build is running.** `prro-webcheck-mirror --version` prints
`prro-webcheck-mirror 0.2.4+9ae4cc5e x86_64-pc-windows-gnu`: the package's version, `+` the
short hash of the git commit it was built from (`.dirty` appended when the package's files
differed from that commit; `+unknown` when built without git or outside a checkout), and the
target triple. The heartbeat's `version` carries the same `0.2.4+9ae4cc5e` — the field the
gateway forwards to the collector as it is (cut at 64 characters) — and `host.target` the triple;
the service's first log line ends with `; build 0.2.4+9ae4cc5e x86_64-pc-windows-gnu`. Taken at
build time by `build.rs` (plain std, no network; it asks `git` if there is one).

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

Shift reconciliation, `reconcile` (2026-12-15, Linux, on the build server):

- 10 tests on invented recordings, journals and Z reports (`tests/reconcile.rs`): both sides
  agree → `EQUAL`, line by line; a receipt missing on the gateway → the five lines it moves,
  `DIFFERS (5 lines)`; WebCheck's zero «Б» row of «ГБ» and the card's code 2 against 1 →
  allowed, `EQUAL`; a zero row no composite explains and another code → differences; a carried
  drawer → not compared, `EQUAL`; two shifts of a day and one of the day before → a table each,
  each with its own gateway Z, `--date` and `--last`; a shift still open → one line, the
  gateway not asked; what cannot be compared (the add-in, no status read, an X in between, not
  sent, refused, the gateway's 404) is said; privacy — a recording with goods, a cashier's name
  and tax numbers, a terminal's card number, and a refusal message naming the goods and the
  cashier → none of them in any report; the binary against a stand-in reprint route (the
  number URL-escaped, `--gateway-map`, an absent gateway, wrong use). And 6 unit tests (sums
  in hryvnias and in kopecks, refusals by name never by value, merged rows, WebCheck's drawer,
  the URL, dates).
- Teeth seen: eight deliberate breakages — rule (а) off, rule (б) off, payment forms matched
  in case, rule (в) off, a refusal's message printed, the gateway's Z taken as the journal's
  last, an open shift dropped, counts never differing — each turned its test red; restored,
  green.
- The gateway's `z_report` (`rust/prro/tests/print_block.rs`, the real router over a stand):
  a Z by `last_z=1` and by its number carries its stored XML, its shift's closing drawer and
  `RESET`; an X report, a sale, the latest receipt, the period report carry none; a shift not
  closed → `null`; `CARRY` read off the shift. Four breakages each turned it red.
- WebCheck's side summed from receipts when the recording has no Z (2026-12-16): 6 more tests
  — an add-in shift that agrees → `EQUAL` under the summed header, VAT "немає в записі"; a
  receipt the gateway did not issue → the three lines it moves; a Z the status read does not
  carry (an X in between, no status read, a plain status) → the sum, WebCheck's own cash-out
  before the Z included; refused, thrown and other-process calls not summed; a form without a
  recorded name shown, not compared; the privacy test over the summed path and an unreadable
  line. Seven breakages (refused calls summed, another process summed, VAT compared as 0, an X
  in between not summed, returns summed as sales, an unreadable line's goods name printed, the
  cash-out before the Z dropped) each turned its test red.
- The kit (`windows/setup/tests/reconcile-tests.ps1`, Windows PowerShell 5.1, a stub mirror):
  15 checks — the scripts parse as shipped; the arguments `rehearsal.ps1 -Action Reconcile` and
  `reconcile.cmd` hand the mirror ("=" kept; one run per register without a pair); the report
  arrives as UTF-8; in a console window of its own the mirror writes to the window itself, so
  it prints Unicode whatever the code page; `MirrorStart` still passes its arguments one by
  one. Four breakages (the parameter named `Arguments`, no `--gateway-map`, `%1 %2 %3 %4`
  for `%*`, the output piped through PowerShell) each turned it red.
- **Not verified:** a real recording — that 1C's `StatusBarXML` after a real accepted
  `ReportZ` carries the Z as `ReportXZ` builds it (no Z WebCheck accepted has been recorded:
  WebCheck on the stand cannot reach the DPS demo server), and that a real add-in day's
  written-back `<Check>` reads as `Vk.XMLvkToCom` builds it; a real Z's number formats
  (`All.Bablo` under that PC's regional settings: a group separator other than a space makes
  the Z unreadable, which the report says, it does not guess); the real mirror binary in a
  Windows console (the kit was driven with a stub).

The service mode, `service` (2026-12-18, Linux, on the build server):

- 18 tests (`tests/service.rs`, `tests/service_serve.rs`, three in `tests/cli.rs`, one in
  `src/main.rs`): the `service` command line — the service's own options before `--`, `run`'s
  after it untouched (a `--name` or a `--` among them included), each refusal named; paths
  with spaces, a trailing backslash, Cyrillic, quotes and an empty argument come back exactly
  from the command line the service manager keeps — through a model of windows-service
  0.8.1's quoting and of Rust's Windows argument parser, each model checked against the cases
  its library and Microsoft's table pin; `service install` refuses each set `run` refuses, with
  `run`'s own words; relative paths made full, nothing else changed; the log — a file a day,
  each line after its time, only the newest kept, other files untouched, a log that cannot be
  written stops nothing; the loop — a stop during a call ends it after that call (journalled,
  saved; the next start begins with the next call), a gateway not reached is tried again after
  the pause under the same key, a stop during the 20 s wait ends it at once, a spool folder
  that appears later is waited for; refused arguments and a heartbeat folder that cannot be
  made stop the service with exit code 2 and say why; the whole service against a gateway
  that is not there — tried again until the stop, the day's log, the heartbeat ending with
  `stopped: 1`, no receipt content in the log; off Windows each `service` command answers one
  line, exit 2.
- Teeth seen: six breakages — the stop not looked at between calls, a plain sleep for the wait
  after a failure, no `--` in the service's command line, registering before checking,
  `--heartbeat-dir` not made full, a failed pass ending the loop — each turned its tests red
  (the last one at first only the loop's tests: the whole-service test did not notice it, and
  was made to).
- The Windows-only code (`src/service_windows.rs`, the Windows half of `src/main.rs`) passes
  clippy with `-D warnings` for `x86_64-pc-windows-gnu`.
- **Not verified:** the service itself on Windows — install, start, a stop, uninstall, the
  restart after a crash, a stop at shutdown, a name already installed — has not been run
  anywhere; nor anything on Vista / 7 (`i686-win7-windows-gnu`). CI's Windows job runs the tests
  above there, not the service.

Each shift compared by the mirror itself, and the change rule (2026-12-18, Linux, on the build
server):

- 14 tests (`tests/auto_reconcile.rs`, `tests/auto_reconcile_service.rs`), three unit tests
  (`src/auto_reconcile.rs`) and one in `tests/reconcile.rs`, on invented recordings, journals and Z reports: a shift closed on
  both sides is compared once, the verdict in `reconcile.jsonl` and the counters, not again on
  the next passes nor after a restart; a Z the gateway refused, a rehearsal Z, one not sent and
  other calls are not compared; a shift that differs is told to the heartbeat per
  `--heartbeat-detail` — `full` with the values and where WebCheck's figures came from, `names`
  by the lines' names (no sum), `off` not at all — and in every mode none of the cashier's name
  or tax number, the owner's tax number, the registers, the goods, the card's number or RRN; more
  lines than fit end with `+N more lines`; a shift not compared says why (not with `off`); the
  gateway not answering the Z query, a missing recording and an unreadable `reconcile.jsonl` are
  failures, counted and tried again after the pause; a Z whose status read has not come yet
  waits, then is compared with WebCheck's Z if it came or the receipts if not; a Z the journal
  names that no `--fn-map` shift holds is not compared; a torn last line of `reconcile.jsonl`
  does not swallow the next verdict; the service loop with a gateway that never answers the Z
  query sends the same calls, writes the same journal and state as without reconciling; the
  program: a single `run` prints one pass line and compares nothing, `run --follow` prints the
  verdict, `--no-reconcile` nothing, a wrong `--heartbeat-detail` is refused; the service with
  the real HTTP client against a gateway on the loopback compares and counts, and with
  `--no-reconcile` does not. The change rule: a summed shift with a sale paid above its total in
  cash, one paid exactly and one by card and cash, against a gateway counting the cash net →
  `EQUAL`; change with no cash payment large enough → not compared, `CHANGE_WITHOUT_CASH`.
- Teeth seen (each broken on a copy, its test RED, restored, GREEN): the verdict not counted;
  sums told in `names`; a register number in the heartbeat's text (the exact-text assertion
  fires first); a failure ending the service loop; a shift compared again after a restart;
  the change counted as cash; no wait for the status read; a Z WebCheck refused compared;
  lines that do not fit dropped silently; `run --follow` not reconciling.
- **Not verified:** on Windows (CI runs these tests there); against a real gateway's reprint
  route and a real recording; hours of `--follow`.

Why a call diverged, in the heartbeat (2026-12-18, Linux, on the build server):

- 2 tests (`tests/diverged.rs`) and the heartbeat test of `tests/run.rs` (which now also
  expects the per-reason counters and the `diverged` entry of its HTTP 500 sale): a day whose
  cash sale the gateway refuses 503 `DPS_UNREACHABLE` with a message naming the register, the
  cashier by name and tax number, the owner's tax number and the goods, a card sale refused with
  a code that is not a safe name, a Z refused without a code — for each detail: the counters by
  code (`.other`, `.no_code` included) and by call, one `diverged` entry per call with its key,
  the message with `full` only and then with all of those taken out and the sum kept, none of
  them anywhere in the heartbeat in any detail; the cap: past 10 codes `.other`, a name held
  before the cap still itself, the fallbacks taking no place.
- Teeth seen: no entry for a diverged call; the verb not counted; the message in every mode;
  the known names, or the long numbers, left in the message; the cashier's name of the shift
  open forgotten by the sale; no cap; an unsafe code used as a counter name.
- **Not verified:** a real gateway's refusal texts; on Windows (CI runs these tests there).

Which build is running (2026-12-18, Linux, on the build server):

- 4 tests (`tests/version.rs`) and the heartbeat test of `tests/heartbeat.rs` (which now expects
  `version` to be the build identity): its shape (`0.1.0+<8 hex>[.dirty]` or `0.1.0+unknown`,
  under 64 characters); `--version` / `-V` print it and the target; the heartbeat's `version`
  and `host.target`; the hash is the commit the package is checked out at. By hand: a checkout
  with changes printed `0.1.0+507e253f.dirty`; a copy outside any checkout `0.1.0+unknown`; the
  checkout built with no `git` on the PATH `0.1.0+unknown`.
- Teeth seen: the heartbeat's `version` without the build; `--version` without the target; a
  hash of another length.
- **Not verified:** the old-Windows build (`i686-win7-windows-gnu`, `-Zbuild-std`) with the build
  script; that a commit alone (no file changed) re-runs it — it watches git's `HEAD`, the branch's
  ref and `packed-refs`.

The second entrance (2026-12-22, Linux, on the build server):

- 35 tests on invented recordings: `tests/server_entrance.rs` (8: the server class's calls are
  sent as the first entrance's, or reported with a code; `show` sends nothing; the counters; the
  first entrance's lines unchanged), `tests/server_add_in.rs` (16: the add-in's methods, the check
  package, its tax and payment tables, `--advance-form`), `tests/server_pairing.rs` (5: receipt
  numbers by register and process, an old state file), `tests/server_shift.rs` (6: a shift
  compared by itself, summed over its processes, with the register's own Z).
- Teeth seen (each broken on a copy, its tests RED): a `Server.FiscalReceipt` silently ignored;
  receipt numbers paired by process only — two registers swap them; the automatic comparison not
  seeing a server shift; `--server-entrance show` sending; `ProcessCheck`'s check package taken
  from the parameters after the call, unconverted.
- **Not verified:** any real recording of this entrance. Not known until the first one: whether
  1C writes the package's attributes as assumed here and which values of `Tax` it really sends;
  how many 1C processes work one register; whether the register's kept reply carries the receipt's
  `CheckID` (without it a return goes without its reference); whether a package of a return names
  its original anywhere (none is known: such a return is sent without a reference). Nor a run
  against a gateway, nor Windows.

`answer` (2026-12-23, Linux, on the build server):

- The paper: `src/printing.rs` (9 tests: each kind of item converted, the addresses) and 10 tests
  in `tests/answer_service.rs` against a stub print service — what is printed and what is not,
  the same reply to 1C with the print service down, silent or refusing, the list of what was not
  printed, the same document under the same job id, the session's own print service, the copy.
  The request is read by the print service's own types. **Not verified:** a real print service, a
  real printer, a terminal server, what a real 1C sends to `PrintByCheckFn`.
- 11 tests of `tests/answer_reply.rs`: every method's reply, both outcomes, as a pure function; the
  fixture of names and numbers.
- 45 tests of `tests/answer_service.rs` (the 10 above among them) drive the **engine inside the
  test's own process**, over HTTP against a stub gateway: the three outcomes; both kinds of a
  pending document — by the stub's log of requests, one that may never have arrived is not sent by
  another document, by a status read or by a restart, and is sent by the same receipt within the
  window and by `resend`; the window's end; 202 after a lost answer; the budget; a person's
  orders; restarts; the state file's mode; what the journal, the state view and the refusals hold.
- 4 tests of `tests/answer_program.rs` drive the **built program**: three tills on two registers
  in a row and at once, every answer and every console line read; 2000 calls while nobody reads its
  console; `answer-pending`; that a program started by a test ends with it and inherits nothing.
  `tests/cli.rs` has the refused starts. An earlier version, tested only through its engine, held
  the console's lock and never answered a call.
- Seven deliberate faults, each seen red by the test meant for it: a document sent by another
  one, `held` after a lost answer, no end to the window, a status read that makes an orphan, 10 s
  beyond the budget, the console's lock held, an answer that waits for the console.
- **Not verified:** a real 1C, a real gateway behind it; on Windows it is built, not run; what a
  real 1C / BAS reads of each reply and which `Tax` values its packages carry.
