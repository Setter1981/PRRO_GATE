# tls-bridge

A **stand tool**: it lets a cash-register program whose TLS library stops at TLS 1.2 work
with the tax service's **TEST** server `cabinet.tax.gov.ua:9443`, which accepts TLS 1.3 only.
The program itself is not changed in any way; the bridge sits outside it. It runs by hand in a
console, or as a Windows service that starts with the computer.

It is **not part of the kit installed at shops** (`windows/setup/build.sh` does not package
it; it is copied by hand with its two `.cmd` files and the `.ps1`), and the gateway is not
changed for it.

```
                                    hosts: cabinet.tax.gov.ua → 127.0.0.1
old client ──TLS 1.2──► 127.0.0.1:9443 ┐
                                       ├─ tls-bridge ──TLS 1.3──► cabinet.tax.gov.ua:9443 (TEST)
gateway ─────TLS 1.3──► 127.0.0.1:9443 ┘   (gateway: bytes passed through, TLS end to end)
browser ─────any TLS──► 127.0.0.1:443  ──── passed through ─────► cabinet.tax.gov.ua:443
```

For every connection the bridge looks at the client's first TLS message (the ClientHello)
without taking it off the connection:

- **The client offers TLS 1.3** (the gateway) → **pass**: the bytes go to the test server
  unchanged. The bridge never sees inside; the client checks the real server's certificate
  itself, exactly as without the bridge.
- **Anything else** (the old client) → **bridge**: the bridge first opens TLS 1.3 to the test
  server and checks the server's certificate for the name `cabinet.tax.gov.ua` against this
  computer's own trust store (never skipped; a bad certificate closes the client's connection,
  there is no fallback). Then it answers the client with TLS 1.2 and its own certificate, with
  the same application protocol (ALPN, `h2` for gRPC) the server chose, and moves the bytes
  between the two connections unchanged.

**Documents stay signed end to end.** Every fiscal document is signed by the cashier's key
inside the client program, above TLS. The bridge only re-wraps the transport; it cannot change
a document without the signature failing at the tax service.

## The web cabinet in a browser on the same PC (port 443)

The hosts line sends the WHOLE name `cabinet.tax.gov.ua` to 127.0.0.1, so without more the
tax service's web cabinet `https://cabinet.tax.gov.ua` would stop opening in a browser on that
PC (an accountant uses it). The bridge therefore also listens on **127.0.0.1:443** and passes
those connections through **untouched — always, whatever the browser offers**: it never
terminates TLS there and never bridges; the browser checks the real certificate itself. The
same name rule applies (only `cabinet.tax.gov.ua`); the upstream is the same address, port
443. If port 443 is taken on that PC (another program holds it):

- **with `--manage-hosts` (the service as installed)** the bridge does **not start**: the hosts
  line sends the whole name here, so it may stand only while BOTH listeners are up. The failed
  start takes the line (and the CA) out, the journal says which port and why, and the service
  manager tries again (5 s, 5 s, then every 30 s) — it serves as soon as the port is free;
- without it (by hand, the hosts line kept by `relay-hosts`), the journal says so once and 9443
  serves on; the web cabinet then does not open in a browser on that PC while the line is on.

(`http://` on port 80 is not served.)

## Hard scope: the TEST server only

- The upstream is the constant name `cabinet.tax.gov.ua`, ports 9443 and 443. There is **no
  flag, setting or environment variable** that names another server.
- A connection whose ClientHello names anything else — the production server
  `prro.tax.gov.ua` included — or no name at all is refused before anything is sent upstream.
- The bridge listens on loopback only (`127.0.0.1`), as the gateway's own stand tools do.
- The bridge's CA may vouch for `cabinet.tax.gov.ua` only (a name constraint in the CA
  certificate): even a client that trusts it trusts nothing else because of it.
- The trust store for the upstream check is this computer's; the bridge refuses to start if
  `SSL_CERT_FILE` or `SSL_CERT_DIR` is set (they would replace it).

## Where the test server is (no start order any more)

The name is resolved **when a connection needs it**, not once at start:

