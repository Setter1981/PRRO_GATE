-- prro-collector schema 1. Times are TEXT, RFC 3339 UTC (`2026-12-11T10:00:00Z`) — sortable.
-- `received_at` is always the collector's clock; client times are kept as sent.
-- Days (`day`) are `YYYY-MM-DD`: UTC for counters, the installation's own zone for `pulse_hours`.

-- Enrollment keys we issued. Only a SHA-256 of the key is kept; the key is shown once.
CREATE TABLE enrollment_keys (
    id          INTEGER PRIMARY KEY,
    key_sha256  TEXT NOT NULL UNIQUE,
    key_prefix  TEXT NOT NULL,
    label       TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    revoked_at  TEXT
);

-- One row per gateway installation (trust on first use of its secret).
CREATE TABLE installations (
    install_id          TEXT PRIMARY KEY,
    secret_sha256       TEXT NOT NULL,
    enrollment_key_id   INTEGER NOT NULL REFERENCES enrollment_keys(id),
    label               TEXT,
    first_seen_at       TEXT NOT NULL,
    last_seen_at        TEXT NOT NULL,
    last_report_at      TEXT,
    last_report_seq     INTEGER,
    reports_missing     INTEGER NOT NULL DEFAULT 0,
    current_version     TEXT,
    consent_level       INTEGER,
    host_json           TEXT,
    process_json        TEXT,
    clock_skew_ms       INTEGER,
    time_zone           TEXT NOT NULL DEFAULT 'Europe/Kyiv',
    quiet_from          TEXT NOT NULL DEFAULT '22:00',
    quiet_to            TEXT NOT NULL DEFAULT '07:00',
    health              TEXT NOT NULL DEFAULT 'unknown'
                        CHECK (health IN ('unknown', 'green', 'yellow', 'red')),
    health_reasons      TEXT,
    -- Silence bookkeeping (monitor): the episode currently alerted, if any.
    silent_alerted_at   TEXT
);

CREATE TABLE installation_versions (
    install_id      TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    version         TEXT NOT NULL,
    first_seen_at   TEXT NOT NULL,
    last_seen_at    TEXT NOT NULL,
    PRIMARY KEY (install_id, version)
);

CREATE TABLE registers (
    install_id                  TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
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
    -- Server time the register was first seen in STOP_MODE / BLOCKED (NULL when it is not).
    stopped_since               TEXT,
    updated_at                  TEXT NOT NULL,
    PRIMARY KEY (install_id, ordinal)
);
CREATE INDEX registers_by_fiscal_number ON registers(fiscal_number);

-- The last pulse of each installation.
CREATE TABLE pulse_last (
    install_id          TEXT PRIMARY KEY REFERENCES installations(install_id) ON DELETE CASCADE,
    seq                 INTEGER NOT NULL,
    sent_at             TEXT NOT NULL,
    received_at         TEXT NOT NULL,
    version             TEXT NOT NULL,
    uptime_s            INTEGER NOT NULL,
    registers_total     INTEGER NOT NULL,
    registers_stopped   INTEGER NOT NULL,
    consent_level       INTEGER NOT NULL,
    event               TEXT
);

-- "Was online" per local hour: bit h set = a pulse arrived in hour h of `day` (installation zone).
CREATE TABLE pulse_hours (
    install_id  TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    day         TEXT NOT NULL,
    bitmap      INTEGER NOT NULL,
    PRIMARY KEY (install_id, day)
);

-- Starts / stops (pulse events) for the timeline.
CREATE TABLE pulse_events (
    id          INTEGER PRIMARY KEY,
    install_id  TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    received_at TEXT NOT NULL,
    event       TEXT NOT NULL,
    version     TEXT NOT NULL
);
CREATE INDEX pulse_events_by_install ON pulse_events(install_id, received_at);

-- Idempotency: every accepted report's (install_id, seq). Outlives the raw body.
CREATE TABLE report_receipts (
    install_id  TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    received_at TEXT NOT NULL,
    PRIMARY KEY (install_id, seq)
);

-- Raw report bodies (inflated JSON, unknown fields included). Short retention; evicted first.
CREATE TABLE reports_raw (
    id              INTEGER PRIMARY KEY,
    install_id      TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    seq             INTEGER NOT NULL,
    received_at     TEXT NOT NULL,
    sent_at         TEXT NOT NULL,
    schema_version  INTEGER NOT NULL,
    consent_level   INTEGER NOT NULL,
    wire_bytes      INTEGER NOT NULL,
    body            BLOB NOT NULL,
    UNIQUE (install_id, seq)
);
CREATE INDEX reports_raw_by_received ON reports_raw(received_at);

-- Bytes accepted per installation per (UTC) day — the daily quota.
CREATE TABLE install_daily_bytes (
    install_id  TEXT NOT NULL,
    day         TEXT NOT NULL,
    bytes       INTEGER NOT NULL,
    PRIMARY KEY (install_id, day)
);

-- Counters (aggregates: never evicted).
CREATE TABLE daily_docs (
    install_id  TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    day         TEXT NOT NULL,
    doc_type    TEXT NOT NULL,
    state       TEXT NOT NULL,
    count       INTEGER NOT NULL,
    PRIMARY KEY (install_id, day, doc_type, state)
);
CREATE TABLE daily_codes (
    install_id          TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    day                 TEXT NOT NULL,
    kind                TEXT NOT NULL CHECK (kind IN ('refusal', 'tax_service')),
    register_ordinal    INTEGER NOT NULL,  -- -1: none
    code                TEXT NOT NULL,
    count               INTEGER NOT NULL,
    PRIMARY KEY (install_id, day, kind, register_ordinal, code)
);
CREATE TABLE daily_latency (
    install_id      TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    day             TEXT NOT NULL,
    bounds_json     TEXT NOT NULL,
    counts_json     TEXT NOT NULL,
    PRIMARY KEY (install_id, day, bounds_json)
);

