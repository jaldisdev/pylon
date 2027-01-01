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

//! Live-Postgres tests for `INSERT` shapes not covered elsewhere: a nested
//! `insert` used as a link's value (`author := (select (insert Person
//! {...}) { id })` — the only spelling Pylon accepts; a bare `(insert ...)`
//! is still rejected with a "use SELECT (INSERT …) { id }" error, since
//! only `SELECT` is valid there), `select (insert ...) { ... }` chaining
//! (reading the newly inserted row's own fields back out, not just its
//! `id`), and a multilink assigned directly at insert time (`members :=
//! {...}`) rather than appended after the fact via `+=`. `+=`/`-=`
//! multi-link mutation and link-property (`Through[...]`) round-tripping
//! are already covered in depth by `live_execution_linkprops.rs` and
//! `live_execution_backlinks.rs`; this file is scoped to the three shapes
//! above, none of which had any live coverage before this file.
//!
//! The nested-insert-as-link-value case is hoisted into its own `WITH` CTE
//! at compile time (`Compiler::compile_link_subquery` /
//! `IrInsert::nested_ctes`) — Postgres has no way to run a nested `INSERT`
//! inside another statement's value list otherwise. A first attempt at this
//! feature (a different session) tried inlining it as an ordinary subquery
//! instead; that compiled but silently dropped the nested INSERT and
//! selected an unrelated, arbitrary pre-existing row. The CTE-hoisting
//! approach here was verified correct manually against real Postgres before
//! being wired into the compiler.
//!
//! Gated behind `#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]` and `PYLON_PGCON_TEST_DSN`, mirroring every
//! other file in this suite. Run with:
//!
//! ```text
//! PYLON_PGCON_TEST_DSN=postgresql://postgres:postgres@localhost:5432/pylon_live_test \
//!     cargo test -p pylon-core --test live_execution_insert_nested -- --ignored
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

