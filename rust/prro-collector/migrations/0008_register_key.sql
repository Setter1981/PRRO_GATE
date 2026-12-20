-- prro-collector schema 8: a register is kept by its fiscal number, not by its place in the
-- installation. Applied in place at the next start; the rows are copied.
--
-- The gateway numbers its registers 1, 2, 3, … in the order they were added (`ordinal`), so
-- removing one shifts the ordinals of those after it: kept by ordinal, a register's row took
-- over another register's history. Now the key is `register_key` — the fiscal number, or
-- `#<ordinal>` for a gateway that sent none — and `ordinal` is the register's place in its
-- newest report. A register missing from the newest report keeps its row (shown «не в
-- останньому звіті»). (Problem occurrences and codes still name a register by the ordinal the
-- gateway reported then.)
--
-- Two old rows of one installation with the same fiscal number (a register whose ordinal had
-- shifted: its old row stayed under the old ordinal) become one: the newest one is kept.

CREATE TABLE registers_new (
    install_id                  TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    register_key                TEXT NOT NULL,
    ordinal                     INTEGER NOT NULL,
    fiscal_number               TEXT NOT NULL,
    mode                        TEXT NOT NULL,
    node_mode                   TEXT NOT NULL,
    shift_state                 TEXT NOT NULL,
    free_offline_codes          INTEGER NOT NULL,
    offline_seconds_this_month  INTEGER NOT NULL,
    held_documents              INTEGER NOT NULL,
    oldest_non_terminal_age_s   INTEGER,
    key_expires_in_days         INTEGER,
    health                      TEXT NOT NULL DEFAULT 'unknown',
    health_reasons              TEXT,
    stopped_since               TEXT,
    updated_at                  TEXT NOT NULL,
    shift_ever_opened           INTEGER,
    tax_number                  TEXT,
    org_name                    TEXT,
    point_name                  TEXT,
    address                     TEXT,
    shift_opened_at             TEXT,
    shift_open_s                INTEGER,
    PRIMARY KEY (install_id, register_key)
);
INSERT INTO registers_new (install_id, register_key, ordinal, fiscal_number, mode, node_mode,
    shift_state, free_offline_codes, offline_seconds_this_month, held_documents,
    oldest_non_terminal_age_s, key_expires_in_days, health, health_reasons, stopped_since,
    updated_at, shift_ever_opened, tax_number, org_name, point_name, address, shift_opened_at,
    shift_open_s)
    SELECT r.install_id,
           CASE WHEN TRIM(r.fiscal_number) = '' THEN '#' || r.ordinal ELSE r.fiscal_number END,
           r.ordinal, r.fiscal_number, r.mode, r.node_mode, r.shift_state, r.free_offline_codes,
           r.offline_seconds_this_month, r.held_documents, r.oldest_non_terminal_age_s,
           r.key_expires_in_days, r.health, r.health_reasons, r.stopped_since, r.updated_at,
           r.shift_ever_opened, r.tax_number, r.org_name, r.point_name, r.address,
           r.shift_opened_at, r.shift_open_s
    FROM registers r
    WHERE TRIM(r.fiscal_number) = ''
       OR NOT EXISTS (
           SELECT 1 FROM registers n
           WHERE n.install_id = r.install_id AND n.fiscal_number = r.fiscal_number
             AND (n.updated_at > r.updated_at
                  OR (n.updated_at = r.updated_at AND n.ordinal > r.ordinal)));
DROP TABLE registers;
ALTER TABLE registers_new RENAME TO registers;
CREATE INDEX registers_by_fiscal_number ON registers(fiscal_number);
CREATE INDEX registers_by_tax_number ON registers(tax_number);
