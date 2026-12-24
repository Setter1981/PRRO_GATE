-- 0014 — the update channel wished for an installation. Additive: applied in place at the next
-- start; nothing existing changes.
--
-- `channel_wishes` — the channel the developer wants this installation's updates to come from.
-- One-shot: every answer to the installation names it until a report shows it (`done_at`), never
-- again after; a wish taken back is deleted. `reports` — how many reports have come since it was
-- set without showing it.
CREATE TABLE channel_wishes (
    install_id  TEXT PRIMARY KEY REFERENCES installations(install_id) ON DELETE CASCADE,
    channel     TEXT NOT NULL,
    set_at      TEXT NOT NULL,
    reports     INTEGER NOT NULL DEFAULT 0,
    done_at     TEXT
);

-- What the newest report says of the gateway's own updates (JSON, as sent): the channel in force,
-- who chose it, the last check, a refused change. NULL — a gateway that does not say.
ALTER TABLE installations ADD COLUMN updates_json TEXT;
