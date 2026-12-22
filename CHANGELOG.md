# Changelog

Notable changes per release. Versions are shared across the whole workspace:
the `pylon-db` Python distribution and every `pylon-db-*` crate are published
from the same version number.

## 0.14.0 — 2026-12-22

### Migrations

* A removed composite `Exclusive` is dropped by `pylon migration create`,
  including one replaced by an `Exclusive` over a different pointer list.
  Its unique index used to stay behind, so an `Exclusive` that gained a
  pointer went on refusing the rows the wider key allows. An `Exclusive`
  renumbered by a removal in front of it has its index renamed to match, so
  a later removal still finds it. A database that holds such an index under
  an older name — an earlier position's, or the auto-name of a dumped
  schema — has it found when the migration is applied, by its columns, and
  renamed first; a unique index with a name Pylon never generates is left
  alone.
* A property, link or multi-link that is no longer exclusive has its
  unique index dropped too, as has one that now comes from an interface,
  whose triggers enforce it across every implementor. The index used to
  stay behind and go on enforcing a uniqueness nothing declared. A junction
  table built from `pylon.schema.export()`'s DDL carries this uniqueness as
  a `UNIQUE (target)` constraint, which is dropped along with it.
  `pylon.schema.export()` now names an exclusive property's and link's
  unique index the way a migration does, instead of leaving Postgres to
  name it.
* A database that made any of these changes on an earlier version may
  still hold the old unique index, which no migration will drop. Look for
  unique indexes named `<Type>_<pointers>_<n>_key`, `<Type>_<pointer>_key`
  or `<Type>.<link>_target_key` that nothing declares, and drop them by
  hand.

## 0.13.0 — 2026-12-10

### Command line

* `pylon -c/--config PATH` names the config file instead of searching
  upward from the current directory for `pylon.toml`, and the file may have
  any name (`pylon.prod.toml`). The `PYLON_CONFIG` environment variable does
  the same, with the flag taking precedence. It reaches everything that
  loads the config on its own — `pylon.finalize()`, `Client()`, the workers
  and `pylon-server` — so one process never mixes two files. A path that
  doesn't exist is an error naming it, rather than a fall-back to the
  search. `load_config(path)` now reads an explicit file of any name too;
  it used to search upward from it, so only a file called `pylon.toml`
  worked, and a missing one silently picked up a parent directory's.
* A failing `pylon` command now exits non-zero. The error was printed but
  the exit status was always 0 — no `pylon.toml`, an unknown `-d`
  connection, and `pylon database dump`/`restore` passing on a failed
  `pg_dump`/`pg_restore` all looked like success to a script or CI job.

### Schema

* A `Link` or `MultiLink` can point to an `@pylon.abstract` type. It
  accepts a row of any concrete type that inherits the abstract, directly
  or through interfaces and other types in between. The generated DDL used
  to reference the abstract's table, which doesn't exist, so the migration
  failed to apply. Such a link now has no foreign key. A trigger on the
  source table refuses an id that is no descendant's row, and a trigger on
  every descendant's table carries out the link's `OnDelete`, as for a
  link to an interface. A type that gains or loses the abstract as an
  ancestor gets or loses its triggers in the next migration. Backlinks from
  a descendant (`.<subject[is Issue]`) now resolve too.
* A `Trigger` whose handler inserts, updates or deletes more than one row
  no longer fails with "query returned more than one row" and rolls back
  the write that fired it — e.g. `for c in (select Consumer) union (insert
  Delivery { ... })` with more than one consumer. Every user trigger
  function is recreated by the next migration.

### Migrations

* `pylon migration squash` no longer drops the rows a migration writes. The
  squashed file was the schema difference across the range, and rows leave
  no trace in a schema: a search or vector index's backfill, the fill for a
  new required column, the `__type__` updates of a module move and any
  hand-written seed `INSERT` were all left out, so a database that only
  applied the squashed file had the tables without the rows. A migration
  that changes rows is now kept in the squashed file as written, at its
  place in the range, and only the schema-only migrations around it are
  collapsed. Squash names the ones it kept.

### Search and vector indexes

* `pylon-server` runs the index workers for every named `[database.<name>]`
  connection, not only the base one. A named connection's vector and
  search indexes, and its partitions, were never maintained: its outboxes
  filled up and nothing drained them. Each connection's workers start once
  its database is reachable and has a schema snapshot, without holding up
  the server, and start over when the database is dropped or recreated.
* A named connection's search indexes are kept apart from the base
  connection's. A clone holds the same object IDs as the database it was
  copied from, so with both indexed into one Meilisearch or OpenSearch,
  each overwrote and deleted the other's documents and a search on either
  returned the other's text. A named connection's index names now start
  with its database name (`mydb_feature__shop__product`), on the writing
  and the searching side alike. The new `search_index_prefix` key sets the
  prefix explicitly, or `""` for none; the base connection has none unless
  it sets one, so existing indexes keep their names. A new clone's indexes
  start empty — `pylon -d <name> index rebuild` fills them.

### Cache

* The read-through cache keeps databases apart. Its keys and invalidation
  tags named only the statement and the tables it read, so connections to
  two databases sharing one cache directory — every connection in
  `pylon-server` does — were served each other's results whenever they
  ran the same query, as a clone and the database it was copied from do;
  a write on either evicted both, and `pylon-server` listened for
  invalidations on the base database only, so another process's write to
  a named connection's database never evicted anything. Entries are now
  scoped to the database name, and `pylon-server` runs an invalidation
  worker for every connection. Every process sharing a cache directory
  has to be upgraded together: an older one's entries aren't scoped, and
  a newer worker can't evict them.

### Query compilation

* `select (insert … { teams := { (insert Team …), (insert Team …) } }) {
  teams: { … } }` returns every team it inserted. With two or more nested
  inserts in a multi-link, the rows were all stored but the statement's own
  shape returned the link as empty, and with a nested insert beside
  existing targets it returned only the existing ones. Link properties set
  on the inserted targets (`@role`) are read back too.

## 0.12.0 — 2026-11-27

### Migrations

* Moving a type to another module no longer loses its data. The diff saw a
  table gone from one module and a new one in another, and wrote `DROP TABLE
  … CASCADE` plus an empty `CREATE TABLE` — silently, in non-interactive
  mode, and even confirming the rename interactively left the link tables
  out, so their rows went with the old names. A type that keeps its name is
  now moved with `ALTER TABLE … SET SCHEMA`, its link tables along with it;
  non-interactively that happens without asking when the move is
  unambiguous and the last migration declared the type there. An enum or
  custom scalar that moves under its own name is moved with `SET SCHEMA`
  too, where it used to be dropped with every column of its type.
