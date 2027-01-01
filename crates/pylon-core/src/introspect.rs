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

//! PostgreSQL pg_catalog introspection for schema diffing — a direct Rust
//! port of `pylon.schema._introspect.introspect_db_state`. Queries the live
//! database and returns a `DbState` describing the current user-managed
//! schema structure. System schemas (`_pylon`, `pg_*`, `information_schema`)
//! are excluded automatically; the `public` Postgres schema is treated as
//! the `default` Pylon module.
//!
//! Every query here projects its SELECT list as `(col1, col2, ...) AS
//! result` (a single-column composite) or a bare `col AS result`, matching
//! `pylon-pgcon`'s `decode_result_column`, which only ever decodes column
//! 0 — the same convention `pylon-core`'s own SQL emission uses, reused
//! here rather than teaching `pylon-pgcon` a second, more general
//! "decode every column" path for this one caller.

use crate::diff::dump::{
    ConstraintKind, DbDump, DumpAttribute, DumpColumn, DumpComposite, DumpConstraint, DumpDomain, DumpEnum,
    DumpFunction, DumpIndex, DumpSequence, DumpTable, DumpTrigger, DumpView,
};
use crate::diff::{
    DbColumn, DbComposite, DbCompositeAttr, DbDomain, DbEnum, DbForeignKey, DbFunction, DbFunctionName, DbIndex,
    DbSequence, DbState, DbTable, DbTriggerFunction, DbView,
};
use pylon_pgcon::PgPool;
use pylon_value::DecodedValue;

pub type Result<T> = std::result::Result<T, pylon_pgcon::Error>;

// Excluded from the module-listing query only — public is handled as "default".
const SCHEMA_LIST_EXCLUDES: [&str; 5] = ["_pylon", "public", "pg_catalog", "information_schema", "pg_toast"];

// Excluded from all object queries (tables, enums, …) — public is included
// here so we pick up default-module objects.
const OBJECT_EXCLUDES: [&str; 4] = ["_pylon", "pg_catalog", "information_schema", "pg_toast"];

fn pg_to_module(schema: &str) -> String {
    if schema == "public" {
        "default".to_string()
    } else {
        schema.to_string()
    }
}

fn exclude_param(excludes: &[&str]) -> DecodedValue {
    DecodedValue::Array(excludes.iter().map(|s| DecodedValue::Str((*s).to_string())).collect())
}

fn ddl_hash(text: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(text.as_bytes())[..8])
}

async fn query(pool: &PgPool, sql: &str, params: &[DecodedValue]) -> Result<Vec<DecodedValue>> {
    pool.query_typed(sql, params, &pool.types()).await
}

/// Destructures a `DecodedValue::Composite`'s fields into a fixed-size
/// array, or `None` if the row's shape doesn't match — defensive, should
/// never actually happen for these hand-written queries.
fn fields<const N: usize>(row: DecodedValue) -> Option<[DecodedValue; N]> {
    match row {
        DecodedValue::Composite(fields) => fields.try_into().ok(),
        _ => None,
    }
}

fn as_str(v: DecodedValue) -> Option<String> {
    match v {
        DecodedValue::Str(s) => Some(s),
        _ => None,
    }
}

fn as_bool(v: DecodedValue) -> Option<bool> {
    match v {
        DecodedValue::Bool(b) => Some(b),
        _ => None,
    }
}

fn as_opt_str(v: DecodedValue) -> Option<String> {
    match v {
        DecodedValue::Null => None,
        DecodedValue::Str(s) => Some(s),
        _ => None,
    }
}

fn as_i64(v: DecodedValue) -> Option<i64> {
    match v {
        DecodedValue::I64(i) => Some(i),
        _ => None,
    }
}

const SCHEMAS_SQL: &str = r#"
    SELECT nspname AS result
    FROM pg_namespace
    WHERE nspname NOT LIKE 'pg_%'
      AND nspname <> ALL($1::text[])
    ORDER BY nspname
"#;

const ENUMS_SQL: &str = r#"
    SELECT (n.nspname, t.typname, e.enumlabel) AS result
    FROM pg_type t
    JOIN pg_namespace n ON n.oid = t.typnamespace
    JOIN pg_enum e ON e.enumtypid = t.oid
    WHERE t.typtype = 'e'
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
    ORDER BY n.nspname, t.typname, e.enumsortorder
"#;

const DOMAINS_SQL: &str = r#"
    SELECT (n.nspname, t.typname) AS result
    FROM pg_type t
    JOIN pg_namespace n ON n.oid = t.typnamespace
    WHERE t.typtype = 'd'
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
    ORDER BY n.nspname, t.typname
"#;

/// Standalone composite types — what a tuple compiles to (see
/// `schema::tuple_type`). `relkind = 'c'` is what separates them from the
/// row type every table and view also has: those share `typtype = 'c'` but
/// are owned by a relation, and dropping one is not a thing a migration can
/// do on its own.
///
/// Attributes come back one per row, in attribute order — which is part of a
/// composite's identity here, since a tuple's members are read by position.
/// `LEFT JOIN`, so a type with no attributes at all is still reported.
const COMPOSITES_SQL: &str = r#"
    SELECT (n.nspname, t.typname, a.attname, format_type(a.atttypid, a.atttypmod)) AS result
    FROM pg_type t
    JOIN pg_namespace n ON n.oid = t.typnamespace
    JOIN pg_class c ON c.oid = t.typrelid
    LEFT JOIN pg_attribute a
        ON a.attrelid = t.typrelid AND a.attnum > 0 AND NOT a.attisdropped
    WHERE t.typtype = 'c'
      AND c.relkind = 'c'
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
    ORDER BY n.nspname, t.typname, a.attnum
"#;

const DOMAIN_CHECKS_SQL: &str = r#"
    SELECT (n.nspname, t.typname, c.conname) AS result
    FROM pg_constraint c
    JOIN pg_type t ON t.oid = c.contypid
    JOIN pg_namespace n ON n.oid = t.typnamespace
    WHERE c.contype = 'c'
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
    ORDER BY n.nspname, t.typname, c.conname
"#;

const TABLES_SQL: &str = r#"
    SELECT (n.nspname, c.relname) AS result
    FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE c.relkind = 'r'
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
    ORDER BY n.nspname, c.relname
"#;

const COLUMNS_SQL: &str = r#"
    SELECT (
        a.attname,
        pg_catalog.format_type(a.atttypid, a.atttypmod),
        NOT a.attnotnull,
        a.attgenerated = 's',
        CASE WHEN a.atthasdef AND a.attgenerated = '' THEN
            pg_catalog.pg_get_expr(d.adbin, d.adrelid)
        END
    ) AS result
    FROM pg_attribute a
    JOIN pg_class c ON c.oid = a.attrelid
    JOIN pg_namespace n ON n.oid = c.relnamespace
    LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
    WHERE n.nspname = $1
      AND c.relname = $2
      AND a.attnum > 0
      AND NOT a.attisdropped
    ORDER BY a.attnum
