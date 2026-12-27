-- Reverse of 060_node_mode_deregistered.sql: `node_state` with the mode CHECK of 001_baseline.sql,
-- without the trigger `node_state_deregistered_is_final`. Every column of every row is copied.
--
-- REFUSED BY DESIGN while ANY register is DEREGISTERED. The previous program does not know the
-- mode: the CHECK could not hold it, and in any other mode that program would sell on a register
-- the tax service no longer holds and send its undelivered documents again and again. The mode is
-- final, so on such a database this way back stays closed.
--
-- The refusal is the guard below, FIRST: a scratch table whose named CHECK fails when a
-- deregistered register exists. The failure fails this script, the runner's one transaction rolls
-- back (the scratch table with it) and the rollback of the release is REFUSED, changing nothing;
-- the error names the constraint.
CREATE TABLE undo_060_guard (
    deregistered INTEGER NOT NULL,
    CONSTRAINT a_deregistered_register_exists_the_way_back_is_refused
        CHECK (deregistered = 0)
);
INSERT INTO undo_060_guard (deregistered)
SELECT COUNT(*) FROM node_state WHERE mode = 'DEREGISTERED';
DROP TABLE undo_060_guard;

CREATE TABLE node_state_old (
    fiscal_number               TEXT    PRIMARY KEY,
    mode                        TEXT    NOT NULL  CHECK (mode IN ('ONLINE','GOING_OFFLINE','OFFLINE','GOING_ONLINE','BLOCKED','STOP_MODE','CRYPTO_DEGRADED')),
    shift_state                 TEXT    NOT NULL  CHECK (shift_state IN (
        'CREATED',
        'OPENING',
        'OPENED_LOCAL_PENDING_DRAIN',
        'OPENED',
        'CLOSING_LOCAL_PENDING_DRAIN',
        'CLOSING',
        'CLOSED',
        'REQUIRES_MANUAL_RECONCILIATION',
        'ERROR'
    )),
    current_shift_id            BLOB,
    current_offline_session_id  BLOB,
    next_lnd                    INTEGER NOT NULL  CHECK (next_lnd >= 1),
    backend_profile_id          TEXT,
    transport_profile_id        TEXT,
    readiness_state             TEXT    NOT NULL DEFAULT 'STARTING'  CHECK (readiness_state IN ('STARTING','RECOVERING','READY','DEGRADED','STOPPED')),
    recovery_stage              TEXT    NOT NULL DEFAULT 'BOOT'  CHECK (recovery_stage IN ('BOOT','PHASE1','PHASE2','DONE','FAILED')),
    current_month_offline_seconds INTEGER NOT NULL DEFAULT 0,
    last_known_unsigned_xml_sha256 BLOB  CHECK (last_known_unsigned_xml_sha256 IS NULL OR length(last_known_unsigned_xml_sha256) = 32),
    last_fs_ping_at             TEXT,
    updated_at                  TEXT    NOT NULL DEFAULT (CURRENT_TIMESTAMP),
    next_z_report_number        INTEGER NOT NULL DEFAULT 1  CHECK (next_z_report_number >= 1),
    delivery_generation INTEGER NOT NULL DEFAULT 0
        CHECK (delivery_generation >= 0),
    active_delivery_reservation_id BLOB
        CHECK (active_delivery_reservation_id IS NULL OR length(active_delivery_reservation_id) = 16),
    FOREIGN KEY (fiscal_number) REFERENCES fiscal_number_config(fiscal_number) ON DELETE RESTRICT
) STRICT;

INSERT INTO node_state_old (
    fiscal_number, mode, shift_state, current_shift_id, current_offline_session_id, next_lnd,
    backend_profile_id, transport_profile_id, readiness_state, recovery_stage,
    current_month_offline_seconds, last_known_unsigned_xml_sha256, last_fs_ping_at, updated_at,
    next_z_report_number, delivery_generation, active_delivery_reservation_id
)
SELECT
    fiscal_number, mode, shift_state, current_shift_id, current_offline_session_id, next_lnd,
    backend_profile_id, transport_profile_id, readiness_state, recovery_stage,
    current_month_offline_seconds, last_known_unsigned_xml_sha256, last_fs_ping_at, updated_at,
    next_z_report_number, delivery_generation, active_delivery_reservation_id
FROM node_state;

DROP TABLE node_state;
ALTER TABLE node_state_old RENAME TO node_state;

CREATE TRIGGER node_state_updated_at
AFTER UPDATE ON node_state
BEGIN
    UPDATE node_state SET updated_at = CURRENT_TIMESTAMP WHERE fiscal_number = NEW.fiscal_number;
END;

CREATE TRIGGER node_state_active_reservation_id_check
BEFORE UPDATE OF active_delivery_reservation_id ON node_state
WHEN NEW.active_delivery_reservation_id IS NOT NULL
  AND length(NEW.active_delivery_reservation_id) <> 16
BEGIN SELECT RAISE(ABORT, 'node_state.active_delivery_reservation_id must be NULL or 16 bytes'); END;

CREATE TRIGGER node_state_delivery_generation_check
BEFORE UPDATE OF delivery_generation ON node_state
WHEN NEW.delivery_generation < 0
BEGIN SELECT RAISE(ABORT, 'node_state.delivery_generation must be >= 0'); END;

CREATE TRIGGER node_state_delivery_generation_monotone
BEFORE UPDATE OF delivery_generation ON node_state
WHEN NEW.delivery_generation < OLD.delivery_generation
BEGIN SELECT RAISE(ABORT, 'node_state.delivery_generation is monotonic — cannot decrease (ABA hazard)'); END;
