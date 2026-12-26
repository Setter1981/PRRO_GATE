# Maria-304 mirror

The gateway side of the Maria-304 parallel run. The tap (`windows/maria304-tap`) passes 1C's
connection to the REAL Maria-304 untouched and records every byte; this program reads that
recording, turns each operation the device accepted into the command our gateway would receive
for it — on a **test** register — sends it, and compares the gateway's answer with the device's.

```
1C ─► Resonance DLL ─► maria304-tap ─► Maria-304                     (production, untouched)
                           │
                           └─► spool\frames-YYYYMMDD.jsonl ─► mirror ─► local gateway (TEST register)
```

The mirror never sends anything to the device: it does not know its address. It sends only to a
register its gateway says is a test one.

Three commands: `translate` shows what would be sent and why some operations would not be;
`run` sends it and journals what the gateway answered beside what the device answered;
`service` is `run --follow` as a Windows service — the way it runs on a register PC (below).

## Use

```
maria304-mirror translate --summary --device-map 192.168.1.50:9100=4000000001 ^
    --cashier-map "Касир 1=1234567890" --tax-map А=1 --tax-map БА=4 "%ProgramData%\PrroMaria304Tap\spool"

maria304-mirror run --state mirror.state.json --journal mirror.journal.jsonl ^
    --device-map 192.168.1.50:9100=4000000001 --gateway-map 4000000001=http://127.0.0.1:18081 ^
    --cashier-map "Касир 1=1234567890" --pay-map 1=CASHLESS_1 --tax-map А=1 --tax-map БА=4 ^
    --follow "%ProgramData%\PrroMaria304Tap\spool"
```

`maria304-mirror --version` says which build this is and what it was built for:
`maria304-mirror 0.2.4+16706dfe (x86_64-pc-windows-gnu)` — the package version, `+`, the first 8
hex digits of the commit, `.dirty` after it when the sources had uncommitted changes, `+unknown`
when built without git or outside a checkout (`build.rs`; the format every site tool shares).

The last argument is the spool folder (all its `frames-*.jsonl`, oldest day first) or spool
files in the order to read them. Without `--follow`, `run` makes one pass and exits (a finished
day); with it, it keeps watching the folder once a second (a live spool).

