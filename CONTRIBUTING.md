# Contributing to Pylon

Thanks for your interest in contributing to Pylon! This document covers how
to get set up, the expectations for pull requests, and where to look first if
you're new to the codebase.

## Code of Conduct

This project follows a [Code of Conduct](CODE_OF_CONDUCT.md). By
participating, you agree to abide by its terms.

## Project layout

```
crates/pylon-core/       PyQL parser, IR, SQL emitter, schema export, migration diffing
crates/pylon-pgcon/      PostgreSQL driver: pooling, wire decode, LISTEN/NOTIFY
crates/pylon-py/         PyO3 bindings exposing the Rust crates to Python
crates/pylon-client/     Native Rust query client (no PyO3)
crates/pylon-server/     HTTP server for the API and Query Editor
crates/pylon-workers/    Background workers: index outbox, cache invalidation
crates/pylon-cache/      LMDB read-through cache
crates/pylon-config/     pylon.toml parsing
crates/pylon-value/      The decoded-value type shared across every crate
crates/pylon-lsp/        Language server for in-editor PyQL diagnostics
crates/pylon-providers/  Embedding-provider HTTP clients
pylon/                   Python package: schema DSL, client, CLI
tests/                   Python test suite (pytest)
docs/                    User-facing documentation
```

Two boundaries are load-bearing; please keep them intact in new code:

* **`pylon-core` and `pylon-pgcon` contain no PyO3.** Anything touching the
  Python C API belongs in `pylon-py`. This is what lets `pylon-client` and
  `pylon-server` use the same engine without an interpreter in the process.
* **`pylon-pgcon` doesn't depend on `pylon-core`.** It's usable on its own as
  a plain Rust PostgreSQL client.

## Getting started

### Prerequisites

* Rust (stable toolchain)
* Python 3.13+
* PostgreSQL (only needed for the live test suites)

### Setup

```bash
git clone https://github.com/<org>/pylon.git
cd pylon
python -m venv .venv && source .venv/bin/activate
pip install -e ".[dev]"
maturin develop      # builds the pylon._core extension module
pip install -e ./    # maturin develop alone can leave a stale .so behind
```

### Running tests

```bash
# Python
python -m pytest

# Rust — see below for why pylon-py is excluded
cargo test --workspace --exclude pylon-py

# Lint / format (CI enforces all of these, so run them before opening a PR)
cargo clippy --workspace --exclude pylon-py --all-targets -- -D warnings
cargo clippy -p pylon-py --lib -- -D warnings
cargo fmt --check
ruff check pylon tests
ruff format --check pylon tests
python scripts/check_license_headers.py
```

**Why `--exclude pylon-py`:** PyO3 extension modules link against the
interpreter through build configuration only maturin supplies, so a plain
`cargo build`/`cargo test` on that crate fails at the link step with
undefined symbols. It still type-checks, which is why it gets its own
`cargo clippy -p pylon-py --lib` step — that crate is the sole consumer of
several `pylon-core`/`pylon-pgcon` APIs, and skipping it entirely lets a
signature change break the extension with nothing noticing.

### Live-Postgres tests

Both suites have an opt-in half that needs a real database. These create and
drop schemas freely, so point them at a throwaway:

```bash
export PYLON_PGCON_TEST_DSN=postgresql://postgres:postgres@localhost:5432/pylon_live_test
cargo test --workspace --exclude pylon-py -- --ignored --test-threads=1
python -m pytest -m live_db
```

Rust live tests are gated behind `#[ignore]`; Python's behind the `live_db`
marker. Neither has a hardcoded DSN fallback — the environment variable is
required, deliberately, so a live test can never silently run against
whatever database happened to be configured.

## Making a change

1. Open an issue first for anything non-trivial (new public API, behavior
   change, a new schema construct) so we can agree on the approach before you
   invest time in an implementation.
2. Keep PRs focused — one logical change per PR is much easier to review and
   bisect later.
3. Add tests for new behavior. Rust logic should have Rust unit tests; anything
   that only shows up against a real database should have a live test too.
   Python-facing behavior should have a `pytest` test that exercises the full
   path (Python → Rust → Python) rather than mocking the boundary.
4. Update `docs/` when you change or add public API surface.
5. Run the full test suite and linters locally before opening the PR.

## Terminology

Pylon has its own vocabulary, and user-facing text should use it consistently:

* A query returns a **set** of **objects** — not a table of rows. "Row" and
  "table" are correct only when genuinely discussing the PostgreSQL layer.
* A PostgreSQL *schema* is a Pylon **module**. Don't call a module a schema in
  user-facing text; "schema" in Pylon means the whole type declaration set.
* `@pylon.abstract` is a **mixin** with no query surface;
  `@pylon.interface` is the one that's polymorphically queryable. They are not
  interchangeable.

