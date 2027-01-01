# Print service

`print-service` is a small program that runs on the same computer as the programs that print (or,
since version 2, on the one the printer is connected to). It puts ready-made print jobs on paper. A program (any program, in any language) sends it a job
made of plain print elements — lines of text, a name with a price, a dividing line, a QR code,
paper feed, cut, cash drawer — and names the printer or describes it. The service lays the job out
for that printer, refuses at once what the printer cannot print, and sends the printer's own
commands to it.

There are two versions of the way to call it, side by side. In **version 1** (`/v1/…`) a printer is
an entry of the settings file and a request names it. In **version 2** (`/v2/…`) every request
describes the printer whole — how to reach it and what it can do — and the service **needs no
settings file**: see **Version 2** below.

It is a general product: it knows nothing about receipts, registers or taxes. The JSON it speaks
is described for programmers in the `print-contract` crate (`rust/print-contract/src/lib.rs`,
version 2 in `v2.rs` beside it); this page is for the person who installs and sets it up.

**This version (P3)** prints to network printers that take ESC/POS commands over TCP (almost
every receipt printer with a network socket, usually port 9100), to printers of the Windows
print system in two ways — the service's own ESC/POS commands through the printer's Windows
print queue as they are (`windows_raw`), or the service draws the page on the printer's Windows
driver (`windows_driver`: any printer that has a Windows driver, whatever its command language)
— and can write each job into a folder instead (for tests).

One program, one set of settings, one way to call it: only the **method** of a printer differs,
and the methods differ by operating system. A method this build does not have is refused at
start, naming it (`windows_raw` and `windows_driver` work only on Windows).

## How it works

- **One service, many printers.** A printer is a named entry of the settings (`front`,
  `kitchen`, …) that a request names (version 1), or is described in the request (version 2).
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
- **No double prints on a network retry.** A request may carry a `job_id`. The same job sent again
  with the same `job_id` to the same printer is not printed again while the service remembers it: the
  last 200 jobs of a printer of the settings; for the printers that requests describe, the last 2000
  ids of them all together, also after such a printer was dropped as idle.
  - Version 1: a repeat is judged by the id alone; a deliberate reprint needs a new id.
  - Version 2: a repeat is judged by the id and by what is to be printed. The same id with something
    else is another job and is printed, and the answer says `"job_id_reused": true` (the calling
    program gives two jobs one id, which is its mistake); a deliberate reprint needs a new id.

  Both versions share the remembered ids; the version of the later request decides.
- **No retries.** A job the printer refused is reported `failed` and not sent again by the
  service; to print again, the program sends a new request.
  - A job broken in the middle on a serial or USB printer is `failed`, `device_write`, and the text says
    that "a part of it may be on paper". Whether to print it again is the calling program's decision, and
    it does so with a new `job_id`: the old one only gets the same answer again.
- **Memory only.** The queues and the remembered job ids are kept in memory. **A restart drops
  the jobs that were still queued** and forgets the job ids.

## Running it

```
print-service serve
print-service serve --listen 192.0.2.5:9120
print-service serve --config /etc/print-service/settings.toml
print-service --config /etc/print-service/settings.toml
```

**Without a settings file** there are the defaults and no named printer: only printers described in
the request (version 2) can be printed to, and the log says so in one line at the start — also when
a settings file has no `[[printer]]` (a request that names a printer is then refused
`unknown_printer`). `--listen` is the address to listen on instead of the settings' `listen`. The
last form is the same as the one above it.

