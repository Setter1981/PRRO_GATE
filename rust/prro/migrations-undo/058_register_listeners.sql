-- 058 reversed: the table goes away. Reversible: the forward migration only created it, no other
-- row was touched. What is lost: the listeners made on the settings page — a program without 058
-- serves only the listeners of its config file, so a register whose listener was made on the page
-- is not reachable by the cash-register program until a [[listeners]] entry is added for it (or
-- the newer program comes back and its listener is made again).

DROP TABLE register_listeners;