## Migration files

Migration IDs are content-addressed over the migration's body *and* its
position in the chain, prefixed with a format version (`m1`). If you change
what goes into that hash, bump the prefix and keep the previous format
verifying — existing migration files on disk must not stop validating. `m2`
is read but never written: it was a second spelling of the current hash, not
a second format. See `crates/pylon-core/src/migration/mod.rs`.

## The internal `_pylon` schema

Everything Pylon keeps for itself — the migration tracking tables, the index
and signal outboxes, the stdlib functions — lives in the `_pylon` schema, and
is defined once in `crates/pylon-core/src/stdlib/ddl.rs`.

**Every statement in there must be idempotent**, because
`migrate::ensure_internal_schema` replays the whole blob on every migration.
That is what carries an internal change to databases that already exist: a
new column arrives as `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`, a changed
function as `CREATE OR REPLACE FUNCTION`, and a new enum type as a `DO $$ …
EXCEPTION WHEN duplicate_object THEN NULL; END $$` block, since `CREATE TYPE`
has no `IF NOT EXISTS`. A statement that only works against an empty database
will appear to work in development and fail for everyone who upgrades.

### Versioning

`_pylon."Internal".version` records which revision of these structures a
database carries. Two constants in `ddl.rs` govern it:

| Constant | Meaning | When to change it |
|---|---|---|
| `INTERNAL_SCHEMA_VERSION` | what this build writes | bump when the structures change in a way a future reader would need to distinguish; leave alone for a purely idempotent change |
| `MIN_SUPPORTED_INTERNAL_VERSION` | the oldest layout this build still works against | **usually leave alone.** Raise it only when this build genuinely cannot work against the older layout |

Two numbers rather than one, because the question that matters at startup is
not "do these differ?" but "is this difference fatal?" — and only the person
writing the change knows whether it was additive. Raising the minimum turns
every older database into a startup failure until `pylon migration apply`
runs: correct for a breaking change, needlessly disruptive for anything else.

`migrate::check_internal_schema` classifies a database against those
constants, and the callers agree on what to do:

* **Too old** — `pylon-server` refuses to start, a client raises at connect.
  Failing at connect puts the error next to its cause; the alternative is an
  unrelated-looking failure deep in a later query.
* **Behind but supported** — reported, nothing else. The upgrade is pending
  and everything works meanwhile.
* **Newer than this build** — warned, never fatal. This is what a rollback
  looks like, and failing closed would turn the recovery lever into a second
  outage.
* **No marker at all** — a database no migration has ever run against. Legal;
  behave exactly as if the check did not exist.

Nothing auto-upgrades. `pylon migration apply` is the only writer, on
purpose: during a rolling deploy old and new binaries run side by side, and a
process that silently migrated shared internal structures on startup would
change them at whatever moment it happened to restart, for every other
process at once.

### Function signatures are append-only

A `_pylon` function can end up **baked into the catalog** — a compiled
`Trigger`/rewrite body, or a column `DEFAULT` from a PyQL default — and it
stays there until something rewrites that object.

Changing such a function's *body* is fine, and usually the point: every
database picks up the fix the next time the blob is replayed. Changing its
*signature* is not. PostgreSQL does not dependency-track the inside of a
plpgsql function, so nothing rejects the change and nothing warns; the
databases that already exist simply start failing at the moment the trigger
next fires.

So: add an overload or a new name, never repurpose an existing signature.
`_pylon.array_subscript(anyarray, bigint) RETURNS anyelement` is frozen in
this sense already — deployed trigger bodies call it.

`only_known_stdlib_functions_reach_persisted_ddl`
(`crates/pylon-core/src/export/mod.rs`) pins the set of functions this
applies to, so it can't grow by accident. If it fails, either keep the new
function out of persisted DDL or accept that its signature is frozen too.

## Commit messages and PR descriptions

Write commit messages that explain *why*, not just *what* — the diff already
shows what changed. In the PR description, note any behavior changes,
migration considerations, and what you tested.

## License header

Every `.rs`, `.py` and `.pyi` file starts with this block, in that file's
comment syntax (`//` for Rust, `#` for Python):

```
//
// This source file is part of the Pylon open source project.
//
// Copyright (c) 2026-present Jaldis B.V.
//
// Licensed under the MIT OR Apache-2.0 license (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://opensource.org/licenses/MIT
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
```

The year is always `2026-present`, the year the project started, not the
year the file was created, so a new file's header is identical to every
other one. `scripts/check_license_headers.py` enforces this in CI, along
with the same copyright line in every `LICENSE-MIT`.

## License

By contributing, you agree that your contributions will be dual-licensed
under the [MIT](LICENSE-MIT) and [Apache 2.0](LICENSE-APACHE) licenses, the
same as the rest of the project.
