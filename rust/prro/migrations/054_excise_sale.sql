-- 054 — excise_sale_settings: a register's "sale of excisable goods is allowed" setting (operator
-- decision 2026-12-16)
--
-- WHY
-- ---
-- Law of Ukraine № 3817-IX: the Unified register of licensees lists, for a licence to sell
-- excisable goods, the fiscal numbers of the registers it covers (art. 34), and from 1 January 2027
-- a sale of excisable goods through a register that is not in that register is fined 200 % of the
-- goods' value, at least 85 minimum wages (art. 73 part 2 point 23). Some excisable goods need no
-- licence at retail — wine without added spirit (art. 16 part 7, art. 2 part 4) — yet still sit on
-- an excise tax group. So a register carries the operator's PERMISSION, "sale of excisable goods
-- is allowed": turned on when the register's fiscal number is entered in the licence, or when the
-- shop sells only excisable goods that need none. Without it a SALE with a line in an excise tax
-- group is refused before anything is minted; a line in an excise group must also carry a УКТ ЗЕД
-- code, on a sale and on a return.
--
-- The same row carries a second setting, "sale by whole bottles only" (the strict check of excise
-- stamps; operator rulings 2026-12-16). Alcohol is also sold by the portion — a bar pours one
-- bottle into many receipts (the same stamp lawfully repeats across receipts), a cocktail is one
-- unit with two stamps — so the count of stamps is checked only where the operator turns it on:
-- then every line that carries stamps, of a sale or a return, carries one stamp per bottle — sold
-- by the piece (a shop: a whole quantity, as many stamps as units) or sold by volume (a
-- restaurant: the quantity is litres, one stamp per line) — and no stamp repeats in the receipt.
-- On every register, whatever the setting, a stamp is exactly 4 Latin capital letters and 6
-- digits as given (the paper stamp's series and number; the tax service does not check the shape)
-- and must not repeat in one line.
--
-- WHO READS IT
-- ------------
-- `db::repositories::excise_sale_settings::get` — called by the ingress conversion
-- (`runtime::ingress::convert::convert_to_signer_payload`, the excise guard beside the forbidden
-- group guard; a pool read BEFORE the inbox insert and outside any write transaction) when a SALE
-- has a line in an excise group or a receipt carries excise stamps, and by the register's
-- settings page of the admin UI.
--
-- WHO WRITES IT
-- -------------
-- `admin_w4_z0::set_excise_sale_by` only — called by `prro admin set-excise-sale` and by the
-- register's settings page of the admin UI (one implementation, two entries), in one short
-- `BEGIN IMMEDIATE` transaction with its audit row `ADMIN_FN_EXCISE_SALE_SET`; it writes both
-- settings (the one not changed keeps its stored value).
--
-- ROWS
-- ----
-- No row = NOT allowed and NOT by whole bottles only (the defaults) — existing registers included:
-- a register that sold excisable goods before this migration must have the setting turned on by
-- the operator. The settings are read at the moment a request is converted: a request already
-- accepted (in the inbox) is not judged again — its retry, its re-issue offline and its recovery
-- carry on.
--
-- NUMBER
-- ------
-- 054 — the number assigned to this change; 053 is reserved by an already designed change, lower
-- free numbers belong to other branches (sqlx applies a missing lower version after a higher one).
-- Additive: one new table; no existing row changes meaning. Never edit this file once applied
-- (sqlx checksums).

CREATE TABLE excise_sale_settings (
    fiscal_number TEXT PRIMARY KEY REFERENCES fiscal_number_config(fiscal_number),
    -- 1 — the register may sell excisable goods; 0 — it may not.
    allowed          INTEGER NOT NULL CHECK (allowed IN (0, 1)),
    -- 1 — sale by whole bottles only: the strict check of excise stamps (one per bottle); 0 —
    -- stamps are not counted (alcohol poured by the portion).
    whole_units_only INTEGER NOT NULL CHECK (whole_units_only IN (0, 1)),
    -- When it was last changed (RFC 3339, UTC).
    updated_at    TEXT NOT NULL
) STRICT;
