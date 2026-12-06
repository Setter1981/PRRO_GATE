-- Migration 022: several active operators per register, one primary, a role.
--
-- Operator rulings 2026-12-05 / 12-06 (docs/superpowers/plans/
-- 2026-12-06-operators-and-live-provisioning.md, slice P1):
--   * a register has a PRIMARY operator and several additional ones;
--   * every cashier signs with their OWN key;
--   * there are two legal roles, cashier and senior cashier, and the primary is
--     normally the senior.
--
-- Migration 020 allowed exactly ONE active operator per fiscal_number
-- (`operators_active_fn_uidx`). That index is replaced by two narrower ones:
--   * `operators_primary_fn_uidx`   — at most one active PRIMARY per fiscal_number;
--   * `operators_active_op_fn_uidx` — the same cashier (operator_id = INN) is active at
--     most once per fiscal_number.
-- Inactive history rows stay unconstrained, as before.
--
-- `role` is stored now and enforced by slice P2 (who may close another's shift, who may
-- do cash in / cash out). It is a local fact set by the admin command, so the rules work
-- with DPS unreachable.

ALTER TABLE operators
    ADD COLUMN is_primary INTEGER NOT NULL DEFAULT 0
        CHECK (is_primary IN (0, 1));

ALTER TABLE operators
    ADD COLUMN role TEXT NOT NULL DEFAULT 'CASHIER'
        CHECK (role IN ('CASHIER', 'SENIOR'));

-- Every operator active today was the ONLY active one on its register (the 020 index
-- guaranteed it): it becomes that register's primary, and — per the operator's ruling —
-- its senior cashier. Inactive history rows keep the defaults.
UPDATE operators
   SET is_primary = 1,
       role = 'SENIOR'
 WHERE is_active = 1;

DROP INDEX operators_active_fn_uidx;

CREATE UNIQUE INDEX operators_primary_fn_uidx
    ON operators (fiscal_number)
    WHERE is_active = 1 AND is_primary = 1;

CREATE UNIQUE INDEX operators_active_op_fn_uidx
    ON operators (fiscal_number, operator_id)
    WHERE is_active = 1;
