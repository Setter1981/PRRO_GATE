-- 0013 — more frequent reports from an installation for a while. Additive: applied in place at the
-- next start; nothing existing changes.
--
-- `report_pace` — what the developer asked for: this installation reports every `every_s` seconds
-- until `until` (the collector's clock). While it lasts every answer to the installation carries
-- it with the seconds left; past `until` the row is not answered any more and stays as "ended";
-- a cancelled one is deleted.
CREATE TABLE report_pace (
    install_id  TEXT PRIMARY KEY REFERENCES installations(install_id) ON DELETE CASCADE,
    every_s     INTEGER NOT NULL CHECK (every_s > 0),
    until       TEXT NOT NULL,
    set_at      TEXT NOT NULL
);

-- The pace the newest report says it was made under (NULL — a gateway that does not say):
-- its interval, and how long a faster one still lasted (NULL — the gateway's own interval).
ALTER TABLE installations ADD COLUMN pace_every_s INTEGER;
ALTER TABLE installations ADD COLUMN pace_left_s INTEGER;
