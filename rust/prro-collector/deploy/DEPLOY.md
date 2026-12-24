# Deploying prro-collector beside an existing site

One binary, one config, one SQLite file. It listens on loopback; the site's web server forwards
one sub-path (or one host name) to it over TLS. It observes: its answer to an admitted gateway is
the `[advice]` from the config, which the gateway only shows, and — where it was asked for
(section 6) — a wish for more frequent reports for a while, for another update channel, or for a
register to go offline for a term. To a gateway that is not admitted: whether it waits, has just
been admitted or is refused (§8). Nothing else.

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

A new installation is let in by the list of clients or by hand (§8), or by an enrollment key
(one per customer / site; put it in the gateway's `[telemetry] enrollment_key`):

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

## 3a. The caller's address, and a Cloudflare tunnel

The limits by address (requests, sign-in failures, new cards of §8) need the caller's real
address. With `trust_proxy_headers = true` the collector reads `X-Real-IP`, then
`X-Forwarded-For`, from a loopback peer. That is right only when the web server in front SETS
`X-Real-IP` itself, as in §2 and §3. Behind a tunnel with no web server between, nobody
replaces what the caller wrote there: the caller chooses its own address.

For a Cloudflare tunnel put this at the top level of the settings (before the first `[section]`):

```toml
trust_proxy_headers = true
client_ip_header = "CF-Connecting-IP"
```

Cloudflare sets this header on every request and replaces the caller's own. With the key set, ONLY
that header is read, and only from a loopback peer. A request without it has an
unknown address: the collector does not fall back to the other two headers, and only the limits
of all callers together hold it. Without the key everything is as before.

To check it, knock through the public name as a new installation that forges its address (this
leaves one waiting card, §8, dropped after 30 days):

```sh
curl -sS https://telemetry.example.org/v1/pulse \
  -H 'Authorization: Bearer address-check-of-the-tunnel' -H 'X-Prro-Admission: 1' -H 'X-Real-IP: 203.0.113.7' \
  --json '{"schema_version":1,"install_id":"address-check","seq":1,"sent_at":"2026-01-01T00:00:00Z","version":"0","uptime_s":0,"registers_total":0,"registers_stopped":0,"consent_level":1}'
sudo -u prro-collector prro-collector installation list --config /etc/prro-collector/collector.toml
```

The answer is `{"admission":"waiting"}`, and `from` of the card `address-check` must be your own
public address. `203.0.113.7` — the forged header is still believed, the key is not in effect;
`?` — `CF-Connecting-IP` does not reach the collector.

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
- `0006_report_freshness` — on `installations`: `latest_report_at` (when the newest report by
  seq arrived: a register or companion older than it was not in that report and is shown «не в
  останньому звіті (востаннє …)»; NULL until the next report — until then every stored row
  counts as current) and `reports_stalled_since` (the "reports stalled" episode of the
  monitor). Additive.
- `0007_alerts_expired` — `alerts_log` rebuilt (every row kept) with the states `pending`,
  `sent`, `expired`. The rows the old rule had flipped to `unsent` while Telegram was not
  configured become `pending` again: at the first round with a token, the ones older than 24 h
  are marked `expired` and counted in ONE message, the younger ones are sent.
- `0008_register_key` — `registers` rebuilt (rows copied) under the key `register_key`: the
  fiscal number, or `#<ordinal>` for a gateway that sent none. An ordinal shifts when a register
  is removed on the gateway; by ordinal, the next register took over the removed one's row. Two
  old rows of one installation with the same fiscal number (a register whose ordinal had
  shifted) become one — the newest is kept. Problem occurrences and codes still name a
  register by the ordinal reported at the time.
- `0009_docs_by_register` — `daily_docs` rebuilt (every row kept) with `register_key`: a
  gateway with the new reporting counts the documents that reached a FINAL state in the period,
  per register, each once; they are kept under the register's key and shown on the PC's page
  («Каси за день»). Every row from before, and every row of an older gateway, is the PC's own
  (`register_key = ''`); the overview's day block sums both. `registers.not_final_documents`:
  the register's documents not in a final state at its report (NULL from an older gateway).
- `0010_offline_codes_by_register` — `daily_offline_codes`: per register and shops' day, the
  offline codes the tax service gave that were stored (`received`), those it gave again that
  the register already held (`deduped`) and those a document used (`spent`), summed over the
  day's reports; shown in «Каси за день». Additive; empty until a gateway sends them.
- `0011_report_numbers_back` — `installations.last_report_period_to` (the end of the newest
  accepted report's period; filled at the migration from that report's raw body where it is
  still kept, else NULL until the next report) and `report_seq_resets`. A gateway's report
  number lives in its database, so a restore of that database (an hourly backup, the
  self-update's rollback) takes the number back; such reports used to be dropped as repeats,
  silently, from then on. Now a report numbered not above the last accepted one whose period
  ends LATER is accepted, the numbering starts again from it, the PC's timeline shows «номери
  звітів пішли назад (з N на M)» and ONE alert is raised (`report_numbers_back`). A true
  repeat (the same number, a period that is not later) is still dropped. An installation
  whose last period end is not known (NULL) is treated as before until its next accepted
  report.
- `0012_offline_sessions` — `offline_sessions`: one row per (installation, register, offline
  session) with the moments of its stages — opened, link lost, link detected, backlog delivery
  started and finished, back online, ended — the documents by type and state, how many times the
  delivery was interrupted, whether a document was held. Each report completes the row; a moment
  a report does not carry never erases a known one, and a late report only fills in what is not
  known. NULL — not known. Shown on the PC's page («Офлайн-сесії»), exported whole, kept for
  `[retention] events_days` after its last report. Additive; empty until a gateway sends them.
- `0013_report_pace` — `report_pace`: the more frequent reports asked of an installation (every
  N seconds, until when); on `installations`: `pace_every_s` / `pace_left_s`, the pace its newest
  report says it was made under (NULL from an older gateway). Additive.
- `0014_update_channel` — `channel_wishes`: the update channel wished for an installation, how many
  reports have come since, when one showed it; on `installations`: `updates_json`, what the newest
  report says of the gateway's updates (NULL from an older gateway). Additive.
- `0015_offline_wishes` — `offline_wishes`: the last wish for each register to go offline for a term
  or to end that term, and what the gateway said of it; on `offline_sessions`: `held_by` /
  `held_until`, the register's hold as the newest report says it. Additive.
- `0016_register_settings` — on `registers`: `settings_json` (how the register is set up) and
  `cashiers` (how many with a key), as the newest report says; NULL from an older gateway. Additive.
- `0017_admission` — `installations.admitted_by` (`key` for every row from before),
  `admission_cards`, `expected_clients` (§8), and two reserved rows of `enrollment_keys` that
  the installations admitted without a key hang on: they are no keys, `revoke-key` refuses
  them, and the next issued key's id is higher by two. Additive. **The way back** is the backup
  made above: with it goes what was received since — reports, cards, list entries,
  admissions — and an installation admitted in between gets 401 from the older binary until it has a
  key. An older binary also refuses settings it does not know: take `client_ip_header`,
  `[admission]` and `[retention] waiting_days` out of the config (keep a copy of the old one).

What the first start after 0006–0008 shows on the existing data: every daily row stays under
the day it was stored with (the UTC day — there is no data migration; from now on new rows go
to the shops' day, `[alerts] time_zone`), so the overview's "today / yesterday" of the upgrade
day may mix a UTC-dated morning with local-dated rows; the companions' rows stored before keep
their UTC day too. A register whose gateway never opened a shift on it is shown "never used"
from its next report on (the stored health is replaced then). A PC whose last report is older
than `reports_stalled_after_minutes` shows its health «станом на …» at once.

What a gateway with the new reporting changes once it is installed on a PC:

- **Log warnings get new fingerprints, once.** A problem raised by a log line in a dependency
  (`LOG_WARN` / `LOG_ERROR` at `…/index.crates.io-<hash>/sqlx-core-0.8.6/src/logger.rs:125`)
  is now named `sqlx-core/src/logger.rs:125` — no registry directory, no version — so the next
  toolchain or dependency bump no longer raises every such problem anew. The price is paid once:
  after the upgrade each of these problems appears ONE more time under its new fingerprint (a
  new row on «Проблеми», a new log warning in the morning report); the old rows simply stop
  growing. Our own locations (`prro/src/…`) are unchanged. There is no migration for it.
- **The backup is no slow statement.** The hourly `VACUUM INTO` (and the snapshot's check) run
  on a connection of their own without sqlx's statement log: the `sqlx-core/src/logger.rs`
  warning that was the largest count on every PC stops growing. A slow statement anywhere else
  still warns.
- **«Cashier roles: no answer from the tax service»** is class ENVIRONMENT, not OUR_DEFECT.
- **A report this collector refuses no longer blocks the PC's queue.** The gateway sets a
  report aside after three answers 4xx other than 408 / 429 (it keeps the newest 20 in
  `refused/` inside its queue folder, never sends them again) and goes on with the next; a 5xx,
  408, 429 or no answer keeps the report waiting as before. Its count is in the next report
  (`process.telemetry_set_aside`) and shown on the PC's row of the overview («відкладено
  звітів: N»). The collector writes every refused report to its log — `report refused` with
  the status, the reason, the report's `seq`, the install id's first 8 characters and, for a
  body that is JSON but not a report this collector reads, the reader's own words (which field,
  where): `journalctl -u prro-collector | grep 'report refused'`.
- **The WebCheck mirror's counters survive its restarts.** A mirror with this change keeps its
  counters in its state folder and its heartbeat says `"counters_since": "install"`; the
  gateway forwards the field as it is. For such a companion a day's figure is its last sample of
  the day less its last sample before the day, ACROSS its runs (a restart mid-day loses
  nothing; what it did after its last sample before the PC was switched off comes with the next
  start's first sample, on that day); a figure lower than the one before means its counters
  were reset — counted from zero, and the comparison says «лічильники скинуто». Companions
  without the field keep the per-run rule. **Order of the upgrade: this collector first, then
  the gateway, then the mirror** — an older collector or gateway reads a mirror's counters since
  installation run by run and would count all of them again at every restart of the mirror.
  The first heartbeat after the new mirror's first start counts from zero (no counters file
  yet), so the upgrade itself counts nothing twice.

## 6. Daily reports and names

Besides the alerts, two reports go to the same chat (`[alerts]`): the morning one at
`digest_hour` (default 9; the key of the former daily digest, so the upgrade day's morning is not
sent twice) and the evening one at `evening_report_hour` (default 21), each once a day, each
switched off with `morning_report = false` / `evening_report = false`. Quiet hours do not hold
them back (quiet hours only keep the silence alert from being raised). A report longer than one
Telegram message goes in numbered parts, each a message of its own. At the first monitor tick in
the hour after 00:00 (`time_zone`) the collector records which registers had a shift open by
their last report — as unknown when that report no longer tells the state: the PC is silent, or
on air with a report older than `reports_stalled_after_minutes`, or it stopped normally that
long after its last report; registers missing from the newest report are left out. The morning
report and the installation page show it.

A PC is named everywhere by its label (below), else by the host name its gateway sends (level 2
only), else by the first 8 characters of its id.

```sh
prro-collector set-label --config /etc/prro-collector/collector.toml --install-id <id> --label "Кава-ПК 1"
prro-collector set-label --config … --install-id <id> --clear
prro-collector set-chain --config … --tax-number 12345678 --name "Кавова мережа"
prro-collector set-chain --config … --tax-number 12345678 --clear
```

**More frequent reports for a while** (`<id>` is the full id; the PC's page has the same form):

```sh
prro-collector set-pace   --config … --install-id <id> --every 30 --for 2h
prro-collector set-pace   --config … --all --every 60 --for 30m     # every installation known now
prro-collector clear-pace --config … --install-id <id>              # or --all
```

The wish goes with every answer to that PC — to its reports and to its pulses — with the seconds
left, so the PC takes it up within its pulse period (5 minutes by default) and ends it by itself;
cancelled, it is back at its own interval after the next answer. A gateway takes no less than 30 s
and no more than 24 h at a time, and one older than this ignores it: «За останнім звітом» on the
PC's page says which interval its newest report was made under. The cost: at 30 s a PC sends 2 880
reports a day instead of 96 — by the figures of section 4 about 9 MB of traffic and 7.5 MB of
database a day per PC, the raw reports kept `[retention] raw_reports_days` or until `db_max_bytes`
evicts the oldest ones of ALL the PCs.

Another update channel (or on the PC's page, «Оновлення шлюзу»):

```sh
prro-collector set-channel   --config … --install-id <id> --channel pilot
prro-collector set-channel   --config … --all --channel pilot         # every installation known now
prro-collector clear-channel --config … --install-id <id>             # or --all: while it waits
```

Publish the release to the channel FIRST, then wish it: the gateway fetches and verifies the
channel's manifest before it switches, and refuses a channel that has none. The wish is named in
every answer until a report shows the channel, and never again after: whoever changes the channel on
the PC later is not overruled. The page: «Канал: demo → pilot (очікує)»; «не виконано» with the
gateway's reason, or without one after three reports that show another channel (an older gateway
ignores the wish). A refused wish goes on being named, and the gateway tries it again at its check
interval, until `clear-channel`. The switch changes where releases come from and nothing else:
updates off, and "only by the button", stand; the program is never downgraded — a PC moved to a
channel with an older release waits there for a newer one. To move a PC back, wish its old channel.

**A register offline by command**, when the tax service answers, but wrongly (or on the PC's page,
«Офлайн за командою»):

```sh
prro-collector force-offline --config … --register <fiscal number> --for 2h   # one register
prro-collector force-offline --config … --install-id <id>                     # every register of a PC
prro-collector force-offline --config … --all --for 30m       # every register; asks for a word
prro-collector return-online --config … --register <fiscal number>            # or as above
```

The term (2 hours when none is given, no longest one) runs from the command, not from when the PC
hears of it: that is with its next pulse or report, up to 5 minutes later. Until it ends the
register sells offline and does not ask the tax service whether it is back; then it asks by itself,
and goes online when it is answered. `return-online` ends the term early and does no more than that.
The gateway may refuse, and says why on the page: no offline codes, the month's offline time spent,
offline off for the register, a document on its way, a term set by a person at the PC, or
`[offline] collector_may_force = false` in its config. A refused wish goes on being sent until its
term is over. The gateway ends a term by itself when its offline limits or the last offline codes
would stop the sales. An older gateway ignores the wish: «строк минув, не виконано».

## 7. The overview and the days

Every daily figure belongs to the SHOPS' day, `[alerts] time_zone` (default `Europe/Kyiv`):
a document counted at 00:30 Kyiv is the new day's, though in UTC it is still the old one. Rows
stored by a collector before this rule keep their UTC day (no data migration). The evening
report counts today so far («сьогодні до 21:00»); the morning report gives the CLOSED previous
day per PC.

The overview, top to bottom:

1. **Status strip** — PCs on air / silent / stopped normally / never pulsed; PCs whose reports
   stalled; undelivered alerts (pending, and expired in the last 7 days), linked to
   «Сповіщення».
2. **PCs** — name; pulse age; last-report age («звіти не надходять» when the pulses arrive and
   the newest report is older than `[silence] reports_stalled_after_minutes`, default 120 =
   the larger of 3 × the gateway's 15-minute report interval and 2 h; one alert when it begins,
   one line when it ends); build and target; each companion (state — the WebCheck recorder
   inside the cashier's program reads «програму каси закрито» while that program is closed, no
   fault — build, heartbeat age; «не в останньому звіті» when the newest report no longer has
   it); the PC clock; health — «станом на …» when its report is older than the same limit,
   red when the reference comparison shows a mismatch today or yesterday.
3. **Today and yesterday** per PC — documents by type in a final state (ACK, REJECTED,
   CANCELLED, ABORTED), how many not, refusals and the tax service's error codes by code.
4. **Comparison with the reference program** — per PC, today and yesterday: matched, diverged
   (with the codes), not mirrored (with the codes), shifts equal / differ / not compared, the
   recorder's forwarded calls, the companions' trouble counters above zero. A day's figure is
   the sum over the companion's runs of (its last figures that day − its last figures of an
   earlier day, or − 0 when the run was not seen before). `diverged` or `shifts_differ` above
   zero makes the PC red and raises ONE alert per (PC, day, counter).
5. **Registers needing attention** — yellow and red registers (a register that has worked
   without a key end date or with an unknown state is yellow «немає даних»); registers missing
   from their PC's newest report; one line for the registers that never worked (not green, not
   counted); a fiscal number reported by two installations, in red.
6. **Problems needing action** — new or regressed problems that are not log warnings, with the
   PC names and register ordinals; log warnings as one line with a count (a new log warning
   raises no alert of its own — the morning report lists it); crashes of the last 24 hours.

«Сповіщення» (`/alerts`): every alert, newest first, with its delivery state (очікує /
надіслано / прострочено), and the stored morning and evening reports. Without `[telegram]`
alerts wait there; once a token is set, the ones younger than 24 h are sent and the older ones
are marked expired, reported in one message.

## 8. Admission of new installations

A gateway that has no enrollment key and says it understands admission (from the version with
this change on) is not turned away: the collector binds its secret on first use, keeps ONE small card
of it and answers `waiting`. The card holds the install id, version and platform, the registers'
fiscal numbers, the businesses' tax numbers and names, the address it came from, when it was seen first and
last and how often it asked. Nothing else of what it sent is stored. A waiting gateway keeps its
reports and sends only its pulse and, once per report interval, that card (`POST /v1/reports` with the
header `X-Prro-Admission: card`); a card send with anything else in it is refused with 400. An older
gateway without a key gets 401 as before.

The wishes of section 6 are for admitted installations: the commands and pages do not know a
waiting or refused one, its answer carries none, and a gateway takes none from such an answer.

It is let in by one of three:

- **The list of clients** — a waiting or brand-new installation whose card (or report) shows a register of a
  listed business is admitted in that same request, and the entry's count goes down by one.

  ```sh
  prro-collector client add    --config … --tax-number 12345678 --label "Кава" --count 2 --until 2027-01-31
  prro-collector client list   --config …
  prro-collector client remove --config … --tax-number 12345678
  ```

  `--count` defaults to 1; without `--until` there is no last day. `add` for a business already on
  the list sets the entry anew, its count included. When the count is spent the next PC waits.
- **By hand**, on the page «Допуск» or:

  ```sh
  prro-collector installation list   --config …
  prro-collector installation admit  --config … <install id or its beginning>
  prro-collector installation refuse --config … <install id or its beginning>
  ```

- **An enrollment key** (§1), as before.

The client's own words to the support service are the install id: the gateway's page «Шлюз» and
`prro admin telemetry` show it with «Очікує підтвердження службою підтримки». An admitted gateway learns
it with its next pulse (5 minutes by default) and then sends all it has queued, oldest first.

**The tax number is what the installation says of itself.** Nobody checks it: whoever knows a
listed client's number may take its place in the list. So keep the counts exact, use `--until`,
and look at «Допущено» on the PC's page.

**Refused** is for good: the installation gets 403, empties its queue and stops sending. Neither the
list nor a person can admit it afterwards; only an enrollment key put into its `prro.toml` can (so a
mistaken refusal is undone by issuing a key). To cut off an installation already admitted without
a key: take the client off the list, `delete-installation`, and refuse its card when it comes back.

What holds back a flood of strangers (`[admission]`):

- `new_per_hour` (60) — new cards from all callers together. **This is the real protection.**
- `new_per_address_per_hour` (10) — the weaker one: a caller may have many addresses, and the
  address is only as good as the header it comes from (§3a).
- `max_waiting` (500) — a stranger beyond it gets 429 and leaves no row; a listed client is still
  admitted, since it needs no waiting place. Refused cards are counted apart.
- `max_registers` (32) — a report with more is refused; longer texts are cut.
- `[retention] waiting_days` (30) — a waiting card not seen for that long is dropped. Refused
  ones stay.
