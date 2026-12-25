-- Admission at the first exchange: a new installation WITHOUT an enrollment key waits as one
-- small card until the operator's list of clients or a person admits it. Additive.
-- (0012-0016 belong to the chain of changes this one was written beside.)

-- How an installation was admitted. Every row from before enrolled with a key.
ALTER TABLE installations ADD COLUMN admitted_by TEXT NOT NULL DEFAULT 'key'
    CHECK (admitted_by IN ('key', 'list', 'hand'));

-- `installations.enrollment_key_id` is NOT NULL: an installation admitted without a key points
-- at one of these two. Their `key_sha256` is no SHA-256, so no key ever matches them, and
-- `revoke-key` refuses them (it would cut off everyone admitted that way).
INSERT INTO enrollment_keys (key_sha256, key_prefix, label, created_at) VALUES
    ('reserved:list', '(list)', 'admitted by the list of clients', strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    ('reserved:hand', '(hand)', 'admitted by hand', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'));

-- All that is kept of an installation that is not admitted. Admission deletes the card.
CREATE TABLE admission_cards (
    install_id      TEXT PRIMARY KEY,
    secret_sha256   TEXT NOT NULL,
    state           TEXT NOT NULL DEFAULT 'waiting' CHECK (state IN ('waiting', 'refused')),
    version         TEXT,
    platform        TEXT,
    -- JSON: [{"fiscal_number","tax_number"}] and [{"tax_number","name"}], cut to size.
    registers_json  TEXT NOT NULL DEFAULT '[]',
    businesses_json TEXT NOT NULL DEFAULT '[]',
    -- The client address of the request that made the card (NULL: not known).
    address         TEXT,
    first_seen_at   TEXT NOT NULL,
    last_seen_at    TEXT NOT NULL,
    times_asked     INTEGER NOT NULL DEFAULT 1,
    refused_at      TEXT
);
CREATE INDEX admission_cards_by_first_seen ON admission_cards(first_seen_at);

-- Clients expected to install: how many of their PCs are admitted without a person.
CREATE TABLE expected_clients (
    tax_number      TEXT PRIMARY KEY,
    label           TEXT NOT NULL,
    may_admit       INTEGER NOT NULL CHECK (may_admit >= 1),
    left_to_admit   INTEGER NOT NULL CHECK (left_to_admit >= 0),
    -- The last day (YYYY-MM-DD, the shops' zone) the entry admits; NULL - no end.
    until           TEXT,
    updated_at      TEXT NOT NULL
);