* Everything compiled against a moved type's old name follows it. `SET
  SCHEMA` carries a table's triggers along but leaves their functions
  behind, still reading the old tables; such a trigger is now recognised as
  stale and rebuilt in the new module, and the old function dropped. A
  schema function declared in a new module drops its copy in the old one.
  A `Trigger` handler that stores `__type__` (an audit log's `type :=
  __new__.__type__`) gets its existing rows updated to the new name, and so
  do the type's pending index and signal outbox jobs.
* A dropped trigger's function is dropped where it actually lives. The diff
  assumed the trigger table's module, which for an interface-link trigger
  is the implementor's, not the module the function was created in — every
  such `DROP FUNCTION IF EXISTS` hit nothing and left the function behind.
  A diff against the live database now also drops generated trigger
  functions that no trigger runs, which those drops left behind.
* A type can move to another module and be renamed in the same migration.
  Rename detection kept every old and new type in play after one had been
  matched, so after confirming the right pairs it went on offering the rest
  crosswise — an old `Message` to a new `Order` and the like — and accepting
  one produced a migration renaming tables into each other. A confirmed
  rename now takes both sides out of the search. Non-interactively, a
  rename is taken when the old table and the new type are each other's
  clear best match, as a same-name move already was. The renamed table's
  link tables, constraints and indexes follow its new name, and a check
  constraint with an unchanged expression is renamed rather than dropped and
  added again.
* An enum renamed while keeping its labels — in its module or into another
  one — is renamed in place with `ALTER TYPE … RENAME TO` (and `SET SCHEMA`),
  where it used to be dropped, with every column of that type, and created
  anew.
* `pylon migration create --non-interactive` refuses to drop a table that
  still holds rows, instead of writing the drop unasked. Run it
  interactively to decide each drop, or pass `--allow-unsafe`.
* A migration applied without a recorded baseline — written by hand with
  `--blank`, or created against another database — no longer records the
  schema files as the state it reached. It used to, so after a hand-written
  `SET SCHEMA` the next `create` reported "No schema changes detected"
  while every trigger function still pointed at the old tables. That
  `create` now diffs against the live database, and `create --live` does
  so on demand.
* A diff against the live database of a database that matches its schema
  is empty. Every column default came back from Postgres with casts added,
  and every interface view and schema function in Postgres's own
  formatting, so all of them were re-proposed each time. The schema's
  version of each is now built as a temporary object and compared by
  Postgres itself. A generated check-constraint name longer than 63 bytes,
  which Postgres stores cut short, no longer reads as missing either.

### Functions

* A function parameter named like a column of a table its body reads now
  reads the argument. Postgres resolves a bare name in a SQL function to the
  column first, so `parent_id` in `filter .id = parent_id` over a type with a
  `parent` link compared each row with itself and the function returned
  nothing. Parameters, and the session-globals argument, are now qualified
  with the function's name. Every function that takes an argument compiles
  to different SQL as a result, so the next `migration create` replaces each
  of them once.
* A function returning a scalar can have any body a query can. Only a single
  expression used to work; a path off a sub-select (`(select Node filter …
  limit 1).label`), a set of values, a `for` or a `with` body each came out
  with the two columns a query returns, and Postgres refused the function.
* A function can read a table, or call another function, that is created
  after it. Scalar functions come ahead of the tables, since a column
  default may call one, so one reading a table failed to install on a fresh
  database or in the migration that added the table ("relation does not
  exist"). Postgres now checks a function body when it is first called
  rather than when it is created; Pylon has already compiled it against the
  schema by then.

### Query compilation

* A deeply nested expression no longer overflows the stack. Compiling one
  recurses a level at a time, at roughly 145 KiB of stack per level in a
  debug build, so an expression assembled by machine — a long chain of `or`s,
  a filter built up in a loop — could exhaust the 2 MiB a worker thread gets.
  On macOS it did not even abort: the overflow spun in the stack probe
  forever, taking the process with it. Statement and expression compilation
  now continue on a fresh heap-allocated segment when the remaining stack
  runs low, so nesting is bounded by memory rather than the caller's stack.

### Parameters

* A `<json>` parameter can be any JSON document, not just an object. At the
  root, a list went through the binary *array* encoder and a number as a raw
  int8 — Postgres read the first byte of each as `jsonb` version 0 — and a
  boolean left nothing after the version byte at all, so binding `[]`,
  `[{"id": 1}]`, `1` or `true` failed at execution time instead of arriving
  as the document it was. A string parameter is unchanged: it is JSON text
  the caller has already serialized.

### Rust client

* A query no longer copies the whole schema to run. Each call cloned the
  `SchemaDescriptor` out from behind its lock, and the copy started with its
  derived caches empty, so every query redid the analysis behind them —
  which compiles the body of every schema function. The schema is now shared
  behind an `Arc` and each query takes a handle on it; `Client::schema()`
  still hands back an owned copy, and `reload_schema` still replaces it.

## 0.11.0 — 2026-11-23

### Migrations

* A property that carries a check constraint can now change type. The
  generated migration put `ALTER COLUMN … TYPE` ahead of the `DROP
  CONSTRAINT` that removes the old check, and PostgreSQL re-validates every
  constraint on a column as part of changing its type — against the new
  type. A `MaxLen(16)` on a `str` property compiles to `char_length(…) <=
  16`, so turning that property into an enum produced a migration that
  failed with "function char_length(…) does not exist" and could not be
  applied at all: not to a populated table, not to an empty one. Since a
  length limit is the ordinary way to declare a string property, every
  text-to-enum change needed the statements reordered by hand and the
  migration rehashed. Every check on the table now comes off before the
  first type change and the ones the schema still declares go back on after
  — all of them, not only the checks naming the column being retyped, since
  a type-level `Expression` constraint can read any column and a
  property-level one keeps the old column's name across a rename. The enum
  rebuild path had the same flaw for a check written over the type being
  rebuilt.
* The migration engine now reads a database's table check constraints when
  it compares against the database directly, which it never did. Against a
  live database every declared check looked missing, so `pylon watch` tried
  to add constraints the table already carried — an error — on any schema
  declaring a `MaxLen`, `MinValue`, `Regexp`, `OneOf` or `Expression`
  constraint, and a check the schema had stopped declaring could never be
  dropped. `migration create` was unaffected: it compares against the
  schema recorded with the previous migration, which did record them.
* A fill expression that reads its own type again — a backlink such as
  `.<visuals[is DesignSystem]` — now fills each row from itself. The fill's
  subquery read the table under an alias of its own and pointed back at
  the row being updated with a bare `"id"`, which PostgreSQL refused as
  ambiguous. Where a subquery's alias left the bare name to bind to the
  inner table instead, the result was silently wrong. A fill now names the
  row by its table.
* An `Index`, `Exclusive`, `VectorIndex` or `SearchIndex` naming a field its
  type does not have is now a schema error, naming the type and the field.
  `migration create` dropped the index along with the old column and never
  built the declared one, without a word, so a type whose link was
  replaced kept no index on its new one. The same goes for a plain or
  exclusive index that names real fields but cannot be built.

### Tuples

* A named-tuple property written from a parameter cast to an unnamed
  tuple — `rgb := <tuple<int16, int16, int16>>$rgb` — now stores its
  members. Given a list or a tuple, every member was stored as NULL with no
  error: the value travels as a json array, and the helper that reads it
  into the column keyed its positions `"0"`, `"1"`, `"2"`, which only an
  unnamed tuple's members are called. Positions now fill the column's
  members in declaration order, nested tuples and arrays of tuples
  included, and a value with the wrong number of members is refused rather
  than stored padded. Inserts, updates and comparisons were all affected,
  since 0.5.0. The fix is in the `_pylon` helpers, which an existing
  database receives on its next `pylon migration apply` — with nothing to
  apply, too. Rows already written this way hold all-NULL tuples and have
  to be rewritten.
* A dict or a `@pylon.named_tuple` instance bound to that same unnamed
  cast is read by its own member names, matched against the column's. It
  used to be iterated, which sent a dict's *keys* as the members. Where the
  cast reaches no column at all (`select <tuple<int16, int16, int16>>$v`)
  there are no names to match it to, and it is refused with
  `InvalidParameterTypeError` instead.
* Reading a member of a tuple property — `.rgb.r` — reads it off the row in
  hand rather than looking the row up again by id. Over the result of an
  insert or update (`select (insert …) { r := .rgb.r }`) that second lookup
  could not see the row the same statement had just written, so the member
  read back empty however the tuple was written. Filters on a member lose
  the extra self-join as well.

### Triggers

* A trigger handler on a concrete type that has subtypes can read
  `__new__.__type__` and `__old__.__type__` again. It compiled to a read of
  a `__type__` column, which only the union over the type and its subtypes
  carries; the type's own table has none, so every insert or update the
  trigger fired on failed with "column __type__ does not exist". A trigger
  only ever sees rows of the table it is installed on, so the value is now
  that type's name, as it already was for a type without subtypes. The same
  holds for a rewrite, and for `__subject__.__type__` in a type's
  `Expression` constraint. The compiled body names the trigger, so the next
  `pylon migration create` replaces the broken trigger functions.
* `__new__ is T` and `__old__ is T` inside a trigger handler test the row
  the trigger fired for. Written inside the handler's own statement —
  `insert Log { flag := __new__ is Admin }` — they tested that statement's
  type (`Log`) instead, and so were always false.

### Writing

* A shape over an insert into a concrete type that has subtypes runs again —
  `select (insert Product { … }) { * }`, the same through a `with` binding
  or a `for`, and a path such as `p.__type__` off one. Each read the
  inserted row's type from a `__type__` column, which only the union over
  the type and its subtypes carries, and failed with "column __type__ does
  not exist". An insert writes the one table, so the type is now that
  type's name. The same goes for a link read off a nested insert —
  `company: { __type__ }` after `company := (insert Company { … })`.
* `select (update T … set { … })` over a type with subtypes, with a nested
  insert in its values or a multi-link change, now writes the subtypes'
  rows too. It updated only `T`'s own table and junctions, and then failed
  on the same missing column; the statement without a shape around it
  always wrote both. The shape's read of the multi-link — and of one
  written by an insert into such a type — now sees the junction rows the
  statement wrote, where it read back an empty set.
* A link in `update … set` can be set from a path select over the row
  being updated, as a shape already allows: `preview := (select .preview
  filter .id != design_system.id)` keeps the link unless it equals the new
  value, in one statement. It was refused with "expected a type name as
  SELECT subject".
* A relative path in an insert's values — `name := .name`, `company :=
  .company`, `posts := (select .posts)`, `exists .company`, `count(.posts)`
  — is refused when the query compiles. It reads the row being inserted,
  which does not exist yet, and compiled to SQL naming a table the INSERT
  has no `FROM` for, so it failed only when it ran; on a multi-link it read
  back the new row's junction rows, which are always empty. The same holds
  for a nested insert's values and for a default, which an insert applies
  the same way: a default reading another of the row's pointers is now a
  schema error.

### Reading

* `exists (select b.grants filter …)` — an `exists` over a select whose
  subject is a path — keeps the path's joins. It kept only the first row
  source, so the filter named a table no `FROM` held: the query compiled,
  then failed with "missing FROM-clause entry" when it ran. Every `exists`
  over a path that walks a link was affected, a `with` binding's included.

## 0.10.0 — 2026-11-09

### Migrations

* Removing a scalar type's enum members, or reordering them, now migrates.
  Only appended members were ever emitted — as `ALTER TYPE … ADD VALUE` —
  and members the declaration had *dropped* were never looked at: no DDL, no
  warning, no error. An edit that added six members and removed three
  produced a migration that added the six, and the database kept all three
  of the old ones. Nothing reported the difference again, because the
  declared schema recorded for the migration said the type had six members
  while the type in the database had nine, and the next `migration create`
  compared against the record. Rows holding a dropped member stayed
  readable but unnameable: no PyQL expression could match one, since the
  member no longer existed to write, and reading one back through the
  Python client raised `ValueError` as a value that is no member of its
  enum. Both halves of this are now migrated, by rebuilding the type —
  PostgreSQL has no `ALTER TYPE … DROP VALUE`, and `ADD VALUE` only
  appends, so a shrunk or reordered enum is only reachable by building it
  afresh and carrying every column across. Each piece of the sequence is
  there because the database refuses the next step without it: interface
  views selecting an affected column come down first and are rebuilt after,
  functions carrying the type in their signature are dropped and recreated,
  each column surrenders its `DEFAULT` before converting and takes the
  declared one after, and a composite type holding the enum is rebuilt
  before the old type is dropped. Indexes, `CHECK` constraints and primary
  keys need no handling — retyping a column rebuilds and revalidates them.
* A scalar type's declared member order is now the order the database has.
  `ADD VALUE` appends, so every member ever added landed at the end no
  matter where the declaration put it, and `ORDER BY` on a property of that
  type sorted by the order they happened to be added in. A reordered
  declaration also used to emit nothing at all, being compared as a set.
* `migration create` asks how a dropped member's rows should convert. The
  mapping is the one thing a schema cannot state, so it is offered the way
  a property's type change already is: with a default — the conversion
  through `text` that every enum column needs anyway — and a prompt to
  replace it, e.g. `(CASE WHEN .status = 'Membership' THEN 'Member' ELSE
  .status END)`. Left at the default, the migration *stops* on the first
  row holding a dropped member and names the value, rather than inventing a
  mapping or discarding the row. For an array-typed property the override
  has to be subquery-free — `ALTER COLUMN … TYPE … USING` rejects a
  subquery outright, so `unnest`/`array_agg` is not available there and
  `array_replace` over the `text[]` is the form that works, nesting for
  several values.
* `migration squash` still refuses a range in which a scalar type loses an
  enum member, and its advice to keep those migrations unsquashed now holds:
  the rebuild carries a conversion expression that only the person making
  the change can supply, which no diff of two database states can recover.

## 0.9.1 — 2026-11-03

### Writing

* `array_agg` over a set that is already gathered as an array no longer wraps
  it a second time. A rewrite declared `array_agg((select distinct
  (.prices.currency)))` compiled to `array_agg(ARRAY(SELECT …))` and stored
  `{{EUR}}` for a single-currency row — a nested array the write side never
  objected to, since a `contains(.currencies, .default_currency)` constraint
  passes on it too (Postgres `= ANY` flattens one level). Only reading the
  property back noticed, as a value that is no member of its enum. The
  materialized `ARRAY(SELECT …)` *is* the array `array_agg` would build, in
  the same order and `{}` over no rows, so it now stands for itself; the other
  set aggregates reaching a set by that same route — `count`, `sum`, `min`,
  `max`, `mean`, `any`, `all` — run over its elements rather than over the
  array as one value.

  The rewrite trigger's name is derived from the SQL it compiles to, so
  upgrading changes it: `pylon migration create` will emit the replacement,
  and rows written by the old trigger keep the array they were given until
  something rewrites them.
* A rewrite that reads one of its type's multi-links now re-runs when only
  that multi-link changes. Such a rewrite runs in an `AFTER` trigger on the
  owning table, because a `BEFORE` one would see none of the junction rows
  yet — and `update Listing set { prices := … }` never writes the owning
  row, so the stored value silently kept whatever the last write to the row
  itself had computed. Each junction table a rewrite reads now carries its
  own statement-level `AFTER INSERT`/`DELETE`/`UPDATE` trigger that
  recomputes it for the owners whose links the statement touched; adding,
  removing, replacing and clearing a multi-link all land, as does deleting
  the owner. One recompute per owner per statement, not per junction row.

  A rewrite reading `__old__` is left to the owner's own trigger, which is
  the only place the row as the statement found it exists. Still out of
  scope: a linked object's *own* columns changing (`.prices.currency`
  updated in place) — that is dependency tracking across a path, not a
  trigger on one table.

## 0.9.0 — 2026-10-31

### Connections

* A connection pool can be closed: `pool.close()` on the Rust `PgPool` and on
  Python's `PgconPool`, with `is_closed()` to ask. Every idle connection is
  disconnected at that point and one still checked out is disconnected when
  it comes back, so a caller that has to make the *database* go away
  underneath it — `migration squash` and its scratch database — can say when
  that happens instead of waiting for the handle to be collected.

### Reading

* `A ?? B` over a walk off a `with` binding now answers `B` when the walk
  reaches nothing. `??` decides on its left operand being the empty set, and
  the walk was folded into the enclosing select's own row source — where an
  absent link joins to nothing and a NULL property fails the walk's own
  presence guard, so the row vanished and the fallback was unreachable.
  Binding the walk to a name first, writing it as a sub-select, or reading it
  in a shape all answered correctly already; the four agree now.
* A free object's field reading a computed link's own property now holds the
  value, not a one-element array of it. A computed declared `select .data
  order by … limit 1` is single by that `limit 1`, which is only expressible
  per source row as a lateral join — and the field read its cardinality off
  the join kinds the walk compiled to, so every such computed came back as a
  set. A computed with no cap of its own still stands for one.

### Migrations

* `migration squash` works. It was unusable: four separate faults, three of
  them silent.
  - The squashed migration now builds the same schema as the migrations it
    replaces. The net DDL was computed by diffing two snapshots of a shadow
    database, and those snapshots carried only schemas, types, tables,
    columns, foreign keys and indexes — so a squashed range created the
    tables and the indexes and left out every view, every function and every
    trigger. A 23-migration range collapsed into a file with no
    cache-invalidation triggers, no interface-link cascade-delete triggers,
    no rewrite triggers, no computed-link functions and no interface views,
    and squash reported success. Foreign keys lost their `ON DELETE` policy
    for the same reason, a new custom scalar's domain came out as a `TODO`
    comment, a generated column came out as `GENERATED ALWAYS AS (/* see
    source */)`, and a new table came out with no primary key, no defaults
    and no check constraints. The range is now read as a full dump — every
    object with the DDL `pg_catalog` itself reports for it — so views,
    functions, triggers, primary keys, uniques, checks, delete policies,
    generated expressions, domains, sequences and expression indexes all
    carry across.
  - Squash now proves its own output before writing it: the squashed DDL is
    replayed on a second shadow database from the same starting state, and
    the schema it reaches is compared against the one the constituents
    reached. A difference, or a change that cannot be expressed as a single
    migration at all (a scalar type losing an enum member), is reported and
    nothing is written. `--dry-run` runs the same check.
  - A squashed migration can be applied to a database that had not already
    applied the migrations it replaces. Reading one back counted its
    `-- squashed:` header line as part of the body, so the file never hashed
    to the ID in its own header and `apply` refused it as tampered-with.
  - The migrations a squash replaces are now deleted, and the shadow
    database no longer leaks. The constituent files were looked up under a
    name that never existed, so they stayed on disk beside the file meant to
    replace them and renumbering then spread them into a chain with two
    heads; and the drop of the scratch database ran while a pool was still
    connected to it, failing every single run with `55006 database "…" is
    being accessed by other users` — after all the real work had succeeded,
    so the computed result was thrown away and the database survived.
* A database that applied the chain as it was before a squash can be
  brought onto the squashed chain. Its tip is the last migration the squash
  replaced — by definition no longer a file on disk — and `apply`, `status`
  and `create` each read that as a diverged history and refused. So
  `apply`'s own backfill for exactly this case was unreachable in every
  case it was written for, `status` reported a correctly-migrated database
  as broken, and `create` would not write the next migration until the
  tracking table had been resolved by hand. All three now place the tip
  through the `-- squashed:` headers the squashed files carry:
  - `apply` records the squashed migration without re-running DDL the
    database already has, and deletes the tracking rows of the migrations
    it replaced — so a database reconciled this way holds exactly the
    tracking a freshly migrated one does, rather than rows naming files
    nobody has.
  - `status` reports the database as up to date and names the file that
    absorbed its tip.
  - `create` proceeds.
  - The published schema snapshot's `written_onto` no longer names a
    migration that no longer exists; the backfill re-points it without
    republishing the schema itself.
  - A database that stopped *partway* into a replaced range is the one case
    none of this can resolve — the squashed migration's DDL starts from the
    state before the range — and all three commands now say so, and which
    file, instead of "history has diverged. Resolve manually."
* `migration squash` refuses a range that does not end at the chain tip
  (`--count` always does). The migration after the range kept naming the
  one it followed, which the squash had just deleted, and nothing rewrote
  that link — rewriting it would change that migration's own ID and every
  ID after it, which is the history other databases have already recorded.
  Squashing a middle range therefore produced a chain every later command
  rejected as a conflict.
* `migration apply` clears tracking rows for unapplied migrations that no
  file on disk has any more, and `status` lists them. `create` writes a row
  for the migration it has just written, ahead of that migration being
  applied, and nothing removed it when the migration stopped existing —
  regenerated after a further schema edit, or squashed away. They
  accumulated under IDs no file ever had, and they are not inert: the
  squash backfill above decides what a database has already run from this
  table. Applied rows are never touched.
* Editing an exclusive constraint's `unless` now proposes a migration. The
  predicate is the partial unique index's `WHERE NOT (…)`, and the diff asked
  of it only whether there *was* one — so a predicate-only change was read as
  the index already being there, nothing was proposed, and the constraint
  went on enforcing the rule it was built with. The index is now dropped and
  re-made, both `CONCURRENTLY`. Adding a second exclusive over different
  pointers was diffed correctly all along.
* An exclusive's partial unique index is named by the schema dump as well,
  under the name the diff gives it, instead of being left for Postgres to
  auto-name. A database installed from the dump had no index under the name
  the rebuild above drops.

## 0.8.0 — 2026-10-28

### Migrations

* New migration IDs carry the `m1` prefix again. There is one ID format —
  the hash over a migration's body and its position in the chain — and `m2`
  was a second spelling of it, not a second format. Chains already carrying
  `m2` IDs verify and apply unchanged; nothing needs rewriting, and a chain
  may hold both prefixes.
* `migration create` now records the state a migration reaches on that
  migration's own tracking row, and `migration apply` reads it rather than
  deriving one from the schema files. Since `create` refuses to run while
  anything is pending, editing the schema between creating a migration and
  applying it is the normal way to work — and every such edit used to be
  recorded as though it were already live. The next `create` then diffed
  against a database that never existed: a schema that had grown lost the
  delta under "No schema changes detected", one that had shrunk re-emitted
  statements the previous migration already carried.
* A migration created with changes left out — a rejected step, or stopping
  the prompt loop early — doesn't reach the compiled schema, so it records
  no baseline at all and says so. The next `create` falls back to
  introspecting the live database.
* `migration apply --to` no longer writes a baseline derived from the schema
  files when it stops short of the chain tip, and no longer publishes those
  files' shape to `_pylon."Schema"` for clients to read.
* `migration watch` now records itself as the writer of the schema snapshot,
  and `migration apply` reads that and rebases onto the DDL watch pushed
  without being told to. Forgetting `--dev-mode` used to abort a step with a
  bare Postgres duplicate-object error partway through; the flag is still
  accepted for databases carrying no marker. Applying rewrites the marker as
  its own, so the rebase stops once the drift is recorded.
* `migration status` reports that `watch` was the last writer from the
  snapshot row itself. `--dev-mode` still adds the introspection diff that
  says *what* drifted.
* `migration log --from-db` shows a created-but-unapplied migration as
  `(pending)` rather than printing `None` for its timestamp.
* Adding a multi-link to a type whose table already exists produced a
  migration that could not be applied: the junction table's target foreign
  key rendered ahead of the `CREATE TABLE` for the junction itself, so
  `apply` stopped on `relation "…" does not exist` and the file had to be
  reordered by hand and re-hashed. A foreign-key step now sorts after every
  step that creates a table. Most visible on an interface, where one
  multi-link means a junction table per implementor.
* Changing a pointer on an interface type produced a migration that could
  not be applied. An interface is materialised as a view selecting its
  pointers out of every implementor's table, and dropping or retyping one of
  those columns meant `apply` stopped on `cannot drop column "…" because
  other objects depend on it`. A table step that drops or retypes a column
  now takes the interface views over that table down first, and the views
  are rebuilt once every table has been altered. Column changes a view does
  not stand in the way of — added columns, moved defaults, nullability —
  leave the views alone as before.
* Every interface view is now rebuilt with a `DROP VIEW` of its own ahead of
  the `CREATE VIEW`. A view whose definition changed — an interface gaining
  or losing a pointer or an implementor — used to be re-created over the one
  already there, so `apply` stopped on `relation "…" already exists`.
* A view the schema no longer declares is dropped before the table work
  rather than after it, since it is often the only thing blocking that work.
* `_pylon."Internal".version` is now 2: `_pylon."Schema"` gained
  `written_by` (a `_pylon."SchemaWriter"` enum) and `written_onto`. Additive,
  so the minimum supported version is unchanged.

## 0.7.0 — 2026-10-16

### Full-text search

* A delete written against an interface or a supertype left its rows'
  documents in a deferred (OpenSearch/Meilisearch) index forever. A search
  index is declared on the concrete type that holds the rows, so the
  statement's own type carried none and the delete enqueued nothing at all;
  the fan-out it already does for the rows themselves now enqueues one
  delete job per implementor, carrying that implementor's own type name.
* An update written against an interface or a supertype did not re-index the
  rows it changed either, for the same reason — their documents kept the
  values the update replaced.
* A delete read for its rows — `select (delete Product filter …) { id }` —
  left their documents behind too, whatever the type.

### Search and vector indexes

* `for … union (insert …)` — the bulk-write idiom — enqueued no index jobs at
  all, so the rows a loop wrote reached the table and neither a deferred
  search index nor a `VectorIndex`: no documents, and a NULL embedding that
  no vector search could ever match. A loop that updates had the same hole.
  Both now enqueue one job per row written, off the rows the loop itself
  wrote.
* A write bound to a name — `with d := (insert …)`, or a statement hoisted out
  of a link's value — enqueued no index jobs either, for the same reason: a
  binding's DML is emitted as a CTE of its own and nothing hung an enqueue off
  those. Each binding now carries its own jobs, named after the binding.

### Comparing against a set

An equality against a set is true when any pair of elements is equal, which is
a membership test. Three ways of writing one were read as a comparison against
a single value instead, and compiled to a scalar subquery over the whole set —
SQL that can only fail, with `more than one row returned by a subquery used as
an expression`, the moment the set holds two.

* A **backlink** compared to a binding of more than one row:
  `filter any(.<versions[is Knowledge] = sources)`. The walk was correctly
  lifted into an `EXISTS`, but the comparison inside it was built by hand. The
  same shape over a forward multi-link was already right, which is what it now
  matches.
* A walk ending on `.id` — `filter .posts.id = ids` — which reads the
  junction's target column rather than joining the target table, and built its
  own comparison for the same reason.
* A path read *off* such a binding, rather than the binding itself:
  `filter .name = sources.name`. One answer per row of the binding, however
  single-valued the walk off it. This one reached plain property comparisons
  too, not only walks. A binding capped at `limit 1` is still a single value.
* A set-valued `filter` condition over a backlink now warns and asks for
  `any()`, the way one over a multi-link already did. The reading is the same
  either way; only the multi-link spelling said so.

### Indexes

* Deleting a `pylon.Index` declaration emitted no `DROP INDEX` and did not
  change the migration at all — the diff only ever asked what Postgres was
  *missing*, so the index stayed alive in the database with nothing in the
  schema referring to it, maintained on every write. Replacing an `Index` with
  a `VectorIndex` on the same pointer was the shape that showed it: a B-tree
  over an unbounded text column, orphaned. A removed declaration now drops its
  index.
* An `Index` whose key, uniqueness or `unless` predicate changed under an
  unchanged name was read as already present and left as it was. It is now
  replaced by what the declaration says.
* `pylon.schema.export()`'s DDL dump left a plain `Index` unnamed, so Postgres
  auto-named it `Event_occurred_at_idx` where the migration diff names it
  `Event__occurred_at_idx`. Since an index with a key is settled by name, a
  database built from that dump had a *second* index proposed over the same
  column by its first `migration create`. Every path that names an index now
  reads one helper, so the dump, the create path, the drop path and the diff's
  baseline cannot disagree. A name past Postgres's 63-byte identifier limit is
  capped there too, rather than by three paths separately.

### Links

* A nested insert used as a **multi-link**'s value through the wrapped
  spelling — `tags := (select (insert Tag { … }) { id })`, the one a single
  link takes — was dropped on the way to SQL, and every existing row of the
  target type was linked in its place. No error, no warning; only the junction
  rows showed it. The statement is now hoisted into its own CTE exactly as the
  single-link form is, so what gets linked is what it wrote. The bare `tags :=
  (insert Tag { … })` and `with`-bound spellings were never affected.
* Nested DML that cannot be hoisted where a multi-link value is read —
  including a filter or a page written over it — is refused at compile time
  now, rather than quietly read as a plain select over the whole table.
* A filter or a page over nested DML written as a **single** link's value was
  dropped on the way to SQL rather than refused, the same silence a multi-link
  value is now held to. Both say the same thing now.
* Nested DML in a pointer's value inside a `for` loop reached Postgres as a
  value naming an iterator its CTE had no `FROM` entry for — `for d in … union
  (insert Doc { owner := (select (insert Tag { label := d }) { id }) })` failed
  with `missing FROM-clause entry`, in every spelling and for a link and a
  multi-link alike. A hoisted statement that reads the loop variable now
  stages its rows under the iteration that wrote them, and whatever reads it
  pairs on that key, so each row gets the row its own iteration wrote rather
  than every iteration's. Reading a loop variable from *outside* the loop the
  value sits in is refused — one key is carried, so there is nothing to pair a
  second one on; it used to reach an `unreachable!` and surface as a panic.

### Rust client

A `decimal` round-tripped through the Rust client as a `String` and nothing
else — the last scalar family with no native Rust type on either side of a
query, where the Python binding has surfaced one as a real `decimal.Decimal`
in both directions all along.

* `bigdecimal::BigDecimal` now binds as a `<decimal>$x` argument and decodes
  out of a result, including into a `#[derive(Queryable)]` field. Both decimal
  paths reach it: a `numeric` column, and a member a jsonb tuple's declaration
  says is a decimal rather than the float its digits would otherwise parse as.
  `bigdecimal` rather than `rust_decimal` because `numeric` is unbounded and
  the wire carries it losslessly — a fixed 96-bit, 28-digit carrier would have
  narrowed that silently at the one type where silence is least affordable.
  Reading a decimal as a `String` still works exactly as before.
