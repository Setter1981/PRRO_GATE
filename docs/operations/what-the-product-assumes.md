# What the product assumes about its surroundings

The gateway (`prro`) and the print service (`print-service`) protect themselves only as far as this
page says. The rest is up to whoever installs them.

## This computer is trusted

- **The gateway.** As installed, a register's listener answers this computer only and asks no key: any
  program here may issue receipts. A web page may not (`Origin` and `Host` are checked).
- **The print service** listens at `127.0.0.1` and has no key at all: any program that reaches its port
  prints. Web pages may call only if the settings name them (`allowed_origins`).
- **On a terminal server every user shares `127.0.0.1`**, and the key is not required there either; the
  installer does not ask. So **every user of such a server can call the register**: issue receipts,
  close the shift. To require a key on this computer too: `prro admin set-caller-key-required <FN> on`,
  or the card «Доступ з мережі» — off until somebody turns it on. The print service runs in each
  user's session, but another user's session can reach its port.

## The network

- Other computers may call a register only after `set-network <FN> on`, and then always with a key.
- That entrance is **plain HTTP** unless HTTPS is turned on for the register: the receipts and the
  key can be read on the way. Closed network only, or HTTPS (`admin-runbook.md`, 6d.10–6d.12).
- The admin page and the control channel answer this computer only; no setting changes that.
- The collector's address (`[telemetry] url`) must be `https://`; `http://` is taken only for a
  collector on this computer. The update manifest is `https://` only, and a new version is signed.
- The print service told to listen beyond this computer lets every program of that network print.
  It speaks plain HTTP. Let the firewall choose who reaches it.

## The admin PIN

- The page has a factory PIN, the same in every copy, until the first sign-in changes it. Sign in and
  change it right after the installation: until then any user of the computer can.
- Five wrong entries lock the sign-in for five minutes. A page left open does not keep its session.
- Whoever may write the database needs no PIN: the command line asks none.

## The program's and the data's folders

- **The data folder** holds the ledger, the cashiers' keys and their passwords (hidden, not
  encrypted). Whoever reads it can sign as the cashier. On Windows the kit leaves it to SYSTEM and
  Administrators; on Linux the databases are the service user's own (`0600`), and the folder should be
  too. Copies of the database need the same care.
- **The program's folder** must be writable by administrators only: the service runs what lies there
  with its own rights. The Windows kit makes services only from `Program Files`, and the installer
  refuses data that an ordinary user has put in place beforehand.

## What the print service will and will not connect to

A request may describe its printer, so a caller chooses where bytes go. Whatever the caller, a request
may not describe

- a network printer that is this computer itself or a link-local address (judged after the name is
  resolved; `allow_local_described_printers`, for tests, lifts it);
- a Windows printer of another computer, `\\server\printer`;
- a folder to write files into (`allow_file_connection` lifts it).

A printer named in the service's settings may be any of these: the settings are the installer's word.
Any **other** address of the network may be described and will be connected to. To print only to the
named printers set `allow_described_printer = false` (`allow_inline_printer` is off already).
