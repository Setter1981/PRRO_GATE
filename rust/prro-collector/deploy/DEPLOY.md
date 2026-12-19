# Deploying prro-collector beside an existing site

One binary, one config, one SQLite file. It listens on loopback; the site's web server forwards
one sub-path (or one host name) to it over TLS. It only observes: its answer to a gateway is the
`[advice]` from the config, nothing else.

## 1. Install

```sh
cargo build -p prro-collector --release --locked        # in rust/
install -m 0755 target/release/prro-collector /usr/local/bin/
useradd --system --home /var/lib/prro-collector --shell /usr/sbin/nologin prro-collector
install -d -o prro-collector -g prro-collector -m 0750 /var/lib/prro-collector /var/log/prro-collector
install -d -m 0750 -g prro-collector /etc/prro-collector
cp deploy/collector.example.toml /etc/prro-collector/collector.toml   # then edit
chown root:prro-collector /etc/prro-collector/collector.toml && chmod 0640 /etc/prro-collector/collector.toml
prro-collector hash-password          # type the password; paste the printed line under [ui]
cp deploy/prro-collector.service /etc/systemd/system/ && systemctl daemon-reload
systemctl enable --now prro-collector
```

Enrollment keys (one per customer / site; put it in the gateway's `[telemetry] enrollment_key`):

```sh
sudo -u prro-collector prro-collector issue-key  --config /etc/prro-collector/collector.toml --label "Shop 12"
sudo -u prro-collector prro-collector revoke-key --config /etc/prro-collector/collector.toml --key 3
```

Telegram: create a bot with @BotFather, add it to a group, put `bot_token` and `chat_id` under
`[telegram]` (the chat id of a group is negative; send a message to the group and read it from
`https://api.telegram.org/bot<token>/getUpdates` once). Restart the service.

## 2. nginx

Sub-path (`base_path = "/collector"`; the gateways' telemetry url is
`https://example.org/collector`):

```nginx
location /collector/ {
    proxy_pass http://127.0.0.1:8470;          # no trailing slash: the path is kept
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    client_max_body_size 2m;                   # above max_report_wire_bytes
    client_body_timeout 30s;
    proxy_read_timeout 60s;
    limit_req zone=collector burst=120 nodelay; # optional, with limit_req_zone in http {}
}
```

A host name of its own (`base_path = ""`): the same block as `location / { … }` in a
`server { server_name telemetry.example.org; … }` with its certificate.

## 3. Apache

```apache
ProxyPass        /collector/ http://127.0.0.1:8470/collector/
ProxyPassReverse /collector/ http://127.0.0.1:8470/collector/
RequestHeader set X-Real-IP "%{REMOTE_ADDR}s"
LimitRequestBody 2097152
```

## 4. Disk

The collector cannot fill the disk: below `min_free_disk_bytes` (default 5 GiB) it answers 503
and writes nothing (gateways keep their queue); its database stays under `db_max_bytes`
(default 2 GiB: oldest raw reports and cases are evicted, aggregates stay); logs are rotated
under a total cap (or go to journald — cap journald with `SystemMaxUse=`). Measured: a typical
level-1 report is ~3.2 KB and adds ~2.6 KB to the database; at 96 reports a day that is
~250 KB per installation per day, ~7.5 MB per installation for 30 days of raw reports.

Backup: `sqlite3 /var/lib/prro-collector/collector.sqlite ".backup /path/backup.sqlite"` (online,
consistent). Export for analysis: `prro-collector export --config … --out dump.json`.
Health: `GET /collector/health` → `ok`.

## 5. Upgrading a running collector

The schema changes only by additive migrations (`migrations/000N_*.sql`), applied by the new
binary at its start, in place, in one transaction each; existing rows stay.

```sh
sudo -u prro-collector sqlite3 /var/lib/prro-collector/collector.sqlite ".backup /var/lib/prro-collector/before-upgrade.sqlite"
cargo build -p prro-collector --release --locked && install -m 0755 target/release/prro-collector /usr/local/bin/
systemctl restart prro-collector && journalctl -u prro-collector -n 20   # "listening", no migration error
```

Gateways keep their reports queued while it restarts; a pulse missed meanwhile is only a gap.
Going back to an older binary after a migration has run: it refuses the newer database
(an applied migration it does not know) — restore the backup made above.

- `0002_build_identity` — `installations.current_build`, `installations.build_target`; the
  version history (`installation_versions`) is rebuilt with a `build` column (one row per
  version and build; rows from before keep `build = ''`).
- `0003_pulse_clock` — `installations.pulse_clock_skew_ms`: the newest pulse's `sent_at` minus
  the time it arrived (ms; negative: the PC is behind the collector), less the pulse's travel
  time (usually well under a second, at most 5 s), to the second. Past 2 minutes
  (`health::CLOCK_YELLOW_MS`) the next report makes the installation yellow — «годинник ПК
  відстає на 5 хв 28 с (за пульсом)» — unless that report carries the gateway's own reading
  against the tax service (`pc_clock`, kept in `clock_skew_ms`; only gateways with a production
  register and the command API address have one), which decides then. The collector's own
  clock must be right (NTP) for this figure to mean anything.
- `0004_register_shift_ever_opened` — `registers.shift_ever_opened` (1 / 0 / NULL): whether a
  shift was ever opened on the register. A register that never opened one (0) is not yellow
  for having few or no offline codes; NULL (a gateway from before) is judged as before.
- `0005_reports` — on `registers`: `tax_number`, `org_name`, `point_name`, `address` (what the
  receipt header prints, from gateways that send them), `shift_opened_at`, `shift_open_s`;
  `chains` (tax number → chain, set by hand); `companion_counter_days` (the companions' shown
  counters per UTC day and run, for the evening report's day figures); `midnight_snapshots` and
  `midnight_shifts` (who had a shift open at 00:00). All additive.

## 6. Daily reports and names

Besides the alerts, two reports go to the same chat (`[alerts]`): the morning one at
`digest_hour` (default 9; the key of the former daily digest, so the upgrade day's morning is not
sent twice) and the evening one at `evening_report_hour` (default 21), each once a day, each
switched off with `morning_report = false` / `evening_report = false`. Quiet hours do not hold
them back (quiet hours only keep the silence alert from being raised). A report longer than one
Telegram message goes in numbered parts, each a message of its own. At the first monitor tick in
the hour after 00:00 (`time_zone`) the collector records which registers had a shift open by
their last report (a silent PC's registers as unknown); the morning report and the installation
page show it.

```sh
prro-collector set-label --config /etc/prro-collector/collector.toml --install-id <id> --label "Кава-ПК 1"
prro-collector set-label --config … --install-id <id> --clear
prro-collector set-chain --config … --tax-number 12345678 --name "Кавова мережа"
prro-collector set-chain --config … --tax-number 12345678 --clear
```
