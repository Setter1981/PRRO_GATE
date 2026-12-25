-- 059 reversed: the table goes away. Reversible: the forward migration only created it, no other
-- row was touched. What is lost: each register's choice of how its cash console rounds — a program
-- without 059 has no such choice, and its console sends no rounding at all. The receipts already
-- issued keep their rounding (it is in their payload and signed XML); each change stays in the
-- audit log.

DROP TABLE cash_rounding_settings;