"#;

const FKS_SQL: &str = r#"
    SELECT (con.conname, a.attname, n2.nspname, c2.relname) AS result
    FROM pg_constraint con
    JOIN pg_class c ON c.oid = con.conrelid
    JOIN pg_namespace n ON n.oid = c.relnamespace
    JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = con.conkey[1]
    JOIN pg_class c2 ON c2.oid = con.confrelid
    JOIN pg_namespace n2 ON n2.oid = c2.relnamespace
    WHERE con.contype = 'f'
      AND n.nspname = $1
      AND c.relname = $2
"#;

const INDEXES_SQL: &str = r#"
    SELECT (i.relname, ix.indisunique, am.amname, COALESCE((
        SELECT string_agg(a.attname, ',' ORDER BY k.ord)
        FROM unnest(ix.indkey) WITH ORDINALITY AS k(attnum, ord)
        JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum
    ), ''), pg_get_expr(ix.indpred, ix.indrelid)) AS result
    FROM pg_index ix
    JOIN pg_class i ON i.oid = ix.indexrelid
    JOIN pg_am am ON am.oid = i.relam
    JOIN pg_class t ON t.oid = ix.indrelid
    JOIN pg_namespace n ON n.oid = t.relnamespace
    WHERE ix.indisprimary = false
      AND n.nspname = $1
      AND t.relname = $2
"#;

const SEQUENCES_SQL: &str = r#"
    SELECT (schemaname, sequencename) AS result
    FROM pg_sequences
    WHERE schemaname NOT LIKE 'pg_%'
      AND schemaname <> ALL($1::text[])
    ORDER BY schemaname, sequencename
"#;

const VIEWS_SQL: &str = r#"
    SELECT (table_schema, table_name, view_definition) AS result
    FROM information_schema.views
    WHERE table_schema NOT LIKE 'pg_%'
      AND table_schema <> ALL($1::text[])
    ORDER BY table_schema, table_name
"#;

const FUNCTIONS_SQL: &str = r#"
    SELECT (n.nspname, p.proname, pg_get_functiondef(p.oid)) AS result
    FROM pg_proc p
    JOIN pg_namespace n ON n.oid = p.pronamespace
    WHERE p.prokind = 'f'
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
    ORDER BY n.nspname, p.proname
"#;

// Every non-internal trigger, not just constraint triggers (`tgconstraint
// != 0`) — that used to exclude `pylon_cache_invalidate` and `@pylon.signal`
// capture triggers (both plain `CREATE TRIGGER`s, not `CREATE CONSTRAINT
// TRIGGER`s) from ever being recognized as "already present", so the diff
// engine proposed recreating every one of them on every single
// `migration create`/`watch` run, forever, even with zero schema changes
// (confirmed live against the demo project).
const TRIGGERS_SQL: &str = r#"
    SELECT (t.tgname, n.nspname, c.relname, pn.nspname, p.proname) AS result
    FROM pg_trigger t
    JOIN pg_class c ON c.oid = t.tgrelid
    JOIN pg_namespace n ON n.oid = c.relnamespace
    JOIN pg_proc p ON p.oid = t.tgfoid
    JOIN pg_namespace pn ON pn.oid = p.pronamespace
    WHERE NOT t.tgisinternal
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
    ORDER BY n.nspname, c.relname, t.tgname
"#;

// Table CHECK constraints, which went unrecorded entirely: `DbTable.checks`
// was left empty, so against a live database Phase 6c saw every declared
// check as missing and re-added it (`ADD CONSTRAINT` on a name already there
// is an error, so `watch` failed outright on any schema using `MaxLen` and
// friends), and Phase 11.9 could never drop a stale one.
//
// `contype = 'c'` only: PostgreSQL 17 began cataloguing `NOT NULL` as a
// constraint of its own (`contype = 'n'`), and nullability is compared
// through `DbColumn.nullable`.
const CHECKS_SQL: &str = r#"
    SELECT (con.conname, n.nspname, c.relname) AS result
    FROM pg_constraint con
    JOIN pg_class c ON c.oid = con.conrelid
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE con.contype = 'c'
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
    ORDER BY n.nspname, c.relname, con.conname
"#;

// Trigger functions no trigger runs — what a drop aimed at the wrong
// schema leaves behind.
const ORPHANED_TRIGGER_FUNCTIONS_SQL: &str = r#"
    SELECT (n.nspname, p.proname) AS result
    FROM pg_proc p
    JOIN pg_namespace n ON n.oid = p.pronamespace
    WHERE p.prorettype = 'trigger'::regtype
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
      AND NOT EXISTS (SELECT 1 FROM pg_trigger t WHERE t.tgfoid = p.oid)
      AND NOT EXISTS (
          SELECT 1 FROM pg_depend d
          WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e'
      )
    ORDER BY n.nspname, p.proname
"#;

const EXTENSIONS_SQL: &str = r#"
    SELECT extname AS result
    FROM pg_extension
    ORDER BY extname
"#;

