-- 0016 — how a register is set up and how many cashiers it has, as the newest report says.
-- Additive: applied in place at the next start; nothing existing changes.
--
-- What a report says of the installation of updates (only by the button, the release that waits,
-- the last installation) needs no column: it is kept with the rest of `installations.updates_json`
-- (0014), as sent.

-- The register's settings (JSON, as sent). NULL — a gateway that does not send them.
ALTER TABLE registers ADD COLUMN settings_json TEXT;
-- How many cashiers with a key it has. NULL — not said; 0 — nobody can work on it.
ALTER TABLE registers ADD COLUMN cashiers INTEGER;
