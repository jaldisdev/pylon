# Server

`pylon-server` is a standalone Rust binary that serves PyQL queries over HTTP — a native alternative to embedding `Client` directly in a Python process. It has no Python dependency of its own: schema compilation, query transpilation, the connection pool, background workers, and the optional read-through cache are all native Rust (`pylon-core`, `pylon-client`, `pylon-workers`, `pylon-cache`).

## Running it

```bash
pylon-server
```

Discovers `pylon.toml` the same way the `pylon` CLI does — walking up from the current directory — unless `--config` or the `PYLON_CONFIG` environment variable points at one explicitly. Blocks until Ctrl-C.

| Flag | Description |
|---|---|
| `--config PATH` | Path to `pylon.toml` (skips the upward search; overrides `PYLON_CONFIG`). |
| `--host HOST` | Override `[webserver].host`. |
| `--port PORT` | Override `[webserver].port`. |
| `--ui` / `--no-ui` | Override `[ui].enabled`. |
| `--static-dir PATH` | Serve the frontend from this directory instead of the build embedded into the binary at compile time. |
| `--vector-worker` / `--disable-vector-worker` | Force the vector-index worker on/off, regardless of whether the schema declares `VectorIndex`es. |
| `--search-worker` / `--disable-search-worker` | Force the OpenSearch/Meilisearch index worker(s) on/off, regardless of `[search]` config. |
| `--cache-worker` / `--disable-cache-worker` | Force the cache-invalidation worker on/off, regardless of `[cache].enabled` (forcing it on has no effect if `[cache].enabled = false` — no cache handle was ever opened to attach it to). |
| `--http` / `--no-http` | Bind a port and serve at all, or don't. `--no-http` runs background workers only and blocks until Ctrl-C — a pure worker container with no API/UI. |
| `-h`, `--help` | Show usage and exit. |
| `-v`, `--version` | Show the `pylon-server` version and exit. |