/// Query pg_catalog and return a `DbState` describing the live database.
pub async fn introspect_db_state(pool: &PgPool) -> Result<DbState> {
    let mut state = DbState::default();
    let schema_excludes = exclude_param(&SCHEMA_LIST_EXCLUDES);
    let object_excludes = exclude_param(&OBJECT_EXCLUDES);

    // The default module always exists (mapped to public).
    state.schemas.push("default".to_string());

    // User-defined modules (non-default).
    for row in query(pool, SCHEMAS_SQL, std::slice::from_ref(&schema_excludes)).await? {
        if let Some(nspname) = as_str(row) {
            state.schemas.push(nspname);
        }
    }

    // Enums (collect members per enum — consecutive rows share a key,
    // thanks to `ORDER BY n.nspname, t.typname, e.enumsortorder`).
    let mut current_enum: Option<(String, String)> = None;
    let mut members: Vec<String> = Vec::new();
    for row in query(pool, ENUMS_SQL, std::slice::from_ref(&object_excludes)).await? {
        let Some([schema, name, member]) = fields::<3>(row) else {
            continue;
        };
        let (Some(schema), Some(name), Some(member)) = (as_str(schema), as_str(name), as_str(member)) else {
            continue;
        };
        let key = (schema, name);
        if current_enum.as_ref() != Some(&key) {
            if let Some((cs, cn)) = current_enum.take() {
                state.enums.push(DbEnum {
                    schema: pg_to_module(&cs),
                    name: cn,
                    members: std::mem::take(&mut members),
                });
            }
            current_enum = Some(key);
        }
        members.push(member);
    }
    if let Some((cs, cn)) = current_enum {
        state.enums.push(DbEnum {
            schema: pg_to_module(&cs),
            name: cn,
            members,
        });
    }

    // Domains
    for row in query(pool, DOMAINS_SQL, std::slice::from_ref(&object_excludes)).await? {
        let Some([schema, name]) = fields::<2>(row) else {
            continue;
        };
        let (Some(schema), Some(name)) = (as_str(schema), as_str(name)) else {
            continue;
        };
        state.domains.push(DbDomain {
            schema: pg_to_module(&schema),
            name,
            checks: vec![],
        });
    }

    // Composite types (one row per attribute, consecutive rows sharing a
    // type — same shape as the enum loop above).
    let mut current_composite: Option<(String, String)> = None;
    let mut attributes: Vec<DbCompositeAttr> = Vec::new();
    for row in query(pool, COMPOSITES_SQL, std::slice::from_ref(&object_excludes)).await? {
        let Some([schema, name, attname, attr_type]) = fields::<4>(row) else {
            continue;
        };
        let (Some(schema), Some(name)) = (as_str(schema), as_str(name)) else {
            continue;
        };
        let key = (schema, name);
        if current_composite.as_ref() != Some(&key) {
            if let Some((cs, cn)) = current_composite.take() {
                state.composites.push(DbComposite {
                    schema: pg_to_module(&cs),
                    name: cn,
                    attributes: std::mem::take(&mut attributes),
                });
            }
            current_composite = Some(key);
        }
        // A composite with no attributes at all reports one row with none.
        if let (Some(attname), Some(attr_type)) = (as_str(attname), as_str(attr_type)) {
            attributes.push(DbCompositeAttr {
                name: attname,
                pg_type: attr_type,
            });
        }
    }
    if let Some((cs, cn)) = current_composite {
        state.composites.push(DbComposite {
            schema: pg_to_module(&cs),
            name: cn,
            attributes,
        });
    }

    // A domain's own CHECK constraints, so that editing one on a custom scalar
    // reaches an existing database rather than only a freshly created one.
    for row in query(pool, DOMAIN_CHECKS_SQL, std::slice::from_ref(&object_excludes)).await? {
        let Some([schema, name, constraint]) = fields::<3>(row) else {
            continue;
        };
        let (Some(schema), Some(name), Some(constraint)) = (as_str(schema), as_str(name), as_str(constraint)) else {
            continue;
        };
        let schema = pg_to_module(&schema);
        if let Some(domain) = state.domains.iter_mut().find(|d| d.schema == schema && d.name == name) {
            domain.checks.push(constraint);
        }
    }

    // Tables + columns + FKs + indexes
    for row in query(pool, TABLES_SQL, std::slice::from_ref(&object_excludes)).await? {
        let Some([pg_schema_v, name_v]) = fields::<2>(row) else {
            continue;
        };
        let (Some(pg_schema), Some(name)) = (as_str(pg_schema_v), as_str(name_v)) else {
            continue;
        };
        let module = pg_to_module(&pg_schema);

        let mut columns = Vec::new();
        for col in query(
            pool,
            COLUMNS_SQL,
            &[DecodedValue::Str(pg_schema.clone()), DecodedValue::Str(name.clone())],
        )
        .await?
        {
            let Some([attname, pg_type, nullable, is_generated, column_default]) = fields::<5>(col) else {
                continue;
            };
            let (Some(attname), Some(pg_type), Some(nullable), Some(is_generated)) = (
                as_str(attname),
                as_str(pg_type),
                as_bool(nullable),
                as_bool(is_generated),
            ) else {
                continue;
            };
            columns.push(DbColumn {
                name: attname,
                pg_type,
                nullable,
                is_generated,
                column_default: as_opt_str(column_default),
            });
        }

        let mut foreign_keys = Vec::new();
        for fk in query(
            pool,
            FKS_SQL,
            &[DecodedValue::Str(pg_schema.clone()), DecodedValue::Str(name.clone())],
        )
        .await?
        {
            let Some([conname, attname, ref_schema, ref_table]) = fields::<4>(fk) else {
                continue;
            };
            let (Some(conname), Some(attname), Some(ref_schema), Some(ref_table)) =
                (as_str(conname), as_str(attname), as_str(ref_schema), as_str(ref_table))
            else {
                continue;
            };
            foreign_keys.push(DbForeignKey {
                constraint_name: conname,
                local_column: attname,
                ref_schema: pg_to_module(&ref_schema),
                ref_table,
            });
        }

        let mut indexes = Vec::new();
        for idx in query(
            pool,
            INDEXES_SQL,
            &[DecodedValue::Str(pg_schema.clone()), DecodedValue::Str(name.clone())],
        )
        .await?
        {
            let Some([relname, is_unique, amname, cols, pred]) = fields::<5>(idx) else {
                continue;
            };
            let (Some(relname), Some(is_unique), Some(amname)) = (as_str(relname), as_bool(is_unique), as_str(amname))
            else {
                continue;
            };
            let columns = as_str(cols)
                .filter(|c| !c.is_empty())
                .map(|c| c.split(',').map(str::to_string).collect())
                .unwrap_or_default();
            indexes.push(DbIndex {
                name: relname,
                is_unique,
                method: amname,
                columns,
                predicate: as_opt_str(pred),
                // Read back from `pg_get_indexdef`'s key only when needed; a
                // plain column list is compared through `columns`.
                key: None,
            });
        }

        state.tables.push(DbTable {
            schema: module,
            name,
            columns,
            foreign_keys,
            indexes,
            checks: Vec::new(),
            triggers: Vec::new(),
        });
    }

    // Sequences
    for row in query(pool, SEQUENCES_SQL, std::slice::from_ref(&object_excludes)).await? {
        let Some([schema, name]) = fields::<2>(row) else {
            continue;
        };
        let (Some(schema), Some(name)) = (as_str(schema), as_str(name)) else {
            continue;
        };
        state.sequences.push(DbSequence {
            schema: pg_to_module(&schema),
            name,
        });
    }

    // Views
    for row in query(pool, VIEWS_SQL, std::slice::from_ref(&object_excludes)).await? {
        let Some([schema, name, definition]) = fields::<3>(row) else {
            continue;
        };
        let (Some(schema), Some(name), Some(definition)) = (as_str(schema), as_str(name), as_str(definition)) else {
            continue;
        };
        state.views.push(DbView {
            schema: pg_to_module(&schema),
            name,
            body_hash: ddl_hash(&definition),
        });
    }

    // Functions
    for row in query(pool, FUNCTIONS_SQL, std::slice::from_ref(&object_excludes)).await? {
        let Some([schema, name, definition]) = fields::<3>(row) else {
            continue;
        };
        let (Some(schema), Some(name), Some(definition)) = (as_str(schema), as_str(name), as_str(definition)) else {
            continue;
        };
        state.functions.push(DbFunction {
            schema: pg_to_module(&schema),
            name,
            body_hash: ddl_hash(&definition),
        });
    }

    // Constraint triggers (cross-table exclusive enforcement)
    for row in query(pool, TRIGGERS_SQL, std::slice::from_ref(&object_excludes)).await? {
        let Some([tgname, pg_schema, table_name, fn_schema, fn_name]) = fields::<5>(row) else {
            continue;
        };
        let (Some(tgname), Some(pg_schema), Some(table_name), Some(fn_schema), Some(fn_name)) = (
            as_str(tgname),
            as_str(pg_schema),
            as_str(table_name),
            as_str(fn_schema),
            as_str(fn_name),
        ) else {
            continue;
        };
        let module = pg_to_module(&pg_schema);
        state.add_trigger(&module, &table_name, &tgname);
        state.trigger_functions.push(DbTriggerFunction {
            schema: module,
            table: table_name,
            trigger: tgname,
            function_schema: pg_to_module(&fn_schema),
            function: fn_name,
        });
    }

    // Table CHECK constraints
    for row in query(pool, CHECKS_SQL, std::slice::from_ref(&object_excludes)).await? {
        let Some([conname, pg_schema, table_name]) = fields::<3>(row) else {
            continue;
        };
        let (Some(conname), Some(pg_schema), Some(table_name)) =
            (as_str(conname), as_str(pg_schema), as_str(table_name))
        else {
            continue;
        };
        state.add_check(&pg_to_module(&pg_schema), &table_name, &conname);
    }

    for row in query(
        pool,
        ORPHANED_TRIGGER_FUNCTIONS_SQL,
        std::slice::from_ref(&object_excludes),
    )
    .await?
    {
        let Some([schema, name]) = fields::<2>(row) else {
            continue;
        };
        let (Some(schema), Some(name)) = (as_str(schema), as_str(name)) else {
            continue;
        };
        state.orphaned_trigger_functions.push(DbFunctionName {
            schema: pg_to_module(&schema),
            name,
        });
    }

    // Installed extensions (no excludes — this list is small and deliberate).
    for row in query(pool, EXTENSIONS_SQL, &[]).await? {
        if let Some(extname) = as_str(row) {
            state.extensions.push(extname);
        }
    }

    Ok(state)
}

