-- 057 — ux_fd_fn_zrn no longer counts a Z a "not accepted" ruling took out of the chain
--
-- WHY
-- ---
-- 050 let a definitely refused Z give its number back, so that the retried Z carries it (operator
-- decision 2026-12-13: no gap in the register's Z numbering). An offline Z can also die by a
-- person's ruling on a held offline document (`NotAcceptedOffline`), in two shapes:
--   * CANCELLED — the Z stood behind the ruled-out document and never left the gateway: the only
--     edge into CANCELLED is out of OFFLINE_LOCAL_ACK, which a document leaves for SENDING before
--     its first send and never enters again;
--   * REQUIRES_MANUAL_RECONCILIATION with `chain_superseded_at` (039) — the Z is the ruled-out
--     document itself: by the ruling the tax service does not hold it.
-- Neither number was ever accepted. The ruling's transaction gives it back to the counter
-- (`node_state::give_back_z_report_number`, guarded: counter exactly N+1), the dead document keeps
-- N as its record, and the shift's next Z carries N. The 050 index refused that N. From this
-- migration on these two shapes do not hold their number either; every other state still does —
-- a document in manual reconciliation nobody ruled out included (the tax service may have it) — so
-- two live or issued Z reports of one register can never share a number.
--
-- SAFETY
-- ------
-- The new index is a strict relaxation of 050's (same name, same columns, a narrower WHERE): every
-- database that satisfied the old index satisfies the new one, so the CREATE cannot fail on an
-- existing installation. No row is read or written; nothing else in the schema is touched. A gap
-- left before this migration stays: no number is changed after the fact.
--
-- ORDER
-- -----
-- Needs `chain_superseded_at` (039) and replaces 050's index. A later migration that rebuilds
-- `fiscal_documents` must recreate this index in THIS form.

DROP INDEX IF EXISTS ux_fd_fn_zrn;
CREATE UNIQUE INDEX ux_fd_fn_zrn
    ON fiscal_documents(fiscal_number, z_report_number)
    WHERE z_report_number IS NOT NULL AND state <> 'REJECTED' AND state <> 'CANCELLED'
      AND NOT (state = 'REQUIRES_MANUAL_RECONCILIATION' AND chain_superseded_at IS NOT NULL);
