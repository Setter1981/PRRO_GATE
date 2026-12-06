-- Migration 022: several active operators per register, one of them primary.
--
-- Operator rulings 2026-12-05 / 12-06 (docs/superpowers/plans/
-- 2026-12-06-operators-and-live-provisioning.md, slice P1):
--   * a register has a PRIMARY operator and several additional ones;
--   * every cashier signs with their OWN key.
--
-- Migration 020 allowed exactly ONE active operator per fiscal_number
-- (`operators_active_fn_uidx`). That index is replaced by two narrower ones:
--   * `operators_primary_fn_uidx`   — at most one active PRIMARY per fiscal_number;
--   * `operators_active_op_fn_uidx` — the same cashier (operator_id = INN) is active at
--     most once per fiscal_number.
-- Inactive history rows stay unconstrained, as before.
--
-- NO role column. Whether an operator is a cashier or a senior cashier is fixed when the
-- register's form 5-ПРРО is filed, i.e. it is the tax service's fact, and DPS reports it
-- per operator (`RroInfoResponse.Operator.senior`). A locally typed role could only
-- disagree with it. Reading and caching the DPS role is slice P2.

ALTER TABLE operators
    ADD COLUMN is_primary INTEGER NOT NULL DEFAULT 0
        CHECK (is_primary IN (0, 1));

-- Every operator active today was the ONLY active one on its register (the 020 index
-- guaranteed it): it becomes that register's primary. Inactive history rows keep 0.
UPDATE operators
   SET is_primary = 1
 WHERE is_active = 1;

DROP INDEX operators_active_fn_uidx;

CREATE UNIQUE INDEX operators_primary_fn_uidx
    ON operators (fiscal_number)
    WHERE is_active = 1 AND is_primary = 1;

CREATE UNIQUE INDEX operators_active_op_fn_uidx
    ON operators (fiscal_number, operator_id)
    WHERE is_active = 1;
