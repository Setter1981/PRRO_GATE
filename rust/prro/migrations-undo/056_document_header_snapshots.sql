-- 056 reversed: the index, the column, the table go away; every document stays. Reversible: the
-- forward migration rewrote no existing data — its backfill wrote only into the column and the
-- table it created, and it kept every document's `updated_at` as it was (`fd_updated_at` dropped
-- around its UPDATE and recreated verbatim), so dropping them gives back the structure and every
-- older row byte for byte. Only what lived in the new structure is lost: which header and tax
-- letters each document was issued under (a program without 056 prints today's, as before it).

DROP INDEX idx_fiscal_documents_header_snapshot_id;
ALTER TABLE fiscal_documents DROP COLUMN header_snapshot_id;
DROP TABLE document_header_snapshots;
