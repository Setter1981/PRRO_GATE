-- 0012 — the registers' offline sessions with the moments of their stages. Additive: applied in
-- place at the next start; nothing existing changes.
--
-- A gateway with this reporting sends every offline session that goes on, that ended in the
-- report's period or in the 24 hours before the report. One row per (installation, register,
-- session): each report completes it — a moment the report does not carry never erases a known
-- one (NULL — not known, never zero). `documents_json` — the session's documents by type and
-- state at the report the row was last taken from; `reported_at` — when that report was made
-- (the PC's clock), `updated_at` — when it arrived.
CREATE TABLE offline_sessions (
    install_id             TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    register_key           TEXT NOT NULL,
    session                TEXT NOT NULL,
    state                  TEXT NOT NULL,
    opened_at              TEXT,
    ended_at               TEXT,
    ended_as               TEXT,
    link_lost_at           TEXT,
    went_offline_by        TEXT,
    last_failed_probe_at   TEXT,
    probes_failed          INTEGER,
    link_detected_at       TEXT,
    returned_by            TEXT,
    operator_go_online_at  TEXT,
    drain_started_at       TEXT,
    drain_finished_at      TEXT,
    node_online_at         TEXT,
    documents_json         TEXT,
    drain_interrupts       INTEGER NOT NULL DEFAULT 0,
    drain_passes_partial   INTEGER NOT NULL DEFAULT 0,
    held                   INTEGER NOT NULL DEFAULT 0,
    reported_at            TEXT NOT NULL,
    updated_at             TEXT NOT NULL,
    PRIMARY KEY (install_id, register_key, session)
);
