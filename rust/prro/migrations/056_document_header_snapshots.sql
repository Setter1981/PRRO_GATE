-- 056 — document_header_snapshots: the header of an issued document is kept with the document
-- (PRRO_GATE-y1j.7, the remaining part; operator 2026-12-20: the name and the address as at the
-- moment of issue)
--
-- WHY
-- ---
-- The signed bytes of a document carry neither the business's name, the point's name and
-- address, both tax numbers nor the test mark (`<DAT>` holds FN, TN, ZN and DI only), so the
-- printed form read them from the register's CURRENT settings (`print_view::
-- FROM_CURRENT_SETTINGS`); they name a tax group by its number, and the form read its letter
-- from the current tax table. Latent while no path edits them after registration; live the day
-- a register-edit path appears. From this migration on, every document names the header it was
-- issued under, and a document minted by the write path the tax letters too.
--
-- ROWS
-- ----
-- `document_header_snapshots`: one row per distinct header of a register, content-addressed by
-- its TEXT (`UNIQUE (fn, payload_json)` — the text is small, no hash column). `payload_json` is
-- one JSON object, keys sorted: `address`, `letters`, `org_name`, `point_name`, `tax_number`,
-- `test_mode`, `v` (= 1), `vat_number` — the register's `org_address`, its tax letters,
-- `org_name`, `point_name`, `tax_number`, `fiscal_mode = 'test'`, the format version and
-- `vat_payer_inn`, as stored (an unset value is `null`). `letters` is an object group number →
-- letter of every group of the register's tax table, deactivated ones included, or `null` = not
-- recorded. ONE Rust function writes the format
-- (`db::repositories::document_header_snapshots::canonical_text`); the backfill below builds the
-- same object in SQL.
--
-- `fiscal_documents.header_snapshot_id`: the header a document was issued under. Written only
-- where a `fiscal_documents` row is minted — `stage_acquire` (every ingress document, the lazy
-- offline-session BEGIN and the never-left re-issue included) and the drain's offline-session END
-- — in the transaction that mints the row, from the register's settings read in that
-- transaction and the letters read before it; never changed after (a retry or a recovery never
-- re-reads it).
--
-- The tax LETTERS: the tax table (`tax_groups`) is in the secure database, out of reach of this
-- migration and of the main write transaction. `stage_acquire` already reads it before its write
-- transaction for every document (the tax snapshot); that same one read gives the letters it
-- records. The drain's offline-session END has no secure database and no tax rows: it records
-- none (`null`). The backfill below records none either; for such a document the print reads a
-- letter by the group's number from the current table, which only deactivates a removed group
-- and never rewrites a letter (`print_view::FROM_CURRENT_SETTINGS`).
--
-- BACKFILL
-- --------
-- One snapshot per register that holds documents, from its CURRENT settings, letters not
-- recorded (`null`), and every existing document of that register points to it. True to the
-- moment of issue because no path of the
-- product has edited these values after registration so far (`fiscal_number_config::
-- update_org_metadata` has no caller; the tax numbers and the mode have no edit path at all).
-- The same holds after a way back and a later way forward again: the documents an older program
-- issued in between were issued under the same, unedited, settings.
--
-- The text `json_object` builds here is meant to equal the Rust text of the same content, but
-- need not be byte-equal: two rows of one register with the same content are harmless —
-- deduplication is an economy, not an invariant; a document reads its own row by id (pinned by
-- `tests/migration_056_document_header_snapshots.rs`). A document minted after this migration
-- records its letters, so its text differs from the backfill's anyway and has its own row.
--
-- `fd_updated_at` (AFTER UPDATE: stamps `updated_at`) is dropped around the backfill's UPDATE and
-- recreated verbatim (its text from 031), so the backfill leaves every document's `updated_at`
-- as it was; checked first: it is the only trigger on `fiscal_documents`, and no rule of the
-- table refuses an UPDATE of a new column.
--
-- WAY BACK
-- --------
-- `migrations-undo/056_document_header_snapshots.sql`: the index, the column, the table. The
-- backfill wrote only into what this migration created, so every older row stays byte for byte.
--
-- NUMBER
-- ------
-- 056 — the first migration above the 0.2.1 floor (049 is taken by an unmerged branch, 051 is
-- unused, 053 is reserved). Additive. Never edit this file once applied (sqlx checksums).

CREATE TABLE document_header_snapshots (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    fn           TEXT    NOT NULL,
    payload_json TEXT    NOT NULL,
    created_at   TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (fn, payload_json)
) STRICT;

ALTER TABLE fiscal_documents ADD COLUMN header_snapshot_id INTEGER
    REFERENCES document_header_snapshots(id);

CREATE INDEX idx_fiscal_documents_header_snapshot_id
    ON fiscal_documents(header_snapshot_id)
    WHERE header_snapshot_id IS NOT NULL;

INSERT INTO document_header_snapshots (fn, payload_json)
SELECT c.fiscal_number,
       json_object(
           'address',    c.org_address,
           'letters',    NULL,
           'org_name',   c.org_name,
           'point_name', c.point_name,
           'tax_number', c.tax_number,
           'test_mode',  json(CASE c.fiscal_mode WHEN 'test' THEN 'true' ELSE 'false' END),
           'v',          1,
           'vat_number', c.vat_payer_inn)
FROM fiscal_number_config c
WHERE EXISTS (SELECT 1 FROM fiscal_documents fd WHERE fd.fiscal_number = c.fiscal_number)
ORDER BY c.fiscal_number;

DROP TRIGGER fd_updated_at;

UPDATE fiscal_documents
SET header_snapshot_id = (SELECT s.id FROM document_header_snapshots s
                          WHERE s.fn = fiscal_documents.fiscal_number);

CREATE TRIGGER fd_updated_at
AFTER UPDATE ON fiscal_documents
BEGIN
    UPDATE fiscal_documents SET updated_at = CURRENT_TIMESTAMP WHERE document_id = NEW.document_id;
END;
