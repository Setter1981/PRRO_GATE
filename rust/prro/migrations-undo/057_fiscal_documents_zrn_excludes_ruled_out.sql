-- Reverse of 057_fiscal_documents_zrn_excludes_ruled_out.sql: `ux_fd_fn_zrn` back in the form of
-- 050_fiscal_documents_zrn_excludes_rejected.sql. Never refused, on any ledger.
--
-- WHAT IT REWRITES. 050's index counts the Z reports a "not accepted" ruling took out of the chain
-- (`CANCELLED`, or in manual reconciliation with `chain_superseded_at`); 057's does not, and a
-- number such a dead Z gave back may be another Z's by now, or be the next one the counter hands
-- out. The dead Z's column `z_report_number` becomes NULL exactly there:
--   * a row 057's index counts carries the number on the same register;
--   * or the register's counter has not passed it (given back, not used yet): the previous
--     program's next Z takes it, no gap;
--   * or a LATER dead Z carries it (given back, used again, that Z ruled out as well): of the two
--     the last one keeps it.
-- Every other row stays as it is: a dead Z whose number stayed a gap keeps it, and so does every
-- row of a database where nothing was given back.
--
-- WHY NOTHING IS LOST. The column is a copy. The number stays in the document's signed XML, which
-- is not touched, and in the ruling's `OPERATOR_COMPLETION` audit row (`z_numbers_given_back`: the
-- document and its number). A Z without a number is a shape the previous program knows: every Z is
-- one until it is signed.
--
-- WHY THE CREATE CANNOT FAIL. The rows 057's index counts share no number among themselves; after
-- the UPDATE a dead Z that still has one shares it neither with them nor with another dead Z.
UPDATE fiscal_documents SET z_report_number = NULL
WHERE z_report_number IS NOT NULL
  AND (state = 'CANCELLED'
       OR (state = 'REQUIRES_MANUAL_RECONCILIATION' AND chain_superseded_at IS NOT NULL))
  AND (z_report_number >= (SELECT n.next_z_report_number FROM node_state n
                           WHERE n.fiscal_number = fiscal_documents.fiscal_number)
       OR EXISTS (
           SELECT 1 FROM fiscal_documents o
           WHERE o.fiscal_number = fiscal_documents.fiscal_number
             AND o.z_report_number = fiscal_documents.z_report_number
             AND o.state <> 'REJECTED'
             AND (NOT (o.state = 'CANCELLED'
                       OR (o.state = 'REQUIRES_MANUAL_RECONCILIATION'
                           AND o.chain_superseded_at IS NOT NULL))
                  OR o.lnd > fiscal_documents.lnd)));
DROP INDEX IF EXISTS ux_fd_fn_zrn;
CREATE UNIQUE INDEX ux_fd_fn_zrn
    ON fiscal_documents(fiscal_number, z_report_number)
    WHERE z_report_number IS NOT NULL AND state <> 'REJECTED';