- **On Windows by DNS itself, never by the hosts file**: `DnsQuery_W` with
  `DNS_QUERY_NO_HOSTS_FILE` and `DNS_QUERY_BYPASS_CACHE` (the DNS Client's cache holds the hosts
  file's entries too), and no NetBIOS / LLMNR answers. So the hosts line may be on when the
  bridge starts: the old order "hosts off → bridge → hosts on" is **not needed any more**.
  (Off Windows — development — the system resolver.)
- **Never this computer**: whatever answered, an address that reaches this computer —
  loopback, unspecified, link-local, multicast/broadcast, or one of its own interfaces — is never
  used as the upstream (the bridge would connect to itself); the journal says which and why.
- **A short cache**: an answer is used for 5 minutes. When DNS fails, the last good address is
  kept (asked again after 30 s). With no good answer yet — no network at start — the bridge does
  **not** exit: a connection that arrives then is closed with `end=no-upstream-address (…)`,
  and the next one asks again; it serves as soon as DNS answers.
- **The address is not trusted**: in `bridge` mode the server's certificate is verified for
  the NAME against this computer's trust store, so a wrong address cannot impersonate the test
  server (in `pass` mode the client verifies it itself).

## Set up (once)

```
tls-bridge init --dir C:\prro-stand\tls-bridge
```

writes four files to that folder:

| File | What it is |
|---|---|
| `bridge-ca.pem` | the bridge's CA certificate — **the only file the client program needs** |
| `bridge-ca.key` | the CA's private key (only needed to make the server certificate) |
| `bridge-server.pem` | the bridge's server certificate, for `cabinet.tax.gov.ua` |
| `bridge-server.key` | its private key (`run` uses it) |

The keys never leave that folder; keep the folder private (the service install closes it, all
but the journal's `log` subfolder, which any user may read).
`init` refuses if any of the four files is already there, so keys are never overwritten. (The
service install runs `init` itself when the folder has no keys.)

**NOTHING IS INSTALLED INTO THE WINDOWS CERTIFICATE STORE.** The client program must trust
`bridge-ca.pem` through its own PEM file of trusted roots: either the bridge keeps it there while
it runs (`--trust-file`, below), or it is added by hand
(`tls-bridge trust-file add --dir FOLDER --file THAT_FILE`).

## Run by hand (a console)

```
tls-bridge run --dir C:\prro-stand\tls-bridge --log C:\prro-stand\tls-bridge\bridge.log
```

In any order with the hosts line (`relay-hosts-on.cmd` from `windows/link-relay` adds
`127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal`). Then restart the gateway and the client
program, so that their new connections go through the bridge. `--listen` (default
`127.0.0.1:9443`) and `--listen-web` (default `127.0.0.1:443`) must be loopback `IP:PORT`s. The
bridge and `link-relay` both listen on `127.0.0.1:9443`: run one of them at a time.

Optional, the same as the service's:

- `--trust-file FILE` — the bridge's CA kept in `FILE` while it runs (see below);
- `--manage-hosts` (Windows) — the hosts line kept while it runs (see below).

Ctrl+C (also SIGTERM, or the console's close / break event): no new connections; open ones get
5 s to finish by themselves; the rest are closed; the two files are taken back out; exit 0.

## As a service

From the folder holding `tls-bridge.exe`, `tls-bridge-service.ps1` and the two `.cmd` files:

```
tls-bridge-service-install.cmd -TrustFile "C:\path\to\the program's trusted roots.pem"
```

(asks for Administrator rights itself; `-DryRun` shows what it would do; `-Dir` another folder
than `%ProgramData%\PrroTlsBridge`, e.g. the stand's existing one to keep its keys; `-NoHosts`
leaves the hosts file alone; without `-TrustFile` the client's roots file is not touched). It
copies the program to `%ProgramFiles%\PrroTlsBridge\tls-bridge.exe` and runs
`tls-bridge service install --dir … --manage-hosts [--trust-file …]`, which:

- refuses at once, changing nothing, from a prompt that is not elevated ("not elevated: open
  the command prompt with Run as administrator…"), if the service is already there, if the
  folder holds anything that is not the bridge's, or if the trust file is not a PEM file of
  certificates;
- registers the service **`PrroTlsBridge`**: automatic start, started again after a failure
  (5 s, 5 s, then every 30 s; also when it stops by itself with an error), a plain description;
  its command line fixes the folder, the journal and the two options:
  `"…\tls-bridge.exe" service run --dir … --log …\log\tls-bridge.log [--trust-file …] [--manage-hosts]`;
- runs it as **its own virtual account `NT SERVICE\PrroTlsBridge`** — the least it can run as:
  no password, no group membership, and only the rights granted here. (LocalService would also
  work for the network and the ports, but the rights below would then go to every service that
  runs as LocalService.) Port 443 needs no privilege on Windows;
- closes the folder: owner Administrators, inheritance off, full control for SYSTEM and
  Administrators, **read for the service, nothing for anyone else** — ordinary users can
  neither list the folder nor read the private keys ("Access is denied"); its `log` subfolder
  (the journal) writable by the service and **readable by every user of the PC**
  (`BUILTIN\Users`: read and list, no write, no delete) — the journal holds transport facts
  only, no contents and no keys (`icacls`, by SID —
  `S-1-5-80-2906379397-3100255646-3276714926-3769465980-1633174109` is the service's). Nothing
  is granted on the keys folder for that: every account has "bypass traverse checking" by
  default, so the journal is opened by its full path through a folder the user cannot list.
  After install `icacls` prints:

  ```
  C:\ProgramData\PrroTlsBridge NT AUTHORITY\SYSTEM:(OI)(CI)(F)
                               BUILTIN\Administrators:(OI)(CI)(F)
                               NT SERVICE\PrroTlsBridge:(OI)(CI)(RX)

  C:\ProgramData\PrroTlsBridge\log NT SERVICE\PrroTlsBridge:(OI)(CI)(M)
                                   BUILTIN\Users:(OI)(CI)(R)
                                   NT AUTHORITY\SYSTEM:(I)(OI)(CI)(F)
                                   BUILTIN\Administrators:(I)(OI)(CI)(F)
                                   NT SERVICE\PrroTlsBridge:(I)(OI)(CI)(RX)
  ```

  (group names in the PC's language); its `state` subfolder (the intent records, the record of
  the untouched copy, the run lock — below) writable by the service and closed like the keys;
- makes the keys (`init`) if the folder has none;
- grants the service read and write on **exactly** the trust file and the hosts file — no
  delete, nothing on their folders — and keeps an untouched copy of the trust file, recording
  its SHA-256 in `state`. The script warns (it does not refuse) when ordinary users can create
  or change files in the trust file's folder: only the copy the bridge recorded is ever named;
- starts it and says whether the CA and the hosts line are in place.

**What survives a restart of the PC**: everything. The service starts with Windows (before
anybody logs on, also before the network is up), puts the hosts line and the CA back in, and
serves as soon as DNS answers.

**The journal**: `%ProgramData%\PrroTlsBridge\log\tls-bridge.log` — **readable by any user of
the PC; the keys are not**:
`Get-Content -Tail 30 -Wait "$env:ProgramData\PrroTlsBridge\log\tls-bridge.log"` in any
PowerShell (no Administrator rights needed; a support tool running as the ordinary user can read
it the same way, by its full path — the keys folder itself cannot be listed). If the service
cannot start at all, the reason is there too (`service PrroTlsBridge: cannot start: …`), and the
service manager tries again.

**Stop / start by hand**: `sc stop PrroTlsBridge` / `sc start PrroTlsBridge` (elevated) — a
stop is the same graceful stop as Ctrl+C.

**Take it off**: `tls-bridge-service-uninstall.cmd` — stops the service (which takes the hosts
line and the CA back out as it stops), takes both out once more for the paths it was installed
with (in case it had crashed), takes the service's rights on the two files away, removes the
service and the program copy. **The keys and the journal stay** in the folder.

### The two files the service changes that are not its own

While it runs, the service keeps two files of the computer the way the bridge needs them, and
puts them back when it stops (the operator's ruling of 2026-12-16):

1. **The hosts file** (`%SystemRoot%\System32\drivers\etc\hosts`, with `--manage-hosts`): the
   line `127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal` — exactly the one
   `relay-hosts-on.cmd` writes, so the two are interchangeable. At start the line is appended
   (if it is not there yet), at stop every copy of exactly that line is taken out; the DNS cache
   is cleared after each change (`ipconfig /flushdns`, as the script does). So while the bridge
   does not run, nothing on the PC is sent to a port nobody listens on. A line for the same name
   **without** that marker (somebody else's) is left alone, the journal says so, and ours is not
   added.
2. **The client program's PEM file of trusted roots** (with `--trust-file`): the bridge's CA
   is appended at start as one more `CERTIFICATE` block and taken out at stop (text the owner
   typed after our END marker stays). Before the first change ever, an untouched copy is kept
   beside it: `<file>.orig-<yyyy-mm-dd>` (a free name — an existing file is never overwritten
   and never adopted), and its SHA-256 recorded in `%ProgramData%\PrroTlsBridge\state`. Only
   that copy is ever named or compared with, and only while its bytes still match the record
   (the journal says "do NOT put it back" when they do not). It is as old as the install. After
   the stop the journal says whether the file is byte-identical to it again (if the other
   program changed the file meanwhile it is not — and only our block was taken out).

How, for both: every 10 minutes while running each is checked again (the other program's
updater may replace its file; the journal says when it had to put it back). That check only
READS the file, with normal sharing: the file is opened for writing, and its read-only mark
touched, only when a change is needed. A change is made **in place** — the bytes before it are
never rewritten: adding is an append, taking out is a cut of exactly our lines (of everything
after them too, rewritten as it was, when the owner added something after ours) — in the file's
own line breaks (LF, CRLF or CR), keeping whether the file ends with a line break, its encoding
(bytes), its read-only mark (taken off for the change and put back). The file is opened without
sharing for those milliseconds and read again under that lock. The intended content is checked
before anything is written (every certificate block that parsed before still parses, byte-equal,
count +1 / −1; for hosts: every other line as it was); after writing it is read back and must
be byte-identical to what was intended and pass the same check — on ANY mismatch or I/O error
the previous bytes are written back and checked, and the journal says so. A file that does not
exist, is empty, has no certificate block, is UTF-16 or is a link (a reparse point) is never
created, followed or "fixed": it is left alone and the journal says why. **None of this ever
stops the bridge from serving**: without the CA in the file, TLS 1.2 clients do not trust the
bridge (`client-tls-failed`); without the hosts line, clients reach the test server directly.
When the service may not write the trust file (the vendor's updater replaced it, and the right
the install granted went with it), the journal says, again every hour: run the install again as
Administrator — it grants the right on the new file. (Why in place and not a temporary file
plus an atomic replace: that would need the right to create files in the other program's folder
and in `drivers\etc` — enough to drop a DLL beside the program that sells. In place needs read
and write on the one file only.)

**The intent record — so that a crash can never leave either file broken.** Before the first
byte of a change is written (and before the read-only mark is taken off), the bridge writes and
flushes to its own closed folder (`%ProgramData%\PrroTlsBridge\state\trust.intent`,
`…\hosts.intent`) the file's path, whether it was read-only, its full content before, and the
planned write; the record is emptied only after the change was read back, verified and the mark
put back. Every start, every 10-minute check, every stop and `uninstall` first looks at it:

- the file holds the planned content, or still the content before → nothing to do, record
  emptied (the read-only mark put back if the record says the file had it);
- the file is in one of the states the bridge's own write passes through when it is cut short
  (an append half-written; a cut half-rewritten or not yet shortened) → the same write is made
  again, read back and verified — the change is FINISHED, and the journal says so;
- anything else → somebody else changed the file meanwhile: **nothing is touched**, the record
  is kept for a person as `state\<kind>.intent.kept-<time>` (it holds the content from before)
  and the journal says ATTENTION.

**After a crash** (or a power cut) both stay in their files; the next start settles any change
that was cut short and adds nothing twice. **A start that fails** (a port taken, the keys
unreadable, …) takes both out before it gives up — from the command line alone, even when the
keys folder cannot be read (then any CA of a tls-bridge is recognised by its name) — so a service
that cannot start never leaves the name sent to a port nobody listens on. A second bridge with
the same folder (for instance `tls-bridge run` while the service runs) does not start and
touches nothing (`state\bridge.lock`). The clean ways to take both out are a stop of the service
and `uninstall`.

**By hand** (as an Administrator):

```
tls-bridge trust-file remove --dir "%ProgramData%\PrroTlsBridge" --file "C:\path\to\roots.pem"
tls-bridge trust-file add    --dir "%ProgramData%\PrroTlsBridge" --file "C:\path\to\roots.pem"
relay-hosts-off.cmd     (windows/link-relay: takes exactly the hosts line out)
```

(`trust-file` refuses while a bridge runs with the same folder: stop the service first.) Or put
back over the file the untouched copy the journal names — only that one, and only when the
journal does not say "do NOT put it back".

**Honest limits.** The intent record covers every state the bridge's own write passes through
when it is cut short (the data reaching the disk in order). A change cut short by a power loss
is finished at the next start — until then the file is in that in-between state, i.e. for TLS
1.2 clients the CA may not be complete and the hosts line may be half there. Recovery refuses
to guess: a file somebody else changed after the bridge's change was cut short is left as it is
for a person. A change cut short by a build of the bridge from before the intent records (a
torn line or block written by it) is not recognised as the bridge's and is left alone (the
journal names it); a reinstall does not repair it — it is removed by hand. Only the trust file's
folder ACL is warned about; a reparse point is refused on the file itself, not on the folders
above it.

## The log

stderr (by hand), and appended to `--log FILE` when given (the service: always). One line per
start, per DNS change or failure, per change of the two files, per connection (when it ends)
and per stop — never a payload byte:

```
2026-12-16T09:00:00.120Z start listener=9443 listen=127.0.0.1:9443 upstream=cabinet.tax.gov.ua:9443 (pass TLS 1.3 clients, bridge the others) resolve=when needed (DNS, the hosts file not consulted; an answer kept 300s) trusted_roots=143 pid=4120
2026-12-16T09:00:00.121Z start listener=443 listen=127.0.0.1:443 upstream=cabinet.tax.gov.ua:443 (pass only: the web cabinet, for a browser on this computer)
2026-12-16T09:00:00.130Z hosts: line added '127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal' (DNS cache cleared)
2026-12-16T09:00:00.150Z upstream cabinet.tax.gov.ua -> 203.0.113.7 (DNS, the hosts file not consulted)
2026-12-16T09:01:10.512Z conn 1 pass listener=9443 peer=127.0.0.1:50123 offered=TLS1.3 sni=cabinet.tax.gov.ua alpn_offered=h2 alpn=end-to-end c2s=5120 s2c=9032 open_for=60.004s end=client-closed
2026-12-16T09:02:31.077Z conn 2 bridge listener=9443 peer=127.0.0.1:50140 offered=TLS1.2 sni=cabinet.tax.gov.ua alpn_offered=grpc-exp,h2 alpn=h2 c2s=2066 s2c=6310 open_for=3.512s end=server-closed
2026-12-16T09:03:00.004Z conn 3 refused listener=9443 peer=127.0.0.1:50177 offered=TLS1.2 sni=prro.tax.gov.ua alpn_offered=h2 alpn=- c2s=0 s2c=0 open_for=0.001s end=refused (SNI prro.tax.gov.ua is not cabinet.tax.gov.ua)
2026-12-16T09:04:12.300Z conn 4 pass listener=443 peer=127.0.0.1:50201 offered=TLS1.3 sni=cabinet.tax.gov.ua alpn_offered=h2,http/1.1 alpn=end-to-end c2s=1830 s2c=48211 open_for=2.120s end=client-closed
```

- `pass` / `bridge` / `refused`; `listener` — `9443` or `443`; `offered` — the highest TLS
  version the client offered; `alpn_offered` — the client's application protocols; `alpn` — the
  one both legs agreed on (`end-to-end` in `pass`: the bridge does not see it).
- `c2s`, `s2c` — bytes passed on, client → server and back (in `pass` the TLS bytes, in
  `bridge` the decrypted ones).
- `end` — `client-closed`, `server-closed` (the side the bridge saw end first; `(without
  close_notify)` when a TLS side just cut the connection — in `pass`, when the server closes in
  answer to the client, either may show), `client-error (…)`, `server-error (…)`,
  `half-close-timeout` (one side ended, the other did not within 30 s), `stop`, `refused (…)`,
  `no-upstream-address (…)` (DNS has given no usable address yet), `upstream-unreachable (…)`,
  `upstream-tls-failed (…)` (the test server's certificate failed the check, or its
  handshake), `client-tls-failed (…)` (typically: the client does not trust `bridge-ca.pem`
  yet), `alpn-mismatch (…)`.
- At stop: `stopped (listeners closed; open at the stop: N, finished by themselves: X, closed
  by the stop: Y)`.

A client must connect by the NAME `cabinet.tax.gov.ua` (that is what the hosts line is for): a
connection by IP address carries no name and is refused.

## Stop and undo everything (by hand)

1. Stop the bridge (Ctrl+C, or `tls-bridge-service-uninstall.cmd`): with `--manage-hosts` /
   `--trust-file` it takes the hosts line and its CA back out itself. Otherwise:
   `relay-hosts-off.cmd` (from `windows/link-relay`) and
   `tls-bridge trust-file remove --dir … --file …` (or the untouched copy put back).
2. Restart the gateway and the client program: they connect straight to the server again.
3. Delete the bridge's folder (the four files and the journal) if it is not needed any more.

## Build and test

A standalone crate (own `Cargo.lock`, not in the `rust/` workspace; toolchain pinned as the
gateway's). TLS is rustls 0.23 with the `ring` provider and `tokio-rustls` — the same crates and
versions as the gateway's lock, no OpenSSL, no second crypto backend; `rcgen` makes the
certificates (ECDSA P-256 / SHA-256), `rustls-native-certs` reads the computer's trust store;
on Windows `windows-sys` (the version already in the lock, as tokio's) for `DnsQuery_W` and the
service manager — the only `unsafe` code, in `src/windows/`.

```
cargo test --locked                                                # loopback and temp files only
cargo build --release --locked --target x86_64-pc-windows-msvc     # on Windows
cargo build --release --locked --target x86_64-pc-windows-gnu      # from Linux with mingw-w64
powershell -NoProfile -ExecutionPolicy Bypass -File tests\service-script-tests.ps1   # -DryRun only
```

CI (`.github/workflows/tls-bridge.yml`): fmt, clippy `-D warnings` and the tests on Linux and
Windows.

The tests use loopback only: a TLS 1.3-only stub with a test CA of its own stands in for the
test server (it is reachable only through a constructor that exists in test builds — the
program cannot be pointed anywhere else, and the tests' lookup answers its loopback address),
the tests play the old client, the gateway and the browser. The two foreign files are temp files.

## Why ECDSA P-256

`init` makes ECDSA P-256 keys with SHA-256 signatures. The `ring` backend (the gateway's)
cannot generate RSA keys; RSA would need a second crypto backend. P-256 / SHA-256 is offered by
every TLS 1.2 client of the last decade, and the gRPC library's default TLS 1.2 cipher list has
ECDHE-ECDSA-AES128-GCM-SHA256 and ECDHE-ECDSA-AES256-GCM-SHA384, both of which the bridge
serves. If the client program's environment sets `GRPC_SSL_CIPHER_SUITES` to RSA-only suites,
the handshake fails with `client-tls-failed` (then the server key would have to be RSA).

## Verified / not verified

Verified by the tests (Linux, on the build server): the bridge and pass modes as before (TLS 1.2
+ `h2` bridged to a TLS 1.3-only stub, TLS 1.3 passed end to end, wrong or no name refused with
no upstream connection, garbage/half/silence refused, an untrusted or wrong-name upstream
certificate refused, a ClientHello in 16-byte segments, 4 MiB each way); on 443 a TLS 1.3 client
reaches the 443 upstream end to end and a TLS 1.2-only client is NOT bridged (the stub turns it
away), another name refused, a taken port said once while 9443 serves on; with no DNS answer the
bridge serves on, closes a connection with `no-upstream-address` and carries the next once DNS
answers; the cache (fresh, stale, last good kept on failure, one question at a time, a hanging
question given up), the guard (loopback, unspecified, link-local, own addresses refused); a stop
closes the listener at once, lets an open connection finish within the drain, closes the rest;
the trusted-roots file with LF / CRLF, with and without a final line break, with text between
blocks and a broken block: added once (compared by DER), removed byte-identical, a block added
meanwhile kept, missing / empty / no-block / UTF-16 files left alone, a fault between the write
and the read-back undone; the hosts line likewise, including a line written by relay-hosts (not
doubled, taken out) and somebody else's line for the name (left alone); the keeper putting both
back after a replacement and taking both out at stop; the service's command line quoted and
split back, its SID (`sc showsid` known answer), the folder rights, the log kept apart from the
keys; the CLI's refusals. `service-script-tests.ps1` on Windows PowerShell 5.1 (dry runs).

Built for Windows on the build server with `x86_64-pc-windows-gnu` (mingw) and linted for it
(also the tests, compiled not run); the `x86_64-pc-windows-msvc` build and the Windows test run
are for CI or the stand.

**Not verified:** against the real test server; with the real client program (its gRPC
library's actual cipher list, signature algorithms and handling of the name-constrained CA are
reasoned, not seen); anything of the service on a real Windows (install, the virtual account
reading its keys and the machine's roots, the ACLs, DnsQuery_W past a live hosts line, the
hosts file written by the service account, a restart of the PC, PRESHUTDOWN).
