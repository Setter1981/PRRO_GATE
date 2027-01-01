# Reverse scripts — the way back for the databases' structure

Every release has a way back (operator's decision, 2026-12-20). A migration changes the
database's structure; its reverse script puts the structure back, on the LIVE database,
keeping every document. The runner is `prro::db::migrations_undo::undo_for_target`; the rules
below are what it — and the gate test — rely on.

These rules are for BOTH chains:

| chain | migrations | reverse scripts | floor | IRREVERSIBLE list |
|---|---|---|---|---|
| main database | `../migrations/` | this folder | `FLOOR_0_2_1` | `IRREVERSIBLE` |
| secure database | `../migrations_secure/` | `../migrations_secure-undo/` | `FLOOR_SECURE_0_2_1` | `IRREVERSIBLE_SECURE` |

(the constants are in `src/db/migrations_undo.rs`). "Here" below means the chain's
reverse-script folder.

## Which migration needs one

Every migration of a chain that is NOT in that chain's 0.2.1 set (its floor) needs EITHER a
reverse script here OR an entry in the chain's IRREVERSIBLE list with the reason — never
both, never neither. The test `migrations_undo::the_gate_passes_on_the_embedded_set` (both
chains) fails otherwise. A floor is a SET: a new migration that takes an unused number below
the highest (049, 051, … in the main chain; 053 was the first) is above the floor too.

## The file

* The same file name as the migration it reverses: `../migrations/056_foo.sql` →
  `056_foo.sql` here. Embedded in the program at build time like the migrations (the same
  `sqlx::migrate!` file-name rule; this `README.md` is ignored).
* No `BEGIN` / `COMMIT` / `END` / `ROLLBACK` and no `PRAGMA foreign_keys` inside: the runner
  owns them. It runs every script of one rollback in ONE transaction, with foreign keys OFF,
  and refuses any commit but its own (a script that commits makes the whole undo fail).

## What the script must do

* Return the structure to EXACTLY what it was before the migration: tables, columns, indexes,
  triggers, views, CHECKs. The generic round-trip test (`migrations_undo::
  every_reverse_script_above_the_floor_round_trips`, both chains) applies the migration on a database
  migrated just below it, runs the script, and compares the schema (comments, whitespace and
  the quotes SQLite's `RENAME` puts around a name do not count) and every table's rows.
* A table the migration created goes away with its rows. A column the migration added goes
  away with its values (`DROP INDEX` on it first, then `ALTER TABLE … DROP COLUMN`).
* Rows of every table that existed before the migration stay, byte for byte. The one exception
  is a value the previous structure cannot hold: the script changes exactly those values, says
  so in its first comment, and the value must live on elsewhere (`057`: the Z number of a Z a
  "not accepted" ruling took out of the chain is cleared only where `050`'s index would collide;
  the number stays in the signed XML and in the ruling's audit row). Such a script is never
  refused for that data.
* A table rebuild (a CHECK changed, a column dropped): create `<table>_old` with the previous
  definition, copy the rows, `DROP TABLE <table>`, `ALTER TABLE <table>_old RENAME TO
  <table>`, then recreate its indexes and triggers (and drop / recreate the views that name it
  around the rebuild). Foreign keys are off, so the order of drops does not matter;
  `PRAGMA foreign_key_check` runs after all scripts and must find nothing.

## A way back that must be refused on some data

When the previous program cannot work on some ledger (`053`: while a detached shift exists; `060`:
while a register is deregistered; `061`: while a register answers the network, asks a caller's key
on this computer or speaks HTTPS), the script refuses there with a GUARD, first: a scratch table
with a named CHECK, one `INSERT … SELECT` that fails the CHECK on such data, then `DROP TABLE` of
it. The failure fails the script, the runner's one transaction rolls back (the scratch table with
it) and the error names the constraint; otherwise the table is gone at once and the structure is exactly what it
was. Say in the script's first comment what refuses and why.

## A migration that rewrote existing DATA

A backfill into an old column, a changed state word, a rebuilt table that dropped something:
the script reverses the data too, or the migration is IRREVERSIBLE. Say which, and why, in
the script's FIRST comment (or as the IRREVERSIBLE entry's reason). An IRREVERSIBLE
migration makes its release IRREVERSIBLE; such a release is published only on the operator's
separate word.
