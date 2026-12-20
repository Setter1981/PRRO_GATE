-- 053 — a shift closed offline may stand beside the register's next shift: the "one active shift
-- per register" unique index no longer counts CLOSING_LOCAL_PENDING_DRAIN. Rewrites no data.
--
-- What: the two unique indexes that said "one active shift per register" with the same predicate
-- — `uq_active_shift_per_fiscal` (001_baseline.sql) and `ux_shifts_one_open_per_fn`
-- (026_shifts_one_open_per_fn.sql), both on `shifts(fiscal_number)` WHERE the state is one of
-- CREATED, OPENING, OPENED_LOCAL_PENDING_DRAIN, OPENED, CLOSING_LOCAL_PENDING_DRAIN, CLOSING — are
-- dropped, and ONE is created in their place: `ux_shifts_one_working_per_fn`, on the same column,
-- WHERE the state is one of the same list less CLOSING_LOCAL_PENDING_DRAIN. So: at most one shift
-- per register that is being opened, is open, or is closing online; any number of shifts whose Z
-- was issued offline and waits for the drain.
--
-- Why: the design "a new shift during a long outage" (variant A, planner 2026-12-20). A shift
-- closed by an offline Z stays CLOSING_LOCAL_PENDING_DRAIN until the drain delivers the Z; the
-- next shift opens beside it and becomes the register's current shift (`node_state.
-- current_shift_id`), the old one is then a DETACHED shift (state CLOSING_LOCAL_PENDING_DRAIN, not
-- current — derived, never stored). Two such rows are legitimate (the second shift closed offline
-- as well, a third opened). Nothing opens a shift beside a closing one before the admission slice;
-- the write path's moves are not changed by this migration.
--
-- Data: no row is written or changed. The new predicate is narrower than the old one, so every
-- ledger that held the old indexes holds the new one; the CREATE cannot fail on such a ledger.
-- The way back: `migrations-undo/053_shifts_detached_closing.sql`.
DROP INDEX uq_active_shift_per_fiscal;
DROP INDEX ux_shifts_one_open_per_fn;
CREATE UNIQUE INDEX ux_shifts_one_working_per_fn
    ON shifts(fiscal_number)
    WHERE state IN (
        'CREATED',
        'OPENING',
        'OPENED_LOCAL_PENDING_DRAIN',
        'OPENED',
        'CLOSING'
    );
