# Maria-304 tap

A recorder between 1C and a real Maria-304 fiscal register. 1C's connection string is pointed
at the tap; the tap opens one connection to the real device for each connection 1C makes and
passes the bytes both ways **unchanged**, while a copy of every byte goes to a spool on disk.
The spool is the ground truth for the receipt parser and for replaying a day on a TEST
register later (slices M1a / M3); the tap itself talks to nothing else.

```
1C ──► Resonance DLL ──► tcp://127.0.0.1:9104 ──► maria304-tap ──► Maria-304 at HOST:PORT   (production, unchanged)
                                                      │
                                                      └─► %ProgramData%\PrroMaria304Tap\spool\frames-YYYYMMDD.jsonl
```

It sits in the path of a PRODUCTION register: if it is down, 1C cannot reach the device.
Everything below is built around that.

## What it guarantees

| | |
|---|---|
| Byte-transparent | Bytes are copied as read — never re-framed, re-encoded or held back beyond one read; `TCP_NODELAY` on both sockets. The tap never sends the device a byte 1C did not send. |
| One client at a time | Like the device. A second client while one is served is closed at once (`refused_second_client` in the spool). The next client after the first leaves is served. |
| The device connection follows 1C's | Opened when 1C connects, closed when 1C leaves — the device's own reconnect cooldown stays the device's. Connect timeout 5 s (`--connect-timeout-ms`); if the device cannot be reached, 1C's connection is closed (what the DLL sees from a dead device). |
| Ends are passed on | When one side ends its stream, the other side's stream is ended after everything before it was passed on (half-close); an error on one side closes the other. After one side's end the other may run on as long as it keeps forwarding; when it has been silent for 5 s, both are closed, so a silent peer cannot hold the slot. A session where neither side ended is never timed out. |
| Recording cannot slow or break forwarding | Bytes are forwarded first; the copy goes to a bounded queue (4096 reads) with a non-blocking `try_send`. Queue full, disk full, folder gone, writer panicked: the RECORD is dropped and counted (`records_dropped`), the bytes still pass. The writer shares no lock with the forwarding threads (only the channel and atomic counters). Tested with a writer that takes 1 s at each file write, a writer hung at its file write, a spool that cannot be written, a folder replaced by a file mid-run, a writer that panics. |
| No password on disk | In the spool only (the device gets the real bytes): the cashier login `UPAS<10-character password><cashier>` with the 10 password bytes as `*`; the system key `SVSL<mode>[<password>]` with its WHOLE payload as `*` (the driver's parser guesses a 4-character password after the mode and nothing in the repository confirms where it ends); and ALWAYS the two bytes after such a frame's end — its CRC (a 16-bit CRC over a short password gives the password back), or, in a connection without CRC, the next frame's first two bytes. The scanner does not guess whether CRC is on; it still reads the bytes it hides, so a login that starts right there is hidden too. The frame's length byte stays, so the frame still reads (as `redacted`). Works when a command, its password or what follows is split across reads at any byte. |
| The listener recovers | 10 failed accepts in a row close the listening socket and bind it again (`listener_reset`); while it cannot be bound the tap retries every 2 s and the heartbeat says `listening: null` with the reason. |
| Spool survives a crash | One write per line, nothing buffered in the process (a crash loses at most the line being written); `fsync` at most once a second (a power loss can lose what the OS had not written out: about the last second). |
| Graceful stop | Ctrl+C / SIGTERM in a console, the service manager's stop (or the machine going down) for the service: stop accepting, close both sockets of the connection being served, write what is queued, sync, last heartbeat with `stopped: 1`. Every wait is bounded. Closing the console window is NOT graceful (Windows ends the process right after the notice; at most the last line is lost). |

## On the register PC

The kit (`windows/setup/build.sh`) carries `maria304-tap.exe`, `maria-tap.ps1` and
`maria-tap-on.cmd`, `maria-tap-off.cmd`, `maria-tap-status.cmd`. All three ask for
Administrator rights themselves (the script elevates itself, so a kit folder whose path holds an
apostrophe works) and go on in a window of their own.

1. **Note the current connection string** in 1C's fiscal register settings, e.g.
   `tcp://192.168.1.50:9100`. That `HOST:PORT` is the device's address.
2. **Install** — `maria-tap-on.cmd`. It asks for the device's address, copies the program to
   `%ProgramFiles%\PrroMaria304Tap` (the service runs as SYSTEM: never from a folder users can
   write), makes `%ProgramData%\PrroMaria304Tap` readable by SYSTEM and Administrators only
   (owner Administrators, no inherited rights), registers the Windows service
   `PrroMaria304Tap` (starts with Windows; restarted by the service manager 5 s after a crash or
   an exit with an error, 5 s again, then 30 s), starts it and waits until it listens on
   `127.0.0.1:9104`. Run again over an installed tap it updates the program: stop, replace,
   start (the device address stays; to change it: off, then on).
3. **Switch 1C**: change the connection string to `tcp://127.0.0.1:9104` and reconnect the
   register in 1C. Then do something that reaches the device without a fiscal effect (the
   register's connection check or status in 1C).
4. **Check** — `maria-tap-status.cmd`: `ALIVE`, `1C connected` while 1C holds the
   connection, the byte counters growing, `0 dropped`, `last error: none`.

**Rollback = put the old connection string back in 1C** (`tcp://192.168.1.50:9100`) and
reconnect. That alone takes the tap out of the path. Then `maria-tap-off.cmd` removes the
service and `%ProgramFiles%\PrroMaria304Tap` (it refuses while 1C is connected through the tap;
`maria-tap.ps1 -Action Off -Force` overrides). The spool stays.

**The spool holds real receipts** (goods, sums, cashier names, card data the DLL sends). It
stays on the register PC: `%ProgramData%\PrroMaria304Tap\spool`, readable by administrators
only. Do not copy it into this repository, a ticket or a chat. One tap per spool folder. A
`service install` typed by hand does not close the folder — the script does.

## Commands

```
maria304-tap run --device HOST:PORT --spool DIR [--listen IP:PORT] [--connect-timeout-ms N] [--heartbeat-dir DIR]
maria304-tap status --spool DIR [--json]          exit 0 = alive, 3 = not running
maria304-tap frames --spool FILE [--spool FILE …] [--json]
maria304-tap service install --device HOST:PORT --spool DIR [--listen …] [--connect-timeout-ms N] [--heartbeat-dir DIR] [--name NAME]
maria304-tap service uninstall [--name NAME]
maria304-tap --version
```

`--version` says which build this is and what it was built for:
`maria304-tap 0.1.0+16706dfe (i686-win7-windows-gnu)` — the package version, `+`, the first 8
hex digits of the commit, `.dirty` after it when the sources had uncommitted changes, `+unknown`
when built without git or outside a checkout (`build.rs`; the format every site tool shares).
The same identity is the heartbeat's `version` and the spool's `start` event's `version`.

`--listen` defaults to `127.0.0.1:9104` (loopback only; another address only when given).
`--heartbeat-dir` puts a second copy of the heartbeat where the gateway reads its companions
(below). `service …` needs an administrator's prompt and exists on Windows only; the service
runs `maria304-tap service run …` with the settings given to `install` (the spool and heartbeat
folders made absolute; the program's path and every argument are quoted for the service
manager, so folders with spaces — `%ProgramFiles%\PrroMaria304Tap` — work, also from a plain
`cmd`). In cmd, do not end a quoted folder with a backslash: `"C:\…\spool\"` reaches the program
as a folder ending in `"` (the backslash escapes the quote) and is refused with that reason. A service does not catch console events — Windows sends them to services when any
user signs out.

### `frames` — the offline reader

```
2026-12-13T10:30:15.123+02:00 #5 c2d UPAS crc=redacted "**********Касир" 2a2a2a…
2026-12-13T10:30:15.140+02:00 #5 d2c DONE crc=ok "" 
```

Per connection: the two byte streams put back together in read order and cut into frames
`0xFD <payload 4..252> <len> 0xFE [crc16 LE]` (layout, CRC and CP866 re-implemented from
`rust/maria304_driver/src/wire/`). One line per frame: the time of the read that completed
it, `#conn`, direction, the 4-letter command, the CRC verdict (`ok`, `bad`, `none` — no CRC,
before `CSIN1` —, `redacted` — the hidden password), the rest of the payload as CP866 text and
as hex. Also `junk` (bytes outside any frame), `truncated` (a frame cut by the end of the
connection), `gap` (reads missing from the spool: the streams restart there), and the spool's
events. `--json`: one object per line with the same fields.

## The spool

`DIR\frames-YYYYMMDD.jsonl`, one file per LOCAL day, one JSON object per line:

```json
{"v":1,"ts":"2026-12-13T10:30:15.123+02:00","conn":5,"n":17,"dir":"c2d","hex":"fd55504153…"}
{"v":1,"ts":"2026-12-13T10:30:15.120+02:00","conn":5,"ev":"open","detail":{"peer":"127.0.0.1:50123","device":"192.168.1.50:9100"}}
```

- `ts`: local wall clock with offset, milliseconds — taken when the bytes were read.
- `conn`: the client's number. Refused clients get one too. It continues from the newest spool
  file after a restart, so a number is never reused in a folder.
- `n`: the read's number within the connection, both directions together, from 0, in the order
  the reads happened (a request's reads always come before the answer's). Lines of one
  connection can stand a few places out of `n` order in the file; `n` is the order.
- `dir`: `c2d` (1C → device) or `d2c` (device → 1C). `hex`: the bytes of ONE read, as
  forwarded (passwords and their CRC hidden). A read that could not be passed on (the other side's socket
  failed) is not recorded: its `n` is skipped and the `close` event says which side failed.
- Events: `start`, `stop` (`conn` 0: the tap's own), `open`, `close` (`detail.reason`:
  `client_closed`, `device_closed`, `client_error`, `device_error`, `stop`, `tap_error`; the
  bytes each way; `closed_after_grace`), `device_unreachable`, `refused_second_client`.
- No decoded text in the spool: the raw bytes are the record; `frames` decodes.

## Heartbeat

`DIR\maria304-tap.heartbeat.json`, rewritten whole (temporary file + rename) at start, every
10 s, at once when 1C connects or leaves, and on a clean stop with `counters.stopped = 1`.
Shape of the companions' contract (`docs/operations/companion-heartbeat.md`) plus the tap's
own fields:

| Field | |
|---|---|
| `version` | the build identity (`--version`) |
| `listen`, `listening` | the configured address; the address actually listened on (`null` while it cannot bind — retried every 2 s) |
| `device`, `spool` | as configured |
| `heartbeat_copy` | the `--heartbeat-dir` folder, or `null` |
| `connected`, `current_conn` | 1C connected now, and its connection number |
| `counters` | `connections` (served), `refused_second_client`, `device_unreachable`, `bytes_c2d`, `bytes_d2c`, `records_written`, `records_dropped`, `heartbeat_writes_failed`, `heartbeat_copy_writes_failed`; gauges `connected`, `stopped` |
| `last_errors` | the newest 20, oldest first: `listen_failed`, `accept_failed` (once per run of failures), `listener_reset`, `device_unreachable`, `spool_write_failed` (once per run of failures), `spool_file_vanished`, `writer_panicked`, `recorder_panicked`, `session_failed`, `heartbeat_copy_failed` (once per run of failures) |

**For the gateway: `--heartbeat-dir DIR`.** The gateway reads companions' heartbeats in one
folder (on Windows `%ProgramData%\PrroWebCheckTee\companions`), not in the tap's spool. With
`--heartbeat-dir` that folder ALSO gets `maria304-tap.heartbeat.json`: the same bytes at every
write, written the same way (a temporary file in that folder, then a rename), right after the
spool folder's copy, by the heartbeat's own thread. The folder is made when missing. A copy that
cannot be written is counted (`heartbeat_copy_writes_failed`, and a `heartbeat_copy_failed` error
once per run of failures) and changes nothing else: forwarding never waits for the heartbeat
thread, and the spool folder's copy — the one `status` reads — is written first, whatever becomes
of the second. Without the option nothing is written anywhere else.

## Build and test

A standalone crate (own `Cargo.lock`, not in the `rust/` workspace; toolchain pinned as the
gateway's). Dependencies: `chrono` (local time zone), `ctrlc` (Ctrl+C / SIGTERM),
`serde_json`, and on Windows `windows-service` (the same crate the gateway's service uses).

```
cargo test --locked                                                   # Linux: real loopback sockets
cargo build --release --locked --target x86_64-pc-windows-msvc       # on Windows
cargo build --release --locked --target x86_64-pc-windows-gnu        # from Linux with mingw-w64
```

No Unix-only API outside `cfg`; the Windows-only service module is `cfg(windows)`. CI
(`.github/workflows/maria304-tap.yml`) runs fmt, clippy and the tests on Linux and Windows.

The kit's `windows/setup/build.sh` packages it: `maria304-tap.exe` (taken from `$TAP_EXE`, or
built for `x86_64-pc-windows-msvc` as the mirror is), `maria-tap.ps1` (BOM + CRLF) and the three
`maria-tap-*.cmd`.

## Verified / not verified

Verified on Linux (loopback, a fake device and a fake 1C in the tests): byte-exactness both
ways for chunkings from single bytes to 60 KB and a 1 MiB burst each way; causal numbering of
reads; one client at a time and the next one served; half-close each way; a silent peer closed
after the grace; an unreachable / unanswering device; the spool reassembling to exactly the
bytes that crossed; the `UPAS` and `SVSL` passwords and what follows them hidden at every split
(every pair of cut points) of a normal stream, one without CRC, one whose CRC starts with
`0xFD` though CRC was never announced, and one that announces CRC, sends none and retries the
login — checked on the reassembled streams per direction, and as text and hex in the files
when frames are read whole; an unwritable spool, a folder replaced mid-run, a 1 s-per-write
writer, a writer hung at its file write and a panicking writer all leaving forwarding
untouched; a healthy idle session left alone past the grace; a slow answer after a half-close
not cut; the listener closed and bound again after failing accepts, and a failing bind shown;
a stop that ends the connection although its forwarding threads never wake; the heartbeat's
content; the `frames` reader; SIGTERM on the real binary.

Teeth checked (2026-12-13), each mutation turning its tests red: a blocking spool offer (slow
spool); the redaction removed (both password tests, the reader round trip); the half-close
grace removed (silent peer); the scanner before the review fixes (the `0xFD`-CRC and retried-
login tests, both split tests); a grace that also times out an idle session (idle-session
test); a grace counted from the end only (slow answer); a lock the writer holds across its
file write and the forwarding threads take (hung writer, slow spool); a stop that does not
tell the coordinator (the never-waking stop test — the failure CI showed on Windows).
The Windows build compiles and links (`x86_64-pc-windows-gnu` from Linux: clippy of every
target, release exe); it has not been run on Windows.

**Not verified** — has never run:

- against a real Maria-304 or through the vendor DLL: the DLL's timeouts, its reaction to an
  accepted-then-closed connection when the device is unreachable (instead of a refused one),
  the device's 3-second reconnect cooldown seen through the tap, keep-alives or idle timeouts
  on either side;
- the Windows service on a real service manager (install, start, stop, restart after a
  crash or an exit with an error, PRESHUTDOWN), the kit script on Windows (copy to Program
  Files, the folder's ACL, update over an installed service, removal) and its self-elevation
  through a real UAC prompt;
- the stop on Windows after the fix below (CI must show it). Known from CI (2026-12-13): on
  Windows, shutting a socket down does NOT wake a read blocked on it in another thread (the
  stop test failed there with `session_closed: false`). The stop no longer relies on it: it
  tells the connection's coordinator directly, which shuts both sockets down (the peers get
  their end-of-stream), waits at most 1 s for the forwarding threads and leaves behind any
  that does not wake (`detached` in the `close` event); such a thread ends when its peer
  closes. Pinned on Linux by a test in which the tap's shutdowns wake nothing;
- a real listener failure (`EMFILE` and the like): the close-and-bind-again path is tested
  with injected accept and bind failures only.

Known behaviour, left as it is for now:

- **"Accepted, then closed" instead of "refused".** When the device cannot be reached — or
  is busy with a previous connection, or a second client arrives while one is served — 1C's
  TCP connection to the tap has already been accepted by the time the tap knows, so the DLL
  sees a connection that opens and closes at once, where without the tap it would have seen
  the connection refused. How the DLL reports the two may differ (not verified).
- **No waiting for the slot.** A client arriving while the previous connection is still
  finishing (its other half inside the 5 s grace) is refused at once rather than held until
  the slot frees.
- **No quiet-period stop.** A stop (service stop, Ctrl+C) closes the connection being served
  at once, even in the middle of a receipt; it does not wait for a pause in the traffic.
- **A device silent longer than the grace after 1C half-closed** is cut: the grace restarts
  with every forwarded byte, not while nothing moves. (The DLL is not known to half-close at
  all.)
