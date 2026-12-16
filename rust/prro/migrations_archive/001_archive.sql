-- Archive database, migration 001 — the long-term archive of signed documents.
--
-- WHY A SEPARATE DATABASE
-- -----------------------
-- The archive keeps signed documents for years (five, by the owner's decision) — the
-- gateway's own one day, another program's today — and can reach gigabytes. It lives in its
-- OWN file with its OWN migration set (this directory, applied by `sqlx::migrate!` with the
-- same checksum discipline as `migrations/` and `migrations_secure/`, independently of them):
-- no table of the main (fiscal) database refers to it, nothing the service runs opens it,
-- and it is backed up after each import instead of every hour.
--
-- WHAT IS STORED
-- --------------
-- One row per document, exactly as the exchange file gave it (the signed original and / or
-- the XML, the tax service's answer), plus only the facts the gateway re-read from the
-- document itself (register, kind, signed time, fiscal number / offline code, Z number,
-- local number, total, back-link). The source program and the source's ids are stored and
-- shown, never interpreted. A register needs no row in the main database's configuration:
-- the archive keeps closed registers too.
--
-- APPEND-ONLY
-- -----------
-- Documents are never changed and never deleted (triggers). Deleting by age, should the law
-- require it, is a later migration that says so.
--
-- IDEMPOTENCE
-- -----------
-- UNIQUE (register, content hash): the same document is never stored twice. UNIQUE
-- (register, fiscal number): one number never names two documents. An import run is keyed by
-- the exchange file's sha256; a run cut off half-way has no `completed_at` and resumes.

CREATE TABLE archive_import_runs (
    run_id               INTEGER PRIMARY KEY,
    -- sha256 of the exchange file as given (the compressed bytes).
    file_sha256          BLOB    NOT NULL UNIQUE CHECK (length(file_sha256) = 32),
    -- the file's name, without its directory; the file itself is left where it was.
    file_name            TEXT    NOT NULL,
    file_bytes           INTEGER NOT NULL CHECK (file_bytes >= 0),
    schema_version       TEXT    NOT NULL,
    producer_name        TEXT    NOT NULL,
    producer_version     TEXT    NOT NULL,
    source_program       TEXT    NOT NULL,
    register_fn          TEXT    NOT NULL,
    period_from          TEXT    NOT NULL,
    period_to            TEXT    NOT NULL,
    record_count         INTEGER NOT NULL CHECK (record_count >= 0),
    lines_sha256         BLOB    NOT NULL CHECK (length(lines_sha256) = 32),
    -- the newest document of the file that is not voided (its chain tip), and what the
    -- file's first issued document names (the history before the file).
    chain_tip_sha256     BLOB    CHECK (chain_tip_sha256 IS NULL OR length(chain_tip_sha256) = 32),
    starts_after_sha256  BLOB    CHECK (starts_after_sha256 IS NULL OR length(starts_after_sha256) = 32),
    gap_count            INTEGER NOT NULL CHECK (gap_count >= 0),
    -- ADOPTION: the tip is the seed an adoption of the register on this gateway took;
    -- LEDGER: the tip is a document this gateway issued; NONE: neither (no adoption here).
    anchor               TEXT    NOT NULL CHECK (anchor IN ('ADOPTION', 'LEDGER', 'NONE')),
    started_at           TEXT    NOT NULL,
    completed_at         TEXT,
    added_count          INTEGER NOT NULL DEFAULT 0 CHECK (added_count >= 0),
    already_count        INTEGER NOT NULL DEFAULT 0 CHECK (already_count >= 0)
) STRICT;

CREATE TABLE archive_documents (
    doc_id               INTEGER PRIMARY KEY,
    register_fn          TEXT    NOT NULL,
    kind                 TEXT    NOT NULL CHECK (kind IN (
        'SALE', 'RETURN', 'SERVICE', 'CASH_ADVANCE', 'SHIFT_OPEN', 'Z_REPORT',
        'OFFLINE_BEGIN', 'OFFLINE_END', 'CODE_REQUEST', 'OTHER'
    )),
    -- <C T> as written (NULL on a Z report).
    c_type               TEXT,
    -- VOIDED: signed, never issued — kept, never shown as issued.
    status               TEXT    NOT NULL CHECK (status IN ('ISSUED', 'VOIDED')),
    -- 'YYYY-MM-DDTHH:MM:SS', Kyiv local: the document's own <TS>.
    issued_at            TEXT    NOT NULL,
    fiscal_id            TEXT,
    issued_offline       INTEGER NOT NULL CHECK (issued_offline IN (0, 1)),
    offline_code         TEXT,
    local_number         INTEGER,
    z_number             INTEGER,
    total_kop            INTEGER,
    content_sha256       BLOB    NOT NULL CHECK (length(content_sha256) = 32),
    previous_hash        BLOB    CHECK (previous_hash IS NULL OR length(previous_hash) = 32),
    signed_bytes         BLOB,
    xml_bytes            BLOB,
    answer_kind          TEXT    NOT NULL CHECK (answer_kind IN (
        'SIGNED_ANSWER', 'FISCAL_NUMBER_ONLY', 'NONE'
    )),
    answer_bytes         BLOB,
    source_program       TEXT    NOT NULL,
    source_record_id     TEXT,
    shift_ref            TEXT,
    offline_session_ref  TEXT,
    extras_json          TEXT,
    import_run_id        INTEGER NOT NULL REFERENCES archive_import_runs(run_id) ON DELETE RESTRICT,
    file_line            INTEGER NOT NULL,
    CHECK (signed_bytes IS NOT NULL OR xml_bytes IS NOT NULL),
    CHECK ((answer_kind = 'SIGNED_ANSWER') = (answer_bytes IS NOT NULL)),
    CHECK ((issued_offline = 1) = (offline_code IS NOT NULL)),
    CHECK (status = 'VOIDED' OR fiscal_id IS NOT NULL OR kind = 'CODE_REQUEST')
) STRICT;

CREATE UNIQUE INDEX ux_archive_documents_content
    ON archive_documents(register_fn, content_sha256);
CREATE UNIQUE INDEX ux_archive_documents_fiscal_id
    ON archive_documents(register_fn, fiscal_id) WHERE fiscal_id IS NOT NULL;
CREATE INDEX ix_archive_documents_issued_at
    ON archive_documents(register_fn, issued_at);

CREATE TRIGGER archive_documents_no_update BEFORE UPDATE ON archive_documents
BEGIN
    SELECT RAISE(ABORT, 'archive_documents is append-only');
END;

CREATE TRIGGER archive_documents_no_delete BEFORE DELETE ON archive_documents
BEGIN
    SELECT RAISE(ABORT, 'archive_documents is append-only');
END;

-- Breaks in the chain an import accepted: counted, kept and shown, never hidden.
CREATE TABLE archive_gaps (
    run_id               INTEGER NOT NULL REFERENCES archive_import_runs(run_id) ON DELETE RESTRICT,
    -- the line of the record whose back-link does not name the issued record before it.
    file_line            INTEGER NOT NULL,
    register_fn          TEXT    NOT NULL,
    kind                 TEXT    NOT NULL CHECK (kind IN ('MISSING', 'CHAIN_RESTART', 'VOIDED_LINK')),
    record_sha256        BLOB    NOT NULL CHECK (length(record_sha256) = 32),
    names_sha256         BLOB    CHECK (names_sha256 IS NULL OR length(names_sha256) = 32),
    after_sha256         BLOB    NOT NULL CHECK (length(after_sha256) = 32),
    PRIMARY KEY (run_id, file_line)
) STRICT;
