# Companion heartbeat — file contract

Programs that run beside the gateway on the same PC ("companions") report that they are alive,
what they have done and what went wrong by keeping one small JSON file each in a shared
folder. The gateway's telemetry reads those files and forwards them. This document is the
contract between the **writers** and the **reader**; the reader is built from it.

Writers today:

| Component | What it is | Writer code |
|---|---|---|
| `webcheck-tee` | COM pass-through loaded **inside 1C's process** | `windows/webcheck-tee/src/Heartbeat.cs` |
| `webcheck-mirror` | Replays the tee's spool against the gateway | `windows/webcheck-mirror/src/heartbeat.rs` |
| `webcheck-answer` | Answers 1C from the gateway in WebCheck's place (`prro-webcheck-mirror answer`) | `windows/webcheck-mirror/src/heartbeat.rs`, `src/answer_service.rs` |
| `maria304-tap` | Recorder between 1C and a Maria-304 | `windows/maria304-tap/src/heartbeat.rs` (fields: its README) |
| `maria304-mirror` | Replays the tap's spool against the gateway | `windows/maria304-mirror/src/heartbeat.rs` (counters and kinds: its README) |

## 1. Folder

One companions folder per PC. The default is

```
%ProgramData%\PrroWebCheckTee\companions\
```

- **webcheck-tee** writes there by default; the environment variable
  `PRRO_WEBCHECK_TEE_COMPANIONS` (of the 1C process) overrides the folder.
- **webcheck-mirror** writes only when started with `run --heartbeat-dir <folder>`; there is no
  default. Point it at the same folder as the tee.
- **webcheck-answer** writes only when started with `answer --heartbeat-dir <folder>` (the site kit's
  service is); the same shape, `host` and timing as webcheck-mirror's.
- **maria304-tap** always writes its heartbeat in its spool folder (its `status` reads it there),
  and ALSO in the companions folder when started with `--heartbeat-dir <folder>` (`run`, or
  `service install`). It writes every 10 s; it has no `rss_bytes` on Windows.
- **maria304-mirror** writes only when started with `run --heartbeat-dir <folder>`, as
  webcheck-mirror; same shape, `host` and timing as webcheck-mirror's.
- Writers create the folder if it is missing.

The reader is configured with the folder path and reads **every** file in it whose name ends
exactly in `.heartbeat.json` (not recursive).

## 2. File name

```
<component>.heartbeat.json
```

`<component>` matches `[a-z0-9-]+` and equals the file's `component` field. A writer's temporary
files are named `<component>.heartbeat.json.<pid>.tmp` — **the reader must ignore every name that
does not end in `.heartbeat.json`**.

## 3. Atomic replacement

A writer never writes into the file itself. Each update is:

1. write the complete JSON document to the temporary file in the **same folder**;
2. flush it to disk;
3. rename it over `<component>.heartbeat.json` (mirror: `std::fs::rename` — `rename(2)` /
   `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`; tee: `File.Replace` — `ReplaceFileW` — or `File.Move`
   when the file does not exist yet).

So a reader sees the previous complete file or the next complete file, never a mix or a
truncated one. Reader rules:

