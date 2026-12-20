-- prro-collector schema 11: the collector does not go blind after a gateway's database is
-- restored. Additive: applied in place at the next start; every row kept.
--
-- The report number (`seq`) lives in the gateway's database, so a restore (an hourly backup;
-- the self-update's rollback) takes it back, and every later report used to be dropped as a
-- repeat. Now a report numbered not above the last accepted one but whose period ends LATER
-- than the last accepted report's is accepted, the numbering starts again from it, and the
-- installation gets an event (below) and one alert. A true repeat (same number, a period that
-- is not later) is still dropped.

-- The end of the period of the newest accepted report (the one numbered `last_report_seq`),
-- as the gateway sent it. Filled from that report's raw body where it is still kept; else NULL
-- until the next report (until then a report numbered lower is treated as before).
ALTER TABLE installations ADD COLUMN last_report_period_to TEXT;
UPDATE installations SET last_report_period_to = (
    SELECT CASE WHEN json_valid(CAST(r.body AS TEXT))
                THEN json_extract(CAST(r.body AS TEXT), '$.period.to') END
    FROM reports_raw r
    WHERE r.install_id = installations.install_id AND r.seq = installations.last_report_seq
);

-- Each time the numbers went back: the last accepted number before, the one that arrived, and
-- the end of its period (shown in the installation's timeline).
CREATE TABLE report_seq_resets (
    id              INTEGER PRIMARY KEY,
    install_id      TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    received_at     TEXT NOT NULL,
    from_seq        INTEGER NOT NULL,
    to_seq          INTEGER NOT NULL,
    period_to       TEXT NOT NULL
);
CREATE INDEX report_seq_resets_by_install ON report_seq_resets(install_id, received_at);
