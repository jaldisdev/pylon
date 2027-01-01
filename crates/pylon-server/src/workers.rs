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

//! Background index/cache workers — spawns `pylon_workers`' native
//! LISTEN/NOTIFY loops as Tokio tasks on server startup, mirroring
//! `pylon/cli/commands/worker.py::build_worker_tasks(schema, config,
//! shared_cache=True)`'s own worker set (`asyncio.ensure_future`'d there,
//! `tokio::spawn`'d here — cancelled on shutdown either way). Every
//! configured connection gets its own index, partition and cache
//! invalidation workers, not just the base one: a named connection's
//! database has its own outboxes and its own invalidation notifications.
//!
//! The signals dispatcher is deliberately excluded here (unlike every
//! other worker `build_worker_tasks` can return) — it needs a live
//! reference to each `@pylon.signal`-decorated Python callable, which only
//! exists in a Python process. A user relying on signals runs `pylon
//! worker start` in its own process alongside `pylon-server` — there's no
//! way for this binary to launch it in-process the way the old Python ASGI
//! server once did.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use pylon_core::schema::{SchemaDescriptor, SearchBackend};
use pylon_workers::{
    CacheInvalidationWorker, MeilisearchClient, OpenSearchClient, ProviderConfig, SearchIndexWorker, VectorIndexWorker,
};
use tokio::task::JoinSet;

use crate::config::{ApiStyle, Config, DatabaseConfig};

/// How the index workers claim and poll. Not configurable: this server is
/// the only thing that runs them, so there's no second implementation for
/// these to drift against and nothing yet that needs them tuned per
/// deployment.
const BATCH_SIZE: i64 = 50;
const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// Per-request timeout for the search backends' HTTP clients.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-worker override, set via `pylon-server`'s `--<worker>-worker` /
/// `--disable-<worker>-worker` flag pairs — `None` (the default) defers to
/// whatever `schema`/`config` would otherwise imply; `Some(false)` always
/// wins and skips the worker entirely, for deployments that run it in its
/// own process (`pylon worker start`) instead and don't want `pylon-server`
/// double-spawning it in-process. `Some(true)` explicitly opts back in —
/// for the vector/search workers this only matters if they'd otherwise be
/// skipped for lack of a matching schema declaration, since there's
/// nothing else gating them; it can't invent vector/search indexes the
/// schema doesn't have. For the cache worker, `Some(true)` still can't
/// start it if `[cache].enabled = false`, since no LMDB handle was ever
/// opened for it to attach to (that handle is shared with every `Client`'s
/// own read-through query cache in `AppState`, so forcing it open here
/// would silently turn query caching on for every request too — a bigger
/// change than "just this worker" — see `main.rs`'s CLI help text).
#[derive(Default, Clone, Copy)]
pub struct WorkerToggles {
    pub vector: Option<bool>,
    pub search: Option<bool>,
    pub cache: Option<bool>,
}

/// Spawns whatever background workers the base `[database]` connection's
/// `schema` and `config` imply, into a `JoinSet` that aborts them all when
/// dropped. A worker that fails to start (missing config, bad HTTP client
/// construction) logs and is simply skipped — mirrors `build_worker_tasks`'s
/// own `log.warning(...); continue` pattern, not a startup-fatal condition
/// (unlike the base DB connection itself).
pub fn spawn(
    schema: &SchemaDescriptor,
    config: &Config,
    db: &DatabaseConfig,
    cache: Option<Arc<pylon_cache::Cache>>,
    toggles: WorkerToggles,
) -> JoinSet<()> {
    // Wires pylon-pgcon's pool-wait hook to the Prometheus histogram. Done
    // here because this is the first thing a serving process runs that knows
    // metrics are wanted at all.
    pylon_workers::metrics::install_pool_wait_observer();

    let mut set = JoinSet::new();
    database_workers(&mut set, schema, config, db, "", cache.as_ref(), toggles);

    if cache.is_none() && toggles.cache == Some(true) {
        eprintln!(
            "pylon-server: --cache-worker given but [cache].enabled = false in pylon.toml; \
             no cache handle to attach to, so there's nothing to invalidate"
        );
    }

    // Said out loud, not just documented at the top of this module: every
    // other worker announces itself on startup, so a schema with signals and
    // no line about them reads exactly like a worker that was silently
    // skipped. It isn't — it can't run here at all.
    if !schema.types.iter().all(|t| t.signals.is_empty()) {
        eprintln!(
            "pylon-server: signal dispatcher NOT started — it holds live references to \
             @pylon.signal handlers, which only exist in a Python process. Run \
             `pylon worker start` alongside this server to dispatch signals."
        );
    }

    set
}

