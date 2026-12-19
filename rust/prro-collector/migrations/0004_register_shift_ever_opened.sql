-- prro-collector schema 4: whether a register has ever worked. Additive: applied in place at
-- the next start; existing rows get NULL until their next report.

-- The report's `shift_ever_opened`: 1 — a shift was opened on this register on its gateway,
-- 0 — never (it has no offline codes yet, and "few codes" is no reason), NULL — the gateway
-- does not say (judged as before: few codes are a reason).
ALTER TABLE registers ADD COLUMN shift_ever_opened INTEGER;
