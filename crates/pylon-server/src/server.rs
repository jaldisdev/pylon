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

//! The hyper server itself — `pub fn run` is the sole entry point, meant to
//! be called from a standalone `pylon-server` binary rather than through
//! Python. Builds its own Tokio runtime; no Python event loop involved
//! anywhere in this crate.
//!
//! HTTP/2 support is via `hyper-util`'s auto H1/H2 connection builder —
//! cleartext only (h2c), matching this project's existing no-TLS-anywhere
//! posture (`pylon-pgcon` has no TLS support either, by the same
//! reasoning: nothing in this codebase terminates TLS itself today).

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;

use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoBuilder;
use tokio::net::TcpListener;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::json::not_found;
use crate::state::AppState;
use crate::workers::WorkerToggles;

/// Builds a fresh multi-threaded Tokio runtime and blocks on `serve` until
/// Ctrl+C; nothing here depends on pyo3 or a Python event loop.
/// `static_dir` is an optional on-disk override for the frontend build,
/// otherwise served from the assets embedded into the binary at compile
/// time (see `static_files::STATIC_DIR`) — `None` is the common case.
pub fn run(config: Config, static_dir: Option<PathBuf>, worker_toggles: WorkerToggles, no_http: bool) -> Result<()> {
    let rt =
        tokio::runtime::Runtime::new().map_err(|e| Error::Invalid(format!("failed to start Tokio runtime: {e}")))?;
    rt.block_on(serve(config, static_dir, worker_toggles, no_http))
}

async fn serve(
    config: Config,
    static_dir: Option<PathBuf>,
    worker_toggles: WorkerToggles,
    no_http: bool,
) -> Result<()> {
    let addr = format!("{}:{}", config.webserver.host, config.webserver.port);
    let state = Arc::new(AppState::new(config, static_dir)?);

    // Eagerly connect the base ("default"/"main") connection at startup, so
    // a bad DSN/host/credentials fails the whole server immediately rather
    // than on the first request that happens to touch it; every other
    // named connection still connects lazily on first use, same as before.
    // The resulting `SchemaDescriptor` is also what decides which
    // background workers to spawn (`workers::spawn`).
    let main_client = state
        .resolve_client("main")
        .await
        .map_err(|e| Error::Invalid(format!("failed to connect base [database] connection: {e}")))?
        .ok_or_else(|| Error::Invalid("no [database] connection configured".to_string()))?;
    // Check the internal `_pylon` schema before starting anything that
    // depends on it. Deliberately a *check*, not an upgrade: during a
    // rolling deploy old and new binaries run side by side, and a pod that
    // silently migrated shared internal structures on startup would change
    // them at whatever moment it happened to restart, for every other pod
    // at once. `pylon migration apply` stays the only writer.
    //
    // Refusing here is what turns "the index workers fail every claim
    // against a column that was never added" into a startup error naming
    // the command that fixes it.
    if let Some(db) = state.config.connections.get("default") {
        let pool = pylon_pgcon::PgPool::connect(&db.dsn_string(), 1)
            .await
            .map_err(|e| Error::Invalid(format!("failed to connect for the internal schema check: {e}")))?;
        let internal = pylon_core::migrate::check_internal_schema(&pool)
            .await
            .map_err(|e| Error::Invalid(format!("failed to read the internal schema version: {e}")))?;
        if let Some(message) = internal.message() {
            if internal.is_fatal() {
                return Err(Error::Invalid(message));
            }
            eprintln!("pylon-server: {message}");
        }
    }

    let main_schema = main_client
        .schema()
        .await
        .map_err(|e| Error::Invalid(format!("failed to load the schema snapshot: {e}")))?;
    let mut worker_handles = match state.config.connections.get("default") {
        Some(db) => crate::workers::spawn(&main_schema, &state.config, db, state.cache.clone(), worker_toggles),
        None => tokio::task::JoinSet::new(),
    };
    let mut named_worker_handles = crate::workers::spawn_named(&state.config, state.cache.clone(), worker_toggles);

    // `--no-http`: skip binding a port entirely — just run the background
    // workers spawned above and block until Ctrl+C, for a pure worker
    // container with no API/UI surface at all (the counterpart to
    // `--disable-*-worker`, which keeps HTTP but skips specific workers).
    if no_http {
        eprintln!("pylon-server: HTTP server disabled (--no-http); running workers only");
        tokio::signal::ctrl_c()
            .await
            .map_err(|e| Error::Invalid(format!("failed to listen for ctrl-c: {e}")))?;
        eprintln!("pylon-server: shutting down");
        worker_handles.abort_all();
        named_worker_handles.abort_all();
        return Ok(());
    }

    let listener = TcpListener::bind(&addr)
        .await
        .map_err(|e| Error::Invalid(format!("failed to bind {addr}: {e}")))?;
    eprintln!("pylon-server: listening on {addr}");

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(v) => v,
                    Err(e) => {
                        eprintln!("pylon-server: accept error: {e}");
                        continue;
                    }
                };
                let io = TokioIo::new(stream);
                let state = state.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |req| {
                        let state = state.clone();
                        async move { Ok::<_, Infallible>(route(req, state).await) }
                    });
                    if let Err(err) = AutoBuilder::new(TokioExecutor::new()).serve_connection(io, service).await {
                        eprintln!("pylon-server: connection error: {err}");
                    }
                });
            }
            _ = tokio::signal::ctrl_c() => {
                eprintln!("pylon-server: shutting down");
                // Cancel every background worker task before returning.
                worker_handles.abort_all();
                named_worker_handles.abort_all();
                return Ok(());
            }
        }
    }
}

