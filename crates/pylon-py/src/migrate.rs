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

//! pyo3 bindings over `pylon_core::migrate` — the Rust-executed half of
//! `pylon migration apply` (advisory lock, tracking tables, per-migration
//! step execution). `pylon.cli.commands.migrations`'s Python `_apply` still
//! owns the outer loop (chain resolution, `--to` targeting, `click.echo`
//! progress output) and calls these primitives per migration, the same
//! shape `pgcon.rs`'s bindings already established for plain queries.

use std::sync::Arc;

use pyo3::prelude::*;
use tokio::sync::Mutex as AsyncMutex;

use pylon_core::migrate as core_migrate;

use crate::MigrationFile;
use crate::pgcon::{PgconPool, pgcon_err};

fn migrate_err(err: core_migrate::MigrateError) -> PyErr {
    match err {
        core_migrate::MigrateError::Integrity(e) => pyo3::exceptions::PyValueError::new_err(e.to_string()),
        core_migrate::MigrateError::Db(e) => pgcon_err(e),
        // Two migrations sharing one ID is a broken migration set, not a
        // database fault — same class as an integrity mismatch.
        e @ core_migrate::MigrateError::IdCollision { .. } => pyo3::exceptions::PyValueError::new_err(e.to_string()),
    }
}

#[pyfunction]
fn migration_ensure_internal_schema<'py>(py: Python<'py>, pool: &PgconPool) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        core_migrate::ensure_internal_schema(&pool).await.map_err(migrate_err)
    })
}

/// Classifies this database's internal `_pylon` schema against what this
/// build expects, as `(is_fatal, message)` — `message` is `None` when there
/// is nothing to report (a current database, or one no migration has ever
/// run against). Returned as a plain pair rather than a mirrored enum
/// class: the caller only ever branches on `is_fatal` and shows `message`.
#[pyfunction]
fn migration_check_internal_schema<'py>(py: Python<'py>, pool: &PgconPool) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        let state = core_migrate::check_internal_schema(&pool).await.map_err(migrate_err)?;
        Ok((state.is_fatal(), state.message()))
    })
}

/// Returns every `_pylon."Migrations"` row as `(id, onto, db_state,
/// schema_state, applied)` tuples — `applied` is `applied_at IS NOT NULL`;
/// `db_state` and `schema_state` are raw JSON snapshot text (or `None`),
/// ready for `db_state_from_json`/`SchemaDescriptor.from_json`
/// respectively. `filename` isn't included — nothing in this codebase
/// reads it once a row exists.
#[pyfunction]
fn migration_read_tracking<'py>(py: Python<'py>, pool: &PgconPool) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        let tracking = core_migrate::read_tracking(&pool).await.map_err(migrate_err)?;
        Ok(tracking
            .into_iter()
            .map(|r| (r.id, r.onto, r.db_state, r.schema_state, r.applied))
            .collect::<Vec<_>>())
    })
}

/// Computes the tip ID from `(id, onto, db_state, schema_state, applied)`
/// tracking rows (the one with no descendant) — a pure function, no I/O.
#[pyfunction]
fn migration_applied_tip(tracking: Vec<(String, String, Option<String>, Option<String>, bool)>) -> Option<String> {
    let rows: Vec<core_migrate::TrackingRow> = tracking
        .into_iter()
        .map(
            |(id, onto, db_state, schema_state, applied)| core_migrate::TrackingRow {
                id,
                onto,
                db_state,
                schema_state,
                applied,
            },
        )
        .collect();
    core_migrate::applied_tip(&rows)
}

/// Carries a database that applied a squash's constituents onto the
/// squashed migration itself — records it applied and drops the rows of the
/// migrations it replaced, in one transaction. See
/// `pylon_core::migrate::record_squash_backfill`.
#[pyfunction]
fn migration_record_squash_backfill<'py>(
    py: Python<'py>,
    pool: &PgconPool,
    id: String,
    onto: String,
    filename: String,
    replaced: Vec<String>,
) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        core_migrate::record_squash_backfill(&pool, &id, &onto, &filename, &replaced)
            .await
            .map_err(migrate_err)
    })
}

