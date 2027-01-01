//! The way back for the databases' structure, slice A1 (`prro::db::migrations_undo`): the gate
//! over both embedded chains (main and secure), and the runner proven on MADE-UP migrations
//! above the real sets. The real migrations above the main 0.2.1 floor (053, `shifts detached
//! closing`, 056, `document_header_snapshots`, 057, 058, `register_listeners`, and 059,
//! `cash_rounding_settings`) are part of every made-up set built on the embedded one, so the
//! runner tests expect them beside the made-up ones ([`real_above_floor`]); each is covered by
//! the generic round trip (forward, reverse, the program just below accepts the file, forward
//! again). The secure chain's made-up migrations (9101, 9102) are at the end of the file.
//!
//! A "site" database is the 0.2.1 set applied with a register, a document and a meta row in it.
//! The made-up migrations on top of it:
//! * N `undo_probe_unused_number` — N is the first number below the floor's highest that no
//!   migration takes (a later migration may take such a number): a new WITHOUT ROWID table with
//!   rows;
//! * 9001 `undo_probe_tables` — a parent and a child table (a foreign key) with rows and an
//!   index; its reverse drops the PARENT first, which only `foreign_keys = OFF` lets through;
//! * 9002 `undo_probe_column` — a new column with values on a REAL table
//!   (`fiscal_number_config`) and an index on it;
//! * 9003 `undo_probe_rebuild` — a rebuild of the child table (a CHECK added).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use prro::db::migrations_undo::{
    floor_0_2_1, gate, undo_for_target, GateViolation, UndoError, UndoOutcome, UndoSet,
    FLOOR_0_2_1, FLOOR_SECURE_0_2_1,
};
use prro::db::restore::DatabaseKind;
use sqlx::migrate::{MigrateError, Migration, MigrationType, Migrator};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqlitePool, SqlitePoolOptions,
    SqliteSynchronous,
};
use sqlx::Connection;

// ---------------------------------------------------------------------------------------------
// The made-up migrations and their reverse scripts.

const NUMBERED_UP: &str = "\
CREATE TABLE undo_probe_numbered (
    k TEXT PRIMARY KEY,
    v BLOB
) WITHOUT ROWID;
INSERT INTO undo_probe_numbered (k, v) VALUES ('a', x'00ff'), ('b', NULL);
";
const NUMBERED_DOWN: &str = "DROP TABLE undo_probe_numbered;\n";

const TABLES_UP: &str = "\
CREATE TABLE undo_probe_parent (
    id    INTEGER PRIMARY KEY,
    label TEXT NOT NULL
);
CREATE TABLE undo_probe_child (
    id        INTEGER PRIMARY KEY,
    parent_id INTEGER NOT NULL REFERENCES undo_probe_parent(id),
    note      TEXT
);
CREATE INDEX ix_undo_probe_child_parent ON undo_probe_child(parent_id);
INSERT INTO undo_probe_parent (id, label) VALUES (1, 'alpha'), (2, 'beta');
INSERT INTO undo_probe_child (id, parent_id, note) VALUES (10, 1, 'first'), (11, 2, NULL), (12, 1, 'it''s third');
";
/// The parent first: with foreign keys ON this DROP fails (its rows are referred to).
const TABLES_DOWN: &str = "\
DROP TABLE undo_probe_parent;
DROP TABLE undo_probe_child;
";

const COLUMN_UP: &str = "\
ALTER TABLE fiscal_number_config ADD COLUMN undo_probe_weight INTEGER NOT NULL DEFAULT 7;
CREATE INDEX ix_fnc_undo_probe_weight ON fiscal_number_config(undo_probe_weight);
";
const COLUMN_DOWN: &str = "\
DROP INDEX ix_fnc_undo_probe_weight;
ALTER TABLE fiscal_number_config DROP COLUMN undo_probe_weight;
";

const REBUILD_UP: &str = "\
CREATE TABLE undo_probe_child_new (
    id        INTEGER PRIMARY KEY,
    parent_id INTEGER NOT NULL REFERENCES undo_probe_parent(id),
    note      TEXT CHECK (note IS NULL OR length(note) <= 40)
);
INSERT INTO undo_probe_child_new (id, parent_id, note) SELECT id, parent_id, note FROM undo_probe_child;
DROP TABLE undo_probe_child;
ALTER TABLE undo_probe_child_new RENAME TO undo_probe_child;
CREATE INDEX ix_undo_probe_child_parent ON undo_probe_child(parent_id);
";
const REBUILD_DOWN: &str = "\
CREATE TABLE undo_probe_child_old (
    id        INTEGER PRIMARY KEY,
    parent_id INTEGER NOT NULL REFERENCES undo_probe_parent(id),
    note      TEXT
);
INSERT INTO undo_probe_child_old (id, parent_id, note) SELECT id, parent_id, note FROM undo_probe_child;
DROP TABLE undo_probe_child;
ALTER TABLE undo_probe_child_old RENAME TO undo_probe_child;
CREATE INDEX ix_undo_probe_child_parent ON undo_probe_child(parent_id);
";

/// A migration (or a reverse script) as sqlx would read the file `<version>_<name>.sql`.
fn migration(version: i64, name: &str, sql: &str) -> Migration {
    Migration::new(
        version,
        Cow::Owned(name.replace('_', " ")),
        MigrationType::Simple,
        Cow::Owned(sql.to_string()),
        false,
    )
}

/// The first number below the floor's highest that no embedded migration takes.
fn unused_number() -> i64 {
    let taken = versions(&UndoSet::embedded().migrations);
    let highest = *FLOOR_0_2_1.iter().max().unwrap();
    (1..highest)
        .find(|n| !taken.contains(n))
        .expect("a number below the floor's highest that no migration takes")
}

