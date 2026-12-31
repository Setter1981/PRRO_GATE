-- 061 reversed: both tables go away. Reversible: the forward migration only created them, no other
-- row was touched. What is lost: the callers' keys and the settings of who may call. A program without
-- 061 serves every listener on this computer only and asks nobody for a key: the calling programs on
-- other computers lose access until the newer program comes back and their keys are made again, and a
-- web page's origin is no longer known. No listener becomes reachable from the network. A listener of
-- this computer that required a key (a layer in front of the gateway) no longer asks for one: with
-- such a layer, stop it before going back.

DROP TABLE caller_keys;
DROP TABLE ingress_caller_settings;
