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

//! Live-Postgres tests for property `Rewrite`s — an expression that
//! recomputes a property's value on every insert and/or update. Narrowed
//! to Pylon's
//! feature surface: no `__specified__` (not implemented — a rewrite always
//! sees the row's actual value, whether it came from an explicit assignment
//! or a default, with no way to distinguish the two), no access policies.
//!
//! Unlike `Trigger`, a `Rewrite` is never emitted as its own DDL object —
//! `Compiler::compile_rewrites` inlines the handler directly into whatever
//! INSERT/UPDATE statement is being compiled, so there's no "migration path
//! parity" scenario to cover here the way `live_execution_triggers.rs` has
//! one (nothing schema-diff-shaped to get out of sync).
//!
//! Gated behind `#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]` and `PYLON_PGCON_TEST_DSN`, mirroring every
//! other file in this suite. Run with:
//!
//! ```text
//! PYLON_PGCON_TEST_DSN=postgresql://postgres:postgres@localhost:5432/pylon_live_test \
//!     cargo test -p pylon-core --test live_execution_rewrites -- --ignored
//! ```

mod common;

use common::*;
use pylon_core::export::export_schema;
use pylon_core::query;
use pylon_core::schema::{SchemaDescriptor, TypeDescriptor};
use pylon_pgcon::ExtensionOids;
use pylon_value::DecodedValue;

fn ty(name: &str, module: &str, properties: Vec<pylon_core::schema::PropertyDescriptor>) -> TypeDescriptor {
    TypeDescriptor {
        name: name.into(),
        module: module.into(),
        table: name.into(),
        abstract_: false,
        materialized: true,
        description: None,
        parents: vec![],
        interfaces: vec![],
        bases: vec![],
        properties,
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
    }
}

fn amount_prop(name: &str) -> pylon_core::schema::PropertyDescriptor {
    let mut p = text_prop(name);
    p.pg_type = "numeric".into();
    p
}

/// A `Log { id, new_name }` audit type, for the trigger-interaction test.
fn log_type(module: &str) -> TypeDescriptor {
    ty("Log", module, vec![id_prop(), text_prop("new_name")])
}

async fn exec(pool: &pylon_pgcon::PgPool, schema: &SchemaDescriptor, pyql: &str) {
    let compiled = query::compile(pyql, schema).unwrap();
    pool.execute_typed(&compiled.sql, &[]).await.unwrap();
}

async fn rows_of(pool: &pylon_pgcon::PgPool, schema: &SchemaDescriptor, pyql: &str) -> Vec<DecodedValue> {
    let compiled = query::compile(pyql, schema).unwrap();
    pool.query_typed(&compiled.sql, &[], &ExtensionOids::default())
        .await
        .unwrap()
}

fn field(row: &DecodedValue, i: usize) -> &DecodedValue {
    match row {
        DecodedValue::Composite(fields) => fields.get(i).unwrap_or(&DecodedValue::Null),
        other => panic!("expected a Composite-shaped row, got {other:?}"),
    }
}

/// Bootstraps `_pylon` (schema, `notify_cache_invalidate()`, tracking
/// tables, ...) — every concrete table gets an unconditional
/// `pylon_cache_invalidate` trigger, which references that function.
async fn bootstrap(pool: &pylon_pgcon::PgPool) {
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn insert_rewrite_overrides_assigned_value() {
    let module = unique_module("live_rw_insert");
    let mut widget = ty("Widget", &module, vec![id_prop(), text_prop("name")]);
    widget.properties[1].rewrites = vec![rewrite(1, "'inserted'")]; // On.Insert
    let schema = SchemaDescriptor {
        types: vec![widget],
        ..Default::default()
    };

    let pool = test_pool().await;
    bootstrap(&pool).await;
    pool.batch_execute(&export_schema(&schema).unwrap()).await.unwrap();

    exec(
        &pool,
        &schema,
        &format!("insert {module}::Widget {{ name := 'Whiplash' }}"),
    )
    .await;

    let rows = rows_of(&pool, &schema, &format!("select {module}::Widget {{ name }}")).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        field(&rows[0], 2),
        &DecodedValue::Str("inserted".to_string()),
        "insert rewrite should override the assigned value"
    );
}

