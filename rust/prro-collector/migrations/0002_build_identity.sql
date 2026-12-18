-- prro-collector schema 2: which build each installation runs. Additive: applied in place at
-- the next start of the collector, existing rows kept (their build is not known: NULL / '').

-- The build (`0.1.0+16706dfe`) and the target triple (`i686-win7-windows-gnu`) of the
-- installation's newest pulse or report; NULL from a gateway that does not send them.
ALTER TABLE installations ADD COLUMN current_build TEXT;
ALTER TABLE installations ADD COLUMN build_target TEXT;

-- The version history becomes one row per (version, build): a new build of the same version
-- is a new entry. `build` is '' where the sender did not name one (every row before this
-- migration) — NOT NULL, so that '' is one key and not a new row per pulse.
CREATE TABLE installation_versions_new (
    install_id      TEXT NOT NULL REFERENCES installations(install_id) ON DELETE CASCADE,
    version         TEXT NOT NULL,
    build           TEXT NOT NULL DEFAULT '',
    first_seen_at   TEXT NOT NULL,
    last_seen_at    TEXT NOT NULL,
    PRIMARY KEY (install_id, version, build)
);
INSERT INTO installation_versions_new (install_id, version, build, first_seen_at, last_seen_at)
    SELECT install_id, version, '', first_seen_at, last_seen_at FROM installation_versions;
DROP TABLE installation_versions;
ALTER TABLE installation_versions_new RENAME TO installation_versions;