/// The embedded set plus the made-up migrations, each with its reverse script.
fn made_up_set() -> UndoSet {
    let mut set = UndoSet::embedded();
    for (version, name, up, down) in [
        (
            unused_number(),
            "undo_probe_unused_number",
            NUMBERED_UP,
            NUMBERED_DOWN,
        ),
        (9001, "undo_probe_tables", TABLES_UP, TABLES_DOWN),
        (9002, "undo_probe_column", COLUMN_UP, COLUMN_DOWN),
        (9003, "undo_probe_rebuild", REBUILD_UP, REBUILD_DOWN),
    ] {
        set.migrations.push(migration(version, name, up));
        set.scripts.push(migration(version, name, down));
    }
    set.migrations.sort_by_key(|m| m.version);
    set
}

fn replace_script(set: &mut UndoSet, version: i64, sql: &str) {
    let script = set
        .scripts
        .iter_mut()
        .find(|s| s.version == version)
        .unwrap();
    *script = Migration::new(
        version,
        script.description.clone(),
        MigrationType::Simple,
        Cow::Owned(sql.to_string()),
        false,
    );
}

fn without(list: &[Migration], dropped: &[i64]) -> Vec<Migration> {
    list.iter()
        .filter(|m| !dropped.contains(&m.version))
        .cloned()
        .collect()
}

fn versions(list: &[Migration]) -> BTreeSet<i64> {
    list.iter().map(|m| m.version).collect()
}

fn floor() -> BTreeSet<i64> {
    FLOOR_0_2_1.iter().copied().collect()
}

/// The real main-chain migrations above the 0.2.1 floor, ascending (056 `document_header_
/// snapshots` the first).
fn real_above_floor() -> Vec<i64> {
    UndoSet::embedded()
        .migrations
        .iter()
        .map(|m| m.version)
        .filter(|v| !FLOOR_0_2_1.contains(v))
        .collect()
}

/// `made_up` and the real migrations above the floor, in the order sqlx applies them to a site
/// database at the floor (ascending version).
fn with_real(made_up: &[i64]) -> Vec<i64> {
    let mut all: Vec<i64> = made_up.iter().copied().chain(real_above_floor()).collect();
    all.sort_unstable();
    all
}

/// The migrations of `set` in `kind`'s 0.2.1 floor.
fn floor_migrations(kind: DatabaseKind, set: &UndoSet) -> Vec<Migration> {
    set.migrations
        .iter()
        .filter(|m| floor_0_2_1(kind).contains(&m.version))
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Databases.

fn options(path: &Path) -> SqliteConnectOptions {
    // The gateway pools' pragmas (`db::open_pool`).
    SqliteConnectOptions::from_str(&format!("sqlite:{}", path.display()))
        .unwrap()
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .busy_timeout(Duration::from_secs(5))
}

/// One connection, kept open (idle) for the whole test beside the runner's own.
async fn pool(path: &Path) -> SqlitePool {
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options(path))
        .await
        .unwrap()
}

/// What a program carrying exactly `list` does when it opens the database.
async fn migrate(pool: &SqlitePool, list: Vec<Migration>) -> Result<(), MigrateError> {
    let mut m: Migrator = sqlx::migrate!("./migrations");
    m.migrations = Cow::Owned(list);
    m.run(pool).await
}

async fn seed_site(pool: &SqlitePool) {
    for sql in [
        "INSERT INTO fiscal_number_config (fiscal_number, tax_number, fiscal_mode) \
         VALUES ('4000000777', '12345678', 'test')",
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
            state, backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, z_report_number) \
         VALUES (x'00112233445566778899aabbccddeeff', x'ffeeddccbbaa99887766554433221100', \
            '4000000777', 1, 'Z_REPORT', 'ACK', 'b', 't', 'ONLINE', '2026-12-20T00:00:00Z', \
            '{}', zeroblob(32), 1)",
        "INSERT INTO gateway_meta (key, value) VALUES ('undo.probe', 'kept')",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
}