| Option | |
|---|---|
| `--device-map HOST:PORT=TEST` | The device, as the spool's `open` event names it (`maria304-tap frames` shows it) → the gateway's test register; a device on a COM port by its port: `COM1=TEST`. Repeatable. **A device that is not listed is never mirrored.** |
| `--gateway-map TEST=URL` | The gateway address of a test register (the gateway serves each register on a port of its own). `run` refuses to start without one for every register of `--device-map`. |
| `--cashier-map NAME=ID` | The cashier as 1C logs in on the device (`UPAS`: the text after the password, which the tap hides) → the cashier registered on the gateway. Repeatable. An operation of a cashier not listed is not mirrored (`CASHIER_NOT_MAPPED`). |
| `--pay-map FORM=TYPE` | Device payment form (0..19) → `CASH`, `CASHLESS_1`..`CASHLESS_3` or `FORM:n` (the gateway's form n). Form 0 is cash on the device and `CASH` unless given; every other form must be listed (`PAYMENT_FORM_NOT_MAPPED`). |
| `--tax-map LETTERS=GROUP` | A line's tax letters, Cyrillic `А`..`З`, **in calculation order** — one (`А`), two, or `-` for none — → the gateway's tax group number. The order is the one the `NLPR` before the line gives (a real recording: letters `АБ`, `NLPR` `БА` — excise Б first, then VAT А), else the line's own: `БА=4` says "a line taxed Б first, then А, is the gateway's group 4". The gateway's group stands for the whole combination, its order included (the group's algorithm); nothing is guessed: `АБ=4` does not match a line ordered `БА`, and a line whose key is not listed is not mirrored (`TAX_LETTERS_NOT_MAPPED`; the detail names the key). |
| `--summary` | `translate` only: the counts and what is to be mapped (below), no receipt content. It holds the cashiers' names — cut them out before sharing it. |
| `--follow` | `run` only; implied for the service. |
| `--from-now` | `run` only: with no state file yet, everything recorded so far is left out and the run starts after it (without the option a first start sends the whole spool). A receipt still open at that moment goes when it closes. A connection already open is read from its beginning — only its finished operations are left out. The first Z after it is compared from the mirror's start, not from the device's previous Z. With a state file it has no effect — a start-up command can keep it. Deleting the state file then means "from now" again: what was recorded in between is left out. |
| `--heartbeat-dir DIR` | `run` only: keep `DIR\maria304-mirror.heartbeat.json` up to date (below). Point it at the companions folder the gateway reads, `%ProgramData%\PrroWebCheckTee\companions`; made if missing. |

Without `--summary` the output of `translate` contains the receipts (goods, sums). Like the
spool, it stays on the register PC.

The last line of `translate` — with `--summary` the only one — also says what to put on the
command line. On a new site run `translate --summary` first and map what is `"mapped": false`:

```json
{"summary":{…},"unreadable_lines":0,"to_map":{
  "cashiers":{"Касир 1":{"operations":12,"mapped":false}},
  "tax_keys":{"А":{"operations":7,"mapped":true},"БА":{"operations":5,"mapped":false}},
  "payment_forms":{"0":{"operations":8,"mapped":true},"2":{"operations":2,"mapped":false}}}}
```

`cashiers` (`--cashier-map`), `tax_keys` (`--tax-map`, in calculation order) and `payment_forms`
(`--pay-map`), each with the operations it stands in: receipts closed and commands the device
accepted, of every device of the spool, mapped or not.

## What the spool must say

The spool is described in the tap's README ("What is recorded"). The mirror relies on this:

| | A TCP device | A device on a COM port |
|---|---|---|
| Known by | none of the signs on the right | the tap's `start` line, `"mode":"serial"`; or the link's `ports_open`; or an event with a number of its own |
| Device in `--device-map` | `HOST:PORT` of the `open` event | the port of `ports_open`: `--device-map COM1=4000000001` |
| Numbers (`n`) | reads only, from 0 | one numbering for reads **and** events; a day file may begin in the middle of a link, with any number |
| Ends with | `close` | `ports_closed`, the tap's `stop`, or its next `start`. **Not** `close`: that is 1C closing its port, and the link goes on under the same number |
| A missing number | nothing after it is used | a hole (below) |

**A hole in a serial link.** A line can reach the file after a later one, so a missing number is
taken as lost only once two later reads of **each** direction are recorded, or the link has ended.
The frame it cut is dropped, never guessed at; each direction is read on from the next frame that
can be recognised. The operation open across the hole is `not_mirrored`, `SPOOL_GAP`; the rest of a
receipt cut by it then shows as `RECEIPT_FRAME_ALONE` / `PARTIAL_RECEIPT`; everything later is
mirrored as usual. An operation that lay wholly inside the hole leaves no journal line: only the
hole is reported, once — `spool_gaps` in the pass's line (`file`, `conn`, `from`, `to`), the
counter `spool_gaps` and the error `spool_gap` in the heartbeat.

**When an operation without an answer is given up.** Never by time and never because 1C closed its
port: when a later command of 1C follows, or the link ends (`DEVICE_NO_ANSWER`).

**CRC.** As in the tap's own reader: on after `CSIN1`, off again after the probe byte `0x55`,
untouched by `open` and `close`; the register's `READY` to a probe is not the answer to the command
before it. Without CRC the last frame of a direction is known to be whole only when more bytes
follow it, or at an `open`, `close` or `ports_closed`: on such a link the last command before a
pause is mirrored when the next one comes or 1C closes the port. In a direction known to use CRC
these events complete nothing — the two CRC bytes may still be on their way — and there is no such
wait: the frame is whole when they are there.

**At a site, two rules for people:**

- With this build start a **new state file** (and `--from-now`). One written by a build before
  2026-12-22 counted the frames of a serial link by other rules: what it calls done, and the keys,
  can be shifted.
- **Do not remove or move away the day file a link began in** while its state file is in use: a
  link's frames are counted from its first line in the files given. The tap itself never deletes
  day files.

## The rules of `run`

| | |
|---|---|
| Order | Operations go in the order they were recorded. An operation the gateway cannot be reached for **stops the run** (exit 2); nothing after it is sent; the next start resumes there. |
| Nothing twice | Each operation goes under the key `m304mirror:<spool file>:<connection>:<frame>` — the spool file its connection began in, the tap's connection number, the number of the client frame that ended the operation (its close, for a receipt). From the recording, never from the content: two identical receipts are two receipts. Sent again, the gateway replays its own answer. |
| Progress | `--state`: client frames dealt with per connection, the device's check numbers of the receipts the gateway issued (for returns), the operations sent a second time (below), the registers whose shift is open as far as the mirror's own operations say. Rewritten after every operation. If it is lost, everything is sent again under the same keys — replayed, not issued again (but see "Not verified"). |
| Only complete lines | A last line without its line end is the tap mid-write; it waits. On a TCP connection still open only reads with no missing one before them are used (a serial link: "A hole" above), and only operations whose device answer has ended (`READY`, `SOFT…`, or a later command). |
| A test register only | Before its first POST to a register the mirror asks `GET /v1/status/<register>` and goes on only if the answer says `"fiscal_mode": "test"`. Any other mode, no such field (a gateway too old to say it), no answer: the run stops before anything is sent to it. |
| What the device refused | A command the device answered `SOFT…` is not mirrored (`DEVICE_REFUSED`, the code in the journal). Inside a receipt, a frame the device refused is not part of the device's receipt: it is left out and named in the notes; a refused close leaves the receipt open. |
| Where a receipt begins and ends | Only `PREP` begins one (a `BCHN` before it belongs to it). Receipt content on its own is `not_mirrored`, `RECEIPT_FRAME_ALONE` (an empty `PSDt`, the client's probe, is `ignored`), and nothing after it is taken for a part of a receipt. `NREP`, `nrep`, `ZREP`, `NULL` and `CAIO` are never part of a receipt: one the device accepted while a receipt stands open ends it (`not_mirrored`, `RECEIPT_NOT_CLOSED`) and is mirrored as usual; one it refused has its own `DEVICE_REFUSED` line once the receipt ends. |
| No shift open | When the gateway answers a receipt or service operation with `NO_OPEN_SHIFT`, the mirror opens the shift itself (`SHIFT_OPEN` under `<key>:open`, the operation's cashier, journalled under `actions` — not as a mirrored call) and sends the operation again under `<key>:2` (the gateway answers `<key>` with its stored refusal from then on). A Z or an X never opens a shift. |
| Zero receipts | 1C sends `NULL` twice after every Z. The first opens the shift; one on a shift the mirror already has open is not sent: journal result `ignored`, code `SHIFT_ALREADY_OPEN`, counted `ignored`. |
| A Z with no opening seen | The recording may begin mid-shift. When the mirror saw no opening of the shift (and mirrored nothing in it) and the gateway answers the X before the Z with `NO_OPEN_SHIFT`, the Z is not sent: `not_mirrored`, `NO_SHIFT_SEEN`, once. A receipt in that place is not lost: the mirror opens the shift for it (above). |
| HTTP 202 | "Accepted, still working": asked again with the same key (5 times, 2 s apart), then treated as unreachable. With `AWAITS_OPERATOR_RULING` it is an answer: the document waits for a person, asking again does not settle it. |
| HTTP 503 `GATEWAY_UPDATING` / `GATEWAY_STARTING` | "Come back": the gateway is installing a new version of itself, or starting, and recorded nothing. **Not an answer**, to a POST or to the status query: the mirror waits as the `Retry-After` header says (taken within 1..60 s; 5 s without a readable one) and sends the same request again, under the same key — not a divergence, not `gateway_5xx`, the operation not done until the real answer comes; each wait is counted `gateway_busy_waits`. One request waits 10 minutes in all at most (an install takes 10–40 s, a failed one with its rollback a few minutes); past that it is treated as unreachable: the run stops there and the next start sends it again. Ctrl+C ends a console run at once (what was being waited for is not done); the service's stop ends the wait. Any other 503 (`NODE_BLOCKED`, `DPS_UNREACHABLE`, `FN_NOT_PROVISIONED`, …) and any other 5xx is the gateway's answer, as before: journalled, a `diverged` operation, counted `gateway_5xx`; to the status query, an answer that does not say the mode. |
| Returns | The device's check number of each receipt both sides issued (the first segment of the device's `COMP` answer) is kept with the gateway's reference (`fiscal_id`). A return whose `BCHN` names a kept number goes with the gateway's reference as `return_check_number`; one that names any other goes without one, said in the notes. |
| Z | Before each Z the gateway's X report is asked (`<key>:x`) and the shift compared: the device's side summed from the recording (sale and return sums and counts from its `COMP` answers, `CAIO` in / out) since its previous Z, or since the recording began. |

The gateway's ingress takes `POST /v1/ingress/webcheck` — `maria304` is gated off there, and the
source is a label only (audit lines), never routed on — so the mirror posts under `webcheck`.

## The journal

One JSON line per operation (`--journal`):

```json
{"ts":"…","file":"frames-20261216.jsonl","conn":5,"frame":12,"op":"receipt",
 "idempotency_key":"m304mirror:frames-20261216.jsonl:5:12","result":"match",
 "steps":[{"command_type":"SELL","idempotency_key":"…","http":200,"ok":true,"document_state":"ACK",
           "fiscal_id":"…","sale_total_kopecks":11000,"return_total_kopecks":0}],
 "device":{"check":42,"sale_kopecks":11000,"return_kopecks":0,"segments":[42,11000,0,1833,0,0,0,0,0]},
 "compare":{"device":{"sale_kopecks":11000,"return_kopecks":0,"included_tax_kopecks":1833},
            "gateway":{"sale_kopecks":11000,"return_kopecks":0}},"notes":[]}
```

`segments` is the device's close answer as it came (the layout:
`rust/maria304_driver/src/protocol/comp_response.rs`). `included_tax_kopecks` is all the taxes in
the receipt as one sum, written down and **not compared**: the gateway's answer does not carry the
document's tax, so a `--tax-map` to a wrong group is still a `match`.

`result`: `match` (the gateway accepted, and its sums are the device's), `diverged` (the gateway
refused what the device accepted — `error_code` says why — or the sums differ; for a Z, the
shift's figures differ: `shift.differs`), `unverified` (accepted, but the device's answer could
not be read to compare — and every cash withdrawal, whose device answer is not known yet, and a
sale whose cash the device may have rounded: `code` `CASH_ROUNDED`),
`not_mirrored` (`code`, `detail`), `ignored` (`code`, `detail`: not sent, and nothing lost by it —
a second zero receipt). The journal carries kinds of commands, keys, sums and the
gateway's verdicts — no goods, no cashier names. The gateway's `error_message` is copied as it
is.

## The heartbeat

With `--heartbeat-dir DIR`, `run` keeps `DIR\maria304-mirror.heartbeat.json` — the companions'
contract (`docs/operations/companion-heartbeat.md`), written as `windows/webcheck-mirror` writes
its own: whole (a temporary file, then a rename), at start, every 30 s from a thread of its own,
at once after an error, and a last time with `stopped: 1` when the run ends by itself (one pass
done, or stopped on an error). A killed mirror just goes stale. A heartbeat that cannot be written
is counted and never stops the run. `version` is the build identity (`--version`).

| Counter | |
|---|---|
| `passes` | Passes over the spool. |
| `operations_posted` | Operations sent and answered: `match` + `diverged` + `unverified`. |
| `match`, `diverged`, `unverified`, `not_mirrored` | Journal results. |
| `not_mirrored.<CODE>`, `diverged.<CODE>` | The same by code: the journal's `code`; the gateway's error code, or `SUMS_DIFFER` (a receipt both accepted, other sums), `SHIFT_DIFFERS` (the shift before a Z), `HTTP_<status>` (a refusal without a code). At most 20 codes per family by name, the rest — and anything that is not `[A-Z0-9_]`, at most 40 long — in `<family>.other`, so the file stays within the 64 counters the gateway keeps. |
| `commands_posted`, `retries`, `gateway_5xx` | Every POST (repeats and the mirror's own X / shift open included); the repeats; answers 500..599. |
| `gateway_busy_waits` | The gateway's "come back" (HTTP 503 `GATEWAY_UPDATING` / `GATEWAY_STARTING`) waited for, the status query's included — not a `gateway_5xx`. |
| `ignored`, `unreadable_lines`, `shift_opened` | Client frames of no fiscal meaning, and zero receipts on a shift already open; spool lines that are not spool lines; shifts the mirror opened. |
| `spool_gaps` | Holes in a serial link's numbers, each once. |
| `spool_lines_pending` | **Gauge**: complete spool lines (reads) not dealt with yet — how far behind the tap. |
| `state_writes_failed`, `journal_writes_failed`, `heartbeat_writes_failed` | Failed writes. |
| `stopped` | **Gauge**: 1 in the last file of a run that ended by itself. |

`last_errors` (the newest 20): `diverged` — the operation's key and kind, what the device answered
(accepted; its check number and sums), what the gateway answered (HTTP status, error code, its
message), the gateway's sums when they differ, the shift figures that differ before a Z;
`gateway_unreachable`, `not_test_register`, `spool_newer_format`, `spool_read_failed`, `spool_gap`,
`state_read_failed`, `state_write_failed`, `journal_write_failed`, `panic`.

**Never in the file:** tax numbers, cashier names or ids, goods, card data, passwords. Counter
names are fixed or checked codes; the gateway's error code and message are cleaned before they go
into a text — every value the mirror itself sent for the operation (the cashiers of
`--cashier-map` and the device's cashier name, goods names, codes and stamps, discount names, the
card slip's fields) is written `***`, and every run of 8 or more digits `#`. Amounts in the
gateway's message stay (owner's rule for the test period); the fiscal number of the test register
can appear in the texts of `not_test_register` and `gateway_unreachable`. The device's cashier
names are shown by `translate` only (`to_map`), never written to the heartbeat or the journal.

## As a Windows service

On a register PC the mirror runs as a Windows service: no window that somebody could close,
started with Windows (nobody needs to log on), started again after a crash, stopped gracefully by
the service manager. **This replaces starting it from the Windows Task Scheduler**, which is no
longer needed: remove such a task before installing the service — two mirrors must not share a
state file; the service goes on from the state file the task's mirror left. The commands, their
words and their exit codes are those of `windows/webcheck-mirror`. From an administrator's
command prompt:

```
maria304-mirror service install --name PrroMaria304Mirror ^
    -- --state "C:\PRRO Rig\maria.state.json" --journal "C:\PRRO Rig\maria.journal.jsonl" ^
    --device-map 192.168.1.50:9100=4000000001 --gateway-map 4000000001=http://127.0.0.1:18081 ^
    --cashier-map "Касир 1=1234567890" --pay-map 1=CASHLESS_1 --tax-map А=1 --tax-map БА=4 ^
    --from-now --heartbeat-dir "%ProgramData%\PrroWebCheckTee\companions" ^
    "%ProgramData%\PrroMaria304Tap\spool"
sc start PrroMaria304Mirror
```

| | |
|---|---|
| Install | Everything after `--` is `run`'s arguments, checked exactly as `run` checks them: a set `run` refuses is refused with `run`'s own message and nothing is registered. The last argument is the spool **folder** (one; it need not be there yet), not files. `--follow` is implied. Relative paths (`--state`, `--journal`, `--heartbeat-dir`, the spool folder, `--log-dir`) are made full first: a service starts in the Windows system folder. Cyrillic and spaces in the arguments are kept as given. The service runs as LocalSystem, starts with Windows, and after a crash is started again in 60 s, 60 s, then 300 s (the count starts over after a day without one). It is registered, not started: `sc start NAME`. A name already installed is refused. The command line it is started with is `maria304-mirror.exe service run --name NAME --log-dir DIR -- <run's arguments>` (`sc qc NAME` shows it — the cashiers of `--cashier-map` included). |
| Log | What `run` prints — a line per pass that did something, the reason a pass failed — goes to `DIR\maria304-mirror-service-YYYY-MM-DD.log`, each line after its time (UTC; the file's day is the UTC day). `DIR` is `--log-dir`, by default the folder `logs` beside the journal. The newest 30 of these files are kept; other files are never touched. No receipt content, no cashier. A line that cannot be written is lost; it never stops the mirror. |
| Gateway down | A pass that fails for a reason that can pass by itself — the gateway not reached, starting or being updated, not saying the register's mode (not set up yet), a file held by another program — does **not** end the service: the reason goes to the log and the heartbeat, and 20 s later the pass starts again from the operation it stopped at, under the same key. |
| Spool folder missing | Or unreadable: tried again every 20 s with a line in the log; the service does not stop. |
| When the mode is asked | Before the first command to a register, not at the start: a register that is not a test one stops the service at the first operation recorded, with nothing sent to it. |
| `--from-now` | Done at the first pass that can read the spool folder and write the state file; at every later start the state file is there and the option has no effect. |
| What waiting would not mend | A register its gateway says is not a test one (another `fiscal_mode`, or HTTP 403: the address is another register's), a damaged state file, arguments `run` refuses (another version of the program, a hand-edited command line), a heartbeat folder that cannot be made: one line in the log, and the service stops with exit code 2 (`sc query NAME`: `SERVICE_EXIT_CODE : 2`). It is not started again by itself: somebody has to look. |
| Stop | `sc stop NAME` (or the Services list, or the machine shutting down): no further request is sent; the answer to the one in progress is waited for up to 20 s, and its operation journalled and saved; every wait (for a gateway being updated, between tries, after a failure) ends at once. A request not answered in those 20 s is left: its operation is not done, and the next start sends it again under the same key — the gateway replays what it did. The service manager is told 30 s. The heartbeat's last write says `stopped: 1`. |
| Uninstall | `maria304-mirror service uninstall --name NAME [--wait-seconds N]`: a graceful stop (waiting up to N s, default 90), then the service is removed. A service that does not stop in time is left installed and running — never killed. The state file, the journal, the heartbeat and the logs stay. |
| By hand | `service run` is for the service manager only; in a console it is refused. On a system other than Windows a complete `service` command answers one line and exits 2. |

`src/service.rs` and `src/service_windows.rs` are copies of `windows/webcheck-mirror`'s; two things
differ. There a damaged state file is a failed pass tried again every 20 s (here it stops the
service), and it has no check of the register's mode. There a gateway that takes a request and
never answers holds a stop up to 2 minutes per attempt; here at most 20 s.

## What is translated

The translator is `rust/maria304_driver/src/session/canonical.rs`; its module documentation has
the field-by-field table.

| Maria | Gateway |
|---|---|
| `PREP`, sale lines (`FICD` / `FISC`), close `COMP` / `comp` | `SELL` |
| `BCHN`, `PREP`, return lines (`BFCD` / `BFIS`), close | `RETURN` |
| a receipt holding one `CSHG` and no line | `CASH_ADVANCE_EPZ` |
| `CAIO` `I` / `O` | `SERVICE_IN` / `SERVICE_OUT` |
| `nrep` | `SHIFT_OPEN` |
| `NULL` (zero receipt) | `SHIFT_OPEN`; "already open" is a match; ignored when the mirror has the shift open |
| `NREP` | `X_REPORT` (the mirror's own), then `Z_REPORT` |
| `ZREP` | `X_REPORT` |

**Receipt adjustments** (`AddDiscount` and the like) all go by one rule. The names that begin
with `m`, and `BAAR`, take their sum off the receipt; the others add it. Without tax letters they
are netted into the receipt's one discount or markup. With tax letters the sum is put on the lines
with the same letters, in proportion to what the lines come to, to the last kopeck. The order of
the letters does not count here, unlike in `--tax-map`: an adjustment has no way to say a
calculation order, so `АБ` is also the lines keyed `БА`. This rule has not been seen on a real
device. The journal's notes name the kinds, never the description.

**Cash rounding.** The gateway's request has no field for it. While the device was allowed to
round (`SZKR1`, at most what `PZKR` last set or answered; 9.99 when it never did), a sale whose cash
is above its total by no more than that is sent and is `unverified`, `CASH_ROUNDED` — the gateway
has the difference as change; one whose cash is below its total by no more than that, and a return
off by it either way, is `not_mirrored`, `CASH_ROUNDED` — the gateway would refuse it as underpaid.

**Not mirrored**, with a code: those of "Every command" below, `UNKNOWN_OPCODE`,
`RECEIPT_FRAME_ALONE`; `CANCELLED`, `RECEIPT_NOT_CLOSED`, `PARTIAL_RECEIPT` (a close without its
`PREP`: the start is not in the recording), `DEVICE_REFUSED`, `DEVICE_NO_ANSWER`,
`SPOOL_GAP`, `DEVICE_NOT_MAPPED`, `NO_CASHIER`,
`CASHIER_NOT_MAPPED`, `NO_SHIFT_SEEN` (a Z, above); and every refusal of the translator
(`LINE_SUM`, `TAX_LETTERS_NOT_MAPPED`, `PAYMENT_FORM_NOT_MAPPED`, `CALC_ORDER` (an `NLPR` that
does not order exactly the line's two taxes), `TAX_NOT_INCLUDED`, `TOTAL_MISMATCH`,
`PAYMENT_MISMATCH`, `NO_PAYMENT`, `CASH_ROUNDED`, `ADJUSTMENT_GROUP_HAS_NO_LINES`,
`ADJUSTMENT_EXCEEDS_GROUP`, `UNHANDLED_FRAME`, `PARSE`, …) with the frame, its opcode and
the field in `detail`.

**Ignored** (counted): everything of no fiscal meaning. Between the frames of a receipt such a
command is not part of it; what was printed there is named in the receipt's notes.

## Every command

Every command name the vendor's client library can send, and the few more the driver knows. The
same list, by class, is `rust/maria304_driver/src/session/opcodes.rs`; the translator and the
splitter both go by it (`tests/readme.rs` keeps this table in step). A name not here is not
mirrored: `UNKNOWN_OPCODE` on its own, `UNHANDLED_FRAME` in a receipt.

Only the commands of an ordinary sale and return, the shift and service cash have been seen in a
real recording. Everything else here is built and tested from the format alone.

| Command | Class | What happens |
|---|---|---|
| `PREP` | receipt open | The body is the department. |
| `BCHN` | return reference | `return_check_number`: the gateway's reference of the receipt with that device number. |
| `FICD`, `BFCD` | line (article mode 2) | A line sold / returned. |
| `FISC`, `BFIS` | line (article mode 0) | The same. Also on the wire: the rate of each tax — not checked, the gateway's rate is not known here — and its kind: a tax added on top of the price is refused, `TAX_NOT_INCLUDED`. |
| `ARFI`, `ARBF` | line (programmed article) | Refused, `PROGRAMMED_ARTICLE_NOT_SUPPORTED`: the goods are in the device's memory. The library never sends them. |
| `NLPR` | line attribute | The calculation order of the line's two taxes (`--tax-map`). |
| `ACLD` | line attribute | The line's excise stamps. |
| `FINF` | line attribute | The line's extra name, after its name and a space; the whole at most 128 characters, a cut is noted. |
| `TGCD` | line attribute | The line's barcode. |
| `mDIS` | adjustment | Discount: off the receipt. For this row and the next five: on tax letters, it goes to the lines with those letters in any order — a rule not seen on a real device. |
| `mSRT`, `SERT` | adjustment | Gift certificate: off / onto the receipt. |
| `mBNS`, `BONS` | adjustment | Bonuses: off / on. |
| `mCLC`, `CLCR` | adjustment | Club card: off / on. |
| `mAVN`, `AVNS` | adjustment | Advance: off / on. |
| `BAAR`, `BAAV` | adjustment | Advance refund: off (goods received) / on. |
| `PSDt` | payment detail | The card slip of a payment form; without a body, a probe — ignored. |
| `CSHG` | payment detail | Alone in a receipt: `CASH_ADVANCE_EPZ`. Beside anything else refused, `CASH_WITHDRAWAL_SHAPE`. |
| `FOPL` | payment detail | Extended payment ids: a note, not money. |
| `CVAL` | payment detail | Foreign currency, by its name; the layout is not known: refused, `UNHANDLED_FRAME` (alone, `RECEIPT_FRAME_ALONE`). |
| `COMP`, `comp` | close | The payments through `--pay-map`: forms 0..3 / any of 0..19. The RRN is a note. |
| `CANC` | cancel | The receipt is not mirrored, `CANCELLED`; with none open, ignored. |
| `nrep` | service operation | `SHIFT_OPEN`. |
| `NULL` | service operation | `SHIFT_OPEN`, or ignored on a shift already open. |
| `CAIO` | service operation | `SERVICE_IN` / `SERVICE_OUT`. |
| `NREP` | service operation | `Z_REPORT` (after an `X_REPORT` of the mirror's own). |
| `ZREP` | report | `X_REPORT`. |
| `FIRN`, `IREN`, `FIRP`, `IREP` | report | Period reports, by Z numbers and by dates: refused, `PERIOD_REPORT` — the gateway's request holds neither, and its ingress does not take the command. |
| `PRAV`, `AVLS`, `CAVL`, `PRBA` | advance receipt | Refused, `ADVANCE_RECEIPT_NOT_SUPPORTED`. The close of such a receipt is a close without a `PREP`: `PARTIAL_RECEIPT`. |
| `PPRE`, `PSPR`, `PRPR`, `PSUM` | transfer receipt | Refused, `TRANSFER_RECEIPT_NOT_SUPPORTED`. |
| `GRBG`, `GREN`, `TEXT`, `CTXT`, `PCOD`, `GCPR`, `GCSZ`, `GCLN` | non-fiscal: goods groups, free text, barcodes, pictures | Ignored; in a receipt, a note. |
| `DBEG`, `PRTX`, `SLPB`, `COPY`, `ARTZ`, `DIZV`, `PFOP` | non-fiscal: text documents, a copy, the article, discount and payment-id reports | Ignored. |
| `KASS`, `CUTR`, `FEED`, `BEEP`, `DISP`, `DISp`, `DIsp` | non-fiscal: drawer, cutter, paper, sound, display | Ignored; in a receipt, a note. |
| `CPNX`, `CPCL`, `CPPR`, `PRBF`, `PRFN`, `CLBF`, `CLFN`, `FNST`, `BFST` | non-fiscal: the coupon printer | Ignored. |
| `CONF`, `CONf`, `GETD`, `GLCN`, `ZSTA`, `CCAS`, `CFIS`, `CFOP`, `CNAL`, `ARTD`, `XMLS`, `XMLX` | read | Ignored. |
| `SYNC`, `MDMD`, `SPKF`, `TSES` | read: the keep-alive, settlement | Ignored. |
| `CSIN`, `UPAS`, `SVSL` | session | Ignored; the cashier of `UPAS` is the operation's (`--cashier-map`). |
| `SZKR`, `PZKR` | setup: cash rounding | Not mirrored, `CASH_ROUNDING`, and followed: see "Cash rounding" above. In a receipt, a note. `PZKR` without a number is a read: ignored. |
| `NALG`, `NNAM` | setup: the device's tax table | Refused, `DEVICE_TAX_PROGRAMMING`. |
| `HEAD`, `BOTM`, `BOTm`, `LUPC`, `AUPC`, `CHQR`, `TMOD`, `NCDC`, `STFL`, `PPOD`, `TABL`, `DEPT`, `NPDI`, `ZDNM`, `ARMO`, `prds`, `pset`, `SPAS`, `CTIM`, `BLFI`, `DSTR` | setup | Ignored. |

## Build and test

A standalone package — not a member of the gateway workspace under `rust/` — that compiles
`rust/maria304_driver` without its `runtime` feature (no async runtime, no TLS).

```
cd windows/maria304-mirror
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
cargo build --release --locked      # target\release\maria304-mirror.exe on Windows
```

## Verified / not verified

Verified (2026-12-16, Linux, on the build server): 22 tests over spools written the way the tap
writes them (the login's password and CRC hidden, CRC on after `CSIN1`) with frames from the
emulator's own codec, against a stand-in gateway that keeps a shift and a ledger and replays
keys: a sale sent once under its place's key, matched, nothing on a second pass, the same key
after a lost state; two identical receipts two keys; device refusals (a command, a line, a close)
not mirrored; cancelled and unclosed receipts; the gateway's refusal journalled as a divergence;
differing sums; the shift opened on `NO_OPEN_SHIFT` and `<key>:2`, also after a restart; 202
polled; a return rewritten to the gateway's reference across a restart, and one sent without;
X before Z and the shift compared (equal, and short by a receipt not mirrored); a register not
called test, or a gateway that does not say, never posted to; a live spool followed (an unfinished
line, an answer not ended, a read missing); an unmapped device; an unreachable gateway stopping
and resuming; `translate`; the HTTP client against a local server; the command line's refusals.
The requests themselves are pinned in `rust/maria304_driver/tests/golden/canonical/` and read by
the gateway's own request types and converter (`rust/prro/tests/ingress_dto_parity.rs`).

Heartbeat (2026-12-18, Linux, on the build server): 6 tests — the counters and the divergence
entries of a pass (a match, a refusal, other sums, a period report, an ignored frame), the file's
shape and build identity; invented tax number, cashier name, goods, card number and an unhidden
login password planted in the spool, the mappings and the gateway's own code and message, none of
them in the file while the message's amount is; codes past 20 per family counted as `other`, at
most 64 counters; the backlog of a live spool, of a finished one and of a connection cut in a
frame; a run stopped by the gateway (`gateway_unreachable`, retries, what is left); the program
itself stopped by a register not called a test one (`not_test_register`, `stopped: 1`). Thirteen
mutations of the code each turned a test red. The Windows build (`x86_64-pc-windows-gnu`, and the
old-Windows `i686-win7-windows-gnu` one) compiles; it has not run on Windows (`ver`, the rename
over a file the gateway reads).

Service (2026-12-22, Linux, on the build server): the command line and its round trip through the
command line Windows keeps (Cyrillic, spaces, quotes, backslashes), the day's log, and the loop
the service runs against a stand-in gateway — a stop during a request, during a request never
answered, during the gateway's "come back" and during the pause after a failure; a gateway not
reached and a spool folder not there yet tried again; a register that is not a test one and a
damaged state file ending it with exit code 2; `--from-now` across a restart. Every test of the
loop has a limit of its own (5 s, the whole service 10 s) and fails at it.

A serial link (2026-12-22, Linux, on the build server): 12 tests over spools written as the tap
writes a COM port's — a live link sent operation by operation, a day file beginning in the middle, an
answer recorded after 1C closed its port, probes and CRC, a hole and a line only late, `--from-now`
in the middle of a link, the ends of a link, the last frame without CRC, TCP as before; and one
byte stream cut by the mirror and by the tap's own reader (`windows/maria304-tap/src/frames.rs`,
compiled into the test) into the same frames.

**Not verified** — has never run:

- the service under a real service manager (install, start, stop, restart after a crash,
  uninstall): `src/service_windows.rs` is compiled for Windows only and no test here runs it;
- `run` over a real Maria-304 recording. The first one (December 2026) gave counts and shapes
  only — the tax key, the four-digit codes and the second `NULL` follow it; every frame in the
  tests is written from the parser's layout tables, and the open questions are
  `session::receipt`'s `LAYOUT-OPEN` notes;
- against the real gateway, on Windows, or `--follow` over hours;
- a lost state file after a `NO_OPEN_SHIFT`: the operation is sent under `<key>` again, the
  gateway answers `INBOX_REJECTED` (its stored refusal) and it is journalled as diverged — the
  document issued under `<key>:2` before is not lost, but not paired either.