// ── Full dump (for squash) ────────────────────────────────────────────────────
//
// `DbState` above answers "does the database already have what the schema
// asks for". These queries answer a different question — "what exactly does
// this database hold" — for `pylon migration squash`, which has no compiled
// schema to re-render anything from and so needs the catalog's own DDL for
// every object it carries across. See `crate::diff::dump`.
//
// Every one of them skips objects an extension owns (`pg_depend.deptype =
// 'e'`): `CREATE EXTENSION vector` installs functions and operators into the
// schema it is created in, and a squash re-creating those by hand instead of
// saying `CREATE EXTENSION` would be both wrong and unrunnable.

/// Schema names as Postgres has them, `public` included — unlike
/// `SCHEMAS_SQL`, which leaves it out because `DbState` calls it `default`.
const DUMP_SCHEMAS_SQL: &str = r#"
    SELECT nspname AS result
    FROM pg_namespace
    WHERE nspname NOT LIKE 'pg_%'
      AND nspname <> ALL($1::text[])
      AND NOT EXISTS (
          SELECT 1 FROM pg_depend d
          WHERE d.classid = 'pg_namespace'::regclass AND d.objid = pg_namespace.oid AND d.deptype = 'e'
      )
    ORDER BY nspname
"#;

const DUMP_ENUMS_SQL: &str = r#"
    SELECT (n.nspname, t.typname, e.enumlabel) AS result
    FROM pg_type t
    JOIN pg_namespace n ON n.oid = t.typnamespace
    JOIN pg_enum e ON e.enumtypid = t.oid
    WHERE t.typtype = 'e'
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
      AND NOT EXISTS (
          SELECT 1 FROM pg_depend d
          WHERE d.classid = 'pg_type'::regclass AND d.objid = t.oid AND d.deptype = 'e'
      )
    ORDER BY n.nspname, t.typname, e.enumsortorder
"#;

const DUMP_DOMAINS_SQL: &str = r#"
    SELECT (
        n.nspname,
        t.typname,
        pg_catalog.format_type(t.typbasetype, t.typtypmod),
        t.typnotnull,
        t.typdefault
    ) AS result
    FROM pg_type t
    JOIN pg_namespace n ON n.oid = t.typnamespace
    WHERE t.typtype = 'd'
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
      AND NOT EXISTS (
          SELECT 1 FROM pg_depend d
          WHERE d.classid = 'pg_type'::regclass AND d.objid = t.oid AND d.deptype = 'e'
      )
    ORDER BY n.nspname, t.typname
"#;

const DUMP_DOMAIN_CHECKS_SQL: &str = r#"
    SELECT (n.nspname, t.typname, c.conname, pg_get_constraintdef(c.oid)) AS result
    FROM pg_constraint c
    JOIN pg_type t ON t.oid = c.contypid
    JOIN pg_namespace n ON n.oid = t.typnamespace
    WHERE c.contype = 'c'
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
    ORDER BY n.nspname, t.typname, c.conname
"#;

const DUMP_SEQUENCES_SQL: &str = r#"
    SELECT (
        n.nspname,
        c.relname,
        pg_catalog.format_type(s.seqtypid, NULL),
        s.seqstart,
        s.seqincrement,
        s.seqmin,
        s.seqmax,
        s.seqcycle
    ) AS result
    FROM pg_sequence s
    JOIN pg_class c ON c.oid = s.seqrelid
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
      AND NOT EXISTS (
          SELECT 1 FROM pg_depend d
          WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype IN ('a', 'i', 'e')
      )
    ORDER BY n.nspname, c.relname
"#;

const DUMP_TABLES_SQL: &str = r#"
    SELECT (n.nspname, c.relname) AS result
    FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE c.relkind = 'r'
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
      AND NOT EXISTS (
          SELECT 1 FROM pg_depend d
          WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e'
      )
    ORDER BY n.nspname, c.relname
"#;

const DUMP_COLUMNS_SQL: &str = r#"
    SELECT (
        a.attname,
        pg_catalog.format_type(a.atttypid, a.atttypmod),
        NOT a.attnotnull,
        CASE WHEN a.atthasdef AND a.attgenerated = '' THEN
            pg_catalog.pg_get_expr(d.adbin, d.adrelid)
        END,
        CASE WHEN a.attgenerated = 's' THEN
            pg_catalog.pg_get_expr(d.adbin, d.adrelid)
        END
    ) AS result
    FROM pg_attribute a
    JOIN pg_class c ON c.oid = a.attrelid
    JOIN pg_namespace n ON n.oid = c.relnamespace
    LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
    WHERE n.nspname = $1
      AND c.relname = $2
      AND a.attnum > 0
      AND NOT a.attisdropped
    ORDER BY a.attnum
"#;

