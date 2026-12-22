-- Reverse of 057_fiscal_documents_zrn_excludes_ruled_out.sql: `ux_fd_fn_zrn` back in the form of
-- 050_fiscal_documents_zrn_excludes_rejected.sql. No document is written or changed.
--
-- REFUSED BY DESIGN while two documents the 050 index counts share a Z number: a Z a "not
-- accepted" ruling took out of the chain, and the Z that carried its number afterwards. The 050
-- index cannot hold both, and neither number may be changed — each is in its signed document.
-- Unlike 053's, this refusal does not end by itself.
--
-- The refusal is the guard below, FIRST: a scratch table whose named CHECK fails when the ledger
-- holds such a pair. The failure fails this script, the runner's one transaction rolls back (the
-- scratch table with it) and the rollback of the release is REFUSED, changing nothing; the error
-- names the constraint. When there is none, the table is dropped at once.
--
-- One value is put back: the counter of a register whose number was given back and NOT yet carried
-- again. The previous program keeps a ruled-out Z's number taken (its index counts it), so its
-- counter stands past it; left at that number, its next Z would fail on the index and the shift
-- could not be closed. The counter only rises, to where the previous program would have it.
CREATE TABLE undo_057_guard (
    shared INTEGER NOT NULL,
    CONSTRAINT a_ruled_out_z_number_was_carried_again_the_way_back_is_refused
        CHECK (shared = 0)
);
INSERT INTO undo_057_guard (shared)
SELECT COUNT(*) FROM (
    SELECT 1 FROM fiscal_documents
    WHERE z_report_number IS NOT NULL AND state <> 'REJECTED'
    GROUP BY fiscal_number, z_report_number
    HAVING COUNT(*) > 1
);
DROP TABLE undo_057_guard;
UPDATE node_state
SET next_z_report_number = (
    SELECT MAX(d.z_report_number) + 1 FROM fiscal_documents d
    WHERE d.fiscal_number = node_state.fiscal_number
      AND d.z_report_number IS NOT NULL AND d.state <> 'REJECTED'
)
WHERE next_z_report_number <= (
    SELECT MAX(d.z_report_number) FROM fiscal_documents d
    WHERE d.fiscal_number = node_state.fiscal_number
      AND d.z_report_number IS NOT NULL AND d.state <> 'REJECTED'
);
DROP INDEX IF EXISTS ux_fd_fn_zrn;
CREATE UNIQUE INDEX ux_fd_fn_zrn
    ON fiscal_documents(fiscal_number, z_report_number)
    WHERE z_report_number IS NOT NULL AND state <> 'REJECTED';