-- One row per fingerprint, across every installation.
CREATE TABLE problems (
    fingerprint         TEXT PRIMARY KEY,
    class               TEXT NOT NULL,
    source              TEXT NOT NULL,
    kind                TEXT NOT NULL,
    code                TEXT NOT NULL,
    first_seen_at       TEXT NOT NULL,
    last_seen_at        TEXT NOT NULL,
    first_seen_version  TEXT NOT NULL,
    last_seen_version   TEXT NOT NULL,
    total_count         INTEGER NOT NULL DEFAULT 0,
    status              TEXT NOT NULL DEFAULT 'new'
                        CHECK (status IN ('new', 'known', 'fixed', 'ignored')),
    fixed_in_version    TEXT,
    note                TEXT,
    regressed_at        TEXT,
    regressed_version   TEXT
);

-- fingerprint × installation × register × version × day → count (deltas of the journal).
CREATE TABLE problem_occurrences (
    fingerprint         TEXT NOT NULL,
    install_id          TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    register_ordinal    INTEGER NOT NULL,  -- -1: none
    version             TEXT NOT NULL,
    day                 TEXT NOT NULL,
    count               INTEGER NOT NULL,
    PRIMARY KEY (fingerprint, install_id, register_ordinal, version, day)
);
CREATE INDEX problem_occurrences_by_install ON problem_occurrences(install_id, day);

-- The gateway's journal counts are cumulative per (fingerprint, register): the last one we saw.
CREATE TABLE journal_counts (
    install_id          TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    fingerprint         TEXT NOT NULL,
    register_ordinal    INTEGER NOT NULL,
    count               INTEGER NOT NULL,
    PRIMARY KEY (install_id, fingerprint, register_ordinal)
);

-- Crashes grouped by (location, version) …
CREATE TABLE crash_groups (
    location        TEXT NOT NULL,
    version         TEXT NOT NULL,
    first_at        TEXT NOT NULL,
    last_at         TEXT NOT NULL,
    count           INTEGER NOT NULL,
    fatal_count     INTEGER NOT NULL,
    last_git_sha    TEXT,
    last_message    TEXT,
    backtrace_json  TEXT NOT NULL,
    PRIMARY KEY (location, version)
);
-- … and each one, for an installation's timeline.
CREATE TABLE crash_events (
    id              INTEGER PRIMARY KEY,
    install_id      TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    at              TEXT NOT NULL,
    received_at     TEXT NOT NULL,
    location        TEXT NOT NULL,
    version         TEXT NOT NULL,
    fatal           INTEGER NOT NULL,
    message_sha256  TEXT NOT NULL,
    UNIQUE (install_id, at, location, message_sha256)
);

-- ERROR / WARN call sites (latest figures per installation).
CREATE TABLE log_errors (
    install_id      TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    location        TEXT NOT NULL,
    level           TEXT NOT NULL,
    target          TEXT NOT NULL,
    count           INTEGER NOT NULL,
    first_at        TEXT NOT NULL,
    last_at         TEXT NOT NULL,
    last_message    TEXT,
    PRIMARY KEY (install_id, location, level)
);

-- Level 2: problem documents (90 days; own quota).
CREATE TABLE cases (
    id                  INTEGER PRIMARY KEY,
    install_id          TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    received_at         TEXT NOT NULL,
    problem_fingerprint TEXT NOT NULL,
    register_ordinal    INTEGER,
    fiscal_number       TEXT NOT NULL,
    local_number        INTEGER NOT NULL,
    bytes               INTEGER NOT NULL,
    body                TEXT NOT NULL
);
CREATE INDEX cases_by_fingerprint ON cases(problem_fingerprint, received_at);
CREATE INDEX cases_by_received ON cases(received_at);

CREATE TABLE companions (
    install_id      TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    component       TEXT NOT NULL,
    version         TEXT,
    state           TEXT NOT NULL,
    stale           INTEGER NOT NULL,
    updated_at      TEXT,
    rss_bytes       INTEGER,
    counters_json   TEXT NOT NULL,
    last_errors_json TEXT NOT NULL,
    host_json       TEXT NOT NULL,
    received_at     TEXT NOT NULL,
    PRIMARY KEY (install_id, component)
);

CREATE TABLE user_reports (
    id                  INTEGER PRIMARY KEY,
    install_id          TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    at                  TEXT NOT NULL,
    register_ordinal    INTEGER,
    text                TEXT,
    received_at         TEXT NOT NULL,
    UNIQUE (install_id, at, register_ordinal)
);

-- Alerts: one row per episode (`dedup_key` unique) — so a condition is alerted once.
CREATE TABLE alerts_log (
    id              INTEGER PRIMARY KEY,
    created_at      TEXT NOT NULL,
    kind            TEXT NOT NULL,
    dedup_key       TEXT NOT NULL UNIQUE,
    text            TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending', 'sent', 'unsent')),
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TEXT NOT NULL,
    sent_at         TEXT,
    last_error      TEXT
);
CREATE INDEX alerts_log_pending ON alerts_log(status, next_attempt_at);

-- Telegram messages actually sent (the rate limit counts these).
CREATE TABLE telegram_sends (
    id      INTEGER PRIMARY KEY,
    sent_at TEXT NOT NULL,
    alerts  INTEGER NOT NULL
);
