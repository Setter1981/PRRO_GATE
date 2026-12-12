-- Migration 047 (secure database): a cashier's NEXT key, staged ahead of the switch.
--
-- WHY
-- ---
-- A cashier's key expires; the owner registers the renewed key at the tax service (form
-- 5-ПРРО, per register) and gives it to the gateway BEFORE the old one runs out. Inside a
-- shift every document except its close must be signed by the key that opened it (DPS
-- `-2 there can be only one signatory within a shift`), so the new key cannot simply replace
-- the old one: it is STAGED on the cashier's active row and becomes the current key at the
-- first moment this cashier has no open shift on the register (`crate::cashier_keys`).
--
-- THE SWITCH
-- ----------
-- The switch deactivates the row (kept for the audit trail, as every rotation row is) and
-- inserts a new active row with the staged path and password, the same cashier, register,
-- name and primary flag. The staged columns of the old row are cleared in the same
-- transaction, so a password is stored at most once per key.
--
-- COLUMNS (all NULL — nothing staged — on every existing row)
-- -------
--   next_key_path      — path of the staged key file.
--   next_key_pass_enc  — its password, encoded exactly as `key_pass_enc` is (Coding).
--   next_staged_at     — RFC 3339 UTC, when it was staged.
--   next_valid_to      — RFC 3339 UTC, the staged certificate's end of validity, as read at
--                        staging (NULL when the loader yields no date, i.e. in tests).
--   next_problem       — why the last switch attempt could not load the staged key (NULL:
--                        none); shown to the owner until a switch succeeds or a new key is
--                        staged.
--
-- NUMBER
-- ------
-- 047 — the next number free in BOTH migration sets (main ends at 046, this set at 043), as
-- 043 explains. Never edit this file once applied (sqlx checksums).

ALTER TABLE operators ADD COLUMN next_key_path TEXT
    CHECK (next_key_path IS NULL OR length(next_key_path) > 0);
ALTER TABLE operators ADD COLUMN next_key_pass_enc BLOB
    CHECK ((next_key_pass_enc IS NULL) = (next_key_path IS NULL));
ALTER TABLE operators ADD COLUMN next_staged_at TEXT
    CHECK ((next_staged_at IS NULL) = (next_key_path IS NULL));
ALTER TABLE operators ADD COLUMN next_valid_to TEXT;
ALTER TABLE operators ADD COLUMN next_problem TEXT;
