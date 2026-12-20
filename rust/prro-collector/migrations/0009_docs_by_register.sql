-- prro-collector schema 9: a day's documents per register, and a register's documents not in a
-- final state. Applied in place at the next start; every row is kept.
--
-- A gateway with the new reporting counts the documents that reached a FINAL state in the
-- report's period, per register (`counters.documents[].register_ordinal`), each document once.
-- `daily_docs` gains the register as `register_key` (that of `registers`: the fiscal number, or
-- `#<ordinal>`), '' for the whole PC: every row stored before this migration, and every row from
-- a gateway that names no register (an older one: its counts are of the documents whose state
-- changed in the period, by the state they had then).
CREATE TABLE daily_docs_new (
    install_id      TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    day             TEXT NOT NULL,
    register_key    TEXT NOT NULL DEFAULT '',
    doc_type        TEXT NOT NULL,
    state           TEXT NOT NULL,
    count           INTEGER NOT NULL,
    PRIMARY KEY (install_id, day, register_key, doc_type, state)
);
INSERT INTO daily_docs_new (install_id, day, register_key, doc_type, state, count)
    SELECT install_id, day, '', doc_type, state, count FROM daily_docs;
DROP TABLE daily_docs;
ALTER TABLE daily_docs_new RENAME TO daily_docs;

-- The report's `not_final_documents`: how many of the register's documents were not in a final
-- state at report time (in flight, or resting offline until the drain). NULL from a gateway that
-- does not send it.
ALTER TABLE registers ADD COLUMN not_final_documents INTEGER;