/// A made-up cashier in the secure database (nothing real: no key behind the path).
async fn seed_secure(pool: &SqlitePool) {
    sqlx::query(
        "INSERT INTO operators (operator_id, fiscal_number, name, key_path, key_pass_enc) \
         VALUES ('1234567890', '4000000777', 'Made-up Cashier', '/nonexistent/key.dat', x'00ff')",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn seed(kind: DatabaseKind, pool: &SqlitePool) {
    match kind {
        DatabaseKind::Main => seed_site(pool).await,
        DatabaseKind::Secure => seed_secure(pool).await,
    }
}

/// A 0.2.1 database of `kind` with made-up rows in it.
async fn site_of(kind: DatabaseKind, dir: &tempfile::TempDir) -> (PathBuf, SqlitePool) {
    let path = dir.path().join("site.db");
    let pool = pool(&path).await;
    migrate(&pool, floor_migrations(kind, &UndoSet::embedded_for(kind)))
        .await
        .unwrap();
    seed(kind, &pool).await;
    (path, pool)
}

/// A 0.2.1 main database with a register, a document and a meta row in it.
async fn site(dir: &tempfile::TempDir) -> (PathBuf, SqlitePool) {
    site_of(DatabaseKind::Main, dir).await
}

/// `_sqlx_migrations`' versions in the order they were applied.
async fn applied(pool: &SqlitePool) -> Vec<i64> {
    sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY rowid")
        .fetch_all(pool)
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------------------------
// The snapshot: what the undo must give back.

/// The schema and every table's rows (`_sqlx_migrations` and `sqlite_sequence` included).
#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    /// `sqlite_master`, ordered by type and name, the SQL normalised ([`normalise`]).
    schema: Vec<String>,
    /// Table → its rows, each as SQLite quotes its columns (byte for byte), sorted.
    rows: BTreeMap<String, Vec<String>>,
}

async fn snapshot(pool: &SqlitePool) -> Snapshot {
    let objects: Vec<(String, String, String, Option<String>)> =
        sqlx::query_as("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name")
            .fetch_all(pool)
            .await
            .unwrap();
    let schema = objects
        .iter()
        .map(|(kind, name, table, sql)| {
            let sql = sql.as_deref().map(normalise).unwrap_or_default();
            format!("{kind} {name} on {table}: {sql}")
        })
        .collect();
    let mut rows = BTreeMap::new();
    for (_, name, _, _) in objects.iter().filter(|(kind, ..)| kind == "table") {
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info(?) ORDER BY cid")
                .bind(name)
                .fetch_all(pool)
                .await
                .unwrap();
        let quoted = columns
            .iter()
            .map(|c| format!("quote(\"{c}\")"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        let mut table_rows: Vec<String> =
            sqlx::query_scalar(&format!("SELECT {quoted} FROM \"{name}\""))
                .fetch_all(pool)
                .await
                .unwrap();
        table_rows.sort();
        rows.insert(name.clone(), table_rows);
    }
    Snapshot { schema, rows }
}

/// Stored CREATE text with what carries no structure taken out — the same on both sides:
/// comments; the quotes SQLite's `RENAME` puts around a name (`"t"` for `t`); runs of
/// whitespace (one space); the spaces next to `(`, `)` and `,` (`ADD COLUMN` / `DROP COLUMN`
/// edit the text around a column). String literals are kept exactly.
fn normalise(sql: &str) -> String {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = String::new();
    let mut space = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            space = true;
            i += 1;
            continue;
        }
        if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            space = true;
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
            space = true;
            continue;
        }
        let token: String = if c == '\'' {
            // A string literal ('' is a quote inside it), kept exactly.
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            chars[start..i.min(chars.len())].iter().collect()
        } else if c == '"' {
            // A quoted name: unquoted when it is a plain one.
            let start = i;
            let mut name = String::new();
            i += 1;
            while i < chars.len() {
                if chars[i] == '"' {
                    if chars.get(i + 1) == Some(&'"') {
                        name.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                name.push(chars[i]);
                i += 1;
            }
            let plain = name
                .chars()
                .next()
                .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
            if plain {
                name
            } else {
                chars[start..i.min(chars.len())].iter().collect()
            }
        } else {
            i += 1;
            c.to_string()
        };
        let first = token.chars().next().unwrap_or(' ');
        if space
            && !out.is_empty()
            && !out.ends_with(['(', ','])
            && !matches!(first, '(' | ')' | ',')
        {
            out.push(' ');
        }
        space = false;
        out.push_str(&token);
    }
    out
}

#[test]
fn normalise_takes_out_only_what_carries_no_structure() {
    assert_eq!(
        normalise(
            "CREATE TABLE \"t\" (\n  a INTEGER, -- note\n  b TEXT /* x */ DEFAULT 'a  b'\n) STRICT"
        ),
        normalise("CREATE TABLE t(a INTEGER,b TEXT DEFAULT 'a  b') STRICT"),
    );
    assert_ne!(
        normalise("CHECK (a = 'x y')"),
        normalise("CHECK (a = 'x  y')")
    );
    assert_ne!(normalise("CHECK (a > 1)"), normalise("CHECK (a > 2)"));
    assert_ne!(
        normalise("CREATE TABLE \"a b\" (x)"),
        normalise("CREATE TABLE a b (x)")
    );
}

// ---------------------------------------------------------------------------------------------
// The gate.

/// Both chains: (kind, its migrations folder, its reverse-script folder).
const CHAINS: [(DatabaseKind, &str, &str); 2] = [
    (
        DatabaseKind::Main,
        "rust/prro/migrations",
        "rust/prro/migrations-undo",
    ),
    (
        DatabaseKind::Secure,
        "rust/prro/migrations_secure",
        "rust/prro/migrations_secure-undo",
    ),
];

/// The rule on both embedded sets: a new migration above its chain's 0.2.1 floor without a
/// reverse script or an IRREVERSIBLE entry fails here.
#[test]
fn the_gate_passes_on_the_embedded_set() {
    for (kind, migrations, undo) in CHAINS {
        let set = UndoSet::embedded_for(kind);
        assert!(
            !set.migrations.is_empty(),
            "{kind:?}: the chain is embedded"
        );
        if let Err(violations) = gate(&set, floor_0_2_1(kind)) {
            let lines: Vec<String> = violations.iter().map(|v| v.to_string()).collect();
            panic!(
                "{kind:?}: the way back is incomplete for {migrations}/ (reverse scripts in \
                 {undo}/, rules in rust/prro/migrations-undo/README.md):\n{}",
                lines.join("\n")
            );
        }
    }
    assert_eq!(floor_0_2_1(DatabaseKind::Main), FLOOR_0_2_1);
    assert_eq!(floor_0_2_1(DatabaseKind::Secure), FLOOR_SECURE_0_2_1);
}

fn m(version: i64, name: &str) -> Migration {
    migration(version, name, "SELECT 1;")
}

/// Made-up input for the gate: a floor of two migrations (1, 2) and two above it, each with its
/// reverse script.
fn gate_base() -> UndoSet {
    UndoSet {
        migrations: vec![
            m(1, "baseline"),
            m(2, "second"),
            m(56, "new_table"),
            m(57, "new_column"),
        ],
        scripts: vec![m(56, "new_table"), m(57, "new_column")],
        irreversible: vec![],
    }
}

const GATE_FLOOR: &[i64] = &[1, 2];

/// The gate refuses `set` with exactly `expected`, and the messages name each of `names`.
fn assert_refused(set: &UndoSet, floor: &[i64], expected: Vec<GateViolation>, names: &[&str]) {
    assert_eq!(gate(set, floor), Err(expected.clone()));
    let text: Vec<String> = expected.iter().map(|v| v.to_string()).collect();
    for name in names {
        assert!(
            text.iter().any(|t| t.contains(name)),
            "{name} not named in {text:?}"
        );
    }
}

#[test]
fn the_gate_accepts_a_script_or_an_irreversible_entry() {
    assert_eq!(gate(&gate_base(), GATE_FLOOR), Ok(vec![56, 57]));
    let mut irreversible = gate_base();
    irreversible.scripts.retain(|s| s.version != 57);
    irreversible
        .irreversible
        .push((57, "made up: values moved into another table".into()));
    assert_eq!(gate(&irreversible, GATE_FLOOR), Ok(vec![56]));
}

#[test]
fn the_gate_names_a_migration_with_neither() {
    let mut set = gate_base();
    set.scripts.retain(|s| s.version != 57);
    assert_refused(
        &set,
        GATE_FLOOR,
        vec![GateViolation::Neither {
            version: 57,
            file: "057_new_column.sql".into(),
        }],
        &["057_new_column.sql"],
    );
}

#[test]
fn the_gate_names_a_migration_with_both() {
    let mut set = gate_base();
    set.irreversible.push((57, "made up".into()));
    assert_refused(
        &set,
        GATE_FLOOR,
        vec![GateViolation::Both {
            version: 57,
            file: "057_new_column.sql".into(),
        }],
        &["057_new_column.sql"],
    );
}

#[test]
fn the_gate_names_a_script_for_a_floor_migration() {
    let mut set = gate_base();
    set.scripts.push(m(2, "second"));
    assert_refused(
        &set,
        GATE_FLOOR,
        vec![GateViolation::ScriptForFloorMigration {
            version: 2,
            file: "002_second.sql".into(),
        }],
        &["002_second.sql"],
    );
}

/// The migration is covered by an IRREVERSIBLE entry here, so the misnamed script is the only
/// thing wrong.
#[test]
fn the_gate_names_a_script_whose_name_differs() {
    let mut set = gate_base();
    set.scripts[1] = m(57, "new_colum");
    set.irreversible.push((57, "made up".into()));
    assert_refused(
        &set,
        GATE_FLOOR,
        vec![GateViolation::ScriptNameDiffers {
            version: 57,
            script: "057_new_colum.sql".into(),
            migration: "057_new_column.sql".into(),
        }],
        &["057_new_colum.sql", "057_new_column.sql"],
    );
}

/// Without the IRREVERSIBLE entry a misnamed script also leaves its migration uncovered.
#[test]
fn the_gate_names_a_misnamed_script_and_its_uncovered_migration() {
    let mut set = gate_base();
    set.scripts[1] = m(57, "new_colum");
    assert_refused(
        &set,
        GATE_FLOOR,
        vec![
            GateViolation::Neither {
                version: 57,
                file: "057_new_column.sql".into(),
            },
            GateViolation::ScriptNameDiffers {
                version: 57,
                script: "057_new_colum.sql".into(),
                migration: "057_new_column.sql".into(),
            },
        ],
        &["057_new_colum.sql", "057_new_column.sql"],
    );
}

#[test]
fn the_gate_names_a_script_without_migration() {
    let mut set = gate_base();
    set.scripts.push(m(58, "ghost"));
    assert_refused(
        &set,
        GATE_FLOOR,
        vec![GateViolation::ScriptWithoutMigration {
            version: 58,
            file: "058_ghost.sql".into(),
        }],
        &["058_ghost.sql"],
    );
}

#[test]
fn the_gate_names_two_scripts_for_one_version() {
    let mut set = gate_base();
    set.scripts.push(m(56, "new_table"));
    assert_refused(
        &set,
        GATE_FLOOR,
        vec![GateViolation::DuplicateScript { version: 56 }],
        &["56"],
    );
}

#[test]
fn the_gate_names_a_stale_irreversible_entry() {
    let mut set = gate_base();
    set.irreversible.push((2, "made up".into()));
    set.irreversible.push((99, "made up".into()));
    assert_refused(
        &set,
        GATE_FLOOR,
        vec![
            GateViolation::IrreversibleNotAboveFloor { version: 2 },
            GateViolation::IrreversibleNotAboveFloor { version: 99 },
        ],
        &["entry 2 ", "entry 99 "],
    );
}

#[test]
fn the_gate_names_a_floor_migration_this_program_lacks() {
    assert_refused(
        &gate_base(),
        &[1, 2, 3],
        vec![GateViolation::FloorMigrationMissing { version: 3 }],
        &["migration 3 "],
    );
}

/// The floor is a SET: a migration taking a free number BELOW the floor's highest is above the
/// floor and needs its way back like any other.
#[test]
fn the_gate_treats_a_free_number_below_the_floor_top_as_above_it() {
    let mut set = gate_base();
    set.migrations.push(m(49, "late_number"));
    set.migrations.push(m(50, "floor_top"));
    set.migrations.sort_by_key(|x| x.version);
    assert_refused(
        &set,
        &[1, 2, 50],
        vec![GateViolation::Neither {
            version: 49,
            file: "049_late_number.sql".into(),
        }],
        &["049_late_number.sql"],
    );
}

// ---------------------------------------------------------------------------------------------
// The runner.

#[tokio::test]
async fn undo_of_the_newest_gives_the_structure_and_the_rows_back() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = site(&dir).await;
    let set = made_up_set();
    let old = without(&set.migrations, &[9003]);
    migrate(&pool, old.clone()).await.unwrap();
    let before = snapshot(&pool).await;
    migrate(&pool, set.migrations.clone()).await.unwrap();
    assert_ne!(snapshot(&pool).await, before, "9003 changes the structure");
    // Today the program without 9003 refuses the database.
    assert!(matches!(
        migrate(&pool, old.clone()).await,
        Err(MigrateError::VersionMissing(9003))
    ));

    let outcome = undo_for_target(&path, &versions(&old), &set).await.unwrap();
    assert_eq!(
        outcome,
        UndoOutcome::Reversed {
            versions: vec![9003],
            wal_checkpointed: true
        }
    );
    assert_eq!(snapshot(&pool).await, before);
    assert!(!applied(&pool).await.contains(&9003));
    // The old program accepts the result and applies nothing.
    migrate(&pool, old).await.unwrap();
    assert_eq!(snapshot(&pool).await, before);
    pool.close().await;
}

#[tokio::test]
async fn undo_of_several_runs_newest_first_and_the_0_2_1_program_accepts_the_result() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = site(&dir).await;
    let at_floor = snapshot(&pool).await;
    let set = made_up_set();
    let unused = unused_number();
    migrate(&pool, set.migrations.clone()).await.unwrap();
    let above = with_real(&[unused, 9001, 9002, 9003]);
    assert_eq!(applied(&pool).await[FLOOR_0_2_1.len()..], above[..]);
    // Today the gateway's own open refuses a database with a migration it does not know.
    let refused = prro::db::open_pool(&path).await.unwrap_err();
    assert!(
        matches!(
            refused.downcast_ref::<MigrateError>(),
            Some(MigrateError::VersionMissing(v)) if *v == unused
        ),
        "{refused:#}"
    );

    let outcome = undo_for_target(&path, &floor(), &set).await.unwrap();
    assert_eq!(
        outcome,
        UndoOutcome::Reversed {
            versions: above.iter().rev().copied().collect(),
            wal_checkpointed: true
        }
    );
    assert_eq!(snapshot(&pool).await, at_floor);
    // The 0.2.1 program accepts the result and applies nothing.
    migrate(&pool, floor_migrations(DatabaseKind::Main, &set))
        .await
        .unwrap();
    assert_eq!(snapshot(&pool).await, at_floor);
    pool.close().await;
}

/// "Newest" is the migration applied LAST: a lower number that arrived in a later release (like
/// a 049 after 055) is reversed first. Here 9004 needs 9005's table: reversing by descending
/// version would drop the table (and its index) before 9004's reverse drops the index.
#[tokio::test]
async fn newest_means_applied_last() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = site(&dir).await;
    let at_floor = snapshot(&pool).await;
    let mut set = UndoSet::embedded();
    let table = "undo_probe_late_table";
    let index = "undo_probe_late_index";
    set.migrations.push(migration(
        9005,
        table,
        "CREATE TABLE undo_probe_late (id INTEGER PRIMARY KEY, code TEXT);\n\
         INSERT INTO undo_probe_late (id, code) VALUES (1, 'x');\n",
    ));
    set.scripts
        .push(migration(9005, table, "DROP TABLE undo_probe_late;\n"));
    migrate(&pool, set.migrations.clone()).await.unwrap();
    set.migrations.push(migration(
        9004,
        index,
        "CREATE INDEX ix_undo_probe_late_code ON undo_probe_late(code);\n",
    ));
    set.migrations.sort_by_key(|m| m.version);
    set.scripts.push(migration(
        9004,
        index,
        "DROP INDEX ix_undo_probe_late_code;\n",
    ));
    // The later release: sqlx applies the missing lower number after the higher one (the real
    // migrations above the floor arrived with the first release, before 9005).
    migrate(&pool, set.migrations.clone()).await.unwrap();
    let mut above = real_above_floor();
    above.extend([9005, 9004]);
    assert_eq!(applied(&pool).await[FLOOR_0_2_1.len()..], above[..]);

    let outcome = undo_for_target(&path, &floor(), &set).await.unwrap();
    assert_eq!(
        outcome,
        UndoOutcome::Reversed {
            versions: above.iter().rev().copied().collect(),
            wal_checkpointed: true
        }
    );
    assert_eq!(snapshot(&pool).await, at_floor);
    pool.close().await;
}

