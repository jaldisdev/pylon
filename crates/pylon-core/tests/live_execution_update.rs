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

//! Live-Postgres tests for the bare `UPDATE` statement: a filtered scalar
//! property update, a self-referential update expression that reads the
//! row's *existing* value (`age := .age + 1`), replacing a single link
//! (both from an existing row and from a nested `insert`, the latter
//! exercising `IrUpdate::nested_ctes`' WITH-CTE hoisting), and the
//! `RETURNING id` shape every update implicitly gets (`Compiler::
//! compile_update` always returns `pk_returning`, same as `DELETE` — see
//! `live_execution_delete.rs`). `+=`/`-=` multi-link
//! append/remove semantics are already covered in depth by
//! `live_execution_linkprops.rs`, so this file is scoped to plain
//! scalar/single-link `:=` updates, which had no live coverage of their
//! own anywhere in the suite before this file (only indirectly, as setup
//! steps inside other files' scenarios).
//!
//! Gated behind `#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]` and `PYLON_PGCON_TEST_DSN`, mirroring every
//! other file in this suite. Run with:
//!
//! ```text
//! PYLON_PGCON_TEST_DSN=postgresql://postgres:postgres@localhost:5432/pylon_live_test \
//!     cargo test -p pylon-core --test live_execution_update -- --ignored
//! ```

mod common;

use common::*;
use pylon_core::export::export_schema;
use pylon_core::query;
use pylon_core::schema::{PropertyDescriptor, SchemaDescriptor, TypeDescriptor};
use pylon_pgcon::ExtensionOids;
use pylon_value::DecodedValue;
use std::collections::HashSet;

