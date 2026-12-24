-- 058 — register_listeners: a register's listener made on the settings page (operator requirement
-- 2026-12-23: "installed it, opened the web interface, added a register - on the fly")
--
-- WHY
-- ---
-- A register is served to the cash-register program through a listener — an address and a port of
-- its own. Until now a listener could only be written into the config file's [[listeners]], which
-- the service reads at its start: a register added on the settings page was "added", and nothing
-- could reach it until a person edited the file and restarted the service. A listener kept here is
-- made with the register, starts serving while the service runs and comes back at every start.
--
-- WHO READS IT
-- ------------
-- `runtime::page_listeners` — the ONE place that puts the config file's listeners and these rows
-- together: at the start, at every look of the registry watch loop, by the settings page, the
-- gateway page, the diagnostics and the cash console of the admin UI, and by the guard of the
-- payment forms a listener depends on (`admin_w4_z0::rs2_fns`). Never by the write path.
--
-- WHO WRITES IT
-- -------------
-- `admin_w4_z0::save_listener` only — reached from "Нова каса" and `prro admin add-fn`, from the
-- register's settings page and `prro admin set-listener` — in one short `BEGIN IMMEDIATE`
-- transaction with its audit row `ADMIN_FN_LISTENER_SET`.
--
-- ROWS
-- ----
-- No row = no page-made listener: every existing register is served exactly as before, by the
-- config file. The config file wins: a row of a register the file already serves, or on a port the
-- file already uses, is refused when it is written, and skipped at the start (with an Error audit
-- row) — a row never stops the gateway from starting. `listen_addr` is a loopback address: the
-- code writes 127.0.0.1 and refuses to bind any other row. The port is unique here; `kind` is
-- text without a list, so that another kind of listener needs no rebuild of the table (a kind
-- this program does not know is skipped the same way).
--
-- NUMBER
-- ------
-- 058 — the next free number. Additive: one new table; no existing row changes. Never edit this
-- file once applied (sqlx checksums).

CREATE TABLE register_listeners (
    -- The register served; its listener goes with it, and never keeps it from being deleted.
    fiscal_number TEXT PRIMARY KEY
                  REFERENCES fiscal_number_config(fiscal_number) ON DELETE CASCADE,
    -- The listener's kind, spelled as in the config file's `type`: 'rest_http' today.
    kind          TEXT NOT NULL CHECK (length(kind) > 0),
    listen_addr   TEXT NOT NULL CHECK (length(listen_addr) > 0),
    port          INTEGER NOT NULL UNIQUE CHECK (port BETWEEN 1024 AND 65535),
    -- When it was last changed (RFC 3339, UTC).
    updated_at    TEXT NOT NULL
) STRICT;
