-- The health figures (optional contract fields, schema 1): NULL = the gateway did not
-- report it ("unknown", never "bad").

-- Seconds since the register's current shift opened; NULL when no shift is open.
ALTER TABLE registers ADD COLUMN shift_age_s INTEGER;
-- Seconds the register's current offline session has lasted; NULL when none is open.
ALTER TABLE registers ADD COLUMN offline_session_age_s INTEGER;

-- The gateway's database backups: switched on (0/1), interval, age of the older of the newest
-- good copies of the main and the secure database (NULL when either has none).
ALTER TABLE installations ADD COLUMN backup_enabled INTEGER;
ALTER TABLE installations ADD COLUMN backup_interval_s INTEGER;
ALTER TABLE installations ADD COLUMN backup_age_s INTEGER;
-- Breaches the gateway's ledger check found; NULL = not measured.
ALTER TABLE installations ADD COLUMN ledger_violations INTEGER;
