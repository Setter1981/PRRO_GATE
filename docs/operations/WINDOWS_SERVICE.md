# The gateway as a Windows service

On a register PC the gateway must run without anybody logged on and without a console window
that somebody can close, and it must be stopped gracefully — by an administrator or by the
machine going down — not killed. That is what the service is for. In a console (a rehearsal,
a diagnosis) `prro serve` stays as it was.

## Install

From an **administrator's** command prompt:

```
prro.exe service install --config C:\prro\prro.toml
sc start PrroGateway
```

- The service is named `PrroGateway`; a second gateway on the same PC needs its own name
  (`--name PrroGateway2`) and its own config and databases.
- It starts with Windows (automatic start) and runs under the system account.
- It serves exactly as `prro serve --config C:\prro\prro.toml` run **from the config's
  folder**: relative paths in the config (`var\prro.sqlite3`) mean the same thing.
- `install` registers the service; it does not start it. `sc start`, `net start`, or the
  Services list start it.
- The program is registered at the path it was run from. Do not move `prro.exe` afterwards;
  to move it, uninstall, move, install again.

Before the first start, do what `prro serve` needs anyway: `prro migrate`, `prro doctor`,
the registers and their operators (`prro admin add-fn`, `add-operator`).

## The log

A service has no console. Everything `prro serve` would print goes to

```
<the config's folder>\logs\prro-service-YYYY-MM-DD.log
```

one file per day (UTC, as the timestamps inside), the last 30 days kept. Files in that folder
that are not named exactly like that are never touched.

## Stop, start, state

```
sc stop PrroGateway        (or: net stop PrroGateway, or the Services list)
sc start PrroGateway
sc query PrroGateway
```

A stop is the same graceful stop as Ctrl+C in a console: the gateway finishes what it is
doing within its grace window (`[supervisor] shutdown_grace_seconds`) and releases the
database. The same happens when Windows shuts down or restarts (the service asks for the
"pre-shutdown" notification, which leaves a service time to finish).

`GET /v1/status/<register>` answers while the service runs, as with `prro serve`.

## When it does not stay up

| what happened | what the service manager does | where to look |
|---|---|---|
| the process crashed or was killed | starts it again: after 1 minute the first two times, after 5 minutes after that (counted over a day) | the log; the Windows event log (Service Control Manager) |
| the gateway refused to boot (a config it cannot read, a database it cannot open, a test register on a production address …) | **nothing** — it stays stopped with a non-zero exit code; starting it again would not help | the last lines of the log: `boot failed: …` |
| another copy holds the database (`prro serve` in a console, an `admin` command) | as above | the log; close the other copy |

The gateway's own recovery at start is the same as for `prro serve`: a document that was on
the wire when the process died is not sent again.

`prro admin …` commands need the database to themselves: stop the service first, start it
after.

## Uninstall

From an administrator's command prompt:

```
prro.exe service uninstall
```

It stops the service gracefully (waiting up to `--wait-seconds`, 90 by default) and takes it
off the list of services. If the service does not stop in time it is **left as it is** —
nothing is killed; look at the log and try again. The databases, the config and the logs are
not touched.

## What is checked, and where

- The Windows smoke in CI (`scripts/windows/gateway-smoke.ps1`, a Windows runner with
  administrator rights) runs the real thing on a real service manager: install, a second
  install refused, automatic start registered, start, `GET /v1/status`, stop → exit code 0
  and the database free, a config that cannot boot → stopped with an error and `boot failed`
  in the log, uninstall of a running service, the databases still there.
- On Linux: the name, the layout, the stop signal and the log file
  (`rust/prro/tests/windows_service.rs`), and the serving entry point the service shares with
  `prro serve` — up, answering, graceful stop, up again after a killed process
  (`rust/prro/tests/serve_binary_lifecycle.rs`).

## Not there yet

- An installer (a setup program that puts the files in place and calls the commands above).
- Upgrade in place (today: stop, replace `prro.exe`, start).
- Running under an account other than the system account.
