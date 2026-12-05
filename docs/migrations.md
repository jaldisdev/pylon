# Migrations

Pylon's schema is Python code — but Python code has no effect on the database until it's turned into a migration and applied. `pylon migration create` diffs your compiled schema against the live database and writes a migration file; `pylon migration apply` runs it. This page covers the model behind that workflow; see [`cli.md`](cli.md#pylon-migration) for the bare flag reference.

## Migration files

Each migration is a plain `.sql` file under `<schema-dir>/migrations/`, named `<seq>_<short-id>[_<name>].sql` (e.g. `00003_m1a3f9bc12de45_add_author_bio.sql`), with a two-line header:

```sql
-- migration: m1<38 hex chars>
-- onto: m1<38 hex chars> | initial

CREATE TABLE ...;
```

The **ID** is the format prefix `m1` followed by 38 hex characters of a SHA-256 over the body *and* the migration's position in the chain (its `onto`, plus any IDs it squashes) — a content hash, not a random UUID, so two people independently writing the same net change at the same point in the chain get the same ID. Folding the position in is what keeps two identical bodies at different points apart: the tracking table keys on this ID, so a collision would make one apply overwrite the other's row. **`onto`** names the parent migration's ID (or the literal `initial` for the first migration in a chain), so the on-disk files form a linked list regardless of filename ordering — the filename's numeric prefix is just for human readability and gets renumbered by `squash`.

Some existing chains carry `m2` IDs instead, from a period when this same hash was written under that prefix. They keep verifying and applying unchanged — nothing needs rewriting. Only newly created migrations get `m1`, and a chain may hold both.

A migration body with more than one statement can contain `-- pylon:step` markers, splitting it into separately-committed groups — see [Transaction boundaries](#transaction-boundaries-and-concurrently) below.

## The tracking table

Postgres itself remembers which migrations have been applied, in `_pylon."Migrations"`. Every `pylon migration apply` run:

0. Brings the internal `_pylon` schema up to date — creating the tracking tables on a database that has never seen Pylon, and adding anything a newer Pylon version introduced on one that has. Every migration command does this first, so an upgrade reaches the internal structures without a separate step.

1. Takes a session-level Postgres advisory lock, so concurrent `apply` invocations serialize instead of racing (`--no-wait` fails fast instead of blocking if another one already holds it).
2. Reads the tracking table's recorded tip and places it in the on-disk chain. A tip that is no longer a file may still be one a squash replaced, which its `-- squashed:` header records — see [Databases that already applied the old chain](#databases-that-already-applied-the-old-chain). A tip that is neither is **diverged history**, refused outright: Pylon won't guess which side is right.
3. Clears tracking rows for unapplied migrations that no file on disk has any more — what `create` leaves behind each time a migration it wrote is regenerated or squashed away. Applied rows are never touched.
4. Applies everything between the recorded tip and the chain tip (or `--to ID`), one migration at a time, each in its own transaction (or transaction-per-step, for a file with `-- pylon:step` markers).
5. Stamps the newly-applied tip row as applied. The schema snapshot on that row — what `pylon migration create`'s next run diffs against as its baseline, rather than a fresh live-database introspection, so it stays correct even if `watch` has touched the database since — was already written by `create`, and `apply` leaves it alone. Only `create` knows what state a migration is meant to reach; deriving it here from the schema files would record whatever you happened to have edited since.

## Creating a migration

```bash
pylon migration create
```

Every unapplied migration must already be applied before you can create a new one — `create` needs the live database to actually be at the chain tip to diff against, otherwise the diff would be computed against a moving target.

Writing the file also records, on the migration's own tracking row, the state that migration reaches. Editing the schema afterwards (which the rule above makes the normal way to work) therefore can't move the baseline out from under it. A migration created with changes left out — a rejected step, or stopping the prompt loop early — doesn't reach the compiled schema, so no baseline is recorded for it and the next `create` falls back to introspecting the live database. So does one with no tracking row at all when it is applied — written by hand with `--blank`, or created against another database — since nothing says how far its DDL got. `--live` forces the same comparison at any time.

Against the live database, a column default, interface view or schema function that already is what the schema declares is recognised as such: Postgres keeps none of them as written, so each is checked by having Postgres build the schema's version as a temporary object and compare the two. A live diff of a database that matches its schema is empty.

The diff engine compares your compiled schema against the database's introspected structure and produces a sequence of steps: create/alter/drop table, add/drop/alter column, create/drop index, install/replace function, and so on. Two categories need special handling beyond a plain accept/reject:

### Rename detection

A dropped `Product` type plus a newly-added, structurally-similar `Item` type is genuinely ambiguous — was `Product` renamed to `Item`, or was `Product` deleted and `Item` created independently? The same ambiguity applies at the property level. Rename candidates are resolved **first**, interactively, one at a time:

```
did you rename object type 'shop::Product' to 'shop::Item'?
"yes" (or "y"): Confirm the prompt
"no" (or "n"): Reject the prompt; a rejected rename gets a fresh suggestion, ...
```

Rejecting a candidate doesn't just skip it — it's banned for the rest of this `create` run, and the diff engine searches again with that pairing excluded, typically converging on a plain drop+create instead. Confirming one takes both sides out of the search: a type that has been matched is never offered again, paired with anything else. This is the one place in the whole flow with real ambiguity to search over; every other kind of step has no alternative interpretation, so a rejection there just excludes it.

### Moving a type to another module

A type that moves to another module is a rename too (`did you rename object type 'shop::Product' to 'catalog::Product'?`), and confirming it moves the table with `ALTER TABLE … SET SCHEMA` instead of dropping and re-creating it — followed by `RENAME TO` when its name changes as well (`'shop::ShopProduct'` to `'catalog::Product'`). Its link tables (`Product.tags`) move and are renamed with it, and so are the constraints and indexes named after the table (`ShopProduct_pkey` becomes `Product_pkey`); a check constraint whose expression is unchanged is renamed rather than dropped and added again.

An enum or custom scalar that moves under its own name is moved the same way without asking, since dropping it would take every column of that type down with it. So is an enum that is renamed, in its module or into another one, while keeping exactly the same labels (`did you rename scalar type 'shop::ShopStatus' to 'catalog::Status'?`) — as long as no other enum gone or added has those labels too.

What does not move along is everything compiled against the old name, so the migration rebuilds it in the new module and drops the old copy: the type's trigger functions (rewrites, delete policies, interface links, `Trigger`s), and any schema function that moved with it. Stored type names follow too: a `Trigger` handler that writes `__type__` into a property (an audit log's `type := __new__.__type__`) has its existing rows updated to the new name, as do the type's pending index and signal outbox jobs.

Non-interactively there is nobody to ask, so a rename or move is taken without asking when it is unambiguous: the old table and the new type are each other's best match with nothing tied, their columns largely match (most of them for a type whose name changed), and the last migration actually declared the old type there. A table Pylon never created is never taken over.

### Steps that would drop rows

Interactively every dropped type is its own question. Non-interactively, a migration that would drop a table still holding rows — a type removed, or renamed further than rename detection recognises — is refused instead of written; run it interactively to decide each drop, or pass `--allow-unsafe` to drop them anyway.

### Fill expressions

A column being made `NOT NULL` needs a value for any row that doesn't already have one. If the property has a schema-declared `Default(...)`, that's used automatically. Otherwise, interactively, you're prompted for a one-off PyQL expression:

```
score (int8, existing column)
Table: "shop"."product"
fill_expr> 0
```

Non-interactively, a column needing a fill expression with no declared default fails the command outright rather than guessing.

### Everything else

Every other detected change is presented as its own accept/reject step, in dependency-safe order, showing the Python schema declaration that will apply (not raw DDL, by default — press `l` in `--expert` mode, or it's shown automatically outside expert mode, to see the actual SQL). `s` finalizes early with only what's been confirmed so far; `b` undoes the last accepted step and re-asks it; `q` aborts with nothing written.

Non-interactively (`--non-interactive`, or automatically whenever stdout isn't a TTY — e.g. in CI), every step is auto-accepted and every fill expression falls back to its schema-declared default, with a plain summary printed instead of a per-step prompt.

A required Postgres extension your schema now depends on (e.g. `pgvector`) is never asked about — it's a hard prerequisite, prepended to the migration unconditionally.

## Applying migrations

```bash
pylon migration apply
```

Runs every pending migration in chain order. `--to ID` stops early. `--dev-mode` treats DDL that `pylon migration watch` already pushed live as already-satisfied, skipping the individual statements that fail as "already exists" rather than aborting the step — and you rarely need to pass it, because `watch` records itself as the last writer of the schema snapshot and `apply` turns this on by itself when it sees that. Applying rewrites the marker as its own, so it stops applying once the drift is recorded.

### Transaction boundaries and `CONCURRENTLY`

Most migration steps are wrapped in one transaction per migration file — but `CREATE INDEX CONCURRENTLY` and similar statements can't run inside a transaction block at all. When a migration needs one of these, the diff engine emits a `-- pylon:step non-transactional` marker splitting the file into separately-applied groups: the transactional ones still get all-or-nothing semantics, the non-transactional group runs on its own outside any wrapper.

## Everyday commands

```bash
pylon migration status              # applied tip, pending count, chain validity
pylon migration status --dev-mode   # also reports "watch drift" — see below
pylon migration log --from-fs       # on-disk chain, oldest first
pylon migration log --from-db --newest-first --limit 10
```

## Local iteration: `watch`

```bash
pylon migration watch
```

Watches schema `.py` files for changes and applies the diff to the live database **immediately, with no migration file written** — the fastest inner loop for iterating on a schema locally. Run `pylon migration create` once you're happy with where the schema landed, to capture the accumulated changes as a real, reviewable migration file.

`pylon migration status` reports *that* `watch` was the last thing to write this database's schema, from the snapshot row itself. `--dev-mode` adds *what* drifted, which needs a full introspection diff — a nudge that you have uncommitted schema changes sitting live in the database, not yet captured as a file.

## Hand-editing: `--blank` and `rehash`

```bash
pylon migration create --blank
# ... edit the generated stub by hand ...
pylon migration rehash dbschema/migrations/00004_m1xxxxxx.sql
```

`--blank` skips diffing entirely and writes an empty, hand-editable stub — for a migration whose DDL you want to write yourself (e.g. a data-only migration with no schema change at all). Nothing records what state it reaches, so the `create` after it diffs against the live database and picks up whatever the hand-written DDL left for Pylon to finish. Since the file's ID is a content hash of its body, editing it by hand invalidates the header — `rehash` recomputes the ID and renames the file to match. Only valid for the current chain tip, and only before that migration has been applied anywhere (once applied, its ID is a commitment other databases may already be keying off of).

## Collapsing history: `squash`

```bash
pylon migration squash --count 12
# or
pylon migration squash --from m1aaaa... --to m1bbbb...
```

Long-lived projects accumulate migrations faster than anyone wants to read through. `squash` collapses a contiguous range into one file containing only the **net** DDL — not the concatenation of the originals, the actual before/after diff. It computes this safely by spinning up a real, ephemeral shadow database (requires `CREATEDB` privilege): applying every migration before the range to reach the "before" state, applying the range itself to reach "after," diffing the two, then dropping the shadow database.

A schema diff carries no rows, though, so a migration that changes data — a search or vector index backfill, the fill for a new required column, a hand-written seed `INSERT` — is kept as written, at its place in the range, and only the schema-only migrations around it are collapsed. Anything other than `CREATE`, `ALTER`, `DROP`, `COMMENT`, `GRANT` and `REVOKE` counts as changing data, including `DO` blocks and top-level `SELECT`s, since either can run anything. `squash` lists the migrations it kept.

Then it proves the result. The squashed DDL is replayed on a *second* shadow database, from the same starting state, and the schema it reaches is compared with the one the constituents reached — every table, column, constraint, index, view, function and trigger, with the DDL the catalog itself reports for each. Only if the two match is the file written. If anything differs, or if the range contains a change that cannot be expressed as a single migration at all (removing a member from a scalar type's enum, say), `squash` reports it and writes nothing rather than leaving you a file that quietly builds a different schema.

The range has to end at the chain tip (`--count` always does). A squash gives its range one new ID, and the migration that followed the range still names the one it followed — so squashing a middle range would mean rewriting that migration's parent, which changes its own ID and every ID after it: the very history other databases have recorded as applied. `squash` refuses rather than half-doing it.

### Databases that already applied the old chain

The squashed file's header records every migration ID it replaced, and that is what carries an existing database across. Its tip is the last migration the squash replaced — by definition no longer a file on disk — so every command reads the tip through those headers:

* `pylon migration apply` records the squashed migration without re-running its DDL (`Backfilled …`), since the database already walked that range the long way, and deletes the tracking rows of the migrations it replaced. A database reconciled this way holds exactly the tracking a freshly migrated one does.
* `pylon migration status` reports it as up to date and names the file that absorbed its tip.
* `pylon migration create` proceeds as normal.

A database that stopped *partway* into the replaced range is the one case none of this can resolve: the squashed migration's DDL starts from the state before the range, so neither running it nor recording it would be true. Every command says so and names the file. Bring such a database to the end of the range with the original migrations before squashing them.

## First-time setup

Against a fresh, empty database:

```bash
pylon migration create      # first migration, diffing against an empty db
pylon migration apply
```

No separate install step: both commands set up the `_pylon` schema themselves
before doing anything else. [`pylon database initialize`](cli.md#pylon-database-initialize)
does the same thing on its own, for provisioning a database ahead of the code
that will use it.

See [`pylon database`](cli.md#pylon-database) for `dump`/`restore`/`wipe`, and [Getting started](getting-started.md) for the full walkthrough from an empty project.
