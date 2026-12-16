-- 045 — the problem journal and the gateway's own small settings (operator, 2026-12-11:
-- "mass testing and collection of logs and errors"; "a checkbox permitting the collection of
-- statistics, and we will send it to ourselves").
--
-- WHY
-- ---
-- One place that answers "what went wrong on this gateway": a row per PROBLEM — a fingerprint
-- (source + kind + code, never a register or a document) with its class, a count, the first and
-- the last time it was seen, the register it happened on and the gateway version that saw it
-- last. The audit log stays the record of each event; this table is the summary an operator (or
-- support) reads first.
--
-- WHO WRITES IT
-- -------------
-- `problems` — the problem-journal loop of the supervisor (`problems::Journal::tick`) only, as
-- single-statement upserts by (fingerprint, fiscal_number), OUTSIDE any transaction of the fiscal
-- write path and never holding a register's write lease (frozen invariants #1 and #2); and the
-- "переглянуто" mark (`problems::store::acknowledge`), set by the admin page and by
-- `prro admin problems --ack`. Nothing on the fiscal path reads it.
--
-- `gateway_meta` — small key/value settings of the gateway itself: the journal's read
-- positions, the run marker (an unclean stop is detected at the next start), the telemetry
-- consent levels, the installation's random id and secret, the report sequence. Written by the
-- journal loop, the telemetry loop and the consent switch (admin page / CLI), each as single
-- statements.
--
-- ROWS
-- ----
-- `fiscal_number` = '' — a problem of the gateway as a whole (a process stop, a gateway-wide
-- audit event). `rev` grows on every change of a row (the largest `rev` + 1), so the telemetry
-- report carries the rows changed since the last report. `last_document_id` — the newest document
-- the problem was seen on, when it is tied to one. `acknowledged_count` — the count when the
-- operator marked it "переглянуто"; a new occurrence (count > acknowledged_count) shows it as new
-- again. Nothing is deleted by the mark.
--
-- NUMBER
-- ------
-- After 044 (the last migration on this branch). No existing migration is edited.

CREATE TABLE problems (
    problem_id          INTEGER PRIMARY KEY AUTOINCREMENT,
    fingerprint         TEXT    NOT NULL CHECK (length(fingerprint) = 16),
    fiscal_number       TEXT    NOT NULL DEFAULT '',
    source              TEXT    NOT NULL CHECK (source IN
                            ('AUDIT','REFUSAL','DPS','WATCHDOG','LEDGER','PROCESS',
                             'CRASH','LOG','COMPANION','RESOURCE','USER')),
    kind                TEXT    NOT NULL CHECK (length(kind) BETWEEN 1 AND 64),
    code                TEXT    NOT NULL DEFAULT '' CHECK (length(code) <= 48),
    class               TEXT    NOT NULL CHECK (class IN
                            ('OUR_DEFECT','TAX_SERVICE','ENVIRONMENT','OPERATOR_ACTION','KNOWN_DIFFERENCE')),
    count               INTEGER NOT NULL CHECK (count >= 1),
    first_seen_at       TEXT    NOT NULL,
    last_seen_at        TEXT    NOT NULL,
    gateway_version     TEXT    NOT NULL,
    last_document_id    BLOB    CHECK (last_document_id IS NULL OR length(last_document_id) = 16),
    acknowledged_at     TEXT,
    acknowledged_count  INTEGER NOT NULL DEFAULT 0 CHECK (acknowledged_count >= 0),
    rev                 INTEGER NOT NULL CHECK (rev >= 1)
) STRICT;

CREATE UNIQUE INDEX ux_problems_fingerprint_fn ON problems(fingerprint, fiscal_number);
CREATE INDEX ix_problems_last_seen ON problems(last_seen_at DESC);
CREATE INDEX ix_problems_rev ON problems(rev);

-- "Повідомити про проблему": the operator's own words, kept here, shown in the journal and —
-- only with consent level 2 — sent; at level 1 only the fact, the time and the register.
CREATE TABLE user_reports (
    report_id      INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at     TEXT    NOT NULL DEFAULT (CURRENT_TIMESTAMP),
    fiscal_number  TEXT    NOT NULL DEFAULT '',
    text           TEXT    NOT NULL CHECK (length(text) BETWEEN 1 AND 4000)
) STRICT;

CREATE TABLE gateway_meta (
    key         TEXT PRIMARY KEY CHECK (length(key) BETWEEN 1 AND 64),
    value       TEXT NOT NULL,
    updated_at  TEXT NOT NULL DEFAULT (CURRENT_TIMESTAMP)
) STRICT;
