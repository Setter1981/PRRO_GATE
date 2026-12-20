# Print service

`print-service` is a small program that runs on the same computer as the programs that print.
It puts ready-made print jobs on paper. A program (any program, in any language) sends it a job
made of plain print elements — lines of text, a name with a price, a dividing line, a QR code,
paper feed, cut, cash drawer — and names the printer. The service lays the job out for that
printer, refuses at once what the printer cannot print, and sends the printer's own commands to
it.

It is a general product: it knows nothing about receipts, registers or taxes. The JSON it speaks
is described for programmers in the `print-contract` crate (`rust/print-contract/src/lib.rs`);
this page is for the person who installs and sets it up.

**This version (P1)** prints to network printers that take ESC/POS commands over TCP (almost
every receipt printer with a network socket, usually port 9100), and can write each job into a
folder instead (for tests). Printing through the Windows print system comes in the next version.

## How it works

- **One service, many printers.** Every printer is a named entry of the settings (`front`,
  `kitchen`, …). A request names the printer.
- **A queue per printer.** Every printer has its own queue and its own worker. A printer that
  hangs (paper out, switched off) only holds up its own jobs; the others keep printing.
- **Checked at the door.** A job is laid out when the service accepts it. A letter the printer's
  code page does not have, or a QR code on a printer without QR, is refused at once with the
  item and the letter named — the service never prints `?` instead. A cut or a cash drawer
  pulse on a printer without a cutter / drawer is simply skipped, and the answer says so.
- **Two ways to send.** "Print and tell me" (`"mode": "wait"`) answers when the printer took the
  job, failed, or when the time the caller gave ran out (the job then stays in the queue and is
  still printed). "Print and forget" (`"mode": "queue"`) answers at once. Every wait is bounded
  by the service's maximum (`max_wait_ms`).
- **No double prints on a network retry.** A request may carry a `job_id`. The same `job_id` for
  the same printer, while it is among that printer's last 200 jobs, is not printed again.
- **No retries.** A job the printer refused is reported `failed` and not sent again by the
  service; to print again, the program sends a new request.
- **Memory only.** The queues and the remembered job ids are kept in memory. **A restart drops
  the jobs that were still queued** and forgets the job ids.

## Running it

```
print-service --config /etc/print-service/settings.toml
```

It serves until Ctrl-C (or SIGTERM on Linux). On the stop it accepts nothing new, gives each
printer up to `stop_grace_ms` to finish the job it is printing, drops what is still queued, and
exits. The log goes to the standard error output, one line per job (printer, job id, outcome,
bytes, milliseconds — never the job's text).

A wrong settings file stops the start with a message that names the entry, for example:

```
Error: the settings are refused

Caused by:
    printer #2 ("kitchen"): unknown method "usb" (known: escpos_tcp, file)
```

## Settings

A TOML file. Everything except the printers has a default.

```toml
# Where the service listens. Only this computer in this version: a non-loopback address
# (0.0.0.0, a network card's address) is refused at start.
listen = "127.0.0.1:9120"
# The longest any request may wait, in milliseconds.
max_wait_ms = 10000
# Jobs a printer's queue holds besides the one being printed; one more is refused "queue_full".
queue_len = 50
# How long a printer may take to take one job before it is reported failed.
write_timeout_ms = 5000
# On a stop: how long the printers may take to finish the job in hand.
stop_grace_ms = 5000
# May a request describe a printer itself (address and capabilities) instead of naming one?
allow_inline_printer = false
# error, warn, info, debug or trace.
log_level = "info"

[[printer]]
name = "front"
method = "escpos_tcp"
address = "192.0.2.10:9100"
base = "80mm"
code_page = "cp1251"
code_page_number = 46
cut = "partial"
drawer = true

[[printer]]
name = "kitchen"
method = "escpos_tcp"
address = "192.0.2.11:9100"
base = "58mm"
code_page = "cp1125"
qr = "none"

[[printer]]
name = "archive"
method = "file"
dir = "/var/lib/print-service/out"
base = "80mm"
```

(The addresses above are documentation examples, not real devices.)

### A printer

| key | what | |
|---|---|---|
| `name` | how requests name it: letters, digits, `-`, `_`, `.` | required, unique |
| `method` | `escpos_tcp` (a network printer) or `file` (a folder). `windows` is refused: next version | required |
| `address` | `host:port` of the printer (`escpos_tcp`) | required for `escpos_tcp` |
| `dir` | the folder (`file`): each job becomes one `.prn` file with exactly the printer's bytes | required for `file` |
| `base` | `58mm` or `80mm` paper | required |
| `chars_per_line` | characters on a line (16–128) | from the base |
| `code_page` | `cp866`, `cp1125` or `cp1251` | from the base |
| `code_page_number` | the number the printer knows that code page by | the page's usual number |
| `cut` | `none`, `partial` or `full` | from the base |
| `qr` | `native` (the printer draws QR codes) or `none` | `native` |
| `drawer` | a cash drawer is connected to the printer | `false` |

What the bases give:

| | 58mm | 80mm |
|---|---|---|
| characters per line | 32 | 48 |
| cutter | none | partial |
| QR | native, module 5 | native, module 6 |
| code page | cp866, number 17 | cp866, number 17 |
| drawer | no | no |

### Code pages — read this for Ukrainian text

A receipt printer prints one byte per letter, from a table it calls a code page. Which letters
exist depends on the page:

| page | Ukrainian і І ґ Ґ | є Є ї Ї | usual number |
|---|---|---|---|
| `cp866` | **no** | yes | 17 |
| `cp1125` | yes | yes | 44 |
| `cp1251` | yes | yes | 46 |

The bases default to `cp866` (number 17) because almost every printer has it — but it has **no
Ukrainian і and ґ**, so Ukrainian text is refused until the printer is set to `cp1251` or
`cp1125`. The "usual number" is Epson's numbering; printers of other makes often number their
tables differently. Print the printer's own self-test page (usually: hold the feed button while
switching it on) — it lists its code pages and their numbers — and set `code_page_number`.
Then print the service's test sheet (below): if the Ukrainian letters on it come out wrong, the
number is wrong.

