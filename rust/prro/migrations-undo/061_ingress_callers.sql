-- Reverse of 061_ingress_callers.sql: both tables go away. The forward migration only created them,
-- no other row was touched.
--
-- REFUSED BY DESIGN while ANY register answers the network, asks a key on this computer, or speaks
-- HTTPS (operator's decision, 2027-01-01; HTTPS with it). A program without 061 knows none of the
-- three: it answers this computer only, asks nobody for a key and speaks plain HTTP. Going back
-- silently would cut off the calling programs of other computers, open a register whose key was its
-- protection (a layer in front of the gateway makes every caller look local), and carry in the clear
-- what somebody had encrypted.
--
-- What a person does first, for every register, in this order (the second is refused while the
-- first is on):
--   prro admin set-network <FN> off
--   prro admin set-caller-key-required <FN> off
--   prro admin tls off <FN>
-- and, where a layer in front of the gateway relied on the key, stops that layer BEFORE the second.
-- Then the way back is open.
--
-- The key requirement of a DEREGISTERED register is not counted: it issues nothing for anybody, and
-- its requirement can no longer be turned off. Its network and its HTTPS are counted, and can be.
--
-- What is still lost: the callers' keys (made again when the newer program comes back) and the list
-- of web pages that may call. The certificate files (`tls/` beside the database) stay where they
-- are; the older program does not read them.
--
-- The refusal is the guard below, FIRST: a scratch table whose named CHECK fails when such a
-- register exists. The failure fails this script, the runner's one transaction rolls back (the
-- scratch table with it) and the rollback of the release is REFUSED, changing nothing; the error
-- names the constraint.
CREATE TABLE undo_061_guard (
    in_use INTEGER NOT NULL,
    CONSTRAINT a_register_accepts_the_network_or_asks_a_key_or_speaks_https_the_way_back_is_refused
        CHECK (in_use = 0)
);
INSERT INTO undo_061_guard (in_use)
SELECT COUNT(*) FROM ingress_caller_settings s
LEFT JOIN node_state n ON n.fiscal_number = s.fiscal_number
WHERE s.accept_network = 1
   OR s.tls = 1
   OR (s.key_required = 1 AND n.mode IS NOT 'DEREGISTERED');
DROP TABLE undo_061_guard;

DROP TABLE caller_keys;
DROP TABLE ingress_caller_settings;