* `numeric`'s `NaN` and infinities have no `BigDecimal` counterpart, so they
  are a decode error naming the value rather than some finite number that
  isn't it. A `String` still reads them.

## 0.6.0 — 2026-10-14

### Full-text search

`fts::search` could only ever search a whole type, and several things a query
routinely carries — a cast around the query text, a page, a parameter of its
own — did not survive the trip through a deferred (OpenSearch/Meilisearch)
backend.

* `fts::search` now takes a filtered subquery as its first argument — `select
  fts::search((select Product filter .seller = <uuid>$seller), $query)` — the
  second form `vector::search` already accepted, and the way a search is
  narrowed to the rows its caller may see.
* `limit` and `offset` now also apply in SQL for a deferred backend. The
  filter runs after the backend's window, so only SQL can trim the survivors
  to the page, and a parameterised limit reached the backend as nothing at
  all. The window itself is still sized by a literal `limit`, else 100, so a
  narrow filter over a large index can return fewer rows than asked for.
* A written-out cast around the query text — `<str>$query`, which says what
  `$query` says — left the plan with no parameter to resolve, and the search
  ran for the empty string.
* A deferred search carrying any parameter of its own failed with a bare
  `KeyError` on that parameter's name. Only the injected ids/scores and the
  query text are special now; a filter's parameters, a page size and a session
  global bind the way they do for a plain statement.
