-- 048 — print_settings: a register's receipt-printing settings (receipt printing, slice B1)
--
-- WHY
-- ---
-- The admin print page (`admin_ui::print`) and the print block handed to the register software
-- (`services::printable`) print with the register's own paper width, card-slip choice and
-- footer text; the cash console opens the print page by itself when the register asks for it.
--
-- WHO READS IT
-- ------------
-- `db::repositories::print_settings::get` only — called by `services::print_view::register_print`
-- (THE register profile of every printed form) and by the admin UI (the settings form, the
-- console's result). Pool reads outside any write transaction.
--
-- WHO WRITES IT
-- -------------
-- The register's settings page of the admin UI (`POST /kasa/:fn/nalashtuvannia/druk`), through
-- `print_settings::upsert` in one short `BEGIN IMMEDIATE` transaction together with its audit row
-- `ADMIN_FN_PRINT_SETTINGS_SET`.
--
-- ROWS
-- ----
-- No row = the defaults (the narrow paper — operator decision D1, `prro_print::Paper::DEFAULT` —
-- no auto-print, card-slip block on, no footer). `paper_width_mm` is the roll as the shop calls
-- it: 57 (the 57/58 mm roll) or 80. `footer_text` is at most 5 lines of at most 64 characters,
-- lines separated by LF (checked by the writer; the length CHECK below is the table's own bound).
--
-- NUMBER
-- ------
-- 048 — main holds 044, 046 and 047; 045 is taken by an open change. Additive: no existing table
-- is touched. Never edit this file once applied (sqlx checksums).

CREATE TABLE print_settings (
    fiscal_number      TEXT    PRIMARY KEY REFERENCES fiscal_number_config(fiscal_number),
    paper_width_mm     INTEGER NOT NULL CHECK (paper_width_mm IN (57, 80)),
    console_auto_print INTEGER NOT NULL CHECK (console_auto_print IN (0, 1)),
    show_slip          INTEGER NOT NULL CHECK (show_slip IN (0, 1)),
    footer_text        TEXT    NOT NULL CHECK (length(footer_text) <= 330),
    -- When it was last changed (RFC 3339, UTC).
    updated_at         TEXT    NOT NULL
) STRICT;