/// Tracking rows, as `(id, filename)`, for migrations that are not applied
/// and that none of `known_ids` names — see
/// `pylon_core::migrate::unknown_rows`.
#[pyfunction]
fn migration_unknown_rows<'py>(
    py: Python<'py>,
    pool: &PgconPool,
    known_ids: Vec<String>,
) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        core_migrate::unknown_rows(&pool, &known_ids).await.map_err(migrate_err)
    })
}

/// Deletes tracking rows by ID, returning how many went — never an applied
/// one.
#[pyfunction]
fn migration_forget_unapplied<'py>(py: Python<'py>, pool: &PgconPool, ids: Vec<String>) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        core_migrate::forget_unapplied(&pool, &ids).await.map_err(migrate_err)
    })
}

/// Records the diff baseline a freshly created migration reaches, on a row
/// that stays unapplied until `apply` stamps it. Passing neither snapshot
/// marks the baseline as unknown — see `pylon_core::migrate::record_baseline`.
#[pyfunction]
#[pyo3(signature = (pool, id, onto, filename, db_state=None, schema_state=None))]
fn migration_record_baseline<'py>(
    py: Python<'py>,
    pool: &PgconPool,
    id: String,
    onto: String,
    filename: String,
    db_state: Option<String>,
    schema_state: Option<String>,
) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        let state = db_state.as_deref().zip(schema_state.as_deref());
        core_migrate::record_baseline(&pool, &id, &onto, &filename, state)
            .await
            .map_err(migrate_err)
    })
}

/// Applies one migration's steps in order (resuming from recorded progress,
/// running dev-mode savepoint retry when `dev_mode` is set) — see
/// `pylon_core::migrate::apply_one`.
#[pyfunction]
fn migration_apply_one<'py>(
    py: Python<'py>,
    pool: &PgconPool,
    m: &MigrationFile,
    dev_mode: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    let migration = m.inner.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        core_migrate::apply_one(&pool, &migration, dev_mode)
            .await
            .map_err(migrate_err)
    })
}

/// A held advisory-lock connection — see `pylon_core::migrate::advisory_lock`
/// for why the lock and its release must share one connection. `unlock`
/// takes the inner connection, so a second call fails cleanly instead of
/// reusing an already-released handle.
#[pyclass(module = "pylon._core")]
struct MigrationLock {
    inner: Arc<AsyncMutex<Option<pylon_pgcon::PgConnection>>>,
}

#[pymethods]
impl MigrationLock {
    fn unlock<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = self.inner.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let conn = inner
                .lock()
                .await
                .take()
                .ok_or_else(|| pyo3::exceptions::PyRuntimeError::new_err("migration lock already released"))?;
            core_migrate::advisory_unlock(conn).await.map_err(migrate_err)
        })
    }
}

/// Blocks until the migration advisory lock is acquired.
#[pyfunction]
fn migration_advisory_lock<'py>(py: Python<'py>, pool: &PgconPool) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        let conn = core_migrate::advisory_lock(&pool).await.map_err(migrate_err)?;
        Ok(MigrationLock {
            inner: Arc::new(AsyncMutex::new(Some(conn))),
        })
    })
}

/// Attempts to acquire the migration advisory lock without blocking;
/// returns `None` if another `apply` already holds it.
#[pyfunction]
fn migration_try_advisory_lock<'py>(py: Python<'py>, pool: &PgconPool) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        match core_migrate::try_advisory_lock(&pool).await.map_err(migrate_err)? {
            Some(conn) => Ok(Some(MigrationLock {
                inner: Arc::new(AsyncMutex::new(Some(conn))),
            })),
            None => Ok(None),
        }
    })
}