/// A rewrite reading a multi-link the same statement fills. The link's rows
/// land in a junction table written after the row itself, so a `BEFORE`
/// trigger sums nothing — the total has to be taken once the statement's
/// writes are in.
#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn insert_rewrite_reads_the_multi_link_the_same_statement_sets() {
    let module = unique_module("live_rw_multilink");
    let part = ty("Part", &module, vec![id_prop(), amount_prop("amount")]);
    let mut assembly = ty("Assembly", &module, vec![id_prop(), amount_prop("total")]);
    assembly.properties[1].rewrites = vec![rewrite(3, "std::sum(.parts.amount)")]; // On.Insert | On.Update
    assembly.multilinks = vec![multilink("parts", &format!("{module}::Part"))];
    let schema = SchemaDescriptor {
        types: vec![part, assembly],
        ..Default::default()
    };

    let pool = test_pool().await;
    bootstrap(&pool).await;
    pool.batch_execute(&export_schema(&schema).unwrap()).await.unwrap();

    exec(&pool, &schema, &format!("insert {module}::Part {{ amount := 3 }}")).await;
    exec(&pool, &schema, &format!("insert {module}::Part {{ amount := 4 }}")).await;
    exec(
        &pool,
        &schema,
        &format!("insert {module}::Assembly {{ total := 0, parts := (select {module}::Part) }}"),
    )
    .await;

    let rows = rows_of(&pool, &schema, &format!("select {module}::Assembly {{ total }}")).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        field(&rows[0], 2),
        &DecodedValue::Decimal("7".to_string()),
        "the rewrite should have summed both parts the insert linked, got {rows:?}"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn update_rewrite_overrides_assigned_value() {
    let module = unique_module("live_rw_update");
    let mut widget = ty("Widget", &module, vec![id_prop(), text_prop("name")]);
    widget.properties[1].rewrites = vec![rewrite(2, "'updated'")]; // On.Update
    let schema = SchemaDescriptor {
        types: vec![widget],
        ..Default::default()
    };

    let pool = test_pool().await;
    bootstrap(&pool).await;
    pool.batch_execute(&export_schema(&schema).unwrap()).await.unwrap();

    exec(
        &pool,
        &schema,
        &format!("insert {module}::Widget {{ name := 'Whiplash' }}"),
    )
    .await;
    // Insert rewrite is not declared, so the insert itself is unaffected.
    let after_insert = rows_of(&pool, &schema, &format!("select {module}::Widget {{ name }}")).await;
    assert_eq!(field(&after_insert[0], 2), &DecodedValue::Str("Whiplash".to_string()));

    exec(
        &pool,
        &schema,
        &format!("update {module}::Widget set {{ name := 'The Godfather' }}"),
    )
    .await;
    let after_update = rows_of(&pool, &schema, &format!("select {module}::Widget {{ name }}")).await;
    assert_eq!(
        field(&after_update[0], 2),
        &DecodedValue::Str("updated".to_string()),
        "update rewrite should override the assigned value"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn insert_rewrite_applies_to_defaulted_value() {
    // Interaction with a schema-level default:
    // the rewrite runs on whatever value the property ends up with, whether
    // it came from an explicit assignment or its own Default(...).
    let module = unique_module("live_rw_default");
    let mut widget = ty("Widget", &module, vec![id_prop(), text_prop("name")]);
    widget.properties[1].default_sql = Some("'untitled'".into());
    widget.properties[1].rewrites = vec![rewrite(1, ".name ++ ' (new)'")]; // On.Insert
    let schema = SchemaDescriptor {
        types: vec![widget],
        ..Default::default()
    };

    let pool = test_pool().await;
    bootstrap(&pool).await;
    pool.batch_execute(&export_schema(&schema).unwrap()).await.unwrap();

    exec(
        &pool,
        &schema,
        &format!("insert {module}::Widget {{ name := 'Whiplash' }}"),
    )
    .await;
    exec(&pool, &schema, &format!("insert {module}::Widget {{ }}")).await; // no name given — falls back to the default first

    let rows = rows_of(
        &pool,
        &schema,
        &format!("select {module}::Widget {{ name }} order by .name"),
    )
    .await;
    assert_eq!(rows.len(), 2);
    assert_eq!(
        field(&rows[0], 2),
        &DecodedValue::Str("untitled (new)".to_string()),
        "rewrite should still apply to the defaulted value"
    );
    assert_eq!(field(&rows[1], 2), &DecodedValue::Str("Whiplash (new)".to_string()));
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn update_rewrite_references_sibling_property() {
    // A rewrite expression that
    // reads a *different* property of the same row (via the same `.`-scoped
    // context a computed pointer gets) and calls a stdlib function, and
    // fires even though its own column (`shout`) is never itself assigned.
    let module = unique_module("live_rw_sibling");
    let mut widget = ty(
        "Widget",
        &module,
        vec![id_prop(), text_prop("name"), text_prop("shout")],
    );
    widget.properties[2].rewrites = vec![rewrite(2, "str_upper(.name)")]; // On.Update
    let schema = SchemaDescriptor {
        types: vec![widget],
        ..Default::default()
    };

    let pool = test_pool().await;
    bootstrap(&pool).await;
    pool.batch_execute(&export_schema(&schema).unwrap()).await.unwrap();

    exec(
        &pool,
        &schema,
        &format!("insert {module}::Widget {{ name := 'quiet', shout := 'quiet' }}"),
    )
    .await;
    exec(
        &pool,
        &schema,
        &format!("update {module}::Widget set {{ name := 'loud' }}"),
    )
    .await; // shout not mentioned

    let rows = rows_of(&pool, &schema, &format!("select {module}::Widget {{ name, shout }}")).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(field(&rows[0], 2), &DecodedValue::Str("loud".to_string()));
    assert_eq!(
        field(&rows[0], 3),
        &DecodedValue::Str("LOUD".to_string()),
        "update rewrite should fire and see the sibling property's new value even though shout wasn't itself assigned"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn insert_only_rewrite_does_not_fire_on_update() {
    // Scoping correctness: an On.Insert-only rewrite must not also apply to
    // a later UPDATE that never declared its own rewrite for that property.
    let module = unique_module("live_rw_scope");
    let mut widget = ty("Widget", &module, vec![id_prop(), text_prop("name")]);
    widget.properties[1].rewrites = vec![rewrite(1, "'inserted'")]; // On.Insert only
    let schema = SchemaDescriptor {
        types: vec![widget],
        ..Default::default()
    };

    let pool = test_pool().await;
    bootstrap(&pool).await;
    pool.batch_execute(&export_schema(&schema).unwrap()).await.unwrap();

    exec(
        &pool,
        &schema,
        &format!("insert {module}::Widget {{ name := 'Whiplash' }}"),
    )
    .await;
    exec(
        &pool,
        &schema,
        &format!("update {module}::Widget set {{ name := 'my-real-name' }}"),
    )
    .await;

    let rows = rows_of(&pool, &schema, &format!("select {module}::Widget {{ name }}")).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        field(&rows[0], 2),
        &DecodedValue::Str("my-real-name".to_string()),
        "an insert-only rewrite must not fire on update"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn multiple_rewrites_on_different_properties_do_not_interfere() {
    let module = unique_module("live_rw_multi");
    let mut widget = ty("Widget", &module, vec![id_prop(), text_prop("a"), text_prop("b")]);
    widget.properties[1].rewrites = vec![rewrite(1, "'A'")];
    widget.properties[2].rewrites = vec![rewrite(1, "'B'")];
    let schema = SchemaDescriptor {
        types: vec![widget],
        ..Default::default()
    };

    let pool = test_pool().await;
    bootstrap(&pool).await;
    pool.batch_execute(&export_schema(&schema).unwrap()).await.unwrap();

    exec(
        &pool,
        &schema,
        &format!("insert {module}::Widget {{ a := 'x', b := 'y' }}"),
    )
    .await;

    let rows = rows_of(&pool, &schema, &format!("select {module}::Widget {{ a, b }}")).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(field(&rows[0], 2), &DecodedValue::Str("A".to_string()));
    assert_eq!(
        field(&rows[0], 3),
        &DecodedValue::Str("B".to_string()),
        "two independent rewrites on the same insert must not interfere with each other"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn trigger_observes_rewritten_value_not_original() {
    // Rewrite/Trigger interaction, Pylon-specific (both features exist here,
    // an After-Insert trigger's __new__ must
    // see the value *after* the insert rewrite has been applied, not the
    // originally-assigned one — the row a trigger reads is whatever
    // actually got persisted.
    let module = unique_module("live_rw_trigger");
    let mut widget = ty("Widget", &module, vec![id_prop(), text_prop("name")]);
    widget.properties[1].rewrites = vec![rewrite(1, "'rewritten'")]; // On.Insert
    widget.triggers = vec![trigger(
        1,
        "After",
        &format!("insert {module}::Log {{ new_name := __new__.name }}"),
    )];
    let schema = SchemaDescriptor {
        types: vec![widget, log_type(&module)],
        ..Default::default()
    };

    let pool = test_pool().await;
    bootstrap(&pool).await;
    pool.batch_execute(&export_schema(&schema).unwrap()).await.unwrap();

    exec(
        &pool,
        &schema,
        &format!("insert {module}::Widget {{ name := 'original' }}"),
    )
    .await;

    let log_rows = rows_of(&pool, &schema, &format!("select {module}::Log {{ new_name }}")).await;
    assert_eq!(log_rows.len(), 1);
    assert_eq!(
        field(&log_rows[0], 2),
        &DecodedValue::Str("rewritten".to_string()),
        "trigger should observe the rewritten value, not the originally-assigned one"
    );
}
