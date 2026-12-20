-- Reverse of 053_shifts_detached_closing.sql: drops `ux_shifts_one_working_per_fn` and recreates
-- the two indexes it replaced, `uq_active_shift_per_fiscal` (001_baseline.sql) and
-- `ux_shifts_one_open_per_fn` (026_shifts_one_open_per_fn.sql), exactly as they were. No row is
-- written or changed.
--
-- REFUSED BY DESIGN on a ledger that holds a detached shift (a CLOSING_LOCAL_PENDING_DRAIN row
-- beside another row of the same register in an active state — CREATED, OPENING,
-- OPENED_LOCAL_PENDING_DRAIN, OPENED, CLOSING_LOCAL_PENDING_DRAIN or CLOSING): the old indexes
-- count CLOSING_LOCAL_PENDING_DRAIN, so they cannot be created there, this script fails, the
-- runner's transaction rolls back and the rollback of the release is REFUSED, changing nothing.
-- The previous program cannot work on such a ledger (it knows one active shift per register).
-- The way back opens again once the link is back and the drain has closed the detached shifts.
DROP INDEX ux_shifts_one_working_per_fn;
CREATE UNIQUE INDEX uq_active_shift_per_fiscal
    ON shifts(fiscal_number)
    WHERE state IN (
        'CREATED',
        'OPENING',
        'OPENED_LOCAL_PENDING_DRAIN',
        'OPENED',
        'CLOSING_LOCAL_PENDING_DRAIN',
        'CLOSING'
    );
CREATE UNIQUE INDEX ux_shifts_one_open_per_fn
    ON shifts(fiscal_number)
    WHERE state IN (
        'CREATED',
        'OPENING',
        'OPENED_LOCAL_PENDING_DRAIN',
        'OPENED',
        'CLOSING_LOCAL_PENDING_DRAIN',
        'CLOSING'
    );