* Searching an index nothing has been written to yet raised. The backend
  creates the index with the first document pushed to it, so a surface kept
  failing until something happened to be indexed; no documents is no hits.
* `backend` and `api_key`/`api_key_env` under `[search]` in `pylon.toml` were
  read as names of connections and then dropped, so `backend = "meilisearch"`
  silently stayed on the OpenSearch default it was overriding.

### Search and vector indexes

Adding a search or vector index to a type that already held objects indexed
nothing: only writes enqueue indexing jobs, so the index covered the objects
written after the migration and no others. Keeping an index whole was an
operator's job, and nothing told them it had become one.

* `pylon migration create` now detects a deferred (OpenSearch/Meilisearch)
  search index or a `VectorIndex` that is new, or whose definition changed,
  and writes the outbox backfill for it into the migration file. Every
  database the migration reaches rebuilds the same way, and the backfill is
  visible in review. `pylon migration watch` does the same against a dev
  database.
* Changing a `VectorIndex`'s `metric` deliberately does not re-embed — it
  changes the hnsw operator class built over the vectors, not the vectors —
  so it rebuilds the index alone. Every other change to an index (pointers,
  model, dimensions, backend) counts as invalidating.
* `pylon migration create --no-index-backfill` leaves the backfill out, for
  running it at a controlled time instead.
