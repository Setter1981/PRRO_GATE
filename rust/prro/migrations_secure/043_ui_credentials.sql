-- Migration 043 (secure database): `ui_credentials` — the PINs of the local admin page.
--
-- WHY
-- ---
-- The gateway serves a local web admin page (`admin_ui`, slice A: read-only + login). It is
-- opened with an ADMIN PIN; a later slice adds a cashier console opened with a per-cashier
-- PIN. Factory default for both: 2101 (operator ruling 2026-12-09). This table holds what is
-- needed to check a PIN and to slow down guessing it — never the PIN itself.
--
-- WHY THE SECURE DATABASE
-- -----------------------
-- A PIN hash is credential material: like the operators' key passwords (020) it stays out
-- of the main ledger file and out of the ledger's backup tooling, in the owner-only
-- (`chmod 0o600`) secure file. Nothing in the write path reads it.
--
-- NUMBER
-- ------
-- 043 — the next number free in BOTH migration sets (the main set ends at 042, this set at
-- 022). Each database tracks its own checksums in its own `_sqlx_migrations`, so the gap
-- from 022 is harmless, and a number that exists in only one directory cannot be confused
-- with a migration of the other set. Never edit this file once applied (sqlx checksums).
--
-- ROWS ARE WRITTEN LAZILY
-- -----------------------
-- No row for a subject = the factory default PIN is in force and nobody has failed to enter
-- it. A row appears on the first failed attempt (counters only, `salt`/`pin_hash` NULL —
-- still the default PIN) or on the first PIN change (salt + hash written). `pin_hash IS NULL`
-- therefore always means "the default PIN is in force" and the page shows its warning.
--
-- COLUMNS
-- -------
--   role / subject_id — whose PIN: ('admin', 'admin') for the admin page; ('cashier',
--                       <operator_id>) for a cashier (slice B — the same person may work on
--                       several registers with one PIN).
--   salt              — 16 random bytes, new on every change.
--   pin_hash          — PBKDF2-HMAC-SHA256(pin, salt, kdf_iterations), 32 bytes.
--   kdf_iterations    — stored per row, so raising the work factor later re-hashes on the
--                       next change without invalidating existing rows.
--   failed_attempts   — consecutive wrong entries since the last success / lock.
--   locked_until      — RFC 3339 UTC; set for 5 minutes after the 5th wrong entry.
--   changed_at        — RFC 3339 UTC of the last PIN change (NULL while the default holds).

CREATE TABLE ui_credentials (
    role            TEXT    NOT NULL CHECK (role IN ('admin', 'cashier')),
    subject_id      TEXT    NOT NULL CHECK (length(subject_id) > 0),
    salt            BLOB             CHECK (salt IS NULL OR length(salt) = 16),
    pin_hash        BLOB             CHECK (pin_hash IS NULL OR length(pin_hash) = 32),
    kdf_iterations  INTEGER          CHECK (kdf_iterations IS NULL OR kdf_iterations >= 1),
    failed_attempts INTEGER NOT NULL DEFAULT 0 CHECK (failed_attempts >= 0),
    locked_until    TEXT,
    changed_at      TEXT,
    PRIMARY KEY (role, subject_id),
    -- A hash is meaningless without its salt and work factor: all three or none.
    CHECK ((salt IS NULL AND pin_hash IS NULL AND kdf_iterations IS NULL)
        OR (salt IS NOT NULL AND pin_hash IS NOT NULL AND kdf_iterations IS NOT NULL))
) STRICT;