const DUMP_CONSTRAINTS_SQL: &str = r#"
    SELECT (con.conname, con.contype::text, pg_get_constraintdef(con.oid), i.relname) AS result
    FROM pg_constraint con
    JOIN pg_class c ON c.oid = con.conrelid
    JOIN pg_namespace n ON n.oid = c.relnamespace
    LEFT JOIN pg_class i ON i.oid = con.conindid
    WHERE n.nspname = $1
      AND c.relname = $2
    ORDER BY con.conname
"#;

// Every valid index, the ones a constraint owns included — those are
// reported with their constraint's name so the emitter knows not to create
// them a second time. An invalid index (a `CONCURRENTLY` build that failed)
// is left out: it enforces nothing and reproducing it would be reproducing
// the failure.
const DUMP_INDEXES_SQL: &str = r#"
    SELECT (
        i.relname,
        pg_get_indexdef(ix.indexrelid),
        (SELECT con.conname FROM pg_constraint con WHERE con.conindid = ix.indexrelid LIMIT 1)
    ) AS result
    FROM pg_index ix
    JOIN pg_class i ON i.oid = ix.indexrelid
    JOIN pg_class t ON t.oid = ix.indrelid
    JOIN pg_namespace n ON n.oid = t.relnamespace
    WHERE ix.indisvalid
      AND n.nspname = $1
      AND t.relname = $2
    ORDER BY i.relname
"#;

const DUMP_TRIGGERS_SQL: &str = r#"
    SELECT (t.tgname, pg_get_triggerdef(t.oid)) AS result
    FROM pg_trigger t
    JOIN pg_class c ON c.oid = t.tgrelid
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE NOT t.tgisinternal
      AND n.nspname = $1
      AND c.relname = $2
    ORDER BY t.tgname
"#;

const DUMP_VIEWS_SQL: &str = r#"
    SELECT (n.nspname, c.relname, pg_get_viewdef(c.oid, true)) AS result
    FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE c.relkind = 'v'
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
      AND NOT EXISTS (
          SELECT 1 FROM pg_depend d
          WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e'
      )
    ORDER BY n.nspname, c.relname
"#;

/// Which relations each view reads, via the rewrite rule that is its
/// definition. A view over a view has to be created second, and a name says
/// nothing about which way round that is.
const DUMP_VIEW_DEPS_SQL: &str = r#"
    SELECT DISTINCT (dn.nspname, dc.relname, sn.nspname, sc.relname) AS result
    FROM pg_depend d
    JOIN pg_rewrite r ON r.oid = d.objid AND d.classid = 'pg_rewrite'::regclass
    JOIN pg_class dc ON dc.oid = r.ev_class
    JOIN pg_namespace dn ON dn.oid = dc.relnamespace
    JOIN pg_class sc ON sc.oid = d.refobjid AND d.refclassid = 'pg_class'::regclass
    JOIN pg_namespace sn ON sn.oid = sc.relnamespace
    WHERE dc.relkind = 'v'
      AND sc.oid <> dc.oid
      AND sc.relkind IN ('r', 'v', 'm', 'p', 'f')
      AND dn.nspname <> ALL($1::text[])
      AND sn.nspname <> ALL($1::text[])
    ORDER BY 1
"#;

const DUMP_FUNCTIONS_SQL: &str = r#"
    SELECT (
        n.nspname,
        p.proname,
        pg_get_function_identity_arguments(p.oid),
        pg_get_functiondef(p.oid)
    ) AS result
    FROM pg_proc p
    JOIN pg_namespace n ON n.oid = p.pronamespace
    WHERE p.prokind = 'f'
      AND n.nspname NOT LIKE 'pg_%'
      AND n.nspname <> ALL($1::text[])
      AND NOT EXISTS (
          SELECT 1 FROM pg_depend d
          WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e'
      )
    ORDER BY n.nspname, p.proname, pg_get_function_identity_arguments(p.oid)
"#;

/// Read the whole structure of the live database, DDL included — see
/// `crate::diff::dump` for what this is for and `diff_dumps` for what reads
/// it.
/// `introspect_db_state`, with every column default, view and function that
/// `target` also declares checked for already being what `target` would
/// create — and recorded as exactly that when it is.
///
/// Postgres keeps none of these as written. A default comes back deparsed
/// with casts added (`'USD'::"default"."Currency"`), a view as its rewritten
/// query, a function as `pg_get_functiondef`'s reformatting of it. Compared
/// against the target's own SQL they all differ, so a diff against a live
/// database re-proposed every one of them. Normalizing the text by hand
/// would have to know every rule of Postgres's deparser; instead the target's
/// version is created as a temporary object, and Postgres deparses both.
/// Everything runs in one transaction that is rolled back.
///
/// `type_renames` are the `(old_module, old_table, new_module, new_table)`
/// renames the diff is going to carry out: a table the target names after
/// one of them is looked for under its current name.
pub async fn introspect_db_state_against(
    pool: &PgPool,
    target: &crate::schema::SchemaDescriptor,
    type_renames: &[(String, String, String, String)],
) -> Result<DbState> {
    let mut state = introspect_db_state(pool).await?;
    let conn = pool.connection().await?;
    conn.batch_execute("BEGIN").await?;
    let result = reconcile(&conn, target, type_renames, &mut state).await;
    conn.batch_execute("ROLLBACK").await?;
    result?;
    Ok(state)
}

/// Runs `create` and then `read` under a savepoint that is always rolled
/// back, so neither a temporary object nor a failure outlives the check. A
/// target object that cannot be created (it reads something the database
/// does not have yet) is simply not equal: `None`.
async fn canonical(conn: &pylon_pgcon::PgConnection, create: &str, read: &str) -> Result<Option<DecodedValue>> {
    conn.batch_execute("SAVEPOINT pylon_canon").await?;
    let value = match conn.batch_execute(create).await {
        Ok(()) => conn
            .query_typed(read, &[], conn.types())
            .await
            .ok()
            .and_then(|rows| rows.into_iter().next()),
        Err(_) => None,
    };
    conn.batch_execute("ROLLBACK TO SAVEPOINT pylon_canon").await?;
    Ok(value)
}

fn sql_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn pg_schema_name(module: &str) -> &str {
    if module == "default" { "public" } else { module }
}

fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Where the table the target calls `(module, table)` is now, if one of
/// `type_renames` is what puts it there — junction tables included.
fn before_renames<'a>(
    module: &'a str,
    table: &'a str,
    type_renames: &'a [(String, String, String, String)],
) -> (std::borrow::Cow<'a, str>, std::borrow::Cow<'a, str>) {
    use std::borrow::Cow;
    for (old_mod, old_table, new_mod, new_table) in type_renames {
        if new_mod != module {
            continue;
        }
        if table == new_table {
            return (Cow::Borrowed(old_mod), Cow::Borrowed(old_table));
        }
        if let Some(suffix) = table.strip_prefix(new_table.as_str()).and_then(|r| r.strip_prefix('.')) {
            return (Cow::Borrowed(old_mod), Cow::Owned(format!("{old_table}.{suffix}")));
        }
    }
    (Cow::Borrowed(module), Cow::Borrowed(table))
}