**An address beyond this computer** (`0.0.0.0`, a network card's address), in `--listen` or in the
settings, lets programs of other computers print. The service asks nobody who they are: any program
that can reach the port can print. The log warns about it in one line at the start; who can reach
the port is the firewall's business.

**Web pages are refused** unless the owner allows them, in either version. Otherwise any page a
person opens could print, or open the cash drawer, through that person's computer. A request a
browser sends for a page is known by its `Origin` header (programs send none); it is refused
`browser_request` (HTTP 403) before anything else of it is read. An old browser sends a page's form
without that header, so the `Content-Type` of a form (`application/x-www-form-urlencoded`,
`multipart/form-data`, `text/plain`) is refused the same way: **a program that calls version 1 with
`curl -d` or PowerShell must say `application/json`** (`-H 'Content-Type: application/json'`,
`-ContentType 'application/json'`), as version 2 asks of everybody. An address of the service typed
into the browser itself, `http://127.0.0.1:9120/v2/about`, shows the answer. One thing is left open:
a hostile page whose own host name is made to point at this computer (DNS rebinding) could read what
the GET routes show, such as the printers' names and the service's version, but it cannot print or
open the drawer.

**A trading program that runs in a browser** is allowed by the origin of its pages — what the
browser's address line shows up to the first `/` after the host:

```toml
allowed_origins = ["https://till.example.com", "http://192.0.2.7:8080"]
```

or, without a settings file, by the flag, once for each origin (with both, the flag's are added to
the file's; `session` and `service install` take it too):

```
print-service serve --allow-origin https://till.example.com
```

- The whole origin counts: the scheme, the host and the port. `https://till.example.com` does not
  allow `http://till.example.com`, port 8443 of the same host, or another name under
  `example.com`; there are no patterns. The case of the letters does not matter, and the usual port
  (443, 80) may be left out. An entry that is no origin (a path or a `/` at its end, no scheme) stops
  the start with a message that names it.
- The refusal's text names the origin that was refused: copy it from there (the browser's console,
  its network page, shows the 403).
- `["*"]`, alone, allows **every** page in the world that a person here opens. The log warns about it
  at every start.
- **A page opened from a file** (`file:///…`, a program that shows its pages from its own folder) has
  the origin `null`, and so has every other such page: it cannot be named in the list, only `*` lets
  it in. Such a front end must be served from an address, `http://127.0.0.1:…` will do, and that
  address allowed.
- `browser_origins` of `GET /v2/about` is how many are allowed: 0 — this service takes no page.
- A page loaded by `https://` can call the service of its own computer, `http://127.0.0.1:9120` or
  `http://localhost:9120`. It **cannot** call a service on **another** computer by `http://`: the
  browser itself blocks that ("mixed content"), whatever is allowed here. Each computer with a
  browser then needs its own print service (which may print to a network printer), or the page itself
  must come by `http://`. Some browsers also ask the person whether the page may reach devices of the
  local network.

It serves until Ctrl-C (or SIGTERM on Linux). On the stop it accepts nothing new, gives each
printer up to `stop_grace_ms` to finish the job it is printing, drops what is still queued, and
exits. The log goes to the standard error output, or to a file (`log_file`, below): one line per
job (printer, job id, outcome, bytes, milliseconds; for a Windows printer also the Windows
queue's job number — never the job's text).

A call into Windows that never returns (a print spooler that hangs) cannot be cancelled: it
keeps one thread until Windows returns. The exit does not wait for such a call longer than a
second.

A wrong settings file stops the start with a message that names the entry, for example:

```
Error: the settings are refused

Caused by:
    printer #2 ("kitchen"): unknown method "usb" (known: escpos_tcp, file, windows_raw, windows_driver)
```

**A key this version does not know** does not stop the start: the file may have been written for a
newer version. The key is ignored, the log warns about it in one line at the start —
`settings: this version does not know the key "printer #2 (\"kitchen\"): colour" and ignores it` —
and `GET /v2/about` lists it in `ignored_settings`. Look there when a setting seems to do nothing:
the key may be written wrong. **A key with one letter wrong** (one missing, one too many, another
one, two neighbours swapped) stops the start and names the one that was meant, because the default
would otherwise stay in force and nobody would know:
`settings: allow_descibed_printer: did you mean allow_described_printer?` A key it does know, with a
value that is no good, refuses the start too.

### As a Windows service

It then runs without a window and without anybody signed in, and starts with Windows. From an
administrator's command prompt:

```
print-service service install
print-service service install --listen 0.0.0.0:9120
print-service service install --config C:\ProgramData\print-service\settings.toml
sc start PrroPrintService
print-service service uninstall
```

(one of the three `install` lines).

- **The settings file** is not needed: without `--config` there are the defaults, and every printer
  is described in the request (version 2).
- **`--listen`, `--allow-origin`, `--no-raw`** mean what they mean for `serve`: what `install` is
  given is written into the service's own command line and beats the file (origins are added to the
  file's). To change them: `uninstall`, then `install` with others.
- **The address.** For programs of other computers (a terminal server that prints on a workstation's
  printer) take `0.0.0.0:9120`, every address of this computer, not the address of one network card:
  Windows may start the service before the network is up, the card then has no address yet, the start
  fails, and the service stays stopped. An address that is none (`localhost:9120`, no port) is
  refused at `install`, and at the start with the reason in the log; the usual address is never
  taken instead. `listen` of `GET /v2/about` is the address in force. **Windows Firewall** lets other
  computers in only by a rule: the program adds none, the kit's script does (below).
- **`install`** checks the settings first (refused settings are not registered), then registers
  the service `PrroPrintService` — `--name <name>` gives another name (letters, digits, `-`, `_`,
  `.`; then `uninstall` needs the same `--name`). It does not start it. The service runs as
  `LocalSystem`, starts with Windows, and Windows starts it again after a crash: after 1 minute,
  1 minute, then 5 minutes, counted afresh after a day. The program must stay where it is: the
  service runs that very file.
- **`uninstall`** stops the service and removes it. It waits for the stop up to 90 seconds
  (`--wait-seconds`); a service that has not stopped by then is left as it is — it is never
  killed. The settings and the log stay.
- **Changed settings** are read at the next start: `sc stop PrroPrintService`, then `sc start`.
- **Relative paths** in the settings (`dir`, `log_file`, `fonts_dir`) start from the settings file's folder.
- **The log** is `logs\print-service.log` beside the settings (without a settings file: beside the
  program), or `log_file`.
- **A start that fails** — refused settings, the address taken by another program, a log file
  that cannot be written — is reported to Windows at once ("service-specific error 1"), and the
  last lines of the log say why. Such a service stays stopped until somebody starts it. (When
  the settings name a `log_file` that cannot be written, the reason is in
  `logs\print-service.log`.)
- **The stop** (also when the computer shuts down) is the same as Ctrl-C in a console. Windows is
  told it may take `stop_grace_ms` + `max_wait_ms` and a few seconds more. At a shutdown Windows
  may give a service less than that (10 seconds by default on newer versions).

`service run` is what Windows starts; in a console use `print-service serve`. The third way to
run it, in each person's session, is **On a terminal server** below.

**Which build it is**: `print-service --version` says `print-service 0.1.0+16706dfe
(x86_64-pc-windows-msvc)` — the version, the commit it was built from (`.dirty`: from changed files;
`unknown`: not from a checkout), the platform; `build` and `target` of `GET /v2/about` say the same
of the service that is running.

The parallel-run kit (`windows/setup`) does this with two files. The kit does not turn it on by
itself.

- `print-service-on.cmd` puts a settings file in place if there is none (no printer in it, nothing has
  to be filled in), installs and starts the service, and asks it for `GET /v2/about`. Run again, it
  starts the service again with the settings as they are now; jobs still queued at that moment are
  lost (see the stop: only the job in hand is finished).
- When the address in force is not loopback, it adds **one** rule to Windows Firewall,
  `PrroPrintService`: inbound TCP on the service's port, for the kit's `print-service.exe` only, on
  networks Windows calls private or domain, not public. It opens the port **to every computer of those
  networks**; the service has no password. Every run removes the rule first and adds it anew, so there
  is one, with the port of now; with loopback it stays removed. Windows often calls a shop's network
  public: the script then says that other computers will not reach the service and shows the two ways
  out — make the network private (one command), or `print-service-on.cmd -PublicNetworks`, a rule for
  public networks too, until the next run without the switch.
- `print-service-off.cmd` removes the service and the rule. The settings and the log stay.

**What a service sees.** `LocalSystem` is not the person at the computer:

- It sees the computer's **local** printers only. A printer the person connected for themselves
  (`\\server\printer`, a per-user network connection) is not visible to it. Add such a printer
  as a local printer of the computer (for example a local printer on a Standard TCP/IP port).
- The person's default printer is not its default printer. That is why the service refuses a
  printer that says `printer = "@default"`, at `install` and at its start. (A `windows_raw` or
  `windows_driver` printer without `printer = "…"` is refused in every form.) A version 2 request
  that describes `"@default"` is refused there too (`bad_printer`): use the session mode or name the
  printer.
- It does not see a printer redirected into a person's session of a terminal server: see
  **On a terminal server** below.

**Checking a printer under the service** — with the service running (what a console program can
print on proves nothing about the service), in PowerShell:

```powershell
# What the service itself sees; the name goes into `printer = "…"` as it is here.
(Invoke-RestMethod http://127.0.0.1:9120/v1/system/printers).printers
# The test sheet on a network printer, no settings needed: "printed", and look at the paper.
Invoke-RestMethod -Method Post -ContentType 'application/json' -Uri http://127.0.0.1:9120/v2/test -Body '{"schema_version":2,"wait_ms":5000,"printer":{"connection":{"kind":"tcp","address":"192.0.2.10:9100"},"profile":{"base":"80mm","code_page":"cp1251"}}}'
# The same on a printer of Windows, by its name. A name with letters that are not Latin: say
# 'application/json; charset=utf-8', or PowerShell 5.1 spoils it.
Invoke-RestMethod -Method Post -ContentType 'application/json' -Uri http://127.0.0.1:9120/v2/test -Body '{"schema_version":2,"wait_ms":5000,"printer":{"connection":{"kind":"windows_driver","printer":"POS-80"},"profile":{"base":"80mm"}}}'
# The same on a USB printer, with no Windows driver and no print queue; the two numbers are in the list.
(Invoke-RestMethod http://127.0.0.1:9120/v2/system/usb).printers
Invoke-RestMethod -Method Post -ContentType 'application/json' -Uri http://127.0.0.1:9120/v2/test -Body '{"schema_version":2,"wait_ms":5000,"printer":{"connection":{"kind":"usb","vendor_id":1208,"product_id":514},"profile":{"base":"80mm","code_page":"cp1251"}}}'
# The test sheet on the printer `front` of the settings.
Invoke-RestMethod -Method Post -ContentType 'application/json' http://127.0.0.1:9120/v1/printers/front/test
```

## On a terminal server

On a terminal server many people work in Windows sessions of one computer, and a cashier's receipt
printer, standing at the workplace, is **redirected** into the cashier's session. It exists only
there: a Windows service does not see it, another cashier does not see it, and its name changes
at every logon ("… (redirected 7)"). For it the program runs **in each session**, with a printer
that says `printer = "@default"`.

### Which way to run it

| way | sees | use it for |
|---|---|---|
| `print-service serve` (a console) | what the person at the console sees | trying settings out |
| `print-service service …` (a Windows service) | the computer's own printers, network addresses | a network printer; a printer of the computer itself — one service for everybody, also on a terminal server |
| `print-service session --config F --base-port P` (one in every session) | also what is redirected into this session | a printer redirected into a session, with `printer = "@default"` |

The service and the session form may work side by side, on different ports — with **different
settings files** when one of the printers is `@default`: the service does not start with such an
entry. A session's settings may also name network printers, but then every session has its own
queue for them.

### The session form

```
print-service session --config C:\ProgramData\print-service\settings.toml --base-port 9200
print-service session --base-port 9200
```

- **Without `--config`** no settings file is needed: the caller describes the session's printer in
  every request (version 2, `"printer": "@default"`), and `GET /v2/about` tells it the number of
  the session it reached.
- **The port** is the base port plus the number of the Windows session the program runs in
  (`query session` shows the numbers): session 7 listens on `127.0.0.1:9207`. The settings'
  `listen` is not used, and the log says so. A number that makes no valid port (above 65535) or a
  port that is already taken ends the program, with the reason in the log.
- **No window.** Started at logon (or with Win+R) the program leaves the console Windows made for
  it, so there is no window to close by accident; it may flash for a moment. Started from a
  person's command prompt it stays in that console, and Ctrl-C stops it.
- **The log** is one file per session, because the settings are one file for all of them.
  Without `log_file`: `%LOCALAPPDATA%\print-service\logs\print-service.<session>.log`, the
  person's own folder — the one place every cashier may write to, and where session numbers,
  which another person gets the next day, do not collide. With `log_file` the session's number goes
  before the extension (`D:\logs\print.log` → `D:\logs\print.7.log`); that folder must be writable
  for every cashier. If the file cannot be written, the program still runs: it logs to the
  person's own folder and says so there.
- **Relative paths** in the settings (`dir`, `log_file`, `fonts_dir`) start from the settings file's folder.
  The cashiers need to read the settings, and to write where `dir` points.
- **The end.** It runs until the session ends. Windows ends it at logoff without a notice: a job
  the Windows queue already has stays there, a job still waiting in the program is lost. A
  disconnected session goes on, and so does its program. To stop it by hand: Task Manager,
  `print-service.exe` of that session.
- **Changed settings** are read at the next logon (or after stopping it by hand and starting it
  again).

### `printer = "@default"`

The default printer of the account the program runs under, in that session. Windows is asked for
it **at every job, every status and every test sheet**, and the answer is not kept: a printer that
came back under another name after a new logon, or that the person made the default one a minute
ago, is used at once. A job already handed over is watched in the queue it went to.

- Only for `windows_raw` and `windows_driver`, written exactly `"@default"`; the Windows service
  refuses it.
- **No default printer at that moment**: the job is `failed`, `device_connect`, and `reason_text`
  says that there is no default printer; a status says `unreachable` with the same text. The next
  job asks again.
- **Which printer it was** is in the answers: `"system_printer": "POS-80 (redirected 7)"` in
  `GET /v1/printers/{name}/status`, in `GET /v1/printers` (as of the last job or look) and in the
  answer to a job or a test sheet that waited for its end. Every other printer's answers are as
  before, without this key.
- Turn off Windows' "Let Windows manage my default printer": with it the default printer is the
  one last printed on, which may be an office printer.

**One kit for the service and its callers.** A program built before `system_printer` existed
refuses an answer with a key it does not know, so it **cannot read the answer of an `@default`
printer** — neither a job's answer nor a status, and not the list `GET /v1/printers` when one of
its printers is `@default`. The job may have been printed all the same. Update the print service
and the programs that call it on one computer together, from one kit. Answers of ordinary printers
are byte for byte what they were, and an older caller reads them.

### The answering program

The program that answers 1C knows which session a call came from and picks that session's print
service itself. Start it with

```
--print-url-by-session 9200
```

— the **same number** as `--base-port`: a call of session N then goes to `127.0.0.1:9200+N`. The
printer's name it is given (`--printer-map <register>=<name>`) is the `name` of the `[[printer]]`
entry (`session` in the kit's example), not the Windows printer's.

### Starting it at every logon

The parallel-run kit (`windows/setup`) does it with `print-session-on.cmd`: it writes one value,
`PrroPrintSession`, into the registry's machine-wide list of programs Windows starts at **every**
user's logon:

```
HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run
"C:\Program Files\PrroWebCheckRig\print-service.exe" session --config "C:\ProgramData\PrroWebCheckRig\print-service\print-service.toml" --base-port 9200
```

It is plain to see and to turn off: Task Manager → Startup, `regedit`, or
`reg query HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run`. There is no scheduled task and no
extra service. The base port is 9200; another one:
`rehearsal.ps1 -Action PrintSessionOn -PrintBasePort <port>`.

- It puts the settings file in place if there is none. A caller that describes the session's printer
  itself (`"@default"`) needs nothing in it; the answering program above names a printer: uncomment
  example 4 for it. It refuses to work from a kit that is not installed under `%ProgramFiles%`: a
  program that starts for everybody must not lie where anybody can replace it.
- **Sessions already open** need a new logon, or the one command `print-session-on.cmd` prints,
  run inside that session (Win+R).
- `print-session-off.cmd` removes the value. It stops nothing: the programs already running end
  with their sessions, and it lists those sessions.
- It starts for everybody who logs on, administrators included. A person without a default printer
  gets a running program whose jobs fail with that reason, nothing worse.
- A program that ended in the middle of a session is started again only by the next logon or by
  that command (a Windows service would be restarted by Windows).

`print-session-trial.cmd` of the unpacked kit tries the session form in the current session: a
start, a second start that must be refused, the status of `@default`, a test page into a folder;
with `-RealPrinter` also a test page on the default printer. It installs nothing.

### Limits

- **Any user of the server can reach another session's port.** A loopback port belongs to the
  computer, not to the session, and the service asks nobody who they are: a program in one session
  can print on another session's printer and read its state. Give the server only to people who
  may do that.
- For the same reason a user's program can take a session's port first; that session's print
  service then ends, with the reason in its log.
- Session numbers grow with every logon until the computer restarts. Keep the ports from the base
  port up free for a few thousand numbers; a port another program listens on is one session
  without printing.
- *Not tried yet* on a terminal server: the start at logon, a redirected printer behind
  `@default`, a session opened as a single published program (RemoteApp) instead of a desktop.

## Settings

A TOML file. Everything has a default; the printers are needed only by version 1 requests, which
name them.

```toml
# Where the service listens. An address beyond this computer (0.0.0.0, a network card's address)
# lets any program that can reach the port print; the log warns about it at the start.
listen = "127.0.0.1:9120"
# The longest any request may wait, in milliseconds.
max_wait_ms = 10000
# Jobs a printer's queue holds besides the one being printed; one more is refused "queue_full".
queue_len = 50
# The bytes all the queued jobs of all printers may have together (1048576-1073741824); a job over it is
# refused "queue_bytes_full".
max_queued_bytes = 67108864
# How long a printer may take to take one job before it is reported failed.
write_timeout_ms = 5000
# The same for a font loaded into a label printer (`POST /v2/label/font`), and for nothing else.
font_write_timeout_ms = 120000
# What a batch of labels (`records` of `POST /v2/label`) has beside write_timeout_ms for every label of
# it (0-60000): a printer takes a batch no faster than it prints.
label_time_ms = 1500
# On a stop: how long the printers may take to finish the job in hand.
stop_grace_ms = 5000
# May a version 1 request describe a printer itself (address and capabilities) instead of naming
# one?
allow_inline_printer = false
# May a version 2 request describe a printer? false: only the printers named below can be printed to,
# by version 1 requests and by labels that name a [[label_printer]]; every version 2 request that
# describes a printer is refused "described_printer_off".
allow_described_printer = true
# Version 2: how long a described printer with nothing to do is kept, in seconds (10-86400). The job
# ids are remembered longer.
idle_printer_secs = 600
# Version 2: how many described printers are kept at once (1-1024). One more takes the place of the
# one that has been idle longest; it is refused "too_many_printers" only when all of them are busy.
max_described_printers = 64
# Version 2: may a request describe a folder to write jobs into? (Any program that can reach the
# port could then write files; for tests only.)
allow_file_connection = false
# Both versions: may a request describe a network printer that is this computer itself? For tests
# only: leave it false (see "Not every address", below).
allow_local_described_printers = false
# Version 2: may a program send the printer's bytes as it made them (`POST /v2/raw`)? false, or the
# flag --no-raw of every form: refused "raw_disabled".
allow_raw = true
# The web pages that may call: the origins ("https://till.example.com") of a trading program that runs
# in a browser. Empty: no page. ["*"]: any page there is (see "Running it").
allowed_origins = []
# error, warn, info, debug or trace.
log_level = "info"
# Write the log to this file instead of the console. At 10 MB it is renamed to <file>.1
# (replacing the previous one) and begun anew: never more than two files. A relative path starts
# from the current folder; as a Windows service or in a session, from the settings' folder. In a
# session its number goes before the extension.
# Left out: the console (a Windows service: logs\print-service.log beside the settings; in a
# session: print-service\logs in the person's %LOCALAPPDATA%).
#log_file = "/var/log/print-service.log"
# A folder of TrueType fonts (.ttf) for the texts of labels and the lines of receipts that the service
# draws itself, beside the four it has. A relative path starts where that of log_file does. Left out:
# only those four.
#fonts_dir = "/usr/local/share/print-service/fonts"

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

On Windows, a printer of the Windows print system, named by its **Windows printer name** (as the
Windows printer list — or `GET /v1/system/printers` below — shows it):

```toml
[[printer]]
name = "front"
method = "windows_raw"
printer = "POS-80"
base = "80mm"
code_page = "cp1251"
```

or one whose **Windows driver draws the page** (the service draws text and QR codes on it):

```toml
[[printer]]
name = "front"
method = "windows_driver"
printer = "Receipt printer"
base = "80mm"
font = "Consolas"
margin_left_mm = 2.5
```

A label printer, which requests to the routes of **Labels** (below) then call by its name:

```toml
[[label_printer]]
name = "shelf"
connection = { kind = "tcp", address = "192.0.2.12:9100" }
label_profile = { language = "tspl", dpi = 203, code_page = "cp1251" }
width_mm = 58
height_mm = 40
media = "gap"
gap_mm = 2
```

### A printer

| key | what | |
|---|---|---|
| `name` | how requests name it: letters, digits, `-`, `_`, `.` | required, unique |
| `method` | `escpos_tcp` (a network printer), `windows_raw` (a Windows printer, the service's own commands; Windows only), `windows_driver` (a Windows printer, its driver draws the page; Windows only) or `file` (a folder) | required |
| `address` | `host:port` of the printer (`escpos_tcp` only) | required for `escpos_tcp` |
| `printer` | the Windows printer's name (`windows_raw`, `windows_driver`); not empty. `"@default"`: the default printer of the account the program runs under, asked at every job (**On a terminal server**; not in a Windows service) | required for them |
| `dir` | the folder (`file` only): each job becomes one `.prn` file with exactly the printer's bytes | required for `file` |
| `base` | `58mm` or `80mm` paper | required |
| `chars_per_line` | characters on a line (16–128) | from the base |
| `code_page` | `cp866`, `cp1125` or `cp1251` (not `windows_driver`) | from the base |
| `code_page_number` | the number the printer knows that code page by (not `windows_driver`) | the page's usual number |
| `cut` | `none`, `partial` or `full` (not `windows_driver`) | from the base |
| `qr` | `native` (the printer draws QR codes) or `none` (not `windows_driver`) | `native` |
| `drawer` | a cash drawer is connected to the printer (not `windows_driver`) | `false` |
| `font` | `windows_driver` only: the font to draw with (a monospace face; up to 31 characters) | Consolas, else Lucida Console, else Courier New — the first the computer has |
| `margin_left_mm`, `margin_right_mm` | `windows_driver` only: a margin inside the printable width the driver reports, 0–10 mm (for a driver that reports more paper than the printer really prints on) | 0 |

A key of another method is refused, naming the entry (`address` with `windows_raw`, `printer`
with `escpos_tcp`, `code_page` or `cut` with `windows_driver`, `font` with `windows_raw`, …). A
`windows_raw` printer has the same capabilities as any other: the
service sends it the same ESC/POS bytes, so `code_page`, `code_page_number`, `cut`, `qr` and
`drawer` are the printer's own, as for a network printer, and the test sheet works unchanged.
For that, the Windows printer must pass the bytes on as they are: its driver is the printer
maker's ESC/POS driver or Windows' own "Generic / Text Only" — a driver that refuses data type
`RAW` (some newer class drivers) fails the job `device_connect` with the Windows error.

### A label printer

| key of `[[label_printer]]` | what | |
|---|---|---|
| `name` | as a printer's; a name that a `[[printer]]` has is refused at the start | required, unique |
| `connection` | the same table as in a request of version 2 (**The connection**, below), and `file` too, whatever `allow_file_connection` says: the folder is the owner's own choice | required |
| `label_profile` | the same table as in a request (**Labels**, below) | required |
| `width_mm`, `height_mm`, `media`, `gap_mm`, `offset_x_mm`, `offset_y_mm`, `direction`, `after_print`, `cut`, `cut_every`, `print_mode` | the stock that is in the printer: what a label has where the request does not say it. They mean and allow what the keys of a `label` do | what the request says |

All of it is checked at the start, and a wrong value stops the service with the entry and the key named.

### `windows_driver`: the driver draws the page

For a printer that has a Windows driver but does not take ESC/POS (or whose driver should do
the work): the service draws the job on the driver's page.

- **The same layout.** The job is laid out on the same character grid as for the other methods
  (same wrapping, same pairs, same rules, same test sheet items). The service asks the driver
  for its printable width and resolution and makes the character cell exactly as wide as
  `chars_per_line` characters need (the few pixels left over are split left and right, so the
  grid is centred; never clipped at the right edge, never a wide empty band), twice as high as
  it is wide — the shape of a receipt printer's own font. Every character is drawn in its own
  cell, so the columns of a receipt line up whatever the font. Bold and the double sizes work.
- **Any letter.** Text is not limited to a code page: the driver draws Ukrainian and every other
  letter. Control characters (and characters beyond U+FFFF, such as emoji) are refused, as is
  any character a code page lacks for the other methods.
- **QR codes** are drawn by the service itself (error correction M, the text's UTF-8 bytes) as
  sharp squares of whole pixels, centred; `size` means the same as for a printer that draws its
  own QR (dots of a 203 dpi head); a QR is never wider than the grid (its squares get smaller
  instead) and never split across pages. A QR too big even with the smallest squares is
  refused `bad_item`.
- **Long receipts** are never cut off: the service asks the driver for a page as long as the
  job. A driver that keeps its own page length gets the job on as many pages as it takes — no
  line is cut through, lost or printed twice — and the answer says how many (`"pages": 3`).
- **Cut and drawer** are the driver's: its own settings ("cut at the end of the document",
  "open the drawer") decide. Such items are reported in `skipped`.
- **No dialogs, ever.** Nothing that shows a window is called; a printer whose port asks for a
  file name (`FILE:`, and the `PORTPROMPT:` of "print to PDF / XPS" printers) is refused
  `device_connect` with that said. The system's default printer is never changed, and used only
  by an entry that says `printer = "@default"`.
- **The font**: `font = "…"` names it; without it the service takes Consolas, else Lucida
  Console, else Courier New (Windows has had the last two since the 1990s). The face Windows
  actually gives is shown in the printer's state and on the test sheet.
- **Margins** (`margin_left_mm`, `margin_right_mm`, 0–10 mm) are for a driver that reports a
  printable width the printer does not really print on: the grid moves in by them. There is no
  scale and no offset setting: the service measures.
- What is not known until a real printer has printed: that the driver of a given printer model
  honours the page length the service asks for (a driver that does not still prints the whole
  job, page by page), and how a driver that trims blank paper treats a `feed` at the end.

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
`cp1125` (a printer described in a version 2 request prints it with other letters instead: **A
letter the code page lacks**, below). The "usual number" is Epson's numbering; printers of other makes often number their
tables differently. Print the printer's own self-test page (usually: hold the feed button while
switching it on) — it lists its code pages and their numbers — and set `code_page_number`.
Then print the service's test sheet (below): if the Ukrainian letters on it come out wrong, the
number is wrong.

## Version 2: the printer described in the request

| route | what |
|---|---|
| `POST /v2/print` | a job |
| `POST /v2/raw` | a job in the printer's own bytes, made by the calling program: **A raw job**, below |
| `POST /v2/label` | a label on a label printer (TSPL or ZPL): **Labels**, below |
| `POST /v2/label/preview` | the commands such a printer would get, without printing |
| `POST /v2/label/font` | a TrueType font into the memory of such a printer, or out of it: **A font loaded into the printer**, below |
| `POST /v2/label/font/preview` | the commands of that, without sending them |
| `POST /v2/label/test` | a label that shows how such a printer is set up: **A test label**, below |
| `POST /v2/label/test/preview` | the commands of that, without printing |
| `POST /v2/look` | how a described printer is now |
| `POST /v2/test` | the test sheet on a described printer |
| `POST /v2/preview` | what a job would look like on paper, without printing it: **Preview**, below |
| `GET /v2/about` | what this service is: its version, `build` (the version and the commit it was built from), `target` (the platform it is built for, `x86_64-pc-windows-msvc`), whether a request may describe a printer, the connections it has, `features` (what was added to version 2 since: `serial`, `unencodable`, `qr_picture`, `barcode`, `condensed`, `beep`, `density`, `preview`, `text_scale`, `underline`, `inverse`, `table`, `image`, `logo`, `raw`, `status`, `usb`, `print_area`, `label`, `drawn_text`, and on Windows `windows_queue`), `ignored_settings` (keys of its settings file it does not know), `browser_origins` (how many origins of web pages may call), the session, the address |
| `GET /v2/printers` | the printers the settings name, those of labels too: **Every printer of the settings**, below |
| `GET /v2/system/printers?wait_ms=5000` | the printers the operating system knows |
| `GET /v2/system/serial?wait_ms=5000` | the serial ports the operating system knows |
| `GET /v2/system/usb?wait_ms=5000` | the USB printers that are connected: **A USB printer**, below |

```json
{
  "schema_version": 2,
  "printer": {
    "connection": {"kind": "tcp", "address": "192.0.2.10:9100"},
    "profile": {"base": "80mm", "code_page": "cp1251", "feed_after": 3, "cut_after": true}
  },
  "mode": "wait",
  "wait_ms": 3000,
  "job_id": "order-1042",
  "items": [{"kind": "text", "text": "Хліб"}]
}
```

`/v2/look` and `/v2/test` take the same body without `mode`, `job_id` and `items`. The items, the
modes, the waits and the answers mean what they mean in version 1 (**Routes**, below); the `job_id`
too, but for the same id with something else to print (**No double prints**, above).

**The connection** — how to reach the printer:

| `kind` | its fields | as the settings' method |
|---|---|---|
| `tcp` | `address` | `escpos_tcp` |
| `windows_raw` | `printer` (a name or `"@default"`) | `windows_raw` |
| `windows_driver` | `printer`; `font`, `margin_left_mm`, `margin_right_mm` | `windows_driver` |
| `file` | `dir` | `file`; only with `allow_file_connection = true` |
| `serial` | `port`, `baud`; `data_bits`, `parity`, `stop_bits`, `flow`, `hold`, `open_timeout_ms` | version 2 only: **A printer on a serial port**, below |
| `usb` | `vendor_id`, `product_id`; `serial`, `port_path`, `hold` | version 2 only: **A USB printer**, below |

A connection this service does not have is refused `connection_not_supported`; `GET /v2/about` lists
those it has.

**Not every address.** Whoever may print has the service send bytes of his own to the address he
describes, so some are not for a request, of either version:

- A network printer that is the service's own computer — `127.0.0.1`, `localhost`, `0.0.0.0`, any of
  the computer's own addresses, a name that resolves to one — or a link-local address (`169.254.…`,
  `fe80:…`). Programs listen there for this computer only. The address is judged after the name is
  resolved, and that very address is connected to. Nothing is sent: the job is `failed`,
  `address_not_allowed` (HTTP 502; in the mode `queue` the caller has heard `queued` first).
- A Windows printer whose name begins with `\\`, another computer's: Windows would sign in there as
  the service. Refused `bad_printer`. Add the printer to this computer's own list and give its name there.

The settings may name any of them: such a printer is printed to by its name, and by a request that
describes the same connection, written the same way.

**The profile** — what the printer is: `base` and, over it, the keys of a `[[printer]]` entry
(`chars_per_line`, `code_page`, `code_page_number`, `cut`, `qr`, `drawer`), and more:

| key | what |
|---|---|
| `qr` | besides `native` and `none`: `raster` and `bit_image`, the service draws the code (**Codes the printer does not draw**, below) |
| `qr_size` | the size (1–16) of a QR code whose item gives none |
| `dots_per_line` | how many dots the printer prints across the paper, 200–1200; 384 on 58 mm and 576 on 80 mm if absent |
| `print_area_dots` | the width of the paper in dots, 200–1200, told to the printer at the beginning of each job of items; 0: it is not told. If absent, `dots_per_line` on 58 mm and 0 on 80 mm (**A narrow tape in a wide printer**, below) |
| `barcode` | who draws a bar code: `native` (the printer, the default), `raster` (the service) or `none` (its data is printed as text) |
| `chars_per_line_condensed` | characters on a line of the printer's small font, 16–128; 42 on 58 mm and 64 on 80 mm if absent |
| `beep` | how the printer beeps: `none` (the default), `bel` (the character BEL) or `esc_b` (`ESC B`) |
| `density_command`, `density` | how dark to print, sent at the beginning of each job: `gs_paren_k` with -6 (lightest) to 8, 0 is the usual; `dc2_hash` with 0 to 255, the command's own number. Both or neither |
| `max_text_scale` | the most times the printer can enlarge its letters, 1–8; 8 if absent. A cheap printer may take only 2 |
| `image` | `picture` (the default), or `none`: images are left out |
| `stored_logo` | how the printer prints a logo kept in its own memory: `fs_p` (`FS p`), `gs_paren_l` (`GS ( L`), or `none` (the default): logos are left out |
| `feed_before`, `feed_after` | empty lines (0–255) before the job's first item and after its last one |
| `cut_after` | `true`: a cut after that; on a printer without a cutter it is in `skipped`, with the number of the job's items as its `index` |
| `unencodable` | what to do with a letter the code page lacks: `substitute` (the default), `refuse`, or `draw`: the service draws the lines that have such a letter (**The letters the service draws**, below) |
| `text` | whose letters the receipt is printed with: `printer`, its own (the default), or `service`: the service draws every line |
| `text_font`, `text_font_bold` | the font of the lines the service draws, and of the bold ones: `mono` and `mono-bold` if absent (DejaVu Sans Mono, built into the service), or the name of a file in the folder `fonts_dir` of the settings. The font must be a monospaced one |
| `status` | how the printer is asked whether it is ready: `none` (the default) or `dle_eot` (**Is the printer ready**, below) |
| `check_before_print` | `true`: a job is not sent to a printer that is known not to be ready; `false` if absent. Of a printer of Windows its queue is asked (**A printer behind a Windows queue**, below) |
| `queue_stuck_job` | a printer of Windows: what to do with a job that does not leave the Windows queue. `leave` (the default) or `cancel`: the service deletes it there (**A printer behind a Windows queue**, below). Any other printer: nothing |

The feeds and the cut are added to the job's own `feed` and `cut` items, never put instead of them. A
`windows_driver` printer takes only `base`, `chars_per_line`, `chars_per_line_condensed`,
`max_text_scale`, `image`, `feed_before`, `feed_after`, `check_before_print`, `queue_stuck_job` and
`unencodable`, but not its `draw`: the driver draws every letter as it is (`stored_logo` and `status`
too, but they do nothing there: a driver has no such memory and passes no answer of the printer back).

**A printer of 58 mm may have a cutter.** The base `58mm` takes it to have none, and a cut is skipped: for
a printer that has one, set `cut` in the profile (`"cut": "partial"`).

**A narrow tape in a wide printer.** Many printers of 80 mm take a tape of 58 mm. Such a printer still
puts a line in the middle, or at the right edge, by its own 80 mm: seen on paper, a line with the sum to
pay, at the right edge, was not on the receipt at all, while the lines the service fills with spaces
itself (a `pair`, a `rule`) were whole. So with `"base": "58mm"` each job of items tells the printer that
the paper is as wide as the service draws, `dots_per_line`: 384 dots if the profile does not say (`GS W`,
the bytes `1D 57 80 01`, right after `ESC @`), and the same lines come out in their place. The one
printer of 58 mm that was tried printed as before.

- A printer that prints something odd at the top of each receipt, or misbehaves in another way since:
  `"print_area_dots": 0`, and it is not told.
- A profile of 58 mm with its own `dots_per_line` tells the printer that number; a `print_area_dots` beside
  it wins. It does not follow `chars_per_line`: a printer that really has more than 32 of its usual
  letters (12 dots each) on 58 mm has more dots too, and the profile says so in `dots_per_line`. A printer
  wraps or cuts what is wider than what it was told.
- A `dots_per_line` below 384 on 58 mm narrows the text too: 32 usual letters take 384 dots, and a full
  line of them no longer fits in what the printer was told. Whoever lowered it only to make a QR code
  smaller gives `"print_area_dots": 384` beside it.
- With `"base": "80mm"` nothing is sent unless the profile gives the key.
- The answer of `/v2/look` has it, `capabilities.print_area_dots`: what will be sent, 0 for nothing.
- A raw job is never told it. A printer keeps what it was told until the next `ESC @`: a raw job that
  wants the whole width begins with its own.
- A printer of the settings file, and any version 1 request, has no such key and is told nothing: such a
  printer with a narrow tape is to be described in version 2 requests, or set to 58 mm by its own means.
- The same receipt with another `print_area_dots` is the same receipt: with the same `job_id` it is not
  printed again.

**What version 2 prints besides the items of version 1:**

- `"condensed": true` on a `text` or a `pair`: the printer's small font, more characters to a line
  (`chars_per_line_condensed`).
- `{"kind": "barcode", "data": "1042-77"}`: a Code 128 bar code, 1 to 48 Latin letters, digits and
  signs. `height` in dots (16–255, 80 if absent); `"text": "none"` leaves out the data under the bars.
- `"width": 4, "height": 3` on a `text`: the letters that many times as wide and as high, 1–8 each (the
  number of a ticket). Not together with `size`. More than the profile's `max_text_scale` is printed at
  that, and the answer says `"text_scale_lowered": true`.
- `"underline": true` and `"inverse": true` (white on black) on a `text`.
- `{"kind": "table", …}`: **Tables**, below.
- `{"kind": "image", "data": "iVBORw0…"}`: a picture, a PNG file in base64 (256 KiB of it at most), with
  `align` and, if it must be narrower than the paper, `width_dots`. It is printed in black and white; one
  that is too wide is made smaller, never larger, by a whole number of times: a picture made for the
  printer's own dots (`dots_per_line`) comes out sharp. A printer whose profile says `"image": "none"`
  prints the job without it: `"image_skipped": true`.
- `{"kind": "logo", "number": 1}`: a logo kept in the printer's own memory (1–255, 1 if absent), centred.
  The logo is put there by the printer maker's program, never by this service. A printer whose profile has
  no `stored_logo` prints the job without it: `"logo_skipped": true`.
- `"beep": true` beside `items`: the printer beeps when the receipt is ready, before the cut. A printer
  whose profile has no `beep` prints the job, and the answer says `"beep_unsupported": true`.

**Tables.**

```json
{"kind": "table",
 "columns": [{"share": 3}, {"share": 1, "align": "right"}, {"share": 2, "align": "right"}],
 "rows": [[{"text": "Coffee"}, {"text": "2"}, {"text": "1 234.00", "nowrap": true, "bold": true}]]}
```

1 to 8 columns with one space between them; every one has a `share` of the line, or every one a `width`
in characters. A cell wraps inside its column, and a row is as high as its highest cell. A cell with
`"nowrap": true` is never broken: **give it to every sum of money**. When such a cell does not fit its
column, the row's `nowrap` cells go to the next line, at the right edge. Columns wider than the line are
refused `bad_request`. `"condensed": true` prints the whole table in the small font.

**Codes the printer does not draw.** Many cheap printers print rubbish, or nothing, for a QR code sent
as `native`. Try `"qr": "raster"`, and `"qr": "bit_image"` when that prints rubbish too: the service
then draws the code and sends it as a picture; `"barcode": "raster"` does the same for bar codes. The
receipt is printed whatever the size of the code:

- wider than the paper: the squares are made smaller, down to 2 dots, and the answer says
  `"qr_size_used": 3`;
- too wide at 2 dots as well: its data is printed as text in its place, `"qr_as_text": true` (for a bar
  code, too wide at 1 dot, `"barcode_as_text": true`).

A code that comes out cut at the right edge or not in the middle: `dots_per_line` is wrong, or the
printer takes the paper to be wider or narrower than it is (`print_area_dots`).

**Preview** (`POST /v2/preview`): the same body as a print. Nothing is printed, queued or remembered,
and the printer need not be there. The answer has `lines`, one entry for each line on paper with its
`text` after wrapping and replacing, `align`, `bold`, `double`, `scale` (`[4, 3]`), `underline`,
`inverse` and `condensed`; a QR code or a bar code is one entry (`"kind": "qr"`) with its data as the
`text` and the `size` it would be drawn at; an image is `[image 384x120]`, a logo `[logo 1]`. A job a
print would refuse is refused here by the same reason.

**A raw job** (`POST /v2/raw`) is for a program that makes the printer's bytes itself: its own ESC/POS,
or the language of a label printer (a label the service makes itself: **Labels**, below).

```json
{"schema_version": 2, "connection": {"kind": "tcp", "address": "192.0.2.10:9100"},
 "mode": "wait", "job_id": "label-7", "data": "XlhBXkZETGFiZWxeRlNeWFo="}
```

`data` is base64 (the standard alphabet, with its `=` at the end), 1 to 1 048 576 bytes. There is no
`profile`. The service looks at none of the bytes, changes none and adds none: no code page, no feed, no
cut. What they leave the printer in stays; a job of items begins with `ESC @`. The queue is the
printer's own: raw jobs and jobs of items print in the order they came. The modes, the outcomes and the
`job_id` are those of `/v2/print` (a repeat is the same id with the same bytes). Any connection but
`windows_driver`, whose driver draws pages (`raw_needs_a_byte_connection`).

Raw bytes can do to the printer all that it can do, its settings and its memory included. Any program
that can reach the port can send them; `allow_raw = false` or `--no-raw` leaves them out.

**A letter the code page lacks.** A receipt that was issued must be printed, so such a letter is
replaced and the job is printed; nothing is replaced that the page has:

| the job's | on paper |
|---|---|
| і І ї Ї є Є | the Latin i I i I e E |
| ґ Ґ | г Г |
| « » „ “ ” | " |
| ‘ ’ ʼ | ' |
| – — … | - - ... |
| the no-break hyphen, the minus sign (U+2212), × | - - x |
| the no-break space, the narrow one, the thin space | a space |
| № | N |
| € ₴ | EUR, грн |
| anything else | ? |

The answer says it: `"substituted": {"count": 14, "characters": "і ґ"}` — how many letters, and which
(8 at most); no such field when nothing was replaced. **Show it to the person who sets the printer
up**: the remedy is another code page (`cp1251`, `cp1125`), not the replacing. Lines are wrapped by
what is printed; the data of a QR code is never changed. With `"unencodable": "refuse"` the job is
refused `char_not_in_code_page`, as in version 1; with `"draw"` the line is drawn as it is
(**The letters the service draws**, below). A control character is refused always. On a
`windows_driver` printer, which draws every letter, only an emoji is replaced, by `?`.

The test sheet of version 2 has one line more than version 1's: the whole alphabet, then the money,
quote and dash characters. It is printed with the replacing whatever the profile says, and its
answer has `substituted` too: with letters of another language in that line `code_page_number` is
wrong; with Latin letters in it the code page lacks the Ukrainian ones.

**Which code page the printer has** the same sheet shows, in the lines after that one (not by
`windows_driver`, whose letters are the driver's): the words `Її щастя: є їжа, Єва` in each of the three
pages, each line sent in its own page and with its own number, after the page's name:

| on paper | in the profile |
|---|---|
| only the words after `cp866/17` are right | `"code_page": "cp866"` |
| only those after `cp1125/44` | `"code_page": "cp1125"` |
| only those after `cp1251/46` | `"code_page": "cp1251"` |
| more than one line is right | the lowest of them: `cp1251` and `cp1125` have every Ukrainian letter |
| no line is right | the printer numbers its pages in its own way: look the number up on its self-test page and set `code_page_number`; the alphabet line above is then printed by it |

Under a wrong page `cp866` and `cp1125` differ from each other only in the letters `Є є Ї ї`: read the
words to the end.

**A printer that does not know the command for a code page.** Seen on paper: a cheap printer of 58 mm
passes over `ESC t` whatever the number, and always prints its one built-in table, `cp866`. On its test
sheet the line `cp866/17` is right and the two others are not, and no `code_page_number` changes that.
Its profile is `"code_page": "cp866"`; with `cp1251` its receipts cannot be read. `cp866` has no
Ukrainian і and ґ, so they are printed as the Latin i and as г: no other letter is lost, and each answer
says it in `substituted`. If that is not good enough, `"unencodable": "draw"` prints every letter as it is:
the service draws the lines the page has not whole.

**The letters the service draws.** A printer that takes pictures can print any letter, whatever its own
fonts have: the service draws the line and sends it as a picture. **Set the code page right first** (the
test sheet, above): the printer's own letters are the fastest and the sharpest there are, and with
`cp1251` or `cp1125` nothing of a Ukrainian receipt is lacking. Then, in the profile:

- `"unencodable": "draw"` is the gentle remedy: a line that has a letter the page lacks is drawn, whole,
  and every other line goes as the printer's own text. Only the lines that need it are slower. On a
  printer that has nothing but `cp866` these are the lines with і, ґ, « or » in them (№, ї and є are in
  the page).
- `"text": "service"` draws every line: for a printer whose own letters cannot be used at all. No code page
  is needed then, and `unencodable` has nothing to do, whatever it says.

What to know of it:

- A line stays the line it was: the same words in it, a `pair` and the columns of a `table` in the same
  places, because each letter is drawn where the printer would have put its own. `bold`, `size`,
  `width` and `height`, `condensed`, `underline`, `inverse` and `align` are kept. A line is 24 dots high,
  the small font's too, times the `height` of its letters.
- The letters look different from the printer's own, and with `draw` both are on one receipt.
- It is slower: one line of the usual height is 1.2 KB on 58 mm and 1.7 KB on 80 mm, where a line of text
  is some 30 to 50 bytes. On a network, USB or Windows printer it is hardly seen; on a serial port at 9600
  baud each drawn line takes more than a second (the job has the time for it; give it a longer `wait_ms`).
- The pictures go the way `qr` says, like the images: `GS v 0`, or `ESC *` with `"qr": "bit_image"`. A
  printer whose `image` is `none` prints no pictures: both keys are refused for it, `bad_printer`.
- QR codes, bar codes, images, logos, feeds, the cut and the drawer are as they were. The text under a bar
  code is the printer's own when the printer draws the bars, and a line like others when the service does.
  A `rule` made of a character the page has is printed by `draw` as the printer's own.
- A letter that is not in the font either is replaced (by the table above, or by `?`) and is in
  `substituted`, also under `"text": "service"` with `"unencodable": "refuse"`.
- **A font of one's own**: put its `.ttf` file (4 MiB at most) into `fonts_dir` and name it in `text_font`,
  and its bold one in `text_font_bold`; each of the two that is absent is the service's own. Every letter
  of it must be of one width, and it must have all of the Latin letters, digits and signs: any other is
  refused `bad_printer`. `GET /v2/printers` has the names, in `fonts`.

At the end of the lines of the three code pages the test sheet has the words `служба: Їжак, ґава, єдність,
зʼїзд`, drawn by the service whatever the profile says (two lines on 58 mm; none when `image` is `none`).
If they are right, both keys will work; if there is rubbish in their place, try `"qr": "bit_image"`.

Another such printer may have another table stored: set `code_page` to the one whose line on the test sheet
can be read. The USB port status of such a printer may say "no paper" with paper loaded: leave `status` out
(`none`), and `check_before_print` too, because the port status is looked at without `status` as well, and
no job would be sent.

**One queue per physical printer.** What makes a printer the same one is its connection — the
address, the Windows printer's name, in capitals or small letters — never the profile: two programs
that print on one printer with different profiles wait for each other, and each job is laid out by
its own profile. A printer that the settings name (or a version 1 request described) is the same
queue too, when its connection is the same. The queue is made at the first request that describes
the printer (a look is one) and dropped after `idle_printer_secs` with nothing to do, or earlier
when another printer needs its place (`max_described_printers`). The job ids outlive it: they are the
service's, and only a restart, or 2000 newer ids, makes a repeat print again. (A Windows printer and
the `@default` that is the same printer at the moment are two queues here; the Windows queue is one.)

**A host name and its IP address are two printers for the service**: it does not look up the name to
see that they are one, and two programs that write the address differently may connect to the printer
at the same time. Write it one way everywhere — in the settings and in the requests. (Two
`[[printer]]` entries of the settings with one address are two queues, however the address is
written: name one printer once.)

What names a printer has a longest length, in characters (`bad_printer` beyond it): the host of an
address 253, a Windows printer's name 260, a folder 1024, a serial port 255, a USB printer's `serial`
and its `port_path` 255 each.

**Strict requests, open answers.** The `Content-Type` of a `POST` must be `application/json`
(`; charset=utf-8` may follow), and the body at most 2 MB (6 MB on the two routes of a font); else
`bad_request`. A field of a request
the service does not know is refused `bad_request` with its name — a newer caller learns that this
service is older. A caller must pass over the fields of an answer it does not know. The reason codes are version 1's without
`inline_printer_off` (`unknown_printer`, HTTP 404: a label for a name the settings do not have), and these: `described_printer_off` and `raw_disabled` (HTTP
403), `connection_not_supported`, `raw_needs_a_byte_connection` and `connection_too_slow` (a font for a
label printer on a slow serial port, below) (HTTP 400), `too_many_printers`
(HTTP 503), and with HTTP 502 `device_busy` (another program holds the serial port or the USB printer)
and `usb_ambiguous`, `usb_interface_taken`, `usb_open_failed` and `usb_described_twice` (**A USB
printer**, below).

**At a stop** requests are refused `stopping`, as in version 1; and as there, a request accepted at
the very moment the stop began may be answered `queued` and its job dropped with the queue.

**Only the named printers.** With `allow_described_printer = false` the service prints only to the
printers of its settings: `/v2/print`, `/v2/raw`, `/v2/look` and `/v2/test` are refused
`described_printer_off`, and so are the routes of **Labels** when the request describes the printer; when it
names one of the settings they print. `GET /v2/about` says `"described_printers": false`.

### Labels

`POST /v2/label` prints on a label printer: one that speaks TSPL or ZPL. A label is a list of items, each
at its place in millimetres from the label's top left corner, and **each goes as the printer's own
command**: the printer draws the letters and the codes, sharp at its own dots. A picture is one more item,
sent as dots inside the same label. The label as a whole is never sent as a picture.

```json
{"schema_version": 2,
 "printer": {"connection": {"kind": "tcp", "address": "192.0.2.10:9100"},
             "label_profile": {"language": "tspl", "dpi": 203, "code_page": "cp1251"}},
 "mode": "wait", "wait_ms": 15000, "job_id": "label-7",
 "label": {"width_mm": 58, "height_mm": 40, "media": "gap", "gap_mm": 2, "copies": 1,
   "items": [
     {"kind": "text", "x_mm": 2, "y_mm": 2, "text": "Хліб", "font": "3"},
     {"kind": "barcode", "x_mm": 2, "y_mm": 8, "symbology": "ean13", "data": "482000000001"},
     {"kind": "text", "x_mm": 2, "y_mm": 24, "text": "Борошно, вода, сіль, дріжджі", "width_mm": 34},
     {"kind": "datamatrix", "x_mm": 40, "y_mm": 8, "data": "\u001d0104820000000014215Ab7"}]}}
```

The service makes the bytes and hands them to the printer's queue as it does a raw job's: the modes, the
outcomes and the `job_id` are those of `/v2/raw` (a repeat is the same id with the same bytes: another
`copies` is another label). Any connection but `windows_driver` (`raw_needs_a_byte_connection`).
`allow_raw = false` does not keep labels out: the service makes the bytes, not the caller. As before a raw
job, the printer is not asked whether it is ready.

**A printer by its name.** `printer` is either such a description or the name of a `[[label_printer]]` of the
settings file (**A label printer**, above), on every route of labels. The stock is in the printer, so the
settings say it and the request says the rest:

```json
{"schema_version": 2, "printer": "shelf", "mode": "wait",
 "label": {"items": [{"kind": "text", "x_mm": 2, "y_mm": 2, "text": "Хліб", "font": "3"}]}}
```

- What the request says itself goes before the settings, key by key. Two keys take others with them: with
  another `after_print` than the settings' the `cut` and `cut_every` of the settings are not used, and with
  another `media` their `gap_mm` is not.
- A label whose size neither of them says is refused by the name of the missing key. A name the settings do
  not have is refused `unknown_printer`; `GET /v2/printers` lists those there are.

**What the printer understands** (`label_profile`; what is wrong in it is refused `bad_printer`):

| key | what |
|---|---|
| `language` | `tspl` or `zpl`. Required: a wrong guess prints rubbish. It is in the printer's manual, and on its self-test page |
| `dpi` | 203 (if absent), 300 or 600. With a wrong one everything is too large or too small |
| `code_page` | `tspl`: `cp1251` (if absent), `cp866` or `utf8`. `zpl`: always `utf8` |
| `density`, `speed` | how dark (`tspl` 0–15, `zpl` 0–30) and how fast, inches per second (`tspl` 1–18, `zpl` 1–14). If absent, the printer's own |
| `unencodable` | as in a receipt printer's profile: a letter the page lacks is replaced and reported (`substituted`), or the label is refused. Not `draw`: a text of a label says itself that the service draws it (`"render": "service"`) |
| `check_before_print`, `queue_stuck_job` | as in a receipt printer's profile, for a label printer behind a Windows queue (**A printer behind a Windows queue**, below). A label printer itself is not asked, so on a `tcp` or a `file` connection the first does nothing; on `serial` and `usb` it asks what the port shows |

**The label:**

| key | what |
|---|---|
| `width_mm`, `height_mm` | 10–300, one decimal. Required, unless the printer is one of the settings and they say it |
| `media` | `gap` (if absent), `black_mark`, `continuous` |
| `gap_mm` | the gap between two labels, or the height of the mark: 0–20, 2 if absent. A ZPL printer measures it itself and is not told |
| `feed_mm` | `continuous` only: empty paper after the label, 0–100. The label is told to be longer by that; there is no other command |
| `copies` | 1–999 |
| `records` | many labels that differ in their contents: **A batch of labels by one template**, below |
| `offset_x_mm`, `offset_y_mm` | everything moved to the right and down, or back: -20 to 20. TSPL: `REFERENCE` for the way right and down, `SHIFT` for the way back. ZPL: `^LH`, and `^LS` and `^LT` for the way back; up by 120 dots at most, 240 at 600 dpi (15 mm at 203 dpi, 10 at the others) |
| `direction` | 0 or 1: 1 is upside down against 0 (`DIRECTION`; `^PON`, `^POI`) |
| `after_print` | `tear` (it stops where the label is torn off), `peel` (it waits until the label is taken), `cut`; with `cut` also `cut_every`, 1–999 labels a cut, and `cut`: `full` (if absent) or `partial`, which leaves the label hanging by a bit (`SET PARTIAL_CUTTER`; not for ZPL) |
| `print_mode` | `direct_thermal`, `thermal_transfer` (with a ribbon) |

What is left out is not sent, and the printer's own setting stands. **But what was sent once stays**: a
printer keeps most of these settings for the labels after it, some of them after it is switched off too. A
label that must not depend on the one before it says them all. `after_print` switches off the other ways of
a TSPL printer, which would go on beside the new one.

**The items.** `rotate` is 0, 90, 180 or 270, clockwise. An item must begin on the label, and a `line`, a
`box`, an `image` and the width of a wrapped text must be on it whole; how long a line of text or a bar code
comes out only the printer knows, and it cuts what does not fit. What is wrong in an item is refused
`bad_request` with its `item_index`.

| `kind` | what |
|---|---|
| `text` | one line. `font`: the printer's own name of it (TSPL `"1"` to `"8"`, or the name of one loaded into the printer; ZPL one character), `"2"` or `"0"` if absent. `scale_x`, `scale_y`: 1–10 times as wide and as high; in ZPL times 20 dots, or `height_mm` for a height of 1.5–100 mm. A TrueType font: `size_pt`, see **A font loaded into the printer** |
| `text` with `width_mm` | wrapped to that width **by the printer**, `lines` at the most (1–50; if absent, as many as there is place for), `align` `left`, `center` or `right`. The service wraps nothing itself. In ZPL what is beyond the last line is printed over it. `lines` must be given when it is turned, and cannot be for a TSPL font the service does not know the height of (it knows `"0"` to `"8"` and names that end in `.TTF`) |
| `text` with `"render": "service"` | drawn by the service and sent as a picture: **A text the service draws**, below |
| `barcode` | `symbology`: `code128`, `gs1_128`, `code39`, `code93`, `ean13`, `ean8`, `upca`, `itf`, `itf14`. `height_mm` (10 if absent), `module` (the narrow bar, 1–10 dots, 2 if absent), `text` `below` or `none`. The digits of an EAN, a UPC and an ITF-14 with the check digit or without it: a wrong one is refused. No frame is drawn round an ITF-14 |
| `qr` | `cell` 1–10 dots (4 if absent), `ecc` `L`, `M` (if absent), `Q`, `H`. ZPL cannot turn it |
| `datamatrix` | the code of marked goods. ASCII only; `module` 1–10 dots (4 if absent) |
| `pdf417` | ASCII only; `module` 2–9 dots (2 if absent), `height_mm` about how high the whole code is (10 if absent) |
| `image` | a PNG in base64, 256 KiB at most: black and white, made smaller by a whole number of times to at most `width_mm`, never larger |
| `line`, `box` | a filled bar; a frame of `thickness_mm` (0.3 if absent) |

**The data of GS1** (`gs1_128`, and the `datamatrix` of marked goods) is written without the brackets: the
identifier, the value, and after a value of no fixed length that is not the last the character GS, which in
JSON is `\u001d`. A `gs1_128` gets its FNC1 at the beginning from the service, and one for each GS. A
`datamatrix` is a GS1 code only when its data **begins** with `\u001d`: that one becomes FNC1, and the
others stay the character GS. A mark that was read with a scanner is sent on as the scanner gave it, with
that sign put before it when the scanner left it out.

**Ukrainian letters depend on the printer.** The service sends them right, by the code page of the profile
(in TSPL `CODEPAGE`, in ZPL `^CI28`); whether the font has them only the printer knows, and many built-in
fonts do not. Print one label with `Її щастя ґанок` in every font before the printer is put to work. With
squares, blanks or other letters in their place: another `code_page` (TSPL), another `font`, or a TrueType
font with Ukrainian letters loaded into the printer, below. Nothing in `substituted` tells of it. If none of
these helps, let the service draw the text.

**A text the service draws** (`"render": "service"`) is the way out for a printer that has no Ukrainian
letters and takes no font. The service draws this one text and sends it as a picture; everything else on the
label stays the printer's own command. It is slower than the printer's own text (a line across a label of
58 mm is some 2 KB, in ZPL twice that), so try the other ways first:

```json
{"kind": "text", "x_mm": 2, "y_mm": 2, "render": "service", "font": "sans", "size_pt": 9,
 "width_mm": 54, "lines": 2, "text": "Сир «Їжак» єдиний"}
```

| key | what |
|---|---|
| `font` | `sans` (if absent) or `sans-bold`: DejaVu Sans, built into the service; `mono` or `mono-bold`: DejaVu Sans Mono, every letter of one width. Or the name of a file in the folder `fonts_dir` of the settings: `"Shop.ttf"`, letters, digits, `-`, `_`, `.` |
| `size_pt` | 4–200, must be said. `scale_x`, `scale_y` and `height_mm` are not for such a text |
| `width_mm`, `lines`, `align` | a box, as for the printer's own text, but here **the service** wraps, and knows how wide each letter is: at spaces, and a word that is wider than the box anywhere. Without `lines`: as many as there is place for on the label. Without `width_mm`: not wrapped |
| `overflow` | with `width_mm`, if there are more lines than that: `cut` (if absent) prints the first ones, `refuse` refuses the label. `texts_cut` in the answer, and in the preview, says how many texts lost their end: the long name of a product is seen there and not only on the shelf |
| `rotate` | turns the picture |

- `x_mm` and `y_mm` are **the top left corner of the picture as it lies on the label**, however it is turned.
  (Of its own turned text a printer counts them from the text's first letter.) The whole picture must be on
  the label, or the label is refused; with `width_mm` it is as wide as that, blank dots included, and blank
  dots cover what an earlier item printed there.
- A line break in the text (`\n`) begins a new line.
- A letter the font lacks is replaced (`substituted`) or refused, as `unencodable` of the profile says; the
  `code_page` has nothing to do with such a text.
- In a batch a `text` with a `field` is drawn for every record.
- A dot is black or white, and the letters are not fitted to the dots: at 203 dpi 6 points are 17 dots, and
  a letter that small may look uneven. 8 points and more are better.
- One letter is one sign: no kerning, no ligatures, no writing from right to left, no italics and no
  underline.
- **A font of one's own**: put its `.ttf` file (4 MiB at most) into the folder of `fonts_dir`. It is read when
  it is first asked for and kept: a new file is there at once, for one that was replaced the service must be
  started again. `GET /v2/printers` lists the fonts by the names a `font` may have; what is wrong in a file is
  said when a label asks for it. Read the licence of the font.

**Preview** (`POST /v2/label/preview`): the same body; the answer has the `commands` as text, with the dots
of a picture as `<1024 bytes>`, how many `bytes` it is and `substituted`. Nothing is printed and the printer
need not be there. A label that a print would refuse is refused here by the same reason.

**A test label** (`POST /v2/label/test`, and `POST /v2/label/test/preview` for its commands): the first thing
to print when a label printer is set up. The size of the labels, and nothing to lay out:

```json
{"schema_version": 2, "printer": "shelf", "mode": "wait", "job_id": "test-1", "fonts": ["SANS.TTF"]}
```

`printer` is a name or a description as in a label; `label` has the keys of the stock (`width_mm`,
`height_mm`, `media`, `gap_mm`, …; no `items`, `copies` or `feed_mm`) and may be left out when the settings
say them; `fonts` (at most 4) are fonts loaded into the printer, by the names a `text` has them by. The label
has, from the top down, as much of this as there is place for, and nothing after the first thing that does
not fit:

| on it | what to look at |
|---|---|
| a frame, a millimetre inside every edge | all four sides are there and equally far from the edges: else the size, the gap or the offset is wrong |
| `58 x 40 mm, 203 dpi, tspl` | what the service was told. A frame much too large or too small: the `dpi` |
| «Їжак, ґава, єдність, зʼїзд» in the profile's `code_page` | the letters, і and ґ above all |
| TSPL only: the same after `866`, `1251` and `UTF-8`, each in the page it names | **which line can be read**: that is the `code_page` (`cp866`, `cp1251`, `utf8`) for this printer |
| the same after «служба:», 10 points, drawn by the service | that the way out works on this printer: these letters must always be right |
| the same in each of `fonts`, 10 points | whether the font is there and has the letters |
| Code 128 `TEST-128`, DataMatrix `TEST`, QR code `TEST` | a scanner or a telephone reads them |

- A line that is too long for the label has fewer of the four words. A label of 30 × 20 mm has the lines and
  no codes; one on which not even the second line fits (less than about 30 mm across) is refused.
- `cp866` has no і, ґ and ʼ, and `cp1251` no ʼ: in those lines i, г and ' stand for them, whatever
  `unencodable` says. `substituted` in the answer counts the lines of the profile's page only.
- It is a job like any label, in the printer's queue; the same `job_id` prints it once.

**A batch of labels by one template** — two hundred price tags after a delivery. The items are written once;
an item that differs from label to label says `field`, a name, instead of its `text` or `data`, and
`records` has the values, a record for each label:

```json
"label": {"width_mm": 58, "height_mm": 40,
  "items": [
    {"kind": "text", "x_mm": 2, "y_mm": 2, "field": "name", "font": "3"},
    {"kind": "text", "x_mm": 2, "y_mm": 28, "field": "price", "font": "4"},
    {"kind": "barcode", "x_mm": 2, "y_mm": 8, "symbology": "ean13", "field": "code"}],
  "records": [
    {"values": {"name": "Хліб", "price": "32.50", "code": "4820000000017"}},
    {"copies": 3, "values": {"name": "Молоко", "price": "41.00", "code": "4820000000024"}}]}
```

- 1 to 1000 records, each with its `copies` (1–999, 1 if absent; `label.copies` is refused beside them). The
  values are strings, the price too; that of an `image` is the PNG in base64. Every item but a `line` and a
  `box` may have a `field`.
- **Everything is checked before a byte is sent.** What is wrong in a record is refused like in a single
  label, and the answer has its `record_index` beside the `item_index`, both from 0: `record 17: item 2:
  barcode.data of ean13 must be 12 digits, or 13 with the check digit, …`. A record without a value that an
  item names is refused too.
- **A value that no item names is passed over, without a word**: one set of data may serve several templates.
  So a name written wrong in the data is seen as the missing one, and a name too many is not seen at all.
- **It is one job**: one `job_id`, one outcome, and the same batch sent again is not printed again. If the
  printer stops in the middle the answer is `failed`, a part of it may be on paper, and the service does not
  know how much. Where that must be known, send batches of up to about 100 records, each with its own
  `job_id`.
- All the labels together are 4 MiB for the printer at most (the request itself 2 MB, as every one).
- The printer has `write_timeout_ms` and `label_time_ms` more for every label, copies counted, an hour at
  the most: when its memory is full it takes the rest as fast as it prints. A printer that waits for a
  person after each label (`peel`) may need a larger `label_time_ms`. On a stop the service gives a job in
  hand `stop_grace_ms` and no more, a long batch too.
- A single label (without `records`) has the ordinary time whatever its `copies`: it is sent once.
- The preview has the commands of the first two records and `… 198 more records`; `bytes` is of them all.

**A font loaded into the printer** (`POST /v2/label/font`). The printer keeps it, and any label may name it
from then on:

```json
{"schema_version": 2,
 "printer": {"connection": {"kind": "tcp", "address": "192.0.2.10:9100"},
             "label_profile": {"language": "tspl"}},
 "mode": "wait", "wait_ms": 60000, "job_id": "font-1",
 "font": {"action": "load", "name": "SANS.TTF", "memory": "flash", "data": "<the .ttf file in base64>"}}
```

| key | what |
|---|---|
| `action` | `load`, or `delete` (without `data`) |
| `name` | what the printer will call it: 1–8 of `A`–`Z`, `0`–`9` and `_`, then `.TTF`; capitals only, since a printer may tell them from small letters. ZPL loads no name with a `_` |
| `memory` | `flash` (if absent): it stays when the printer is switched off. `ram`: it does not |
| `data` | the `.ttf` file in base64, 4 MiB at most. A font with the other kind of outlines (`.otf`) and a collection (`.ttc`) are refused by name. Only the first four bytes of the file are looked at |

In a `text` it is then `"font": "SANS.TTF"` for TSPL and `"font": "E:SANS.TTF"` for ZPL (`E:` the flash, `R:`
the ram, `B:` a memory card), with its size in points: `"size_pt": 12`, 4–200, of 1/72 inch. The size must
be said, and `scale_x` and `scale_y` are not for such a font; ZPL takes `height_mm` instead of the points
too. `lines` counts a line as high as its points. The lines of many fonts need a fifth or a third more: if
the last one is missing on a TSPL label, ask for one more than there are.

- **Load a font once, when the printer is set up**, and not before every label: the flash memory wears, and
  the printer is slow while it writes. A repeat with the same `job_id` and the same file is not sent again.
- **`printed` does not say that the font is there.** It says that the printer took the bytes; the service does
  not read a label printer's answer, so it does not know whether the font fitted into the memory. Print a
  label with it, `Її щастя ґанок`, to see.
- **A large font takes longer than a receipt**, and has a time of its own to be sent in:
  `font_write_timeout_ms` (120 seconds if the settings do not say) instead of `write_timeout_ms`. A printer
  that is not done by then is left with a part of a font and may take the next label for the rest of it: the
  answer is `device_timeout`; switch the printer off and on. So do not stop the service while a font is on its
  way: it gives a job in hand `stop_grace_ms` and no more. The labels sent meanwhile wait in the queue.
- **Load a font over USB or the network.** Over a serial port 1 MiB takes about 18 minutes at 9600 baud
  and about 90 seconds at 115200 (10 bits a byte). There the service works out the time first, with a fifth on
  top, and refuses the font `connection_too_slow` if it is more than `font_write_timeout_ms`: nothing is sent,
  and the text has the seconds it needs and the seconds it has. Of the other connections the speed is not
  known, and there is no such refusal.
- The caller's wait has no rule of its own: `wait_ms` is no longer than `max_wait_ms` of the settings (10
  seconds), as for every job. After that the answer is `accepted_not_finished`, and the same request with its
  `job_id`, sent again, tells how it ended.
- A font cut down to the letters that are needed is smaller by many times.
- The service brings no font to load (the two it draws with are its own). Free ones that have the Ukrainian
  letters are, among others, DejaVu Sans, Liberation Sans, PT Sans and Noto Sans; read the licence of the one
  you take.
- The job goes the way of a raw one, and `allow_raw = false` keeps it out (`raw_disabled`): the file is the
  caller's bytes, and the printer keeps them.

`POST /v2/label/font/preview` answers as the preview of a label does, with the file as `<310516 bytes>`.

Not there yet:

- listing the fonts of a label printer and its free memory, and asking it whether it is ready. A TSPL printer
  answers its state with one byte, a ZPL one answers `~HS` with three lines: for both the service would have to
  **read** from a label printer, on every kind of connection, and know the answers of each language;
- calibrating the printer to its labels, and measuring the gap, as an action; the printer's own buttons do it;
- in a text the service draws: kerning, ligatures, writing from right to left, italics, underline;
- clearing the printer's memory, and pictures kept in it;
- wrapping by the service, and a new line inside a text, for the printer's own letters;
- the other languages of label printers: EPL, EZPL, TPCL, SBPL, DPL. `POST /v2/raw` takes them all.

### Is the printer ready

`POST /v2/look` answers it in `status`, beside what it always answered:

```json
"status": {"ready": "no", "reasons": ["offline", "paper_out"], "source": "printer_answer"}
```

- `ready`: `yes`, `no`, or `unknown` — nobody could be asked, or nobody answered.
- `reasons`: `paper_out`, `paper_low`, `cover_open`, `offline`, `error`, `cutter_error`, `no_answer`,
  `not_connected`, and those of a Windows queue (**A printer behind a Windows queue**, below); a newer
  service may have more. Paper that is only running out does not make a printer
  not ready: `yes`, with `paper_low`.
- `source`: `printer_answer` (it said so itself), `usb_port_status` (the byte every USB printer has for
  it), `port_signal` (the connection), `windows_queue` (what Windows shows of the printer), `none`.

| connection | without `status` in the profile | with `"status": "dle_eot"` |
|---|---|---|
| `tcp` | no connection: `no`, `not_connected`; else `unknown` | the printer's own answer |
| `serial` | the port does not open: `no`, `not_connected`. With `rts_cts` the line CTS, with `dtr_dsr` the line DSR: low is `no`, `offline`; high is `unknown`. With `none` or `xon_xoff` the lines are not looked at: many cables do not have them | the same; and where the line is not low, the printer's own answer |
| `usb` | not connected: `no`, `not_connected`; else its port status: no paper, not selected, an error | the printer's own answer; if it gives none, the port status when that is `no` |
| `windows_raw`, `windows_driver` | the Windows queue shows a trouble: `no`; else `unknown`, never `yes` (**A printer behind a Windows queue**, below) | the same: no answer of the printer comes back through a queue |
| `file` | `unknown` | `unknown` |

**`dle_eot`** is the question most ESC/POS printers answer: `DLE EOT` 1, 2, 3 and 4, one byte back for
each, at most half a second for each. A printer that does not know it stays silent: `unknown` with
`no_answer`, and it prints as before — try it once with a look, and leave `status` out if it is so.
It needs a connection that carries data back: a serial cable with the printer's transmit line, a
network printer that answers on the same port, a USB printer that sends data. Bytes the printer sent
before it was asked are thrown away. `yes` and `no` are said by all four answers: one that did not come
in time makes the look `unknown`, whatever the others said. The next question to such a printer waits
until nothing has come from it for half a second, so a look or a checked job then takes that much longer
(at most 2 seconds; a printer that never becomes quiet is not asked, `unknown`, and neither is any that
owes an answer when `write_timeout_ms` is under a second). An answer that comes
later than one second after its question may be taken for a later question's: nothing in an answer says
what it answers, so a printer as slow as that should not have `status`. That a printer owes an answer is
kept in memory only: when the service is restarted and asks it again within that second, a late answer may
be taken for the new question's.

**`check_before_print`** asks the same before each job. A printer known not to be ready gets **nothing**
of the job, and the answer says why (HTTP 503):

```json
{"schema_version": 2, "outcome": "not_ready", "job_id": "order-1042",
 "reason_text": "the printer, asked: no paper",
 "status": {"ready": "no", "reasons": ["paper_out"], "source": "printer_answer"}}
```

The job is over and is not remembered: put the paper in and send it again with the same `job_id`.
`unknown` prints. With `"mode": "queue"` the answer `queued` comes before anybody is asked; the end of
such a job is in `last_error` of a look. A printer that is not connected ends a checked job `not_ready`,
`not_connected`; without the check it is `failed`, `device_connect`, as ever. A port that another program
holds is `failed`, `device_busy`, either way, and so are the USB reasons.

A question never goes into the middle of a job: a look at a printer that is just getting one says so in
`state_text`, with `unknown`. The question before a job has the job's own time (`write_timeout_ms`), and
only that printer's jobs wait for it. A raw job has no profile and is never asked about: look first.

**Switch `check_before_print` on for a printer that answers `dle_eot`.** Without it a job sent to a printer
with no paper was answered `printed`: the printer had taken the bytes, and printed them by itself when paper
was put in.

**Ready is not printed.** Paper can run out after the question, in the middle of a receipt.

### A printer behind a Windows queue

A program that prints by `windows_raw` or `windows_driver` gives the job to Windows, and Windows gives it to
the printer when it can. The service cannot ask such a printer anything. It can ask the queue, and in
version 2 it does so three times: at a look, before a job if `check_before_print` is on, and after the job.
Receipts and labels alike.

**What the queue does not know.** It shows what the printer's driver, or the port, told Windows, and many
tell nothing at all: a "Generic / Text Only" driver on a USB port, a printer redirected into a terminal
session. **A queue that reports no trouble does not mean that the printer is ready**: with no paper in it, too,
such a queue may show nothing, and the job is `delivered`. That is why a Windows printer is never `yes`, only
`no` or `unknown`. Try it once with your printer (**To check on paper**, below) before you rely on it.

**With the settings as they are, nothing is held back**: a queue that is paused, or whose printer has no paper,
still takes the job, exactly as before. What version 2 does without being asked is only that the answer says
what became of the job. The rest is two keys of the profile, `check_before_print` and `queue_stuck_job`.

**A look** (`POST /v2/look`) shows the queue: every flag Windows has set, in words, and how many jobs wait in
it, those of other programs too.

```json
"status": {"ready": "no", "reasons": ["queue_paper_out"], "source": "windows_queue"},
"windows_queue": {"flags": ["paper out", "printing"], "jobs": 3}
```

| reason | what Windows shows |
|---|---|
| `queue_paused` | the queue is paused |
| `queue_offline` | the printer is offline or not available, or somebody set "Use printer offline" |
| `queue_paper_out`, `queue_paper_jam`, `queue_door_open` | no paper; the paper is stuck; a cover is open |
| `queue_user_intervention` | somebody has to do something at the printer |
| `queue_error` | an error it does not name, or another one that stops printing |

When nothing of that is set, `ready` is `unknown` and `state_text` says "the Windows queue reports no trouble,
which does not mean that the printer is ready". `state` may be `ready` there, as it always was: it says that
Windows has such a printer.

**Before a job**, with `"check_before_print": true`, a queue that shows one of these reasons gets nothing: the
answer is `not_ready` (HTTP 503) with the `status` above, as for any other printer (**Is the printer ready**,
above). A queue that shows nothing, or cannot be read within 2 seconds, gets the job.

**After the job**, in `wait` mode, the service watches the job in the queue by its number until the wait runs
out, and says in `queue` what it saw:

| `queue` | `outcome` | |
|---|---|---|
| `delivered` | `printed` | the job left the queue, or is marked printed there: the printer was given all of it. Not: it is on paper |
| `waiting` | `accepted_not_finished` | the wait is over, and the job is still there: it is being printed, others are before it, the queue is paused |
| `stuck` | `failed`, with `queue_paper_out`, `queue_offline`, `queue_user_intervention` or `queue_error` | the queue says of this job that it cannot be printed |
| `cancelled` | `failed`, with one of those, or with `queue_job_cancelled` when only the wait was over | the service deleted the job from the queue, see below |
| `deleted` | `accepted_not_finished` | somebody else deleted it there; whether it was printed nobody knows |

```json
{"schema_version": 2, "outcome": "failed", "job_id": "order-1042", "reason_code": "queue_paper_out",
 "reason_text": "the Windows queue has shown for 1.0 s that the job cannot be printed: paper out. The queue holds the job: it may print when the printer is put right",
 "queue": "stuck"}
```

- **`stuck` is not "will not be printed".** The job is still in the queue, and the receipt may come out when
  the paper is put in. A program that prints it again under a new `job_id` may get it twice.
- The service looks at the job every 100 ms: a receipt is in the queue for a second or so, and the till waits
  for the answer, so a longer pause would be felt; one look is one short question to Windows on this computer.
  The answer waits at most 2 seconds for one look, and a job nobody waits for is not looked at.
- Drivers show an error for a moment and take it back, so a job is called stuck only when the queue shows it
  for a second without a break. A job whose wait is shorter than that is `waiting`.
- While a job is watched, the next job of the same printer is handed over as before; nothing waits for it.
- The same `job_id` asked for again is watched again, and says how it is now. It is never handed over twice.

**A job that does not leave the queue** stays there with `"queue_stuck_job": "leave"`, the default: what every
Windows program does. With `"cancel"` the service deletes it, when it is `stuck` and when the wait is over:
for a shop that does not want a receipt of an hour ago to come out when the paper is put in.

- Only this one job is deleted, by its number, and only if the queue still has it under its own name. Jobs of
  other programs are never touched.
- The answer is `failed`, `queue` is `cancelled`, and so is every later answer about this `job_id`, by version
  1 too (there with `device_connect`). It is not printed again under the same `job_id`: send it with a new
  one. What the printer had taken of it before may be on paper: look.
- Give it time: with `cancel` a slow printer's long receipt is deleted too when `wait_ms` ends. The answer may
  come up to 2 seconds after the wait, for that is how long Windows is given to delete it.
- A job that left the queue in that very moment is `delivered`. If Windows does not let the service delete it,
  the answer is that of `leave`, and says so.
- It works only for a job that is waited for. One sent with `"mode": "queue"`, a raw one (it has no profile),
  and one that came into the Windows queue after its wait was over stay there. So does one whose service was
  stopped.
- The log has a line for every job deleted so.

Version 1 answers as it always did (**Print**, below): it never says `failed` for what a queue shows, and
deletes nothing.

### A printer on a serial port

A COM port of the computer, or the one a USB adapter or a paired Bluetooth printer makes (**A
Bluetooth printer**, below). It gets the same bytes as a network printer.

```json
{"kind": "serial", "port": "COM3", "baud": 9600, "flow": "rts_cts"}
```

| field | what | if absent |
|---|---|---|
| `port` | Windows: `COM3`, in capitals or small letters. Linux: the path, `/dev/ttyUSB0` or a lasting name `/dev/serial/by-id/…`. The other system's form is refused `bad_printer` | required |
| `baud` | 1200, 2400, 4800, 9600, 19200, 38400, 57600 or 115200 | required |
| `data_bits`, `parity`, `stop_bits` | 7 or 8; `none`, `even`, `odd`; 1 or 2 | 8, `none`, 1 |
| `flow` | how the printer holds the data back when its memory is full: `none`, `rts_cts`, `dtr_dsr`, `xon_xoff` | `none` |
| `hold` | who has the port between jobs (below) | `per_job` |
| `open_timeout_ms` | how long the port may take to open, 500 to 30000 | 8000 |

The speed and the rest must be what the printer is set to (its self-test prints them); with other
settings it prints rubbish, and the service cannot know. **Give the flow control when the cable has
it**: with `none` a long job may overrun the printer's memory, and a printer that is off takes the
job into nothing and the answer is `printed` — nothing comes back to say otherwise.
`GET /v2/system/serial` lists the ports of the computer, not what is connected to them.

**Who has the port.** With `per_job` the port is opened for each job and closed after it, so a
customer display's or a scale's program can have it in between. With `keep_open` the service keeps
it: nobody else can print between its jobs. It gives the port back at a failure on it, after the
first `per_job` job, when the printer is dropped as idle (`idle_printer_secs`), and at the stop. The
port is one printer and one queue whatever each request says of `hold`; the latest job decides.

**A port another program holds** is tried again until `write_timeout_ms` has passed; then the job is
`failed`, `device_busy`, nothing sent. A look does not wait: it answers `unknown` and says so.

**A job has `write_timeout_ms` and the time its bytes need at the port's speed** (10 bits each, and a
quarter on top; at 9600 a second is less than a kilobyte), so a long receipt on a slow port needs no
other setting (a font for a label printer: `font_write_timeout_ms` in its place). A job that did not go
through in that time is `failed`, `device_timeout`; the text names the line the printer holds low
(`CTS low`, `DSR low`), and a part of the job may be on paper. Opening the port is not counted in it: that has `open_timeout_ms`, and past it the job is `failed`, `device_connect`,
nothing sent. So a job may take the two together. A stop of the service waits `stop_grace_ms` as ever,
however long the job in hand still needs: a long receipt on a slow port can be cut short by it.

**`printed`** means here that the port took every byte, and that the bytes left the computer as far as
the system tells: on Linux the service waits for the system's queue and then the time of the last few
bytes; on Windows for the port's queue, where the driver tells it.

**A kept port that fails** (`keep_open`: the adapter was pulled out and put back, a Bluetooth printer
fell asleep): when the port took nothing of the job, the service opens it again, once, and sends the
job from its beginning. When it had taken a part, the job is `failed`, `device_write` — the service
never sends a second whole receipt after half a one by itself. What the port took is what the
operating system took; it cannot tell how much of that was printed.

(On Windows the job's first byte goes alone, and a failure of that write counts as "took nothing":
Windows does not say more. If the byte did go out all the same, the printer gets it twice — the first
bytes of a job are `ESC @`, so it sees `ESC ESC @`. By the command tables a printer then either
begins its command anew at the second `ESC`, and nothing is seen, or passes over the pair and prints
one `@` in front of the receipt, without the reset. Which one yours does is to be seen on paper: this
has not been tried on a printer yet.)

**A look** (`POST /v2/look`) opens the port, reads its lines and closes it. It is `ready` when the
port opens, and `state_text` says what that is worth: without flow control a printer cannot be told
from a port with nothing on it. With `rts_cts` or `dtr_dsr` it is `not_ready` while the printer holds
its line (CTS, DSR) low: it is off, not connected, or takes no data now.

On Linux:

- The account of the service needs the right to the port (usually the group `dialout`).
- An open port is not closed to others by the system. `keep_open` closes it to them, but not to
  `root`, and a program that opened the port earlier without asking for it alone is not noticed:
  both would then print. Give the printer's port to one program.
- One port has several paths (`/dev/ttyUSB0`, `/dev/serial/by-id/…`): for the service they are one
  printer, called by the path the others lead to. A lasting name is looked up at every request, so it
  finds the adapter also when that is another `ttyUSB` than before.
- The system has no DTR/DSR flow control; the service does it itself, 64 bytes at a time.

#### A Bluetooth printer

A receipt printer with ordinary ("Classic") Bluetooth is a serial port to the service: the connection
is `serial`, `baud` must be given and changes nothing. A printer with Bluetooth LOW ENERGY only is
not supported: the system makes no serial port for it.

```json
{"kind": "serial", "port": "COM5", "baud": 9600, "hold": "keep_open"}
```

**On Windows**: pair the printer (Settings, Bluetooth, Add device; the code is often `0000` or
`1234`), then open "More Bluetooth settings", the tab "COM Ports". A paired printer may have two
ports there: take the one whose direction is **Outgoing**. If there is none, add an outgoing port for
the printer. The incoming one opens too, and nothing is printed.

**On Linux**: pair the printer (`bluetoothctl`: `pair`, `trust`), then make its port with
`rfcomm bind 0 <the printer's address> 1` — `/dev/rfcomm0`, channel 1 with most printers. The port is
gone after a restart of the computer: run the command at its start. The account of the service needs
the right to the device (usually the group `dialout`).

`GET /v2/system/serial` marks such a port `"bluetooth": true`. It does not know which of the two
Windows ports is the outgoing one.

- **Opening the port is connecting to the printer.** It takes a second or more; a printer that is off
  or out of range is refused by the system after some seconds, or never: the job is `failed`,
  `device_connect`, at the latest after `open_timeout_ms`.
- **Take `keep_open`**: with `per_job` every receipt waits for the connecting.
- **When the printer falls asleep** the link drops. The next job finds that out, connects again and
  prints (the printer must wake up by itself or be on), as **A kept port that fails** says above. If
  the system still took a part of the job before it noticed, the job is `failed` and the cashier
  prints again.
- **Its lines say nothing**, so a look says only that the port opens; whether the printer has paper or
  is closed is not known.

### A USB printer

A printer connected by USB, without a Windows print queue and without a driver to install: Windows and
Linux both have a driver of their own for USB printers. It gets the same bytes as a network printer.

```json
{"kind": "usb", "vendor_id": 1208, "product_id": 514, "serial": "J2XK004711"}
```

| field | what | if absent |
|---|---|---|
| `vendor_id`, `product_id` | the maker's number and the model's, 0 to 65535 | required |
| `serial` | the printer's serial number, in capitals or small letters | any |
| `port_path` | the socket it is in, as `GET /v2/system/usb` names it | any |
| `hold` | `per_job` or `keep_open`, as for a serial port | `per_job` |

**Take all of it from `GET /v2/system/usb`**, which lists the USB printers that are connected now:

```json
{"schema_version": 2, "supported": true, "printers": [
  {"vendor_id": 1208, "product_id": 514, "serial": "J2XK004711", "port_path": "1-1.2",
   "manufacturer": "EPSON", "model": "TM-T20", "can_open": true}
]}
```

`can_open` is whether a job could open it at this moment, `why_not` the reason when it could not.
`manufacturer` and `model` are the printer's own words, when it tells them. The two numbers are decimal
here; the system's own tools show them in hexadecimal (`04b8:0202`).

**Which printer.** The serial number decides, whatever socket the printer is in. `port_path` decides when
no `serial` is given, or among printers that have the same one: cheap printers often all have `0000…`, or
none. With one printer of its model on the computer the two numbers are enough. When several fit, the job
is `failed`, `usb_ambiguous`, and the text lists their sockets: **the service never takes the first**.

A printer pulled out and put back, into another socket too, is found again by its description before the
next job; with `port_path` alone it must be the same socket.

**One printer = one description.** The same printer described in two ways — by its serial number in one
program and by its socket, or by the two numbers alone, in another — is two queues for the service, and
only one of them can have the printer. A job of the other is `failed`, `usb_described_twice`, when the
first does not give the printer back in `write_timeout_ms`; with `keep_open` it does not. The text names
the other description. Write one and the same everywhere (`hold` may differ).

| the job is `failed` with | what it means |
|---|---|
| `device_connect` | it is not connected, or another driver than the system's own has it; the text names the sockets where printers of the model are |
| `usb_ambiguous` | several printers fit the description |
| `usb_interface_taken` | Linux: it is connected, but the kernel's printer driver does not have it: CUPS or `ipp-usb` may have taken it, or the module `usblp` is not loaded — the text says which |
| `device_busy` | another program has it open: tried again until `write_timeout_ms` has passed |
| `usb_described_twice` | the service itself has it open, for jobs that describe it in another way (above): tried again as long |
| `usb_open_failed` | the system did not open it, and the text has the system's error number; or it was pulled out, or another printer took its place, at the moment it was opened |

**`hold`, a printer that is pulled out, a job that was taken in part**: as **Who has the port** and **A kept
port that fails** say of a serial port above. Before a job goes to a kept printer the service asks the
system whether it is still there, and opens it anew if not.

`printed` means that the system's driver took every byte for the printer. **On Linux the last piece of a
job (8 KiB at most, so a short receipt whole) can still fail on its way**, when the printer is pulled out
or switched off at that very moment: the driver tells that to nobody, and the job is `printed`.

A printer that takes nothing for `write_timeout_ms` (it is switched on, but without paper): `failed`,
`device_timeout`, and a part of the job may be on paper. After that answer the service sends nothing more
of the job. When the time was over before the first byte, the text says that nothing was sent.

**Its port status** needs no `status` in the profile. Many cheap printers always say that all is well, so
`yes` is worth less there than an answer to `dle_eot`; one that says nothing is right even when it prints
would never get a job with `check_before_print` — leave that out then.

- **Windows**: the printer must be under Windows' own driver "USB Printing Support" (Device Manager,
  Universal Serial Bus controllers). A printer whose maker's driver took its place is not listed: use
  `windows_raw`. If the printer has a Windows print queue too, do not print by both.
- **Linux**: the kernel's module `usblp`; the account of the service needs the right to `/dev/usb/lp*`
  (usually the group `lp`).
- **A printer with two printer interfaces** is one printer in the list. The first one that can be opened is
  used, the one with the lower number, always the same.
- **Not here**: a printer whose USB interface is of the maker's own kind and not of the printer class
  (unless Linux' `usblp` has it all the same: it knows some models by their numbers), one that only speaks
  IPP over USB, and Bluetooth LOW ENERGY. They do not appear in `GET /v2/system/usb`.

## Routes

HTTP + JSON on the `listen` address. These are the routes of version 1: every request and answer
carries `"schema_version": 1`. The HTTP status mirrors the answer (200 printed / queued, 202 accepted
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

`printed` means the printer **took the bytes**. It does not mean the paper came out: this
version does not ask the printer itself about paper-out or an open cover. By method:

- `escpos_tcp` — the connection was made and every byte was written;
- `file` — the job's file was written whole;
- `windows_raw` — the **Windows print queue took the whole job** (Windows accepted the end of
  the document). The Windows queue tells little about a printer's failure, so this is what is
  known when the job is handed over; the printer itself may not have it yet. With
  `"mode": "wait"` the service then **watches the job in the Windows queue** until the wait runs
  out: the job left the queue (or the queue marks it printed / sent to the printer) →
  `printed`; it is still there at the end → `accepted_not_finished`, with the queue's own words
  in `reason_text` when it shows any, for example:

  ```json
  {"schema_version": 1, "outcome": "accepted_not_finished", "job_id": "order-1042",
   "reason_text": "still in the Windows queue: error, offline (\"Printer offline\")"}
  ```

  What the queue says never makes a job `failed` — drivers report such flags unreliably — and
  **the service never removes or cancels a job in the Windows queue**: an `accepted_not_finished`
  job stays there and Windows prints it when it can (a person sees it in the printer's queue
  under its `job_id`, which is the document name the service gives it — never its text). With
  `"mode": "queue"` the service does not look at the Windows queue at all. This is version 1;
  version 2 says more, and can do more: **A printer behind a Windows queue**, above.

  A Windows printer's failure names the Windows call and carries the Windows error number and
  its text, in `reason_text` and in the printer's `last_error`, for example
  `Windows printer "POS-80": OpenPrinterW failed (Windows error 1801): The printer name is
  invalid.` (`device_connect`). A job the Windows queue did not take within `write_timeout_ms`
  is `failed` / `device_timeout`; if the queue had already begun taking it, it may still print
  later — look at the Windows queue before sending it again. While such a call has not returned,
  the next job of that printer fails at once (`device_timeout`) and is not sent.
- `windows_driver` — the same as `windows_raw`: the Windows print queue took the whole drawn
  document, and with `"mode": "wait"` the job is watched in the Windows queue the same way. The
  answer also carries the pages the drawing took:

  ```json
  {"schema_version": 1, "outcome": "printed", "job_id": "order-1042", "pages": 1,
   "skipped": [{"index": 6, "kind": "cut"}]}
  ```

  A document the service had begun is always ended, never cancelled (Windows' "abort the
  document" would erase it from the queue): if drawing fails half-way the job is `failed`
  (`device_write`) and what was drawn may still print. A QR code the driver's page turned out
  too narrow for at print time (the page was not known yet when the job was accepted) fails the
  job `bad_item`; the next such job is refused at once.

The answer about a job on an `@default` printer also names the Windows printer it was handed to
(`"system_printer"`), when that is known by the time of the answer:

```json
{"schema_version": 1, "outcome": "printed", "job_id": "order-1042",
 "system_printer": "POS-80 (redirected 7)"}
```

The reason codes (`reason_code`): `bad_request`, `bad_schema_version`, `unknown_printer`,
`inline_printer_off`, `bad_printer`, `unknown_item`, `bad_item`, `char_not_in_code_page`,
`qr_not_supported`, `queue_full`, `queue_bytes_full`, `stopping`, `browser_request` (all `refused`);
`device_connect`, `address_not_allowed`,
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

Label printers are not in it: they are in **Every printer of the settings** — `GET /v2/printers`, below.

A `windows_driver` printer's entry also shows what its driver said of its page at the last
look or job, and the grid and font the service chose on it — and its capabilities show
`"code_page": "unicode"`, `"code_page_number": 0` (the driver draws the letters), `"cut":
"none"`, `"drawer": false` (the driver's own settings decide):

```json
{"schema_version": 1, "name": "front", "method": "windows_driver", "state": "ready", "queued": 0,
 "capabilities": {"base": "80mm", "chars_per_line": 48, "code_page": "unicode",
                  "code_page_number": 0, "cut": "none", "qr": "native", "drawer": false},
 "page": {"printable_width_px": 576, "printable_height_px": 3200, "printable_width_mm": 72.1,
          "dpi_x": 203, "dpi_y": 203, "cell_width_px": 12, "cell_height_px": 24,
          "font": "Consolas", "font_height_px": 22}}
```

### Every printer of the settings — `GET /v2/printers`

The same printers, and those of labels beside them:

```json
{"schema_version": 2,
 "printers": [],
 "label_printers": [{"name": "shelf", "language": "tspl", "connection": "tcp",
                     "width_mm": 58.0, "height_mm": 40.0}],
 "fonts": ["sans", "sans-bold", "mono", "mono-bold", "Shop.ttf"]}
```

An entry of `printers` has the keys and the values of version 1. Of a label printer there is what the
settings say; whether it can be reached is not known. Both lists are always there, empty where the settings
name none. `fonts` is what the service can draw a label's text with (**A text the service draws**), and those
of one width a receipt's lines (**The letters the service draws**): its own four, and the files of
`fonts_dir` by their names, not yet looked into. New keys may be added to this answer, as to every answer
of version 2.

### One printer, looked at now — `GET /v1/printers/{name}/status?wait_ms=2000`

Looks at the printer now — for a network printer: can a connection be made within the time; for
a folder: can it be written; for a Windows printer: what Windows says of it (for `windows_driver`
also: its driver is asked for its page and the font) — and answers the same object as one entry
of the list. `ready`, `unreachable`, or `unknown` when the look did not
finish in time. For an `@default` printer it is the default printer of this moment, named in
`system_printer`. Some printers take only one connection at a time: a look while such a printer
is printing may say `unknown` or `unreachable`.

A Windows printer is `unreachable` when Windows has no printer of that name, the print spooler
does not answer, or the printer's status shows one of: paused, error, being deleted, paper jam,
paper out, manual feed, paper problem, offline, output bin full, not available, no toner, cannot
print the page, user intervention, out of memory, door open, server unknown, server offline —
or the printer is set to "Use Printer Offline". `last_error` says which. Every other status
(busy, printing, processing, waiting, warming up, power save, toner low, …) is `ready`. These
words come from the driver; a driver may not report them at all.

### The system's printers — `GET /v1/system/printers?wait_ms=5000`

The printers the operating system knows — for a setup page ("choose the printer"): each with
its name (what goes into `printer = "…"`), its driver, its port and whether it is the default
printer (of the user the service runs as):

```json
{"schema_version": 1, "supported": true, "printers": [
  {"name": "POS-80", "driver": "Generic / Text Only", "port": "IP_192.0.2.10", "default": true}
]}
```

On Windows: the computer's local printers and the printer connections of the user the service
runs as. On a build without such a list: `{"schema_version": 1, "supported": false,
"printers": []}`. A list that did not come within the wait is answered `device_timeout`
(HTTP 504), a print spooler that does not answer `device_connect` (HTTP 502).

### Test sheet — `POST /v1/printers/{name}/test?wait_ms=5000`

Prints the printer's name and settings, a ruler of the full width (to check `chars_per_line`),
the Ukrainian alphabet in its code page (letters the page lacks are listed by their codes), the
code page's upper half byte by byte (to check `code_page_number`), every text size, a pair, a
QR code if the printer has QR, and a cut. Answers like a print job.

For a `windows_driver` printer the sheet tells instead what the driver said and what the
service chose — the printable width in millimetres and pixels, the page height and resolution,
the character cell, the font Windows gave and its height, the font asked, the margins — then the
ruler, every Ukrainian letter, every text size, bold, a pair and a QR code: one sheet shows
whether the printer is set up right (the ruler's last digit at the right edge, nothing cut off,
the QR sharp). The driver is asked first, within the wait; if it cannot be, the sheet says why.

For an `@default` printer the answer names the Windows printer the sheet went to
(`system_printer`); a `windows_driver` sheet also has the name on it.

## What it does not do (yet)

- No CUPS, no OPOS. A serial port and a USB printer reached directly only by version 2.
- No check of who sends a job, on this computer or beyond it.
- No named printer models (presets) yet: every capability is set per printer.
- No question about paper after a job: `printed` is that the printer took the bytes. Before a job, only by
  version 2 (**Is the printer ready**). Of a printer behind a Windows queue version 2 says what the queue
  shows (**A printer behind a Windows queue**). Not there yet: the same for the queues of Linux (CUPS); being
  told by Windows of a change instead of looking every 100 ms; the state of a session's redirected printer
  seen by a service that does not run in that session. Bar codes, images, tables and logos only by version 2.
- Nothing survives a restart: queued jobs and job ids are in memory.
- By design, never: a "COPY" mark, a record of what was printed, removing another program's jobs from a
  queue (its own only by `"queue_stuck_job": "cancel"`),
  printing a whole job as one picture (the service draws lines, one after another), putting a logo into a
  printer's memory, a signal to any outside collector.

## To check on paper

CHECKED ON PAPER 2026-12-28, on Windows 10, on two USB printers described in the requests (no settings
file): one of 80 mm with a tape of 58 mm in it, and a cheap one of 58 mm:

- a USB printer without a driver is listed by `GET /v2/system/usb`, and prints;
- a QR code as `native`: on both;
- double height;
- the two sides of a `pair` stand where they should;
- a cut is skipped by the profile of 58 mm;
- a receipt of the service on the narrow tape in the wide printer is whole, the line in the middle and the
  line with the sum in their place (`GS W`);
- the code pages on the test sheet show which page the printer has: on both;
- a QR code printed by the cheap printer is read by a phone;
- the cheap printer has a cutter, and it obeys `"cut": "partial"`;
- `DLE EOT` by USB, one printer: ready `yes`; the cover open `no`, `offline` and `cover_open`; no paper `no`,
  `offline`, `paper_out` and `paper_low`, each time as `printer_answer`;
- `DLE EOT` by USB, the cheap printer: `no_answer`;
- `check_before_print` with the cover open: `not_ready`, nothing sent; the same `job_id` was printed once
  after the cover was closed;
- without the check, with no paper: `printed`, and the printer printed the job when paper was put in;
- the USB cable pulled out and put back between two jobs, `per_job` and `keep_open`: the next job was printed,
  once;
- the USB cable pulled out in the middle of a long raw job: `failed`, `device_write`, a part on paper; it was
  not sent again, and the next receipt was clean;
- the service installed as a Windows service under `LocalSystem` prints by USB without a driver, and through
  the queue of a printer's driver.

What came out otherwise is written where it belongs: **A narrow tape in a wide printer**, **A printer that
does not know the command for a code page** (both above), and a printer whose USB port always says "no
paper".

What the tests cannot tell, and no printer has been asked yet. Each line is one thing to try with a
real printer; write down the model and what came out.

| what | how to try it | what to look at |
|---|---|---|
| a network printer by its address | `/v2/test` and a receipt by `tcp` | it prints |
| a printer on a serial (COM) port | the same by `serial` | it prints |
| a Bluetooth printer | the same by `serial`, its port made as **A Bluetooth printer** says | it prints |
| a printer redirected into a session of a terminal server | the same in the session, with `"@default"` | it prints on the printer of this session |
| what a Windows queue knows of its receipt printer | by `windows_raw`, and once by `windows_driver`: a look and a receipt (`wait_ms` 5000) with the paper out; the cover open; the cable out; the printer switched off; the queue paused by hand; and once with all well | `windows_queue` and `status` of the look, `outcome`, `queue` and `reason_text` of the receipt, each time; how long after the paper was taken out the queue shows it; whether the receipt comes out when all is put right, and once. A queue that shows nothing is a result too: write down the driver and the port |
| the same on a printer redirected into a session of a terminal server | the same looks and receipts in the session, with `"@default"` | the same. It may well show nothing of the printer: from memory |
| a job deleted from the queue | the same with the paper out and `"queue_stuck_job": "cancel"`, another program's job in the queue beside it; then the paper is put in | `cancelled`; the other program's job is there and is printed, ours is not; how much of ours is on paper. That a person's program may delete that person's own job without more rights is from memory |
| the check before a job by the queue | the queue paused by hand, `"check_before_print": true` | `not_ready`, `queue_paused`, nothing in the queue; resumed, the same `job_id` is printed |
| the service under Linux | the same on a Linux computer | it prints |
| a QR code as `raster` and as `bit_image` | `/v2/test` with each | it scans; no white line across it; in the middle; the text after a `bit_image` one has its usual line spacing |
| the line spacing of `bit_image` (`ESC 3 24`) | the same | some printers count the 24 not in dots: gaps or overlapping in the picture |
| a picture on a printer whose `dots_per_line` is not a multiple of 8 | a QR code as large as the paper | the picture's bytes pass the edge by up to 7 blank dots: nothing is wrapped or shifted |
| a bar code as `native` | items with a short and a long number | it scans; a long one (module 1): `GS w` often takes only 2 to 6, and a printer that passes over the 1 prints it wider than the paper, or not at all |
| a bar code as `raster` | the same | it scans, the short one and the long one |
| the small font | a `condensed` line of 42 (58 mm) or 64 (80 mm) characters | it takes exactly one line; else set `chars_per_line_condensed` |
| `beep` as `bel` and as `esc_b` | a job with `"beep": true` | it beeps, and `ESC B` leaves no letters on paper |
| the density | `gs_paren_k` with -6 and 8, `dc2_hash` with a small and a large number | the darkness changes and nothing is printed for the command; the ranges are from memory, not from a printer's manual |
| enlarged letters (`GS !`) | a `text` with `width` and `height` 1, 2, 3 and 8, with `condensed` and without | the size grows each time; one that stops growing: set `max_text_scale`; the text after it is of the usual size |
| underlined and inverse text (`ESC -`, `GS B`) | a `text` with each, then both, then a plain one | the plain one is plain again. With both many printers leave the line out: from memory |
| the letters the service draws | on the small printer of 58 mm that has only the page `cp866`: `/v2/test`, then a receipt with a `pair`, a `table` with some cells bold, a `condensed` line, a double one and a `rule`, with `"unencodable": "draw"` and with `"text": "service"`; the second once more on 80 mm, by the network and by a serial port | the drawn line of the sheet is right; the letters can be read at the usual size and in the small font (9 dots wide); the columns of the table stand under one another, also where drawn and printed lines follow each other; no white line between two drawn lines that touch, and no gap where one ends; how long the receipt takes beside the same one in the printer's own letters |
| a table with some cells bold (`ESC E`) | the example of **Tables** | the columns stand under one another: bold letters are as wide as the others |
| an image | a PNG as wide as the paper and one twice as wide, on the left, in the middle, on the right | sharp, no white line across it, at its place; how long a high one takes |
| a stored logo by `fs_p` | put two logos into the printer with its maker's program, print `number` 1 and 2 | `FS p n 0` is sent: `1C 70 01 00`, `1C 70 02 00` |
| a stored logo by `gs_paren_l` | the same | `GS ( L`, function 69, is sent: `1D 28 4C 06 00 30 45 kc1 kc2 01 01`. The two key codes are from memory, nobody has seen them work: number 1 is `20 20`, 2 is `20 21`, 95 is `20 7E`, 96 is `21 20` (counted up from two spaces, the second one first). The maker's program shows under which two characters it keeps a logo |
| a logo in the middle | the same | some printers do not move a stored logo by `ESC a` |
| enlarged and inverse text by `windows_driver` | the same texts | white letters on black legible in the driver's font |
| a kept serial port that fails at the first byte (Windows) | pull the adapter out and put it back between two jobs with `keep_open` | the printer may get `ESC ESC @`: is there a stray `@` in front of the receipt |
| the other answers to `DLE EOT` | a look with `"status": "dle_eot"`: little paper; switched off | `reasons` are the truth each time. These bits are still from memory of Epson's table (the table is in `rust/print-service/src/status.rs`) |
| how long a slow printer takes to answer `DLE EOT` | the same look, several times: at rest, right after a long receipt, and while it prints one that another program sent | the time each look takes. The service waits 500 ms for an answer: a printer that needs more is `no_answer`, and is then printed to without being known to be ready |
| a printer that does not know `DLE EOT` | the same look, then a receipt | nothing on paper for the question |
| the lines of a serial cable | a look with `rts_cts`, then with `dtr_dsr`: the printer on, off, the cover open | `offline` when it is off or takes no data |
| a USB printer on Windows | `GET /v2/system/usb`, then a receipt, then a long one | listed and printed on 2026-12-28 (above); the rest of this line is open: it is listed with its serial number (of a printer that is a part of a larger device, too), its socket, maker and model; the socket stays the same after a restart; it prints. How Windows' driver behaves is from memory, and so are the lines below |
| two programs and one USB printer (Windows) | another program prints to it by its Windows queue during a job of the service | `device_busy` or both print, but never a mixed receipt |
| a USB printer that takes nothing (Windows, Linux) | a long receipt with the cover open; close it after the answer | `device_timeout` after `write_timeout_ms`, the service goes on; nothing of the old job comes out later but what the printer had |
| a USB printer pulled out: another socket, nothing connected | with `keep_open`: a receipt; pull the cable out, put it into another socket, a receipt; pull it out, and a receipt with nothing connected | each receipt is printed once and whole, at once (Windows: no stray `@` in front of it); with nothing connected `device_connect`, in a second and not after `write_timeout_ms` |
| a kept USB printer that is only switched off | the same with the printer's switch instead of the cable | the same answers; a printer that stays connected when it is off: `device_timeout` |
| a kept USB printer that cannot tell its port status (Windows) | three receipts with `keep_open`, the service's log beside them | the log does not say "opening it again" for each one: then the printer cannot tell, and is opened anew every time, which costs a moment and nothing else |
| the last piece of a job (Linux) | a short receipt; pull the cable out in the moment it is sent, several times | `printed` with nothing on paper is possible and cannot be told by the service; how often it happens |
| one USB printer in two descriptions | with `keep_open` a receipt by the serial number, then one by the two numbers alone; then the other way round | `usb_described_twice`, and the text names the first description |
| a USB printer with an interface of the maker's own kind (Linux) | `lsusb -v` of an old EPSON (`04b8:0202`), `GET /v2/system/usb` | it is listed when `/dev/usb/lp*` is there, and prints |
| the port status of a USB printer | a look: all well; without paper; the cover open | `reasons` are the truth, or it always says `yes`; the meaning of the bits is from memory of the USB printer class |
| the Linux driver `usblp` | the same on a Linux computer; `lsusb` beside it | the numbers of its calls (`LPGETSTATUS` is `0x060B`) and the files read in `/sys` are from memory |
| a bar code with runs of digits, as `raster` | `A1234567`, `12345B`, `A12B` | it scans to the same data (which digit of an odd run stays outside the pairs is from memory of the standard's annex; the code is right either way) |
| the length of a driver's page | a long receipt by `windows_driver` | one page or several; what is fed at the end |
| condensed lines by `windows_driver` | a `condensed` line | legible in the font the driver gives |
| a label in TSPL and one in ZPL | the example of **Labels**, on a printer of each language | it prints, at its size and in its place, and the next label begins where it should. No label has been printed yet: the commands are from the makers' manuals, and the lines below are what those do not say, or what other makers' printers may do in another way |
| Ukrainian letters on a label | a `text` with `Її щастя ґанок` in each font the printer has; TSPL with `cp1251`, `cp866` and `utf8` | which of them have the letters |
| a double quote and `^`, `~`, `_` on a label | a `text`, a `code128` and a `datamatrix` with each of them | they are printed and read as they are. TSPL's quote (`\["]`) is sure in a text (the manual, and another program in the field) and is in the manual for QR codes; for bar codes, `DMATRIX` and `PDF417` it is a guess |
| a loaded font | load one to a TSPL printer and one to a ZPL printer, `flash` and `ram`; switch the printer off and on; a `text` with `Її щастя ґанок` in it, in TSPL with `cp1251` and `utf8`; `delete` it | і, ї, є and ґ are printed, at the size asked; the `flash` one is still there, the `ram` one and the deleted one are not |
| what follows a loaded font (TSPL) | a label at once after the font, by the same connection and by a new one | it is printed: the manual names nothing that has to come after the bytes of `DOWNLOAD`, and the service sends nothing |
| the case of a font's name | a font loaded as `SANS.TTF`, named `sans.ttf` in a TSPL text | whether it is found. The manual says that names are told apart by it, which is why only capitals are loaded |
| a loaded font in ZPL | the same font by `size_pt` and by `height_mm`, one line and wrapped | the guide's example writes the name in `~DY` with `.TTF`, its table without: is it found as `E:SANS.TTF`; whether an older printer takes the binary form; whether a large font can be wrapped (`^FB`) |
| the lines of a loaded font | a wrapped `text` with `size_pt` and `lines` | the last line is there, or how much higher than its points a line of this font is |
| a text the service draws | on a TSPL and on a ZPL printer: `Їжак, ґава, єдність, зʼїзд` with `"render": "service"`, in `sans` and `sans-bold`, 10 points; the same in 6, 7 and 8 points at 203 dpi; one of two lines with `width_mm`, turned by 90 | the letters are right and even; which of the small sizes can still be read, and whether bold is the better one there; how much longer the label takes than one of the printer's own letters |
| a picture on a label (TSPL `BITMAP`) | an `image` whose width is no multiple of 8 dots | black on white, and no black strip at its right edge. In the manual a dot is black when its bit is 0; a printer of another make may have it the other way |
| a large picture on a ZPL label | an `image` of more than 99 999 bytes (at 600 dpi) | no white line where its parts meet |
| a QR code on a label | one of Latin letters, one with Ukrainian ones, one with two lines | a phone reads the same. TSPL: `M2` in the command, without which the manual promises the old kind of code: does a printer of another make take it. ZPL: whether the bytes come out as UTF-8 beside `^CI28` |
| a QR code with Ukrainian letters **and** a double quote (TSPL) | `"Чай" 1` | a phone reads it whole, its last sign too. The count before the data has the quote as one byte, and it is sent as `\["]`: whether the printer counts before it takes that for a quote or after, its manual does not say |
| a GS1 DataMatrix, and a GS (`\u001d`) in one | the example of **Labels**, and a real mark with two separators | a scanner that shows control characters has FNC1 at the beginning and GS between the values; the program that checks marks accepts it |
| `gs1_128` | `0104820000000014` + `10A1`, and one with a separator | it is read as GS1-128. The sets are switched by the service: TSPL `128M`, as in the manual's example; ZPL `>;`, `>5`, `>6` and `>8` in a `^BC` that switches nothing itself |
| `itf14`, `code93`, `pdf417` | one of each | they are read. ZPL: a `\` in a `pdf417`, which is written twice, comes out once |
| a wrapped text | a long `text` with `width_mm`, in the three `align`, turned, with too few `lines` | where it is broken, how far apart the lines are (TSPL gets the height of the font for each line: is the last one there), and what happens to the rest; ZPL: a `\` is printed once |
| a turned item | a `text`, a `barcode` and an `image` with each `rotate`, at one place | which corner stays at the place: TSPL seems to turn a text round it, ZPL keeps the top left one of what comes out. `pdf417` in TSPL is turned the other way round by its manual: is it clockwise here |
| the offset, both ways | `offset_x_mm` and `offset_y_mm` of 5 and of -5, `direction` 0 and 1 | where the label goes. A TSPL printer that does not know `SHIFT`, or only with one number |
| the settings of a label | each `after_print`, `cut` `full` and `partial`, `cut_every` 2 with 6 `copies`, each `print_mode`, each `density` and `speed` | they do what they say. ZPL: `~SD` inside a label and the numbers of `^PR` are from memory |
| the test label | `POST /v2/label/test` on a large stock (100 × 60 mm) and on a small one (30 × 20 mm), in both languages, with a loaded font | everything in the table of **A test label** is on the large one and inside the frame, and nothing upon another thing; the small one has the lines whole. TSPL: whether the printer takes a `CODEPAGE` between two `TEXT` of one label: the manual's text on it was not at hand, and a printer that takes only one page for a label prints the three lines alike. ZPL: how wide the letters of font `0` are, and whether the QR code is by 10 dots lower than told, are from memory |
| a batch of 50 labels | 50 `records` with a number in each, on the printer's usual connection; one more over the slowest one there is | all the numbers are there, each once and in their order: nothing lost, nothing doubled. How long a label takes, against `label_time_ms` |
| a batch that is cut | `after_print` `cut` with `cut_every` 5, 20 `records` | whether the printer counts the labels from record to record or begins anew with each |
| a label on black marks and on a continuous tape | `media` `black_mark`, then `continuous` with `feed_mm` | it stops at the mark; the fed paper is there |
| a program that calls version 1 from Windows PowerShell 5.1 with `-Method Post` and no body | `Invoke-RestMethod` without `-ContentType` | Windows PowerShell 5.1 sends a form type on a POST without a body: from memory, to confirm on the operator's PC (it is then refused `browser_request`) |