/// Splits `"/api/<connection>/<rest>"` into `(connection, "/<rest>")`.
/// `None` for anything that
/// isn't at least `/api/<segment>/<segment>`, including the bare
/// process-level routes (`/api/connections`, `/api/models`, ...), which
/// have no connection segment to split off at all.
fn split_connection_path(path: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 4 || !parts[0].is_empty() || parts[1] != "api" || parts[2].is_empty() {
        return None;
    }
    Some((parts[2].to_string(), format!("/{}", parts[3..].join("/"))))
}

/// Top-level route dispatch.
async fn route(req: Request<Incoming>, state: Arc<AppState>) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    // Liveness only, no database round trip, so a failed probe means
    // something a restart can fix. Whether the database is reachable is
    // `/metrics`' pool gauges.
    if (method == Method::GET || method == Method::HEAD) && path == "/health" {
        return crate::json::json_response(
            StatusCode::OK,
            &serde_json::json!({"status": "ok", "version": env!("CARGO_PKG_VERSION")}),
        );
    }
    if method == Method::GET && path == "/metrics" && state.config.metrics.enabled {
        state.record_pool_metrics();
        state.record_outbox_metrics().await;
        return crate::json::text_response(
            StatusCode::OK,
            "text/plain; version=0.0.4; charset=utf-8",
            pylon_workers::metrics::render(),
        );
    }
    // Unprefixed aliases for the base connection's own schema/globals, kept
    // for callers written before these became per-connection.
    if method == Method::GET && path == "/api/schema" {
        return crate::routes::handle_schema(state.clone(), "main").await;
    }
    if method == Method::GET && path == "/api/globals" {
        return crate::routes::handle_globals(state.clone(), "main").await;
    }
    if method == Method::GET && path == "/api/connections" {
        return crate::routes::handle_connections(&state);
    }
    if method == Method::GET && path == "/api/models" {
        return crate::routes::handle_models(&state);
    }
    if method == Method::GET && path == "/api/config-options" {
        return crate::routes::handle_config_options();
    }

    if let Some((connection, rest)) = split_connection_path(&path) {
        if method == Method::GET && rest == "/schema" {
            return crate::routes::handle_schema(state.clone(), &connection).await;
        }
        if method == Method::GET && rest == "/globals" {
            return crate::routes::handle_globals(state.clone(), &connection).await;
        }
        if method == Method::GET && rest == "/stats" {
            return crate::routes::handle_stats(state.clone(), &connection).await;
        }
        if method == Method::POST && rest == "/query" {
            return match crate::json::read_json_body(req).await {
                Ok(body) => crate::routes::handle_query(state.clone(), &connection, body).await,
                Err(e) => {
                    crate::json::json_response(StatusCode::BAD_REQUEST, &serde_json::json!({"error": e.to_string()}))
                }
            };
        }
        if method == Method::POST && rest == "/analyze" {
            return match crate::json::read_json_body(req).await {
                Ok(body) => crate::routes::handle_analyze(state.clone(), &connection, body).await,
                Err(e) => {
                    crate::json::json_response(StatusCode::BAD_REQUEST, &serde_json::json!({"error": e.to_string()}))
                }
            };
        }
        if method == Method::POST && rest == "/ai/chat" {
            return match crate::json::read_json_body(req).await {
                Ok(body) => crate::ai_chat::handle_ai_chat(state.clone(), &connection, body).await,
                Err(e) => {
                    crate::json::json_response(StatusCode::BAD_REQUEST, &serde_json::json!({"error": e.to_string()}))
                }
            };
        }
    }

    if state.config.ui.enabled {
        return crate::static_files::serve(&path, state.static_dir_override()).await;
    }
    not_found()
}
