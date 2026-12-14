-- 050 — ux_fd_fn_zrn no longer counts a REJECTED document
--
-- WHY
-- ---
-- A Z_REPORT / SHIFT_CLOSE takes its Z number from `node_state.next_z_report_number` when it is
-- signed (`stage_sign`, pinned on `fiscal_documents.z_report_number`) and carries it in the signed
-- document (`<Z NO="…">`). When the tax service DEFINITELY refuses that document (the send routes
-- `Sending → Rejected`), the number was never accepted: the shift is taken back to OPENED and the
-- retried Z must carry the SAME number — no gap in the register's Z numbering (operator decision
-- 2026-12-13). The write path gives the number back to the counter in the reopen's transaction
-- (`node_state::give_back_z_report_number`, guarded: counter exactly N+1), while the refused
-- document keeps N as its record. The old index — unique on (fiscal_number, z_report_number) over
-- EVERY row — refused the retry's N. From this migration on a REJECTED document does not hold its
-- number; every other state (issued, in flight, ABORTED, CANCELLED, held for reconciliation) still
-- does, so two live or issued Z reports of one register can never share a number.
--
-- SAFETY
-- ------
-- The new index is a strict relaxation of the old one (same columns, a narrower WHERE): every
-- database that satisfied the old index satisfies the new one, so the CREATE cannot fail on an
-- existing installation. Same name, same columns; nothing else in the schema is touched (the form
-- follows `ux_fd_active_offline_boundary`, 031, which also leaves refused documents out).
--
-- ORDER
-- -----
-- 045 / 049 are taken by unmerged branches (048 is `print_settings`). sqlx applies a missing lower
-- version after a higher one (as 046 / 047 landed before 045), so this file does not depend on
-- them — but a later migration that rebuilds `fiscal_documents` must recreate this index in THIS
-- form.

DROP INDEX IF EXISTS ux_fd_fn_zrn;
CREATE UNIQUE INDEX ux_fd_fn_zrn
    ON fiscal_documents(fiscal_number, z_report_number)
    WHERE z_report_number IS NOT NULL AND state <> 'REJECTED';