fn as_array(v: &DecodedValue) -> &[DecodedValue] {
    match v {
        DecodedValue::Array(items) => items,
        other => panic!("expected Array, got {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn insert_link_value_from_a_nested_insert_subquery() {
    let module = unique_module("live_insert_nested_link");
    let person = ty("Person", &module, vec![id_prop(), text_prop("name"), int_prop("age")]);
    let mut post = ty("Post", &module, vec![id_prop(), text_prop("title")]);
    post.links = vec![link("author", &format!("{module}::Person"))];
    let sd = SchemaDescriptor {
        types: vec![person, post],
        ..Default::default()
    };
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(
        &pool,
        &sd,
        &format!(
            "insert {module}::Post {{ \
             title := 'Hello', \
             author := (select (insert {module}::Person {{ name := 'Alice', age := 30 }}) {{ id }}) \
         }}"
        ),
    )
    .await;

    let people = rows_of(&pool, &sd, &format!("select {module}::Person {{ name, age }}")).await;
    assert_eq!(
        people.len(),
        1,
        "the nested insert must have actually created the Person row"
    );
    assert_eq!(as_str(field(&people[0], 2)), "Alice");
    assert_eq!(as_i64(field(&people[0], 3)), 30);

    let posts = rows_of(
        &pool,
        &sd,
        &format!("select {module}::Post {{ title, author: {{ name }} }}"),
    )
    .await;
    assert_eq!(posts.len(), 1);
    let author = field(&posts[0], 3);
    assert_eq!(
        as_str(field(author, 2)),
        "Alice",
        "Post.author must point at the row the nested insert created"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn select_insert_shape_chaining_reads_the_newly_inserted_rows_fields() {
    let module = unique_module("live_insert_select_chain");
    let person = ty("Person", &module, vec![id_prop(), text_prop("name"), int_prop("age")]);
    let sd = SchemaDescriptor {
        types: vec![person],
        ..Default::default()
    };
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    // Not just RETURNING the id — the outer shape reads back real fields
    // of the row the inner insert just created.
    let rows = rows_of(
        &pool,
        &sd,
        &format!("select (insert {module}::Person {{ name := 'Bob', age := 25 }}) {{ name, age }}"),
    )
    .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(as_str(field(&rows[0], 2)), "Bob");
    assert_eq!(as_i64(field(&rows[0], 3)), 25);

    // And the row is durably there afterward, not just visible transiently
    // in the chained shape.
    let after = rows_of(&pool, &sd, &format!("select {module}::Person {{ name }}")).await;
    assert_eq!(after.len(), 1);
    assert_eq!(as_str(field(&after[0], 2)), "Bob");
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn insert_assigns_a_multilink_directly_not_via_append() {
    let module = unique_module("live_insert_multilink_assign");
    let person = ty("Person", &module, vec![id_prop(), text_prop("name")]);
    let mut team = ty("Team", &module, vec![id_prop(), text_prop("name")]);
    team.multilinks = vec![multilink("members", &format!("{module}::Person"))];
    let sd = SchemaDescriptor {
        types: vec![person, team],
        ..Default::default()
    };
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    exec(&pool, &sd, &format!("insert {module}::Person {{ name := 'Alice' }}")).await;
    exec(&pool, &sd, &format!("insert {module}::Person {{ name := 'Bob' }}")).await;

    // `:=` at insert time (not `+=` on an already-existing row) — a
    // different code path in `Compiler::compile_insert`'s multilink
    // handling than the append/remove path `live_execution_linkprops.rs`
    // already covers.
    exec(
        &pool,
        &sd,
        &format!(
            "insert {module}::Team {{ \
             name := 'Alpha', \
             members := {module}::Person \
         }}"
        ),
    )
    .await;

    let teams = rows_of(&pool, &sd, &format!("select {module}::Team {{ members: {{ name }} }}")).await;
    assert_eq!(teams.len(), 1);
    let members = as_array(field(&teams[0], 2));
    let names: HashSet<String> = members.iter().map(|m| as_str(field(m, 2)).to_string()).collect();
    assert_eq!(names, HashSet::from(["Alice".to_string(), "Bob".to_string()]));
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn insert_multilink_value_from_a_nested_insert_links_only_the_row_it_wrote() {
    // The same wrapper as the link-value case above, on a multi-link. Read as
    // a plain select it dropped the insert and linked every existing row of
    // the target type instead -- silently, so only the junction rows a real
    // database ends up holding show it.
    let module = unique_module("live_insert_multilink_nested");
    let person = ty("Person", &module, vec![id_prop(), text_prop("name")]);
    let mut team = ty("Team", &module, vec![id_prop(), text_prop("name")]);
    team.multilinks = vec![multilink("members", &format!("{module}::Person"))];
    let sd = SchemaDescriptor {
        types: vec![person, team],
        ..Default::default()
    };
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    // A bystander the statement knows nothing about: it must not be linked.
    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Bystander' }}"),
    )
    .await;

    exec(
        &pool,
        &sd,
        &format!(
            "insert {module}::Team {{ \
             name := 'Alpha', \
             members := (select (insert {module}::Person {{ name := 'Alice' }}) {{ id }}) \
         }}"
        ),
    )
    .await;

    let people = rows_of(&pool, &sd, &format!("select {module}::Person {{ name }}")).await;
    assert_eq!(people.len(), 2, "the nested insert has to have run");

    let teams = rows_of(&pool, &sd, &format!("select {module}::Team {{ members: {{ name }} }}")).await;
    assert_eq!(teams.len(), 1);
    let members = as_array(field(&teams[0], 2));
    let names: HashSet<String> = members.iter().map(|m| as_str(field(m, 2)).to_string()).collect();
    assert_eq!(
        names,
        HashSet::from(["Alice".to_string()]),
        "only the row the statement wrote may be linked"
    );
}

/// The names in a `members: { name }` set read off the first row at `index`.
fn member_names(row: &DecodedValue, index: usize) -> HashSet<String> {
    as_array(field(row, index))
        .iter()
        .map(|m| as_str(field(m, 2)).to_string())
        .collect()
}

fn names(of: &[&str]) -> HashSet<String> {
    of.iter().map(|s| s.to_string()).collect()
}

/// Inserts a team whose `members` are `value` and checks both what the
/// statement returns and what a later read finds.
async fn assert_members_returned(
    pool: &pylon_pgcon::PgPool,
    sd: &SchemaDescriptor,
    module: &str,
    value: &str,
    expected: &[&str],
) {
    // Postgres shows no statement's CTE writes to the rest of it, so a shape
    // reading the link back off the tables found none of the nested inserts.
    let returned = rows_of(
        pool,
        sd,
        &format!(
            "select (insert {module}::Team {{ name := 'Alpha', members := {value} }}) {{ name, members: {{ name }} }}"
        ),
    )
    .await;
    assert_eq!(returned.len(), 1);
    assert_eq!(member_names(&returned[0], 3), names(expected), "returned by the insert");

    let stored = rows_of(
        pool,
        sd,
        &format!("select {module}::Team {{ members: {{ name }} }} filter .name = 'Alpha'"),
    )
    .await;
    assert_eq!(member_names(&stored[0], 2), names(expected), "read back afterwards");
}

fn team_schema(module: &str, members: pylon_core::schema::MultiLinkDescriptor) -> SchemaDescriptor {
    let person = ty("Person", module, vec![id_prop(), text_prop("name")]);
    let mut team = ty("Team", module, vec![id_prop(), text_prop("name")]);
    team.multilinks = vec![members];
    SchemaDescriptor {
        types: vec![person, team],
        ..Default::default()
    }
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn insert_returns_every_nested_insert_of_a_multilink() {
    let module = unique_module("live_insert_ml_returns");
    let sd = team_schema(&module, multilink("members", &format!("{module}::Person")));
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    assert_members_returned(
        &pool,
        &sd,
        &module,
        &format!("{{ (insert {module}::Person {{ name := 'Ann' }}), (insert {module}::Person {{ name := 'Ben' }}), (insert {module}::Person {{ name := 'Cy' }}) }}"),
        &["Ann", "Ben", "Cy"],
    )
    .await;
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn insert_returns_nested_inserts_beside_existing_multilink_targets() {
    let module = unique_module("live_insert_ml_returns_mixed");
    let sd = team_schema(&module, multilink("members", &format!("{module}::Person")));
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;
    exec(&pool, &sd, &format!("insert {module}::Person {{ name := 'Old' }}")).await;
    exec(
        &pool,
        &sd,
        &format!("insert {module}::Person {{ name := 'Bystander' }}"),
    )
    .await;

    assert_members_returned(
        &pool,
        &sd,
        &module,
        &format!("{{ (insert {module}::Person {{ name := 'Ann' }}), (select {module}::Person filter .name = 'Old') }}"),
        &["Ann", "Old"],
    )
    .await;
}

#[tokio::test]
#[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
async fn insert_returns_every_nested_insert_of_a_multilink_with_link_properties() {
    let module = unique_module("live_insert_ml_returns_props");
    let mut sd = team_schema(
        &module,
        multilink_through(
            "members",
            &format!("{module}::Person"),
            &format!("{module}::Membership"),
        ),
    );
    let mut membership = ty("Membership", &module, vec![id_prop(), text_prop("role")]);
    membership.junction = true;
    sd.types.push(membership);
    let pool = test_pool().await;
    bootstrap(&pool, &sd).await;

    let returned = rows_of(
        &pool,
        &sd,
        &format!(
            "select (insert {module}::Team {{ name := 'Alpha', members := {{ \
             (insert {module}::Person {{ name := 'Ann' }}) {{ @role := 'admin' }}, \
             (insert {module}::Person {{ name := 'Ben' }}) {{ @role := 'member' }} }} }}) \
             {{ members: {{ name, @role }} }}"
        ),
    )
    .await;
    let roles: HashSet<(String, String)> = as_array(field(&returned[0], 2))
        .iter()
        .map(|m| (as_str(field(m, 2)).to_string(), as_str(field(m, 3)).to_string()))
        .collect();
    assert_eq!(
        roles,
        HashSet::from([
            ("Ann".to_string(), "admin".to_string()),
            ("Ben".to_string(), "member".to_string()),
        ])
    );
}
