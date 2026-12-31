-- 061 — ingress_caller_settings and caller_keys: who may call a register's listener (operator's
-- decisions of 2026-12-31: a calling program on another computer may call the gateway, with a key)
--
-- WHY
-- ---
-- Until now a listener answered on this computer only, and that address was the whole protection. A
-- program on another computer needs the listener to answer on the network, and then it has to say
-- who it is: by a caller's key. The same key may be required on a listener that stays on this
-- computer, for a layer in front of the gateway (it makes every caller look local). A trading program
-- that is a page in a browser needs its origin listed. HTTPS on the listener itself is an optional
-- capability, off by default; it never takes the place of the key.
--
-- WHO READS IT
-- ------------
-- `runtime::ingress::callers` - the ONE place that decides whether a request may be served, at every
-- request, before its body is read; `runtime::page_listeners::load` - the ONE place that says at
-- which address a listener answers, and whether over HTTPS; the status (the certificate's end);
-- `prro doctor`; `prro admin caller-key list`, `tls show`. Never the write path.
--
-- WHO WRITES IT
-- -------------
-- `admin_w4_z0` only - `set_network_by`, `set_caller_key_required_by`, `set_origins_by`,
-- `add_caller_key_by`, `revoke_caller_key_by`, and `admin_tls`'s actions through the same writer -
-- each in one short `BEGIN IMMEDIATE` transaction with its audit row.
--
-- ROWS
-- ----
-- `ingress_caller_settings`: no row = the defaults: this computer only, no key, no page, HTTP. Every
-- existing register is served as before. `caller_keys`: only the SHA-256 of a key is kept, the key
-- itself is shown once, when it is made. A revoked key keeps its row (its `key_id` is never given
-- again); at most 8 of a register's keys are live at a time (the action's rule, not the table's).
--
-- NUMBER
-- ------
-- 061 - the next free number. Additive: two new tables; no existing row changes. Never edit this
-- file once applied (sqlx checksums).

CREATE TABLE ingress_caller_settings (
    fiscal_number   TEXT PRIMARY KEY
                    REFERENCES fiscal_number_config(fiscal_number) ON DELETE CASCADE,
    -- 1 - the register's listener answers on the network too, not on this computer only.
    accept_network  INTEGER NOT NULL DEFAULT 0 CHECK (accept_network IN (0, 1)),
    -- 1 - a caller's key is required also on a listener of this computer only.
    key_required    INTEGER NOT NULL DEFAULT 0 CHECK (key_required IN (0, 1)),
    -- The web pages that may call: a JSON array of origins, `scheme://host[:port]`.
    allowed_origins TEXT NOT NULL DEFAULT '[]'
                    CHECK (json_valid(allowed_origins) AND json_type(allowed_origins) = 'array'),
    -- 1 - the listener speaks HTTPS on its port, 0 - plain HTTP. The certificate and its private key
    -- are files beside the database (`tls/<fiscal number>.crt`, `.key`), never rows: a copy of the
    -- database carries no private key.
    tls             INTEGER NOT NULL DEFAULT 0 CHECK (tls IN (0, 1)),
    -- When it was last changed (RFC 3339, UTC).
    updated_at      TEXT NOT NULL
) STRICT;

CREATE TABLE caller_keys (
    fiscal_number TEXT NOT NULL
                  REFERENCES fiscal_number_config(fiscal_number) ON DELETE CASCADE,
    -- Shown to people: 'k1', 'k2', ... in the order the register's keys were made.
    key_id        TEXT NOT NULL CHECK (length(key_id) > 0),
    -- Which calling program has it, in the operator's words.
    label         TEXT NOT NULL CHECK (length(label) > 0),
    -- SHA-256 of the key's text, lower-case hex.
    key_sha256    TEXT NOT NULL UNIQUE
                  CHECK (length(key_sha256) = 64 AND key_sha256 NOT GLOB '*[^0-9a-f]*'),
    -- RFC 3339, UTC.
    created_at    TEXT NOT NULL,
    -- NULL - the key is live.
    revoked_at    TEXT,
    PRIMARY KEY (fiscal_number, key_id)
) STRICT;
