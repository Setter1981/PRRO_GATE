# tls-bridge

A **stand tool**: it lets a cash-register program whose TLS library stops at TLS 1.2 work
with the tax service's **TEST** server `cabinet.tax.gov.ua:9443`, which accepts TLS 1.3 only.
The program itself is not changed in any way; the bridge sits outside it.

It is **not part of the kit installed at shops** (`windows/setup/build.sh` does not package
it) and the gateway is not changed for it.

```
                                    hosts: cabinet.tax.gov.ua → 127.0.0.1
old client ──TLS 1.2──► 127.0.0.1:9443 ┐
                                       ├─ tls-bridge ──TLS 1.3──► cabinet.tax.gov.ua:9443 (TEST)
gateway ─────TLS 1.3──► 127.0.0.1:9443 ┘   (gateway: bytes passed through, TLS end to end)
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

## Hard scope: the TEST server only

- The upstream is the constant `cabinet.tax.gov.ua`, port 9443. There is **no flag, setting
  or environment variable** that names another server.
- A connection whose ClientHello names anything else — the production server
  `prro.tax.gov.ua` included — or no name at all is refused before anything is sent upstream.
- The bridge listens on loopback only (`127.0.0.1`), as the gateway's own stand tools do.
- The bridge's CA may vouch for `cabinet.tax.gov.ua` only (a name constraint in the CA
  certificate): even a client that trusts it trusts nothing else because of it.
- The trust store for the upstream check is this computer's; the bridge refuses to start if
  `SSL_CERT_FILE` or `SSL_CERT_DIR` is set (they would replace it).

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

The keys never leave that folder; keep the folder private. `init` refuses if any of the four
files is already there, so keys are never overwritten.

**NOTHING IS INSTALLED INTO THE WINDOWS CERTIFICATE STORE.** The only trust change is made by
hand: add the contents of `bridge-ca.pem` (one `-----BEGIN CERTIFICATE-----` block) to the end
of the PEM file of trusted roots the client program reads. Keep a copy of that file as it was.

## Start order (on the stand PC)

1. **Bridge first** — it resolves the test server's real address now, once, and keeps it:
   ```
   tls-bridge run --dir C:\prro-stand\tls-bridge --log C:\prro-stand\tls-bridge\bridge.log
   ```
   It prints `start listen=127.0.0.1:9443 upstream=cabinet.tax.gov.ua:9443 -> <addresses> …`.
   It **refuses to start** while the name already resolves to this computer (the hosts line is
   in place: it would connect to itself) — take the line out, start the bridge, go on.
   `--listen` must be a loopback `IP:PORT` (default `127.0.0.1:9443`). The bridge and
   `link-relay` both listen on `127.0.0.1:9443`: run one of them at a time.
2. **Then the hosts line** — `relay-hosts-on.cmd` from `windows/link-relay` (asks for
   Administrator rights itself) adds `127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal` to the
   hosts file and clears the DNS cache.
3. **Restart the gateway and the client program**, so that their new connections go through the
   bridge.

## The log

stderr, and appended to `--log FILE` when given. One line per start, per connection (when it
ends) and per stop — never a payload byte:

```
2026-12-16T09:00:00.120Z start listen=127.0.0.1:9443 upstream=cabinet.tax.gov.ua:9443 -> 203.0.113.7:9443 (resolved once, at start) trusted_roots=143 pid=4120
2026-12-16T09:01:10.512Z conn 1 pass peer=127.0.0.1:50123 offered=TLS1.3 sni=cabinet.tax.gov.ua alpn_offered=h2 alpn=end-to-end c2s=5120 s2c=9032 open_for=60.004s end=client-closed
2026-12-16T09:02:31.077Z conn 2 bridge peer=127.0.0.1:50140 offered=TLS1.2 sni=cabinet.tax.gov.ua alpn_offered=grpc-exp,h2 alpn=h2 c2s=2066 s2c=6310 open_for=3.512s end=server-closed
2026-12-16T09:03:00.004Z conn 3 refused peer=127.0.0.1:50177 offered=TLS1.2 sni=prro.tax.gov.ua alpn_offered=h2 alpn=- c2s=0 s2c=0 open_for=0.001s end=refused (SNI prro.tax.gov.ua is not cabinet.tax.gov.ua)
```

- `pass` / `bridge` / `refused`; `offered` — the highest TLS version the client offered;
  `alpn_offered` — the client's application protocols; `alpn` — the one both legs agreed on
  (`end-to-end` in `pass`: the bridge does not see it).
- `c2s`, `s2c` — bytes passed on, client → server and back (in `pass` the TLS bytes, in
  `bridge` the decrypted ones).
- `end` — `client-closed`, `server-closed` (the side the bridge saw end first; `(without
  close_notify)` when a TLS side just cut the connection — in `pass`, when the server closes in
  answer to the client, either may show), `client-error (…)`, `server-error (…)`,
  `half-close-timeout` (one side ended, the other did not within 30 s), `stop`, `refused (…)`,
  `upstream-unreachable (…)`, `upstream-tls-failed (…)` (the test server's certificate failed
  the check, or its handshake), `client-tls-failed (…)` (typically: the client does not trust
  `bridge-ca.pem` yet), `alpn-mismatch (…)`.

A client must connect by the NAME `cabinet.tax.gov.ua` (that is what the hosts line is for): a
connection by IP address carries no name and is refused.

## Stop and undo everything

1. `relay-hosts-off.cmd` (from `windows/link-relay`) — removes exactly the one hosts line and
   clears the DNS cache.
2. Restart the gateway and the client program: they connect straight to the server again.
3. Stop the bridge: Ctrl+C in its window (also SIGTERM, or the console's close / break event)
   closes every connection and exits 0. It keeps no state.
4. Put back the client program's PEM file of trusted roots as it was (remove the block from
   `bridge-ca.pem`).
5. Delete the bridge's folder (the four files and the log).

## Build and test

A standalone crate (own `Cargo.lock`, not in the `rust/` workspace; toolchain pinned as the
gateway's). TLS is rustls 0.23 with the `ring` provider and `tokio-rustls` — the same crates and
versions as the gateway's lock, no OpenSSL, no second crypto backend; `rcgen` makes the
certificates (ECDSA P-256 / SHA-256), `rustls-native-certs` reads the computer's trust store.

```
cargo test --locked                                                # loopback only
cargo build --release --locked --target x86_64-pc-windows-msvc     # on Windows
cargo build --release --locked --target x86_64-pc-windows-gnu      # from Linux with mingw-w64
```

CI (`.github/workflows/tls-bridge.yml`): fmt, clippy `-D warnings` and the tests on Linux and
Windows.

The tests use loopback only: a TLS 1.3-only stub with a test CA of its own stands in for the
test server (it is reachable only through a constructor that exists in test builds — the
program cannot be pointed anywhere else), the tests play the old client and the gateway.

## Why ECDSA P-256

`init` makes ECDSA P-256 keys with SHA-256 signatures. The `ring` backend (the gateway's)
cannot generate RSA keys; RSA would need a second crypto backend. P-256 / SHA-256 is offered by
every TLS 1.2 client of the last decade, and the gRPC library's default TLS 1.2 cipher list has
ECDHE-ECDSA-AES128-GCM-SHA256 and ECDHE-ECDSA-AES256-GCM-SHA384, both of which the bridge
serves. If the client program's environment sets `GRPC_SSL_CIPHER_SUITES` to RSA-only suites,
the handshake fails with `client-tls-failed` (then the server key would have to be RSA).

## Verified / not verified

Verified by the tests (Linux, on the build server, 2026-12-16): a TLS 1.2-only client with
ALPN `h2` (also `grpc-exp,h2`) through the bridge to a TLS 1.3-only stub — TLS 1.2 and `h2` on
the client leg, TLS 1.3 and `h2` on the upstream leg, the client saw the bridge's certificate;
the same client straight at the stub gets a `protocol_version` alert; a TLS 1.3 client passes
through and sees the stub's own certificate; a wrong name (`prro.tax.gov.ua`, another) or none
refused in both modes with no upstream connection; garbage, half a ClientHello, silence and an
early close refused with no upstream connection; an upstream certificate from an untrusted CA
or for another name refused and the client closed; a ClientHello in 16-byte TCP segments routed
right in both modes; 4 MiB each way at once, byte for byte, in both modes; a stop closing open
connections; `init` refusing a second time with the files unchanged, the server certificate
valid for the name only, the CA's name constraint rejecting a certificate it signed for another
name; `run` refusing bad settings (and `SSL_CERT_FILE` / `SSL_CERT_DIR`) before resolving
anything. The ClientHello parser against every cut of real rustls ClientHellos, the same split
over several TLS records, and broken ones.

Teeth checked (2026-12-16, each turned its tests red, then reverted — branches
`canary/tls-bridge-1`, `canary/tls-bridge-2`): the classification inverted; the upstream
certificate check replaced by one that accepts anything.

Built for Windows on the build server with `x86_64-pc-windows-gnu` (mingw) and linted for it;
the `x86_64-pc-windows-msvc` build and the Windows test run are for CI or the stand.

**Not verified:** against the real test server; with the real client program (its gRPC
library's actual cipher list, signature algorithms and handling of the name-constrained CA are
reasoned, not seen); a run on a Windows PC (Ctrl+C / console events).