async fn reconcile(
    conn: &pylon_pgcon::PgConnection,
    target: &crate::schema::SchemaDescriptor,
    type_renames: &[(String, String, String, String)],
    state: &mut DbState,
) -> Result<()> {
    let expected = crate::diff::schema_to_db_state(target);

    // Column defaults.
    for want_table in &expected.tables {
        let (schema, name) = before_renames(&want_table.schema, &want_table.name, type_renames);
        let Some(have_table) = state.tables.iter_mut().find(|t| t.schema == schema && t.name == name) else {
            continue;
        };
        for want_col in &want_table.columns {
            let Some(want) = want_col.column_default.as_deref() else {
                continue;
            };
            let Some(have_col) = have_table.columns.iter_mut().find(|c| c.name == want_col.name) else {
                continue;
            };
            let Some(have) = have_col.column_default.clone() else {
                continue;
            };
            if have == want {
                continue;
            }
            let create = format!(
                "CREATE TEMP TABLE \"_pylon_canon\" (c {} DEFAULT {want})",
                have_col.pg_type
            );
            let read = "SELECT pg_get_expr(d.adbin, d.adrelid) AS result FROM pg_attrdef d \
                        WHERE d.adrelid = 'pg_temp.\"_pylon_canon\"'::regclass";
            if let Some(DecodedValue::Str(canon)) = canonical(conn, &create, read).await?
                && canon == have
            {
                have_col.column_default = Some(want.to_string());
            }
        }
    }

    // Views.
    let views = crate::export::interface_view_ddl_with_names(target)
        .into_iter()
        .chain(crate::export::interface_junction_view_ddl_with_names(target));
    for (module, name, ddl) in views {
        let Some(have) = state.views.iter_mut().find(|v| v.schema == module && v.name == name) else {
            continue;
        };
        let want_hash = ddl_hash(&ddl);
        if have.body_hash == want_hash {
            continue;
        }
        let qualified = format!("{}.{}", quote_ident(pg_schema_name(&module)), quote_ident(&name));
        let Some(body) = ddl
            .strip_prefix("CREATE VIEW ")
            .or_else(|| ddl.strip_prefix("CREATE OR REPLACE VIEW "))
            .and_then(|rest| rest.strip_prefix(qualified.as_str()))
        else {
            continue;
        };
        let create = format!("CREATE TEMP VIEW \"_pylon_canon\"{body}");
        let read = format!(
            "SELECT (pg_get_viewdef('pg_temp.\"_pylon_canon\"'::regclass) = pg_get_viewdef({}::regclass)) AS result",
            sql_literal(&qualified)
        );
        if matches!(canonical(conn, &create, &read).await?, Some(DecodedValue::Bool(true))) {
            have.body_hash = want_hash;
        }
    }

    // Functions.
    for (module, name, ddl) in crate::export::function_ddl_with_names(target).unwrap_or_default() {
        let want_hash = ddl_hash(&ddl);
        let existing: Vec<usize> = state
            .functions
            .iter()
            .enumerate()
            .filter(|(_, f)| f.schema == module && f.name == name)
            .map(|(i, _)| i)
            .collect();
        if existing.is_empty() || existing.iter().all(|&i| state.functions[i].body_hash == want_hash) {
            continue;
        }
        let qualified = format!("{}.{}", quote_ident(pg_schema_name(&module)), quote_ident(&name));
        let Some(rest) = ddl
            .strip_prefix("CREATE OR REPLACE FUNCTION ")
            .and_then(|rest| rest.strip_prefix(qualified.as_str()))
        else {
            continue;
        };
        // Created under its own name: the body qualifies its parameters with
        // the function's name, which would name nothing in a renamed copy.
        let create = format!("CREATE FUNCTION pg_temp.{}{rest}", quote_ident(&name));
        // Everything `CREATE FUNCTION` can set, compared field by field.
        let read = format!(
            "SELECT EXISTS (\
                SELECT 1 FROM pg_proc w, pg_proc h JOIN pg_namespace n ON n.oid = h.pronamespace \
                WHERE w.pronamespace = pg_my_temp_schema() AND w.proname = {} \
                  AND n.nspname = {} AND h.proname = {} \
                  AND w.prosrc = h.prosrc AND w.prolang = h.prolang \
                  AND pg_get_function_arguments(w.oid) = pg_get_function_arguments(h.oid) \
                  AND pg_get_function_result(w.oid) = pg_get_function_result(h.oid) \
                  AND w.provolatile = h.provolatile AND w.proisstrict = h.proisstrict \
                  AND w.prosecdef = h.prosecdef AND w.proretset = h.proretset \
                  AND w.proparallel = h.proparallel AND w.proleakproof = h.proleakproof \
                  AND w.procost = h.procost AND w.prorows = h.prorows \
                  AND w.proconfig IS NOT DISTINCT FROM h.proconfig\
            ) AS result",
            sql_literal(&name),
            sql_literal(pg_schema_name(&module)),
            sql_literal(&name)
        );
        if matches!(canonical(conn, &create, &read).await?, Some(DecodedValue::Bool(true))) {
            for i in existing {
                state.functions[i].body_hash = want_hash.clone();
            }
        }
    }
    Ok(())
}

