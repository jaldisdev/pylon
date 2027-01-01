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

//! Live-Postgres integration tests for `pylon-client` — same harness
//! convention as `pylon-core/tests/live_execution_*.rs`: `#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]`d,
//! run explicitly against a real Postgres via `PYLON_PGCON_TEST_DSN`
//! (required — no hardcoded fallback).
//!
//! Each test gets its own nanos-suffixed module/schema (mirrors
//! `pylon-core/tests/common/mod.rs`'s `unique_module`) so nothing needs
//! manual cleanup and concurrent `cargo test` runs never collide.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use pylon_client::{Client, DecodedValue, Isolation, Value};
use pylon_core::export::export_schema;
use pylon_core::schema::{
    ChannelDescriptor, ChannelPayload, PropertyDescriptor, SchemaDescriptor, TriggerDescriptor, TypeDescriptor,
};

fn test_dsn() -> String {
    std::env::var("PYLON_PGCON_TEST_DSN").expect("PYLON_PGCON_TEST_DSN must be set to run live-Postgres tests")
}

fn unique_module(prefix: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{nanos}_{seq}")
}

fn id_prop() -> PropertyDescriptor {
    PropertyDescriptor {
        name: "id".into(),
        pg_type: "uuid".into(),
        nullable: false,
        default_sql: Some("gen_random_uuid()".into()),
        default_pyql: None,
        description: None,
        check_constraints: vec![],
        is_exclusive: true,
        is_pk: true,
        is_readonly: true,
        rewrites: vec![],
        tuple_members: None,
        column_type: None,
    }
}

fn text_prop(name: &str) -> PropertyDescriptor {
    PropertyDescriptor {
        name: name.into(),
        pg_type: "text".into(),
        nullable: false,
        default_sql: None,
        default_pyql: None,
        description: None,
        check_constraints: vec![],
        is_exclusive: false,
        is_pk: false,
        is_readonly: false,
        rewrites: vec![],
        tuple_members: None,
        column_type: None,
    }
}

fn float_prop(name: &str) -> PropertyDescriptor {
    PropertyDescriptor {
        name: name.into(),
        pg_type: "float8".into(),
        nullable: false,
        default_sql: None,
        default_pyql: None,
        description: None,
        check_constraints: vec![],
        is_exclusive: false,
        is_pk: false,
        is_readonly: false,
        rewrites: vec![],
        tuple_members: None,
        column_type: None,
    }
}

/// One `Person { name }` type in a fresh module, plus a `default::viewer_id`
/// global — enough surface to exercise query/query_single/execute/globals/
/// transactions end to end.
fn person_schema(module: &str) -> SchemaDescriptor {
    SchemaDescriptor {
        types: vec![TypeDescriptor {
            name: "Person".into(),
            module: module.into(),
            table: "Person".into(),
            abstract_: false,
            materialized: true,
            description: None,
            parents: vec![],
            interfaces: vec![],
            bases: vec![],
            properties: vec![id_prop(), text_prop("name")],
            links: vec![],
            multilinks: vec![],
            computed: vec![],
            constraints: vec![],
            indexes: vec![],
            partition: None,
            vector_indexes: vec![],
            search_indexes: vec![],
            triggers: vec![],
            junction: false,
            signals: vec![],
        }],
        ..Default::default()
    }
}

/// Applies `schema`'s DDL against a real Postgres and writes it to
/// `_pylon."Schema"` (the same singleton row `Builder::build` fetches from —
/// see `pylon_core::migrate::write_schema_snapshot`), returning a `Client`
/// pointed at that DSN. Exercises the real DB-fetch path, not just an
/// in-memory `SchemaDescriptor`.
///
/// `_pylon."Schema"` is one row shared by the whole test DSN — unlike
/// `unique_module`'s per-test isolation, concurrent `setup`/`setup_with_cache`
/// calls race on this same row, so this file's tests must run with
/// `--test-threads=1` (or otherwise serialized), not cargo's default
/// parallelism.
async fn setup(schema: &SchemaDescriptor) -> Client {
    let ddl = export_schema(schema).unwrap();
    let pool = pylon_pgcon::PgPool::connect(&test_dsn(), 5).await.unwrap();
    pool.batch_execute("CREATE SCHEMA IF NOT EXISTS _pylon").await.unwrap();
    pylon_core::migrate::ensure_internal_schema(&pool).await.unwrap();
    // Every concrete table's DDL below includes an unconditional
    // `pylon_cache_invalidate` trigger referencing
    // `_pylon.notify_cache_invalidate()` — only `export_stdlib()` creates
    // that function, so it must run first (mirrors every other
    // `live_execution_*.rs` file's `bootstrap()` helper).
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    pool.batch_execute(&ddl).await.unwrap();
    pylon_core::migrate::write_schema_snapshot(
        &pool,
        &serde_json::to_string(schema).unwrap(),
        pylon_core::migrate::SchemaWriter::Apply,
        None,
    )
    .await
    .unwrap();

    connected(Client::builder(test_dsn()).max_pool_size(5).build().unwrap()).await
}

