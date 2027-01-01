-- The licensing server's database. Times are UTC, RFC 3339, whole seconds; `paid_until` and the
-- other days are dates (YYYY-MM-DD) in the configured time zone.

-- Dealer 0 is us (direct sales): a made-up placeholder that the config's [us] overrides at every
-- start.
CREATE TABLE dealers (
    id         INTEGER PRIMARY KEY,
    edrpou     TEXT NOT NULL UNIQUE,
    name       TEXT NOT NULL,
    status     TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'suspended')),
    created_at TEXT NOT NULL
);
INSERT INTO dealers (id, edrpou, name, created_at)
VALUES (0, '00000000', 'Прямі продажі (приклад)', '1970-01-01T00:00:00Z');

CREATE TABLE clients (
    tax_number    TEXT PRIMARY KEY,
    name          TEXT NOT NULL DEFAULT '',
    first_seen_at TEXT NOT NULL
);

CREATE TABLE registers (
    fiscal_number    TEXT PRIMARY KEY CHECK (length(fiscal_number) = 10),
    -- 0: a register of the tax service's test server; only "seen", never a term or a licence.
    production       INTEGER NOT NULL CHECK (production IN (0, 1)),
    -- Whose it is: the number of its first check as a production register. After that only a person
    -- changes it, never a check.
    tax_number       TEXT REFERENCES clients (tax_number),
    -- The number the last check named. Not the owner's: a person is shown it.
    tax_number_asked TEXT,
    -- The confirmed dealer, or none.
    dealer_id        INTEGER REFERENCES dealers (id),
    -- Where the attachment stands; NULL: no dealer was ever named.
    attachment       TEXT CHECK (attachment IN ('requested', 'confirmed', 'refused', 'change_requested')),
    -- The EDRPOU the client named, while it waits or after it was refused.
    dealer_asked     TEXT,
    -- Always the replay of `terms`.
    paid_until       TEXT,
    -- The last trial's beginning (every trial is a row of `trials`).
    trial_started_at TEXT,
    first_seen_at    TEXT NOT NULL,
    last_seen_at     TEXT NOT NULL,
    gateway_version  TEXT,
    install_id       TEXT,
    CHECK (attachment IS NULL OR attachment <> 'confirmed' OR (dealer_id IS NOT NULL AND dealer_asked IS NULL)),
    CHECK (attachment IS NULL OR attachment = 'confirmed' OR dealer_asked IS NOT NULL)
);

-- Every change of `paid_until`, append-only.
CREATE TABLE terms (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    fiscal_number TEXT NOT NULL REFERENCES registers (fiscal_number),
    at            TEXT NOT NULL,
    -- The day of `at` in the configured zone: what a renewal is counted from.
    day           TEXT NOT NULL,
    who           TEXT NOT NULL,
    from_date     TEXT,
    to_date       TEXT NOT NULL,
    -- NULL: set to a date.
    months        INTEGER,
    basis         TEXT NOT NULL CHECK (basis IN ('paid', 'benefit', 'other_product', 'manual')),
    note          TEXT NOT NULL DEFAULT ''
);
CREATE INDEX terms_by_register ON terms (fiscal_number, id);

-- Every trial: the one a register gets by itself (given_by = 'check') and the ones a person gave.
-- started_at NULL: given, and begins with the register's next check.
CREATE TABLE trials (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    fiscal_number TEXT NOT NULL REFERENCES registers (fiscal_number),
    given_at      TEXT NOT NULL,
    given_by      TEXT NOT NULL,
    note          TEXT NOT NULL DEFAULT '',
    started_at    TEXT
);
CREATE INDEX trials_by_register ON trials (fiscal_number, id);

CREATE TABLE delegations (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    installed_at TEXT NOT NULL,
    installed_by TEXT NOT NULL,
    -- The exact signed text, and the root's signature.
    delegation   TEXT NOT NULL,
    signature    TEXT NOT NULL,
    issuing_key  TEXT NOT NULL,
    valid_from   TEXT NOT NULL,
    valid_to     TEXT NOT NULL
);

-- Every licence ever issued, append-only; the exact signed text.
CREATE TABLE licences (
    serial        INTEGER PRIMARY KEY,
    fiscal_number TEXT NOT NULL REFERENCES registers (fiscal_number),
    kind          TEXT NOT NULL,
    tax_number    TEXT NOT NULL,
    dealer        TEXT NOT NULL,
    issued_at     TEXT NOT NULL,
    valid_from    TEXT NOT NULL,
    valid_to      TEXT NOT NULL,
    licence       TEXT NOT NULL,
    signature     TEXT NOT NULL,
    delegation_id INTEGER NOT NULL REFERENCES delegations (id)
);
CREATE INDEX licences_by_register ON licences (fiscal_number, serial);

-- Every action of a person.
CREATE TABLE audit (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    at      TEXT NOT NULL,
    who     TEXT NOT NULL,
    action  TEXT NOT NULL,
    subject TEXT NOT NULL,
    detail  TEXT NOT NULL DEFAULT ''
);

CREATE TRIGGER terms_are_not_changed BEFORE UPDATE ON terms
BEGIN SELECT RAISE(ABORT, 'terms is append-only'); END;
CREATE TRIGGER terms_are_not_deleted BEFORE DELETE ON terms
BEGIN SELECT RAISE(ABORT, 'terms is append-only'); END;
CREATE TRIGGER licences_are_not_changed BEFORE UPDATE ON licences
BEGIN SELECT RAISE(ABORT, 'licences is append-only'); END;
CREATE TRIGGER licences_are_not_deleted BEFORE DELETE ON licences
BEGIN SELECT RAISE(ABORT, 'licences is append-only'); END;
CREATE TRIGGER audit_is_not_changed BEFORE UPDATE ON audit
BEGIN SELECT RAISE(ABORT, 'audit is append-only'); END;
CREATE TRIGGER audit_is_not_deleted BEFORE DELETE ON audit
BEGIN SELECT RAISE(ABORT, 'audit is append-only'); END;
