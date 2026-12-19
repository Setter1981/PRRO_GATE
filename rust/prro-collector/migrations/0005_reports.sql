-- prro-collector schema 5: what names a register, the chains set by hand, and the records the
-- morning and evening reports need. Additive: applied in place at the next start; existing
-- rows get NULL until their next report.

-- As the gateway reports them (its receipt header): the business's tax number and name, the
-- shop's name and address; the current shift's opening time and the gateway's own figure of
-- how long it had been open at that report.
ALTER TABLE registers ADD COLUMN tax_number TEXT;
ALTER TABLE registers ADD COLUMN org_name TEXT;
ALTER TABLE registers ADD COLUMN point_name TEXT;
ALTER TABLE registers ADD COLUMN address TEXT;
ALTER TABLE registers ADD COLUMN shift_opened_at TEXT;
ALTER TABLE registers ADD COLUMN shift_open_s INTEGER;
CREATE INDEX registers_by_tax_number ON registers(tax_number);

-- A chain («мережа») of businesses, set by hand (`prro-collector set-chain`): it belongs to the
-- business, so deleting an installation leaves it.
CREATE TABLE chains (
    tax_number  TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

-- Companions' counters per UTC day (the day the report's period ended, like `daily_docs`) and
-- per run: a run is (pid, started_at), and its counters are cumulative from zero. The first
-- and the last figures of the run reported that day give the day's growth (see
-- `reports::companion_day`).
CREATE TABLE companion_counter_days (
    install_id  TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    component   TEXT NOT NULL,
    run         TEXT NOT NULL,
    day         TEXT NOT NULL,
    started_at  TEXT,
    first_json  TEXT NOT NULL,
    last_json   TEXT NOT NULL,
    PRIMARY KEY (install_id, component, run, day)
);

-- Midnight in the collector's time zone: one row per night the snapshot was taken (taken once,
-- in the first hour after midnight) …
CREATE TABLE midnight_snapshots (
    night       TEXT PRIMARY KEY,
    taken_at    TEXT NOT NULL
);
-- … and every register whose shift was not closed at that moment by its last report
-- (`known` = 1), or whose installation was silent then (`known` = 0: the state is unknown).
CREATE TABLE midnight_shifts (
    night           TEXT NOT NULL,
    install_id      TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    ordinal         INTEGER NOT NULL,
    fiscal_number   TEXT NOT NULL,
    tax_number      TEXT,
    org_name        TEXT,
    point_name      TEXT,
    address         TEXT,
    state           TEXT NOT NULL,
    known           INTEGER NOT NULL,
    opened_at       TEXT,
    open_s          INTEGER,
    reported_at     TEXT NOT NULL,
    PRIMARY KEY (night, install_id, ordinal)
);
CREATE INDEX midnight_shifts_by_install ON midnight_shifts(install_id, night);
