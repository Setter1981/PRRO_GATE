# link-relay

A **rehearsal tool**: a TCP byte relay between the gateway and the tax service whose link
faults are switched by command, so that a rehearsal can produce them at exact moments — a clean
outage, a **lost answer** (the request reaches the server, the answer never comes back), a lost
request, a silent black hole, a slow link. A firewall rule cannot lose an answer on purpose:
request and answer are a fraction of a second apart on one connection. A relay that owns both
TCP connections can.

It is **not part of the kit installed at shops** (`windows/setup/build.sh` does not package it)
and the gateway is not changed for it.

```
gateway ──TLS──► 127.0.0.1:9443 (hosts: cabinet.tax.gov.ua → 127.0.0.1) ──► link-relay ──TLS──► cabinet.tax.gov.ua:9443
                                                                               ▲
                                                 link-relay ctl ──► 127.0.0.1:9444 (control)
```

TLS stays end to end: the relay never terminates or reads TLS, it moves opaque bytes. The
gateway sees the real server's certificate for the real name.

## Start order (on the rehearsal PC)

1. **Relay first** — it resolves the real address now, once, and keeps it:
   ```
   link-relay run --upstream cabinet.tax.gov.ua:9443 --listen 127.0.0.1:9443 --control 127.0.0.1:9444 --log relay.log
   ```
   It prints `start listen=… control=… upstream=cabinet.tax.gov.ua:9443 -> <the addresses>`.
   It **refuses to start** if the name already resolves to this computer (the hosts line is
   already in place: the relay would connect to itself) — run `relay-hosts-off.cmd`, start the
   relay, then go on. `--upstream` may also be a literal `IP:PORT`. `--listen` and `--control`
   must be loopback addresses (defaults `127.0.0.1:9443`, `127.0.0.1:9444`); anything else is
   refused. Mode at start: `pass`.
2. **Then the hosts line** — `relay-hosts-on.cmd` (asks for Administrator rights itself) adds
   `127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal` to
   `%SystemRoot%\System32\drivers\etc\hosts` and clears the DNS cache.
3. **Restart the gateway** so that its connection goes through the relay (a connection it
   already holds keeps going straight to the server). In `status`, `open_connections` becomes
   1 or more; the log shows `conn N open`.

## Modes

`link-relay ctl --control 127.0.0.1:9444 <command>` — one command, one JSON line back
(exit 0 = done, 1 = refused, 2 = no relay there). A mode applies **at once to every open and
every new connection**; the counters start again at every mode command.

| Command | Bytes | New connections | What the gateway should see |
|---|---|---|---|
| `pass` | relayed untouched both ways | connected upstream | normal work |
| `cut` | every open connection closed at once (both sides get the end of the stream) | accepted and closed at once | an immediate connection failure ("the cable is pulled"); every reconnect fails at once until `pass` |
| `cut-after <n>` (1..1000) | every open connection closed at once, as `cut`; the connections it then lets through are relayed untouched | the next `<n>` are connected upstream, as `pass` (each accepted one takes one: `remaining` counts down); every later one is accepted and closed at once, as `cut` | the gateway's connection check (a connection of its own) reaches the server, then the send's new connection fails: **a send that never left** (below) |
| `mute-answers` | requests relayed; answers read and thrown away; connections stay open | connected upstream, same rule | **lost answer**: the server receives and processes the request, the gateway waits and times out |
| `mute-requests` | requests read and thrown away; answers relayed; connections stay open | connected upstream, same rule | **lost request**: the server never sees it; the gateway times out |
| `hold` | both ways read and thrown away; nothing closed | accepted, **not** connected upstream, never answered | a silent black hole: every call hangs until the gateway's own timeouts |
| `delay <ms>` | every chunk passed on, in order, no earlier than `<ms>` after it was read, both ways | connected upstream | a slow link (each direction adds `<ms>`; a round trip adds twice that) |