#[tokio::test]
async fn a_failing_script_in_the_middle_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = site(&dir).await;
    let mut set = made_up_set();
    migrate(&pool, set.migrations.clone()).await.unwrap();
    let before = snapshot(&pool).await;
    // 9003's reverse runs first (and works), then 9002's does some of its work and fails.
    replace_script(
        &mut set,
        9002,
        "DROP INDEX ix_fnc_undo_probe_weight;\nDROP TABLE undo_probe_no_such_table;\n",
    );
    let err = undo_for_target(&path, &floor(), &set).await.unwrap_err();
    assert!(
        matches!(err, UndoError::Script { version: 9002, .. }),
        "{err}"
    );
    assert!(
        err.to_string().contains("9002_undo_probe_column.sql"),
        "{err}"
    );
    assert_eq!(snapshot(&pool).await, before);
    pool.close().await;
}

/// A site database with the whole made-up set applied, and its snapshot.
async fn site_with_made_ups(dir: &tempfile::TempDir) -> (PathBuf, SqlitePool, UndoSet, Snapshot) {
    let (path, pool) = site(dir).await;
    let set = made_up_set();
    migrate(&pool, set.migrations.clone()).await.unwrap();
    let before = snapshot(&pool).await;
    (path, pool, set, before)
}

#[tokio::test]
async fn refuses_a_migration_this_program_does_not_know() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool, set, before) = site_with_made_ups(&dir).await;
    let unused = unused_number();
    let err = undo_for_target(&path, &floor(), &UndoSet::embedded())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, UndoError::UnknownToThisProgram(v) if *v == [unused, 9001, 9002, 9003]),
        "{err}"
    );
    // A known version with another checksum is not known either (sqlx compares both).
    let mut other_checksum = set.clone();
    let changed = other_checksum
        .migrations
        .iter_mut()
        .find(|x| x.version == 9001)
        .unwrap();
    *changed = migration(
        9001,
        "undo_probe_tables",
        &format!("{TABLES_UP}-- changed\n"),
    );
    let err = undo_for_target(&path, &floor(), &other_checksum)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, UndoError::UnknownToThisProgram(v) if *v == [9001]),
        "{err}"
    );
    assert_eq!(snapshot(&pool).await, before);
    pool.close().await;
}