- Open, read the whole file, close at once. On Windows open it **with delete sharing**
  (`FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` — Rust's `std::fs::read` does this; .NET
  `File.ReadAllText` does not, and would make a writer's rename fail for that instant).
- A read can still fail for an instant while a rename is under way (not found, sharing
  violation, access denied) or, after a power loss, find a damaged file. Treat any failed read or
  unparsable content as "no new data this cycle": keep the last good copy, try again next cycle.
  One failed read is never "dead" — only staleness is (section 5).

Encoding: UTF-8 without BOM, one JSON object, no trailing newline required.

## 4. When it is written

- At least every **60 s** while the component is alive (both writers rewrite every 30 s, from a
  thread of their own — not from the work they do, which may block for minutes).
- Promptly after an error: the mirror at once, on the thread that saw it; the tee within about
  a second, from its timer, at most once a second.
- The mirror, when it ends by itself (a single pass finished, or the run stopped on an error),
  writes a last time with `counters.stopped = 1`. A process that is killed or crashes simply
  stops updating its file.

## 5. Staleness and state

The reader derives one state per file, using its own clock against the file's `updated_at`
(writer and reader share the PC's clock):

| State | Condition |
|---|---|
| `stopped` | `counters.stopped == 1` (any age) — ended on its own |
| `alive` | otherwise, `now − updated_at ≤ 180 s` |
| `stale` | otherwise (`> 180 s` = 3 × 60 s): killed, crashed, hung, or its host is not running |
| absent | no file: never ran here, or not configured |

An `updated_at` in the future (clock set back) counts as fresh.

## 6. Fields

```json
{"schema_version":1,"component":"webcheck-mirror","version":"0.1.0","pid":123,
 "started_at":"2026-12-11T10:00:00Z","updated_at":"2026-12-11T10:01:00Z",
 "rss_bytes":12345678,
 "host":{"os_family":"windows","os_version":"10.0.22631.4602","arch":"x86_64"},
 "counters":{"match":187,"diverged":2,"not_mirrored":23,"spool_lines_pending":0,"stopped":0},
 "last_errors":[{"at":"2026-12-11T10:00:30Z","kind":"gateway_unreachable","text":"…"}]}
```

| Field | Type | Meaning |
|---|---|---|
| `schema_version` | integer | `1`. A reader that meets a higher number reports the file as "unsupported schema" and uses nothing from it but its presence. |
| `component` | string | As in the file name. |
| `version` | string | The writer's own version. `maria304-tap`, `maria304-mirror` and `webcheck-tee` write their build identity the gateway's way: `<version>+<first 8 hex digits of the commit>` (`0.1.0+16706dfe`), `.dirty` after it when built from uncommitted changes, `<version>+unknown` when built without git; at most 64 characters. The gateway relays it unchanged (cut at 64 characters); the collector keeps and shows it as sent. |
| `pid` | integer | The writing process. |
| `started_at` | string | When this process's heartbeat began. |
| `updated_at` | string | When this file was written. |
| `rss_bytes` | integer or `null` | Resident memory of the writing process, `null` when not cheaply available. For the tee this is **1C's** process (the tee lives in it). |
| `host` | object, optional | Where the component runs (section 7). Every field in it is optional and may be `null`. |
| `counters` | object, string → unsigned integer | Free-form names (section 7). Counts are cumulative since (`pid`, `started_at`): a change of either is a **reset**, not a decrease — unless `counters_since` says otherwise. Names documented as current values (gauges) are not counts. |
| `counters_since` | string, optional | `install`: the counts are cumulative since the component was installed — kept across its restarts — and a value lower than the one before means they were reset (counted from zero). Absent: since (`pid`, `started_at`), as above. The gateway forwards it as written (cut at 32 characters) and reads nothing by it; the collector chooses its day rule by it. |
| `last_errors` | array, ≤ 20 | The newest 20 errors, **oldest first, newest last**. Each: `at` (string), `kind` (string), `text` (string). |

- Timestamps: RFC 3339, UTC, to the second, `Z` suffix — `2026-12-11T10:01:00Z`.
- `kind`: a short stable code, `[a-z0-9_]`, from the fixed set of the component (section 7). A
  reader must accept a kind it does not know (show it as is).
- `text`: human-readable, at most 500 characters. **It may contain identifiers** (fiscal numbers,
  call identities, file paths, exception messages). The gateway forwards `text` only under the
  operator's extended-diagnostics consent; everything else in the file carries no identifiers.
- **Readers ignore fields they do not know and tolerate optional fields that are missing.**
  Writers may add fields without changing `schema_version`; removing or changing the meaning of a
  field above raises it.

## 7. Per component

### webcheck-tee

Written from inside 1C's process. Stale is the normal state while 1C is closed (outside working
hours): the tee lives and dies with 1C, and has no "stopped" flag (a managed exit hook inside a
native host is not reliable). Several 1C processes on one PC write the same file in turn; the
file shows the last writer (`pid`), and its counters reset at each change of writer.

`host`:

| Field | Example | Meaning |
|---|---|---|
| `process` | `1cv8c.exe` | The executable the tee is loaded in. |
| `process_version` | `8.3.24.1548` | Its file version — for 1C, the platform version. |
| `process_bits` | `32` | Bitness of that process. |
| `clr_version` | `4.0.30319.42000` | `Environment.Version` of the CLR. |
| `os_version` | `Windows 10 Pro 22H2` | Windows' product name and release (registry, read only). On Windows 11 the product name still says "Windows 10": the build tells. |
| `os_build` | `19045.5247` | Build and update revision. |

Counters (all counts):

| Counter | Meaning |
|---|---|
| `calls_forwarded`, `calls_forwarded.<verb>` | Calls passed to the real WebCheck, in total and by method (`FiscalReceipt`, `AddIn.Call`, …). |
| `calls_answered`, `calls_answered.<verb>` | Calls of the add-in answered from the gateway, WebCheck not there (its `answer` mode); not counted as forwarded. Absent in the tee's own mode. |
| `answer_failures` | Of those: times the answering service on the PC gave no answer. |
| `webcheck_threw` | Calls the real WebCheck threw on (the exception reached 1C as it was). |
| `webcheck_not_found` | Times 1C asked for the tee and the real WebCheck could not be created. |
| `objects_created` | Tee objects 1C created. |
| `spool_lines_written` | Calls appended to the spool. |
| `spool_write_failures` | Calls that could not be appended. |
| `heartbeat_write_failures` | Failed writes of this file. |

Error kinds:

| Kind | Meaning |
|---|---|
| `webcheck_not_found` | The real WebCheck could not be created (CLSID not recorded, or COM creation failed); 1C got "object could not be created". |
| `webcheck_threw` | The real WebCheck threw on a call; `text` = method, exception type and message. |
| `spool_write_failed` | A call could not be appended to the spool (the call itself was answered). |
| `heartbeat_write_failed` | This file could not be written — recorded once per run of failures, counted every time. |
| `answer_failed` | The answering service (`prro-webcheck-mirror answer`) gave no answer to a call; 1C was told "false". |

### webcheck-mirror

`host`:

| Field | Example | Meaning |
|---|---|---|
| `os_family` | `windows` | Rust's `std::env::consts::OS`. |
| `os_version` | `10.0.22631.4602` | Windows: what `ver` prints; Linux: the kernel release. |
| `arch` | `x86_64` | Rust's `std::env::consts::ARCH`. |

`rss_bytes` is `null` on Windows (it needs a system call the mirror cannot make without
`unsafe`, which the crate forbids) and filled on Linux.

Counters:

| Counter | Kind | Meaning |
|---|---|---|
| `match`, `diverged`, `rehearsed`, `not_mirrored` | count | Journal results (see the mirror's README). |
| `not_mirrored.<CODE>` | count | `not_mirrored` by the translator's code. |
| `ignored` | count | Recorded calls that make no fiscal document. |
| `server_calls` | count | Recorded calls 1C made through WebCheck's server variant (its COM class or its add-in), whatever became of them. Absent until the first one. |
| `server_not_mirrored` | count | Those of them that were not sent to the gateway — each has its code in `not_mirrored.<CODE>` too. Absent until the first one. |
| `unreadable_lines` | count | Complete spool lines that are not valid spool lines. |
| `commands_posted` | count | POSTs to the gateway, repeats included. |
| `retries` | count | POSTs that repeated an unanswered or still-in-progress command. |
| `gateway_5xx` | count | Gateway answers with HTTP 5xx. |
| `gateway_busy_waits` | count | Times the gateway said "come back" (HTTP 503 `GATEWAY_UPDATING` / `GATEWAY_STARTING`, while it installs a new version or starts) and the mirror waited to send the same command again — not an answer, not a `gateway_5xx`. |
| `state_writes_failed`, `journal_writes_failed`, `heartbeat_writes_failed` | count | Failed writes of the state file, the journal, this file. |
| `counters_writes_failed` | count | Failed writes of the counters file (below). |
| `passes` | count | Passes over the spool folder. |
| `spool_lines_pending` | **gauge** | Complete spool lines not dealt with yet — how far the mirror is behind the tee. |
| `stopped` | **gauge** | `0` while running, `1` in the last file of a mirror that ended by itself. |

With the four counters of its shift comparison and the counters by code and by call (see its
README) the mirror writes at most 56 counters: 23 fixed ones, two families by code of 12 each
and 9 by call. The gateway forwards the first 64 by name.

With a heartbeat folder the mirror keeps its counters in its state folder
(`webcheck-mirror.counters.json`, beside `--state`), loaded at start and rewritten whole (a
temporary file, then a rename) with every heartbeat and before it, so its counts are since its
installation and its heartbeat says `"counters_since": "install"`. A missing or unreadable
counters file is a start from zero, said in the log (the service's daily log; on a console
`run` only an unreadable file is said, on stderr). The gauges are not carried over.

Error kinds:

| Kind | Meaning |
|---|---|
| `gateway_unreachable` | The gateway did not answer a command after every retry, or still said "come back" after 10 minutes of waiting; the run stopped there. |
| `gateway_5xx` | The gateway answered HTTP 5xx other than its "come back" (journalled as a divergence; the run goes on). |
| `spool_unreadable_line` | A complete spool line that is not a valid spool line (skipped). |
| `spool_newer_format` | A spool line of a newer format; the run stopped there. |
| `spool_read_failed` | The spool folder or a spool file could not be read; the run stopped. |
| `state_read_failed` | The state file could not be read or is damaged; the run stopped. |
| `state_write_failed` | The state file could not be written; the run stopped. |
| `journal_write_failed` | The journal could not be appended to; the run stopped. |
| `translation_gap` | WebCheck accepted a call the translator cannot read (one of the "should not happen" `not_mirrored` codes). |
| `panic` | The mirror panicked; `text` = file:line:column and the message. Written by a panic hook before the process dies (best effort). |

### webcheck-answer

`host` and `rss_bytes` as webcheck-mirror's. Counted since the process started (no
`counters_since`).

| Counter | Kind | Meaning |
|---|---|---|
| `calls_answered` | count | Calls of 1C's add-in answered, whatever the answer. |
| `calls_refused` | count | Of those: answered `false`. |
| `documents_issued` | count | Documents the gateway issued for 1C's calls. |
| `outcomes_unknown` | count | Documents whose outcome was not known when 1C was answered. |
| `orphaned` | count | Documents left behind: issued, or perhaps issued, without 1C knowing. |
| `prints_failed` | count | Issued documents that were not handed to the printer. |
| `state_writes_failed`, `journal_writes_failed`, `heartbeat_writes_failed` | count | Failed writes of the state file, the journal, this file. |
| `documents_pending` | **gauge** | Documents without a known outcome now. |
| `orphans_kept` | **gauge** | Orphans nobody has dealt with (`answer-pending`). |
| `not_printed_kept` | **gauge** | Documents that stand as not printed now. |
| `stopped` | **gauge** | As webcheck-mirror's. |

Any `documents_pending` or `orphans_kept` above zero for long is somebody's work
([`webcheck-replacement.md`](webcheck-replacement.md)). Error kinds: `state_write_failed`,
`journal_write_failed`, `panic`, as webcheck-mirror's.

The gateway forwards the file like any other and the collector shows its counters on the install's
page. The collector's **daily** figures and its trouble list know counters by name: of these only
`state_writes_failed` and `journal_writes_failed`. The rest would have to be added there
(`rust/prro-collector/src/reports.rs`).