Giving both forms of the same flag pair (e.g. `--ui` and `--no-ui` together) is an error. See [`[webserver]`/`[ui]`/`[metrics]`/`[cache]`](config.md#webserver) in the configuration reference for the `pylon.toml` keys these flags override.

The `--disable-*-worker` flags exist for deployments that run a given worker elsewhere, so it isn't double-spawned — another `pylon-server` (typically a `--no-http` worker container) for the index workers, or [`pylon worker start`](cli.md#pylon-worker-start) for the cache-invalidation worker, which is the only one of the three that also runs in Python. The positive form (`--vector-worker`, etc.) opts a worker back in even if schema/config would otherwise cause it to be skipped for lack of a matching declaration.

## Background workers

On startup, `pylon-server` spawns whatever background workers your schema and `pylon.toml` imply as detached Tokio tasks:

- **Vector-index worker** — if the schema declares any `VectorIndex` with a matching `[models.*]` entry.
- **Search-index worker(s)** — OpenSearch and/or Meilisearch, if the schema declares a matching `SearchIndex(backend=...)` and `[search]` is configured.
- **Cache-invalidation worker** — if `[cache].enabled = true`. Shares the same LMDB handle `pylon-server`'s own read-through query cache already opened, rather than opening a second one (LMDB refuses a second `Env::open` on the same path within one process). That one cache serves every connection, with each entry scoped to its database (see [`[cache]`](config.md#cache)), so each connection runs its own invalidation worker and evicts only its own database's entries.

A worker that fails to start (missing config, bad client construction) logs a message and is skipped — not a startup-fatal error, unlike the database connection itself.

Every named `[database.<name>]` connection gets its own vector-index, search-index, partition-maintenance and cache-invalidation workers, the same as the base connection; its search workers write under that connection's [`search_index_prefix`](config.md#branch-configs). A named connection never holds up startup: until its database can be reached and has a schema snapshot, its workers wait and retry, and if one of them stops (the database was dropped or recreated) they are all restarted against the freshly read schema.

### Signals are the one worker never spawned here

**`@pylon.signal` handlers never run inside `pylon-server`, under any flag combination.** A registered signal handler is a live Python callable (see [Signals](schema/signals.md)) — `pylon-server` is pure Rust and has nothing to invoke it with. There's no `--signals-worker` flag because there's nothing here for it to toggle.

If your schema has any `@pylon.signal` registrations, you must also run `pylon worker start` (Python) as a separate process — it's the only thing that dispatches signals, in this deployment or any other. This is easy to miss: `pylon-server` doesn't warn you if signals are registered but nothing is consuming `_pylon."SignalOutbox"` — the rows will simply accumulate, unprocessed, until something drains them. (Verified end-to-end: a mutation through `pylon-server` still fires the database-level capture trigger and lands a row in the outbox correctly — the gap is purely "is anything polling it," not the capture mechanism itself.)

## HTTP API

| Method | Path | Description |
|---|---|---|
| `GET`, `HEAD` | `/health` | `{"status": "ok", "version": "…"}`, always mounted. Liveness only: it makes no database round trip, so it answers for as long as the process is serving at all. Whether the database is reachable is `/metrics`' pool gauges. |
| `GET` | `/metrics` | Prometheus text exposition (only mounted if `[metrics].enabled = true`). Worker/backend counters only — no per-HTTP-request metrics. |
| `GET` | `/api/connections` | Named connections available (from `[database.<name>]` entries in `pylon.toml`). |
| `GET` | `/api/models` | Configured `[models.*]` entries. |
| `GET` | `/api/config-options` | Known `with_config()` session option names. |
| `GET` | `/api/<connection>/schema` | That connection's compiled schema, as JSON. |
| `GET` | `/api/<connection>/globals` | That connection's declared `Global`s, as JSON. |
| `GET` | `/api/<connection>/stats` | Pool stats for that connection. |
| `POST` | `/api/<connection>/query` | Compile and run a PyQL query. |
| `POST` | `/api/<connection>/analyze` | `EXPLAIN (ANALYZE)` a PyQL query — same shape as `Client.analyze()`. |
| `POST` | `/api/<connection>/ai/chat` | AI chat endpoint (see the AI/chat extension, if configured). |

`<connection>` is a named `[database.<name>]` entry — the same concept as the CLI's `-d/--database NAME` (a bare `default` connection always exists, from the base `[database]` block, addressed as `main`).

Schema and globals are per-connection because each connection addresses a database of its own, with its own `_pylon."Schema"` row: two connections agree only when the same migrations have been applied to both. `GET /api/schema` and `GET /api/globals` remain as unprefixed aliases for `main`'s.

`POST /api/<connection>/query` body:

```json
{
  "pyql": "select Person filter .id = <uuid>$id",
  "params": {"id": "..."},
  "globals": {"default::current_user_id": "..."},
  "config": {"allow_user_specified_id": false}
}
```

`params`/`globals`/`config` mirror `Client.query()`'s positional/keyword args, `with_globals()`, and `with_config()` respectively (see [Client libraries](client/index.md)).

If `[ui].enabled = true` (the default), anything not matching an API route falls through to serving the frontend SPA — embedded into the binary at compile time via `include_dir!`, or from `--static-dir` if given.

## Container image

Each release publishes `ghcr.io/jaldisdev/pylon-server` for `linux/amd64` and `linux/arm64`, tagged `0.12.0`, `0.12`, and `latest`. The image is the binary and nothing else — the UI compiled in, no Python, no separate assets directory:

```bash
docker run -p 5656:5656 \
  -v ./pylon.toml:/etc/pylon/pylon.toml:ro \
  -e PYLON_DB_PASSWORD=… \
  ghcr.io/jaldisdev/pylon-server:0.12.0
```

No configuration is baked in. The working directory is `/etc/pylon`, so a `pylon.toml` mounted there is found by the usual upward search without passing `--config`, and the database password arrives through whichever environment variable that file's [`password_env`](config.md#database) names.

The default command is `--host 0.0.0.0`, since `[webserver].host` otherwise defaults to `localhost` and the port would be unreachable from outside the container. Passing your own arguments replaces that default, so set `[webserver].host` in `pylon.toml` if you do.

The image declares a healthcheck against `/health`. A worker-only container (`--no-http`) serves nothing and should run with `--no-healthcheck`.

To build it yourself, the frontend comes from its own repository and is handed to the build as a named context, because it has to be in place before `cargo` runs:

```bash
docker buildx build -f crates/pylon-server/Dockerfile \
  --build-context pylon-ui=../pylon-ui -t pylon-server .
```

## Deployment shape

A typical production deployment is two units:

1. `pylon-server` — HTTP API + UI + every worker except signals.
2. `pylon worker start` — only needed if the schema has `@pylon.signal` registrations; otherwise optional (`pylon-server` already covers vector/search indexing and cache invalidation on its own).

Both connect to the same PostgreSQL database and read the same `pylon.toml`. Neither needs the other running to function for its own responsibilities — a mutation through `pylon-server` still writes signal-outbox rows correctly even with no dispatcher running; they just won't be drained until one is.

Before either can serve anything, the database needs at least one applied migration (`pylon migration apply`, which also sets up the internal `_pylon` schema on first run) — see [Migrations](migrations.md).

### When the application is the server

An application embedding [`pylon.Client`](client/python.md) directly doesn't need `pylon-server` in the request path, but it does still need one *somewhere* if the schema declares a `VectorIndex`, a `SearchIndex`, or a `Partition` — those workers exist only here, and a `--no-http` container is the whole answer to that.

What's left has to be placed deliberately. The signal dispatcher can go anywhere: `pylon worker start` as its own deployment, since claims are arbitrated by the database.

The cache-invalidation worker cannot. `[cache]` is an LMDB file on local disk with no expiry, and the worker evicts from the environment it opens — so it has to reach the same file the application reads through, either by [running inside the application process](client/python.md#running-workers-in-process) or by sharing that directory with it (a second container on the same volume, or a second process on the same machine — LMDB allows concurrent access to one file across processes). A cache-invalidation worker deployed anywhere else evicts a copy nobody reads, and the application keeps serving the write it never saw.

Which is why `pylon worker start` has [`--disable-*` flags](cli.md#pylon-worker-start): one invocation runs the cache worker beside each application, another runs the dispatcher once, centrally.