pub async fn introspect_db_dump(pool: &PgPool) -> Result<DbDump> {
    let mut dump = DbDump::default();
    let excludes = exclude_param(&OBJECT_EXCLUDES);
    let one = std::slice::from_ref(&excludes);

    for row in query(pool, DUMP_SCHEMAS_SQL, one).await? {
        if let Some(nspname) = as_str(row) {
            dump.schemas.push(nspname);
        }
    }

    for row in query(pool, EXTENSIONS_SQL, &[]).await? {
        if let Some(extname) = as_str(row) {
            dump.extensions.push(extname);
        }
    }

    // One row per member, consecutive rows sharing a type.
    for row in query(pool, DUMP_ENUMS_SQL, one).await? {
        let Some([schema, name, member]) = fields::<3>(row) else {
            continue;
        };
        let (Some(schema), Some(name), Some(member)) = (as_str(schema), as_str(name), as_str(member)) else {
            continue;
        };
        match dump.enums.last_mut() {
            Some(e) if e.schema == schema && e.name == name => e.members.push(member),
            _ => dump.enums.push(DumpEnum {
                schema,
                name,
                members: vec![member],
            }),
        }
    }

    for row in query(pool, DUMP_DOMAINS_SQL, one).await? {
        let Some([schema, name, base_type, not_null, default]) = fields::<5>(row) else {
            continue;
        };
        let (Some(schema), Some(name), Some(base_type), Some(not_null)) =
            (as_str(schema), as_str(name), as_str(base_type), as_bool(not_null))
        else {
            continue;
        };
        dump.domains.push(DumpDomain {
            schema,
            name,
            base_type,
            not_null,
            default_expr: as_opt_str(default),
            checks: Vec::new(),
        });
    }

    for row in query(pool, DUMP_DOMAIN_CHECKS_SQL, one).await? {
        let Some([schema, name, conname, definition]) = fields::<4>(row) else {
            continue;
        };
        let (Some(schema), Some(name), Some(conname), Some(definition)) =
            (as_str(schema), as_str(name), as_str(conname), as_str(definition))
        else {
            continue;
        };
        if let Some(domain) = dump.domains.iter_mut().find(|d| d.schema == schema && d.name == name) {
            domain.checks.push(DumpConstraint {
                name: conname,
                kind: ConstraintKind::Check,
                definition,
                index: None,
            });
        }
    }

    // Composite types — `relkind = 'c'` separates a declared tuple's type
    // from the row type every table and view also has. One row per
    // attribute, in attribute order, which is part of the type's identity.
    for row in query(pool, COMPOSITES_SQL, one).await? {
        let Some([schema, name, attname, attr_type]) = fields::<4>(row) else {
            continue;
        };
        let (Some(schema), Some(name)) = (as_str(schema), as_str(name)) else {
            continue;
        };
        let attribute = match (as_str(attname), as_str(attr_type)) {
            (Some(name), Some(pg_type)) => Some(DumpAttribute { name, pg_type }),
            // A composite with no attributes at all reports one row with none.
            _ => None,
        };
        match dump.composites.last_mut() {
            Some(c) if c.schema == schema && c.name == name => c.attributes.extend(attribute),
            _ => dump.composites.push(DumpComposite {
                schema,
                name,
                attributes: attribute.into_iter().collect(),
            }),
        }
    }

    for row in query(pool, DUMP_SEQUENCES_SQL, one).await? {
        let Some([schema, name, data_type, start, increment, min, max, cycle]) = fields::<8>(row) else {
            continue;
        };
        let (
            Some(schema),
            Some(name),
            Some(data_type),
            Some(start_value),
            Some(increment_by),
            Some(min_value),
            Some(max_value),
            Some(cycle),
        ) = (
            as_str(schema),
            as_str(name),
            as_str(data_type),
            as_i64(start),
            as_i64(increment),
            as_i64(min),
            as_i64(max),
            as_bool(cycle),
        )
        else {
            continue;
        };
        dump.sequences.push(DumpSequence {
            schema,
            name,
            data_type,
            start_value,
            increment_by,
            min_value,
            max_value,
            cycle,
        });
    }

    for row in query(pool, DUMP_TABLES_SQL, one).await? {
        let Some([schema_v, name_v]) = fields::<2>(row) else {
            continue;
        };
        let (Some(schema), Some(name)) = (as_str(schema_v), as_str(name_v)) else {
            continue;
        };
        let params = [DecodedValue::Str(schema.clone()), DecodedValue::Str(name.clone())];

        let mut columns = Vec::new();
        for col in query(pool, DUMP_COLUMNS_SQL, &params).await? {
            let Some([attname, pg_type, nullable, default, generated]) = fields::<5>(col) else {
                continue;
            };
            let (Some(attname), Some(pg_type), Some(nullable)) = (as_str(attname), as_str(pg_type), as_bool(nullable))
            else {
                continue;
            };
            columns.push(DumpColumn {
                name: attname,
                pg_type,
                nullable,
                default_expr: as_opt_str(default),
                generated_expr: as_opt_str(generated),
            });
        }

        let mut constraints = Vec::new();
        for con in query(pool, DUMP_CONSTRAINTS_SQL, &params).await? {
            let Some([conname, contype, definition, index]) = fields::<4>(con) else {
                continue;
            };
            let (Some(conname), Some(contype), Some(definition)) =
                (as_str(conname), as_str(contype), as_str(definition))
            else {
                continue;
            };
            let Some(kind) = ConstraintKind::from_contype(&contype) else {
                continue;
            };
            constraints.push(DumpConstraint {
                name: conname,
                kind,
                definition,
                index: as_opt_str(index),
            });
        }

        let mut indexes = Vec::new();
        for idx in query(pool, DUMP_INDEXES_SQL, &params).await? {
            let Some([relname, definition, constraint]) = fields::<3>(idx) else {
                continue;
            };
            let (Some(relname), Some(definition)) = (as_str(relname), as_str(definition)) else {
                continue;
            };
            indexes.push(DumpIndex {
                name: relname,
                definition,
                constraint: as_opt_str(constraint),
            });
        }

        let mut triggers = Vec::new();
        for trigger in query(pool, DUMP_TRIGGERS_SQL, &params).await? {
            let Some([tgname, definition]) = fields::<2>(trigger) else {
                continue;
            };
            let (Some(tgname), Some(definition)) = (as_str(tgname), as_str(definition)) else {
                continue;
            };
            triggers.push(DumpTrigger {
                name: tgname,
                definition,
            });
        }

        dump.tables.push(DumpTable {
            schema,
            name,
            columns,
            constraints,
            indexes,
            triggers,
        });
    }

    for row in query(pool, DUMP_VIEWS_SQL, one).await? {
        let Some([schema, name, definition]) = fields::<3>(row) else {
            continue;
        };
        let (Some(schema), Some(name), Some(definition)) = (as_str(schema), as_str(name), as_str(definition)) else {
            continue;
        };
        dump.views.push(DumpView {
            schema,
            name,
            definition,
            depends_on: Vec::new(),
        });
    }

    for row in query(pool, DUMP_VIEW_DEPS_SQL, one).await? {
        let Some([schema, name, dep_schema, dep_name]) = fields::<4>(row) else {
            continue;
        };
        let (Some(schema), Some(name), Some(dep_schema), Some(dep_name)) =
            (as_str(schema), as_str(name), as_str(dep_schema), as_str(dep_name))
        else {
            continue;
        };
        if let Some(view) = dump.views.iter_mut().find(|v| v.schema == schema && v.name == name) {
            view.depends_on.push((dep_schema, dep_name));
        }
    }

    for row in query(pool, DUMP_FUNCTIONS_SQL, one).await? {
        let Some([schema, name, identity_args, definition]) = fields::<4>(row) else {
            continue;
        };
        let (Some(schema), Some(name), Some(identity_args), Some(definition)) =
            (as_str(schema), as_str(name), as_str(identity_args), as_str(definition))
        else {
            continue;
        };
        dump.functions.push(DumpFunction {
            schema,
            name,
            identity_args,
            definition,
        });
    }

    Ok(dump)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dsn() -> String {
        std::env::var("PYLON_PGCON_TEST_DSN").expect("PYLON_PGCON_TEST_DSN must be set to run live-Postgres tests")
    }

    fn unique_name(prefix: &str) -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        format!("{prefix}_{nanos}")
    }

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn finds_a_table_with_columns_fk_and_index() {
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        let parent = unique_name("introspect_parent");
        let child = unique_name("introspect_child");
        pool.batch_execute(&format!(
            "CREATE TABLE {parent} (id int8 PRIMARY KEY);
             CREATE TABLE {child} (
                 id int8 PRIMARY KEY,
                 parent_id int8 NOT NULL REFERENCES {parent}(id),
                 label text DEFAULT 'x'
             );
             CREATE INDEX {child}_label_idx ON {child} (label);"
        ))
        .await
        .unwrap();

        let state = introspect_db_state(&pool).await.unwrap();

        let child_table = state
            .tables
            .iter()
            .find(|t| t.name == child)
            .expect("child table found");
        assert_eq!(child_table.schema, "default"); // public -> default

        let parent_id_col = child_table.columns.iter().find(|c| c.name == "parent_id").unwrap();
        assert!(!parent_id_col.nullable);
        assert!(!parent_id_col.is_generated);

        let label_col = child_table.columns.iter().find(|c| c.name == "label").unwrap();
        assert!(label_col.nullable);
        assert_eq!(label_col.column_default.as_deref(), Some("'x'::text"));

        let fk = child_table.foreign_keys.first().expect("fk found");
        assert_eq!(fk.local_column, "parent_id");
        assert_eq!(fk.ref_table, parent);
        assert_eq!(fk.ref_schema, "default");

        let idx = child_table
            .indexes
            .iter()
            .find(|i| i.name == format!("{child}_label_idx"))
            .expect("index found");
        assert!(!idx.is_unique);
        assert_eq!(idx.method, "btree");
    }

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn finds_a_composite_type_with_its_attributes_in_order() {
        // Attribute order is part of a tuple's identity — its members are
        // read by position — so it has to survive introspection.
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        let type_name = unique_name("introspect_tuple");
        pool.batch_execute(&format!(
            "CREATE TYPE {type_name} AS (\"amount\" numeric, \"note\" text);"
        ))
        .await
        .unwrap();

        let state = introspect_db_state(&pool).await.unwrap();
        let found = state
            .composites
            .iter()
            .find(|c| c.name == type_name)
            .unwrap_or_else(|| panic!("composite {type_name} not found"));
        assert_eq!(found.schema, "default", "the public schema is the default module");
        let attrs: Vec<(&str, &str)> = found
            .attributes
            .iter()
            .map(|a| (a.name.as_str(), a.pg_type.as_str()))
            .collect();
        assert_eq!(attrs, vec![("amount", "numeric"), ("note", "text")]);

        pool.batch_execute(&format!("DROP TYPE {type_name};")).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn a_tables_own_row_type_is_not_reported_as_a_composite() {
        // Every table has a composite type of the same name (`typtype = 'c'`
        // too), and a migration has no business creating or dropping one.
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        let table = unique_name("introspect_rowtype");
        pool.batch_execute(&format!("CREATE TABLE {table} (id int8);"))
            .await
            .unwrap();

        let state = introspect_db_state(&pool).await.unwrap();
        assert!(
            !state.composites.iter().any(|c| c.name == table),
            "a table's row type must not look like a declared tuple type"
        );

        pool.batch_execute(&format!("DROP TABLE {table};")).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn finds_an_enum_with_all_members_in_order() {
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        let enum_name = unique_name("introspect_enum");
        pool.batch_execute(&format!("CREATE TYPE {enum_name} AS ENUM ('a', 'b', 'c');"))
            .await
            .unwrap();

        let state = introspect_db_state(&pool).await.unwrap();

        let e = state.enums.iter().find(|e| e.name == enum_name).expect("enum found");
        assert_eq!(e.schema, "default");
        assert_eq!(e.members, vec!["a".to_string(), "b".to_string(), "c".to_string()]);
    }

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn finds_a_domain_a_sequence_and_a_view() {
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        let domain_name = unique_name("introspect_domain");
        let seq_name = unique_name("introspect_seq");
        let view_name = unique_name("introspect_view");
        pool.batch_execute(&format!(
            "CREATE DOMAIN {domain_name} AS text;
             CREATE SEQUENCE {seq_name};
             CREATE VIEW {view_name} AS SELECT 1 AS x;"
        ))
        .await
        .unwrap();

        let state = introspect_db_state(&pool).await.unwrap();

        assert!(
            state
                .domains
                .iter()
                .any(|d| d.name == domain_name && d.schema == "default")
        );
        assert!(
            state
                .sequences
                .iter()
                .any(|s| s.name == seq_name && s.schema == "default")
        );
        assert!(state.views.iter().any(|v| v.name == view_name && v.schema == "default"));
    }

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn finds_a_function_and_hashes_its_definition_stably() {
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        let fn_name = unique_name("introspect_fn");
        pool.batch_execute(&format!(
            "CREATE FUNCTION {fn_name}() RETURNS int8 AS $$ SELECT 1::int8 $$ LANGUAGE sql;"
        ))
        .await
        .unwrap();

        let state1 = introspect_db_state(&pool).await.unwrap();
        let state2 = introspect_db_state(&pool).await.unwrap();

        let f1 = state1
            .functions
            .iter()
            .find(|f| f.name == fn_name)
            .expect("function found");
        let f2 = state2.functions.iter().find(|f| f.name == fn_name).unwrap();
        assert_eq!(f1.schema, "default");
        assert_eq!(f1.body_hash, f2.body_hash, "hash must be stable across introspections");
        assert_eq!(f1.body_hash.len(), 16);
    }

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn excludes_pylon_and_system_schema_objects() {
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        pool.batch_execute("CREATE SCHEMA IF NOT EXISTS _pylon").await.unwrap();
        let internal_table = unique_name("introspect_internal");
        pool.batch_execute(&format!("CREATE TABLE _pylon.{internal_table} (id int8);"))
            .await
            .unwrap();

        let state = introspect_db_state(&pool).await.unwrap();

        assert!(
            !state.tables.iter().any(|t| t.name == internal_table),
            "_pylon-schema tables must be excluded"
        );
        assert!(
            !state.schemas.iter().any(|s| s == "_pylon"),
            "_pylon must never appear in the schema list"
        );
        assert!(
            !state
                .schemas
                .iter()
                .any(|s| s == "pg_catalog" || s == "information_schema")
        );
    }

    #[tokio::test]
    #[ignore = "requires a live Postgres via PYLON_PGCON_TEST_DSN"]
    async fn user_defined_module_schema_is_not_renamed() {
        let pool = PgPool::connect(&test_dsn(), 5).await.unwrap();
        let module = unique_name("introspect_module");
        pool.batch_execute(&format!("CREATE SCHEMA {module};")).await.unwrap();

        let state = introspect_db_state(&pool).await.unwrap();

        assert!(state.schemas.iter().any(|s| s == &module));
        assert!(state.schemas.iter().any(|s| s == "default")); // always present
    }
}