* New `pylon index list` and `pylon index rebuild`, for what a migration
  cannot know about: a search engine wiped, moved, or replaced out from under
  the database. `rebuild` takes `--type`, `--index`, and `--kind`, reads the
  schema as actually applied, and reports how many objects each index covers
  before asking.

Three index changes also had no effect on the database at all, since the diff
engine reads introspected state and Postgres exposes none of them:

* Changing the pointers or weights of a `Postgres`-backed `SearchIndex` left
  the generated `tsvector` column with its original expression forever. The
  column is now dropped and re-added — which recomputes it for every object
  the type already holds — and its GIN index rebuilt.
* Changing a `VectorIndex`'s `dimensions` left the column at its original
  `vector(n)` width, so every subsequent write failed on a dimension
  mismatch. The column is now rebuilt at the new width and re-embedded.
* Removing an index, or moving a `SearchIndex` off the `Postgres` backend,
  left its column behind on the type — and a generated one was still
  recomputed on every write. Both are now dropped.

### CLI

* Declining a confirmation prompt — or pressing Ctrl-C at one — printed a bare
  `error:` with nothing after it, since `click.Abort` carries no message. It
  now reports `Aborted.`, without the error prefix: saying no is a decision,
  not a failure.

### Python

* Python 3.15 is tested and released against. The extension is not abi3, so
  each interpreter needs a wheel of its own; `pylon-db` now publishes
  `cp315` wheels for every platform it already covered, alongside the `cp313`
  and `cp314` ones. The supported floor is unchanged at 3.13.

