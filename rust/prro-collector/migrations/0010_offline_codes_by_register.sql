-- prro-collector schema 10: each register's offline codes per day. Additive: applied in place at
-- the next start; nothing existing changes.
--
-- A gateway with the new reporting sends, per register and report period, the offline codes
-- the tax service gave that were stored (`received`), those it gave again that the register
-- already held (`deduped`), and those a document used (`spent`) — beside the current free count
-- (`registers.free_offline_codes`), so that a free count that is not what was expected can be
-- explained. Kept per (installation, the shops' day the period ended on, register key), summed
-- over the day's reports.
CREATE TABLE daily_offline_codes (
    install_id      TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    day             TEXT NOT NULL,
    register_key    TEXT NOT NULL,
    received        INTEGER NOT NULL DEFAULT 0,
    deduped         INTEGER NOT NULL DEFAULT 0,
    spent           INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (install_id, day, register_key)
);
