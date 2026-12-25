-- 0015 — a register sent offline for a term from here, and that term ended early. Additive: applied
-- in place at the next start; nothing existing changes.
--
-- `offline_wishes` — the last wish for each register of an installation. One-shot: the answers to
-- the installation carry it until a report says DONE for its own id (`wish`), never again after; a
-- FORCE is also not carried once its `until` has passed. A new wish for the register takes the old
-- one's place. `code` / `answered_at` — what the gateway last said of it and when that came:
-- DONE, or why not (then the wish goes on being carried).
CREATE TABLE offline_wishes (
    install_id     TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    fiscal_number  TEXT NOT NULL,
    kind           TEXT NOT NULL CHECK (kind IN ('FORCE', 'RETURN')),
    wish           TEXT NOT NULL,
    until          TEXT,
    set_at         TEXT NOT NULL,
    code           TEXT,
    answered_at    TEXT,
    PRIMARY KEY (install_id, fiscal_number),
    CHECK ((kind = 'FORCE') = (until IS NOT NULL))
);

-- The register's hold as the session's newest report says it: who ordered it, until when. NULL —
-- not held (or a gateway that does not say).
ALTER TABLE offline_sessions ADD COLUMN held_by TEXT;
ALTER TABLE offline_sessions ADD COLUMN held_until TEXT;