/// Upserts the process-wide schema snapshot (`_pylon."Schema"`) every
/// client fetches at startup instead of `.pylon/schema.json` — called by
/// `apply` after a migration lands and by `watch` after a dev-mode sync.
/// `written_by` is a `_pylon."SchemaWriter"` label — `"Apply"` or
/// `"Watch"`; anything else is a `ValueError`.
#[pyfunction]
#[pyo3(signature = (pool, snapshot_json, written_by, written_onto=None))]
fn migration_write_schema_snapshot<'py>(
    py: Python<'py>,
    pool: &PgconPool,
    snapshot_json: String,
    written_by: &str,
    written_onto: Option<String>,
) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    let written_by = core_migrate::SchemaWriter::parse(written_by)
        .ok_or_else(|| pyo3::exceptions::PyValueError::new_err(format!("unknown schema writer {written_by:?}")))?;
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        core_migrate::write_schema_snapshot(&pool, &snapshot_json, written_by, written_onto.as_deref())
            .await
            .map_err(migrate_err)
    })
}

/// Points the schema snapshot at a different migration, leaving the
/// snapshot and the record of who wrote it alone — what a squash backfill
/// needs, since `written_onto` named one of the migrations it replaced.
/// Returns whether there was a snapshot to re-point.
#[pyfunction]
fn migration_retarget_schema_snapshot<'py>(
    py: Python<'py>,
    pool: &PgconPool,
    written_onto: String,
) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        core_migrate::retarget_schema_snapshot(&pool, &written_onto)
            .await
            .map_err(migrate_err)
    })
}

/// Who last wrote `_pylon."Schema"`, as `(written_by, written_onto)` — or
/// `None` when no command ever has. `written_by` is `None` on a row written
/// before Pylon tracked this.
#[pyfunction]
fn migration_read_schema_origin<'py>(py: Python<'py>, pool: &PgconPool) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        let origin = core_migrate::read_schema_origin(&pool).await.map_err(migrate_err)?;
        Ok(origin.map(|o| (o.written_by.map(|w| w.as_str()), o.written_onto)))
    })
}

/// Reads the current schema snapshot back — `None` if neither `migration
/// apply` nor `watch` has ever run against this database. Pair with
/// `SchemaDescriptor.from_json` to install the *migrated* schema as the
/// query-compilation singleton (`pylon.query._set_schema`), rather than
/// trusting whatever `pylon.finalize()` built from the current `.py` files —
/// see `pylon.finalize()`'s own doc comment for why those can differ.
#[pyfunction]
fn migration_read_schema_snapshot<'py>(py: Python<'py>, pool: &PgconPool) -> PyResult<Bound<'py, PyAny>> {
    let pool = pool.inner.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        core_migrate::read_schema_snapshot(&pool).await.map_err(migrate_err)
    })
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(migration_ensure_internal_schema, m)?)?;
    m.add_function(wrap_pyfunction!(migration_check_internal_schema, m)?)?;
    m.add_function(wrap_pyfunction!(migration_read_tracking, m)?)?;
    m.add_function(wrap_pyfunction!(migration_applied_tip, m)?)?;
    m.add_function(wrap_pyfunction!(migration_record_baseline, m)?)?;
    m.add_function(wrap_pyfunction!(migration_record_squash_backfill, m)?)?;
    m.add_function(wrap_pyfunction!(migration_unknown_rows, m)?)?;
    m.add_function(wrap_pyfunction!(migration_forget_unapplied, m)?)?;
    m.add_function(wrap_pyfunction!(migration_apply_one, m)?)?;
    m.add_function(wrap_pyfunction!(migration_advisory_lock, m)?)?;
    m.add_function(wrap_pyfunction!(migration_try_advisory_lock, m)?)?;
    m.add_function(wrap_pyfunction!(migration_write_schema_snapshot, m)?)?;
    m.add_function(wrap_pyfunction!(migration_read_schema_snapshot, m)?)?;
    m.add_function(wrap_pyfunction!(migration_read_schema_origin, m)?)?;
    m.add_function(wrap_pyfunction!(migration_retarget_schema_snapshot, m)?)?;
    m.add_class::<MigrationLock>()?;
    Ok(())
}
