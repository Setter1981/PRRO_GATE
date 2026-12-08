-- 042 — cashier_roles: the role the tax service holds for each cashier of a register
--
-- WHY
-- ---
-- Two kinds of cashier exist by law — a cashier and a senior cashier:
--   * selling and returning in a shift: only the cashier who opened it;
--   * closing the shift: the cashier who opened it OR a senior cashier;
--   * service cash in / out: the cashier who opened it OR a senior cashier.
-- (Operator ruling 2026-12-06.)
--
-- The role is NOT a local setting: it is assigned at the tax service when the register's
-- operators are declared, and the service returns it with the register's operator list
-- (`RroInfoResponse.operators[].senior`, matched to a local operator by the identifiers of
-- their certificate). It has to be known offline too, so it is CACHED here.
--
-- This table is that cache and nothing else: every row is rewritten from the service's
-- answer (`services::cashier_roles::refresh_for_register`). A cashier with no row, or a row
-- with `senior = 0`, is an ordinary cashier — the safe side: an unknown role never grants
-- the senior's permissions.
--
-- WHERE IT IS READ
-- ----------------
-- Inside the write path's own transactions on this database (`stage_acquire` for closing a
-- shift, `stage_send`'s pre-wire guard for service cash) — which is why the cache lives in
-- the MAIN database and not beside `operators` in the secure one: a transaction here cannot
-- read there.
--
-- `cashier_id` is the operator's id as the register names them (`operators.operator_id`,
-- the cashier's tax number) — the same value as `shifts.opened_by_cashier_id` and
-- `fiscal_documents.signed_by_cashier_id`.

CREATE TABLE cashier_roles (
    fiscal_number TEXT    NOT NULL REFERENCES fiscal_number_config(fiscal_number),
    cashier_id    TEXT    NOT NULL CHECK (length(cashier_id) > 0),
    -- 1 = the tax service lists this cashier as senior for this register.
    senior        INTEGER NOT NULL CHECK (senior IN (0, 1)),
    -- The operator status the service returned; NULL when the service did not list the key.
    dps_status    INTEGER,
    -- How the local key was found in the service's list.
    matched_by    TEXT    NOT NULL CHECK (matched_by IN ('CERT_SERIAL', 'SKI', 'NOT_LISTED')),
    -- When the service last answered for this register (RFC 3339, UTC).
    refreshed_at  TEXT    NOT NULL,
    PRIMARY KEY (fiscal_number, cashier_id)
) STRICT;