## Routes

Local HTTP + JSON on the `listen` address. Every request and answer carries
`"schema_version": 1`. The HTTP status mirrors the answer (200 printed / queued, 202 accepted
but not finished, 502 failed, 4xx / 503 refused), but always read the JSON.

### Print — `POST /v1/print`

```json
{
  "schema_version": 1,
  "printer": "front",
  "mode": "wait",
  "wait_ms": 3000,
  "job_id": "order-1042",
  "items": [
    {"kind": "text", "text": "SHOP", "align": "center", "bold": true, "size": "double"},
    {"kind": "rule", "ch": "="},
    {"kind": "pair", "left": "Хліб", "right": "25.00"},
    {"kind": "qr", "data": "https://example.com/r/1042"},
    {"kind": "feed", "lines": 3},
    {"kind": "cut"},
    {"kind": "drawer"}
  ]
}
```

Answers:

```json
{"schema_version": 1, "outcome": "printed", "job_id": "order-1042"}

{"schema_version": 1, "outcome": "printed", "job_id": "order-1042",
 "skipped": [{"index": 6, "kind": "drawer"}]}

{"schema_version": 1, "outcome": "accepted_not_finished", "job_id": "order-1042"}

{"schema_version": 1, "outcome": "refused", "reason_code": "char_not_in_code_page",
 "reason_text": "item 2: 'і' (U+0456) cannot be printed in code page cp866",
 "job_id": "order-1042", "item_index": 2, "character": "і"}

{"schema_version": 1, "outcome": "failed", "reason_code": "device_connect",
 "reason_text": "cannot connect to 192.0.2.10:9100: Connection refused (os error 111)",
 "job_id": "order-1042"}
```

The items: `text` (`align` left / center / right, `bold`, `size` normal / double_height /
double_width / double; long text wraps at spaces, `\n` starts a new line), `pair` (left part
at the left edge, right part at the right edge; a long left part wraps and the right part stays
on its last line), `rule` (a full line of one character, `-` by default), `qr` (`data`,
optional `size` 1–16), `feed` (`lines`), `cut`, `drawer`. An unknown kind is refused, never
skipped.

`printed` means the printer **took the bytes** (the connection was made and every byte was
written). It does not mean the paper came out: this version does not ask the printer about
paper-out or an open cover.

The reason codes (`reason_code`): `bad_request`, `bad_schema_version`, `unknown_printer`,
`inline_printer_off`, `bad_printer`, `unknown_item`, `bad_item`, `char_not_in_code_page`,
`qr_not_supported`, `queue_full`, `stopping` (all `refused`); `device_connect`,
`device_write`, `device_timeout` (all `failed`). Their meaning is in the `print-contract` crate.

### Every printer — `GET /v1/printers`

What the service last saw of each printer, without asking them:

```json
{"schema_version": 1, "printers": [
  {"schema_version": 1, "name": "front", "method": "escpos_tcp", "state": "ready", "queued": 0,
   "capabilities": {"base": "80mm", "chars_per_line": 48, "code_page": "cp1251",
                    "code_page_number": 46, "cut": "partial", "qr": "native", "drawer": true},
   "last_printed_at": "2026-12-20T10:15:30.123Z"}
]}
```

`state` is `ready` (the last job or look reached it), `unreachable` (it could not be reached),
or `unknown` (not looked at yet, or the last look / job got no answer in time). `queued` counts
the jobs not finished yet, the one being printed included. Times are UTC.

### One printer, looked at now — `GET /v1/printers/{name}/status?wait_ms=2000`

Looks at the printer now — for a network printer: can a connection be made within the time; for
a folder: can it be written — and answers the same object as one entry of the list. `ready`,
`unreachable`, or `unknown` when the look did not finish in time. Some printers take only one
connection at a time: a look while such a printer is printing may say `unknown` or
`unreachable`.

### Test sheet — `POST /v1/printers/{name}/test?wait_ms=5000`

Prints the printer's name and settings, a ruler of the full width (to check `chars_per_line`),
the Ukrainian alphabet in its code page (letters the page lacks are listed by their codes), the
code page's upper half byte by byte (to check `code_page_number`), every text size, a pair, a
QR code if the printer has QR, and a cut. Answers like a print job.

## What it does not do (yet)

- No printing through the Windows print system, and it does not run as a Windows service — the
  next version.
- Listens on this computer only.
- No named printer models (presets) yet: every capability is set per printer.
- No pictures or logos, no barcodes, no question to the printer about paper-out.
- Nothing survives a restart: queued jobs and job ids are in memory.
- By design, never: a "COPY" mark, a record of what was printed, removing jobs from a queue,
  printing a whole job as a picture, a signal to any outside collector.