## 0.5.0 — 2026-10-04

### Tuples

A tuple was stored and carried as jsonb, which has one number type and no
scale, so a `decimal` member read back as the nearest float and was
indistinguishable from a `float64` one. A tuple is the composite row it is
now — one PostgreSQL type per member, all the way down.

* A tuple-typed property's column is a composite type of its own, in the
  Postgres schema of the module that declares it: a `@pylon.named_tuple`
  class is named for itself (`geo::Point` becomes `geo."Point_t"`), and a
  structural `pylon.Tuple[...]` for its content. An `array<tuple<…>>`
  property holds one composite per element.
* Reading one back gives each member the type it was declared with, scale
  included, in a `Type { property }` shape, a bare `select Type.property`,
  and an aggregated set of them alike.
* `select Type.property.member` reads a field of that row. It arrives as
  the type it is declared with rather than as raw json, and naming a member
  the tuple doesn't declare is a compile error listing the ones it does —
  a composite has no absent key to hand back as an empty value.
* A tuple written out in a query is a row too, so `(amount :=
  <decimal>'12.3400', note := 'x')` keeps every digit beside a `float64`
  member, and a nested tuple keeps its own members' types.
* A tuple cast over a tuple written out in the query is a row as well:
  `<tuple<int64, str>>('1', 3)` coerces each member to the type the cast
  names, and `<module::Money>(amount := '12.3400', currency := 'EUR')` is a
  value of that declared type's own composite — so it compares against a
  column of it, which a json value could not.
* A tuple **parameter** is bound as a value of the tuple's own composite
  type, so each member arrives as the type it is declared with. Carried as
  json — which is how this used to travel — several member types had no
  representation at all: a `bytes` member arrived as hex text, a non-finite
  `float64` as nothing, a `uuid` as a string, and a `datetime` as something
  no timestamp accepts, which failed outright on the way into a column.
  A structural `tuple<…>` binds against whatever property declares that
  shape; where nothing does and a member is one json cannot carry, the query
  is refused with what to declare rather than arriving as the wrong thing.
  Every caller binds it that way — the Rust client and the web UI, which
  hands its arguments over as plain JSON, included.
* A free object (`{ a := 1 }`) is the same composite row, so a nested one's
  fields keep their own types too — `{ nested := { amount :=
  <decimal>'1.2300' } }` read back as a plain mapping of json-parsed values,
  losing a `decimal`'s digits and turning a `uuid` into a string. It is
  still described and rendered as an object, not a tuple.
