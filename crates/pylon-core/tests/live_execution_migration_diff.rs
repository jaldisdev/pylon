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

//! Live-Postgres migration-diff correctness tests — companion to
//! `live_execution_smoke.rs`, but targeting the diff engine's *content*
//! (does it propose the right changes, and only the right changes) rather
//! than PyQL execution: real data survives real migrations against a real
//! Postgres, not just "the DDL compiled."
//!
//! Scenarios 1-2 are the regression guard for a real bug found and fixed
//! this session: `schema_to_db_state`'s baseline never recorded
//! cache-invalidation/signal triggers as "already present," so `migration
//! create` proposed recreating them forever, even with zero real schema
//! changes. Either scenario would have caught it immediately.
//!
//! Gated behind `#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]` and `PYLON_PGCON_TEST_DSN`, mirroring every
//! other file in this suite. Run with:
//!
//! ```text
//! PYLON_PGCON_TEST_DSN=postgresql://postgres:postgres@localhost:5432/pylon_live_test \
//!     cargo test -p pylon-core --test live_execution_migration_diff -- --ignored
//! ```

mod common;

use common::*;
use pylon_core::diff::{
    Verb, diff_schema_steps, diff_schema_steps_with_renames_and_fills, index_amendment_ops, schema_to_db_state,
};
use pylon_core::export::export_schema;
use pylon_core::query;
use pylon_core::schema::{
    EnumDescriptor, IndexDescriptor, PropertyDescriptor, SchemaDescriptor, SignalEntry, TriggerDescriptor,
    TypeConstraint, TypeDescriptor,
};
use pylon_pgcon::ExtensionOids;
use pylon_value::DecodedValue;
use std::collections::HashMap;

