-- 059 — cash_rounding_settings: how a register's cash console rounds a cash receipt (the planner's
-- ruling of 2026-12-25 on the National Bank's resolution No. 25 of 2018-03-15, as amended by
-- No. 115 of 2025-09-08)
--
-- WHY
-- ---
-- Two rules are in force, each conditional on the coins the till has. Point 4: no coins under 10
-- kopecks - the cash total of a receipt and of a return is rounded to 10 kopecks (an ending of 1-4
-- down, 5-9 up). Point 4-1 (since 2025-10-01): no 10-kopeck coins either - by the table to a whole
-- or a half hryvnia (1-24 down to 00, 25-49 up to 50, 51-74 down to 50, 75-99 up to 00). Which
-- coins a till has only the shop knows, so a register chooses:
--   TEN   - point 4, to 10 kopecks;
--   FIFTY - point 4-1, the table;
--   NONE  - the console sends no rounding (the till has small coins).
--
-- WHO READS IT
-- ------------
-- `db::repositories::cash_rounding_settings::get` - called by the cash console of the admin UI
-- when a page or a posted form of a register is handled (a pool read BEFORE the ingress is called
-- and outside any write transaction), and by the register's settings page. Never by the ingress or
-- the write path: a cash-register program computes the rounding of its own receipts and states it
-- (`cash_rounding_kopecks`).
--
-- WHO WRITES IT
-- -------------
-- `admin_w4_z0::set_cash_rounding_by` only - called by `prro admin set-cash-rounding` and by the
-- register's settings page of the admin UI (one implementation, two entries), in one short
-- `BEGIN IMMEDIATE` transaction with its audit row `ADMIN_FN_CASH_ROUNDING_SET`.
--
-- ROWS
-- ----
-- No row = TEN (the default) - existing registers included. The setting applies from the next
-- receipt of the console, an open shift or not. A cash return of the whole of a rounded sale is
-- rounded by what that sale was, whatever the setting.
--
-- NUMBER
-- ------
-- 059 - the next free number. Additive: one new table; no existing row changes. Never edit this
-- file once applied (sqlx checksums).

CREATE TABLE cash_rounding_settings (
    fiscal_number TEXT PRIMARY KEY REFERENCES fiscal_number_config(fiscal_number),
    mode          TEXT NOT NULL CHECK (mode IN ('TEN', 'FIFTY', 'NONE')),
    -- When it was last changed (RFC 3339, UTC).
    updated_at    TEXT NOT NULL
) STRICT;