/// Fetches the schema snapshot now, rather than leaving it to whenever the
/// test's first query runs.
///
/// `_pylon."Schema"` holds one row for the whole database, so every `setup`
/// overwrites the previous test's snapshot. A client that reads it lazily
/// would pick up whichever test wrote last, not the module this one just
/// exported — harmless under this suite's `--test-threads=1` convention,
/// but there's no reason to leave the fixture depending on that.
async fn connected(client: Client) -> Client {
    client.ensure_connected().await.unwrap();
    client
}

/// Like `setup`, but also opts into read-through caching at a fresh temp
/// LMDB directory — for tests exercising `Builder::cache`.
async fn setup_with_cache(schema: &SchemaDescriptor) -> Client {
    let ddl = export_schema(schema).unwrap();
    let pool = pylon_pgcon::PgPool::connect(&test_dsn(), 5).await.unwrap();
    pool.batch_execute("CREATE SCHEMA IF NOT EXISTS _pylon").await.unwrap();
    pylon_core::migrate::ensure_internal_schema(&pool).await.unwrap();
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    pool.batch_execute(&ddl).await.unwrap();
    pylon_core::migrate::write_schema_snapshot(
        &pool,
        &serde_json::to_string(schema).unwrap(),
        pylon_core::migrate::SchemaWriter::Apply,
        None,
    )
    .await
    .unwrap();

    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let cache_dir = std::env::temp_dir().join(format!("pylon-client-live-test-cache-{nanos}"));

    connected(
        Client::builder(test_dsn())
            .max_pool_size(5)
            .cache(cache_dir, 10)
            .build()
            .unwrap(),
    )
    .await
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn query_and_execute_round_trip() {
    let module = unique_module("live_client_basic");
    let client = setup(&person_schema(&module)).await;

    client
        .execute(
            &format!("insert {module}::Person {{ name := <str>$name }}"),
            &[("name", DecodedValue::Str("Alice".into()))],
        )
        .await
        .unwrap();

    let rows = client
        .query::<Value, _>(&format!("select {module}::Person {{ name }}"), &[])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let Value::Object(person) = &rows[0] else {
        panic!("expected Object, got {:?}", rows[0])
    };
    assert_eq!(person.get("name"), Some(&Value::Str("Alice".into())));
    assert_eq!(person.type_name(), Some(format!("{module}::Person").as_str()));
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn json_names_every_field_and_runs_the_query_once() {
    let module = unique_module("live_client_json");
    let client = setup(&person_schema(&module)).await;

    // Run once: rendered from the rows the insert returned, not a second,
    // rewrapped run that would insert again.
    let inserted = client
        .query_single_json(
            &format!("select (insert {module}::Person {{ name := 'Dora' }}) {{ name }}"),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(inserted.as_deref(), Some(r#"{"name": "Dora"}"#));
    let count = client
        .query_json(&format!("select count({module}::Person)"), &[])
        .await
        .unwrap();
    assert_eq!(count, "[1]");

    // A query with a `limit` of its own.
    let limited = client
        .query_single_json(&format!("select {module}::Person {{ name }} limit 1"), &[])
        .await
        .unwrap();
    assert_eq!(limited.as_deref(), Some(r#"{"name": "Dora"}"#));
    let all = client
        .query_json(&format!("select {module}::Person {{ name }}"), &[])
        .await
        .unwrap();
    assert_eq!(all, r#"[{"name": "Dora"}]"#);
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn query_single_enforces_cardinality() {
    let module = unique_module("live_client_single");
    let client = setup(&person_schema(&module)).await;

    assert_eq!(
        client
            .query_single::<Value, _>(&format!("select {module}::Person"), &[])
            .await
            .unwrap(),
        None
    );

    client
        .execute(
            &format!("insert {module}::Person {{ name := <str>$name }}"),
            &[("name", DecodedValue::Str("Bob".into()))],
        )
        .await
        .unwrap();
    client
        .execute(
            &format!("insert {module}::Person {{ name := <str>$name }}"),
            &[("name", DecodedValue::Str("Carol".into()))],
        )
        .await
        .unwrap();

    let err = client
        .query_single::<Value, _>(&format!("select {module}::Person"), &[])
        .await
        .unwrap_err();
    assert!(
        matches!(err, pylon_client::Error::ResultCardinality { got: 2 }),
        "got: {err:?}"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn globals_fill_the_dunder_global_param_slot() {
    let mut schema = person_schema(&unique_module("live_client_globals"));
    schema.globals.push(pylon_core::schema::GlobalDescriptor {
        name: "viewer_name".into(),
        module: schema.types[0].module.clone(),
        scalar_type: "text".into(),
        required: false,
        default_expr: None,
        computed_expr: None,
    });
    let module = schema.types[0].module.clone();
    let client = setup(&schema).await;

    let authed = client.with_globals([(format!("{module}::viewer_name"), DecodedValue::Str("Dave".into()))]);
    let rows = authed
        .query::<Value, _>("select global viewer_name", &[])
        .await
        .unwrap();
    assert_eq!(rows, vec![Value::Str("Dave".into())]);

    // A sibling view without the global sees it as unset (NULL).
    let rows = client
        .query::<Value, _>("select global viewer_name", &[])
        .await
        .unwrap();
    assert_eq!(rows, vec![Value::Null]);
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn transaction_commits_on_success() {
    let module = unique_module("live_client_tx");
    let client = setup(&person_schema(&module)).await;

    client
        .transaction(Isolation::Serializable, |tx| {
            let module = module.clone();
            Box::pin(async move {
                tx.execute(
                    &format!("insert {module}::Person {{ name := <str>$name }}"),
                    &[("name", DecodedValue::Str("Erin".into()))],
                )
                .await
            })
        })
        .await
        .unwrap();

    let rows = client
        .query::<Value, _>(&format!("select {module}::Person {{ name }}"), &[])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn transaction_rolls_back_on_error_and_does_not_retry_non_retriable_errors() {
    let module = unique_module("live_client_tx_rollback");
    let client = setup(&person_schema(&module)).await;

    let mut attempts = 0;
    let result: Result<(), pylon_client::Error> = client
        .transaction(Isolation::Serializable, |tx| {
            attempts += 1;
            let module = module.clone();
            Box::pin(async move {
                tx.execute(
                    &format!("insert {module}::Person {{ name := <str>$name }}"),
                    &[("name", DecodedValue::Str("Frank".into()))],
                )
                .await?;
                // An unknown link name is a compile error — not retriable —
                // so the whole transaction (including the insert above)
                // must roll back, and the loop must not retry.
                tx.execute(&format!("select {module}::Person.nonexistent_link"), &[])
                    .await
            })
        })
        .await;

    assert!(result.is_err());
    assert_eq!(attempts, 1, "a non-retriable error must not be retried");

    let rows = client
        .query::<Value, _>(&format!("select {module}::Person"), &[])
        .await
        .unwrap();
    assert!(rows.is_empty(), "the insert must have been rolled back, got: {rows:?}");
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_body_returning_rollback_sees_its_own_writes_and_leaves_nothing_behind() {
    let module = unique_module("live_client_tx_deliberate_rollback");
    let client = setup(&person_schema(&module)).await;

    let mut attempts = 0;
    let committed: Option<()> = client
        .transaction_opt(Isolation::Serializable, |tx| {
            attempts += 1;
            let module = module.clone();
            Box::pin(async move {
                tx.execute(
                    &format!("insert {module}::Person {{ name := <str>$name }}"),
                    &[("name", DecodedValue::Str("Ghost".into()))],
                )
                .await?;
                // The write is visible to the transaction that made it ...
                let seen = tx
                    .query::<Value, _>(&format!("select {module}::Person {{ name }}"), &[])
                    .await?;
                assert_eq!(seen.len(), 1);
                Err(pylon_client::Error::Rollback)
            })
        })
        .await
        .unwrap();

    // ... and nowhere else. A deliberate abort is an outcome, not an error,
    // and must not burn the attempt budget re-running the body.
    assert!(committed.is_none());
    assert_eq!(attempts, 1, "a deliberate rollback must not be retried");

    let rows = client
        .query::<Value, _>(&format!("select {module}::Person"), &[])
        .await
        .unwrap();
    assert!(rows.is_empty(), "the insert must have been rolled back, got: {rows:?}");
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn rollback_still_propagates_as_an_error_through_plain_transaction() {
    let module = unique_module("live_client_tx_rollback_err");
    let client = setup(&person_schema(&module)).await;

    let result: Result<(), pylon_client::Error> = client
        .transaction(Isolation::Serializable, |tx| {
            let module = module.clone();
            Box::pin(async move {
                tx.execute(
                    &format!("insert {module}::Person {{ name := <str>$name }}"),
                    &[("name", DecodedValue::Str("Ghost".into()))],
                )
                .await?;
                Err(pylon_client::Error::Rollback)
            })
        })
        .await;

    // `transaction` has no `T` to invent, so the sentinel comes back as an
    // error the caller can recognise — `transaction_opt` is the variant
    // that folds it into `Ok(None)`.
    let err = result.expect_err("Rollback must reach the caller here");
    assert!(err.is_rollback());
    assert!(!err.is_retriable());

    let rows = client
        .query::<Value, _>(&format!("select {module}::Person"), &[])
        .await
        .unwrap();
    assert!(rows.is_empty(), "the insert must have been rolled back, got: {rows:?}");
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn cached_query_serves_stale_data_until_something_else_invalidates_it() {
    let module = unique_module("live_client_cache");
    let client = setup_with_cache(&person_schema(&module)).await;

    client
        .execute(
            &format!("insert {module}::Person {{ name := <str>$name }}"),
            &[("name", DecodedValue::Str("Alice".into()))],
        )
        .await
        .unwrap();

    let query = format!("select {module}::Person {{ name }}");
    let first = client.query::<Value, _>(&query, &[]).await.unwrap();
    assert_eq!(first.len(), 1);
    let Value::Object(person) = &first[0] else {
        panic!("expected Object")
    };
    assert_eq!(person.get("name"), Some(&Value::Str("Alice".into())));

    // Mutate the underlying row directly, bypassing the cache entirely.
    client
        .raw_connection()
        .await
        .unwrap()
        .execute_typed(&format!("UPDATE \"{module}\".\"Person\" SET name = 'Mutated'"), &[])
        .await
        .unwrap();

    // No invalidation listener is running (by design — see Builder::cache's
    // docs), so the second call must still serve the stale cached value.
    let second = client.query::<Value, _>(&query, &[]).await.unwrap();
    assert_eq!(
        second, first,
        "a read-through cache hit must return the stale cached value"
    );

    // Confirm the cache actually holds an entry (not just a coincidental
    // real re-fetch that happened to match).
    let stats = client.cache_stat().unwrap().expect("cache was configured");
    assert!(stats.entry_count >= 1);

    client.cache_clear().unwrap();
    let stats_after_clear = client.cache_stat().unwrap().unwrap();
    assert_eq!(stats_after_clear.entry_count, 0);

    // After clearing the cache, the same query now genuinely re-fetches
    // and observes the mutation.
    let third = client.query::<Value, _>(&query, &[]).await.unwrap();
    let Value::Object(person) = &third[0] else {
        panic!("expected Object")
    };
    assert_eq!(person.get("name"), Some(&Value::Str("Mutated".into())));
}

// ── Client::listen() ────────────────────────────────────────────────────────

/// Waits (up to ~5s) for `listener.recv()` to yield something — a real
/// `NOTIFY` arrives on the listener's own background task asynchronously,
/// so this can't assume it's already there the instant the triggering
/// query returns (same convention `pylon-pgcon`'s own listener tests use).
async fn recv_with_timeout(listener: &mut pylon_client::ChannelListener) -> pylon_client::Result<Value> {
    tokio::time::timeout(std::time::Duration::from_secs(5), listener.recv())
        .await
        .expect("timed out waiting for a notification")
        .expect("listener closed with no notification")
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn listen_decodes_a_scalar_channel_payload() {
    let module = unique_module("live_client_listen_scalar");
    let mut schema = person_schema(&module);
    schema.types[0].triggers = vec![TriggerDescriptor {
        on: 1, // On::Insert
        timing: "After".into(),
        handler: "select notify(Pings, __new__.name)".into(),
    }];
    schema.channels = vec![ChannelDescriptor {
        name: "Pings".into(),
        module: module.clone(),
        wire_name: format!("{module}__pings"),
        payload: ChannelPayload::Scalar("text".into()),
        description: None,
    }];
    let client = setup(&schema).await;

    let mut listener = client.listen("Pings").await.unwrap();
    client
        .execute(
            &format!("insert {module}::Person {{ name := <str>$name }}"),
            &[("name", DecodedValue::Str("gadget".into()))],
        )
        .await
        .unwrap();

    assert_eq!(
        recv_with_timeout(&mut listener).await.unwrap(),
        Value::Str("gadget".to_string())
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn listen_decodes_a_type_channel_payload_as_the_rows_id() {
    let module = unique_module("live_client_listen_type");
    let mut schema = person_schema(&module);
    schema.types[0].triggers = vec![TriggerDescriptor {
        on: 1, // On::Insert
        timing: "After".into(),
        handler: "select notify(PersonUpdates, __new__)".into(),
    }];
    schema.channels = vec![ChannelDescriptor {
        name: "PersonUpdates".into(),
        module: module.clone(),
        wire_name: format!("{module}__person_updates"),
        payload: ChannelPayload::Type(format!("{module}::Person")),
        description: None,
    }];
    let client = setup(&schema).await;

    let mut listener = client.listen("PersonUpdates").await.unwrap();
    client
        .execute(
            &format!("insert {module}::Person {{ name := <str>$name }}"),
            &[("name", DecodedValue::Str("gadget".into()))],
        )
        .await
        .unwrap();

    let payload = recv_with_timeout(&mut listener).await.unwrap();
    let Value::Uuid(id) = payload else {
        panic!("expected Uuid, got {payload:?}")
    };

    let rows = client
        .query::<Value, _>(&format!("select {module}::Person {{ id }}"), &[])
        .await
        .unwrap();
    let Value::Object(person) = &rows[0] else {
        panic!("expected Object")
    };
    assert_eq!(person.get("id"), Some(&Value::Uuid(id)));
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn listen_decodes_an_object_channel_payload() {
    let module = unique_module("live_client_listen_object");
    let mut schema = person_schema(&module);
    schema.types[0].properties.push(float_prop("score"));
    schema.types[0].triggers = vec![TriggerDescriptor {
        on: 1, // On::Insert
        timing: "After".into(),
        handler: "select notify(PersonReady, { name := __new__.name, score := __new__.score })".into(),
    }];
    schema.channels = vec![ChannelDescriptor {
        name: "PersonReady".into(),
        module: module.clone(),
        wire_name: format!("{module}__person_ready"),
        payload: ChannelPayload::Object(vec![("name".into(), "text".into()), ("score".into(), "float8".into())]),
        description: None,
    }];
    let client = setup(&schema).await;

    let mut listener = client.listen("PersonReady").await.unwrap();
    client
        .execute(
            &format!("insert {module}::Person {{ name := <str>$name, score := <float64>$score }}"),
            &[
                ("name", DecodedValue::Str("gadget".into())),
                ("score", DecodedValue::F64(0.75)),
            ],
        )
        .await
        .unwrap();

    let payload = recv_with_timeout(&mut listener).await.unwrap();
    let Value::Object(obj) = payload else {
        panic!("expected Object, got {payload:?}")
    };
    assert_eq!(obj.get("name"), Some(&Value::Str("gadget".to_string())));
    assert_eq!(obj.get("score"), Some(&Value::Float64(0.75)));
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn listen_raises_on_a_malformed_payload() {
    let module = unique_module("live_client_listen_malformed");
    let mut schema = person_schema(&module);
    schema.channels = vec![ChannelDescriptor {
        name: "Ids".into(),
        module: module.clone(),
        wire_name: format!("{module}__ids"),
        payload: ChannelPayload::Type(format!("{module}::Person")),
        description: None,
    }];
    let client = setup(&schema).await;

    let mut listener = client.listen("Ids").await.unwrap();

    // Bypass notify()'s own compile-time shape validation entirely — a raw
    // NOTIFY with text that isn't a valid uuid, exactly the kind of
    // mismatch `listen()` must surface as an error rather than silently
    // drop.
    client
        .raw_connection()
        .await
        .unwrap()
        .execute_typed(&format!("SELECT pg_notify('{module}__ids', 'not-a-uuid')"), &[])
        .await
        .unwrap();

    let err = recv_with_timeout(&mut listener)
        .await
        .expect_err("expected a malformed-payload error");
    assert!(matches!(err, pylon_client::Error::MalformedPayload(_)), "got: {err:?}");
}

fn decimal_prop(name: &str) -> PropertyDescriptor {
    PropertyDescriptor {
        pg_type: "numeric".into(),
        ..text_prop(name)
    }
}

/// Every value here is one a fixed 96-bit/28-place decimal carrier either
/// cannot hold or cannot hold at the scale it was written in, which is what
/// the native type being `BigDecimal` buys: `numeric` is unbounded and so is
/// this round trip.
#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn decimals_round_trip_through_a_numeric_column() {
    #[derive(Debug, pylon_client::Queryable)]
    struct Line {
        name: String,
        amount: bigdecimal::BigDecimal,
    }

    /// The pre-existing stringly-typed path, which call sites written before
    /// there was a decimal type still depend on.
    #[derive(Debug, pylon_client::Queryable)]
    struct TextLine {
        amount: String,
    }

    let module = unique_module("live_client_decimal");
    let mut schema = person_schema(&module);
    schema.types[0].properties.push(decimal_prop("amount"));
    let client = setup(&schema).await;

    for text in [
        "0.0000004",
        "-9999.001",
        "-12345",
        "0.1",
        "12.3400",
        // Wider than `rust_decimal` in both directions at once.
        "123456789012345678901234567890.123456789012345678901234567890",
    ] {
        let amount: bigdecimal::BigDecimal = text.parse().unwrap();
        client
            .execute(
                &format!("insert {module}::Person {{ name := <str>$name, amount := <decimal>$amount }}"),
                &[
                    ("name", DecodedValue::Str(text.into())),
                    ("amount", pylon_client::QueryArg::to_decoded(&amount)),
                ],
            )
            .await
            .unwrap();

        let shape = format!("select {module}::Person {{ name, amount }} filter .name = <str>$name");
        let args = [("name", DecodedValue::Str(text.into()))];

        let line: Line = client.query_required_single(&shape, &args).await.unwrap();
        assert_eq!(line.name, text);
        assert_eq!(line.amount, amount, "{text}");
        // The scale is part of the value: `12.3400` is not `12.34`.
        assert_eq!(line.amount.to_plain_string(), text, "{text}");

        let as_text: TextLine = client.query_required_single(&shape, &args).await.unwrap();
        assert_eq!(as_text.amount, text);
    }
}

/// `Issueable` as a plain abstract with no relation; `Document` and `Thread`
/// inherit it, `Note` does not; `Issue.subject` links to it with
/// `DeleteSource`.
fn abstract_target_schema(module: &str) -> SchemaDescriptor {
    use pylon_core::schema::{DeleteAction, DeleteSide, LinkDescriptor, OnDeletePolicy};

    let issueable = format!("{module}::Issueable");
    let bare = |name: &str, parents: Vec<String>, abstract_: bool| {
        let mut t = person_schema(module).types.remove(0);
        t.name = name.into();
        t.table = name.into();
        t.parents = parents;
        t.abstract_ = abstract_;
        t.materialized = !abstract_;
        if abstract_ {
            t.properties.truncate(1);
        }
        t
    };
    let mut issue = bare("Issue", vec![], false);
    issue.links.push(LinkDescriptor {
        name: "subject".into(),
        target: issueable.clone(),
        nullable: true,
        description: None,
        default_pyql: None,
        is_exclusive: false,
        is_readonly: false,
        rewrites: vec![],
        on_delete: vec![OnDeletePolicy {
            side: DeleteSide::Target,
            action: DeleteAction::DeleteSource,
        }],
        through: None,
    });
    SchemaDescriptor {
        types: vec![
            bare("Issueable", vec![], true),
            bare("Document", vec![issueable.clone()], false),
            bare("Thread", vec![issueable], false),
            bare("Note", vec![], false),
            issue,
        ],
        ..Default::default()
    }
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_link_to_an_abstract_type_reads_and_writes_every_descendant() {
    let module = unique_module("live_client_abstract_link");
    let client = setup(&abstract_target_schema(&module)).await;
    let m = module.as_str();

    client
        .execute(
            &format!(
                "insert {m}::Issue {{ name := 'about-doc', \
                 subject := (insert {m}::Document {{ name := 'd1' }}) }}"
            ),
            &[],
        )
        .await
        .unwrap();
    let thread = client
        .query_required_single::<Value, _>(&format!("select (insert {m}::Thread {{ name := 't1' }}) {{ id }}"), &[])
        .await
        .unwrap();
    let Value::Object(thread) = thread else { panic!() };
    let Some(Value::Uuid(thread_id)) = thread.get("id").cloned() else {
        panic!()
    };
    client
        .execute(
            &format!(
                "insert {m}::Issue {{ name := 'about-thread', \
                 subject := (select detached {m}::Thread filter .id = <uuid>$id limit 1) }}"
            ),
            &[("id", DecodedValue::Uuid(*thread_id.as_bytes()))],
        )
        .await
        .unwrap();

    // Each subject decodes as its own concrete type.
    let rows = client
        .query::<Value, _>(
            &format!("select {m}::Issue {{ name, subject: {{ id }} }} order by .name"),
            &[],
        )
        .await
        .unwrap();
    let subjects: Vec<Option<String>> = rows
        .iter()
        .map(|r| {
            let Value::Object(issue) = r else { panic!("{r:?}") };
            let Some(Value::Object(subject)) = issue.get("subject") else {
                panic!("{issue:?}")
            };
            subject.type_name().map(str::to_string)
        })
        .collect();
    assert_eq!(
        subjects,
        vec![Some(format!("{m}::Document")), Some(format!("{m}::Thread"))]
    );

    let names = |rows: Vec<Value>| -> Vec<String> {
        rows.iter()
            .flat_map(|r| match r {
                Value::Object(o) => match o.get("name") {
                    Some(Value::Str(s)) => vec![s.clone()],
                    Some(Value::Array(items)) => items
                        .iter()
                        .map(|i| match i {
                            Value::Str(s) => s.clone(),
                            other => panic!("{other:?}"),
                        })
                        .collect(),
                    other => panic!("{other:?}"),
                },
                other => panic!("{other:?}"),
            })
            .collect()
    };
    let narrowed = client
        .query::<Value, _>(
            &format!(
                "select {m}::Issue {{ name := .subject[is {m}::Document].name }} filter .subject is {m}::Document"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(names(narrowed), vec!["d1".to_string()]);
    let back = client
        .query::<Value, _>(
            &format!("select {m}::Thread {{ name := .<subject[is {m}::Issue].name }}"),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(names(back), vec!["about-thread".to_string()]);

    // Moving a subject to another descendant is an ordinary update.
    client
        .execute(
            &format!(
                "update {m}::Issue filter .name = 'about-doc' \
                 set {{ subject := (select detached {m}::Thread filter .id = <uuid>$id limit 1) }}"
            ),
            &[("id", DecodedValue::Uuid(*thread_id.as_bytes()))],
        )
        .await
        .unwrap();
    let on_thread = client
        .query::<Value, _>(
            &format!("select {m}::Issue {{ name }} filter .subject is {m}::Thread order by .name"),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        names(on_thread),
        vec!["about-doc".to_string(), "about-thread".to_string()]
    );

    // A row of a type that does not inherit the target is refused.
    let refused = client
        .execute(
            &format!(
                "update {m}::Issue filter .name = 'about-doc' \
                 set {{ subject := (insert {m}::Note {{ name := 'n1' }}) }}"
            ),
            &[],
        )
        .await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.to_string().contains("violates link \"subject\"")),
        "{refused:?}"
    );

    // Deleting the thread deletes both issues now about it.
    client.execute(&format!("delete {m}::Thread"), &[]).await.unwrap();
    let left = client
        .query::<Value, _>(&format!("select {m}::Issue {{ name }}"), &[])
        .await
        .unwrap();
    assert!(left.is_empty(), "{left:?}");
}