/// A `Widget { id, name }` type plus a self-referential `related` multilink
/// (so a junction table gets its own cache-invalidate trigger too) and a
/// signal registration (so the capture trigger/function get emitted) — the
/// exact combination that exposed the phantom-trigger bug: cache-invalidate
/// triggers on both the main table and the junction table, plus a signal
/// capture trigger, none of which `schema_to_db_state`'s baseline used to
/// record as already present.
///
/// `related_names` adds the other kind of junction-table trigger: a rewrite
/// reading the multi-link runs in an `AFTER` trigger on the owning table
/// *and* in three statement-level ones on the junction (see
/// `export::rewrite_junction_trigger_infos`), so both diff directions have
/// to record those as already present too.
///
/// And three user-declared `Trigger`s, one per anchor shape a handler can
/// take: `__new__` is bound only when the declared `on` excludes Delete and
/// `__old__` only when it excludes Insert, so an `On.Update` handler reading
/// both rows, an `On.Delete` one reading the old row and an `On.Insert` one
/// reading the new row are three distinct lowerings. Each must produce
/// exactly the trigger it declares and nothing else: a generator that also
/// emitted, say, an `OLD`-free insert variant of the update handler would
/// leave the differ proposing to drop it on every run, so neither diff
/// direction below would ever come back empty after an apply.
fn triggered_schema(module: &str) -> SchemaDescriptor {
    let qname = format!("{module}::Widget");
    let related_names = PropertyDescriptor {
        name: "related_names".into(),
        pg_type: "text[]".into(),
        nullable: true,
        rewrites: vec![pylon_core::schema::RewriteEntry {
            on: 2,
            handler: "std::array_agg((select distinct (.related.name)))".into(),
        }],
        ..text_prop("related_names")
    };
    // Writing to a second type, not to `Widget`: a handler that mutates its
    // own type is rejected outright as recursive.
    let after = |on: u8, handler: &str| TriggerDescriptor {
        on,
        timing: "After".into(),
        handler: handler.into(),
    };
    let triggers = vec![
        after(
            2,
            &format!("insert {module}::Log {{ note := __old__.name ++ __new__.name }}"),
        ),
        after(4, &format!("insert {module}::Log {{ note := __old__.name }}")),
        after(1, &format!("insert {module}::Log {{ note := __new__.name }}")),
    ];
    let bare = |name: &str, properties: Vec<PropertyDescriptor>| TypeDescriptor {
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
    };
    SchemaDescriptor {
        types: vec![
            TypeDescriptor {
                properties: vec![id_prop(), text_prop("name"), related_names],
                multilinks: vec![multilink("related", &qname)],
                triggers,
                signals: vec![SignalEntry { on: 1 | 2 | 4 }],
                ..bare("Widget", vec![])
            },
            bare("Log", vec![id_prop(), text_prop("note")]),
        ],
        ..Default::default()
    }
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn phantom_trigger_regression_second_create_reports_zero_changes() {
    let module = unique_module("live_migdiff_offline");
    let schema = triggered_schema(&module);

    let empty = pylon_core::diff::DbState::default();
    let steps = diff_schema_steps(&schema, &empty, &HashMap::new()).unwrap();
    let pool = test_pool().await;
    // Every concrete table gets an unconditional `pylon_cache_invalidate`
    // trigger (see `expected_triggers()` in `diff/mod.rs`), which references
    // `_pylon.notify_cache_invalidate()` — that function (and the `_pylon`
    // schema itself) only exist once `export_stdlib()`'s DDL has run,
    // normally done once via `pylon database install`.
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    for step in &steps {
        for op in step.resolved_ddl(&HashMap::new()) {
            pool.batch_execute(&op.sql).await.unwrap();
        }
    }

    // The offline projection exactly as stored in `_pylon."Migrations".db_state`
    // — this is the baseline `migration create` actually diffs against when a
    // tip row exists, and the one that broke.
    let baseline = schema_to_db_state(&schema);
    let further = diff_schema_steps(&schema, &baseline, &HashMap::new()).unwrap();
    assert!(
        further.is_empty(),
        "expected zero further migration steps against the offline baseline, got: {further:?}"
    );

    // This test's own `zero_changes_against_live_introspection_after_apply`
    // sibling does a *full-database* introspection diff, which would
    // otherwise see this test's leftover schema as "should be dropped" —
    // clean up so tests in this file don't interfere with each other.
    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn zero_changes_against_live_introspection_after_apply() {
    let module = unique_module("live_migdiff_introspect");
    let schema = triggered_schema(&module);
    let ddl = export_schema(&schema).unwrap();

    let pool = test_pool().await;
    // Every concrete table gets an unconditional `pylon_cache_invalidate`
    // trigger (see `expected_triggers()` in `diff/mod.rs`), which references
    // `_pylon.notify_cache_invalidate()` — that function (and the `_pylon`
    // schema itself) only exist once `export_stdlib()`'s DDL has run,
    // normally done once via `pylon database install`.
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    pool.batch_execute(&ddl).await.unwrap();

    // Catches drift the other direction from the offline-baseline scenario
    // above: live introspection vs. schema, not schema-projection vs. schema.
    // NOTE: this is a *full-database* diff, so it only holds if every other
    // test in this file has already cleaned up its own schema by the time
    // this one runs (see each sibling test's own cleanup at the end).
    assert_zero_further_steps(&pool, &schema).await;

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn rename_detected_and_applied_survives_real_data() {
    let module = unique_module("live_migdiff_rename");

    let v1 = SchemaDescriptor {
        types: vec![TypeDescriptor {
            name: "Widget".into(),
            module: module.clone(),
            table: "Widget".into(),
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
    };
    let ddl = export_schema(&v1).unwrap();

    let pool = test_pool().await;
    // Every concrete table gets an unconditional `pylon_cache_invalidate`
    // trigger (see `expected_triggers()` in `diff/mod.rs`), which references
    // `_pylon.notify_cache_invalidate()` — that function (and the `_pylon`
    // schema itself) only exist once `export_stdlib()`'s DDL has run,
    // normally done once via `pylon database install`.
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    pool.batch_execute(&ddl).await.unwrap();

    let insert = query::compile(&format!("insert {module}::Widget {{ name := 'keep-me' }}"), &v1).unwrap();
    assert_eq!(pool.execute_typed(&insert.sql, &[]).await.unwrap(), 1);

    // v2: same type, renamed Widget -> Gadget, same columns.
    let mut v2 = v1.clone();
    v2.types[0].name = "Gadget".into();
    v2.types[0].table = "Gadget".into();

    let live = pylon_core::introspect::introspect_db_state(&pool).await.unwrap();
    let type_renames = vec![(
        module.clone(),
        "Widget".to_string(),
        module.clone(),
        "Gadget".to_string(),
    )];

    // `diff_schema_steps_with_renames_and_fills` only *projects* the rename
    // onto its in-memory `current` copy so the rest of the diff sees no
    // further change for this table — it never emits the rename DDL itself.
    // The real `ALTER TABLE ... RENAME TO ...` is the caller's own
    // responsibility (mirrors `pylon/cli/commands/migrations.py`'s
    // `_rename_prompt_loop`, which builds this exact statement directly
    // rather than sourcing it from the diff engine's output).
    pool.batch_execute(&format!(r#"ALTER TABLE "{module}"."Widget" RENAME TO "Gadget";"#))
        .await
        .unwrap();

    let steps = diff_schema_steps_with_renames_and_fills(&v2, &live, &type_renames, &[], &[]).unwrap();
    for step in &steps {
        for op in step.resolved_ddl(&HashMap::new()) {
            pool.batch_execute(&op.sql).await.unwrap();
        }
    }

    let select = query::compile(
        &format!("select {module}::Gadget {{ name }} filter .name = 'keep-me'"),
        &v2,
    )
    .unwrap();
    let rows = pool
        .query_typed(&select.sql, &[], &ExtensionOids::default())
        .await
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "renamed row should still be there with its original data, got {rows:?}"
    );
    match &rows[0] {
        DecodedValue::Composite(fields) => {
            assert_eq!(fields.get(2), Some(&DecodedValue::Str("keep-me".to_string())));
        }
        other => panic!("expected a Composite-shaped row, got {other:?}"),
    }

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn property_type_change_casts_existing_data() {
    let module = unique_module("live_migdiff_cast");

    let v1 = SchemaDescriptor {
        types: vec![TypeDescriptor {
            name: "Widget".into(),
            module: module.clone(),
            table: "Widget".into(),
            abstract_: false,
            materialized: true,
            description: None,
            parents: vec![],
            interfaces: vec![],
            bases: vec![],
            properties: vec![id_prop(), text_prop("code")],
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
    };
    let ddl = export_schema(&v1).unwrap();

    let pool = test_pool().await;
    // Every concrete table gets an unconditional `pylon_cache_invalidate`
    // trigger (see `expected_triggers()` in `diff/mod.rs`), which references
    // `_pylon.notify_cache_invalidate()` — that function (and the `_pylon`
    // schema itself) only exist once `export_stdlib()`'s DDL has run,
    // normally done once via `pylon database install`.
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    pool.batch_execute(&ddl).await.unwrap();

    let insert = query::compile(&format!("insert {module}::Widget {{ code := '42' }}"), &v1).unwrap();
    assert_eq!(pool.execute_typed(&insert.sql, &[]).await.unwrap(), 1);

    // v2: `code` widened from text to int8 — the type-changing-column path
    // that gets a `required_input` cast-expression placeholder.
    let mut v2 = v1.clone();
    v2.types[0].properties[1].pg_type = "int8".into();

    let live = pylon_core::introspect::introspect_db_state(&pool).await.unwrap();
    let steps = diff_schema_steps(&v2, &live, &HashMap::new()).unwrap();
    let table_step = steps
        .iter()
        .find(|s| s.verb == Verb::Alter && s.object_desc.contains("Widget"))
        .expect("expected an alter step for Widget's type change");
    assert!(
        !table_step.required_input.is_empty(),
        "type change should carry a required_input cast expression"
    );

    for op in table_step.resolved_ddl(&HashMap::new()) {
        pool.batch_execute(&op.sql).await.unwrap();
    }

    let select = query::compile(&format!("select {module}::Widget {{ code }} filter .code = 42"), &v2).unwrap();
    let rows = pool
        .query_typed(&select.sql, &[], &ExtensionOids::default())
        .await
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "existing row should have survived the cast with the correct value, got {rows:?}"
    );
    match &rows[0] {
        DecodedValue::Composite(fields) => {
            assert_eq!(fields.get(2), Some(&DecodedValue::I64(42)));
        }
        other => panic!("expected a Composite-shaped row, got {other:?}"),
    }

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

/// A `Widget { id, name }` with `name` indexed or not — the two revisions a
/// deleted `pylon.Index` declaration sits between.
fn indexed_schema(module: &str, indexed: bool) -> SchemaDescriptor {
    SchemaDescriptor {
        types: vec![TypeDescriptor {
            name: "Widget".into(),
            module: module.into(),
            table: "Widget".into(),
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
            indexes: if indexed {
                vec![IndexDescriptor {
                    pointers: vec!["name".into()],
                    expression: None,
                    unique: false,
                    unless: None,
                }]
            } else {
                vec![]
            },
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

/// Every index Postgres holds on one module's `Widget` table.
async fn widget_index_names(pool: &pylon_pgcon::PgPool, module: &str) -> Vec<String> {
    let rows = pool
        .query_typed(
            &format!(
                "SELECT (indexname)::text FROM pg_indexes \
                 WHERE schemaname = '{module}' AND tablename = 'Widget' ORDER BY indexname"
            ),
            &[],
            &ExtensionOids::default(),
        )
        .await
        .unwrap();
    rows.iter()
        .map(|row| match row {
            DecodedValue::Str(s) => s.clone(),
            other => panic!("expected an index name, got {other:?}"),
        })
        .collect()
}

/// Deleting an `Index` declaration has to drop the index — and under the
/// name Postgres actually holds it by, which is the half no SQL-text
/// assertion can check. Left undropped it was a B-tree nothing in the schema
/// referred to any more, maintained on every write forever.
#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_removed_plain_index_is_dropped_from_the_database() {
    let module = unique_module("live_migdiff_index");
    let before = indexed_schema(&module, true);
    let after = indexed_schema(&module, false);

    let pool = test_pool().await;
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();

    // Created through the diff rather than through `export_schema`, because
    // the name is what this test is about: the create pass names the index
    // explicitly, and that is the name a migrated database carries.
    let steps = diff_schema_steps(&before, &pylon_core::diff::DbState::default(), &HashMap::new()).unwrap();
    for step in &steps {
        for op in step.resolved_ddl(&HashMap::new()) {
            pool.batch_execute(&op.sql).await.unwrap();
        }
    }
    assert!(
        widget_index_names(&pool, &module)
            .await
            .contains(&"Widget__name_idx".to_string()),
        "the declaration's index should exist to begin with, got {:?}",
        widget_index_names(&pool, &module).await
    );

    let ops = index_amendment_ops(&after, Some(&before), true);
    assert!(!ops.is_empty(), "removing the declaration should propose DDL");
    for op in &ops {
        pool.batch_execute(&op.sql).await.unwrap();
    }
    assert!(
        !widget_index_names(&pool, &module)
            .await
            .contains(&"Widget__name_idx".to_string()),
        "nothing declares it any more, got {:?}",
        widget_index_names(&pool, &module).await
    );

    // And the amendment is settled: with the declaration gone from both
    // sides there is nothing left to drop. (A full-database `assert_zero_
    // further_steps` would also see every other live suite's leftover
    // schema, so the check stays within this fixture.)
    assert!(
        index_amendment_ops(&after, Some(&after), true).is_empty(),
        "a second pass should propose nothing"
    );

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

/// `export_schema`'s DDL dump left a plain index unnamed, so a database built
/// from it carried Postgres's own auto-name (`Widget_name_idx`) where the diff
/// expects the name it generates (`Widget__name_idx`) — and because the diff
/// settles an index with a key by name, the first `migration create` against
/// such a database proposed a *second* index over the same column. Both sides
/// read the one naming helper now.
#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn an_export_installed_plain_index_needs_no_further_migration() {
    let module = unique_module("live_migdiff_exportidx");
    let schema = indexed_schema(&module, true);

    let pool = test_pool().await;
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    pool.batch_execute(&export_schema(&schema).unwrap()).await.unwrap();

    assert!(
        widget_index_names(&pool, &module)
            .await
            .contains(&"Widget__name_idx".to_string()),
        "the dump should name it the way the diff does, got {:?}",
        widget_index_names(&pool, &module).await
    );

    // A full-database diff, so only this fixture's own module is inspected —
    // every other live suite's leftover schema is in there too.
    let live = pylon_core::introspect::introspect_db_state(&pool).await.unwrap();
    let proposed: Vec<String> = diff_schema_steps(&schema, &live, &HashMap::new())
        .unwrap()
        .iter()
        .flat_map(|step| step.resolved_ddl(&HashMap::new()))
        .map(|op| op.sql)
        .filter(|sql| sql.contains("INDEX") && sql.contains(&module))
        .collect();
    assert!(
        proposed.is_empty(),
        "the index is already there; nothing to propose, got {proposed:?}"
    );

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

/// A `Subscription` whose `(account, package)` pair is exclusive, with the
/// `unless` predicate the revision under test declares — the two revisions a
/// changed `unless` sits between.
fn exclusive_schema(module: &str, unless: &str) -> SchemaDescriptor {
    let nullable = |name: &str, pg_type: &str| PropertyDescriptor {
        nullable: true,
        pg_type: pg_type.into(),
        ..text_prop(name)
    };
    SchemaDescriptor {
        types: vec![TypeDescriptor {
            name: "Subscription".into(),
            module: module.into(),
            table: "Subscription".into(),
            abstract_: false,
            materialized: true,
            description: None,
            parents: vec![],
            interfaces: vec![],
            bases: vec![],
            properties: vec![
                id_prop(),
                text_prop("account"),
                text_prop("package"),
                nullable("ended_at", "timestamptz"),
                nullable("brand", "text"),
            ],
            links: vec![],
            multilinks: vec![],
            computed: vec![],
            constraints: vec![TypeConstraint::Exclusive {
                pointers: vec!["account".into(), "package".into()],
                unless: Some(unless.into()),
            }],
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

/// Every index definition Postgres holds on one module's `Subscription`
/// table, `WHERE` clause included — which is the half of a partial unique
/// index that no name or column list can report.
async fn subscription_index_defs(pool: &pylon_pgcon::PgPool, module: &str) -> Vec<String> {
    let rows = pool
        .query_typed(
            &format!(
                "SELECT (indexdef)::text FROM pg_indexes \
                 WHERE schemaname = '{module}' AND tablename = 'Subscription' ORDER BY indexname"
            ),
            &[],
            &ExtensionOids::default(),
        )
        .await
        .unwrap();
    rows.iter()
        .map(|row| match row {
            DecodedValue::Str(s) => s.clone(),
            other => panic!("expected an index definition, got {other:?}"),
        })
        .collect()
}

/// Editing an exclusive's `unless` has to rebuild its partial unique index.
/// The main diff settles one of these by columns and uniqueness and asked of
/// the predicate only whether there *was* one, so a predicate-only change
/// proposed nothing at all and the index went on enforcing the rule it was
/// built with — an exclusive that silently disagreed with its own
/// declaration. Adding a second exclusive over *different* pointers was
/// diffed correctly all along; only this case was missed.
#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_changed_exclusive_predicate_rebuilds_its_index() {
    let module = unique_module("live_migdiff_excl");
    let before = exclusive_schema(&module, "exists(.ended_at)");
    let after = exclusive_schema(&module, "exists(.ended_at) or exists(.brand)");

    let pool = test_pool().await;
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();

    // Installed through the diff rather than through `export_schema`, because
    // the name is what the drop below has to get right, and the create pass's
    // name is the one a migrated database carries.
    let steps = diff_schema_steps(&before, &pylon_core::diff::DbState::default(), &HashMap::new()).unwrap();
    for step in &steps {
        for op in step.resolved_ddl(&HashMap::new()) {
            pool.batch_execute(&op.sql).await.unwrap();
        }
    }
    let installed = subscription_index_defs(&pool, &module).await;
    assert!(
        installed
            .iter()
            .any(|def| def.contains("Subscription_account_package_0_key") && def.contains("ended_at")),
        "the exclusive's partial unique index should exist to begin with, got {installed:?}"
    );
    assert!(
        !installed.iter().any(|def| def.contains("brand")),
        "no index should mention the new predicate's column yet, got {installed:?}"
    );

    let ops = index_amendment_ops(&after, Some(&before), true);
    let sql: Vec<&str> = ops.iter().map(|op| op.sql.as_str()).collect();
    assert!(
        sql.iter()
            .any(|s| s.starts_with("DROP INDEX CONCURRENTLY") && s.contains("Subscription_account_package_0_key")),
        "the stale index should be dropped, got {sql:?}"
    );
    assert!(
        sql.iter().any(|s| s.starts_with("CREATE UNIQUE INDEX CONCURRENTLY")
            && s.contains("Subscription_account_package_0_key")
            && s.contains("brand")),
        "and re-made from the new predicate, got {sql:?}"
    );
    assert!(
        ops.iter()
            .filter(|op| op.sql.contains("CONCURRENTLY"))
            .all(|op| op.non_transactional),
        "CONCURRENTLY cannot run inside a transaction block"
    );

    for op in &ops {
        pool.batch_execute(&op.sql).await.unwrap();
    }
    let amended = subscription_index_defs(&pool, &module).await;
    let unique: Vec<&String> = amended
        .iter()
        .filter(|def| def.contains("Subscription_account_package_0_key"))
        .collect();
    assert_eq!(
        unique.len(),
        1,
        "the rebuild should leave one index, not a second one beside the stale one, got {amended:?}"
    );
    assert!(
        unique[0].contains("brand"),
        "the index Postgres holds should now enforce the declared predicate, got {amended:?}"
    );

    // And the amendment is settled: with both sides on the new predicate
    // there is nothing left to rebuild. (A full-database `assert_zero_
    // further_steps` would also see every other live suite's leftover
    // schema, so the check stays within this fixture.)
    assert!(
        index_amendment_ops(&after, Some(&after), true).is_empty(),
        "a second pass should propose nothing"
    );

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

/// `export_schema` used to leave an exclusive's partial unique index
/// unnamed, so a database built from the dump carried Postgres's own
/// auto-name (`Subscription_account_package_idx`) and the rebuild above had
/// nothing to drop. Both sides read the one naming helper now.
#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn an_export_installed_exclusive_index_carries_the_diffs_name() {
    let module = unique_module("live_migdiff_exportexcl");
    let schema = exclusive_schema(&module, "exists(.ended_at)");

    let pool = test_pool().await;
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    pool.batch_execute(&export_schema(&schema).unwrap()).await.unwrap();

    let installed = subscription_index_defs(&pool, &module).await;
    assert!(
        installed
            .iter()
            .any(|def| def.contains("Subscription_account_package_0_key")),
        "the dump should name it the way the diff does, got {installed:?}"
    );

    // A full-database diff, so only this fixture's own module is inspected —
    // every other live suite's leftover schema is in there too.
    let live = pylon_core::introspect::introspect_db_state(&pool).await.unwrap();
    let proposed: Vec<String> = diff_schema_steps(&schema, &live, &HashMap::new())
        .unwrap()
        .iter()
        .flat_map(|step| step.resolved_ddl(&HashMap::new()))
        .map(|op| op.sql)
        .filter(|sql| sql.contains("INDEX") && sql.contains(&module))
        .collect();
    assert!(
        proposed.is_empty(),
        "the index is already there; nothing to propose, got {proposed:?}"
    );

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

/// A `Tool` whose exclusive is the pointer list given — the two revisions of
/// an exclusive that gains a pointer.
fn widened_exclusive_schema(module: &str, exclusive: &[&str]) -> SchemaDescriptor {
    let mut schema = exclusive_schema(module, "exists(.ended_at)");
    let t = &mut schema.types[0];
    t.name = "Tool".into();
    t.table = "Tool".into();
    t.properties = vec![
        id_prop(),
        text_prop("installation"),
        PropertyDescriptor {
            nullable: true,
            ..text_prop("account")
        },
        text_prop("name"),
    ];
    t.constraints = vec![TypeConstraint::Exclusive {
        pointers: exclusive.iter().map(|p| p.to_string()).collect(),
        unless: None,
    }];
    schema
}

async fn tool_unique_index_defs(pool: &pylon_pgcon::PgPool, module: &str) -> Vec<String> {
    let rows = pool
        .query_typed(
            &format!(
                "SELECT (indexdef)::text FROM pg_indexes \
                 WHERE schemaname = '{module}' AND tablename = 'Tool' ORDER BY indexname"
            ),
            &[],
            &ExtensionOids::default(),
        )
        .await
        .unwrap();
    rows.iter()
        .map(|row| match row {
            DecodedValue::Str(s) => s.clone(),
            other => panic!("expected an index definition, got {other:?}"),
        })
        .filter(|def| def.contains("UNIQUE") && !def.contains("(id)"))
        .collect()
}

/// An exclusive that gains a pointer used to leave its old index behind: the
/// create pass built the wider one, nothing dropped the narrower one, and it
/// went on refusing exactly the rows the change was made to allow.
#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn an_exclusive_gaining_a_pointer_drops_its_old_index() {
    let module = unique_module("live_migdiff_widen");
    let before = widened_exclusive_schema(&module, &["installation", "name"]);
    let after = widened_exclusive_schema(&module, &["installation", "account", "name"]);

    let pool = test_pool().await;
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    let steps = diff_schema_steps(&before, &pylon_core::diff::DbState::default(), &HashMap::new()).unwrap();
    for step in &steps {
        for op in step.resolved_ddl(&HashMap::new()) {
            pool.batch_execute(&op.sql).await.unwrap();
        }
    }

    // What `migration create` writes: the main diff, then the amendments.
    // Only this fixture's module — every other live suite's leftover schema
    // is in a full-database diff too.
    let live = pylon_core::introspect::introspect_db_state(&pool).await.unwrap();
    let mut ops: Vec<String> = diff_schema_steps(&after, &live, &HashMap::new())
        .unwrap()
        .iter()
        .flat_map(|step| step.resolved_ddl(&HashMap::new()))
        .map(|op| op.sql)
        .filter(|sql| sql.contains(&module))
        .collect();
    ops.extend(
        index_amendment_ops(&after, Some(&before), true)
            .into_iter()
            .map(|op| op.sql),
    );
    for sql in &ops {
        pool.batch_execute(sql).await.unwrap();
    }

    let unique = tool_unique_index_defs(&pool, &module).await;
    assert_eq!(unique.len(), 1, "only the widened key should be left, got {unique:?}");
    assert!(
        unique[0].contains("Tool_installation_account_name_0_key"),
        "got {unique:?}"
    );

    let insert = |account: &str| {
        format!(r#"INSERT INTO "{module}"."Tool" (installation, account, name) VALUES ('i1', '{account}', 'search');"#)
    };
    pool.batch_execute(&insert("acc1")).await.unwrap();
    pool.batch_execute(&insert("acc2"))
        .await
        .expect("same installation and name under another account is what the new key allows");
    assert!(
        pool.batch_execute(&insert("acc2")).await.is_err(),
        "the widened key itself is still enforced"
    );

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

/// Installs `before` through the diff, lets `drift` rename what it built the
/// way an older Pylon or a dumped database left it, then applies what
/// `migration create` writes for `after`.
async fn migrate_with_drift(
    pool: &pylon_pgcon::PgPool,
    before: &SchemaDescriptor,
    after: &SchemaDescriptor,
    drift: &str,
) {
    let steps = diff_schema_steps(before, &pylon_core::diff::DbState::default(), &HashMap::new()).unwrap();
    for step in &steps {
        for op in step.resolved_ddl(&HashMap::new()) {
            pool.batch_execute(&op.sql).await.unwrap();
        }
    }
    pool.batch_execute(drift).await.unwrap();
    migrate(pool, before, after).await;
}

/// Installs `before` from `export_schema`'s dump, the way a database restored
/// from one is built, then applies what `migration create` writes for `after`.
async fn migrate_from_export(
    pool: &pylon_pgcon::PgPool,
    before: &SchemaDescriptor,
    after: &SchemaDescriptor,
    drift: &str,
) {
    pool.batch_execute(&export_schema(before).unwrap()).await.unwrap();
    pool.batch_execute(drift).await.unwrap();
    migrate(pool, before, after).await;
}

/// What `migration create` writes for `after` over `before`, applied: the
/// main diff, then the amendments.
async fn migrate(pool: &pylon_pgcon::PgPool, before: &SchemaDescriptor, after: &SchemaDescriptor) {
    let module = &before.types[0].module;
    // Only this fixture's module — every other live suite's leftover schema
    // is in a full-database diff too.
    let live = pylon_core::introspect::introspect_db_state(pool).await.unwrap();
    let mut ops: Vec<String> = diff_schema_steps(after, &live, &HashMap::new())
        .unwrap()
        .iter()
        .flat_map(|step| step.resolved_ddl(&HashMap::new()))
        .map(|op| op.sql)
        .filter(|sql| sql.contains(module.as_str()))
        .collect();
    ops.extend(
        index_amendment_ops(after, Some(before), true)
            .into_iter()
            .map(|op| op.sql),
    );
    for sql in &ops {
        pool.batch_execute(sql)
            .await
            .unwrap_or_else(|e| panic!("applying `{sql}` failed: {e}"));
    }
}

/// A database dumped before `export_schema` named exclusives holds this one
/// under Postgres's auto-name, which no revision of the schema ever gave it.
/// The drop has to find it anyway — and leave alone a unique index someone
/// made by hand over the same columns.
#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_removed_exclusive_is_dropped_under_a_drifted_name() {
    let module = unique_module("live_migdiff_drift");
    let before = widened_exclusive_schema(&module, &["installation", "name"]);
    let after = widened_exclusive_schema(&module, &["installation", "account", "name"]);

    let pool = test_pool().await;
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    migrate_with_drift(
        &pool,
        &before,
        &after,
        &format!(
            r#"ALTER INDEX "{module}"."Tool_installation_name_0_key" RENAME TO "Tool_installation_name_idx";
               CREATE UNIQUE INDEX "hand_made_unique" ON "{module}"."Tool" (installation, name);"#
        ),
    )
    .await;

    let unique = tool_unique_index_defs(&pool, &module).await;
    assert_eq!(unique.len(), 2, "got {unique:?}");
    assert!(
        unique
            .iter()
            .any(|d| d.contains("Tool_installation_account_name_0_key")),
        "got {unique:?}"
    );
    assert!(
        unique.iter().any(|d| d.contains("hand_made_unique")),
        "a name nobody generated is someone's own index, got {unique:?}"
    );

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

/// A survivor renumbered before renames were emitted kept an old position's
/// name. Renumbered again, it has to be found and given its current one.
#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_renumbered_exclusive_with_a_drifted_name_is_renamed() {
    let module = unique_module("live_migdiff_renum");
    let mut before = widened_exclusive_schema(&module, &["installation", "name"]);
    before.types[0].constraints.push(TypeConstraint::Exclusive {
        pointers: vec!["account".into(), "name".into()],
        unless: None,
    });
    let after = widened_exclusive_schema(&module, &["account", "name"]);

    let pool = test_pool().await;
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    migrate_with_drift(
        &pool,
        &before,
        &after,
        &format!(r#"ALTER INDEX "{module}"."Tool_account_name_1_key" RENAME TO "Tool_account_name_4_key";"#),
    )
    .await;

    let unique = tool_unique_index_defs(&pool, &module).await;
    assert_eq!(unique.len(), 1, "got {unique:?}");
    assert!(unique[0].contains("\"Tool_account_name_0_key\""), "got {unique:?}");

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

/// Every unique index on `module.table` other than its primary key.
async fn unique_index_defs(pool: &pylon_pgcon::PgPool, module: &str, table: &str) -> Vec<String> {
    let rows = pool
        .query_typed(
            &format!(
                "SELECT (indexdef)::text FROM pg_indexes \
                 WHERE schemaname = '{module}' AND tablename = '{table}' \
                 AND indexdef LIKE 'CREATE UNIQUE%' AND indexname NOT LIKE '%\\_pkey' ORDER BY indexname"
            ),
            &[],
            &ExtensionOids::default(),
        )
        .await
        .unwrap();
    rows.iter()
        .map(|row| match row {
            DecodedValue::Str(s) => s.clone(),
            other => panic!("expected an index definition, got {other:?}"),
        })
        .collect()
}

/// Removing `Exclusive` from a property left its unique index enforcing a
/// uniqueness nothing declared. This database was restored from a dump old
/// enough that Postgres named the index itself.
#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_property_no_longer_exclusive_drops_its_unique_index() {
    let module = unique_module("live_migdiff_propexcl");
    let mut before = widened_exclusive_schema(&module, &["installation", "name"]);
    before.types[0].properties[1].is_exclusive = true;
    let after = widened_exclusive_schema(&module, &["installation", "name"]);

    let pool = test_pool().await;
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    migrate_from_export(
        &pool,
        &before,
        &after,
        &format!(r#"ALTER INDEX "{module}"."Tool_installation_key" RENAME TO "Tool_installation_idx";"#),
    )
    .await;

    let unique = unique_index_defs(&pool, &module, "Tool").await;
    assert_eq!(
        unique.len(),
        1,
        "only the composite exclusive is declared, got {unique:?}"
    );
    assert!(unique[0].contains("Tool_installation_name_0_key"), "got {unique:?}");

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

/// A dumped junction table carries its `target` uniqueness as an inline
/// `UNIQUE (target)` constraint, which `DROP INDEX` refuses to touch.
#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_multilink_no_longer_exclusive_drops_its_junction_constraint() {
    let module = unique_module("live_migdiff_mlexcl");
    let related = |exclusive: bool| pylon_core::schema::MultiLinkDescriptor {
        name: "related".into(),
        target: format!("{module}::Tool"),
        through: None,
        nullable: true,
        description: None,
        default_pyql: None,
        on_delete: vec![],
        is_exclusive: exclusive,
    };
    let mut before = widened_exclusive_schema(&module, &["installation", "name"]);
    before.types[0].multilinks = vec![related(true)];
    let mut after = before.clone();
    after.types[0].multilinks = vec![related(false)];

    let pool = test_pool().await;
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    pool.batch_execute(&export_schema(&before).unwrap()).await.unwrap();
    assert_eq!(
        unique_index_defs(&pool, &module, "Tool.related").await.len(),
        1,
        "the dump should make the junction unique on target to begin with"
    );
    migrate(&pool, &before, &after).await;

    let unique = unique_index_defs(&pool, &module, "Tool.related").await;
    assert!(unique.is_empty(), "nothing declares it any more, got {unique:?}");

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

/// A `MaxLen`-carrying `str` property turning into an enum — the shape the
/// jaldis schema uses for every string property, so this was every text →
/// enum change in that codebase.
///
/// `ALTER COLUMN … TYPE` re-validates the column's constraints against the
/// *new* type, and the length check is written over `text`, so the migration
/// failed outright with "function char_length(…ClientPlatform) does not
/// exist" — on a populated table and on an empty one alike, which is why no
/// amount of shadow-database verification would have surfaced it. Only an
/// apply against a real Postgres shows it: the statement order looks
/// perfectly reasonable as text.
///
/// `note` keeps its own check across the migration, so this also pins the
/// other half — every check comes off the table, and the ones the schema
/// still declares have to be back on it by the end.
#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_checked_text_column_can_become_an_enum() {
    let module = unique_module("live_migdiff_enumcast");

    let checked = |name: &str, len: u32| PropertyDescriptor {
        check_constraints: vec![format!("char_length(\"{name}\") <= {len}")],
        ..text_prop(name)
    };
    let v1 = SchemaDescriptor {
        types: vec![TypeDescriptor {
            name: "ClientRelease".into(),
            module: module.clone(),
            table: "ClientRelease".into(),
            abstract_: false,
            materialized: true,
            description: None,
            parents: vec![],
            interfaces: vec![],
            bases: vec![],
            properties: vec![id_prop(), checked("platform", 16), checked("note", 8)],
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
    };

    let pool = test_pool().await;
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    pool.batch_execute(&export_schema(&v1).unwrap()).await.unwrap();

    let insert = query::compile(
        &format!("insert {module}::ClientRelease {{ platform := 'Android', note := 'ship it' }}"),
        &v1,
    )
    .unwrap();
    assert_eq!(pool.execute_typed(&insert.sql, &[]).await.unwrap(), 1);

    // v2: `platform` becomes a new enum, `note` is untouched.
    let mut v2 = v1.clone();
    v2.enums = vec![EnumDescriptor {
        name: "ClientPlatform".into(),
        module: module.clone(),
        members: vec!["Android".into(), "IOS".into(), "Windows".into()],
    }];
    v2.types[0].properties[1] = PropertyDescriptor {
        pg_type: format!("\"{module}\".\"ClientPlatform\""),
        check_constraints: vec![],
        ..text_prop("platform")
    };

    let live = pylon_core::introspect::introspect_db_state(&pool).await.unwrap();
    let steps = diff_schema_steps(&v2, &live, &HashMap::new()).unwrap();
    for step in &steps {
        for op in step.resolved_ddl(&HashMap::new()) {
            pool.batch_execute(&op.sql)
                .await
                .unwrap_or_else(|e| panic!("applying `{}` failed: {e}", op.sql));
        }
    }

    let select = query::compile(&format!("select {module}::ClientRelease {{ note }}"), &v2).unwrap();
    let rows = pool
        .query_typed(&select.sql, &[], &ExtensionOids::default())
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "the existing row should have survived, got {rows:?}");

    let checks = pool
        .query_typed(
            &format!(
                "SELECT (conname)::text FROM pg_constraint \
                 WHERE conrelid = '\"{module}\".\"ClientRelease\"'::regclass AND contype = 'c' \
                 ORDER BY conname"
            ),
            &[],
            &ExtensionOids::default(),
        )
        .await
        .unwrap();
    let names: Vec<String> = checks
        .iter()
        .map(|row| match row {
            DecodedValue::Str(s) => s.clone(),
            other => panic!("expected a constraint name, got {other:?}"),
        })
        .collect();
    assert!(
        names.iter().any(|n| n.starts_with("ClientRelease_note_")),
        "the check on the untouched column has to be back on the table, got {names:?}"
    );
    assert!(
        !names.iter().any(|n| n.starts_with("ClientRelease_platform_")),
        "the length check over `text` is gone for good, got {names:?}"
    );

    // And nothing is left over: `introspect_db_state` did not record table
    // CHECK constraints at all, so a second diff proposed adding every one of
    // them again — `ADD CONSTRAINT` under a name the table already carries,
    // which is an error, so `watch` could not run against any schema that
    // declares a `MaxLen`.
    let after = pylon_core::introspect::introspect_db_state(&pool).await.unwrap();
    let again = diff_schema_steps(&v2, &after, &HashMap::new()).unwrap();
    let residue: Vec<String> = again
        .iter()
        .flat_map(|s| s.resolved_ddl(&HashMap::new()))
        .map(|op| op.sql)
        .filter(|sql| sql.contains("CONSTRAINT"))
        .collect();
    assert!(
        residue.is_empty(),
        "an applied schema should propose no further constraint work, got {residue:?}"
    );

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

/// A required link added to `Visual`, filled from the backlink of an
/// exclusive multilink on `DesignSystem`. The fill's subquery starts from
/// `Visual` again under its own alias, so the reference back to the row being
/// updated has to name the target table — a bare `"id"` there is ambiguous
/// between the two and PostgreSQL refuses the UPDATE.
#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_required_link_fills_from_an_exclusive_multilinks_backlink() {
    let module = unique_module("live_diff_backlink_fill");
    let system_q = format!("{module}::DesignSystem");
    let visual_q = format!("{module}::Visual");
    let bare = |name: &str| TypeDescriptor {
        name: name.into(),
        module: module.clone(),
        table: name.into(),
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
    };
    let v1 = SchemaDescriptor {
        types: vec![
            TypeDescriptor {
                multilinks: vec![pylon_core::schema::MultiLinkDescriptor {
                    is_exclusive: true,
                    ..multilink("visuals", &visual_q)
                }],
                ..bare("DesignSystem")
            },
            bare("Visual"),
        ],
        ..Default::default()
    };

    let pool = test_pool().await;
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    pool.batch_execute(&export_schema(&v1).unwrap()).await.unwrap();

    for (system, visuals) in [("first", ["a", "b"]), ("second", ["c", "d"])] {
        let insert = query::compile(
            &format!(
                "insert {system_q} {{ name := '{system}', visuals := {{ \
                 (insert {visual_q} {{ name := '{}' }}), (insert {visual_q} {{ name := '{}' }}) }} }}",
                visuals[0], visuals[1]
            ),
            &v1,
        )
        .unwrap();
        pool.execute_typed(&insert.sql, &[]).await.unwrap();
    }

    let mut v2 = v1.clone();
    v2.types[1].links = vec![link("design_system", &system_q)];

    let live = pylon_core::introspect::introspect_db_state(&pool).await.unwrap();
    let required = pylon_core::diff::detect_fill_required(&v2, &live);
    assert_eq!(
        required.len(),
        1,
        "the new required link needs a fill, got {required:?}"
    );
    let fill_sql = query::compile_fill_expr(&visual_q, &format!(".<visuals[is {system_q}]"), &v2).unwrap();
    let fills = vec![(
        required[0].module.clone(),
        required[0].table.clone(),
        required[0].column.clone(),
        fill_sql,
    )];
    let steps = diff_schema_steps_with_renames_and_fills(&v2, &live, &[], &[], &fills).unwrap();
    for step in &steps {
        for op in step.resolved_ddl(&HashMap::new()) {
            pool.batch_execute(&op.sql)
                .await
                .unwrap_or_else(|e| panic!("applying `{}` failed: {e}", op.sql));
        }
    }

    let select = query::compile(
        &format!("select {visual_q} {{ name, system := .design_system.name }} order by .name"),
        &v2,
    )
    .unwrap();
    let rows = pool
        .query_typed(&select.sql, &[], &ExtensionOids::default())
        .await
        .unwrap();
    let pairs: Vec<String> = rows.iter().map(|row| format!("{row:?}")).collect();
    assert_eq!(pairs.len(), 4, "every visual should have survived, got {pairs:?}");
    for (row, expected) in pairs.iter().zip(["first", "first", "second", "second"]) {
        assert!(
            row.contains(&format!("\"{expected}\"")),
            "each visual should belong to its own design system, got {pairs:?}"
        );
    }

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_scalar_function_reading_a_new_table_migrates_with_it() {
    // Scalar functions are created ahead of the tables, since a column
    // default may call one; Postgres's create-time body check then rejected
    // one that reads a table the same migration creates.
    let module = unique_module("live_migdiff_fn_table");
    let schema = SchemaDescriptor {
        types: vec![TypeDescriptor {
            name: "Widget".into(),
            module: module.clone(),
            table: "Widget".into(),
            abstract_: false,
            materialized: true,
            description: None,
            parents: vec![],
            interfaces: vec![],
            bases: vec![],
            properties: vec![id_prop(), text_prop("code")],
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
        functions: vec![pylon_core::schema::FunctionDescriptor {
            name: "widget_count".into(),
            module: module.clone(),
            params: vec![],
            return_pg_type: "int8".into(),
            return_is_object: false,
            return_is_set: false,
            return_is_polymorphic: false,
            volatility: "stable".into(),
            body: format!("select count({module}::Widget)"),
        }],
        ..Default::default()
    };

    let pool = test_pool().await;
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    let empty = schema_to_db_state(&SchemaDescriptor::default());
    let steps = diff_schema_steps(&schema, &empty, &HashMap::new()).unwrap();
    // One transaction, the way `migration apply` runs a transactional step.
    let mut sql = String::from("BEGIN;\n");
    for step in &steps {
        for op in step.resolved_ddl(&HashMap::new()) {
            sql.push_str(&op.sql);
            sql.push('\n');
        }
    }
    sql.push_str("COMMIT;\n");
    pool.batch_execute(&sql).await.unwrap();

    let insert = query::compile(&format!("insert {module}::Widget {{ code := 'a' }}"), &schema).unwrap();
    pool.execute_typed(&insert.sql, &[]).await.unwrap();
    let count = query::compile(&format!("select {module}::widget_count()"), &schema).unwrap();
    let rows = pool
        .query_typed(&count.sql, &[], &ExtensionOids::default())
        .await
        .unwrap();
    assert_eq!(rows, vec![DecodedValue::Composite(vec![DecodedValue::I64(1)])]);

    pool.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{module}\" CASCADE;"))
        .await
        .unwrap();
}
