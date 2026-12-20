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

A register on a COM port is recorded in the same way through a pair of virtual COM ports:
see [Serial mode](#serial-mode-a-register-on-a-com-port).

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
| Spool survives a crash | One write per line; nothing is held in the process but the writer's one run of small reads it is merging (see [The spool](#the-spool)): a crash loses at most that run — at most 4096 bytes, its last read not older than about 20 ms — and the line being written. `fsync` at most once a second (a power loss can lose what the OS had not written out: about the last second). |
| Graceful stop | Ctrl+C / SIGTERM in a console, the service manager's stop (or the machine going down) for the service: stop accepting, close both sockets of the connection being served, write what is queued, sync, last heartbeat with `stopped: 1`. Every wait is bounded. Closing the console window is NOT graceful (Windows ends the process right after the notice; at most the last line is lost). |
| Serial mode | Every line above holds there too, with ports for sockets; what differs is in [Serial mode](#serial-mode-a-register-on-a-com-port). |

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
maria304-tap run --listen-serial COMx --device-serial COMy --spool DIR [SERIAL LINE] [--heartbeat-dir DIR]
maria304-tap status --spool DIR [--json]          exit 0 = alive, 3 = not running
maria304-tap frames --spool FILE [--spool FILE …] [--json]
maria304-tap service install --device HOST:PORT --spool DIR [--listen …] [--connect-timeout-ms N] [--heartbeat-dir DIR] [--name NAME]
maria304-tap service install --listen-serial COMx --device-serial COMy --spool DIR [SERIAL LINE] [--heartbeat-dir DIR] [--name NAME]
maria304-tap service uninstall [--name NAME]
maria304-tap --version

SERIAL LINE: [--serial-rate N] [--serial-data-bits 5|6|7|8] [--serial-parity none|odd|even|mark|space] [--serial-stop-bits 1|1.5|2]
             default 115200, 8 data bits, EVEN parity, 2 stop bits (`115200 8E2`)
```

`--version` says which build this is and what it was built for:
`maria304-tap 0.2.1+16706dfe (i686-win7-windows-gnu)` — the package version, `+`, the first 8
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
events. `--json`: one object per line with the same fields. What a serial exchange adds —
`probe`, `empty`, `unparsed`, `binary` — is in [Serial mode](#frames-of-a-serial-exchange).

## The spool

`DIR\frames-YYYYMMDD.jsonl`, one file per LOCAL day, one JSON object per line:

```json
{"v":1,"ts":"2026-12-13T10:30:15.123+02:00","conn":5,"n":17,"dir":"c2d","hex":"fd55504153…"}
{"v":1,"ts":"2026-12-13T10:30:15.130+02:00","conn":5,"n":18,"dir":"d2c","hex":"fd444f4e…","reads":3,"ts_last":"2026-12-13T10:30:15.134+02:00"}
{"v":1,"ts":"2026-12-13T10:30:15.120+02:00","conn":5,"ev":"open","detail":{"peer":"127.0.0.1:50123","device":"192.168.1.50:9100"}}
```

- `ts`: local wall clock with offset, milliseconds — taken when the bytes were read.
- `conn`: the client's number. Refused clients get one too. It continues from the newest spool
  file after a restart, so a number is never reused in a folder.
- `n`: the read's number within the connection, both directions together, from 0, in the order
  the reads happened (a request's reads always come before the answer's). Lines of one
  connection can stand a few places out of `n` order in the file; `n` is the order.
- `dir`: `c2d` (1C → device) or `d2c` (device → 1C). `hex`: the bytes of the line's read(s), as
  forwarded (passwords and their CRC hidden — on the forwarding thread, before the writer sees
  them). A read that could not be passed on (the other side's socket
  failed) is not recorded: its `n` is skipped and the `close` event says which side failed.
- **Merged reads** (the second line above). The writer — never the forwarding threads — joins
  consecutive reads into one line when each is the same connection and direction, the very
  next `n`, read at most 20 ms after the one before (not before it), for the same day file, and
  the line stays within 4096 bytes. Anything else (the other direction, a hole in `n`, a longer
  pause, any event) writes the run out first, so the file's order is kept. A merged line has the
  `ts` and `n` of its first read, `hex` of all its reads one after the other, and two more
  fields: `reads` (how many, at least 2: it holds reads `n` .. `n + reads - 1`) and `ts_last`
  (the last one's time). A line of one read is exactly as before. Putting a stream back
  together from `hex` in `n` order gives the same bytes either way; `frames` and the mirror
  count a merged line as its `reads` numbers when they look for holes, and date a frame it
  completes by `ts_last`. The run is written as soon as the queue has been quiet for 20 ms, at
  the stop and when recording ends. `records_written` counts lines.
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
| `service` | the service's name when the service manager runs the tap (`service run`), `null` in a console |
| `connected`, `current_conn` | 1C connected now, and its connection number |
| `counters` | `connections` (served), `refused_second_client`, `device_unreachable`, `bytes_c2d`, `bytes_d2c`, `records_written`, `records_dropped`, `heartbeat_writes_failed`, `heartbeat_copy_writes_failed`; serial mode: `breaks`, `parity_errors`, `framing_errors`, `overruns`, `line_changes`, `ports_lost`, `port_open_failures`, `bytes_discarded` (0 in the TCP mode); gauges `connected`, `stopped` |
| `last_errors` | the newest 20, oldest first: `listen_failed`, `accept_failed` (once per run of failures), `listener_reset`, `device_unreachable`, `spool_write_failed` (once per run of failures), `spool_file_vanished`, `writer_panicked`, `recorder_panicked`, `session_failed`, `heartbeat_copy_failed` (once per run of failures); serial mode: `port_unavailable` (once per run of failures), `port_lost` |
| `mode`, `serial` | `tcp` or `serial`; in the serial mode the ports and their state ([Serial mode](#what-is-recorded)), else `null` |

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
`serde_json`, and on Windows `windows-service` (the same crate the gateway's service uses) and
`windows-sys` for the COM port (not a new crate: the version `windows-service`, `ctrlc` and
`tempfile` already bring in, with the features of the comm API added).

```
cargo test --locked                                                   # Linux: real loopback sockets
cargo build --release --locked --target x86_64-pc-windows-msvc       # on Windows
cargo build --release --locked --target x86_64-pc-windows-gnu        # from Linux with mingw-w64
```

No Unix-only API outside `cfg`; the Windows-only service and COM-port modules are
`cfg(windows)`. CI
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

Merged reads (2026-12-19), verified on Linux: the merger's rules one by one, deterministically
(same connection and direction, the very next `n`, at most 20 ms after the run's last read —
20 ms joins, 21 does not —, a read timed before the run's last one, local midnight, the
4096-byte cap, an event writing the run out first, a run of one read written byte for byte as
before); through the real writer, 10 000 one-byte reads written as a few lines that give the
bytes back, every read in exactly one line; a run held back reaching the disk with no further
record and no stop; a writer panic counting the run it held as a lost line; the password split
over one-byte reads still hidden in the merged line; `frames` and the mirror reading a merged
spool exactly as one line per read (the frames, the one hole, the times and numbers of the reads
that completed them; the mirror also for a connection still open). Teeth checked, each mutation
turning its tests red and the restore green: the 20 ms bound made exclusive; the `n` check, the
direction check, the size cap removed; an event not writing the run out first (also the
"`stop` comes last" checks of the `cli` and `forwarding` tests); the run not written when the
queue goes quiet; `ts_last` taking the first read's time; a panic not counting the held run; in
`frames` a merged line counted as one number (a false `gap 7`); in the mirror the same, an open
connection cut by line index, a frame dated by a merged line's first read. Not verified: merging
on the real COM port — the 20 ms gap is a choice made from the first run's 1–4 bytes a read, not
a measurement of that port's pauses.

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

## Serial mode: a register on a COM port

```
1C ──► vendor's library ──► COM10 ═══ com0com pair ═══ COM11 ──► maria304-tap ──► COM1 ──► Maria-304
                                                                     │
                                                                     └─► spool\frames-YYYYMMDD.jsonl
```

**Why com0com.** Windows has no way to put a program between an application and a COM port.
com0com is a virtual null-modem driver: it makes a PAIR of ports wired to each other — what is
written to one is read from the other, and the control lines are crossed (with its default
wiring: DTR → the other end's DSR and DCD, RTS → its CTS). The library is pointed at one end
(`COM10`) as if it were the register's port; the tap opens the other end (`--listen-serial
COM11`, "the client side") and the real port (`--device-serial COM1`, "the device side") and
relays between them. The tap installs nothing: com0com is installed by the operator (e.g. its
`setupc install PortName=COM10 PortName=COM11`, default pin settings — that is how the pairs of the runs below were made).

```
maria304-tap run --listen-serial COM11 --device-serial COM1 --spool C:\ProgramData\PrroMaria304Tap\spool
maria304-tap service install --listen-serial COM11 --device-serial COM1 --spool C:\ProgramData\PrroMaria304Tap\spool [--heartbeat-dir DIR]
```

The line is `115200 8E2` unless `--serial-rate`, `--serial-data-bits`, `--serial-parity`,
`--serial-stop-bits` say otherwise (both ports are opened with it; com0com ignores it). Mixing
the TCP options (`--listen`, `--device`, `--connect-timeout-ms`) with the serial ones is refused.
Ports are `COM1` .. `COM255`; the tap opens every port as `\\.\COMn` (the only form in which
ports above `COM9` open). The serial mode exists on Windows only (elsewhere `run` refuses it).
The kit's scripts (`maria-tap-on.cmd` …) know only the TCP mode: in the serial mode the service
is installed by hand from an administrator's prompt, and the spool folder's rights must be
closed by hand too (see "The spool holds real receipts").

**Switching the library:** in 1C's register settings, its port becomes `COM10` (the other end
of the pair) instead of `COM1`.

### Rollback in the serial mode

In the serial mode the service keeps the register's port open: uninstall the service FIRST, then point the library back at that port.

Repointing alone is NOT a rollback. While the tap runs it holds `COM1` open, and Windows lets
one program at a time open a COM port: a library pointed back at `COM1` cannot open it then.
And the service starts with Windows: when Windows starts again it would take `COM1` before the
library. So: `maria304-tap service uninstall` (from an administrator's prompt) first, THEN the
library's port back to `COM1`. A tap that is still running while the library holds `COM1` only
says "in use" every 2 s and touches nothing. `status` prints the same warning (as `rollback:`)
for a serial tap that runs as a service or whose service is installed.

### What the tap does with the two ports

| | |
|---|---|
| Bytes | Each read is written to the other port at once: a read returns as soon as ANY byte has arrived (Windows: `ReadIntervalTimeout = ReadTotalTimeoutMultiplier = MAXDWORD`, constant 200 ms) and is never held to fill a buffer. The handles are overlapped, so a read waiting on one direction never holds up the other direction's write. No flow control of any kind (no RTS/CTS, DTR/DSR, XON/XOFF), NUL bytes kept, `fAbortOnError` off. Nothing is ever sent on the tap's own initiative. |
| Control lines | Relayed, never invented: a port's DTR follows the other port's DSR, its RTS the other's CTS. So the register gets the library's DTR and RTS, and the library sees the register's own CTS (and its DSR as DSR and DCD). Waited for as events (`WaitCommEvent`, `EV_CTS \| EV_DSR \| EV_RLSD \| EV_RING \| EV_BREAK \| EV_ERR`), with a look every 250 ms anyway. When both ports are open (a "link"), each side's lines are copied to the other BEFORE any byte moves. The register's DCD and RING are recorded, not relayed (there is no output for them). A BREAK is recorded, not relayed. |
| Line errors | BREAK, parity, framing and overrun are counted (heartbeat) and recorded (`line_error`); they never stop the relay. Windows reports each kind at most once per check, so several between two checks count once. |
| Ports kept | Each port is opened once and kept. One that cannot be opened (in use, missing) is tried again every 2 s, the heartbeat saying why (`serial.device.error`); recorded once per run of failures (`port_unavailable`). One that fails while open (an adapter pulled, a driver error) is counted (`ports_lost`), recorded (`port_lost`, and the link's `ports_closed`), closed and opened again when it can be; the OTHER port stays open, its outputs set low (they showed the lost port's lines). What arrives at a port while the other is missing is thrown away when the link comes back — counted (`bytes_discarded`), never forwarded late. |
| "1C connected" | The library holding its end of the pair open: com0com raises DSR and DCD at the tap's end when the other end is open with DTR on. It drives the `connected` gauge, `current_conn` and the `open` / `close` events — nothing else: bytes and lines are relayed whatever it says. |
| Recording | Exactly the TCP mode's: the bytes go on first, the copy goes to the same bounded queue with a non-blocking offer; a full queue, a failing disk, a hung or panicking writer cost records, never bytes. The cashier's password is hidden the same way. |
| Stop | As in the TCP mode, every wait bounded: the link's threads get 1 s, one stuck in a driver is left behind (`detached`); DTR and RTS are set low on both ports and both are closed (a port a stuck thread still holds closes when that thread ends). |

### What is recorded

The same spool, heartbeat, `status`, `frames` and `--heartbeat-dir` as the TCP mode. A **link**
— both ports open — is one `conn`; `n` counts its reads AND its events (line changes are part of
the wire), so they stand in order:

```json
{"v":1,"ts":"…","conn":4,"n":0,"ev":"ports_open","detail":{"listen_port":"COM11","device_port":"COM1","settings":"115200 8E2","client":{"cts":false,"dsr":true,"dcd":true,"ring":false},"device":{…},"set":{"client":{"dtr":true,"rts":true},"device":{"dtr":true,"rts":false}},"discarded":{"client":0,"device":0}}}
{"v":1,"ts":"…","conn":4,"n":1,"ev":"open","detail":{"peer":"COM11","device":"COM1","seen_as":"DSR/DCD on"}}
{"v":1,"ts":"…","conn":4,"n":2,"dir":"c2d","hex":"55"}
{"v":1,"ts":"…","conn":4,"n":5,"ev":"lines","detail":{"side":"device","port":"COM1","cts":true,"dsr":true,"dcd":false,"ring":false,"set":{"port":"COM11","dtr":true,"rts":true}}}
```

- `c2d` = from the library's end (COM11) to the register (COM1); `d2c` the other way. `ts` is
  taken when the bytes were read.
- A real COM port hands the bytes over a few at a time (the first run against a register,
  2026-12-19: 1–4 bytes a read, so one line per read made a 54 KB answer some 14 000 lines,
  1.3 MB): that is why the writer merges consecutive reads into one line ([The spool](#the-spool),
  "Merged reads"); the bytes, their order and their numbering are unchanged.
- Link events: `ports_open` (each side's lines, the outputs set from them, stale bytes thrown
  away), `lines` (`side`, the four input lines, `set`: the other port's DTR/RTS, or `null` when
  only DCD or RING changed), `line_error` (`breaks`, `parity`, `framing`, `overrun`), `open` /
  `close` (the library opening / closing its end; `close` has the bytes of that session),
  `ports_closed` (`reason` `stop` / `client_error` / `device_error` / `tap_error`, the threads'
  `ends`, `detached`, the link's bytes).
- The tap's own (`conn` 0): `start` (with `mode` and `settings`), `stop`, `port_open`,
  `port_unavailable`, `port_lost`.
- A line change and a byte seen within a millisecond of each other by two threads can stand in
  either order.

Heartbeat: `mode: "serial"`; `listen` / `device` are the two ports; `listening` is the tap's
end while it is open; `serial` = `{"settings", "client": {"port", "open", "error", "lines",
"outputs"}, "device": {…}}`; the serial counters above. `status` adds `mode:`, `ports:`
(open, or why not), `lines:`, `line errors:` and `port trouble:`.

### Frames of a serial exchange

`frames` reads a serial spool as a TCP one, plus:

- `probe` — a `0x55` from the library where a frame could start: its own item, never glued to
  junk or to the next frame, nor taken as the previous frame's CRC. A probe starts the
  library's session over: CRC is off both ways until its `CSIN1`.
- the register's `READY` answering a probe has no CRC: its next bytes are left for what follows.
- `empty` — `0xFD 0x01 0xFE`, a packet with nothing in it (a CRC after it only when it checks
  out).
- `unparsed` — `0xFD` … a `0xFE` one to five bytes later, too early for any frame: shown as it
  is, with its offset in the direction's stream; the frame after it is read normally.
- `binary` — after the register answers with an `LBMP` or `LFNT` frame (a logo, a font), the
  library's bytes up to the register's next bytes: one item of N bytes, never read as frames.
- numbered events stand among the frames by their `n`, and count in the hole detection.

A link lasts as long as both ports stay open — weeks — and so spans many day files: give
`frames` the days in order (`--spool frames-20261218.jsonl --spool frames-20261219.jsonl`). A
later day read alone starts with a `gap` line (the link's earlier reads are in the earlier
files) and its first frame may be cut.

Not known, so not guessed: what the payload of `LBMP` / `LFNT` and of their answers means, how
long the raw data is (the register's next bytes are taken as its end — if it answers in the
middle of an upload, the rest reads as frames/junk), what an empty packet means and whether it
carries a CRC, the layout of a short packet.

### Verified / not verified (serial mode)

Verified on Linux (the build server), against the in-memory port the relay sees through the
same trait as the Windows port (`src/serial/mem.rs`): every byte value both ways (`0x00`,
`0x55`, `0xFF` included) in random pieces, both directions at once, unchanged and in order; the
spool reassembling to exactly those bytes; one byte passed on without waiting for more (reads
that would otherwise wait ten minutes); request/answer numbering; the lines copied both ways
before any byte at a link's start; each line change relayed (DTR from DSR, RTS from CTS, both
ways) without waiting for the poll (a ten-minute poll); DCD-only changes recorded, not relayed;
`connected` and `open` / `close` from DSR/DCD, bytes passing whatever they say; breaks and line
errors counted and recorded with the relay going on; a register port missing at the start
(retried, the reason in the heartbeat, recorded once, the virtual port opened once), then
plugged; each port vanishing mid-run and coming back with the other kept open (its outputs
low); a 1 s-per-record writer, a writer hung at its disk write and a panicking writer leaving
bytes and lines untouched; a stop leaving both ports closed with DTR/RTS low; a stop not
waiting for a port whose driver never returns; the heartbeat and `status`; the password hidden;
a recorded exchange read back by `frames`; the command line (defaults, every option, the
service's arguments read back, every refusal); the COM name mapping, the Windows read and write
timeouts and the DCB flag word (as plain numbers).

Teeth checked (2026-12-19, on the build server), each mutation turning its test red and the
restore green: the relay holding bytes until it has two (the single-byte test); NUL bytes
dropped (transparency); `fNull` set in the DCB, the read-timeout multiplier zeroed (the Windows
parameters); RTS taken from DSR (line relay); a watcher that only polls (the ten-minute-tick
test); no initial copy to the register (lines before bytes); a blocking spool offer (slow
spool: 30 round trips took 66 s); the relay giving up after a lost port, both ports closed on
any failure (the vanish test); a port tried once only (the missing-port test); a stop waiting
for every thread (the hung-driver test); DTR/RTS not lowered at the stop; `COM10` opened
without `\\.\`; in `frames`: probes as junk again, a probe taken for a CRC, `READY` after a
probe judged by the old CRC state, `LBMP` data read as frames, the short-packet rule off; the
password scanner removed (the serial password test).

The Windows port (`src/serial/windows.rs`) compiles and links: clippy of every target for
`x86_64-pc-windows-gnu`, and the release build for 32-bit old Windows (`i686-win7-windows-gnu`,
`-Zbuild-std`: no import that Vista lacks; the comm imports are `CreateFileW`, `ReadFile`,
`WriteFile`, `GetOverlappedResult`, `CancelIoEx` (the newest, Vista), `SetupComm`,
`GetCommState`, `SetCommState`, `SetCommTimeouts`, `SetCommMask`, `WaitCommEvent`,
`GetCommModemStatus`, `EscapeCommFunction`, `ClearCommError`, `PurgeComm`, `CreateEventW`,
`ResetEvent`, `WaitForSingleObject`, `CloseHandle`). A Windows-only test (a COM port that does
not exist is reported, the tap keeps trying) runs on the `windows-latest` CI only.

**Run by hand on real Windows (2026-12-19, the build before read merging), not by any test in
this repository:**

- 64-bit Windows 11, two com0com 2.2.2.0 pairs, the tap between them (`run`, then as the
  installed service): the far end's DTR arrives as DSR and RTS as CTS both ways in 1–11 ms (the
  library waits 50 ms for CTS); a single byte passes at once (worst of 20: 30 ms); all 256 byte
  values and 16 KiB blocks both ways unchanged; 200 request/answer exchanges; the far end
  closing seen as DSR off; the tap's byte counters equal to the bytes sent, no record dropped.
  The driver's two ends were played by .NET's `SerialPort`, the class the vendor's library uses.
- The vendor's library (4.1) through the service on those virtual ports, against a stand-in
  that answers only the probe: it opened the port, got `READY` for its probe and sent its first
  commands (`CSIN1`, `SYNC`).
- 32-bit Windows Vista SP2, a real Maria-304 on a real port (a PCI serial card), com0com 2.2.2.0
  i386, the service: the vendor's library through the tap — an X report (54 KB of answer) and
  sales; no break, parity, framing or overrun error (so the line is `115200 8E2`), no lost
  port, no record dropped; the service started with Windows after a restart, took the
  register's port, and the library connected as before. The real port hands over 1–4 bytes a
  read (hence the merging above).
- The service's install and uninstall in the serial mode, on both systems.

**Not verified** — never run:

- whether opening the real port pulses DTR/RTS before `SetCommState` sets them (a driver may
  raise them at open; the register did not mind); what a pulled USB adapter's driver returns
  (an error, or endless timeouts — then the loss is seen only when a call fails); what com0com
  does with bytes the register sends while the library does not hold its end (dropped at once,
  or a write that times out — which the tap would take for a lost port and reopen);
- a stop with calls pending in a real driver (`CancelIoEx`) other than the service's ordinary
  stop;
- read merging on a real port (the 20 ms gap is a choice, not a measurement of that port).

Seen on the real system and worth knowing: a port name can be free in the list of present
ports and still be marked "in use" in Windows' COM name database (a device that had it once);
com0com's `setupc` then asks in a window. Pick names that are free in both.

Known behaviour, left as it is for now:

- **The tap holds the real port.** Repointing the library alone is not a rollback (above).
- **No relay while a port is missing.** Both must be open for a link; while one is missing the
  library sees no CTS/DSR/DCD from the register (as with no register connected) and bytes
  arriving at the other port are thrown away when the link comes back.
- **BREAK is not relayed**, only recorded; DCD and RING likewise.