* `<json>` of a tuple is unchanged: a named one becomes an object keyed by
  its member names, a positional one an array. A `notify()` payload also
  still travels as json, which is how a listener reads it.
* Comparing a tuple against one works: `filter .price = (amount := …,
  currency := …)` and `filter .price = <module::Money>$p` both read the
  value into the column's own type first, where the literal was refused as
  a dissimilar type and the parameter as a `std::json`.
* A tuple property under another name (`Line { p := .price }`) keeps its
  members reachable by name, rather than hydrating as a bare tuple.
* An array literal of tuples (`select [(a := 1), (a := 2)]`) keeps each
  element's members, where they used to come back as bare tuples.
* A member of a tuple that is unset — or of a tuple that is itself unset —
  contributes nothing to a path's results, matching every other empty. A
  tuple with one empty member is still a value, where `IS NOT NULL` on a
  composite would have discarded it for not being wholly set.
* A `@pylon.named_tuple` declared in a module using `from __future__ import
  annotations` had every member silently typed `text`, since its annotations
  arrived as strings. They are resolved the way a `@pylon.type`'s already
  were.

A database that stored tuples as jsonb is converted by its next migration:
each column is retyped and its rows read into the composite, positional
tuples (stored as json arrays) included. An `array<tuple<…>>` column holding
an empty array keeps one, rather than becoming an absent value. A named
tuple whose members change has its type replaced rather than altered —
PostgreSQL can append an attribute but not insert one, and a tuple's members
are read by position.

The conversion fills a tuple's members by name, so a stored object carrying
a key the tuple does not declare loses it silently and the member it was
meant for arrives unset. Check the keys actually stored
(`jsonb_object_keys`, per element for an array column) against the declared
member names *before* migrating a database whose history you don't know —
afterwards the original json is gone.

### Command line

* `pylon -d <name> query …` runs against the connection it names. It silently
  ran against the base `[database]` instead, so a query could read one
  database while reporting on another's schema; `pylon -d <name>` with no
  subcommand opened the interactive session on the base connection the same
  way.

## 0.4.0 — 2026-10-04

### Connections

A connection pool's type registry — the enum, domain and `vector` OIDs a
database assigns locally — is no longer read only once, when the pool connects.

* A result carrying an OID the registry doesn't know re-reads `pg_type` and
  decodes again, so a database whose contents were replaced underneath a
  running process recovers on its own rather than failing every query that
  touches an enum column until a restart.
* `migration apply` refreshes the registry after each migration, and
  `reload_schema()` (Python and Rust clients) refreshes it alongside the schema
  snapshot.

### Reading

An `array<tuple<…>>` property described itself as a plain scalar, so its
elements came back as the raw decoded jsonb — `headers[0]["value"]`, with
`headers[0].value` raising `AttributeError`.

* Each element now hydrates to the named-tuple value its declaration asks for,
  with its members reachable by name, in a `Type { property }` shape and in a
  bare `select Type.property` alike.
* `Array[SomeNamedTuple]` gets the `jsonb[]` column its values need; the
  nominal-tuple marker used to lose the array on the way to DDL.
* A field access through such a property (`.headers.name`) is reported as the
  error it always was, rather than compiling to a jsonb lookup on an array.
* A path select bound in a `with` (`with entries := Webhook.headers select
  entries`) decodes as the path itself does. It read the CTE's own result
  column as a plain scalar, so a tuple came back as raw jsonb and an enum as
  its bare label.
* `/api/schema` describes an array-typed property by its element: an
  `array<tuple<…>>` as the named tuple it holds, rather than `array<std::json>`
  — which is what left the web UI editing one as `[object Object]`. An enum
  array was worse than imprecise: the enum branch answered for it too, leaving
  the `[]` inside the name (`integration::WebhookEvent"[]`).

* A tuple literal carries the members it names. `select (amount := 9.99,
  note := 'x')` described none, so the value hydrated as a plain mapping
  rather than a named tuple, and the web UI — which renders `(key := value,
  …)` from that list — had nothing to render and showed `()`. A nested
  literal recurses and an enum member keeps the type its labels decode
  against. A free object (`{ a := 1 }`) is deliberately left without one: it
  is not a tuple to its reader.

A database carries the schema its last migration stored, so a client only sees
this once `migration apply` (or a dev-mode sync) has written the schema
snapshot again.

### Empty results

A path reaching a property yielded one result per row it crossed, including
the rows where that property is unset — a `None` standing in for a value that
isn't there. An empty set is nothing, not a NULL, so those rows now contribute
nothing at all.

* `select Webhook.headers`, over two webhooks one of which has none, is one
  result rather than one and a `None`; the same holds for the set bound in a
  `with`.
* Aggregated into an array (`.<account[is Webhook].description`) the empty was
  a NULL element, and for an array-typed property Postgres refused it outright
  — "cannot accumulate null arrays" — so that shape failed rather than merely
  differing.
* A link step already behaved this way, and a shape still reads an unset
  property as `None`: there the object is the result, not the property.
* A required property adds no condition, so its queries are emitted exactly
  as before.

### Sets of arrays

A computed pointer reaching an array-valued property through a multi-link
(`Crew { tag_sets := .<crew[is Hand].tags }`) accumulated one row's array
beside another's, which PostgreSQL has no type for: "cannot accumulate arrays
of different dimensionality". Every such pointer failed at execution.

* Each element now travels as a record of one field — the same way a set of
  objects already does — so a set of arrays is readable at all.
* Every element keeps its own column type rather than being flattened through
  jsonb: a `uuid` array reads back as `UUID`s, a `decimal` array as
  `Decimal`s, an enum array as its members, and an `array<tuple<…>>` as the
  named tuples it declares.

### Writing

A tuple-typed parameter now binds from every shape a caller holds the value
in. Only a dict used to work: jsonb keys a tuple's named members, and nothing
below the cast knew those names, so a positional `("X-Foo", "bar")` was
refused with `cannot bind a composite value as a query parameter` — which is
what made a webhook's headers unsavable.

* `<tuple<…>>$p` / `<array<tuple<…>>>$p` take a tuple, a `NamedTupleValue`
  read back from an earlier query, a `@pylon.named_tuple` class instance, or a
  mapping — including nested tuple members.
* An all-unnamed `tuple<str, bool>` binds too; it is a jsonb array rather than
  an object, and had no encoding at all before.
* `Client.save()` casts a tuple-typed property it writes, so a property
  holding one saves from an instance or a tuple the same way.
* Arity and type are reported against the argument that carries them
  (`invalid input for query argument $headers: … (expected 2 elements in
  tuple<name: …, value: …>, got 3)`) before the statement is sent, leaving the
  connection usable.

### The web UI

* `/api/query` carries the value-tag tree its `shape` field was always
  declared to: an enum reads as `module::Enum.Member`, a named tuple as
  `(x := 1, y := 2)`, a uuid as `<uuid>`. It was `null` until now, so the
  query editor rendered every value as the plain JSON it arrives as. Mirrors
  `pylon/query.py`'s `shape_value_tags`, which stays the readable statement
  of the contract.

* A decimal keeps every digit it was written with. `/api/query` parsed one
  into a float64, so `12.3400` arrived as `12.34` — the scale a money column
  is written in — and a value beyond float64's reach arrived as the nearest
  float it has. It travels as its own digits now, with the position tagged
  `decimal` so the UI still renders it as the number it is rather than as a
  quoted string. The tag comes from the values, since a shape says only
  "scalar" for both `numeric` and `float64`.