/// IRREVERSIBLE refuses before anything runs — also when 9003, reversed first, has its script;
/// and also with a script beside the entry (which the gate forbids anyway).
#[tokio::test]
async fn refuses_an_irreversible_migration() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool, set, before) = site_with_made_ups(&dir).await;
    let mut irreversible = set.clone();
    irreversible.scripts.retain(|s| s.version != 9002);
    irreversible
        .irreversible
        .push((9002, "made up: values moved".into()));
    let err = undo_for_target(&path, &floor(), &irreversible)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, UndoError::Irreversible { version: 9002, reason } if reason == "made up: values moved"),
        "{err}"
    );
    let mut both = set.clone();
    both.irreversible.push((9002, "made up".into()));
    let err = undo_for_target(&path, &floor(), &both).await.unwrap_err();
    assert!(
        matches!(err, UndoError::Irreversible { version: 9002, .. }),
        "{err}"
    );
    assert_eq!(snapshot(&pool).await, before);
    pool.close().await;
}

/// No script, or a script of the same version under another name (not its script).
#[tokio::test]
async fn refuses_a_migration_without_its_script() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool, set, before) = site_with_made_ups(&dir).await;
    let mut no_script = set.clone();
    no_script.scripts.retain(|s| s.version != 9001);
    let err = undo_for_target(&path, &floor(), &no_script)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, UndoError::NoScript { version: 9001, file } if file == "9001_undo_probe_tables.sql"),
        "{err}"
    );
    let mut other_name = set.clone();
    let script = other_name
        .scripts
        .iter_mut()
        .find(|s| s.version == 9001)
        .unwrap();
    *script = migration(9001, "undo_probe_other", TABLES_DOWN);
    let err = undo_for_target(&path, &floor(), &other_name)
        .await
        .unwrap_err();
    assert!(
        matches!(err, UndoError::NoScript { version: 9001, .. }),
        "{err}"
    );
    assert_eq!(snapshot(&pool).await, before);
    pool.close().await;
}