A lost answer or a lost request in the strict sense happens on a connection that is **already
open** (the gateway's HTTP/2 client keeps one open and sends every call on it). A connection
opened while a mute mode is on loses half of its TLS handshake, so the gateway sees a
handshake / connect timeout there rather than a lost answer. To lose the answer to one
specific call: let the gateway connect under `pass`, then switch to `mute-answers` and make
the call.

`cut` gives a **fast** failure by *accepting* a new connection and closing it at once (the
gateway's TLS handshake gets an end of stream immediately). It deliberately does not stop
listening: on Windows a connection to a closed loopback port is retried for about two seconds
before it fails, and the port stays the relay's.

### `cut-after`: a send that never left

`cut` alone cannot produce it any more. Before a document is made, the gateway (with
`offline.auto_enter_on_unreachable`) checks the server with a connection of its OWN, TLS
handshake included; under `cut` that check fails, and the gateway goes offline before anything
is signed. The send itself goes over the gateway's long-lived gRPC connection, a different one.
`cut-after 1` separates the two: it closes the long-lived connection at the switch, lets the
next connection through (the check passes) and closes every later one at once (the send has
to open a new connection, and that fails during its TLS handshake: not one byte of the
document is written). Set it a few seconds before the sale, not at the same instant, so the
gateway has seen its connection close before it sends; check that `remaining` is still 1
right before the sale — any other connection the gateway opens in between takes the pass.
Back to normal with `pass` (which ends the count; a new `cut-after` counts from its own number).

The connections `cut-after` let through are not closed when the count runs out (the check's
own connection is still in its handshake at that moment); they end on their own, or at the
next mode change that closes connections.

### The rule: a connection that lost bytes is closed when the mode changes

Once any byte of a connection has been thrown away, that connection's TLS stream is broken for
good. So when the mode changes **away from `mute-answers`, `mute-requests` or `hold`** (to any
other mode), every connection that has dropped at least one byte is closed — and so is every
connection accepted during `hold` (it never had an upstream). The gateway reconnects. A
connection that dropped nothing carries on untouched. The drop decision, the counters and the
close are taken under one lock, so no byte of such a connection is ever passed on after the
change. The answer to the mode command says how many were closed (`closed_connections`), the
log has one `close reason=dropped-bytes` (or `hold-ended`) line for each.

How a close reaches the peers: each socket has one handle, shared by the connection's
threads. A close shuts both sockets down (an immediate FIN where the platform honours it),
the threads reading them notice within 50 ms (they wait for bytes with a `peek` bounded by a
read timeout, never a blocking read with no limit), and the last handle is dropped — the
sockets are closed, which every platform shows the peer. This matters on Windows, where a
read blocked in another thread is not woken by `shutdown()`: the first version of the relay
left such reads holding the socket open, and the Windows CI showed the server side never
seeing a close (see "Verified / not verified").

Details that follow from where the decision is taken (when a chunk is due to be passed on, not
when it was read): a chunk read under `delay` and released after a switch to a mute mode is
dropped; one read under a mute mode and released after the switch back is passed on (nothing
was dropped). An end of stream (one side closing) is passed on, after the bytes before it, in
every mode: the relay never keeps alive a connection one side has closed. After one side's end
the other may stay open for 30 s, then both are closed.

## Reading `status`

```
link-relay ctl --control 127.0.0.1:9444 status
{"ok":true,"mode":"mute-answers","delay_ms":null,"remaining":null,"since":"2026-12-13T10:15:02.345Z","open_connections":1,"open_with_dropped_bytes":1,"accepted":0,"bytes_c2s":517,"bytes_s2c":0,"dropped_c2s":0,"dropped_s2c":4211,"upstream":"cabinet.tax.gov.ua:9443"}
```

| Field | |
|---|---|
| `mode`, `delay_ms` | the mode in force (`delay_ms` only for `delay`, else `null`) |
| `remaining` | under `cut-after`: how many more new connections it lets through (`0`: it now closes every new one); else `null`. Also in the answer to a mode command |
| `since` | when it was set, UTC with milliseconds |
| `open_connections` | connections open now (not counting those being closed) |
| `open_with_dropped_bytes` | of those, the ones that lost bytes: they will be closed when the mode leaves mute / hold |
| `accepted` | client connections accepted since `since` (under `cut`, and `cut-after` once nothing remains: accepted and closed at once) |
| `bytes_c2s`, `bytes_s2c` | bytes passed on since `since`: client (gateway) → server, server → client |
| `dropped_c2s`, `dropped_s2c` | bytes read and thrown away since `since`, per direction |

The counters are exact: a byte is counted when the relay decides its fate (passed on or
dropped), under the same lock as the mode, so it lands in the period of the mode that decided
it. **Proof of a lost answer:** set `mute-answers`, make the gateway send one fiscal document;
`bytes_c2s` > 0 says the request went to the server, `dropped_s2c` > 0 says its answer came
back and was swallowed, `bytes_s2c` = 0 says nothing of it reached the gateway. (Counted is
"handed to the server's socket"; if that write fails, the connection closes with
`reason=server-error` in the log.)

## The log

stdout, and appended to `--log FILE` when given. One line per start, mode change, connection
open and close, and stop — never a payload byte:

```
2026-12-13T10:14:58.020Z [pass] start listen=127.0.0.1:9443 control=127.0.0.1:9444 upstream=cabinet.tax.gov.ua:9443 -> 203.0.113.7:9443 (resolved once, at start) pid=4120
2026-12-13T10:14:59.511Z [pass] conn 1 open peer=127.0.0.1:50123 upstream=203.0.113.7:9443
2026-12-13T10:15:02.345Z [mute-answers] mode pass -> mute-answers
2026-12-13T10:15:40.002Z [pass] mode mute-answers -> pass: closed 1 connection(s) that dropped bytes or had no upstream
2026-12-13T10:15:40.004Z [pass] conn 1 close reason=dropped-bytes c2s=2066 s2c=6310 dropped_c2s=0 dropped_s2c=4211 open_for=40.493s
```

Close reasons: `client-closed`, `server-closed`, `client-error (…)`, `server-error (…)`,
`half-close-timeout`, `upstream-unreachable`, `cut`, `cut-after`, `dropped-bytes`,
`hold-ended`, `stop`. The per-connection counters at close cover the connection's whole life.

Under `cut-after` the mode in the line is shown with its count, and the connections say what
the count did to them:

```
2026-12-15T09:40:00.101Z [cut-after (1 left)] mode pass -> cut-after (1 left): closed 1 open connection(s); the next 1 new one(s) are let through, every later one is accepted and closed at once
2026-12-15T09:40:00.140Z [cut-after (1 left)] conn 1 close reason=cut-after c2s=… s2c=… dropped_c2s=0 dropped_s2c=0 open_for=…
2026-12-15T09:40:05.512Z [cut-after (0 left)] conn 2 open peer=127.0.0.1:50211 upstream=203.0.113.7:9443 (cut-after: let through, 0 left)
2026-12-15T09:40:05.890Z [cut-after (0 left)] conn 2 close reason=client-closed …
2026-12-15T09:40:06.031Z [cut-after (0 left)] conn 3 refused peer=127.0.0.1:50212: mode cut-after, none left (closed at once)
```

## Undo everything

1. `link-relay ctl --control 127.0.0.1:9444 pass` (optional: the relay is about to go anyway).
2. `relay-hosts-off.cmd` — removes exactly the one hosts line it added, nothing else, and
   clears the DNS cache.
3. Restart the gateway: it connects straight to the server again.
4. Stop the relay: Ctrl+C in its window (also SIGTERM, or the console's close / break event)
   closes every connection and exits 0. Closing the window is not graceful — Windows ends the
   process right after the notice — but the relay keeps no state, so nothing is lost but the
   last log line.

## Build and test

A standalone crate (own `Cargo.lock`, not in the `rust/` workspace; toolchain pinned as the
gateway's). One dependency: `ctrlc` (Ctrl+C / SIGTERM / console events, as
`windows/maria304-tap`); everything else is `std`.

```
cargo test --locked                                                # real loopback sockets
cargo build --release --locked --target x86_64-pc-windows-gnu      # from Linux with mingw-w64
cargo build --release --locked --target x86_64-pc-windows-msvc     # on Windows
```

Then copy `link-relay.exe`, `relay-hosts.ps1`, `relay-hosts-on.cmd` and `relay-hosts-off.cmd`
into one folder on the rehearsal PC (the `.ps1` is plain ASCII, so Windows PowerShell 5.1 reads
it without a BOM). CI (`.github/workflows/link-relay.yml`): fmt, clippy `-D warnings` and the
tests on Linux and Windows.

The tests use loopback only — a fake upstream server, the test as the gateway — and wait for
conditions with deadlines (the drop counters are the synchronisation; "nothing arrives" is
checked only after they say the bytes were dropped).

## Verified / not verified

Verified by the tests (Linux on the build server; Windows only in CI): byte-exact relay both
ways from 1 byte to 1 MiB; `cut` closing open connections and failing a new one fast with
nothing connected upstream; `mute-answers` / `mute-requests` with exact counters, on open and
on new connections; `hold` (nothing passes, nothing closes, no upstream for new connections);
`delay` (in order, everything, nothing earlier than the delay); the drop-then-close rule on
leaving a mute and the hold; `pass` → `delay` → `pass` with data held across the switch losing
and duplicating nothing; `status`; the loopback-only refusals; SIGTERM on the real binary
(Unix) with the log checked for content and for the absence of payload.

Teeth checked (2026-12-13), each mutation turning its test red on the build server, then
reverted: `mute-answers` muting the wrong direction; leaving a mute no longer closing the
connections that dropped bytes; a queue taking new chunks at the front (delay order); `cut`
leaving open connections open; `delay` ignored for chunks.

`cut-after` (2026-12-15, Linux; Windows only type-checked and linted for
`x86_64-pc-windows-msvc`, its tests for CI to run): counting down per accepted connection
(bytes and control commands take nothing), cutting at zero with nothing connected upstream,
closing the open connections at the switch, the ones let through carrying on, `pass` ending it,
a new `cut-after` counting from its own number, `remaining` in `status` and in the answer, the
log lines through the real binary. Teeth: no count-down; no cut at zero; open connections
left open at the switch; `pass` not ending it; a new `cut-after` keeping the old count; `status`
without the count — each turned the new tests red, then reverted. **Not verified:** against
the gateway (the sequence it is for is reasoned from the gateway's code, not yet seen live).

Windows CI (2026-12-13, the first version): 7 of 10 mode tests passed; the three that close
a connection and then read its SERVER side (`cut`, leaving a mute, leaving the hold) timed
out there (os error 10060) while the client side saw the close. The close now ends in the
sockets being closed (above); a test with `shutdown()` turned off pins that on Linux
(canary: readers that do not look at the close mark → that test red). Whether Windows CI is
green with it is for the next CI run to show.

**Not verified:** a run on a real Windows PC (Ctrl+C / console events, the `.cmd` / `.ps1`
scripts, UAC); the real tax server; how the gateway's HTTP/2 (gRPC) client behaves under each
mode — its timeouts, keep-alive pings (a `hold` or a mute swallows them too, so the client may
close the connection on its own), whether it reuses or reopens connections.
