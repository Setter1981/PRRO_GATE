-- Reverse of 053_shifts_detached_closing.sql: drops `ux_shifts_one_working_per_fn` and recreates
-- the two indexes it replaced, `uq_active_shift_per_fiscal` (001_baseline.sql) and
-- `ux_shifts_one_open_per_fn` (026_shifts_one_open_per_fn.sql), exactly as they were. No row is
-- written or changed.
--
-- REFUSED BY DESIGN while ANY detached shift exists. The previous program would never close such
-- a row: its drain and its release act on the register's current shift only. The way back opens
-- again once the link is back and the drain has closed the detached shifts.
--
-- The refusal is the guard below, FIRST: a scratch table whose named CHECK fails when the ledger
-- holds a detached shift. The failure fails this script, the runner's one transaction rolls back
-- (the scratch table with it) and the rollback of the release is REFUSED, changing nothing; the
-- error names the constraint. When the ledger holds none, the table is dropped at once and the
-- structure is exactly what it was. (The old indexes would refuse only a detached
-- CLOSING_LOCAL_PENDING_DRAIN row beside another row of the old active set — not a detached shift
-- in manual reconciliation, nor a lone one beside a current shift that is CLOSED or in manual
-- reconciliation; hence the guard.)
--
-- "Detached" is the notion of `shifts::detached_for_fn_tx`: a row in one of the two states below
-- whose id is not the register's `node_state.current_shift_id`.
--   * CLOSING_LOCAL_PENDING_DRAIN — a shift whose Z was issued offline, left behind when the next
--     shift opened beside it; only this program's drain closes it (edge 13, row only).
--   * REQUIRES_MANUAL_RECONCILIATION — such a shift after a drain reject escalated it (edge 14);
--     only this program's detached release returns it to CLOSING_LOCAL_PENDING_DRAIN (the previous
--     program's release reopens the CURRENT shift only).
-- A register with no `node_state` row, or a NULL current shift, has no current shift: every such
-- row of it counts as detached (the safe side) — hence the LEFT JOIN and `IS NOT`. The register's
-- CURRENT shift in either state (today's ordinary offline Z, or an escalated current shift) is not
-- detached and does not refuse.
CREATE TABLE undo_053_guard (
    detached INTEGER NOT NULL,
    CONSTRAINT a_detached_shift_exists_the_way_back_is_refused_until_the_drain_closes_it
        CHECK (detached = 0)
);
INSERT INTO undo_053_guard (detached)
SELECT COUNT(*) FROM shifts s
LEFT JOIN node_state n ON n.fiscal_number = s.fiscal_number
WHERE s.state IN ('CLOSING_LOCAL_PENDING_DRAIN', 'REQUIRES_MANUAL_RECONCILIATION')
  AND s.shift_id IS NOT n.current_shift_id;
DROP TABLE undo_053_guard;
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