#[tokio::test]
async fn refuses_an_unsuccessful_row() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool, set, _) = site_with_made_ups(&dir).await;
    sqlx::query("UPDATE _sqlx_migrations SET success = 0 WHERE version = 9002")
        .execute(&pool)
        .await
        .unwrap();
    let before = snapshot(&pool).await;
    let err = undo_for_target(&path, &floor(), &set).await.unwrap_err();
    assert!(
        matches!(&err, UndoError::UnsuccessfulMigration(v) if *v == [9002]),
        "{err}"
    );
    assert_eq!(snapshot(&pool).await, before);
    pool.close().await;
}

#[tokio::test]
async fn nothing_to_reverse_touches_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = site(&dir).await;
    let set = made_up_set();
    migrate(&pool, set.migrations.clone()).await.unwrap();
    let before = snapshot(&pool).await;
    let all = versions(&set.migrations);
    assert_eq!(
        undo_for_target(&path, &all, &set).await.unwrap(),
        UndoOutcome::Nothing
    );
    // A target that knows more than the database has (a version never applied) — the same.
    let mut more = all.clone();
    more.insert(9999);
    assert_eq!(
        undo_for_target(&path, &more, &set).await.unwrap(),
        UndoOutcome::Nothing
    );
    assert_eq!(snapshot(&pool).await, before);
    // A database at the floor with the 0.2.1 target: nothing either.
    let dir2 = tempfile::tempdir().unwrap();
    let (path2, pool2) = site(&dir2).await;
    let before2 = snapshot(&pool2).await;
    assert_eq!(
        undo_for_target(&path2, &floor(), &UndoSet::embedded())
            .await
            .unwrap(),
        UndoOutcome::Nothing
    );
    assert_eq!(snapshot(&pool2).await, before2);
    pool.close().await;
    pool2.close().await;
}

#[tokio::test]
async fn a_dangling_reference_is_refused_by_foreign_key_check() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = site(&dir).await;
    let mut set = made_up_set();
    migrate(&pool, set.migrations.clone()).await.unwrap();
    let before = snapshot(&pool).await;
    // A wrong reverse of 9002: it also deletes a parent row that a child row (11) refers to.
    replace_script(
        &mut set,
        9002,
        &format!("DELETE FROM undo_probe_parent WHERE id = 2;\n{COLUMN_DOWN}"),
    );
    let target = versions(&without(&set.migrations, &[9002, 9003]));
    let err = undo_for_target(&path, &target, &set).await.unwrap_err();
    assert!(
        matches!(&err, UndoError::ForeignKeyCheck(rows) if rows.len() == 1 && rows[0].contains("undo_probe_child row 11")),
        "{err}"
    );
    assert_eq!(snapshot(&pool).await, before);
    pool.close().await;
}

#[tokio::test]
async fn a_broken_constraint_is_refused_by_integrity_check() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = site(&dir).await;
    let mut set = made_up_set();
    migrate(&pool, set.migrations.clone()).await.unwrap();
    let before = snapshot(&pool).await;
    // A wrong reverse of 9003: it also writes a row its table's CHECK forbids (the check
    // switched off for the write — integrity_check still sees it).
    replace_script(
        &mut set,
        9003,
        &format!(
            "{REBUILD_DOWN}PRAGMA ignore_check_constraints = ON;\n\
             UPDATE fiscal_number_config SET fiscal_mode = 'neither';\n\
             PRAGMA ignore_check_constraints = OFF;\n"
        ),
    );
    let target = versions(&without(&set.migrations, &[9003]));
    let err = undo_for_target(&path, &target, &set).await.unwrap_err();
    assert!(
        matches!(&err, UndoError::IntegrityCheck(rows) if rows.iter().any(|r| r.contains("fiscal_number_config"))),
        "{err}"
    );
    assert_eq!(snapshot(&pool).await, before);
    pool.close().await;
}

/// A reverse script must not touch `_sqlx_migrations`: removing ANOTHER migration's row would
/// make the old program apply that migration again.
#[tokio::test]
async fn a_script_that_touches_sqlx_migrations_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = site(&dir).await;
    let mut set = made_up_set();
    migrate(&pool, set.migrations.clone()).await.unwrap();
    let before = snapshot(&pool).await;
    let top = *FLOOR_0_2_1.iter().max().unwrap();
    replace_script(
        &mut set,
        9003,
        &format!("{REBUILD_DOWN}DELETE FROM _sqlx_migrations WHERE version = {top};\n"),
    );
    let target = versions(&without(&set.migrations, &[9003]));
    let err = undo_for_target(&path, &target, &set).await.unwrap_err();
    assert!(matches!(err, UndoError::MigrationLedgerChanged), "{err}");
    assert_eq!(snapshot(&pool).await, before);
    pool.close().await;
}

/// A `COMMIT` inside a script would commit the reverses run so far and leave the rest outside
/// any transaction. The runner's commit hook turns it into a rollback and a failure.
#[tokio::test]
async fn a_commit_inside_a_script_commits_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = site(&dir).await;
    let mut set = made_up_set();
    migrate(&pool, set.migrations.clone()).await.unwrap();
    let before = snapshot(&pool).await;
    replace_script(&mut set, 9002, &format!("COMMIT;\n{COLUMN_DOWN}"));
    let target = versions(&without(&set.migrations, &[9002, 9003]));
    let err = undo_for_target(&path, &target, &set).await.unwrap_err();
    assert!(
        matches!(err, UndoError::Script { version: 9002, .. }),
        "{err}"
    );
    assert_eq!(snapshot(&pool).await, before);
    pool.close().await;
}