/// Runs the per-database workers for every named `[database.<name>]`
/// connection, one supervising task each.
///
/// A named connection is usually a clone that comes and goes, so it never
/// holds up startup: until it can be reached and has a schema snapshot, its
/// supervisor waits and tries again; when one of its workers stops (the
/// database dropped or recreated), the rest are stopped too and the set is
/// started over against a freshly read schema.
///
/// `cache` is the one handle every connection's client shares; each
/// connection's invalidation worker evicts only that database's entries.
pub fn spawn_named(config: &Config, cache: Option<Arc<pylon_cache::Cache>>, toggles: WorkerToggles) -> JoinSet<()> {
    let mut set = JoinSet::new();
    for (name, db) in &config.connections {
        if name == "default" {
            continue;
        }
        set.spawn(supervise(
            name.clone(),
            db.clone(),
            config.clone(),
            cache.clone(),
            toggles,
        ));
    }
    set
}

async fn supervise(
    name: String,
    db: DatabaseConfig,
    config: Config,
    cache: Option<Arc<pylon_cache::Cache>>,
    toggles: WorkerToggles,
) {
    let tag = format!("[{name}] ");
    let mut waiting = false;
    loop {
        match read_schema(&db).await {
            Err(e) => {
                if !waiting {
                    eprintln!("pylon-server: {tag}workers waiting for the database: {e}");
                    waiting = true;
                }
            }
            Ok(schema) => {
                waiting = false;
                let mut workers = JoinSet::new();
                database_workers(&mut workers, &schema, &config, &db, &tag, cache.as_ref(), toggles);
                if workers.is_empty() {
                    return;
                }
                workers.join_next().await;
                eprintln!("pylon-server: {tag}a worker stopped; restarting this connection's workers");
                workers.shutdown().await;
            }
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// The connection's schema snapshot, read over a connection of its own so
/// a database recreated since the last attempt is read afresh.
async fn read_schema(db: &DatabaseConfig) -> pylon_client::Result<SchemaDescriptor> {
    pylon_client::Client::builder(db.dsn_string())
        .max_pool_size(1)
        .build()?
        .schema()
        .await
}

/// The workers each database needs for itself: its vector and search
/// indexes, partition maintenance, and invalidating its entries in the
/// shared cache. `tag` names a named connection in the log lines (empty
/// for the base).
fn database_workers(
    set: &mut JoinSet<()>,
    schema: &SchemaDescriptor,
    config: &Config,
    db: &DatabaseConfig,
    tag: &str,
    cache: Option<&Arc<pylon_cache::Cache>>,
    toggles: WorkerToggles,
) {
    let dsn = db.dsn_string();

    if toggles.cache == Some(false) {
        if cache.is_some() {
            eprintln!("pylon-server: {tag}CacheInvalidationWorker disabled (--disable-cache-worker)");
        }
    } else if let Some(cache) = cache {
        eprintln!(
            "pylon-server: {tag}CacheInvalidationWorker started (shared cache)  channel={}",
            pylon_workers::CACHE_NOTIFY_CHANNEL
        );
        let (dsn, cache, tag) = (dsn.clone(), cache.clone(), tag.to_string());
        set.spawn(async move {
            match CacheInvalidationWorker::connect_with_cache(&dsn, cache).await {
                Ok(worker) => worker.run().await,
                Err(e) => eprintln!("pylon-server: {tag}failed to start CacheInvalidationWorker: {e}"),
            }
        });
    }

    if toggles.vector == Some(false) {
        eprintln!("pylon-server: {tag}VectorIndexWorker disabled (--disable-vector-worker)");
    } else {
        let providers = build_providers(schema, config);
        if !providers.is_empty() {
            match VectorIndexWorker::new(schema.clone(), providers) {
                Ok(worker) => {
                    eprintln!("pylon-server: {tag}VectorIndexWorker started");
                    spawn_index_worker(set, dsn.clone(), worker, format!("{tag}VectorIndexWorker"));
                }
                Err(e) => eprintln!("pylon-server: {tag}failed to start VectorIndexWorker: {e}"),
            }
        }
    }

    if toggles.search == Some(false) {
        eprintln!("pylon-server: {tag}search index workers disabled (--disable-search-worker)");
    } else {
        let want_opensearch = schema.types.iter().any(|t| {
            t.search_indexes
                .iter()
                .any(|si| si.backend == SearchBackend::OpenSearch)
        });
        let want_meilisearch = schema.types.iter().any(|t| {
            t.search_indexes
                .iter()
                .any(|si| si.backend == SearchBackend::Meilisearch)
        });

        let prefix = db.search_index_prefix.clone();
        if want_opensearch {
            match config.search.get("default") {
                None => eprintln!(
                    "pylon-server: {tag}SearchIndex(backend=OpenSearch) declared but no [search] config found; skipping"
                ),
                Some(search_cfg) => {
                    let base_url = format!("http://{}:{}", search_cfg.host, search_cfg.port);
                    let auth = search_cfg.user.as_deref().zip(search_cfg.password.as_deref());
                    match OpenSearchClient::new(&base_url, auth, SEARCH_TIMEOUT) {
                        Ok(client) => {
                            eprintln!(
                                "pylon-server: {tag}OpenSearchWorker started  base_url={base_url}{}",
                                prefix_note(&prefix)
                            );
                            let worker = SearchIndexWorker::new(schema.clone(), client, "OpenSearch")
                                .with_index_prefix(prefix.clone());
                            spawn_index_worker(set, dsn.clone(), worker, format!("{tag}OpenSearchWorker"));
                        }
                        Err(e) => eprintln!("pylon-server: {tag}failed to start OpenSearchWorker: {e}"),
                    }
                }
            }
        }

        if want_meilisearch {
            match config.search.get("default") {
                None => eprintln!(
                    "pylon-server: {tag}SearchIndex(backend=Meilisearch) declared but no [search] config found; skipping"
                ),
                Some(search_cfg) => {
                    let base_url = format!("http://{}:{}", search_cfg.host, search_cfg.port);
                    match MeilisearchClient::new(&base_url, search_cfg.api_key.as_deref(), SEARCH_TIMEOUT) {
                        Ok(client) => {
                            eprintln!(
                                "pylon-server: {tag}MeilisearchWorker started  base_url={base_url}{}",
                                prefix_note(&prefix)
                            );
                            let worker = SearchIndexWorker::new(schema.clone(), client, "Meilisearch")
                                .with_index_prefix(prefix.clone());
                            spawn_index_worker(set, dsn.clone(), worker, format!("{tag}MeilisearchWorker"));
                        }
                        Err(e) => eprintln!("pylon-server: {tag}failed to start MeilisearchWorker: {e}"),
                    }
                }
            }
        }
    }

    // Partition maintenance: only started when the schema actually declares
    // a partitioned type, so an ordinary schema pays nothing for it.
    if schema.types.iter().any(|t| t.partition.is_some()) {
        let tag = tag.to_string();
        eprintln!("pylon-server: {tag}PartitionMaintenanceWorker started");
        set.spawn(async move {
            if let Err(e) =
                pylon_workers::run_partition_maintenance(&dsn, pylon_workers::DEFAULT_MAINTENANCE_INTERVAL).await
            {
                eprintln!("pylon-server: {tag}PartitionMaintenanceWorker exited: {e}");
            }
        });
    }
}

fn prefix_note(prefix: &Option<String>) -> String {
    prefix
        .as_deref()
        .map(|p| format!("  index_prefix={p}"))
        .unwrap_or_default()
}

fn spawn_index_worker<P>(set: &mut JoinSet<()>, dsn: String, worker: P, label: String)
where
    P: pylon_workers::index_worker::BatchProcessor + 'static,
{
    set.spawn(async move {
        if let Err(e) = pylon_workers::index_worker::run(&dsn, BATCH_SIZE, POLL_INTERVAL, worker).await {
            eprintln!("pylon-server: {label} exited: {e}");
        }
    });
}

/// Mirrors `worker.py::_build_providers` — resolves each schema
/// `VectorIndex`'s `[models.*]` entry (falling back to `[models.default]`,
/// like the Python original), logging and skipping any index with no
/// matching config rather than failing the whole worker set.
fn build_providers(schema: &SchemaDescriptor, config: &Config) -> HashMap<(String, Option<String>), ProviderConfig> {
    let mut providers = HashMap::new();
    for t in &schema.types {
        for vi in &t.vector_indexes {
            let type_name = format!("{}::{}", t.module, t.name);
            let Some(model_cfg) = config.models.get(&vi.model).or_else(|| config.models.get("default")) else {
                eprintln!(
                    "pylon-server: no [models.{}] entry in pylon.toml for {type_name} (index={}); skipping",
                    vi.model,
                    vi.index_name.as_deref().unwrap_or("<default>")
                );
                continue;
            };
            providers.insert(
                (type_name, vi.index_name.clone()),
                ProviderConfig {
                    api_style: match model_cfg.api_style {
                        ApiStyle::OpenAi => "openai".to_string(),
                        ApiStyle::Anthropic => "anthropic".to_string(),
                    },
                    api_url: model_cfg.api_url.clone(),
                    model: model_cfg.model.clone(),
                    api_key: model_cfg.secret.clone(),
                },
            );
        }
    }
    providers
}
