-- 044 — scheduled_z: a register's daily Z report at a time of day (operator ruling 2026-12-09)
--
-- WHY
-- ---
-- "A time per register in the admin, can be turned off — in addition to the mandatory Z after
-- 24 h." A shop that closes at 22:00 wants its shift closed at 22:00 every day even when nobody
-- presses Z, not 24 h after it was opened.
--
-- WHO READS IT
-- ------------
-- The EXISTING automatic Z (`services::write_path::auto_z`, the supervisor's auto-Z tick): on
-- each tick it now closes a register's open shift when EITHER the 24 h limit is reached (as
-- before, unconditional) OR this schedule is on and its time of day has come since the shift
-- was opened. Same synthetic Z, same idempotency key per shift (one Z per shift whatever the
-- reason), same write path. Read outside any write transaction (a pool read in the tick).
--
-- WHO WRITES IT
-- -------------
-- `admin_w4_z0::set_scheduled_z_by` only — called by `prro admin set-scheduled-z` and by the
-- register's settings page of the admin UI (one implementation, two entries), with its audit
-- row `ADMIN_FN_SCHEDULED_Z_SET`.
--
-- ROWS
-- ----
-- No row = no schedule (only the 24 h rule). A row with `enabled = 0` keeps the last time so it
-- can be turned back on. `at_minute` is minutes after midnight, KYIV wall-clock time (the time
-- printed on the shop's receipts; DST handled when the instant is computed).
--
-- NUMBER
-- ------
-- 044 — the next number free in both migration sets (main ends at 043, secure at 043). Never
-- edit this file once applied (sqlx checksums).

CREATE TABLE scheduled_z (
    fiscal_number TEXT    PRIMARY KEY REFERENCES fiscal_number_config(fiscal_number),
    at_minute     INTEGER NOT NULL CHECK (at_minute BETWEEN 0 AND 1439),
    enabled       INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    -- When it was last changed (RFC 3339, UTC).
    updated_at    TEXT    NOT NULL
) STRICT;