/// After the commit the main file alone holds the result (the runner's checkpoint): a copy of
/// the file without its `-wal` is the reversed database. A connection stays open beside the
/// runner, so closing the runner's connection does not merge the WAL by itself.
#[tokio::test]
async fn the_main_file_holds_the_result() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = site(&dir).await;
    let set = made_up_set();
    migrate(&pool, set.migrations.clone()).await.unwrap();
    let outcome = undo_for_target(&path, &floor(), &set).await.unwrap();
    assert!(
        matches!(
            outcome,
            UndoOutcome::Reversed {
                wal_checkpointed: true,
                ..
            }
        ),
        "{outcome:?}"
    );
    let mut wal = path.clone().into_os_string();
    wal.push("-wal");
    assert_eq!(
        std::fs::metadata(&wal).unwrap().len(),
        0,
        "the -wal is empty"
    );

    let copy = dir.path().join("copy.db");
    std::fs::copy(&path, &copy).unwrap();
    let copied = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options(&copy).create_if_missing(false))
        .await
        .unwrap();
    let probes: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'undo_probe%'")
            .fetch_one(&copied)
            .await
            .unwrap();
    assert_eq!(probes, 0);
    let copied_versions: BTreeSet<i64> = applied(&copied).await.into_iter().collect();
    assert_eq!(copied_versions, floor());
    copied.close().await;
    pool.close().await;
}

/// Somebody else holds the write lock: `BEGIN IMMEDIATE` waits the busy timeout, then the
/// runner refuses, changing nothing.
#[tokio::test]
async fn another_writer_makes_it_refuse_after_the_busy_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = site(&dir).await;
    let set = made_up_set();
    migrate(&pool, set.migrations.clone()).await.unwrap();
    let before = snapshot(&pool).await;
    let mut writer = SqliteConnection::connect_with(&options(&path))
        .await
        .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut writer)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let err = undo_for_target(&path, &floor(), &set).await.unwrap_err();
    assert!(
        matches!(
            err,
            UndoError::DatabaseStep {
                step: "begin immediate",
                ..
            }
        ),
        "{err}"
    );
    assert!(started.elapsed() >= Duration::from_secs(4), "it waited");
    sqlx::query("ROLLBACK").execute(&mut writer).await.unwrap();
    writer.close().await.unwrap();
    assert_eq!(snapshot(&pool).await, before);
    pool.close().await;
}

#[tokio::test]
async fn a_missing_database_is_refused_and_not_created() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("absent.db");
    let err = undo_for_target(&path, &floor(), &UndoSet::embedded())
        .await
        .unwrap_err();
    assert!(matches!(err, UndoError::Open { .. }), "{err}");
    assert!(!path.exists());
}

// ---------------------------------------------------------------------------------------------
// The generic round trip: it bites the first real migration above a floor without anyone
// remembering to write a test for it. Both chains.

/// Migration `v` of `set` (`kind`'s chain) applied and reversed on a site database migrated just
/// below it — the floor plus every migration above it with a lower number, the state a site is
/// in before `v` arrives: the schema and every table's rows are what they were (every document
/// still there), `_sqlx_migrations` lacks `v`, the program just below accepts the file and
/// applies nothing, and the program WITH `v` applies it again on the reversed file.
async fn round_trip(kind: DatabaseKind, set: &UndoSet, v: i64) {
    let floor = floor_0_2_1(kind);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("round_trip.db");
    let pool = pool(&path).await;
    migrate(&pool, floor_migrations(kind, set)).await.unwrap();
    seed(kind, &pool).await;
    let below: Vec<Migration> = set
        .migrations
        .iter()
        .filter(|m| floor.contains(&m.version) || m.version < v)
        .cloned()
        .collect();
    migrate(&pool, below.clone()).await.unwrap();
    let before = snapshot(&pool).await;
    let mut with_v = below.clone();
    with_v.extend(set.migrations.iter().filter(|m| m.version == v).cloned());
    with_v.sort_by_key(|m| m.version);
    migrate(&pool, with_v.clone()).await.unwrap();
    assert!(
        applied(&pool).await.contains(&v),
        "{kind:?} migration {v} applied"
    );
    let forward = snapshot(&pool).await;

    let outcome = undo_for_target(&path, &versions(&below), set)
        .await
        .unwrap_or_else(|e| panic!("{kind:?} migration {v}: {e}"));
    assert_eq!(
        outcome,
        UndoOutcome::Reversed {
            versions: vec![v],
            wal_checkpointed: true
        },
        "{kind:?} migration {v}"
    );
    pretty_assertions::assert_eq!(
        snapshot(&pool).await,
        before,
        "{kind:?} migration {v}: its reverse script does not give the structure and the rows back"
    );
    migrate(&pool, below).await.unwrap();
    assert_eq!(snapshot(&pool).await, before, "{kind:?} migration {v}");
    // Forward again: the reversed file takes `v` once more, to the same structure.
    migrate(&pool, with_v)
        .await
        .unwrap_or_else(|e| panic!("{kind:?} migration {v} forward again: {e}"));
    assert!(
        applied(&pool).await.contains(&v),
        "{kind:?} migration {v} applied again"
    );
    assert_eq!(
        snapshot(&pool).await.schema,
        forward.schema,
        "{kind:?} migration {v}: forward again gives the structure the first forward gave"
    );
    pool.close().await;
}

/// Round-trips every migration of `set` above `kind`'s floor that has a reverse script (found
/// here on its own, not through the gate); returns the versions covered.
async fn round_trip_all(kind: DatabaseKind, set: &UndoSet) -> Vec<i64> {
    let mut covered = Vec::new();
    for m in &set.migrations {
        let has_script = set
            .scripts
            .iter()
            .any(|s| s.version == m.version && s.description == m.description);
        if floor_0_2_1(kind).contains(&m.version) || !has_script {
            continue;
        }
        round_trip(kind, set, m.version).await;
        covered.push(m.version);
    }
    covered
}