fn ty(name: &str, module: &str, properties: Vec<PropertyDescriptor>) -> TypeDescriptor {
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

fn int_prop(name: &str) -> PropertyDescriptor {
    let mut p = text_prop(name);
    p.pg_type = "int8".into();
    p
}

fn schema_with_post(module: &str) -> SchemaDescriptor {
    let person = ty("Person", module, vec![id_prop(), text_prop("name"), int_prop("age")]);
    let mut post = ty("Post", module, vec![id_prop(), text_prop("title")]);
    post.links = vec![link("author", &format!("{module}::Person"))];
    SchemaDescriptor {
        types: vec![person, post],
        ..Default::default()
    }
}

async fn bootstrap(pool: &pylon_pgcon::PgPool, sd: &SchemaDescriptor) {
    pool.batch_execute(&pylon_core::stdlib::export_stdlib()).await.unwrap();
    pool.batch_execute(&export_schema(sd).unwrap()).await.unwrap();
}

async fn exec(pool: &pylon_pgcon::PgPool, sd: &SchemaDescriptor, pyql: &str) {
    let compiled = query::compile(pyql, sd).unwrap();
    pool.execute_typed(&compiled.sql, &[]).await.unwrap();
}

async fn rows_of(pool: &pylon_pgcon::PgPool, sd: &SchemaDescriptor, pyql: &str) -> Vec<DecodedValue> {
    let compiled = query::compile(pyql, sd).unwrap();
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

fn as_str(v: &DecodedValue) -> &str {
    match v {
        DecodedValue::Str(s) => s,
        other => panic!("expected Str, got {other:?}"),
    }
}

fn as_i64(v: &DecodedValue) -> i64 {
    match v {
        DecodedValue::I64(n) => *n,
        other => panic!("expected I64, got {other:?}"),
    }
}

fn as_uuid(v: &DecodedValue) -> [u8; 16] {
    match v {
        DecodedValue::Uuid(u) => *u,
        other => panic!("expected Uuid, got {other:?}"),
    }
}

/// An interface with two implementors, each carrying the interface's own
/// `access_grants` multi-link. The interface's junction table is a view
/// over the implementors' own, so only those can be written to.
fn brand_schema(module: &str) -> SchemaDescriptor {
    let brand_q = format!("{module}::Brand");
    let grant_q = format!("{module}::AccessGrant");
    let implementor = |name: &str| {
        let mut td = ty(name, module, vec![id_prop(), text_prop("name")]);
        td.interfaces = vec![brand_q.clone()];
        td.multilinks = vec![multilink("access_grants", &grant_q)];
        td
    };
    let mut brand = ty("Brand", module, vec![id_prop(), text_prop("name")]);
    brand.abstract_ = true;
    brand.multilinks = vec![multilink("access_grants", &grant_q)];
    SchemaDescriptor {
        types: vec![
            brand,
            implementor("CorporateBrand"),
            implementor("ProductBrand"),
            ty("AccessGrant", module, vec![id_prop(), text_prop("role")]),
        ],
        ..Default::default()
    }
}

/// The grant roles one brand of `type_name` named `name` holds.
async fn grant_roles(pool: &pylon_pgcon::PgPool, sd: &SchemaDescriptor, type_name: &str, name: &str) -> Vec<String> {
    let rows = rows_of(
        pool,
        sd,
        &format!("select {type_name} {{ name, access_grants: {{ role }} }} filter .name = '{name}'"),
    )
    .await;
    assert_eq!(rows.len(), 1, "expected exactly one {type_name} named {name}");
    let DecodedValue::Composite(shape) = &rows[0] else {
        panic!("expected a Composite-shaped row, got {:?}", rows[0])
    };
    let DecodedValue::Array(grants) = &shape[3] else {
        panic!("expected an Array for access_grants, got {:?}", shape[3])
    };
    grants.iter().map(|g| as_str(field(g, 2)).to_string()).collect()
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_with_bound_update_of_an_interface_appends_to_the_implementors_junction() {
    // The rows a `with` binding names still belong to one concrete
    // implementor each, so the append has to fan out to that implementor's
    // own junction table — the interface's is a view, and Postgres refuses
    // to insert into it ("cannot insert into view").
    let module = unique_module("live_update_iface_ml");
    let sd = brand_schema(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!("insert {module}::CorporateBrand {{ name := 'Test Brand' }}"),
    )
    .await;
    exec(
        &pool,
        &sd,
        &format!("insert {module}::ProductBrand {{ name := 'Other Brand' }}"),
    )
    .await;

    exec(
        &pool,
        &sd,
        &format!(
            "with brand := (select detached {module}::Brand filter .name = 'Test Brand' limit 1), \
             grant := (insert {module}::AccessGrant {{ role := 'User' }}), \
             addition := (update brand set {{ access_grants += grant }}) \
             select grant {{ id }} limit 1"
        ),
    )
    .await;

    assert_eq!(
        grant_roles(&pool, &sd, &format!("{module}::CorporateBrand"), "Test Brand").await,
        vec!["User".to_string()],
        "the grant should land on the brand the binding named"
    );
    assert!(
        grant_roles(&pool, &sd, &format!("{module}::ProductBrand"), "Other Brand")
            .await
            .is_empty(),
        "the other implementor's rows must be untouched"
    );
}

/// Every grant role in the database, in order.
async fn all_grant_roles(pool: &pylon_pgcon::PgPool, sd: &SchemaDescriptor, module: &str) -> Vec<String> {
    let rows = rows_of(
        pool,
        sd,
        &format!("select {module}::AccessGrant {{ role }} order by .role"),
    )
    .await;
    rows.iter().map(|r| as_str(field(r, 2)).to_string()).collect()
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_with_bound_guarded_insert_runs_its_insert() {
    // `g := (insert T { … }) if cond else {}` compiles to a select *over* an
    // insert, and a data-modifying statement cannot sit inside another CTE's
    // body — so the insert has to be hoisted into a CTE of its own. Emitted
    // in place it was dropped, leaving the binding reading the whole table.
    let module = unique_module("live_update_guarded_insert");
    let sd = brand_schema(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!("insert {module}::CorporateBrand {{ name := 'Test Brand' }}"),
    )
    .await;
    exec(
        &pool,
        &sd,
        &format!("insert {module}::AccessGrant {{ role := 'Unrelated' }}"),
    )
    .await;

    let guarded = |name: &str| {
        format!(
            "with brand := (select {module}::CorporateBrand filter .name = '{name}' limit 1), \
             grant := (insert {module}::AccessGrant {{ role := 'User' }}) if exists(brand) else {{}} \
             select grant {{ role }}"
        )
    };

    let rows = rows_of(&pool, &sd, &guarded("No Such Brand")).await;
    assert!(
        rows.is_empty(),
        "a guarded insert whose condition fails inserts nothing"
    );
    assert_eq!(
        all_grant_roles(&pool, &sd, &module).await,
        vec!["Unrelated".to_string()],
        "the binding must not read rows the insert never wrote"
    );

    let rows = rows_of(&pool, &sd, &guarded("Test Brand")).await;
    assert_eq!(rows.len(), 1, "the guarded insert should yield its one new row");
    assert_eq!(as_str(field(&rows[0], 2)), "User");
    assert_eq!(
        all_grant_roles(&pool, &sd, &module).await,
        vec!["Unrelated".to_string(), "User".to_string()]
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_guarded_insert_appended_to_an_interface_links_only_the_new_row() {
    let module = unique_module("live_update_guarded_append");
    let sd = brand_schema(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!("insert {module}::CorporateBrand {{ name := 'Test Brand' }}"),
    )
    .await;
    exec(
        &pool,
        &sd,
        &format!("insert {module}::AccessGrant {{ role := 'Unrelated' }}"),
    )
    .await;

    exec(
        &pool,
        &sd,
        &format!(
            "with grantee := (select {module}::CorporateBrand filter .name = 'Test Brand' limit 1), \
             brand := (select detached {module}::Brand filter .name = 'Test Brand' limit 1), \
             grant := (insert {module}::AccessGrant {{ role := 'User' }}) if exists(grantee) else {{}}, \
             addition := (update brand set {{ access_grants += grant }}) \
             select grant {{ role }} limit 1"
        ),
    )
    .await;

    assert_eq!(
        grant_roles(&pool, &sd, &format!("{module}::CorporateBrand"), "Test Brand").await,
        vec!["User".to_string()],
        "only the inserted grant should be linked, not every grant in the table"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_with_bound_update_of_an_interface_removes_from_the_implementors_junction() {
    let module = unique_module("live_update_iface_ml_rm");
    let sd = brand_schema(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!("insert {module}::CorporateBrand {{ name := 'Test Brand' }}"),
    )
    .await;
    exec(
        &pool,
        &sd,
        &format!("insert {module}::AccessGrant {{ role := 'User' }}"),
    )
    .await;
    exec(
        &pool,
        &sd,
        &format!("insert {module}::AccessGrant {{ role := 'Viewer' }}"),
    )
    .await;
    exec(
        &pool,
        &sd,
        &format!(
            "update {module}::CorporateBrand filter .name = 'Test Brand' \
             set {{ access_grants := (select {module}::AccessGrant) }}"
        ),
    )
    .await;

    exec(
        &pool,
        &sd,
        &format!(
            "with brand := (select detached {module}::Brand filter .name = 'Test Brand' limit 1), \
             removal := (update brand set {{ access_grants -= (select {module}::AccessGrant filter .role = 'Viewer') }}) \
             select removal {{ id }}"
        ),
    )
    .await;

    assert_eq!(
        grant_roles(&pool, &sd, &format!("{module}::CorporateBrand"), "Test Brand").await,
        vec!["User".to_string()],
        "only the removed grant should be gone"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn update_with_filter_modifies_only_matching_rows() {
    let module = unique_module("live_update_filter");
    let sd = schema_with_post(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Alice', age := 30 }}"),
    )
    .await;
    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Bob', age := 40 }}"),
    )
    .await;

    exec(
        &pool,
        &sd,
        &format!("update {module}::Person filter .name = 'Alice' set {{ age := 99 }}"),
    )
    .await;

    let rows = rows_of(
        &pool,
        &sd,
        &format!("select {module}::Person {{ name, age }} order by .name"),
    )
    .await;
    assert_eq!(as_i64(field(&rows[0], 3)), 99, "Alice should be updated");
    assert_eq!(as_i64(field(&rows[1], 3)), 40, "Bob must be untouched");
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn update_self_referential_expression_reads_the_existing_row_value() {
    let module = unique_module("live_update_self_ref");
    let sd = schema_with_post(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Alice', age := 30 }}"),
    )
    .await;

    exec(
        &pool,
        &sd,
        &format!("update {module}::Person filter .name = 'Alice' set {{ age := .age + 1 }}"),
    )
    .await;

    let rows = rows_of(&pool, &sd, &format!("select {module}::Person {{ age }}")).await;
    assert_eq!(
        as_i64(field(&rows[0], 2)),
        31,
        "age must be read-then-incremented, not overwritten blind"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn update_replaces_a_single_link() {
    let module = unique_module("live_update_link");
    let sd = schema_with_post(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Alice', age := 30 }}"),
    )
    .await;
    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Bob', age := 40 }}"),
    )
    .await;
    exec(
        &pool,
        &sd,
        &format!(
            "insert {module}::Post {{ title := 'Hello', author := (select {module}::Person filter .name = 'Alice') }}"
        ),
    )
    .await;

    exec(&pool, &sd, &format!(
        "update {module}::Post filter .title = 'Hello' set {{ author := (select {module}::Person filter .name = 'Bob') }}"
    )).await;

    let rows = rows_of(&pool, &sd, &format!("select {module}::Post {{ author: {{ name }} }}")).await;
    assert_eq!(rows.len(), 1);
    // Post's shape: [type-tag, author]; author link's own row: [type-tag, name].
    let author = field(&rows[0], 2);
    assert_eq!(
        as_str(field(author, 2)),
        "Bob",
        "the link should now point at Bob, got {rows:?}"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn update_replaces_a_single_link_with_a_nested_insert() {
    let module = unique_module("live_update_nested_link");
    let sd = schema_with_post(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Alice', age := 30 }}"),
    )
    .await;
    exec(
        &pool,
        &sd,
        &format!(
            "insert {module}::Post {{ title := 'Hello', author := (select {module}::Person filter .name = 'Alice') }}"
        ),
    )
    .await;

    // The link value is sourced from a brand-new row, not an existing one —
    // exercises `IrUpdate::nested_ctes`' WITH-CTE hoisting (`Compiler::
    // compile_update`), not just `compile_insert`'s.
    exec(
        &pool,
        &sd,
        &format!(
            "update {module}::Post filter .title = 'Hello' \
         set {{ author := (select (insert {module}::Person {{ name := 'Bob', age := 40 }}) {{ id }}) }}"
        ),
    )
    .await;

    let people = rows_of(
        &pool,
        &sd,
        &format!("select {module}::Person {{ name }} order by .name"),
    )
    .await;
    assert_eq!(
        people.len(),
        2,
        "the nested insert must have actually created a new Person row"
    );

    let rows = rows_of(&pool, &sd, &format!("select {module}::Post {{ author: {{ name }} }}")).await;
    assert_eq!(rows.len(), 1);
    let author = field(&rows[0], 2);
    assert_eq!(
        as_str(field(author, 2)),
        "Bob",
        "the link should now point at the newly-inserted Bob, got {rows:?}"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn update_returns_the_ids_of_the_rows_it_touched() {
    let module = unique_module("live_update_returning");
    let sd = schema_with_post(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Alice', age := 30 }}"),
    )
    .await;
    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Bob', age := 40 }}"),
    )
    .await;

    let alice_id = {
        let rows = rows_of(&pool, &sd, &format!("select {module}::Person filter .name = 'Alice'")).await;
        as_uuid(field(&rows[0], 1))
    };

    let touched = rows_of(
        &pool,
        &sd,
        &format!("update {module}::Person filter .name = 'Alice' set {{ age := 31 }}"),
    )
    .await;
    assert_eq!(touched.len(), 1);
    assert_eq!(as_uuid(field(&touched[0], 1)), alice_id);

    // A non-matching filter touches (and returns) nothing.
    let none_touched = rows_of(
        &pool,
        &sd,
        &format!("update {module}::Person filter .name = 'Nobody' set {{ age := 0 }}"),
    )
    .await;
    assert!(none_touched.is_empty());

    let ages: HashSet<i64> = rows_of(&pool, &sd, &format!("select {module}::Person {{ age }}"))
        .await
        .iter()
        .map(|r| as_i64(field(r, 2)))
        .collect();
    assert_eq!(ages, HashSet::from([31, 40]));
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn an_upsert_runs_exactly_one_of_its_two_branches() {
    // `(insert …) if not exists x else (update x set …)` — both branches are
    // data-modifying CTEs, which Postgres runs whether or not anything reads
    // them, so each has to carry its own condition. Asserted against the rows:
    // a branch guarded only on the read side leaves identical-looking SQL.
    let module = unique_module("live_upsert");
    let sd = schema_with_post(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    let upsert = format!(
        "with existing := (select {module}::Person filter .name = 'Alice' limit 1) \
         select ((insert {module}::Person {{ name := 'Alice', age := 30 }}) \
         if not exists existing else (update existing set {{ age := 31 }}))"
    );

    exec(&pool, &sd, &upsert).await;
    let rows = rows_of(&pool, &sd, &format!("select {module}::Person {{ name, age }}")).await;
    assert_eq!(
        rows.len(),
        1,
        "the first run should insert exactly one row, got {rows:?}"
    );
    assert_eq!(as_i64(field(&rows[0], 3)), 30, "the update branch must not have run");

    exec(&pool, &sd, &upsert).await;
    let rows = rows_of(&pool, &sd, &format!("select {module}::Person {{ name, age }}")).await;
    assert_eq!(rows.len(), 1, "the second run must not insert again, got {rows:?}");
    assert_eq!(as_i64(field(&rows[0], 3)), 31, "the update branch should have run");
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn an_assert_on_a_pointer_actually_raises() {
    // `p := assert_exists(.posts { … })` compiles the pointer from the
    // argument and checks the rows it aggregates. Exercised live twice over:
    // an assert dropped on the floor still yields a perfectly good query that
    // simply never raises, and the first attempt at this emitted SQL Postgres
    // rejected outright ("PL/pgSQL functions cannot accept type record[]").
    let module = unique_module("live_assert_ptr");
    let mut sd = schema_with_post(&module);
    let person = sd.types.iter_mut().find(|t| t.name == "Person").expect("Person");
    person.multilinks = vec![multilink("posts", &format!("{module}::Post"))];
    // `posts` is what this test links through, so `Post.author` is beside the
    // point and only in the way as a required link.
    let post = sd.types.iter_mut().find(|t| t.name == "Post").expect("Post");
    post.links[0].nullable = true;
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Alice', age := 30 }}"),
    )
    .await;

    let pyql = format!("select {module}::Person {{ name, p := assert_exists(.posts {{ title }}) }}");
    let compiled = query::compile(&pyql, &sd).unwrap();
    let error = pool
        .query_typed(&compiled.sql, &[], &ExtensionOids::default())
        .await
        .expect_err("assert_exists over an empty pointer must raise")
        .to_string();
    assert!(
        error.contains("assert_exists"),
        "the raise should come from the assert, got: {error}"
    );

    exec(
        &pool,
        &sd,
        &format!("update {module}::Person filter .name = 'Alice' set {{ posts := (insert {module}::Post {{ title := 'Hello' }}) }}"),
    )
    .await;
    let rows = rows_of(&pool, &sd, &pyql).await;
    assert_eq!(
        rows.len(),
        1,
        "with a post present the assert should pass, got {rows:?}"
    );

    // The limited form's other direction: a set that does satisfy the assert
    // must still come back, rather than the wider check tripping on rows the
    // limit was there to drop.
    let limited =
        format!("select {module}::Person {{ name, p := (select assert_distinct(.posts {{ title }}) limit 1) }}");
    let rows = rows_of(&pool, &sd, &limited).await;
    assert_eq!(rows.len(), 1, "a distinct set should pass under a limit, got {rows:?}");
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn assert_distinct_on_a_pointer_catches_duplicate_rows() {
    // The check compares the aggregated rows rendered as text, so this proves
    // the rendering distinguishes rows the way row equality would: two posts
    // by the same author make `.posts.author` a set with a repeat in it.
    let module = unique_module("live_assert_distinct");
    let mut sd = schema_with_post(&module);
    let person = sd.types.iter_mut().find(|t| t.name == "Person").expect("Person");
    person.multilinks = vec![multilink("posts", &format!("{module}::Post"))];
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Alice', age := 30 }}"),
    )
    .await;
    for title in ["First", "Second"] {
        exec(
            &pool,
            &sd,
            &format!(
                "update {module}::Person filter .name = 'Alice' set {{ posts += (insert {module}::Post \
                 {{ title := '{title}', author := (select detached {module}::Person filter .name = 'Alice' limit 1) }}) }}"
            ),
        )
        .await;
    }

    let pyql = format!("select {module}::Person {{ name, a := assert_distinct(.posts.author {{ name }}) }}");
    let compiled = query::compile(&pyql, &sd).unwrap();
    let error = pool
        .query_typed(&compiled.sql, &[], &ExtensionOids::default())
        .await
        .expect_err("two posts by one author make the author set non-distinct")
        .to_string();
    assert!(
        error.contains("assert_distinct"),
        "the raise should come from the assert, got: {error}"
    );

    // The assert is the inner select's *subject*, so it sees the whole set
    // while `limit 1` narrows only what comes back. Checking the limited set
    // instead would find one row, be trivially distinct, and never raise —
    // which is what makes this the load-bearing case, not a variation.
    let limited =
        format!("select {module}::Person {{ name, a := (select assert_distinct(.posts.author {{ name }}) limit 1) }}");
    let compiled = query::compile(&limited, &sd).unwrap();
    let error = pool
        .query_typed(&compiled.sql, &[], &ExtensionOids::default())
        .await
        .expect_err("the limit must not narrow what the assert checks")
        .to_string();
    assert!(
        error.contains("assert_distinct"),
        "the raise should come from the assert, got: {error}"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn an_assert_on_a_single_object_pointer_checks_its_row() {
    // A single link, or a union of them, is emitted as one record rather than
    // an array; casting that record straight to `text[]` is what Postgres
    // rejected ("cannot cast type record to text[]").
    let module = unique_module("live_assert_single");
    let sd = schema_with_post(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!(
            "insert {module}::Post {{ title := 'Hello', author := (insert {module}::Person {{ name := 'Alice', age := 30 }}) }}"
        ),
    )
    .await;

    let single = format!("select {module}::Post {{ title, a := assert_distinct(.author {{ name }}) }}");
    let rows = rows_of(&pool, &sd, &single).await;
    assert_eq!(rows.len(), 1, "a single author is distinct, got {rows:?}");

    let repeated_union = format!(
        "select {module}::Post {{ title, a := (select assert_distinct(.author union .author) {{ name }} limit 1) }}"
    );
    let compiled = query::compile(&repeated_union, &sd).unwrap();
    let error = pool
        .query_typed(&compiled.sql, &[], &ExtensionOids::default())
        .await
        .expect_err("the same author twice is not distinct")
        .to_string();
    assert!(
        error.contains("assert_distinct"),
        "the raise should come from the assert, got: {error}"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn an_asserted_multilink_value_checks_its_targets() {
    // `posts := assert_distinct(a union b)` — the check runs over the targets
    // before they become junction rows. Unwrapping the assert would compile
    // just as well and never raise, which is what this rules out; the inner
    // value is also evaluated once, so an `insert` inside it cannot run twice.
    let module = unique_module("live_ml_assert");
    let mut sd = schema_with_post(&module);
    let person = sd.types.iter_mut().find(|t| t.name == "Person").expect("Person");
    person.multilinks = vec![multilink("posts", &format!("{module}::Post"))];
    let post = sd.types.iter_mut().find(|t| t.name == "Post").expect("Post");
    post.links[0].nullable = true;
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Alice', age := 30 }}"),
    )
    .await;
    exec(&pool, &sd, &format!("insert {module}::Post {{ title := 'One' }}")).await;

    // The same post on both sides of the union: distinct must refuse it.
    let dupe = format!(
        "with p := (select {module}::Post limit 1) \
         update {module}::Person filter .name = 'Alice' \
         set {{ posts := assert_distinct(p union p) }}"
    );
    let compiled = query::compile(&dupe, &sd).unwrap();
    let error = pool
        .execute_typed(&compiled.sql, &[])
        .await
        .expect_err("a repeated target must be refused")
        .to_string();
    assert!(
        error.contains("assert_distinct"),
        "the raise should come from the assert, got: {error}"
    );

    // And a genuinely distinct set still lands.
    let ok = format!(
        "with p := (select {module}::Post limit 1) \
         update {module}::Person filter .name = 'Alice' set {{ posts := assert_distinct(p) }}"
    );
    exec(&pool, &sd, &ok).await;
    let rows = rows_of(
        &pool,
        &sd,
        &format!("select {module}::Person {{ name, p := .posts {{ title }} }}"),
    )
    .await;
    assert_eq!(rows.len(), 1, "the update should have landed, got {rows:?}");
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_single_link_upsert_writes_exactly_one_branch() {
    // `author := (update p set { … }) if exists(p) else (insert Person { … })`
    // where `p` is a binding the nested statements read: the binding has to
    // come before them, and the branch that writes nothing must not stop the
    // update from happening.
    let module = unique_module("live_update_link_upsert");
    let sd = schema_with_post(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Alice', age := 30 }}"),
    )
    .await;
    exec(
        &pool,
        &sd,
        &format!(
            "insert {module}::Post {{ title := 'Hello', author := (select {module}::Person filter .name = 'Alice') }}"
        ),
    )
    .await;

    let upsert = |name: &str| {
        format!(
            "with p := (select {module}::Person filter .name = '{name}' limit 1) \
             update {module}::Post filter .title = 'Hello' set {{ \
               author := (update p set {{ age := p.age + 1 }}) if exists(p) \
                 else (insert {module}::Person {{ name := '{name}', age := 1 }}) \
             }}"
        )
    };
    exec(&pool, &sd, &upsert("Bob")).await;
    exec(&pool, &sd, &upsert("Alice")).await;

    let people = rows_of(
        &pool,
        &sd,
        &format!("select {module}::Person {{ name, age }} order by .name"),
    )
    .await;
    let got: Vec<(String, i64)> = people
        .iter()
        .map(|r| (as_str(field(r, 2)).to_string(), as_i64(field(r, 3))))
        .collect();
    assert_eq!(got, vec![("Alice".to_string(), 31), ("Bob".to_string(), 1)]);

    let posts = rows_of(&pool, &sd, &format!("select {module}::Post {{ author: {{ name }} }}")).await;
    assert_eq!(as_str(field(field(&posts[0], 2), 2)), "Alice");
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn a_coalesced_insert_runs_only_when_nothing_exists() {
    let module = unique_module("live_update_coalesce_insert");
    let sd = schema_with_post(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    let get_or_create = format!(
        "with existing := (select {module}::Person filter .name = 'Carol' limit 1), \
           p := (existing ?? (insert {module}::Person {{ name := 'Carol', age := 7 }})) \
         select p {{ name }}"
    );
    for _ in 0..2 {
        let found = rows_of(&pool, &sd, &get_or_create).await;
        assert_eq!(found.len(), 1, "both runs return the one Carol, got {found:?}");
    }
    let people = rows_of(&pool, &sd, &format!("select {module}::Person {{ name }}")).await;
    assert_eq!(people.len(), 1, "the second run must not insert again, got {people:?}");
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn an_assert_raises_the_message_it_was_given() {
    let module = unique_module("live_assert_message");
    let sd = schema_with_post(&module);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    let pyql = format!(
        "with p := assert_exists((select {module}::Person filter .name = 'Nobody' limit 1), message := 'no such person') \
         select p {{ name }}"
    );
    let compiled = query::compile(&pyql, &sd).unwrap();
    let error = pool
        .query_typed(&compiled.sql, &[], &ExtensionOids::default())
        .await
        .expect_err("asserting a missing person must raise")
        .to_string();
    assert!(error.contains("no such person"), "got: {error}");
}
