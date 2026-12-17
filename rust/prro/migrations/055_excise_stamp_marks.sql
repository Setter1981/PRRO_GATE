-- 055 — excise_stamp_marks: the ledger of excise stamps sold and returned (operator decisions
-- 2026-12-16), step S1 — record and observe only
--
-- WHY
-- ---
-- An excise stamp (`items[*].excise_stamps` of a receipt) is scanned once in its life: in a shop
-- when the bottle is sold, in a restaurant when the first portion is poured (later portions carry
-- no stamp). The operator's rule: a SALE carrying a stamp already sold in an EARLIER receipt is to
-- be refused — the tax service does not check it. The scope of "already sold" is every register
-- of this gateway, but a test register and a production register never see each other's stamps.
-- A RETURN that carries a stamp releases it (a return is never judged); a return WITHOUT a stamp
-- (an opened bottle) releases nothing.
--
-- This table is the ledger that rule reads. In this step nothing is refused: a sale whose stamp
-- is held by an earlier receipt is issued as before and leaves one audit row
-- (`EXCISE_STAMP_RESALE_OBSERVED`) naming the earlier receipt; the refusal is the next step.
--
-- WHO WRITES IT
-- -------------
-- `services::write_path::stage_acquire` only (`excise_stamp_marks::insert_marks_tx`), in the one
-- transaction that mints a SALE / RETURN document, right after its PREPARED row. Nothing else
-- writes here: boot recovery, the backlog drain, operator completion and the `NotAcceptedOffline`
-- rollback leave this table alone — whether a mark counts follows its document's state by itself
-- (`excise_stamp_marks::document_mark_counts`), so there is no stored "released" flag to keep in
-- step.
--
-- WHO READS IT
-- ------------
-- `stage_acquire` (`excise_stamp_marks::holding_mark_tx`, before the local number is allocated —
-- the place of the next step's refusal): the rows of one `(scope, stamp)`, oldest first; a row
-- that COUNTS moves the number of holders — SOLD / SEEDED add one, RETURNED / RELEASED take one
-- away, never below none; held iff a holder is left. A SOLD row counts while its sale holds (in
-- flight included), a RETURNED row only once its return is issued, neither once the operator ruled
-- its document not accepted (`chain_superseded_at`), RELEASED / SEEDED always. An
-- index search plus primary-key lookups, never a walk of `fiscal_documents`. The invariant scan
-- (ES-1 / ES-2) checks the table against the documents.
--
-- ROWS
-- ----
-- `mark_id` — the order marks were minted in (one SQLite writer). `scope` — the register's
-- `fiscal_number_config.fiscal_mode` when the mark was minted, the same literals ('test' /
-- 'prod'; a register's mode is never changed). `stamp` — as given, 1 to 64 characters, no control
-- character (no NUL: SQLite's `length` stops at a NUL, so the bytes are searched for one); no shape
-- CHECK, history and imports carry older shapes. `kind` — SOLD (a sale), RETURNED (a return),
-- RELEASED (a future operator action), SEEDED (a future history import); nothing writes the last
-- two yet, they are in the CHECK now because changing a CHECK means rebuilding the table.
-- `admitted_over_mark_id` — the holding SOLD / SEEDED mark a sale was let past (observation).
-- `created_at` — when the mark was minted (for the marks below, when their document was).
--
-- BACKFILL
-- --------
-- One mark per distinct stamp of every SALE (SOLD) / RETURN (RETURNED) document already in the
-- ledger, in the documents' creation order (`rowid`), read from the stored converted payload
-- (`payload_json`, `$.items[*].excise_stamps`). It must not be able to fail — a failed migration
-- is a gateway that does not start: a payload that is not JSON, an `items` or `excise_stamps` that
-- is not a list, a line that is not an object, a stamp that is not text, empty, longer than 64
-- characters or holding a control character is skipped (the same rule as the CHECK, the write
-- path's `excise_stamp_marks::markable` and the invariant scan's), and `INSERT OR IGNORE` absorbs
-- a stamp given twice in one document.
--
-- NUMBER
-- ------
-- 055 — the number assigned to this change; 053 is reserved by an already designed change, 054 is
-- `excise_sale_settings`. Additive: one new table and its index; no existing row changes. Never
-- edit this file once applied (sqlx checksums).

CREATE TABLE excise_stamp_marks (
    mark_id               INTEGER PRIMARY KEY,
    scope                 TEXT    NOT NULL CHECK (scope IN ('test', 'prod')),
    stamp                 TEXT    NOT NULL CHECK (length(stamp) BETWEEN 1 AND 64
        AND instr(CAST(stamp AS BLOB), x'00') = 0
        AND stamp NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || '-' || char(159) || ']*')),
    kind                  TEXT    NOT NULL CHECK (kind IN ('SOLD', 'RETURNED', 'RELEASED', 'SEEDED')),
    document_id           BLOB    CHECK (document_id IS NULL OR length(document_id) = 16)
        REFERENCES fiscal_documents(document_id) ON DELETE RESTRICT,
    fiscal_number         TEXT    NOT NULL REFERENCES fiscal_number_config(fiscal_number),
    admitted_over_mark_id INTEGER,
    created_at            TEXT    NOT NULL DEFAULT (CURRENT_TIMESTAMP),
    -- A document's marks (SOLD / RETURNED) name it; an operator's or an import's do not.
    CHECK ((kind IN ('SOLD', 'RETURNED')) = (document_id IS NOT NULL)),
    UNIQUE (document_id, stamp)
) STRICT;

CREATE INDEX ix_esm_scope_stamp ON excise_stamp_marks (scope, stamp, mark_id);

INSERT OR IGNORE INTO excise_stamp_marks
    (scope, stamp, kind, document_id, fiscal_number, created_at)
SELECT CASE c.fiscal_mode WHEN 'test' THEN 'test' WHEN 'prod' THEN 'prod' END,
       s.value,
       CASE fd.doc_type WHEN 'SELL' THEN 'SOLD' WHEN 'RETURN' THEN 'RETURNED' END,
       fd.document_id,
       fd.fiscal_number,
       fd.created_at
FROM fiscal_documents fd
JOIN fiscal_number_config c ON c.fiscal_number = fd.fiscal_number
JOIN json_each(
         CASE WHEN json_valid(fd.payload_json) THEN
             CASE WHEN json_type(fd.payload_json, '$.items') = 'array' THEN fd.payload_json END
         END,
         '$.items') AS it
JOIN json_each(
         CASE WHEN it.type = 'object' THEN
             CASE WHEN json_type(it.value, '$.excise_stamps') = 'array' THEN it.value END
         END,
         '$.excise_stamps') AS s
WHERE fd.doc_type IN ('SELL', 'RETURN')
  AND s.type = 'text'
  AND length(s.value) BETWEEN 1 AND 64
  AND instr(CAST(s.value AS BLOB), x'00') = 0
  AND s.value NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || '-' || char(159) || ']*')
ORDER BY fd.rowid, it.key, s.key;
