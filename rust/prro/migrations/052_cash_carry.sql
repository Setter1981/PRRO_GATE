-- 052 — cash_carry_settings + shifts.opening_cash_mode: a register's cash in the drawer across
-- shifts (operator decision 2026-12-14)
--
-- WHY
-- ---
-- Until now every new shift opened with the previous shift's closing drawer (the carry, operator
-- decision 2026-07-10): the X / Z "готівка у сейфі", the cash-out guards (a cash return, a service
-- withdrawal, a card cash-out must not exceed the drawer) and the admin pages counted yesterday's
-- leftover. WebCheck does not: its drawer is the shift's own cash (cash sales − cash returns +
-- service in − service out − card cash-outs; 0 with no open shift), and the cashiers record the
-- morning float with a service deposit. The pilot's cashiers work that way and the parallel run
-- compares one to one with WebCheck, so a register now chooses:
--   CARRY — the new shift opens with the previous shift's closing drawer (as before);
--   RESET — the new shift opens with 0 (like WebCheck).
--
-- WHO READS IT
-- ------------
-- `db::repositories::cash_carry_settings::get` — called by `services::cash_ledger::
-- opening_for_new_shift` when a SHIFT_OPEN is acquired (online and offline alike; a pool read
-- BEFORE the write transaction), and by the admin settings page. `shifts.opening_cash_mode` is read
-- by `services::cash_ledger::reconcile_opening_anchor` (the invariant scan's cash-anchor check),
-- which re-derives every shift's opening under the mode the shift was opened in.
--
-- WHO WRITES IT
-- -------------
-- `cash_carry_settings`: `admin_w4_z0::set_cash_carry_by` only — called by `prro admin
-- set-cash-carry` and by the register's settings page of the admin UI (one implementation, two
-- entries), in one short `BEGIN IMMEDIATE` transaction with its audit row
-- `ADMIN_FN_CASH_CARRY_SET`. `shifts.opening_cash_mode`: written once, when the shift row is
-- created (`shifts::insert_created_in_mode_tx`, the write path's shift open), together with the
-- opening it decided — never updated.
--
-- ROWS
-- ----
-- No `cash_carry_settings` row = RESET (the default, like WebCheck) — existing registers included.
-- The setting applies from the NEXT shift open: a shift already open keeps the opening it got.
-- `shifts.opening_cash_mode` is the mode the shift was opened in; every row that exists when this
-- migration runs was opened under the carry (the only behaviour before it), hence the DEFAULT
-- 'CARRY' the existing rows take. The closing drawer is still stored on every close by a closing
-- document (`shifts.cash_balance_kop`); only its use as the next opening depends on the mode.
--
-- NUMBER
-- ------
-- 052 — the number assigned to this change; lower free numbers belong to other branches (sqlx
-- applies a missing lower version after a higher one). Additive: one new table and one new column
-- with a default; no existing row changes meaning. Never edit this file once applied (sqlx
-- checksums).

CREATE TABLE cash_carry_settings (
    fiscal_number TEXT PRIMARY KEY REFERENCES fiscal_number_config(fiscal_number),
    mode          TEXT NOT NULL CHECK (mode IN ('CARRY', 'RESET')),
    -- When it was last changed (RFC 3339, UTC).
    updated_at    TEXT NOT NULL
) STRICT;

ALTER TABLE shifts ADD COLUMN opening_cash_mode TEXT NOT NULL DEFAULT 'CARRY'
    CHECK (opening_cash_mode IN ('CARRY', 'RESET'));