/// Every real reverse script above its floor, in both chains: per chain, the versions covered
/// equal the versions the gate says must be covered — today 056 (`document_header_snapshots`)
/// in the main chain, none in the secure one.
#[tokio::test]
async fn every_reverse_script_above_the_floor_round_trips() {
    for (kind, ..) in CHAINS {
        let set = UndoSet::embedded_for(kind);
        let must = gate(&set, floor_0_2_1(kind))
            .unwrap_or_else(|v| panic!("{kind:?}: the gate fails (its own test says why): {v:?}"));
        let covered = round_trip_all(kind, &set).await;
        assert_eq!(covered, must, "{kind:?}");
        assert_eq!(covered.len(), must.len(), "{kind:?}: counts");
        if kind == DatabaseKind::Main {
            assert!(covered.contains(&56), "056 is round-tripped: {covered:?}");
            assert!(
                covered.contains(&53),
                "053 (shifts detached closing) is round-tripped: {covered:?}"
            );
            assert!(covered.contains(&57), "057 is round-tripped: {covered:?}");
            assert!(covered.contains(&58), "058 is round-tripped: {covered:?}");
            assert!(covered.contains(&59), "059 is round-tripped: {covered:?}");
            assert!(covered.contains(&61), "061 is round-tripped: {covered:?}");
        }
    }
}

/// The same round trip on the made-up set, so the generic machinery is seen to work.
#[tokio::test]
async fn the_round_trip_covers_the_made_up_migrations() {
    let set = made_up_set();
    let must = gate(&set, FLOOR_0_2_1).expect("the made-up set passes the gate");
    assert_eq!(must, with_real(&[unused_number(), 9001, 9002, 9003]));
    assert_eq!(round_trip_all(DatabaseKind::Main, &set).await, must);
}

// ---------------------------------------------------------------------------------------------
// The secure database's chain: the same runner, its own set and floor.

const SECURE_COLUMN_UP: &str = "\
ALTER TABLE operators ADD COLUMN undo_probe_note TEXT NOT NULL DEFAULT 'made up';
CREATE INDEX ix_operators_undo_probe_note ON operators(undo_probe_note);
";
const SECURE_COLUMN_DOWN: &str = "\
DROP INDEX ix_operators_undo_probe_note;
ALTER TABLE operators DROP COLUMN undo_probe_note;
";
const SECURE_TABLE_UP: &str = "\
CREATE TABLE undo_probe_secure (
    id   INTEGER PRIMARY KEY,
    note TEXT NOT NULL
);
INSERT INTO undo_probe_secure (id, note) VALUES (1, 'made up'), (2, 'also made up');
";
const SECURE_TABLE_DOWN: &str = "DROP TABLE undo_probe_secure;\n";

/// The embedded secure set plus two made-up migrations above its floor (a column with values
/// and an index on the real `operators` table; a new table with rows), each with its script.
fn made_up_secure_set() -> UndoSet {
    let mut set = UndoSet::embedded_for(DatabaseKind::Secure);
    for (version, name, up, down) in [
        (
            9101,
            "undo_probe_secure_column",
            SECURE_COLUMN_UP,
            SECURE_COLUMN_DOWN,
        ),
        (
            9102,
            "undo_probe_secure_table",
            SECURE_TABLE_UP,
            SECURE_TABLE_DOWN,
        ),
    ] {
        set.migrations.push(migration(version, name, up));
        set.scripts.push(migration(version, name, down));
    }
    set
}

fn secure_floor() -> BTreeSet<i64> {
    FLOOR_SECURE_0_2_1.iter().copied().collect()
}

/// Today the gateway's own open of the SECURE database (`db::open_secure_pool`) refuses a file
/// with a secure migration it does not know — the same `VersionMissing` as the main database;
/// the runner reverses it with the secure set, and the 0.2.1 secure set accepts the result and
/// applies nothing.
#[tokio::test]
async fn an_unknown_secure_migration_is_refused_today_and_reversed() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = site_of(DatabaseKind::Secure, &dir).await;
    let at_floor = snapshot(&pool).await;
    let set = made_up_secure_set();
    migrate(&pool, set.migrations.clone()).await.unwrap();
    assert_eq!(
        applied(&pool).await[FLOOR_SECURE_0_2_1.len()..],
        [9101, 9102]
    );
    let refused = prro::db::open_secure_pool(&path).await.unwrap_err();
    assert!(
        matches!(
            refused.downcast_ref::<MigrateError>(),
            Some(MigrateError::VersionMissing(9101))
        ),
        "{refused:#}"
    );
    // The main set does not know the secure chain's migrations: refused, nothing changed.
    let err = undo_for_target(&path, &secure_floor(), &UndoSet::embedded())
        .await
        .unwrap_err();
    assert!(matches!(err, UndoError::UnknownToThisProgram(_)), "{err}");

    let outcome = undo_for_target(&path, &secure_floor(), &set).await.unwrap();
    assert_eq!(
        outcome,
        UndoOutcome::Reversed {
            versions: vec![9102, 9101],
            wal_checkpointed: true
        }
    );
    assert_eq!(snapshot(&pool).await, at_floor);
    migrate(
        &pool,
        floor_migrations(
            DatabaseKind::Secure,
            &UndoSet::embedded_for(DatabaseKind::Secure),
        ),
    )
    .await
    .unwrap();
    assert_eq!(snapshot(&pool).await, at_floor);
    pool.close().await;
}

/// The generic round trip on the made-up secure set: the second chain is wired the same way.
#[tokio::test]
async fn the_round_trip_covers_the_made_up_secure_migrations() {
    let set = made_up_secure_set();
    let must = gate(&set, FLOOR_SECURE_0_2_1).expect("the made-up secure set passes the gate");
    assert_eq!(must, vec![9101, 9102]);
    assert_eq!(round_trip_all(DatabaseKind::Secure, &set).await, must);
}