* A decimal inside a tuple keeps its digits too. A tuple travels as jsonb,
  whose numbers were parsed into an `f64` on the way out, so `12.3400` came
  back as `12.34` and a wider value as the nearest float. A jsonb number now
  carries the digits it was written with (`DecodedValue::JsonNumber`), and
  the member's own declaration decides what to build from them: a `decimal`
  member hydrates to one, a `float64` member beside it still reads as a
  float, and a json value with no declaration behind it reads as the float
  it always has. The web UI tags such a member `decimal` and renders it
  accordingly.

### Running a server

`pylon-server` is published as a container image, `ghcr.io/jaldisdev/pylon-server`,
for linux/amd64 and linux/arm64. It was the one part of a release with no
distribution at all before: not on crates.io, not in the Python package, so
running it meant a source checkout and a local build.

* The image carries the web UI compiled in and nothing else — no Python, no
  separate assets to ship. Mount a `pylon.toml` at `/etc/pylon/pylon.toml`
  and the database password arrives through the environment variable its
  `password_env` names.
* The same image runs as a worker-only container with `--no-http`.
* New `/health` route, liveness only and with no database round trip, for an
  orchestrator's probes; the image declares a healthcheck against it.

## 0.3.0 — 2026-10-02

### Loops

A `for` body that mutates now compiles in the positions it could already be
written in — each of these was accepted by the parser and then failed, either
in compilation or in the database.

* A loop whose body mutates can be a `select`'s source: `select (for x in S
  union (insert T { … })) { id }`. A source is emitted as a `CROSS JOIN
  LATERAL` and PostgreSQL takes a data-modifying statement only at the top
  level of a `WITH`, so the loop is bound to a name of its own and the select
  re-rooted there.
* A loop body that updates an interface fans out into one statement per
  implementor, each driven from the iteration and unioned back under the
  interface's common columns.
* `with` bindings in a loop body that read *each other* are driven from the
  iteration too, not just the ones naming the loop variable directly. Each
  carries an iteration key named after itself, so chained reads stay
  unambiguous.
* A for-update's iterator is defined ahead of the bindings that read it, since
  a `WITH` name is only in scope for what follows it.

### Conditional writes

A guarded insert — `(insert T { … }) if cond else {}` — writes nothing at all
when its condition is false.

* The condition reaches everything the insert writes: the row, the values
  nested inside it, and a multi-link's rows, which are hoisted beside the
  statement rather than inside it. Those were previously left behind, owned by
  nothing.
* A nested insert no longer claims the guard belonging to the one that
  encloses it. The condition is taken before anything nested compiles, the way
  a guarded update or delete already took it.

### Query compilation

* `expr is Type` reads as a single value where a single value is required — a
  FILTER, or an `if … else` condition. Naming a type other than the one being
  selected asked the question once per row of that type and produced a
  `boolean[]`, which PostgreSQL rejects as a WHERE clause or a CASE/WHEN
  condition, so the whole query failed.
* `in` answers once per element of the set on its left, rather than collapsing
  that set into one scalar subquery — which aborted with "more than one row
  returned by a subquery used as an expression". This holds for a multi-link on
  the left as well, where a single verdict over the whole link cannot express
  that some linked objects match and others don't.
* `any(…)` and `all(…)` reduce those per-element answers back to one, over the
  set's own elements rather than over the rows of the query.

### Server

* Schema and globals are served per connection: `GET /api/<connection>/schema`
  and `GET /api/<connection>/globals`. Each connection addresses a database of
  its own, with its own `_pylon."Schema"` row, so two connections agree only
  when the same migrations have been applied to both. `GET /api/schema` and
  `GET /api/globals` remain as unprefixed aliases for `main`'s.

### Schema declaration

* An optional in a function signature is recognised on Python 3.13, where
  `X | None` is a `types.UnionType`. The signature parser did not count that as
  a union, so the `None` was never stripped, the declared type resolved to
  `text`, and a body returning exactly what it declared was rejected as a
  mismatch. Parameters were read the same way.

## 0.2.0 — 2026-09-27

### Dates, times and durations

The `cal` namespace was reworked: its overloads, its unit names and its string
parsing are now consistent with `std`'s, and every constructor accepts either
discrete fields or a string.

* `date_duration` is its own scalar type, separate from `relative_duration`.
  Both carry months and both travel as one PostgreSQL type, so what
  distinguishes them is the function that built the value.
* A month-bearing duration reads back into Python as
  `pylon.datatypes.RelativeDuration`, which keeps months, days and microseconds
  apart rather than flattening them into a `timedelta` that has no room for a
  month. It is accepted as a parameter in that form too.
* A duration can be read and truncated by calendar unit.
* Dates, times and durations parse and render consistently; `to_str` and a cast
  to `str` both produce ISO 8601.
* A timezone-aware datetime converts to a local date or time in a named zone.

### Standard library

* Named arguments: a regular expression's flags, base64's alphabet and padding,
  a logarithm's base, and a range's bounds (with either endpoint left open).
* A call may take named arguments after a variadic one.
* JSON: write a value at a path of any depth; `json_get` and `array_get` fall
  back to the default they are given.
* Byte strings: encode a string, a JSON value or an integer as bytes; join an
  array of byte strings with a delimiter; count set bits; find a byte sequence,
  and an element from a position.
* Numerics: parse a formatted string into every numeric type, take the natural
  logarithm of a decimal, convert a boolean to an integer of any width, and read
  a timestamp from epoch seconds given as a float.
* A multirange is readable through the range accessors.
* `round` to a digit count is offered only for the types PostgreSQL can actually
  round that way, instead of failing in the database.

### Query compilation

* A walk binds its head, so a limit on the head stays on the head; a walk reads
  as one value where one value is what is wanted; and a walk's inner filter stays
  on its own subject when the outer select orders.
* A `with` binding keeps its array type through an aggregate and a condition.
* An optional return keeps its type, so a cast reads its JSON value out.
* A set-returning call's loop variable takes its type from the element type the
  call declares.
* An aggregate's set argument is read inside a shape, not only at the top level.
* A rewrite that reads a multi-link runs once the statement's link rows are in.

### Client

* `numeric` is encoded and decoded from its own digits rather than through a
  28-place carrier, so a value wider than that survives the round trip. This
  drops the `rust_decimal` dependency from `pylon-db-pgcon`.
* A string bound to a non-text parameter is refused before it is sent, with the
  parameter named, instead of failing in the database.
* Reading an unfetched multi-link names the pointer and its owner.
* `LinkSet` is exported, so a caller can ask whether a link was fetched.
* A script runs from every entry point, not only `Client.query`.

### CLI

* `pylon version`, `pylon info` and the REPL banner report the installed
  version. They looked it up under a distribution name that is not the one
  published (`pylon` rather than `pylon-db`), so an installed Pylon always
  called itself `(development)`. `pylon._core.__version__` now exists as well,
  which is what `pylon info` reads for the core version.

### Schema and migrations

* An interface's `exclusive` guard function is emitted with whichever implementor
  renders first, so the generated DDL is valid whatever order the implementors
  come out in.
* `pylon database wipe` clears the `default` module out of `public` rather than
  leaving it behind. `public` is shared, so its objects are dropped
  individually — modules with a schema of their own are still dropped
  `CASCADE` — and anything owned by an installed extension is left alone.

## 0.1.0

Initial release.
